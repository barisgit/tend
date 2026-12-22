//! Runs restic for one destination: `init`, `backup`, `forget`, `prune`, `check`, and the
//! restore drill's `ls` and `restore`.
//!
//! restic owns the repository; tend passes the repository, the password reference (Keychain
//! via `--password-command`, or a password file), the machine as `--host` and the set's
//! exact exclude file. A command that finds the repository locked clears only provably
//! dead locks of this Mac's own restic processes, then runs once more.

mod archive;
mod backup;
mod drill;
mod forget;
mod holding;
mod locks;
mod maintain;
mod outcome;
mod snapshots;

use std::io::{BufRead as _, BufReader, Read};
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

use anyhow::{Context as _, bail};
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::config::{Destination, Password};
use crate::locations::Locations;

pub use archive::InvalidArchive;
pub use backup::{BackupRequest, BackupRun, Progress, Summary};
pub use drill::{Halt, Snapshot, SnapshotFile};
pub use forget::ForgetRequest;
pub use maintain::{CHECK_BUCKETS, CheckResult, TaskResult};
pub use outcome::{Classified, Failure, Outcome, Problem, classify, failure, is_network};

/// Oldest restic tend supports: 0.19.0 made exit 3 cover missing sources and added exit 130;
/// 0.19.1 stopped writing empty snapshots for inaccessible sources.
pub const MIN_VERSION: (u32, u32, u32) = (0, 19, 1);
/// Environment variables that would override what tend passes explicitly.
const OVERRIDDEN_ENV: [&str; 6] = [
    "RESTIC_REPOSITORY",
    "RESTIC_REPOSITORY_FILE",
    "RESTIC_PASSWORD",
    "RESTIC_PASSWORD_FILE",
    "RESTIC_PASSWORD_COMMAND",
    "RESTIC_HOST",
];
/// Plain stderr lines kept for the failure cause.
const STDERR_TAIL: usize = 20;
/// restic's exit code when another process holds the repository lock.
const EXIT_LOCKED: i32 = 11;
/// restic's exit code when a signal stopped it.
const EXIT_INTERRUPTED: i32 = 130;

/// Where a destination's repository lives.
#[derive(Debug, PartialEq, Eq)]
pub enum Repository {
    Local(PathBuf),
    Remote,
}

impl Repository {
    /// A repository string without a backend prefix (`sftp:`, `rclone:`, ...) is a local path.
    pub fn parse(repo: &str, locations: &Locations) -> Self {
        if let Some(path) = repo.strip_prefix("local:") {
            Self::Local(PathBuf::from(path))
        } else if repo.starts_with(['/', '~']) || !repo.contains(':') {
            Self::Local(locations.expand(repo))
        } else {
            Self::Remote
        }
    }
}

/// Which pipe a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    Stdout,
    Stderr,
}

/// restic bound to one destination.
pub struct Restic<'a> {
    destination: &'a Destination,
    locations: &'a Locations,
    stop: Option<&'a AtomicBool>,
}

impl<'a> Restic<'a> {
    pub fn new(destination: &'a Destination, locations: &'a Locations) -> Self {
        Self {
            destination,
            locations,
            stop: None,
        }
    }

    /// Listings and upkeep commands not yet started when `stop` is set count as interrupted.
    pub fn until(self, stop: &'a AtomicBool) -> Self {
        Self {
            stop: Some(stop),
            ..self
        }
    }

