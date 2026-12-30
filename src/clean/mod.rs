//! Cleanup: rules find candidates, declared commands come due, the engine decides and acts.
//!
//! A rule's scan finds candidates (artifact-table matches or a directory's children), its optional Starlark `evaluate` (run in a
//! limited child process, [`evaluate`]) narrows them to findings, and the engine gives each
//! finding a verdict: G1 path invariants, coverage from the same walk as backup (a covered
//! path is only suggested), the tool-written signature or, for `node_modules`, a `bun.lock` that
//! can repeat the install ([`install`]), G3 busy and G4 idle. [`plan`] stops there
//! (`--dry-run`); [`run`] then deletes the `would-delete` findings of rules in
//! `mode = "delete"` through the quarantine ([`quarantine`]), rechecking each first. Rules
//! only find paths; declared commands are scheduled on their own ([`command`]).

mod act;
mod command;
mod evaluate;
mod guards;
mod install;
mod quarantine;
mod scan;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::bail;
use serde::Serialize;

use crate::config::{Artifact, Config, Mode, Password, Rule, Scan};
use crate::locations::Locations;
use crate::restic::Repository;
use crate::walk::{self, Coverage};

pub use act::{Busy, run};
pub use command::{Ran, Run, RunResult, RunVerdict};
pub use evaluate::{serve as serve_rule, serve_due};
pub(crate) use guards::{OpenFiles, Protected, tracked_files};
use install::Lockfiles;
pub use quarantine::{Action, ActionResult};
pub(crate) use quarantine::{hold, publish, remove_object, remove_verified, restore_to};
use scan::Candidate;

/// The engine's verdict on one finding, as if its rule were in delete mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every check passes: a delete-mode rule would remove it.
    WouldDelete,
    /// A backup holds it: only suggested in v1.
    SuggestCovered,
    /// Neither a tool-written signature inside nor a lockfile that proves it: only suggested.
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
    /// The directory holding the artifact row's markers, or the one whose children are listed.
    pub project: PathBuf,
    pub artifact: String,
    pub bytes: u64,
    pub covered: bool,
    pub signature: Option<String>,
    /// The lockfile that proves an install without a signature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lockfile: Option<PathBuf>,
    pub why: String,
    pub verdict: Verdict,
    /// What blocked it, for `blocked:*` verdicts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A cleanup plan: every finding with its verdict.
pub struct Plan {
    pub findings: Vec<Finding>,
    /// Every declared command; none when the plan is limited to one rule.
    pub runs: Vec<Run>,
    /// Rules whose `evaluate` failed or exceeded its limits; they contribute no findings.
    pub rule_errors: Vec<RuleError>,
    /// Walk problems: the affected paths were treated as covered.
    pub walk_errors: Vec<String>,
    /// Free space was below the low-disk level, so rules saw `ctx.low_disk`.
    pub low_disk: bool,
}

/// A rule that produced no findings because it failed.
#[derive(Debug, Clone, Serialize)]
pub struct RuleError {
    pub rule: String,
    pub mode: Mode,
    pub error: String,
}

