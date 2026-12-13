//! Cleanup: rules find candidates, the engine decides and acts.
//!
//! A rule's scan finds artifact-table candidates, its optional Starlark `evaluate` (run in a
//! limited child process, [`evaluate`]) narrows them to findings and may ask for declared
//! commands, and the engine gives each finding a verdict: G1 path invariants, coverage from the
//! same walk as backup (a covered path is only suggested), the tool-written signature, G3 busy
//! (open files, `unless_running`) and G4 idle. A command run is only gated by `unless_running`:
//! its declaration is the user's trust statement. [`plan`] stops there (`--dry-run`); [`run`]
//! then deletes the `would-delete` findings of rules in `mode = "delete"` through the
//! quarantine ([`quarantine`]), rechecking each first, and runs their `would-run` commands.

mod act;
mod command;
mod evaluate;
mod guards;
mod quarantine;
mod scan;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::bail;
use serde::Serialize;

use crate::config::{Config, DeclaredCommand, Mode, Rule};
use crate::locations::Locations;
use crate::restic::Repository;
use crate::walk::{self, Coverage};

pub use act::{Busy, Ran, run};
pub use command::RunResult;
use command::Running;
pub use evaluate::serve as serve_rule;
use guards::{OpenFiles, Protected};
pub use quarantine::{Action, ActionResult};
use scan::Candidate;

/// The engine's verdict on one finding, as if its rule were in delete mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every check passes: a delete-mode rule would remove it.
    WouldDelete,
    /// A backup holds it: only suggested in v1.
    SuggestCovered,
    /// No tool-written signature inside: only suggested.
    SuggestNoSignature,
    Blocked {
        guard: Guard,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    G1,
    G3,
    G4,
}

impl Verdict {
    pub fn label(&self) -> &'static str {
        match self {
            Self::WouldDelete => "would-delete",
            Self::SuggestCovered => "suggest:covered",
            Self::SuggestNoSignature => "suggest:no-signature",
            Self::Blocked {
                guard: Guard::G1, ..
            } => "blocked:G1",
            Self::Blocked {
                guard: Guard::G3, ..
            } => "blocked:G3",
            Self::Blocked {
                guard: Guard::G4, ..
            } => "blocked:G4",
        }
    }
}

impl Serialize for Verdict {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

/// One finding and its verdict.
#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub rule: String,
    pub mode: Mode,
    pub path: PathBuf,
    /// The directory holding the artifact row's markers.
    pub project: PathBuf,
    pub artifact: String,
    pub bytes: u64,
    pub covered: bool,
    pub signature: Option<String>,
    pub why: String,
    pub verdict: Verdict,
    /// What blocked it, for `blocked:*` verdicts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A command a rule asked for, with the argv that would run.
#[derive(Debug, Clone, Serialize)]
pub struct Run {
    pub rule: String,
    pub mode: Mode,
    pub command: String,
    pub argv: Vec<String>,
    pub verdict: RunVerdict,
    /// What blocked it, for `blocked:G3`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The engine's verdict on a run, as if its rule were in delete mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunVerdict {
    WouldRun,
    /// A process named in the rule's `unless_running` runs (or cannot be ruled out).
    Blocked,
}

impl RunVerdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::WouldRun => "would-run",
            Self::Blocked => "blocked:G3",
        }
    }
}

