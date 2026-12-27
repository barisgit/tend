//! Evaluates `config.star` with tend's builtins into raw declarations.
//!
//! Rules get no filesystem, process or network access: the globals hold only pure Starlark
//! extensions and tend's declaration builtins. Paths stay unexpanded strings here;
//! `config::load` resolves and validates them.

use std::time::Duration;

use anyhow::anyhow;
use starlark::environment::{FrozenModule, Globals, GlobalsBuilder, LibraryExtension, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::syntax::{AstModule, Dialect};
use starlark::values::Value;

use super::builtins;
use super::store::Store;
use super::{Artifact, Password, Scan};

const STD_STAR: &str = include_str!("std.star");
const STD_NAME: &str = "std.star";
/// Deepest Starlark call stack a config or rule may build.
const MAX_CALLSTACK: usize = 64;
/// Function calls plus loop iterations one evaluation may take (a few seconds of work).
const MAX_TICKS: u64 = 50_000_000;
/// Starlark heap one evaluation may grow to.
const MAX_HEAP: usize = 256 << 20;
/// CPU time one evaluation may use, checked between statements. CPU time, not wall time: at
/// background priority on a busy Mac an evaluation can wait seconds for a CPU.
const DEADLINE: Duration = Duration::from_secs(5);

/// Everything `config.star` declared, before validation.
pub(super) struct Declarations {
    pub machine: Option<String>,
    pub destinations: Vec<DestinationDecl>,
    pub sets: Vec<SetDecl>,
    pub commands: Vec<CommandDecl>,
    pub rules: Vec<RuleDecl>,
    pub usage_roots: Vec<String>,
}

pub(super) struct DestinationDecl {
    pub name: String,
    pub repo: String,
    pub password: Password,
    pub every: Option<String>,
    pub keep: Option<KeepDecl>,
}

/// `keep(...)` as written; validation turns it into [`super::Keep`].
#[derive(Debug, serde::Deserialize)]
pub(super) struct KeepDecl {
    pub within: String,
    pub daily: i32,
    pub weekly: i32,
    pub monthly: i32,
}

pub(super) struct SetDecl {
    pub name: String,
    pub roots: Vec<String>,
    pub exclude: Vec<String>,
    pub keep: Vec<String>,
    pub archive_after: Option<String>,
    pub to: Vec<String>,
}

/// `command(...)` as written; validation resolves `argv[0]` and parses the timeout.
pub(super) struct CommandDecl {
    pub name: String,
    pub argv: Vec<String>,
    pub due: ConfigFunction,
    pub unless_running: Vec<String>,
    pub mode: String,
    pub timeout: Option<String>,
}

pub(super) struct RuleDecl {
    pub name: String,
    pub roots: Vec<String>,
    pub scan: Scan,
    pub mode: String,
    pub evaluate: Option<ConfigFunction>,
}

/// A frozen config function (a rule's `evaluate`, a command's `due`): the config module and
/// the slot holding it.
#[derive(Clone)]
pub struct ConfigFunction {
    module: FrozenModule,
    slot: String,
}

/// A command declaration before its `due` function is frozen.
pub(super) struct PendingCommand {
    pub name: String,
    pub argv: Vec<String>,
    pub unless_running: Vec<String>,
    pub mode: String,
    pub timeout: Option<String>,
}

/// A rule declaration before its `evaluate` function is frozen.
pub(super) struct PendingRule {
    pub name: String,
    pub roots: Vec<String>,
    pub scan: Scan,
    pub mode: String,
    pub has_evaluate: bool,
}

/// Evaluates `source` (named `file_name` in diagnostics) into declarations.
///
/// The error carries Starlark's own message with the source span.
pub(super) fn evaluate(file_name: &str, source: String) -> anyhow::Result<Declarations> {
    let globals = globals();
    let std_module = std_module(&globals)?;
    let loader = StdLoader(std_module);
    let ast = AstModule::parse(file_name, source, &Dialect::Extended).map_err(into_anyhow)?;
    let store = Store::default();
    let frozen = Module::with_temp_heap(|module| -> anyhow::Result<_> {
        let mut eval = Evaluator::new(&module);
        let deadline = limit(&mut eval)?;
        eval.set_loader(&loader);
        eval.extra = Some(&store);
        eval.eval_module(ast, &globals)
            .map_err(|e| limited(e, deadline))?;
        drop(eval);
        let machine = module.get("machine").map(|value| {
            value
                .unpack_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("`machine` must be a string, got {}", value.get_type()))
        });
        let machine = machine.transpose()?;
        Ok((machine, module.freeze().map_err(|e| anyhow!("{e:?}"))?))
    })?;
    let (machine, module) = frozen;
    let rules = store
        .rules
        .into_inner()
        .into_iter()
        .enumerate()
        .map(|(index, rule)| finish_rule(&module, index, rule))
        .collect();
    Ok(Declarations {
        machine,
        destinations: store.destinations.into_inner(),
        sets: store.sets.into_inner(),
        commands: store
            .commands
            .into_inner()
            .into_iter()
            .enumerate()
            .map(|(index, command)| finish_command(&module, index, command))
            .collect(),
        rules,
        usage_roots: store.usage.into_inner().unwrap_or_default(),
    })
}

