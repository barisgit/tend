//! Command-line interface: parses arguments, calls the domain modules, formats results.
//!
//! Exit codes: 0 success; 1 failure or invalid config; 2 usage error; 3 a backup wrote a
//! snapshot but is incomplete; 75 a destination was skipped because another tend process (the
//! daemon) is working on it; 130 interrupted.

#[cfg_attr(target_os = "linux", path = "systemd.rs")]
mod agent;
mod archive;
mod backup;
mod browse;
mod check;
mod check_config;
mod clean;
mod daemon;
pub(crate) mod output;
mod remove;
mod status;
mod usage;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use anstyle::AnsiColor;
use clap::builder::Styles;
use clap::{ColorChoice, CommandFactory as _, Parser, Subcommand};

use crate::config::{self, Config};
use crate::locations::Locations;
use crate::state::StateDir;

/// Help in cargo's colours.
const HELP_STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().bold())
    .usage(AnsiColor::Green.on_default().bold())
    .literal(AnsiColor::Cyan.on_default().bold())
    .placeholder(AnsiColor::Cyan.on_default())
    .error(AnsiColor::Red.on_default().bold())
    .valid(AnsiColor::Cyan.on_default().bold())
    .invalid(AnsiColor::Yellow.on_default().bold());

/// Back up, inspect and clean the roots described in config.star.
#[derive(Parser)]
#[command(
    version,
    styles = HELP_STYLES,
    after_help = "Examples:\n  tend status\n  tend backup\n  tend clean --dry-run\n  tend status --json\n\n\
                  Config: ~/.config/tend/config.star (see examples/config.star). \
                  State: ~/.local/state/tend/.\nRun `tend <command> --help` for details and examples."
)]
pub struct Cli {
    /// Config file to use instead of ~/.config/tend/config.star.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Colour human output and help; auto colours a terminal unless `NO_COLOR` is set.
    #[arg(long, global = true, value_name = "WHEN", default_value = "auto")]
    color: ColorChoice,
    #[command(subcommand)]
    command: Option<Command>,
}

impl Cli {
    /// Parses the command line. Help and usage errors print while clap parses, before the
    /// parsed `--color` exists, so it is read from the raw arguments first.
    pub fn parse_args() -> Self {
        let args: Vec<OsString> = std::env::args_os().collect();
        if let Some(choice) = raw_color(&args) {
            apply_color(choice);
        }
        Self::parse_from(args)
    }
}

/// The last `--color WHEN` or `--color=WHEN` before `--`.
fn raw_color(args: &[OsString]) -> Option<ColorChoice> {
    let mut found = None;
    let mut args = args.iter().take_while(|a| *a != "--");
    while let Some(arg) = args.next() {
        let value = if arg == "--color" {
            args.next().and_then(|v| v.to_str())
        } else {
            arg.to_str().and_then(|a| a.strip_prefix("--color="))
        };
        if let Some(choice) =
            value.and_then(|v| <ColorChoice as clap::ValueEnum>::from_str(v, false).ok())
        {
            found = Some(choice);
        }
    }
    found
}

fn apply_color(choice: ColorChoice) {
    output::set_color(match choice {
        ColorChoice::Auto => anstream::ColorChoice::Auto,
        ColorChoice::Always => anstream::ColorChoice::Always,
        ColorChoice::Never => anstream::ColorChoice::Never,
    });
}

