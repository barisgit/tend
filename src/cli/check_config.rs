//! `tend check-config`.

use std::process::ExitCode;

use serde::Serialize;

use super::output;
use crate::config;
use crate::diagnostic::Severity;
use crate::locations::Locations;

#[derive(Serialize)]
struct Summary {
    config: String,
    machine: Option<String>,
    destinations: usize,
    sets: usize,
    rules: usize,
}

pub fn run(locations: &Locations, json: bool) -> ExitCode {
    let mut summary = Summary {
        config: locations.config_file.display().to_string(),
        machine: None,
        destinations: 0,
        sets: 0,
        rules: 0,
    };
    let diagnostics = match config::load(locations) {
        Ok(config) => {
            summary.machine = Some(config.machine.clone());
            summary.destinations = config.destinations.len();
            summary.sets = config.sets.len();
            summary.rules = config.rules.len();
            config::check(&config, locations)
        }
        Err(errors) => errors,
    };
    let ok = !diagnostics.iter().any(|d| d.severity == Severity::Error);
    if json {
        output::print_json("check-config", ok, &diagnostics, &summary);
    } else {
        for diagnostic in &diagnostics {
            eprintln!("{diagnostic}");
        }
        if ok {
            println!(
                "{}: valid (machine {}, {} destination(s), {} set(s), {} rule(s), {} warning(s))",
                summary.config,
                summary.machine.as_deref().unwrap_or("?"),
                summary.destinations,
                summary.sets,
                summary.rules,
                diagnostics.len()
            );
        } else {
            eprintln!("{}: invalid", summary.config);
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