/// Limit a pass to one rule or explicitly request one command, never both.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Only<'a> {
    Rule(&'a str),
    Command(&'a str),
}

/// Plans a cleanup pass over the selected rules and commands. `free` is the
/// home volume's free space, which decides `ctx.low_disk`.
pub fn plan(
    config: &Config,
    locations: &Locations,
    only: Option<Only<'_>>,
    free: Option<u64>,
) -> Plan {
    let now = SystemTime::now();
    let ctx = evaluate::Ctx {
        now: now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        home: locations.home.to_string_lossy().into_owned(),
        low_disk: crate::disk::is_low(free),
        free_bytes: free.unwrap_or(0),
    };
    let mut plan = Plan {
        findings: Vec::new(),
        runs: match only {
            Some(Only::Rule(_)) => Vec::new(),
            Some(Only::Command(name)) => command::plan(config, locations, &ctx, Some(name)),
            None => command::plan(config, locations, &ctx, None),
        },
        rule_errors: Vec::new(),
        walk_errors: Vec::new(),
        low_disk: ctx.low_disk,
    };
    let rules: Vec<&Rule> = config
        .rules
        .iter()
        .filter(|r| only.is_none_or(|selection| selection == Only::Rule(&r.name)))
        .collect();
    if !rules.is_empty() {
        plan_rules(config, locations, &rules, &ctx, now, &mut plan);
    }
    plan
}

/// Adds `rules`' findings to `plan`, after the walk that decides coverage.
fn plan_rules(
    config: &Config,
    locations: &Locations,
    rules: &[&Rule],
    ctx: &evaluate::Ctx,
    now: SystemTime,
    plan: &mut Plan,
) {
    let reports: Vec<_> = config
        .sets
        .iter()
        .map(|set| walk::walk(set, &locations.state_dir))
        .collect();
    let coverage = Coverage::new(&reports);
    plan.walk_errors = reports.into_iter().flat_map(|r| r.errors).collect();
    let protected = protected(config, locations);
    let open = OpenFiles::snapshot();
    let open = open.as_ref().map_err(String::as_str);
    let lockfiles = Lockfiles::default();
    let hold = locations.removed_dir();
    for rule in rules {
        let candidates = scan::scan(&rule.roots, &rule.scan, &hold, &lockfiles);
        match select(rule, candidates, locations, ctx, now) {
            Ok(selected) => plan
                .findings
                .extend(selected.into_iter().map(|(candidate, why)| {
                    let covered = coverage.covers(&candidate.path);
                    let verdict = verdict(&candidate, covered, &protected, open, now);
                    finding(rule, candidate, why, covered, verdict)
                })),
            Err(e) => plan.rule_errors.push(RuleError {
                rule: rule.name.clone(),
                mode: rule.mode,
                error: format!("{e:#}"),
            }),
        }
    }
}

/// What G1 protects for `config`: home, every root, the quarantine and tend's own files.
pub(crate) fn protected(config: &Config, locations: &Locations) -> Protected {
    let roots = config
        .sets
        .iter()
        .flat_map(|s| s.roots.iter())
        .chain(config.rules.iter().flat_map(|r| r.roots.iter()))
        .cloned();
    let mut own = vec![locations.state_dir.clone(), locations.config_file.clone()];
    for destination in &config.destinations {
        if let Repository::Local(path) = Repository::parse(&destination.repo, locations) {
            own.push(path);
        }
        if let Password::File { path } = &destination.password {
            own.push(locations.expand(path));
        }
    }
    Protected::new(&locations.home, roots, &locations.quarantine_dir(), own)
}

/// Whether the engine would remove `path` as an artifact of `table` were a delete-mode rule
/// to find it uncovered: a row's directory beside its markers with a valid signature inside,
/// passing G1, G3 and G4. `Ok` names the row; `Err` says why not. Coverage and consent stay
/// the caller's.
pub(crate) fn regenerable(
    path: &Path,
    table: &[Artifact],
    protected: &Protected,
    open: &OpenFiles,
    now: SystemTime,
) -> Result<String, String> {
    let candidate =
        scan::candidate(path, table).ok_or_else(|| "not a standard artifact".to_owned())?;
    let verdict = verdict(&candidate, false, protected, Ok(open), now);
    match &verdict {
        Verdict::WouldDelete => Ok(candidate.artifact),
        Verdict::SuggestNoSignature => Err(format!(
            "{} without the signature its tool writes",
            candidate.artifact
        )),
        Verdict::Blocked { detail, .. } => Err(format!(
            "{} {}: {detail}",
            candidate.artifact,
            verdict.label()
        )),
        Verdict::SuggestCovered => Err(format!("{} is backed up", candidate.artifact)),
    }
}

/// Recognized build output without measuring it or asking whether it is idle.
pub(crate) fn is_artifact(path: &Path, table: &[Artifact]) -> bool {
    build_output(path, table).is_some()
        || (scan::row_at(path, table).is_some_and(|row| row.bun_install)
            && Lockfiles::default().prove(path).is_some()
            && tracked_files(path).is_ok())
}

/// What the table and a signature say made a directory.
pub(crate) struct BuildOutput {
    /// The name of the table's row.
    pub(crate) name: String,
    pub(crate) signature: String,
    /// The signature is a file with its tool's content, not only a directory of that name.
    pub(crate) proven: bool,
}

/// The row of `table` that directory `path` is build output of, when git tracks nothing there. Says
/// what it is, not that cleanup would remove it ([`regenerable`]): it may be fresh, in use or hold a
/// repository.
pub(crate) fn build_output(path: &Path, table: &[Artifact]) -> Option<BuildOutput> {
    let (name, signature) = scan::signed(path, table)?;
    // `tracked_files` asks the repository around it, not one of its own.
    if path.join(".git").symlink_metadata().is_ok() {
        return None;
    }
    tracked_files(path).ok()?;
    let file = path.join(&signature).symlink_metadata();
    Some(BuildOutput {
        name,
        signature,
        proven: file.is_ok_and(|meta| meta.is_file()),
    })
}

fn verdict(
    candidate: &Candidate,
    covered: bool,
    protected: &Protected,
    open: Result<&OpenFiles, &str>,
    now: SystemTime,
) -> Verdict {
    let blocked = |guard, detail| Verdict::Blocked { guard, detail };
    if let Err(detail) = guards::g1(candidate, protected) {
        return blocked(Guard::G1, detail);
    }
    if covered {
        return Verdict::SuggestCovered;
    }
    if candidate.signature.is_none() && candidate.lockfile.is_none() {
        return Verdict::SuggestNoSignature;
    }
    let busy = match open {
        Ok(open) => open.g3(candidate),
        Err(e) => Err(e.to_owned()),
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
        lockfile: candidate.lockfile,
        artifact: candidate.artifact,
        project: candidate.project,
        path: candidate.path,
        why,
        verdict,
        detail,
    }
}

/// Runs the rule's `evaluate(entries, ctx)` in a child process; without one, every candidate
/// is a finding. A finding must name one of the entries the rule was given.
fn select(
    rule: &Rule,
    candidates: Vec<Candidate>,
    locations: &Locations,
    ctx: &evaluate::Ctx,
    now: SystemTime,
) -> anyhow::Result<Vec<(Candidate, String)>> {
    if rule.evaluate.is_none() {
        let why = |c: &Candidate| match rule.scan {
            Scan::Artifacts(_) => String::new(),
            Scan::Children => format!("modified {} d ago", idle_days(c, now)),
        };
        let explained = candidates.into_iter().map(|c| {
            let why = why(&c);
            (c, why)
        });
        return Ok(explained.collect());
    }
    let entries = candidates.iter().map(|c| entry(c, now)).collect();
    let selected = evaluate::evaluate(&locations.config_file, &rule.name, entries, ctx.clone())?;
    let mut by_path: HashMap<String, Candidate> = candidates
        .into_iter()
        .map(|c| (c.path.to_string_lossy().into_owned(), c))
        .collect();
    let mut out = Vec::new();
    for item in selected {
        let Some(candidate) = by_path.remove(&item.path) else {
            bail!(
                "evaluate returned {}, which is not one of its entries",
                item.path
            );
        };
        out.push((candidate, item.why.unwrap_or_default()));
    }
    Ok(out)
}

/// Whole days since anything in the candidate was modified.
fn idle_days(candidate: &Candidate, now: SystemTime) -> u64 {
    now.duration_since(candidate.measure.newest)
        .map_or(0, |d| d.as_secs() / 86_400)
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
        idle_days: idle_days(candidate, now),
        signature: candidate.signature.clone(),
    }
}