impl Serialize for RunVerdict {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

/// A cleanup plan: every finding and command run with its verdict.
pub struct Plan {
    pub findings: Vec<Finding>,
    pub runs: Vec<Run>,
    /// Rules that failed: their `evaluate` failed, exceeded its limits or asked for a command
    /// that is undeclared or does not resolve (they contribute nothing), or a command they ran
    /// failed.
    pub rule_errors: Vec<RuleError>,
    /// Walk problems: the affected paths were treated as covered.
    pub walk_errors: Vec<String>,
    /// Free space was below the low-disk level, so rules saw `ctx.low_disk`.
    pub low_disk: bool,
}

/// A rule that failed.
#[derive(Debug, Clone, Serialize)]
pub struct RuleError {
    pub rule: String,
    pub mode: Mode,
    pub error: String,
}

/// Plans a cleanup pass over `config`'s rules (only `only_rule` when given). `free` is the
/// home volume's free space, which decides `ctx.low_disk`.
pub fn plan(
    config: &Config,
    locations: &Locations,
    only_rule: Option<&str>,
    free: Option<u64>,
) -> Plan {
    let reports: Vec<_> = config
        .sets
        .iter()
        .map(|set| walk::walk(set, &locations.state_dir))
        .collect();
    let coverage = Coverage::new(&reports);
    let protected = protected(config, locations);
    let open = OpenFiles::snapshot();
    // Only rules with `unless_running` consult it.
    let running = if config.rules.iter().any(|r| !r.unless_running.is_empty()) {
        Running::snapshot()
    } else {
        Err("no process listing".to_owned())
    };
    let now = SystemTime::now();
    let ctx = evaluate::Ctx {
        now: now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        home: locations.home.to_string_lossy().into_owned(),
        low_disk: crate::disk::is_low(free),
        free_bytes: free.unwrap_or(0),
    };
    let mut plan = Plan {
        findings: Vec::new(),
        runs: Vec::new(),
        rule_errors: Vec::new(),
        walk_errors: reports.into_iter().flat_map(|r| r.errors).collect(),
        low_disk: ctx.low_disk,
    };
    for rule in config
        .rules
        .iter()
        .filter(|r| only_rule.is_none_or(|name| r.name == name))
    {
        let candidates = scan::scan(&rule.roots, &rule.table);
        let busy = command::blocked(&rule.unless_running, &running);
        match select(config, rule, candidates, locations, &ctx, now) {
            Ok(selection) => {
                plan.findings
                    .extend(selection.findings.into_iter().map(|(candidate, why)| {
                        let covered = coverage.covers(&candidate.path);
                        let guards = Guards {
                            protected: &protected,
                            open: &open,
                            busy: busy.as_deref(),
                        };
                        let verdict = verdict(&candidate, covered, &guards, now);
                        finding(rule, candidate, why, covered, verdict)
                    }));
                plan.runs
                    .extend(selection.runs.into_iter().map(|command| Run {
                        rule: rule.name.clone(),
                        mode: rule.mode,
                        command: command.name.clone(),
                        argv: command.resolved_argv(),
                        verdict: if busy.is_some() {
                            RunVerdict::Blocked
                        } else {
                            RunVerdict::WouldRun
                        },
                        detail: busy.clone(),
                    }));
            }
            Err(e) => plan.rule_errors.push(RuleError {
                rule: rule.name.clone(),
                mode: rule.mode,
                error: format!("{e:#}"),
            }),
        }
    }
    plan
}

/// What G1 protects for `config`: home, every root, the quarantine and tend's own files.
fn protected(config: &Config, locations: &Locations) -> Protected {
    let roots = config
        .sets
        .iter()
        .flat_map(|s| s.roots.iter())
        .chain(config.rules.iter().flat_map(|r| r.roots.iter()))
        .cloned();
    let own = [locations.state_dir.clone(), locations.config_file.clone()]
        .into_iter()
        .chain(config.destinations.iter().filter_map(|d| {
            match Repository::parse(&d.repo, locations) {
                Repository::Local(path) => Some(fs::canonicalize(&path).unwrap_or(path)),
                Repository::Remote => None,
            }
        }));
    Protected::new(&locations.home, roots, &locations.quarantine_dir(), own)
}

/// The pass's facts the guards judge a finding by.
struct Guards<'a> {
    protected: &'a Protected,
    open: &'a Result<OpenFiles, String>,
    /// Why the rule's `unless_running` blocks it, if it does.
    busy: Option<&'a str>,
}

