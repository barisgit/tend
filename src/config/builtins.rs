//! tend's Starlark builtins: declarations for config.star and `finding()` for rules.
//!
//! Declarations are recorded in the evaluator's [`Store`]; tables and password references are
//! plain structs, parsed back through JSON.
#![expect(
    clippy::unnecessary_wraps,
    reason = "starlark_module requires every builtin to return a Result"
)]

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::Value;
use starlark::values::list::UnpackList;
use starlark::values::none::NoneType;
use starlark::values::structs::AllocStruct;

use super::eval::{
    DestinationDecl, KeepDecl, PendingCommand, PendingRule, SetDecl, due_slot, function_slot,
    into_anyhow,
};
use super::store::Store;
use super::{Artifact, Password, Scan, parse_duration};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum ScanJson {
    Artifacts {
        roots: Vec<String>,
        table: Vec<Artifact>,
    },
    Children {
        dir: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum PasswordJson {
    Keychain { service: String },
    File { path: String },
}

fn store<'a>(eval: &Evaluator<'_, 'a, '_>, builtin: &str) -> anyhow::Result<&'a Store> {
    eval.extra
        .and_then(|extra| extra.downcast_ref::<Store>())
        .ok_or_else(|| anyhow!("`{builtin}` can only be called from config.star"))
}

fn parse_json<T: for<'de> Deserialize<'de>>(value: Value, what: &str) -> anyhow::Result<T> {
    let json = value
        .to_json_value()
        .with_context(|| format!("{what} must be built with tend's builtins"))?;
    serde_json::from_value(json).with_context(|| format!("{what} is not a valid value"))
}

