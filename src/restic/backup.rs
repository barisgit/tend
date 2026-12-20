//! `restic backup --json`: status lines, the closing summary and skipped paths.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::Deserialize;

use super::{Classified, Problem, Restic, Stream, Tail, classify, plain, run_streaming};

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
    #[serde(default, alias = "bytes_restored")]
    pub bytes_done: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default, alias = "files_restored")]
    pub files_done: u64,
    #[serde(default)]
    pub total_files: u64,
}

impl Progress {
    /// Grows while restic scans or reads anything; flat only when it is stuck.
    pub fn counter(&self) -> u64 {
        self.bytes_done
            .saturating_add(self.total_bytes)
            .saturating_add(self.files_done)
            .saturating_add(self.total_files)
    }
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

impl Restic<'_> {
    /// Runs one backup, calling `on_progress` for each status line.
    pub fn backup(
        &self,
        request: &BackupRequest,
        on_progress: &mut dyn FnMut(Progress),
    ) -> anyhow::Result<BackupRun> {
        self.retry_dead_locks(
            || self.backup_once(request, on_progress),
            |run| run.exit_code,
        )
    }

    fn backup_once(
        &self,
        request: &BackupRequest,
        on_progress: &mut dyn FnMut(Progress),
    ) -> anyhow::Result<BackupRun> {
        let mut command = self.command();
        command
            .args(["backup", "--json", "--one-file-system"])
            .args(["--host", request.machine])
            .args(["--tag", &format!("set:{}", request.set)])
            .args(["--group-by", "host,tags"])
            .arg("--exclude-file")
            .arg(request.exclude_file)
            .args(request.roots);
        let mut summary = None;
        let mut problems = Vec::new();
        let mut tail = Tail::default();
        let exit_code = run_streaming(command, &mut |stream, line| match stream {
            Stream::Stdout => match serde_json::from_str::<StdoutLine>(line) {
                Ok(StdoutLine::Status(progress)) => on_progress(progress),
                Ok(StdoutLine::Summary(s)) => summary = Some(s),
                Ok(StdoutLine::Other) | Err(_) => {}
            },
            Stream::Stderr => {
                if let Some(problem) = problem(line) {
                    problems.push(problem);
                }
                if let Some(text) = plain(line) {
                    tail.push(&text);
                }
            }
        })
        .context("restic backup")?;
        Ok(BackupRun {
            exit_code,
            classified: classify(exit_code, problems, &tail.0, request.roots),
            summary,
        })
    }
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

/// A path restic reports on stderr: a JSON error line or a plain "skipping" line.
pub(super) fn problem(line: &str) -> Option<Problem> {
    if let Ok(error) = serde_json::from_str::<ErrorLine>(line)
        && error.message_type == "error"
    {
        return Some(Problem {
            path: error.item,
            message: error.error.message,
        });
    }
    let (path, message) = if let Some(path) = line.strip_suffix(" does not exist, skipping") {
        (path, "no such file or directory")
    } else {
        let path = line.strip_suffix(" cannot be accessed, skipping")?;
        (path, "cannot be accessed")
    };
    Some(Problem {
        path: path.to_owned(),
        message: message.to_owned(),
    })
}