    fn stopped(&self) -> bool {
        self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed))
    }

    /// Creates the repository. restic refuses when one already exists.
    pub fn init(&self) -> anyhow::Result<()> {
        let status = self
            .command()
            .arg("init")
            // restic's notes are diagnostics; tend's stdout carries only its own result.
            .stdout(std::io::stderr())
            .status()
            .context("cannot run restic")?;
        if !status.success() {
            bail!("restic init failed ({status})");
        }
        Ok(())
    }

    /// Runs `attempt`; when restic reports the repository locked (exit 11) and every lock is a
    /// dead process of this Mac, removes them and runs `attempt` once more.
    fn retry_dead_locks<T>(
        &self,
        mut attempt: impl FnMut() -> anyhow::Result<T>,
        exit_of: impl Fn(&T) -> Option<i32>,
    ) -> anyhow::Result<T> {
        let first = attempt()?;
        if exit_of(&first) == Some(EXIT_LOCKED) {
            let cleared = self.clear_dead_locks();
            // Once stopped, the attempt starts nothing and says so.
            if self.stopped() || cleared? {
                return attempt();
            }
        }
        Ok(first)
    }

    fn command(&self) -> Command {
        self.command_from(std::path::Path::new(""))
    }

    /// Anchor local paths before an archive changes the child's working directory.
    fn command_from(&self, base: &std::path::Path) -> Command {
        let mut command = Command::new("restic");
        for name in OVERRIDDEN_ENV {
            command.env_remove(name);
        }
        command.arg("-r").arg(
            match Repository::parse(&self.destination.repo, self.locations) {
                Repository::Local(path) if self.destination.repo.starts_with("local:") => {
                    let mut repo = std::ffi::OsString::from("local:");
                    repo.push(base.join(path));
                    repo
                }
                Repository::Local(path) => base.join(path).into_os_string(),
                Repository::Remote => self.destination.repo.clone().into(),
            },
        );
        match &self.destination.password {
            Password::Keychain { service } => command.arg("--password-command").arg(format!(
                "/usr/bin/security find-generic-password -s '{service}' -w"
            )),
            Password::File { path } => command
                .arg("--password-file")
                .arg(base.join(self.locations.expand(path))),
        };
        command
    }
}

/// restic's installed version as (major, minor, patch).
pub fn version() -> anyhow::Result<(u32, u32, u32)> {
    let output = Command::new("restic")
        .arg("version")
        .output()
        .context("restic not found on PATH")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let word = text
        .split_whitespace()
        .nth(1)
        .with_context(|| format!("unexpected `restic version` output: {text}"))?;
    let mut parts = word.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    Ok((
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    ))
}

pub fn format_version((major, minor, patch): (u32, u32, u32)) -> String {
    format!("{major}.{minor}.{patch}")
}

/// Runs `command` with piped output, handing each line to `on_line` on this thread in arrival
/// order. Returns the exit code: 130 when SIGINT or SIGTERM stopped restic before its handler
/// ran, `None` for any other signal (OOM, crash).
fn run_streaming(
    mut command: Command,
    on_line: &mut dyn FnMut(Stream, &str),
) -> anyhow::Result<Option<i32>> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run restic")?;
    let (sender, lines) = mpsc::channel();
    let readers = [
        forward(
            child.stdout.take().context("restic stdout")?,
            Stream::Stdout,
            sender.clone(),
        ),
        forward(
            child.stderr.take().context("restic stderr")?,
            Stream::Stderr,
            sender,
        ),
    ];
    for (stream, line) in lines {
        on_line(stream, &line);
    }
    for reader in readers {
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("restic output reader panicked"))?;
    }
    let status = child.wait().context("waiting for restic")?;
    Ok(status
        .code()
        .or_else(|| matches!(status.signal(), Some(SIGINT | SIGTERM)).then_some(130)))
}

fn forward(
    pipe: impl Read + Send + 'static,
    stream: Stream,
    sender: mpsc::Sender<(Stream, String)>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            let Ok(line) = line else { break };
            if sender.send((stream, line)).is_err() {
                break;
            }
        }
    })
}

/// The last plain stderr lines of a run.
#[derive(Debug, Default)]
struct Tail(Vec<String>);

impl Tail {
    fn push(&mut self, line: &str) {
        self.0.push(line.to_owned());
        if self.0.len() > STDERR_TAIL {
            self.0.remove(0);
        }
    }
}

/// A stderr line as text: with `--json`, restic writes errors as `{"message_type": ...,
/// "message": "Fatal: ..."}`; their message is the text. Other JSON lines (per-path errors,
/// handled by the caller) yield `None`.
fn plain(line: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Message {
        message: Option<String>,
    }
    if !line.starts_with('{') {
        return Some(line.to_owned());
    }
    serde_json::from_str::<Message>(line)
        .ok()
        .and_then(|m| m.message)
        .map(|m| m.trim().to_owned())
        .filter(|m| !m.is_empty())
}
