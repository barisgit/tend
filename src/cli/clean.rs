//! `tend clean --dry-run`: the findings table and verdict counts.

use std::collections::BTreeMap;
use std::process::ExitCode;

use serde::Serialize;

use super::output::{self, Table};
use crate::clean::{self, Finding, Plan};
use crate::config::{Config, Mode};
use crate::diagnostic::Diagnostic;
use crate::locations::Locations;

#[derive(Serialize)]
struct Data<'a> {
    findings: &'a [Finding],
    totals: BTreeMap<&'static str, Total>,
    rule_errors: &'a [String],
    walk_errors: &'a [String],
}

#[derive(Serialize, Default, Clone, Copy)]
struct Total {
    count: usize,
    bytes: u64,
}

pub fn run(
    config: &Config,
    locations: &Locations,
    rule: Option<&str>,
    json: bool,
) -> anyhow::Result<ExitCode> {
    if let Some(name) = rule
        && !config.rules.iter().any(|r| r.name == name)
    {
        anyhow::bail!("no rule named {name}");
    }
    let mut plan = clean::plan(config, locations, rule);
    plan.findings.sort_by(|a, b| {
        a.verdict
            .label()
            .cmp(b.verdict.label())
            .then(b.bytes.cmp(&a.bytes))
    });
    let totals = totals(&plan);
    if json {
        let data = Data {
            findings: &plan.findings,
            totals,
            rule_errors: &plan.rule_errors,
            walk_errors: &plan.walk_errors,
        };
        output::print_json(
            "clean",
            plan.rule_errors.is_empty(),
            &Vec::<Diagnostic>::new(),
            data,
        );
    } else {
        print_plan(config, &plan, &totals, locations);
    }
    Ok(if plan.rule_errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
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

fn print_plan(
    config: &Config,
    plan: &Plan,
    totals: &BTreeMap<&'static str, Total>,
    locations: &Locations,
) {
    let mut table = Table::new(
        vec!["PATH", "SIZE", "RULE", "COVERAGE", "VERDICT", "DETAIL"],
        vec![1],
    );
    for finding in &plan.findings {
        let path = finding.path.strip_prefix(&locations.home).map_or_else(
            |_| finding.path.display().to_string(),
            |p| format!("~/{}", p.display()),
        );
        table.row(vec![
            path,
            output::bytes(finding.bytes),
            format!("{}/{}", finding.rule, finding.artifact),
            if finding.covered {
                "covered"
            } else {
                "uncovered"
            }
            .to_owned(),
            finding.verdict.label().to_owned(),
            finding
                .detail
                .clone()
                .unwrap_or_else(|| finding.why.clone()),
        ]);
    }
    print!("{}", table.render());
    println!();
    for (label, total) in totals {
        println!(
            "{label:<22} {:>5}  {:>10}",
            total.count,
            output::bytes(total.bytes)
        );
    }
    for rule in &config.rules {
        if rule.mode == Mode::Suggest {
            println!(
                "rule {} is mode = \"suggest\": would-delete shows what mode = \"delete\" would remove.",
                rule.name
            );
        }
    }
    println!("Dry run: nothing was deleted (this version cannot delete).");
    for error in &plan.rule_errors {
        eprintln!("error: {error}");
    }
    if !plan.walk_errors.is_empty() {
        eprintln!(
            "{} walk problem(s) while computing coverage; see tend status --excluded (first: {})",
            plan.walk_errors.len(),
            plan.walk_errors[0]
        );
    }
}
