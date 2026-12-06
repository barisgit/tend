//! Cleanup planning (D6, D14, D20): rules find candidates, the engine decides.
//!
//! A rule's scan finds artifact-table candidates, its optional Starlark `evaluate` narrows
//! them to findings, and the engine gives each finding a verdict: G1 path invariants,
//! coverage from the same walk as backup (a covered path is only suggested), the tool-written
//! signature, G3 busy and G4 idle. This slice only plans: nothing is ever deleted.

mod guards;
mod scan;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, anyhow, bail};
use serde::{Deserialize, Serialize};
use starlark::values::Value;
use starlark::values::structs::AllocStruct;

use crate::config::{self, Config, Mode, Rule};
use crate::locations::Locations;
use crate::restic::Repository;
use crate::walk::{self, Coverage};

use guards::{OpenFiles, Protected};
use scan::Candidate;

/// The engine's verdict on one finding, as if its rule were in delete mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every check passes: a delete-mode rule would remove it.
    WouldDelete,
    /// A backup holds it: only suggested in v1 (D14).
    SuggestCovered,
    /// No tool-written signature inside: only suggested (D14).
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

/// A dry-run plan.
pub struct Plan {
    pub findings: Vec<Finding>,
    /// Rules whose `evaluate` failed; they contribute no findings.
    pub rule_errors: Vec<String>,
    /// Walk problems: the affected paths were treated as covered.
    pub walk_errors: Vec<String>,
}

/// Plans a cleanup pass over `config`'s rules (only `only_rule` when given).
pub fn plan(config: &Config, locations: &Locations, only_rule: Option<&str>) -> Plan {
    let reports: Vec<_> = config
        .sets
        .iter()
        .map(|set| walk::walk(set, &locations.state_dir))
        .collect();
    let coverage = Coverage::new(&reports);
    let protected = Protected {
        home: locations.home.clone(),
        roots: config
            .sets
            .iter()
            .flat_map(|s| s.roots.iter())
            .chain(config.rules.iter().flat_map(|r| r.roots.iter()))
            .cloned()
            .collect(),
        own: [locations.state_dir.clone(), locations.config_file.clone()]
            .into_iter()
            .chain(config.destinations.iter().filter_map(|d| {
                match Repository::parse(&d.repo, locations) {
                    Repository::Local(path) => Some(fs::canonicalize(&path).unwrap_or(path)),
                    Repository::Remote => None,
                }
            }))
            .collect(),
    };
    let open = OpenFiles::snapshot();
    let now = SystemTime::now();
    let mut plan = Plan {
        findings: Vec::new(),
        rule_errors: Vec::new(),
        walk_errors: reports.into_iter().flat_map(|r| r.errors).collect(),
    };
    for rule in config
        .rules
        .iter()
        .filter(|r| only_rule.is_none_or(|name| r.name == name))
    {
        let candidates = scan::scan(&rule.roots, &rule.table);
        match select(rule, candidates, locations, now) {
            Ok(selected) => plan
                .findings
                .extend(selected.into_iter().map(|(candidate, why)| {
                    let covered = coverage.covers(&candidate.path);
                    let verdict = verdict(&candidate, covered, &protected, &open, now);
                    finding(rule, candidate, why, covered, verdict)
                })),
            Err(e) => plan.rule_errors.push(format!("rule {}: {e:#}", rule.name)),
        }
    }
    plan
}

fn verdict(
    candidate: &Candidate,
    covered: bool,
    protected: &Protected,
    open: &Result<OpenFiles, String>,
    now: SystemTime,
) -> Verdict {
    let blocked = |guard, detail| Verdict::Blocked { guard, detail };
    if let Err(detail) = guards::g1(candidate, protected) {
        return blocked(Guard::G1, detail);
    }
    if covered {
        return Verdict::SuggestCovered;
    }
    if candidate.signature.is_none() {
        return Verdict::SuggestNoSignature;
    }
    let busy = match open {
        Ok(open) => open.g3(candidate),
        Err(e) => Err(e.clone()),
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
        path: candidate.path,
        why,
        verdict,
        detail,
    }
}

#[derive(Deserialize)]
struct Selected {
    path: String,
    #[serde(default)]
    why: Option<String>,
}

/// Runs the rule's `evaluate(entries, ctx)`; without one, every candidate is a finding.
/// A finding must name one of the entries the rule was given.
fn select(
    rule: &Rule,
    candidates: Vec<Candidate>,
    locations: &Locations,
    now: SystemTime,
) -> anyhow::Result<Vec<(Candidate, String)>> {
    let Some(function) = &rule.evaluate else {
        return Ok(candidates.into_iter().map(|c| (c, String::new())).collect());
    };
    let now_secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let selected: Vec<Selected> = config::call_rule(
        function,
        |module| {
            let heap = module.heap();
            let entries: Vec<Value> = candidates
                .iter()
                .map(|c| heap.alloc(entry_struct(heap, c, now)))
                .collect();
            let ctx = heap.alloc(AllocStruct([
                ("now", heap.alloc(now_secs)),
                (
                    "home",
                    heap.alloc(locations.home.to_string_lossy().as_ref()),
                ),
            ]));
            (heap.alloc(entries), ctx)
        },
        |result| {
            let json = result
                .to_json_value()
                .context("evaluate must return a list of findings")?;
            serde_json::from_value(json)
                .map_err(|e| anyhow!("evaluate must return a list of findings: {e}"))
        },
    )?;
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

fn entry_struct<'v>(
    heap: starlark::values::Heap<'v>,
    candidate: &Candidate,
    now: SystemTime,
) -> AllocStruct<[(&'static str, Value<'v>); 7]> {
    let idle_days = now
        .duration_since(candidate.measure.newest)
        .map_or(0, |d| d.as_secs() / 86_400);
    let text = |p: &std::path::Path| heap.alloc(p.to_string_lossy().as_ref());
    AllocStruct([
        ("path", text(&candidate.path)),
        (
            "name",
            text(candidate.path.file_name().unwrap_or_default().as_ref()),
        ),
        ("artifact", heap.alloc(candidate.artifact.as_str())),
        ("project", text(&candidate.project)),
        ("bytes", heap.alloc(candidate.measure.bytes)),
        ("idle_days", heap.alloc(idle_days)),
        (
            "signature",
            candidate
                .signature
                .as_deref()
                .map_or_else(Value::new_none, |s| heap.alloc(s)),
        ),
    ])
}
