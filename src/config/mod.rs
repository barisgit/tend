//! `config.star`: machine, destinations, backup sets, cleanup rules and their commands.
//!
//! `load` evaluates the file and returns a validated [`Config`] or every error found.
//! `check` adds the environment warnings `tend check-config` reports; root, secret and repository
//! problems are warnings.

mod builtins;
mod check;
mod command;
pub mod contained;
mod eval;
mod policy;
mod store;

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use ignore::gitignore::GitignoreBuilder;
use jiff::SignedDuration;
use serde::Deserialize;

use crate::diagnostic::{Code, Diagnostic};
use crate::locations::Locations;

pub use check::check;
pub use command::{DEFAULT_TIMEOUT, DeclaredCommand};
pub(crate) use eval::{RuleFunction, call as call_rule};
pub use policy::{DEFAULT_EVERY, Keep, parse_duration};

/// A validated configuration: names are unique, references resolve, roots exist and are
/// canonical.
#[derive(Debug)]
pub struct Config {
    /// Identity passed to restic as `--host`, never the OS hostname.
    pub machine: String,
    pub destinations: Vec<Destination>,
    pub sets: Vec<BackupSet>,
    pub commands: Vec<DeclaredCommand>,
    pub rules: Vec<Rule>,
}

/// One restic repository, how to unlock it, its backup interval and retention.
#[derive(Debug, Clone)]
pub struct Destination {
    pub name: String,
    pub repo: String,
    pub password: Password,
    /// Backup interval: a set is due when its last snapshot here is this old.
    pub every: SignedDuration,
    /// What `restic forget` keeps per (machine, set) after a complete backup.
    pub keep: Keep,
}

/// A secret reference, never the secret itself.
#[derive(Debug, Clone)]
pub enum Password {
    Keychain { service: String },
    File { path: String },
}

/// Roots walked with one filter and backed up to each destination in `to`.
#[derive(Debug, Clone)]
pub struct BackupSet {
    pub name: String,
    /// Canonical absolute directories.
    pub roots: Vec<PathBuf>,
    /// Gitignore-syntax lines relative to each root; they can only drop paths.
    pub exclude: Vec<String>,
    pub to: Vec<String>,
}

/// A cleanup rule: artifact-table candidates under `roots`, optionally filtered by `evaluate`,
/// which may also ask for declared commands.
pub struct Rule {
    pub name: String,
    pub roots: Vec<PathBuf>,
    pub table: Vec<Artifact>,
    pub mode: Mode,
    /// Process names (executable or script basename) that block every action of the rule.
    pub unless_running: Vec<String>,
    pub evaluate: Option<RuleFunction>,
}

impl fmt::Debug for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rule")
            .field("name", &self.name)
            .field("roots", &self.roots)
            .field("mode", &self.mode)
            .field("unless_running", &self.unless_running)
            .field("has_evaluate", &self.evaluate.is_some())
            .finish_non_exhaustive()
    }
}

/// One artifact-table row.
#[derive(Debug, Clone, Deserialize)]
pub struct Artifact {
    pub name: String,
    pub dirs: Vec<String>,
    pub markers: Vec<String>,
    /// Files the build tool writes inside the candidate; one must be present.
    pub signatures: Vec<String>,
}

/// A rule's consent to unattended deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Suggest,
    Delete,
}

impl Config {
    pub fn destination(&self, name: &str) -> Option<&Destination> {
        self.destinations.iter().find(|d| d.name == name)
    }

    pub fn set(&self, name: &str) -> Option<&BackupSet> {
        self.sets.iter().find(|s| s.name == name)
    }

    pub fn command(&self, name: &str) -> Option<&DeclaredCommand> {
        self.commands.iter().find(|c| c.name == name)
    }
}

/// Reads, evaluates and validates the config file; `Err` holds every error found. The file
/// is first evaluated in a contained child (`tend config-eval`), so a runaway config stops at
/// `contained`'s limits instead of hanging or exhausting this process.
pub fn load(locations: &Locations) -> Result<Config, Vec<Diagnostic>> {
    let source = read(locations)?;
    let args = [
        OsStr::new("--config"),
        locations.config_file.as_os_str(),
        OsStr::new("config-eval"),
    ];
    let failure = match contained::run(&args, source.clone().into_bytes()) {
        Ok(answer) if answer.success => None,
        Ok(answer) => Some(answer.error()),
        Err(why) => Some(format!("evaluating the config {why}")),
    };
    if let Some(error) = failure {
        return Err(vec![Diagnostic::error(Code::Starlark, error)]);
    }
    evaluate(locations, source)
}