/// Calls a frozen config function on a fresh heap, within the tick, heap and time limits.
///
/// `build` allocates the arguments; `read` converts the result before the heap is dropped.
/// The limits are checked between statements, so one builtin call (`sorted(range(10**9))`)
/// can still run long or allocate outside the heap limit: callers that must stay bounded run
/// this in a child process (`clean::evaluate`).
pub(crate) fn call<T>(
    function: &ConfigFunction,
    build: impl for<'v> FnOnce(&Module<'v>) -> Vec<Value<'v>>,
    read: impl for<'v> FnOnce(Value<'v>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    Module::with_temp_heap(|module| {
        // Imported symbols are private to `module`, so fetch the function by evaluating its name.
        module.import_public_symbols(&function.module);
        let lookup = AstModule::parse("tend", function.slot.clone(), &Dialect::Standard)
            .map_err(into_anyhow)?;
        let mut eval = Evaluator::new(&module);
        let deadline = limit(&mut eval)?;
        let callee = eval
            .eval_module(lookup, &Globals::new())
            .map_err(into_anyhow)?;
        let args = build(&module);
        let result = eval
            .eval_function(callee, &args, &[])
            .map_err(|e| limited(e, deadline))?;
        read(result)
    })
}

/// Call stack, tick, heap and CPU-time limits for one evaluation; exceeding one is an error.
/// Returns the deadline on the [`cpu_time`] clock.
fn limit(eval: &mut Evaluator) -> anyhow::Result<Duration> {
    eval.set_max_callstack_size(MAX_CALLSTACK)?;
    eval.set_max_tick_count(MAX_TICKS)?;
    eval.set_max_heap_size(MAX_HEAP)?;
    let deadline = cpu_time() + DEADLINE;
    eval.set_check_cancelled(Box::new(move || cpu_time() > deadline));
    Ok(deadline)
}

/// CPU time the calling thread, which runs the evaluation, has used.
fn cpu_time() -> Duration {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    Duration::new(
        u64::try_from(now.tv_sec).unwrap_or_default(),
        u32::try_from(now.tv_nsec).unwrap_or_default(),
    )
}

/// An evaluation error, named as the time limit once `deadline` has passed (Starlark says
/// only "Evaluation cancelled").
fn limited(error: starlark::Error, deadline: Duration) -> anyhow::Error {
    if cpu_time() > deadline {
        anyhow!(
            "stopped after {} s of CPU time (time limit)",
            DEADLINE.as_secs()
        )
    } else {
        into_anyhow(error)
    }
}

fn finish_rule(module: &FrozenModule, index: usize, rule: PendingRule) -> RuleDecl {
    let evaluate = rule.has_evaluate.then(|| ConfigFunction {
        module: module.clone(),
        slot: function_slot(index),
    });
    RuleDecl {
        name: rule.name,
        roots: rule.roots,
        scan: rule.scan,
        mode: rule.mode,
        evaluate,
    }
}

fn finish_command(module: &FrozenModule, index: usize, command: PendingCommand) -> CommandDecl {
    CommandDecl {
        name: command.name,
        argv: command.argv,
        due: ConfigFunction {
            module: module.clone(),
            slot: due_slot(index),
        },
        unless_running: command.unless_running,
        mode: command.mode,
        timeout: command.timeout,
    }
}

/// Module variable holding command `index`'s due function; see [`function_slot`].
pub(super) fn due_slot(index: usize) -> String {
    format!("tend_command{index}")
}

/// Module variable holding rule `index`'s evaluate function. It must be a valid identifier
/// because [`call`] looks it up by evaluating it; a later user global of the same name would
/// shadow it.
pub(super) fn function_slot(index: usize) -> String {
    format!("tend_rule{index}")
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used as map_err(into_anyhow)"
)]
pub(super) fn into_anyhow(error: starlark::Error) -> anyhow::Error {
    anyhow!("{error}")
}

fn globals() -> Globals {
    GlobalsBuilder::extended_by(&[
        LibraryExtension::StructType,
        LibraryExtension::Map,
        LibraryExtension::Filter,
        LibraryExtension::Partial,
    ])
    .with(builtins::tend_builtins)
    .build()
}

fn std_module(globals: &Globals) -> anyhow::Result<FrozenModule> {
    let ast =
        AstModule::parse(STD_NAME, STD_STAR.to_owned(), &Dialect::Extended).map_err(into_anyhow)?;
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.eval_module(ast, globals).map_err(into_anyhow)?;
        drop(eval);
        module.freeze().map_err(|e| anyhow!("{e:?}"))
    })
}

/// The embedded `std_artifacts` table. Archive leaves out exactly these artifacts, never a
/// user's own rows: a config edit must not widen what an archive discards.
pub fn std_artifacts() -> anyhow::Result<Vec<Artifact>> {
    let module = std_module(&globals())?;
    let table = module.get("std_artifacts").map_err(|e| anyhow!("{e:?}"))?;
    let json = table.value().to_json_value()?;
    Ok(serde_json::from_value(json)?)
}

/// Resolves `load("std.star", ...)`; other loads are not supported yet.
struct StdLoader(FrozenModule);

impl FileLoader for StdLoader {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        if path == STD_NAME {
            Ok(self.0.clone())
        } else {
            Err(starlark::Error::new_other(anyhow!(
                "cannot load `{path}`: only \"std.star\" can be loaded in this version"
            )))
        }
    }
}