fn verdict(candidate: &Candidate, covered: bool, guards: &Guards, now: SystemTime) -> Verdict {
    let blocked = |guard, detail| Verdict::Blocked { guard, detail };
    if let Err(detail) = guards::g1(candidate, guards.protected) {
        return blocked(Guard::G1, detail);
    }
    if covered {
        return Verdict::SuggestCovered;
    }
    if candidate.signature.is_none() {
        return Verdict::SuggestNoSignature;
    }
    let busy = match (guards.busy, guards.open) {
        (Some(why), _) => Err(why.to_owned()),
        (None, Ok(open)) => open.g3(candidate),
        (None, Err(e)) => Err(e.clone()),
    };
    if let Err(detail) = busy {
        return blocked(Guard::G3, detail);
    }
    if let Err(detail) = guards::g4(candidate, now) {
        return blocked(Guard::G4, detail);
    }
    Verdict::WouldDelete
}

fn finding(
    rule: &Rule,
    candidate: Candidate,
    why: String,
    covered: bool,
    verdict: Verdict,
) -> Finding {
    let detail = match &verdict {
        Verdict::Blocked { detail, .. } => Some(detail.clone()),
        _ => None,
    };
    Finding {
        rule: rule.name.clone(),
        mode: rule.mode,
        bytes: candidate.measure.bytes,
        covered,
        signature: candidate.signature,
        artifact: candidate.artifact,
        project: candidate.project,
        path: candidate.path,
        why,
        verdict,
        detail,
    }
}

/// What a rule's `evaluate` selected: findings among its entries, and declared commands.
struct Selection<'c> {
    findings: Vec<(Candidate, String)>,
    runs: Vec<&'c DeclaredCommand>,
}

/// Runs the rule's `evaluate(entries, ctx)` in a child process; without one, every candidate
/// is a finding. A finding must name one of the entries the rule was given; a run must name a
/// declared command whose program resolves.
fn select<'c>(
    config: &'c Config,
    rule: &Rule,
    candidates: Vec<Candidate>,
    locations: &Locations,
    ctx: &evaluate::Ctx,
    now: SystemTime,
) -> anyhow::Result<Selection<'c>> {
    let mut selection = Selection {
        findings: Vec::new(),
        runs: Vec::new(),
    };
    if rule.evaluate.is_none() {
        selection.findings = candidates.into_iter().map(|c| (c, String::new())).collect();
        return Ok(selection);
    }
    let entries = candidates.iter().map(|c| entry(c, now)).collect();
    let selected = evaluate::evaluate(&locations.config_file, &rule.name, entries, ctx.clone())?;
    let mut by_path: HashMap<String, Candidate> = candidates
        .into_iter()
        .map(|c| (c.path.to_string_lossy().into_owned(), c))
        .collect();
    for item in selected {
        match item {
            evaluate::Selected::Finding { path, why } => {
                let Some(candidate) = by_path.remove(&path) else {
                    bail!("evaluate returned {path}, which is not one of its entries");
                };
                selection
                    .findings
                    .push((candidate, why.unwrap_or_default()));
            }
            evaluate::Selected::Run { run } => {
                let Some(command) = config.command(&run) else {
                    bail!("run({run:?}) names no declared command");
                };
                if let Err(why) = &command.program {
                    bail!("command {run}: {why}");
                }
                if !selection.runs.iter().any(|c| c.name == run) {
                    selection.runs.push(command);
                }
            }
        }
    }
    Ok(selection)
}

fn entry(candidate: &Candidate, now: SystemTime) -> evaluate::Entry {
    let text = |p: &std::path::Path| p.to_string_lossy().into_owned();
    evaluate::Entry {
        path: text(&candidate.path),
        name: candidate
            .path
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned()),
        artifact: candidate.artifact.clone(),
        project: text(&candidate.project),
        bytes: candidate.measure.bytes,
        idle_days: now
            .duration_since(candidate.measure.newest)
            .map_or(0, |d| d.as_secs() / 86_400),
        signature: candidate.signature.clone(),
    }
}
