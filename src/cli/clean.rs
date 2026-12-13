//! `tend clean`: the findings table and verdict counts; without `--dry-run`, also what it
//! removed. Suggest-only findings fold into their verdict's count unless `--all` is given. The
//! internal `tend rule-eval` serves one rule's `evaluate` to its parent.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::process::ExitCode;

use anstyle::Style;
use serde::Serialize;

use super::backup::{self, BUSY};
use super::output::{self, BAD, GOOD, MUTED, Table, WARN, paint};
use crate::clean::{self, Action, ActionResult, Busy, Finding, Plan, RuleError, Verdict};
use crate::config::{Config, Mode};
use crate::disk;
use crate::locations::Locations;
use crate::state::StateDir;

#[derive(Serialize)]
struct Data<'a> {
    dry_run: bool,
    low_disk: bool,
    findings: &'a [Finding],
    totals: BTreeMap<&'static str, Total>,
    rule_errors: &'a [RuleError],
    walk_errors: &'a [String],
    /// What a real pass did; empty for a dry run.
    actions: &'a [Action],
    /// Intents an interrupted pass left, resolved before planning.
    recovered: &'a [Action],
    /// Allocated bytes removed, "up to": clones and hard links share blocks.
    freed_bytes: u64,
    /// Why the pass did not run: another tend process is cleaning. Absent when it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<String>,
}

#[derive(Serialize, Default, Clone, Copy)]
struct Total {
    count: usize,
    bytes: u64,
}

/// The command-line flags that shape a run and its report.
#[derive(Clone, Copy)]
pub struct Flags {
    pub dry_run: bool,
    /// List suggest-only findings one by one.
    pub all: bool,
    pub json: bool,
}

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    rule: Option<&str>,
    flags: Flags,
) -> anyhow::Result<ExitCode> {
    let Flags { dry_run, all, json } = flags;
    if let Some(name) = rule
        && !config.rules.iter().any(|r| r.name == name)
    {
        anyhow::bail!("no rule named {name}");
    }
    let (mut plan, recovered, actions) = if dry_run {
        let free = disk::free_bytes(&locations.home);
        (clean::plan(config, locations, rule, free), vec![], vec![])
    } else {
        match clean::run(config, locations, state, rule, "manual", &mut || {}) {
            Ok(report) => (report.plan, report.recovered, report.actions),
            Err(e) if e.is::<Busy>() => {
                eprintln!("tend clean: {e}; try again when it ends");
                if json {
                    let data = Data {
                        dry_run,
                        low_disk: false,
                        findings: &[],
                        totals: BTreeMap::new(),
                        rule_errors: &[],
                        walk_errors: &[],
                        actions: &[],
                        recovered: &[],
                        freed_bytes: 0,
                        skipped: Some(e.to_string()),
                    };
                    output::print_json("clean", false, &[backup::busy(e.to_string())], data);
                }
                return Ok(ExitCode::from(BUSY));
            }
            Err(e) => return Err(e),
        }
    };
    plan.findings.sort_by(|a, b| {
        a.verdict
            .label()
            .cmp(b.verdict.label())
            .then(b.bytes.cmp(&a.bytes))
    });
    let failed = actions
        .iter()
        .chain(&recovered)
        .any(|a| matches!(a.result, ActionResult::Failed | ActionResult::Partial));
    let ok = plan.rule_errors.is_empty() && !failed;
    if json {
        let data = Data {
            dry_run,
            low_disk: plan.low_disk,
            findings: &plan.findings,
            totals: totals(&plan),
            rule_errors: &plan.rule_errors,
            walk_errors: &plan.walk_errors,
            freed_bytes: actions.iter().chain(&recovered).map(|a| a.freed).sum(),
            actions: &actions,
            recovered: &recovered,
            skipped: None,
        };
        output::print_json("clean", ok, &[], data);
    } else {
        print_plan(config, &plan, locations, all);
        if dry_run {
            println!("Dry run: nothing was deleted.");
        } else {
            print_actions(&recovered, &actions, state, locations);
        }
        print_problems(&plan);
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `tend rule-eval <rule>`: reads the request on stdin, prints the findings as JSON.
pub fn serve_rule(config: &Config, rule: &str) -> anyhow::Result<ExitCode> {
    let selected = clean::serve_rule(config, rule, std::io::stdin().lock())?;
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &selected)?;
    stdout.flush()?;
    Ok(ExitCode::SUCCESS)
}

fn totals(plan: &Plan) -> BTreeMap<&'static str, Total> {
    let mut totals: BTreeMap<&'static str, Total> = BTreeMap::new();
    for finding in &plan.findings {
        let total = totals.entry(finding.verdict.label()).or_default();
        total.count += 1;
        total.bytes += finding.bytes;
    }
    totals
}