#[derive(Subcommand)]
enum Command {
    /// Preview or archive fully pushed repositories: the ones you name, or the inactive ones in
    /// opted-in backup sets.
    #[command(
        after_help = "Examples:\n  tend archive --dry-run --json\n  tend archive --apply\n  tend archive ~/code/demo --dry-run\n  tend archive ~/code/demo --apply\n\n\
                      Without PATH only sets with archive_after participate. A named project needs neither that nor to be inactive.\n\
                      Apply verifies every copy, then removes the checkout.\n\n\
                      Exit: 0 done, 1 an archive failed or a named project was refused by --apply, \
                      75 another tend process holds the cleanup or a destination."
    )]
    Archive {
        /// Repositories in a backup set to archive now.
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// Inspect local evidence without contacting remotes or changing repositories.
        #[arg(long, required_unless_present = "apply", conflicts_with = "apply")]
        dry_run: bool,
        /// Write and verify all archives, then replace eligible projects with .tend files.
        #[arg(long)]
        apply: bool,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Restore a verified archive beside its marker, never overwriting an existing path.
    #[command(after_help = "Example:\n  tend restore ~/code/demo.tend")]
    Restore {
        /// Path to a .tend marker.
        marker: PathBuf,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Back up one set (or every set) in the foreground, once per destination.
    #[command(
        after_help = "Examples:\n  tend backup\n  tend backup code\n  tend backup code --dest scratch --json\n\n\
                      Exit: 0 complete, 1 failed, 3 a snapshot was written but is incomplete, \
                      75 another tend process holds a destination, 130 interrupted."
    )]
    Backup {
        /// Backup set name; every set when omitted.
        set: Option<String>,
        /// Only this destination.
        #[arg(long, value_name = "NAME")]
        dest: Option<String>,
        /// Print the JSON envelope instead of text; progress stays on stderr.
        #[arg(long)]
        json: bool,
    },
    /// Show backups, upkeep and cleanup: state, ages, next due, what needs you.
    ///
    /// One row per (set, destination) and per destination; ages are computed now, so a stopped
    /// daemon still shows growing ages.
    #[command(
        after_help = "Examples:\n  tend status\n  tend status --excluded\n  tend status --included\n  tend status --json"
    )]
    Status {
        /// List the largest excluded paths and the ignore line that decided each.
        #[arg(long)]
        excluded: bool,
        /// List the folders holding the most backed-up bytes; each row leaves out its listed
        /// subfolders.
        #[arg(long)]
        included: bool,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Show where the disk space goes: what is big and what grew in the last week.
    ///
    /// Reads the last measurement of the roots that `usage(roots = [...])` names in config.star.
    /// The daemon measures every 6 hours.
    #[command(
        after_help = "Examples:\n  tend usage\n  tend usage --measure\n  tend usage --json\n\n\
                      Exit: 0 done, 1 not configured or the measurement failed, \
                      75 another tend process is measuring, 130 interrupted."
    )]
    Usage {
        /// Measure now instead of using the last measurement; can take minutes.
        #[arg(long)]
        measure: bool,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// List one level of a directory with sizes: what is in it, what grew, what cannot go.
    ///
    /// Sizes come from the last usage measurement; what that does not hold is measured now. Links
    /// are not followed, and folders macOS guards with a privacy prompt are not opened.
    #[command(
        after_help = "Examples:\n  tend browse\n  tend browse ~/code\n  tend browse ~/code --recorded --json\n\n\
                      Exit: 0 listed, 1 the directory cannot be listed."
    )]
    Browse {
        /// Directory to list; your home folder when omitted.
        dir: Option<PathBuf>,
        /// Answer at once with what the last usage measurement holds, without files and small
        /// directories.
        #[arg(long)]
        recorded: bool,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Remove files or directories you name: check first, then move them into tend's hold.
    ///
    /// `--dry-run` says what removing each path would mean and gives a token for it. The removal
    /// takes the token, checks again, and stops at a path that is no longer what the token saw.
    /// Nothing is deleted and no space is freed until `tend removed --purge`.
    #[command(
        after_help = "Examples:\n  tend remove ~/code/old --dry-run\n  tend remove ~/code/old --token TOKEN\n  tend remove ~/code/old ~/Films --accept --token TOKEN TOKEN --json\n\n\
                      Exit: 0 all held (or checked), 1 a path was not removed, \
                      75 another tend process is cleaning."
    )]
    Remove(remove::RemoveArgs),
    /// List what `tend remove` holds; restore it, or delete it for good.
    ///
    /// Items stay until you decide: neither cleanup nor the daemon touches them.
    #[command(
        after_help = "Examples:\n  tend removed\n  tend removed --restore ID\n  tend removed --purge ID ID --permanent\n\n\
                      Exit: 0 done, 1 an item was not restored or not wholly deleted, \
                      75 another tend process is cleaning."
    )]
    Removed(remove::RemovedArgs),
    /// Clean once in the foreground; `--dry-run` only plans.
    ///
    /// Delete-mode rules' `would-delete` findings go through the quarantine and are removed;
    /// everything else is listed with the engine's verdict. Suggest-only findings are folded into
    /// one line per verdict unless `--all` is given.
    #[command(
        after_help = "Examples:\n  tend clean --dry-run\n  tend clean --dry-run --all\n  tend clean --dry-run --rule artifacts --json\n  tend clean\n\n\
                      Exit: 0 done, 1 a rule failed or a removal was incomplete, 75 another tend process is cleaning."
    )]
    Clean {
        /// Plan only: show the findings and verdicts; delete nothing.
        #[arg(long)]
        dry_run: bool,
        /// Only this rule.
        #[arg(long, value_name = "NAME")]
        rule: Option<String>,
        /// List every finding, including suggest-only ones.
        #[arg(long)]
        all: bool,
        /// Print the JSON envelope instead of text; it always lists every finding.
        #[arg(long)]
        json: bool,
    },
    /// Check a destination and run its restore drill now; set or clear `damaged`.
    ///
    /// Checks the structure plus the next of 20 data buckets, then restores a random sample of
    /// each set's unchanged files and compares them byte for byte with the live files. The
    /// daemon runs both weekly; run this after repairing a damaged repository.
    #[command(
        after_help = "Examples:\n  tend check scratch\n  tend check scratch --json\n\n\
                      Exit: 0 the check passed and the drill passed or was inconclusive, \
                      1 damaged or either could not run, 75 busy, 130 interrupted."
    )]
    Check {
        /// Destination name from config.star.
        destination: String,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Create the restic repository of a local-path destination.
    #[command(after_help = "Examples:\n  tend init scratch\n  tend init scratch --json")]
    Init {
        /// Destination name from config.star.
        destination: String,
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Validate config.star; secret and repository problems are warnings.
    ///
    /// Checks types, references and roots.
    #[command(
        after_help = "Examples:\n  tend check-config\n  tend check-config --config examples/config.star --json"
    )]
    CheckConfig {
        /// Print the JSON envelope instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Run the scheduler in the foreground until SIGTERM or Ctrl-C.
    ///
    /// Backups when due, forget, weekly prune and check, alerts. See `tend agent print` for service setup.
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
    /// The user service that keeps `tend daemon` running.
    #[command(subcommand)]
    Agent(AgentCommand),
    #[command(flatten)]
    Internal(Internal),
}

