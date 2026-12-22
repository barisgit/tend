//! `tend clean`: the findings table, verdict counts and command runs; without `--dry-run`,
//! also what it removed and ran. Suggest-only findings fold into their verdict's count unless
//! `--all` is given. The internal `tend rule-eval` serves one rule's `evaluate` to its parent.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::process::ExitCode;

use anstyle::Style;
use jiff::Timestamp;
use serde::Serialize;

use super::backup::{self, BUSY};
use super::output::{self, BAD, GOOD, MUTED, Table, WARN, paint};
use crate::clean::{
    self, Action, ActionResult, Busy, Finding, Plan, Ran, RuleError, Run, RunResult, RunVerdict,
    Verdict,
};
use crate::config::{Config, Mode, Scan};
use crate::disk;
use crate::locations::Locations;
use crate::state::StateDir;

#[derive(Serialize)]
struct Data<'a> {
    dry_run: bool,
    low_disk: bool,
    findings: &'a [Finding],
    /// Every declared command, with the argv and verdict.
    runs: &'a [Run],
    totals: BTreeMap<&'static str, Total>,
    rule_errors: &'a [RuleError],
    walk_errors: &'a [String],
    /// What a real pass did; empty for a dry run.
    actions: &'a [Action],
    /// Intents an interrupted pass left, resolved before planning.
    recovered: &'a [Action],
    /// Allocated bytes removed, "up to": clones and hard links share blocks.
    freed_bytes: u64,
    /// Commands a real pass ran; empty for a dry run.
    ran: &'a [Ran],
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
    let (mut plan, recovered, actions, ran) = if dry_run {
        let free = disk::free_bytes(&locations.home);
        let plan = clean::plan(config, locations, rule, free);
        (plan, vec![], vec![], vec![])
    } else {
        match clean::run(config, locations, state, rule, "manual", &mut || {}) {
            Ok(report) => (report.plan, report.recovered, report.actions, report.ran),
            Err(e) if e.is::<Busy>() => {
                eprintln!("tend clean: {e}; try again when it ends");
                if json {
                    let data = Data {
                        dry_run,
                        low_disk: false,
                        findings: &[],
                        runs: &[],
                        totals: BTreeMap::new(),
                        rule_errors: &[],
                        walk_errors: &[],
                        actions: &[],
                        recovered: &[],
                        freed_bytes: 0,
                        ran: &[],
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
    let ok = succeeded(&plan, &actions, &recovered, &ran);
    if json {
        let data = Data {
            dry_run,
            low_disk: plan.low_disk,
            findings: &plan.findings,
            runs: &plan.runs,
            totals: totals(&plan),
            rule_errors: &plan.rule_errors,
            walk_errors: &plan.walk_errors,
            freed_bytes: actions.iter().chain(&recovered).map(|a| a.freed).sum(),
            actions: &actions,
            recovered: &recovered,
            ran: &ran,
            skipped: None,
        };
        output::print_json("clean", ok, &[], data);
    } else {
        print_plan(config, &plan, locations, all);
        print_runs(&plan.runs);
        if dry_run {
            println!("Dry run: nothing was deleted or run.");
        } else {
            print_actions(&recovered, &actions, &ran, state, locations);
        }
        print_problems(&plan);
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `tend due-eval <command>`: reads the request on stdin, prints `true` or `false`.
pub fn serve_due(config: &Config, command: &str) -> anyhow::Result<ExitCode> {
    let due = clean::serve_due(config, command, std::io::stdin().lock())?;
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &due)?;
    stdout.flush()?;
    Ok(ExitCode::SUCCESS)
}

/// `tend rule-eval <rule>`: reads the request on stdin, prints the findings as JSON.
pub fn serve_rule(config: &Config, rule: &str) -> anyhow::Result<ExitCode> {
    let selected = clean::serve_rule(config, rule, std::io::stdin().lock())?;
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &selected)?;
    stdout.flush()?;
    Ok(ExitCode::SUCCESS)
}

/// No rule, removal, command run or `due` failed.
fn succeeded(plan: &Plan, actions: &[Action], recovered: &[Action], ran: &[Ran]) -> bool {
    let removals = actions
        .iter()
        .chain(recovered)
        .all(|a| !matches!(a.result, ActionResult::Failed | ActionResult::Partial));
    plan.rule_errors.is_empty()
        && removals
        && ran.iter().all(|r| r.result == RunResult::Done)
        && plan.runs.iter().all(|r| r.verdict != RunVerdict::Error)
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
        let gib = disk::LOW_DISK_BYTES >> 30;
        let warning = format!("Free space is below {gib} GiB: rules see ctx.low_disk.");
        println!("{}", paint(WARN, warning));
    }
    for rule in &config.rules {
        let note = match (&rule.scan, rule.mode) {
            (Scan::Children, _) => "lists a directory's children: tend only suggests them.",
            (Scan::Artifacts(_), Mode::Suggest) => {
                "is mode = \"suggest\": would-delete shows what mode = \"delete\" would remove."
            }
            (Scan::Artifacts(_), Mode::Delete) => continue,
        };
        println!("{}", paint(MUTED, format!("rule {} {note}", rule.name)));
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
    ran: &[Ran],
    state: &StateDir,
    locations: &Locations,
) {
    print_ran(ran);
    let all: Vec<&Action> = recovered.iter().chain(actions).collect();
    if all.is_empty() {
        if ran.is_empty() {
            println!("Nothing to delete: no rule in mode = \"delete\" has a would-delete finding.");
        }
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

/// The declared commands, with the argv that runs (or would).
fn print_runs(runs: &[Run]) {
    if runs.is_empty() {
        return;
    }
    let now = Timestamp::now();
    let mut table = Table::new(vec!["COMMAND", "MODE", "VERDICT", "ARGV", "DETAIL"], vec![]);
    for run in runs {
        let style = match run.verdict {
            RunVerdict::WouldRun => WARN,
            RunVerdict::NotDue => MUTED,
            RunVerdict::Blocked | RunVerdict::Unknown | RunVerdict::Error => BAD,
        };
        let detail = match (run.not_before, &run.detail) {
            (Some(at), Some(detail)) => {
                format!("{detail}, {}", super::status::until(Some(at), now))
            }
            (None, Some(detail)) => output::headline(detail).to_owned(),
            (Some(at), None) => super::status::until(Some(at), now),
            (None, None) => String::new(),
        };
        table.row(vec![
            run.command.clone(),
            run.mode.as_str().to_owned(),
            paint(style, run.verdict.label()),
            run.argv.join(" "),
            detail,
        ]);
    }
    println!();
    print!("{}", table.render());
}

fn print_ran(ran: &[Ran]) {
    if ran.is_empty() {
        return;
    }
    let mut table = Table::new(
        vec!["COMMAND", "FREED (ABOUT)", "RESULT", "LEDGER ID", "DETAIL"],
        vec![1],
    );
    for run in ran {
        let style = match run.result {
            RunResult::Done => GOOD,
            RunResult::Failed | RunResult::TimedOut | RunResult::Interrupted => BAD,
        };
        table.row(vec![
            run.command.clone(),
            freed_about(run.freed_about),
            paint(style, run.result.label()),
            run.id.clone().unwrap_or_default(),
            run.detail.clone().unwrap_or_default(),
        ]);
    }
    println!();
    print!("{}", table.render());
}

/// The change in free space around a run, or `?` when free space could not be read.
pub fn freed_about(freed: Option<i64>) -> String {
    match freed {
        None => "?".to_owned(),
        Some(n) if n < 0 => format!("-{}", output::bytes(n.unsigned_abs())),
        Some(n) => output::bytes(n.unsigned_abs()),
    }
}

fn print_problems(plan: &Plan) {
    for error in &plan.rule_errors {
        output::error(format_args!("rule {}: {}", error.rule, error.error));
    }
    for run in plan.runs.iter().filter(|r| r.verdict == RunVerdict::Error) {
        let error = run.detail.as_deref().unwrap_or_default();
        output::error(format_args!("command {}: due failed: {error}", run.command));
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
