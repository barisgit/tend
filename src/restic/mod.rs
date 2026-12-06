//! Runs restic for one destination: `init` and `backup` with `--json` parsing.
//!
//! restic owns the repository; tend passes the repository, the password reference (Keychain
//! via `--password-command`, or a password file), the machine as `--host` (D12) and the set's
//! exact exclude file (D15).

mod outcome;

use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context as _, bail};
use serde::Deserialize;
use signal_hook::consts::SIGINT;

use crate::config::{Destination, Password};
use crate::locations::Locations;

pub use outcome::{Classified, Outcome, Problem, classify};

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

/// Where a destination's repository lives.
#[derive(Debug, PartialEq, Eq)]
pub enum Repository {
    Local(PathBuf),
    Remote,
}

impl Repository {
    /// A repository string without a backend prefix (`sftp:`, `rclone:`, ...) is a local path.
    pub fn parse(repo: &str, locations: &Locations) -> Self {
        if repo.starts_with('/') || repo.starts_with('~') {
            Self::Local(locations.expand(repo))
        } else {
            Self::Remote
        }
    }
}

/// What one backup should do.
pub struct BackupRequest<'a> {
    pub machine: &'a str,
    pub set: &'a str,
    pub roots: &'a [PathBuf],
    pub exclude_file: &'a Path,
}

/// Progress from restic's status lines.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Progress {
    #[serde(default)]
    pub percent_done: f64,
    #[serde(default)]
    pub bytes_done: u64,
    #[serde(default)]
    pub total_bytes: u64,
}

/// restic's closing summary of a backup.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize)]
pub struct Summary {
    #[serde(default)]
    pub snapshot_id: Option<String>,
    #[serde(default)]
    pub files_new: u64,
    #[serde(default)]
    pub files_changed: u64,
    #[serde(default)]
    pub total_files_processed: u64,
    #[serde(default)]
    pub total_bytes_processed: u64,
    #[serde(default)]
    pub data_added: u64,
}

/// A finished backup run.
#[derive(Debug)]
pub struct BackupRun {
    pub exit_code: Option<i32>,
    pub classified: Classified,
    pub summary: Option<Summary>,
}

/// restic bound to one destination.
pub struct Restic<'a> {
    destination: &'a Destination,
    locations: &'a Locations,
}

impl<'a> Restic<'a> {
    pub fn new(destination: &'a Destination, locations: &'a Locations) -> Self {
        Self {
            destination,
            locations,
        }
    }

    /// Creates the repository. restic refuses when one already exists.
    pub fn init(&self) -> anyhow::Result<()> {
        let status = self
            .command()
            .arg("init")
            .status()
            .context("cannot run restic")?;
        if !status.success() {
            bail!("restic init failed ({status})");
        }
        Ok(())
    }

    /// Runs one backup, calling `on_progress` for each status line.
    pub fn backup(
        &self,
        request: &BackupRequest,
        mut on_progress: impl FnMut(Progress),
    ) -> anyhow::Result<BackupRun> {
        let mut child = self
            .command()
            .args(["backup", "--json", "--one-file-system"])
            .args(["--host", request.machine])
            .args(["--tag", &format!("set:{}", request.set)])
            .args(["--group-by", "host,tags"])
            .arg("--exclude-file")
            .arg(request.exclude_file)
            .args(request.roots)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot run restic")?;
        let stderr = child.stderr.take().context("restic stderr")?;
        let errors = thread::spawn(move || read_stderr(BufReader::new(stderr)));
        let mut summary = None;
        let stdout = child.stdout.take().context("restic stdout")?;
        for line in BufReader::new(stdout).lines() {
            match serde_json::from_str::<StdoutLine>(&line?) {
                Ok(StdoutLine::Status(progress)) => on_progress(progress),
                Ok(StdoutLine::Summary(s)) => summary = Some(s),
                Ok(StdoutLine::Other) | Err(_) => {}
            }
        }
        let status = child.wait().context("waiting for restic")?;
        let (problems, tail) = errors
            .join()
            .map_err(|_| anyhow::anyhow!("restic stderr reader panicked"))??;
        // Ctrl-C reaches restic too: killed by SIGINT before its handler ran, it was
        // interrupted; any other signal (OOM, crash) is a failure.
        let exit_code = status
            .code()
            .or_else(|| (status.signal() == Some(SIGINT)).then_some(130));
        Ok(BackupRun {
            exit_code,
            classified: classify(exit_code, problems, &tail, request.roots),
            summary,
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new("restic");
        for name in OVERRIDDEN_ENV {
            command.env_remove(name);
        }
        command.arg("-r").arg(
            match Repository::parse(&self.destination.repo, self.locations) {
                Repository::Local(path) => path.into_os_string(),
                Repository::Remote => self.destination.repo.clone().into(),
            },
        );
        match &self.destination.password {
            Password::Keychain { service } => command.arg("--password-command").arg(format!(
                "/usr/bin/security find-generic-password -s '{service}' -w"
            )),
            Password::File { path } => command
                .arg("--password-file")
                .arg(self.locations.expand(path)),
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

#[derive(Deserialize)]
#[serde(tag = "message_type", rename_all = "snake_case")]
enum StdoutLine {
    Status(Progress),
    Summary(Summary),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct ErrorLine {
    message_type: String,
    #[serde(default)]
    item: String,
    error: ErrorMessage,
}

#[derive(Deserialize)]
struct ErrorMessage {
    message: String,
}

/// Splits stderr into reported paths (JSON error lines and plain "skipping" lines) and the
/// last plain lines.
fn read_stderr(reader: impl BufRead) -> std::io::Result<(Vec<Problem>, Vec<String>)> {
    let mut problems = Vec::new();
    let mut tail = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if let Ok(error) = serde_json::from_str::<ErrorLine>(&line)
            && error.message_type == "error"
        {
            problems.push(Problem {
                path: error.item,
                message: error.error.message,
            });
            continue;
        }
        if let Some(path) = line
            .strip_suffix(" does not exist, skipping")
            .or_else(|| line.strip_suffix(" cannot be accessed, skipping"))
        {
            let message = if line.contains("does not exist") {
                "no such file or directory"
            } else {
                "cannot be accessed"
            };
            problems.push(Problem {
                path: path.to_owned(),
                message: message.to_owned(),
            });
        }
        tail.push(line);
        if tail.len() > STDERR_TAIL {
            tail.remove(0);
        }
    }
    Ok((problems, tail))
}