#[starlark_module]
pub(super) fn tend_builtins(builder: &mut GlobalsBuilder) {
    /// A password stored in the macOS Keychain as a generic password with this service name.
    fn keychain<'v>(
        #[starlark(require = pos)] service: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let heap = eval.heap();
        Ok(heap.alloc(AllocStruct([
            ("kind", heap.alloc("keychain")),
            ("service", heap.alloc(service)),
        ])))
    }

    /// A password read from a file (scratch and test repositories).
    fn password_file<'v>(
        #[starlark(require = pos)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let heap = eval.heap();
        Ok(heap.alloc(AllocStruct([
            ("kind", heap.alloc("file")),
            ("path", heap.alloc(path)),
        ])))
    }

    /// Declares a restic repository; returns its name for `backup_set(to = ...)`.
    ///
    /// `every` is the backup interval (default 24h), `keep` the retention (`keep(...)`, default
    /// [`Keep::DEFAULT`]). Nothing else about scheduling is configurable.
    fn destination(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] repo: &str,
        #[starlark(require = named)] password: Value,
        #[starlark(require = named)] every: Option<&str>,
        #[starlark(require = named)] keep: Option<Value>,
        eval: &mut Evaluator,
    ) -> anyhow::Result<String> {
        let password = match parse_json::<PasswordJson>(password, "password")? {
            PasswordJson::Keychain { service } => Password::Keychain { service },
            PasswordJson::File { path } => Password::File { path },
        };
        let keep = keep
            .map(|value| parse_json::<KeepDecl>(value, "keep"))
            .transpose()?;
        store(eval, "destination")?
            .destinations
            .borrow_mut()
            .push(DestinationDecl {
                name: name.to_owned(),
                repo: repo.to_owned(),
                password,
                every: every.map(str::to_owned),
                keep,
            });
        Ok(name.to_owned())
    }

    /// Retention for `destination(keep = ...)`: what `restic forget` keeps per (machine, set).
    /// Omitted counts keep nothing; at least one must be positive.
    fn keep<'v>(
        #[starlark(require = named)] within: Option<&str>,
        #[starlark(require = named, default = 0)] daily: i32,
        #[starlark(require = named, default = 0)] weekly: i32,
        #[starlark(require = named, default = 0)] monthly: i32,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let heap = eval.heap();
        Ok(heap.alloc(AllocStruct([
            ("within", heap.alloc(within.unwrap_or(""))),
            ("daily", heap.alloc(daily)),
            ("weekly", heap.alloc(weekly)),
            ("monthly", heap.alloc(monthly)),
        ])))
    }

    /// Declares a backup set: roots walked with one filter, backed up to each destination.
    /// `exclude` lines only drop paths; `keep` lines only keep paths git ignores.
    fn backup_set(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] roots: UnpackList<String>,
        #[starlark(require = named)] to: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] exclude: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] keep: UnpackList<String>,
        #[starlark(require = named)] archive_after: Option<&str>,
        eval: &mut Evaluator,
    ) -> anyhow::Result<String> {
        store(eval, "backup_set")?.sets.borrow_mut().push(SetDecl {
            name: name.to_owned(),
            roots: roots.items,
            exclude: exclude.items,
            keep: keep.items,
            archive_after: archive_after.map(str::to_owned),
            to: to.items,
        });
        Ok(name.to_owned())
    }

    /// One artifact-table row: candidate `dirs` beside `markers`, claimed only with a signature,
    /// or with `bun_install` as an install a git-tracked `bun.lock` can repeat.
    fn artifact<'v>(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] dirs: UnpackList<String>,
        #[starlark(require = named)] signatures: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] markers: UnpackList<String>,
        #[starlark(require = named, default = false)] bun_install: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let heap = eval.heap();
        Ok(heap.alloc(AllocStruct([
            ("name", heap.alloc(name)),
            ("dirs", heap.alloc(dirs.items)),
            ("markers", heap.alloc(markers.items)),
            ("signatures", heap.alloc(signatures.items)),
            ("bun_install", Value::new_bool(bun_install)),
        ])))
    }

    /// Selector: artifact-table candidates under `roots`.
    fn artifacts<'v>(
        #[starlark(require = named)] roots: UnpackList<String>,
        #[starlark(require = named)] table: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let heap = eval.heap();
        Ok(heap.alloc(AllocStruct([
            ("kind", heap.alloc("artifacts")),
            ("roots", heap.alloc(roots.items)),
            ("table", table),
        ])))
    }

    /// Selector: everything directly inside `dir`, such as a tool's cache. Suggest only.
    fn children<'v>(
        #[starlark(require = pos)] dir: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let heap = eval.heap();
        Ok(heap.alloc(AllocStruct([
            ("kind", heap.alloc("children")),
            ("dir", heap.alloc(dir)),
        ])))
    }

    /// Declares a command the engine runs when `due(ctx)` says so. The argv is fixed here: no
    /// shell, no placeholders. It waits while a process named in `unless_running` runs, and
    /// after failures; `mode = "delete"` lets it run.
    fn command<'v>(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] argv: UnpackList<String>,
        #[starlark(require = named)] due: Value<'v>,
        #[starlark(require = named, default = UnpackList::default())] unless_running: UnpackList<
            String,
        >,
        #[starlark(require = named, default = "suggest")] mode: &str,
        #[starlark(require = named)] timeout: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        let commands = &store(eval, "command")?.commands;
        let index = commands.borrow().len();
        eval.module().set(&due_slot(index), due);
        commands.borrow_mut().push(PendingCommand {
            name: name.to_owned(),
            argv: argv.items,
            unless_running: unless_running.items,
            mode: mode.to_owned(),
            timeout: timeout.map(str::to_owned),
        });
        Ok(name.to_owned())
    }

    /// `"7d"` (or `s`, `m`, `h`, `w`) in seconds, to compare with `ctx.now`.
    fn seconds(#[starlark(require = pos)] text: &str) -> anyhow::Result<i64> {
        parse_duration(text)
            .map(|d| d.as_secs())
            .ok_or_else(|| anyhow!("{text:?} is not a duration such as \"7d\""))
    }

    /// Declares a cleanup rule. `evaluate(entries, ctx)` may filter entries into findings.
    fn rule<'v>(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] scan: Value<'v>,
        #[starlark(require = named, default = "suggest")] mode: &str,
        #[starlark(require = named)] evaluate: Option<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (roots, scan) = match parse_json(scan, "scan")? {
            ScanJson::Artifacts { roots, table } => (roots, Scan::Artifacts(table)),
            ScanJson::Children { dir } => (vec![dir], Scan::Children),
        };
        let rules = &store(eval, "rule")?.rules;
        let index = rules.borrow().len();
        if let Some(function) = evaluate {
            eval.module().set(&function_slot(index), function);
        }
        rules.borrow_mut().push(PendingRule {
            name: name.to_owned(),
            roots,
            scan,
            mode: mode.to_owned(),
            has_evaluate: evaluate.is_some(),
        });
        Ok(NoneType)
    }

    /// Opts in to measuring where disk space goes: `roots` every 6 hours. Roots may
    /// overlap.
    fn usage(
        #[starlark(require = named)] roots: UnpackList<String>,
        eval: &mut Evaluator,
    ) -> anyhow::Result<NoneType> {
        if roots.items.is_empty() {
            bail!("usage() needs at least one root, such as roots = [\"~\"]");
        }
        let mut declared = store(eval, "usage")?.usage.borrow_mut();
        if declared.is_some() {
            bail!("usage() is declared twice; name every root in one");
        }
        *declared = Some(roots.items);
        Ok(NoneType)
    }

    /// A finding for `entry`, with the reason shown in `tend clean`.
    fn finding<'v>(
        #[starlark(require = pos)] entry: Value<'v>,
        #[starlark(require = named, default = "")] why: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let heap = eval.heap();
        let path = entry
            .get_attr("path", heap)
            .map_err(into_anyhow)?
            .ok_or_else(|| {
                anyhow!(
                    "finding() takes an entry passed to evaluate, got {}",
                    entry.get_type()
                )
            })?;
        Ok(heap.alloc(AllocStruct([("path", path), ("why", heap.alloc(why))])))
    }
}