/// [`load`] without the contained first pass, for a process that is itself contained.
pub fn load_contained(locations: &Locations) -> Result<Config, Vec<Diagnostic>> {
    evaluate(locations, read(locations)?)
}

/// The `tend config-eval` child: evaluates the source on `input`.
pub fn serve_probe(locations: &Locations, mut input: impl std::io::Read) -> anyhow::Result<()> {
    let mut source = String::new();
    input.read_to_string(&mut source)?;
    eval::evaluate(&locations.config_file.display().to_string(), source).map(drop)
}

fn read(locations: &Locations) -> Result<String, Vec<Diagnostic>> {
    let path = &locations.config_file;
    fs::read_to_string(path).map_err(|e| {
        vec![
            Diagnostic::error(
                Code::ConfigUnreadable,
                format!("cannot read {}: {e}", path.display()),
            )
            .hint("create it from examples/config.star, or pass --config PATH"),
        ]
    })
}

fn evaluate(locations: &Locations, source: String) -> Result<Config, Vec<Diagnostic>> {
    let label = locations.config_file.display().to_string();
    let declarations = eval::evaluate(&label, source)
        .map_err(|e| vec![Diagnostic::error(Code::Starlark, format!("{e:#}"))])?;
    Validator::new(locations).validate(declarations)
}

struct Validator<'a> {
    locations: &'a Locations,
    errors: Vec<Diagnostic>,
}

impl<'a> Validator<'a> {
    fn new(locations: &'a Locations) -> Self {
        Self {
            locations,
            errors: Vec::new(),
        }
    }

    fn validate(mut self, declarations: eval::Declarations) -> Result<Config, Vec<Diagnostic>> {
        let machine = declarations.machine.unwrap_or_default();
        if machine.trim().is_empty() {
            self.errors.push(
                Diagnostic::error(Code::MachineMissing, "`machine` is not set")
                    .hint("add a line such as: machine = \"mbp\""),
            );
        }
        let destinations = self.destinations(declarations.destinations);
        let sets = self.sets(declarations.sets, &destinations);
        let commands = self.commands(declarations.commands);
        let rules = self.rules(declarations.rules);
        if self.errors.is_empty() {
            Ok(Config {
                machine,
                destinations,
                sets,
                commands,
                rules,
            })
        } else {
            Err(self.errors)
        }
    }

    fn destinations(&mut self, decls: Vec<eval::DestinationDecl>) -> Vec<Destination> {
        self.unique("destination", decls.iter().map(|d| d.name.as_str()));
        decls
            .into_iter()
            .map(|d| {
                if let Password::Keychain { service } = &d.password
                    && (service.is_empty() || service.contains(['\'', '"', '\\']))
                {
                    self.errors.push(Diagnostic::error(
                        Code::InvalidPassword,
                        format!("destination {}: keychain service must be non-empty and contain no quotes or backslashes", d.name),
                    ));
                }
                let every = self.every(&d.name, d.every.as_deref());
                let keep = self.keep(&d.name, d.keep.as_ref());
                Destination {
                    name: d.name,
                    repo: d.repo,
                    password: d.password,
                    every,
                    keep,
                }
            })
            .collect()
    }

    fn every(&mut self, destination: &str, every: Option<&str>) -> SignedDuration {
        let Some(text) = every else {
            return DEFAULT_EVERY;
        };
        parse_duration(text).unwrap_or_else(|| {
            self.errors.push(
                Diagnostic::error(
                    Code::InvalidEvery,
                    format!("destination {destination}: every = {text:?} is not a duration"),
                )
                .hint("write a whole number and one unit: \"24h\", \"90m\", \"7d\""),
            );
            DEFAULT_EVERY
        })
    }

