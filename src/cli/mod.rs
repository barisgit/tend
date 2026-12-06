//! Command-line interface: parses arguments, calls the domain modules, formats results.
//!
//! Exit codes: 0 success; 1 failure or invalid config; 2 usage error; 3 a backup wrote a
//! snapshot but is incomplete; 75 a destination was skipped because another tend process (the
//! daemon) is working on it; 130 interrupted.

mod agent;
mod backup;
mod check;
mod check_config;
mod clean;
mod daemon;
pub(crate) mod output;
mod status;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::config::{self, Config};
use crate::locations::Locations;
use crate::state::StateDir;

/// Back up, inspect and clean the roots described in config.star.
#[derive(Parser)]
#[command(
    version,
    after_help = "Config: ~/.config/tend/config.star (see examples/config.star). \
                  State: ~/.local/state/tend/.\nRun `tend <command> --help` for examples."
)]
pub struct Cli {
    /// Config file to use instead of ~/.config/tend/config.star.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate config.star: types, references, roots; secrets and repositories as warnings.
    #[command(
        after_help = "Examples:\n  tend check-config\n  tend check-config --config examples/config.star --json"
    )]
    CheckConfig {
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Create the restic repository of a local-path destination.
    #[command(after_help = "Examples:\n  tend init scratch")]
    Init {
        /// Destination name from config.star.
        destination: String,
    },
    /// Back up one set (or every set) in the foreground, once per destination.
    #[command(
        after_help = "Examples:\n  tend backup\n  tend backup code\n  tend backup code --dest scratch"
    )]
    Backup {
        /// Backup set name; every set when omitted.
        set: Option<String>,
        /// Only this destination.
        #[arg(long, value_name = "NAME")]
        dest: Option<String>,
    },
    /// Show each (set, destination) and destination: state, ages, next due, what needs you.
    #[command(
        after_help = "Examples:\n  tend status\n  tend status --excluded\n  tend status --json"
    )]
    Status {
        /// List the largest excluded paths and the ignore line that decided each.
        #[arg(long)]
        excluded: bool,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Check a destination now: structure plus the next of 20 data buckets; sets or clears
    /// `damaged`. The daemon runs this weekly; run it after repairing a damaged repository.
    #[command(after_help = "Examples:\n  tend check scratch")]
    Check {
        /// Destination name from config.star.
        destination: String,
    },
    /// Run the scheduler in the foreground until SIGTERM or Ctrl-C: backups when due, forget,
    /// weekly prune and check, alerts. launchd runs it through `tend agent print`.
    #[command(
        after_help = "Examples:\n  tend daemon\n  tend daemon --config /tmp/tend-try/config.star"
    )]
    Daemon {
        /// Seconds between passes (tests and trials); real use keeps the default.
        #[arg(long, hide = true, value_name = "SECONDS", default_value_t = crate::daemon::DEFAULT_POLL.as_secs())]
        poll: u64,
        /// Seconds without restic progress before the watchdog kills a worker.
        #[arg(long, hide = true, value_name = "SECONDS", default_value_t = crate::daemon::DEFAULT_STALL.as_secs())]
        stall: u64,
    },
    /// Internal: one destination's due work, started by the daemon.
    #[command(hide = true)]
    Worker { destination: String },
    /// Internal: one cleanup pass, started by the daemon.
    #[command(hide = true)]
    CleanWorker {
        #[arg(long, value_enum)]
        trigger: crate::schedule::CleanTrigger,
    },
    /// The `LaunchAgent` that keeps `tend daemon` running.
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Clean once in the foreground: delete-mode rules' `would-delete` findings go through the
    /// quarantine and are removed; everything else is listed with the engine's verdict.
    /// `--dry-run` only plans.
    #[command(
        after_help = "Examples:\n  tend clean --dry-run\n  tend clean --dry-run --rule artifacts --json\n  tend clean\n  tend clean --rule artifacts --json\n\nExit: 0 done, 1 a rule failed or a removal was incomplete, 75 another tend process is cleaning."
    )]
    Clean {
        /// Plan only: show every finding and verdict; delete nothing.
        #[arg(long)]
        dry_run: bool,
        /// Only this rule.
        #[arg(long, value_name = "NAME")]
        rule: Option<String>,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Internal: one rule's evaluate function in a limited child process.
    #[command(hide = true)]
    RuleEval { rule: String },
    /// Internal: evaluates the config source on stdin in a limited child process.
    #[command(hide = true)]
    ConfigEval,
}

#[derive(Subcommand)]
enum AgentCommand {
    /// Print the `LaunchAgent` plist; install it yourself (see README). Installs nothing.
    #[command(
        after_help = "Examples:\n  tend agent print\n  tend agent print --program ~/.local/bin/tend > ~/Library/LaunchAgents/tend.daemon.plist"
    )]
    Print {
        /// The tend binary launchd starts. Keep it at a fixed path: Full Disk Access is
        /// granted per path.
        #[arg(long, value_name = "PATH", default_value = "~/.local/bin/tend")]
        program: String,
    },
}

/// Runs the parsed command and returns the process exit code.
pub fn run(cli: Cli) -> ExitCode {
    let locations = match Locations::from_env(cli.config) {
        Ok(locations) => locations,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let state = StateDir::new(locations.state_dir.clone());
    let result = match cli.command {
        Command::CheckConfig { json } => Ok(check_config::run(&locations, json)),
        Command::Init { destination } => {
            load(&locations).and_then(|c| backup::init(&c, &locations, &destination))
        }
        Command::Backup { set, dest } => load(&locations)
            .and_then(|c| backup::run(&c, &locations, &state, set.as_deref(), dest.as_deref())),
        Command::Status { excluded, json } => {
            load(&locations).and_then(|c| status::run(&c, &locations, &state, excluded, json))
        }
        Command::Check { destination } => {
            load(&locations).and_then(|c| check::run(&c, &locations, &state, &destination))
        }
        Command::Daemon { poll, stall } => daemon::run(&locations, &state, poll, stall),
        Command::Worker { destination } => {
            load(&locations).and_then(|c| daemon::worker(&c, &locations, &state, &destination))
        }
        Command::CleanWorker { trigger } => {
            load(&locations).and_then(|c| daemon::clean_worker(&c, &locations, &state, trigger))
        }
        Command::Agent(AgentCommand::Print { program }) => Ok(agent::print(&locations, &program)),
        Command::Clean {
            rule,
            dry_run,
            json,
        } => load(&locations)
            .and_then(|c| clean::run(&c, &locations, &state, rule.as_deref(), dry_run, json)),
        Command::RuleEval { rule } => {
            load_with(config::load_contained, &locations).and_then(|c| clean::serve_rule(&c, &rule))
        }
        Command::ConfigEval => {
            config::serve_probe(&locations, std::io::stdin().lock()).map(|()| ExitCode::SUCCESS)
        }
    };
    result.unwrap_or_else(|e| {
        eprintln!("error: {e:#}");
        ExitCode::FAILURE
    })
}

/// Loads the config for commands that need a valid one; errors go to stderr.
fn load(locations: &Locations) -> anyhow::Result<Config> {
    load_with(config::load, locations)
}

fn load_with(
    loader: fn(&Locations) -> Result<Config, Vec<crate::diagnostic::Diagnostic>>,
    locations: &Locations,
) -> anyhow::Result<Config> {
    loader(locations).map_err(|errors| {
        for error in &errors {
            eprintln!("{error}");
        }
        anyhow::anyhow!(
            "{} has {} error(s); run tend check-config",
            locations.config_file.display(),
            errors.len()
        )
    })
}
