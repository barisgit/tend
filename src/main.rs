//! tend: restic backups, cleanup of rebuildable clutter and repository upkeep.
//!
//! Composition root: parses the command line and hands it to the CLI layer.

mod archive;
mod backup;
mod browse;
mod clean;
mod cli;
mod config;
mod daemon;
mod diagnostic;
mod disk;
mod drill;
mod locations;
mod loss;
mod presence;
mod projects;
mod remove;
mod restic;
mod schedule;
mod scratch;
mod state;
mod upkeep;
mod usage;
mod walk;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::run(cli::Cli::parse_args())
}