/// What tend starts itself with.
#[derive(Subcommand)]
enum Internal {
    /// Internal: one destination's due work, started by the daemon.
    #[command(hide = true)]
    Worker { destination: String },
    /// Internal: one cleanup pass, started by the daemon.
    #[command(hide = true)]
    CleanWorker {
        #[arg(long, value_enum)]
        trigger: crate::schedule::CleanTrigger,
    },
    /// Internal: the daemon's disk usage worker.
    #[command(hide = true)]
    UsageWorker,
    /// Internal: one rule's evaluate function in a limited child process.
    #[command(hide = true)]
    RuleEval { rule: String },
    /// Internal: one command's due function in a limited child process.
    #[command(hide = true)]
    DueEval { command: String },
    /// Internal: evaluates the config source on stdin in a limited child process.
    #[command(hide = true)]
    ConfigEval,
}

#[derive(Subcommand)]
enum AgentCommand {
    /// Print a systemd user unit (Linux) or `LaunchAgent` plist (macOS). Installs nothing.
    #[command(
        after_help = "Examples:\n  tend agent print\n  tend agent print --program ~/.local/bin/tend"
    )]
    Print {
        /// Absolute path to the tend binary the service starts.
        #[arg(long, value_name = "PATH", default_value = "~/.local/bin/tend")]
        program: String,
    },
}