fn suggest_only(verdict: &Verdict) -> bool {
    matches!(
        verdict,
        Verdict::SuggestCovered | Verdict::SuggestNoSignature
    )
}

fn verdict_style(verdict: &Verdict) -> Style {
    match verdict {
        Verdict::WouldDelete => WARN,
        Verdict::Blocked { .. } => BAD,
        Verdict::SuggestCovered | Verdict::SuggestNoSignature => MUTED,
    }
}

fn print_plan(config: &Config, plan: &Plan, locations: &Locations, all: bool) {
    if plan.findings.is_empty() {
        println!("No findings.");
    }
    let shown: Vec<&Finding> = plan
        .findings
        .iter()
        .filter(|f| all || !suggest_only(&f.verdict))
        .collect();
    if !shown.is_empty() {
        let mut table = Table::new(
            vec!["PATH", "SIZE", "RULE", "COVERAGE", "VERDICT", "DETAIL"],
            vec![1],
        );
        for finding in shown {
            table.row(vec![
                short(&finding.path, locations),
                output::bytes(finding.bytes),
                format!("{}/{}", finding.rule, finding.artifact),
                if finding.covered {
                    "covered"
                } else {
                    "uncovered"
                }
                .to_owned(),
                paint(verdict_style(&finding.verdict), finding.verdict.label()),
                finding
                    .detail
                    .clone()
                    .unwrap_or_else(|| finding.why.clone()),
            ]);
        }
        print!("{}", table.render());
        println!();
    }
    let mut folded = 0;
    for (label, total) in totals(plan) {
        // Findings are sorted by verdict, then size: the first is the largest.
        let Some(largest) = plan.findings.iter().find(|f| f.verdict.label() == label) else {
            continue;
        };
        let mut line = format!(
            "{} {:>5}  {:>10}",
            paint(verdict_style(&largest.verdict), format!("{label:<22}")),
            total.count,
            output::bytes(total.bytes)
        );
        if !all && suggest_only(&largest.verdict) {
            folded += total.count;
            let _ = write!(line, "  largest {}", short(&largest.path, locations));
        }
        println!("{line}");
    }
    if folded > 0 {
        println!(
            "{}",
            paint(
                MUTED,
                format!("{folded} suggest-only finding(s) not listed; --all lists them.")
            )
        );
    }
    if plan.low_disk {
        println!(
            "{}",
            paint(WARN, "Free space is below 20 GiB: rules see ctx.low_disk.")
        );
    }
    for rule in &config.rules {
        if rule.mode == Mode::Suggest {
            println!(
                "{}",
                paint(
                    MUTED,
                    format!(
                        "rule {} is mode = \"suggest\": would-delete shows what mode = \"delete\" would remove.",
                        rule.name
                    )
                )
            );
        }
    }
}

fn result_style(result: ActionResult) -> Style {
    match result {
        ActionResult::Removed => GOOD,
        ActionResult::Restored | ActionResult::Held => WARN,
        ActionResult::Partial | ActionResult::Failed => BAD,
    }
}

fn print_actions(
    recovered: &[Action],
    actions: &[Action],
    state: &StateDir,
    locations: &Locations,
) {
    let all: Vec<&Action> = recovered.iter().chain(actions).collect();
    if all.is_empty() {
        println!("Nothing to delete: no rule in mode = \"delete\" has a would-delete finding.");
        return;
    }
    let mut table = Table::new(
        vec!["PATH", "FREED", "RESULT", "LEDGER ID", "DETAIL"],
        vec![1],
    );
    for action in &all {
        table.row(vec![
            short(&action.path, locations),
            output::bytes(action.freed),
            paint(result_style(action.result), action.result.label()),
            action.id.clone(),
            action.detail.clone().unwrap_or_default(),
        ]);
    }
    println!();
    print!("{}", table.render());
    let removed = all
        .iter()
        .filter(|a| matches!(a.result, ActionResult::Removed | ActionResult::Partial))
        .count();
    let freed: u64 = all.iter().map(|a| a.freed).sum();
    println!(
        "Removed {removed}, freed up to {}. Ledger: {}",
        output::bytes(freed),
        short(&state.ledger_file(), locations)
    );
}

fn print_problems(plan: &Plan) {
    for error in &plan.rule_errors {
        output::error(format_args!("rule {}: {}", error.rule, error.error));
    }
    if !plan.walk_errors.is_empty() {
        eprintln!(
            "{} walk problem(s) while computing coverage; see tend status --excluded (first: {})",
            plan.walk_errors.len(),
            plan.walk_errors[0]
        );
    }
}

fn short(path: &std::path::Path, locations: &Locations) -> String {
    path.strip_prefix(&locations.home).map_or_else(
        |_| path.display().to_string(),
        |p| format!("~/{}", p.display()),
    )
}