    fn keep(&mut self, destination: &str, keep: Option<&eval::KeepDecl>) -> Keep {
        let Some(decl) = keep else {
            return Keep::DEFAULT;
        };
        let mut problem = None;
        let mut count = |value: i32| {
            u32::try_from(value).unwrap_or_else(|_| {
                problem = Some("counts must not be negative".to_owned());
                0
            })
        };
        let (daily, weekly, monthly) = (count(decl.daily), count(decl.weekly), count(decl.monthly));
        let within_hours = if decl.within.is_empty() {
            0
        } else {
            parse_duration(&decl.within)
                .filter(|d| d.as_secs() % 3600 == 0)
                .and_then(|d| u32::try_from(d.as_hours()).ok())
                .unwrap_or_else(|| {
                    problem = Some(format!(
                        "within = {:?} must be whole hours or days, such as \"48h\"",
                        decl.within
                    ));
                    0
                })
        };
        let keep = Keep {
            within_hours,
            daily,
            weekly,
            monthly,
        };
        if problem.is_none() && keep.is_empty() {
            problem = Some(
                "keeps nothing; set at least one of within, daily, weekly, monthly".to_owned(),
            );
        }
        if let Some(problem) = problem {
            self.errors.push(Diagnostic::error(
                Code::InvalidKeep,
                format!("destination {destination}: keep {problem}"),
            ));
        }
        keep
    }

    fn sets(&mut self, decls: Vec<eval::SetDecl>, destinations: &[Destination]) -> Vec<BackupSet> {
        self.unique("backup set", decls.iter().map(|s| s.name.as_str()));
        decls
            .into_iter()
            .map(|set| {
                if set.to.is_empty() {
                    self.errors.push(Diagnostic::error(
                        Code::NoDestination,
                        format!("backup set {} has no destination in `to`", set.name),
                    ));
                }
                for name in &set.to {
                    if !destinations.iter().any(|d| &d.name == name) {
                        self.errors.push(Diagnostic::error(
                            Code::UnknownDestination,
                            format!("backup set {} names unknown destination {name}", set.name),
                        ));
                    }
                }
                let roots = self.roots(&format!("backup set {}", set.name), &set.roots);
                self.outside_quarantine(&set.name, &roots);
                self.excludes(&set.name, &set.exclude);
                BackupSet {
                    name: set.name,
                    roots,
                    exclude: set.exclude,
                    to: set.to,
                }
            })
            .collect()
    }

    fn rules(&mut self, decls: Vec<eval::RuleDecl>) -> Vec<Rule> {
        self.unique("rule", decls.iter().map(|r| r.name.as_str()));
        decls
            .into_iter()
            .map(|rule| {
                let mode = match rule.mode.as_str() {
                    "delete" => Mode::Delete,
                    "suggest" => Mode::Suggest,
                    other => {
                        self.errors.push(Diagnostic::error(
                            Code::InvalidMode,
                            format!(
                                "rule {}: mode must be \"suggest\" or \"delete\", got {other:?}",
                                rule.name
                            ),
                        ));
                        Mode::Suggest
                    }
                };
                for row in &rule.table {
                    self.artifact(&rule.name, row);
                }
                if rule
                    .unless_running
                    .iter()
                    .any(|n| n.is_empty() || n.contains('/'))
                {
                    self.errors.push(Diagnostic::error(
                        Code::InvalidRule,
                        format!(
                            "rule {}: unless_running names processes, not paths: {:?}",
                            rule.name, rule.unless_running
                        ),
                    ));
                }
                Rule {
                    roots: self.roots(&format!("rule {}", rule.name), &rule.roots),
                    name: rule.name,
                    table: rule.table,
                    mode,
                    unless_running: rule.unless_running,
                    evaluate: rule.evaluate,
                }
            })
            .collect()
    }

    fn commands(&mut self, decls: Vec<eval::CommandDecl>) -> Vec<DeclaredCommand> {
        self.unique("command", decls.iter().map(|c| c.name.as_str()));
        decls
            .into_iter()
            .filter_map(|decl| {
                let Some(first) = decl.argv.first() else {
                    self.errors.push(Diagnostic::error(
                        Code::InvalidCommand,
                        format!("command {}: argv is empty", decl.name),
                    ));
                    return None;
                };
                let first = self.locations.expand(first);
                if let Some(why) = command::invalid(&first) {
                    self.errors.push(Diagnostic::error(
                        Code::InvalidCommand,
                        format!("command {}: {why}", decl.name),
                    ));
                }
                let program = command::resolve(&first);
                let timeout = match decl.timeout.as_deref() {
                    None => DEFAULT_TIMEOUT,
                    Some(text) => parse_duration(text)
                        .and_then(|d| d.try_into().ok())
                        .unwrap_or_else(|| {
                            self.errors.push(Diagnostic::error(
                                Code::InvalidCommand,
                                format!(
                                    "command {}: timeout = {text:?} is not a duration",
                                    decl.name
                                ),
                            ));
                            DEFAULT_TIMEOUT
                        }),
                };
                Some(DeclaredCommand {
                    name: decl.name,
                    argv: decl.argv,
                    program,
                    timeout,
                })
            })
            .collect()
    }