/// Runs the parsed command and returns the process exit code.
pub fn run(cli: Cli) -> ExitCode {
    apply_color(cli.color);
    let Some(command) = cli.command else {
        // No command is a question, not a mistake: answer with the help.
        let _ = Cli::command().print_help();
        return ExitCode::SUCCESS;
    };
    let locations = match Locations::from_env(cli.config) {
        Ok(locations) => locations,
        Err(e) => {
            output::error(format_args!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let state = StateDir::new(locations.state_dir.clone());
    let result = match command {
        Command::Archive {
            paths, apply, json, ..
        } => with_config(&locations, "archive", json, |c| {
            Ok(archive::run(c, &locations, &state, &paths, apply, json))
        }),
        Command::Restore { marker, json } => with_config(&locations, "restore", json, |c| {
            Ok(archive::restore(c, &locations, &state, &marker, json))
        }),
        Command::CheckConfig { json } => Ok(check_config::run(&locations, json)),
        Command::Init { destination, json } => with_config(&locations, "init", json, |c| {
            backup::init(c, &locations, &destination, json)
        }),
        Command::Backup { set, dest, json } => with_config(&locations, "backup", json, |c| {
            backup::run(c, &locations, &state, set.as_deref(), dest.as_deref(), json)
        }),
        Command::Status {
            excluded,
            included,
            json,
        } => with_config(&locations, "status", json, |c| {
            let lists = status::Lists { excluded, included };
            status::run(c, &locations, &state, lists, json)
        }),
        Command::Usage { measure, json } => with_config(&locations, "usage", json, |c| {
            Ok(usage::run(c, &locations, &state, measure, json))
        }),
        Command::Browse {
            dir,
            recorded,
            json,
        } => with_config(&locations, "browse", json, |c| {
            Ok(browse::run(
                c,
                &locations,
                &state,
                dir.as_deref(),
                recorded,
                json,
            ))
        }),
        Command::Remove(args) => with_config(&locations, "remove", args.json, |c| {
            Ok(remove::remove(c, &locations, &state, &args))
        }),
        Command::Removed(args) => Ok(remove::removed(&locations, &state, &args)),
        Command::Check { destination, json } => with_config(&locations, "check", json, |c| {
            check::run(c, &locations, &state, &destination, json)
        }),
        Command::Daemon { poll, stall } => daemon::run(&locations, &state, poll, stall),
        Command::Internal(command) => run_internal(command, &locations, &state),
        Command::Agent(AgentCommand::Print { program }) => Ok(agent::print(&locations, &program)),
        Command::Clean {
            rule,
            dry_run,
            all,
            json,
        } => with_config(&locations, "clean", json, |c| {
            let flags = clean::Flags { dry_run, all, json };
            clean::run(c, &locations, &state, rule.as_deref(), flags)
        }),
    };
    result.unwrap_or_else(|e| {
        output::error(format_args!("{e:#}"));
        ExitCode::FAILURE
    })
}

fn run_internal(
    command: Internal,
    locations: &Locations,
    state: &StateDir,
) -> anyhow::Result<ExitCode> {
    match command {
        Internal::Worker { destination } => {
            load(locations).and_then(|c| daemon::worker(&c, locations, state, &destination))
        }
        Internal::CleanWorker { trigger } => {
            load(locations).and_then(|c| daemon::clean_worker(&c, locations, state, trigger))
        }
        Internal::UsageWorker => {
            load(locations).and_then(|c| daemon::usage_worker(&c, locations, state))
        }
        Internal::RuleEval { rule } => {
            load_with(config::load_contained, locations).and_then(|c| clean::serve_rule(&c, &rule))
        }
        Internal::DueEval { command } => load_with(config::load_contained, locations)
            .and_then(|c| clean::serve_due(&c, &command)),
        Internal::ConfigEval => {
            config::serve_probe(locations, std::io::stdin().lock()).map(|()| ExitCode::SUCCESS)
        }
    }
}

fn with_config(
    locations: &Locations,
    command: &str,
    json: bool,
    run: impl FnOnce(&Config) -> anyhow::Result<ExitCode>,
) -> anyhow::Result<ExitCode> {
    if !json {
        return load(locations).and_then(|config| run(&config));
    }
    match config::load(locations) {
        Ok(config) => run(&config),
        Err(errors) => {
            output::print_json(command, false, &errors, ());
            Ok(ExitCode::FAILURE)
        }
    }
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
