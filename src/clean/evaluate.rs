//! A rule's `evaluate(entries, ctx)` in a child process (`tend rule-eval`), so a runaway rule
//! cannot hang or exhaust `tend clean` or the cleanup worker.
//!
//! The child runs within `config::contained`'s limits; past one, and on any error, the rule
//! yields no findings and an error.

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

/// What a rule knows about the pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ctx {
    /// Unix seconds.
    pub now: u64,
    pub home: String,
    /// Free space is below the low-disk level: rules may relax their idle thresholds.
    pub low_disk: bool,
    pub free_bytes: u64,
}

/// One item of a rule's answer: `run(name)`, or `finding(entry)` for one of its entries.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Selected {
    Run {
        run: String,
    },
    Finding {
        path: String,
        #[serde(default)]
        why: Option<String>,
    },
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
        OsStr::new(rule),
    ];
    let answer = contained::run(&args, request).map_err(|why| anyhow!("the rule was {why}"))?;
    if answer.success {
        serde_json::from_slice(&answer.stdout).context("the rule's process answered nonsense")
    } else {
        Err(anyhow!(answer.error()))
    }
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
    config::call_rule(
        function,
        |module| {
            let heap = module.heap();
            let entries: Vec<Value> = request
                .entries
                .iter()
                .map(|e| heap.alloc(entry_struct(heap, e)))
                .collect();
            let ctx = &request.ctx;
            let ctx = heap.alloc(AllocStruct([
                ("now", heap.alloc(ctx.now)),
                ("home", heap.alloc(ctx.home.as_str())),
                ("low_disk", Value::new_bool(ctx.low_disk)),
                ("free_bytes", heap.alloc(ctx.free_bytes)),
            ]));
            (heap.alloc(entries), ctx)
        },
        |result| {
            let json = result
                .to_json_value()
                .context("evaluate must return a list of finding() and run() values")?;
            serde_json::from_value(json).map_err(|e| {
                anyhow!("evaluate must return a list of finding() and run() values: {e}")
            })
        },
    )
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
