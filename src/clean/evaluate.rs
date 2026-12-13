//! Config functions in a child process, so a runaway one cannot hang or exhaust `tend clean`
//! or the cleanup worker: a rule's `evaluate(entries, ctx)` (`tend rule-eval`) and a command's
//! `due(ctx)` (`tend due-eval`).
//!
//! The child runs within `config::contained`'s limits; past one, and on any error, the rule
//! yields no findings and an error, and the command does not run and shows the error.

use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;

use anyhow::{Context as _, anyhow};
use serde::{Deserialize, Serialize};
use starlark::values::structs::AllocStruct;
use starlark::values::{Heap, Value};

use crate::config::{self, Config, contained};

/// One candidate as a rule sees it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub name: String,
    pub artifact: String,
    pub project: String,
    pub bytes: u64,
    pub idle_days: u64,
    pub signature: Option<String>,
}

/// What a rule or a command's `due` knows about the pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ctx {
    /// Unix seconds.
    pub now: u64,
    pub home: String,
    /// Free space is below the low-disk level: rules may relax their idle thresholds, commands
    /// may run sooner.
    pub low_disk: bool,
    pub free_bytes: u64,
}

/// A rule's answer: one of its entries, and why.
#[derive(Debug, Serialize, Deserialize)]
pub struct Selected {
    pub path: String,
    #[serde(default)]
    pub why: Option<String>,
}

/// A command's last run, as its `due` sees it in `ctx.last_run`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LastRun {
    /// Unix seconds.
    pub finished: u64,
    /// Free space was below the low-disk level when it started.
    pub low_disk: bool,
    /// It exited 0 within its timeout.
    pub ok: bool,
}

#[derive(Serialize, Deserialize)]
struct DueRequest {
    ctx: Ctx,
    last_run: Option<LastRun>,
}

#[derive(Serialize, Deserialize)]
struct Request {
    entries: Vec<Entry>,
    ctx: Ctx,
}

/// Runs rule `rule`'s `evaluate` in a contained child process reading `config_file`.
pub fn evaluate(
    config_file: &Path,
    rule: &str,
    entries: Vec<Entry>,
    ctx: Ctx,
) -> anyhow::Result<Vec<Selected>> {
    let request = serde_json::to_vec(&Request { entries, ctx })?;
    let args = [
        OsStr::new("--config"),
        config_file.as_os_str(),
        OsStr::new("rule-eval"),
        OsStr::new("--"),
        OsStr::new(rule),
    ];
    let answer = contained::run(&args, request).map_err(|why| anyhow!("the rule was {why}"))?;
    if answer.success {
        serde_json::from_slice(&answer.stdout).context("the rule's process answered nonsense")
    } else {
        Err(anyhow!(answer.error()))
    }
}

/// Runs command `command`'s `due(ctx)` in a contained child process reading `config_file`.
pub fn due(
    config_file: &Path,
    command: &str,
    ctx: Ctx,
    last_run: Option<LastRun>,
) -> anyhow::Result<bool> {
    let request = serde_json::to_vec(&DueRequest { ctx, last_run })?;
    let args = [
        OsStr::new("--config"),
        config_file.as_os_str(),
        OsStr::new("due-eval"),
        OsStr::new("--"),
        OsStr::new(command),
    ];
    let answer = contained::run(&args, request).map_err(|why| anyhow!("due was {why}"))?;
    if answer.success {
        serde_json::from_slice(&answer.stdout).context("due's process answered nonsense")
    } else {
        Err(anyhow!(answer.error()))
    }
}

/// The child's side of [`due`].
pub fn serve_due(config: &Config, command: &str, input: impl Read) -> anyhow::Result<bool> {
    let request: DueRequest =
        serde_json::from_reader(input).context("cannot read the due request")?;
    let command = config
        .commands
        .iter()
        .find(|c| c.name == command)
        .with_context(|| format!("no command named {command}"))?;
    config::call_function(
        &command.due,
        |module| {
            let heap = module.heap();
            let last_run = request.last_run.map_or_else(Value::new_none, |run| {
                heap.alloc(AllocStruct([
                    ("finished", heap.alloc(run.finished)),
                    ("low_disk", Value::new_bool(run.low_disk)),
                    ("ok", Value::new_bool(run.ok)),
                ]))
            });
            vec![ctx_struct(heap, &request.ctx, Some(last_run))]
        },
        |result| {
            result
                .unpack_bool()
                .ok_or_else(|| anyhow!("due must return True or False, got {}", result.get_type()))
        },
    )
}

/// The child's side: reads the request from `input` and calls the rule's function within
/// Starlark's limits.
pub fn serve(config: &Config, rule: &str, input: impl Read) -> anyhow::Result<Vec<Selected>> {
    let request: Request =
        serde_json::from_reader(input).context("cannot read the rule request")?;
    let rule = config
        .rules
        .iter()
        .find(|r| r.name == rule)
        .with_context(|| format!("no rule named {rule}"))?;
    let function = rule
        .evaluate
        .as_ref()
        .with_context(|| format!("rule {} has no evaluate function", rule.name))?;
    config::call_function(
        function,
        |module| {
            let heap = module.heap();
            let entries: Vec<Value> = request
                .entries
                .iter()
                .map(|e| heap.alloc(entry_struct(heap, e)))
                .collect();
            vec![heap.alloc(entries), ctx_struct(heap, &request.ctx, None)]
        },
        |result| {
            let json = result
                .to_json_value()
                .context("evaluate must return a list of findings")?;
            serde_json::from_value(json)
                .map_err(|e| anyhow!("evaluate must return a list of findings: {e}"))
        },
    )
}

/// `ctx` as Starlark sees it; a command's `due` also gets `last_run`.
fn ctx_struct<'v>(heap: Heap<'v>, ctx: &Ctx, last_run: Option<Value<'v>>) -> Value<'v> {
    let mut fields = vec![
        ("now", heap.alloc(ctx.now)),
        ("home", heap.alloc(ctx.home.as_str())),
        ("low_disk", Value::new_bool(ctx.low_disk)),
        ("free_bytes", heap.alloc(ctx.free_bytes)),
    ];
    fields.extend(last_run.map(|run| ("last_run", run)));
    heap.alloc(AllocStruct(fields))
}

fn entry_struct<'v>(heap: Heap<'v>, entry: &Entry) -> AllocStruct<[(&'static str, Value<'v>); 7]> {
    AllocStruct([
        ("path", heap.alloc(entry.path.as_str())),
        ("name", heap.alloc(entry.name.as_str())),
        ("artifact", heap.alloc(entry.artifact.as_str())),
        ("project", heap.alloc(entry.project.as_str())),
        ("bytes", heap.alloc(entry.bytes)),
        ("idle_days", heap.alloc(entry.idle_days)),
        (
            "signature",
            entry
                .signature
                .as_deref()
                .map_or_else(Value::new_none, |s| heap.alloc(s)),
        ),
    ])
}