    fn artifact(&mut self, rule: &str, row: &Artifact) {
        let names = row.dirs.iter().chain(&row.markers).chain(&row.signatures);
        let problem = if row.dirs.is_empty() {
            Some("needs at least one directory name in `dirs`")
        } else if row.signatures.is_empty() {
            Some("needs a tool-written signature file in `signatures`")
        } else if names.into_iter().any(|n| n.is_empty() || n.contains('/')) {
            Some("names in dirs, markers and signatures must be single path components")
        } else {
            None
        };
        if let Some(problem) = problem {
            self.errors.push(Diagnostic::error(
                Code::InvalidArtifact,
                format!("rule {rule}, artifact {}: {problem}", row.name),
            ));
        }
    }

    fn roots(&mut self, owner: &str, raw: &[String]) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for root in raw {
            let path = self.locations.expand(root);
            match fs::canonicalize(&path) {
                Ok(canonical) if canonical.is_dir() => roots.push(canonical),
                Ok(_) => self.errors.push(Diagnostic::error(
                    Code::RootNotDirectory,
                    format!("{owner}: root {root} is not a directory"),
                )),
                // A missing root (an unplugged disk) fails only that set's backup, at run time;
                // check-config warns about it.
                Err(_) => roots.push(path),
            }
        }
        for (i, a) in roots.iter().enumerate() {
            for b in &roots[i + 1..] {
                if a.starts_with(b) || b.starts_with(a) {
                    self.errors.push(Diagnostic::error(
                        Code::RootOverlap,
                        format!("{owner}: roots {} and {} overlap", a.display(), b.display()),
                    ));
                }
            }
        }
        roots
    }

    /// Deletions pass through the quarantine, so no backup set may hold it.
    fn outside_quarantine(&mut self, set: &str, roots: &[PathBuf]) {
        let quarantine = crate::locations::canonical(&self.locations.quarantine_dir());
        for root in roots.iter().filter(|r| quarantine.starts_with(r)) {
            self.errors.push(
                Diagnostic::error(
                    Code::RootHoldsQuarantine,
                    format!(
                        "backup set {set}: root {} holds tend's quarantine {}",
                        root.display(),
                        quarantine.display()
                    ),
                )
                .hint("narrow the root, or set XDG_STATE_HOME so tend's state lies outside it"),
            );
        }
    }

    fn excludes(&mut self, set: &str, lines: &[String]) {
        let mut builder = GitignoreBuilder::new(Path::new("/"));
        for line in lines {
            if line.trim_start().starts_with('!') {
                self.errors.push(
                    Diagnostic::error(
                        Code::InvalidExclude,
                        format!("backup set {set}: exclude line {line:?} re-includes; exclude lines can only drop paths"),
                    )
                    .hint("re-include with a `!` line in a .resticignore file instead"),
                );
            } else if let Err(e) = builder.add_line(None, line) {
                self.errors.push(Diagnostic::error(
                    Code::InvalidExclude,
                    format!("backup set {set}: exclude line {line:?}: {e}"),
                ));
            }
        }
    }

    fn unique<'n>(&mut self, kind: &str, names: impl Iterator<Item = &'n str>) {
        let mut seen = HashSet::new();
        for name in names {
            let usable = !name.is_empty()
                && !name.starts_with('.')
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if !usable {
                self.errors.push(
                    Diagnostic::error(
                        Code::InvalidName,
                        format!("{kind} name {name:?} is not usable in a file name"),
                    )
                    .hint("use letters, digits, '.', '_' or '-', not starting with '.'"),
                );
            }
            if !seen.insert(name) {
                self.errors.push(Diagnostic::error(
                    Code::DuplicateName,
                    format!("{kind} {name} is declared twice"),
                ));
            }
        }
    }
}
