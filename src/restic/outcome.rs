//! Classifies finished restic runs from their exit code and error lines (restic 0.19.1).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What a backup attempt achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// A snapshot holds everything the filter admitted (exit 0, or 3 with only benign reports).
    Complete,
    /// A snapshot was written but something was skipped.
    Incomplete,
    /// No snapshot was written.
    Failed,
    /// Ctrl-C or a signal stopped restic.
    Interrupted,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Why a run failed. Network and lock failures are retried without escalating: they surface
/// only through overdue age.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Failure {
    /// The backend could not be reached; restic already retried for up to 15 minutes.
    Network,
    /// Another process holds the repository lock (exit 11) and tend may not remove it.
    Locked,
    /// Exit 12.
    WrongPassword,
    /// Exit 10: never initialised automatically.
    RepositoryMissing,
    /// restic's progress counters stalled; the daemon's watchdog killed it.
    Hung,
    Other,
}

impl Failure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Locked => "locked",
            Self::WrongPassword => "wrong-password",
            Self::RepositoryMissing => "repository-missing",
            Self::Hung => "hung",
            Self::Other => "error",
        }
    }

    /// Whether repeated failures of this kind need the user (count toward alerts and backoff).
    pub fn escalates(self) -> bool {
        !matches!(self, Self::Network | Self::Locked)
    }
}

/// Text restic relays from Go's network stack and rclone when the backend is unreachable or
/// overloaded. restic's REST backend reports a status as `unexpected HTTP response (<code>)`;
/// only 5xx and 429 are transient (416, a truncated pack, and 401/403 are not).
const NETWORK_PATTERNS: [&str; 10] = [
    "dial tcp",
    "no such host",
    "i/o timeout",
    "context deadline exceeded",
    "connection refused",
    "connection reset",
    "network is unreachable",
    "TLS handshake timeout",
    "unexpected HTTP response (5",
    "unexpected HTTP response (429)",
];

/// Whether restic relays an unreachable backend in this line.
pub fn is_network(line: &str) -> bool {
    NETWORK_PATTERNS
        .iter()
        .any(|pattern| line.contains(pattern))
}

/// The failure kind and cause of a run that did not succeed, from its exit code and stderr.
/// `exit` is `None` when restic died from a signal.
pub fn failure(exit: Option<i32>, stderr_tail: &[String]) -> (Failure, String) {
    match exit {
        None => (Failure::Other, "restic was killed by a signal".to_owned()),
        Some(10) => (
            Failure::RepositoryMissing,
            "repository does not exist (run tend init)".to_owned(),
        ),
        Some(11) => (
            Failure::Locked,
            "repository is locked by another restic process".to_owned(),
        ),
        Some(12) => (
            Failure::WrongPassword,
            "wrong repository password".to_owned(),
        ),
        Some(code) => {
            let cause = fatal_line(stderr_tail).map_or_else(
                || format!("restic exited {code}"),
                |line| format!("restic exited {code}: {line}"),
            );
            let kind = if stderr_tail.iter().any(|line| is_network(line)) {
                Failure::Network
            } else {
                Failure::Other
            };
            (kind, cause)
        }
    }
}

/// One path restic reported, from a JSON error line or a plain "skipping" line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub path: String,
    pub message: String,
}

/// The classification of one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classified {
    pub outcome: Outcome,
    /// Why the run failed or is incomplete; `None` when complete.
    pub cause: Option<String>,
    /// Set when the outcome is `Failed`.
    pub failure: Option<Failure>,
    /// Skipped paths that count against completeness (benign reports are dropped).
    pub problems: Vec<Problem>,
}

/// Classifies a run. `exit` is `None` when restic died from a signal.
///
/// `problems` are every path restic reported; `stderr_tail` the last plain stderr lines.
pub fn classify(
    exit: Option<i32>,
    problems: Vec<Problem>,
    stderr_tail: &[String],
    roots: &[PathBuf],
) -> Classified {
    let reported_any = !problems.is_empty();
    let real: Vec<Problem> = problems.into_iter().filter(|p| !benign(p, roots)).collect();
    match exit {
        // Exit 3 with only benign reports is complete; exit 3 naming nothing is not.
        Some(code @ (0 | 3)) if real.is_empty() && (code == 0 || reported_any) => Classified {
            outcome: Outcome::Complete,
            cause: None,
            failure: None,
            problems: real,
        },
        Some(0 | 3) => {
            let cause = if real.is_empty() {
                "restic exited 3 without naming a skipped path".to_owned()
            } else {
                format!("{} path(s) could not be read", real.len())
            };
            Classified {
                outcome: Outcome::Incomplete,
                cause: Some(cause),
                failure: None,
                problems: real,
            }
        }
        Some(130) => Classified {
            outcome: Outcome::Interrupted,
            cause: Some("interrupted".to_owned()),
            failure: None,
            problems: Vec::new(),
        },
        _ => {
            let (kind, cause) = failure(exit, stderr_tail);
            Classified {
                outcome: Outcome::Failed,
                cause: Some(cause),
                failure: Some(kind),
                problems: Vec::new(),
            }
        }
    }
}

/// A report that leaves the snapshot whole: a path that disappeared while restic read it,
/// such as a build cleaning `target/` (unless it is a root: a missing root means the backup
/// missed everything under it), or a file restic stored again because its data was missing
/// from the index, as on the first backup after `restic repair index`.
fn benign(problem: &Problem, roots: &[PathBuf]) -> bool {
    let vanished = problem.message.contains("no such file or directory")
        && !roots.iter().any(|root| Path::new(&problem.path) == root);
    vanished || problem.message.ends_with("storing the file again")
}

fn fatal_line(stderr_tail: &[String]) -> Option<&str> {
    stderr_tail
        .iter()
        .rev()
        .find(|line| line.starts_with("Fatal:"))
        .or_else(|| stderr_tail.last())
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(path: &str, message: &str) -> Problem {
        Problem {
            path: path.to_owned(),
            message: message.to_owned(),
        }
    }

    #[test]
    fn exit_three_with_only_vanished_paths_is_complete_but_a_vanished_root_is_not() {
        let roots = [PathBuf::from("/r")];
        let gone = problem(
            "/r/target/x",
            "lstat /r/target/x: no such file or directory",
        );
        assert_eq!(
            classify(Some(3), vec![gone], &[], &roots).outcome,
            Outcome::Complete
        );
        assert_eq!(
            classify(Some(3), Vec::new(), &[], &roots).outcome,
            Outcome::Incomplete,
            "exit 3 naming no path must not pass as complete"
        );
        let root = problem("/r", "lstat /r: no such file or directory");
        assert_eq!(
            classify(Some(3), vec![root], &[], &roots).outcome,
            Outcome::Incomplete
        );
    }

    #[test]
    fn files_stored_again_after_an_index_repair_leave_the_backup_complete() {
        // restic 0.19.1's report on the first backup after `restic repair index`.
        let stored = problem(
            "/r/f1",
            "parts of /r/f1 not found in the repository index; storing the file again",
        );
        assert_eq!(
            classify(Some(3), vec![stored], &[], &[PathBuf::from("/r")]).outcome,
            Outcome::Complete
        );
    }

    #[test]
    fn errors_on_exit_zero_make_the_run_incomplete() {
        let denied = problem("/r/secret", "open /r/secret: permission denied");
        let result = classify(Some(0), vec![denied.clone()], &[], &[PathBuf::from("/r")]);
        assert_eq!(result.outcome, Outcome::Incomplete);
        assert_eq!(result.problems, vec![denied]);
    }

    #[test]
    fn network_and_lock_failures_do_not_escalate() {
        let tail =
            ["Fatal: unable to open repository: dial tcp 1.2.3.4:443: i/o timeout".to_owned()];
        let (kind, _) = failure(Some(1), &tail);
        assert_eq!(kind, Failure::Network);
        assert!(!kind.escalates());
        assert!(!failure(Some(11), &[]).0.escalates());
        assert!(failure(Some(12), &[]).0.escalates());
        assert_eq!(
            failure(Some(1), &["Fatal: boom".to_owned()]).0,
            Failure::Other
        );
    }

    #[test]
    fn failures_carry_restics_fatal_line() {
        let tail = [
            "noise".to_owned(),
            "Fatal: unable to open config file".to_owned(),
        ];
        let result = classify(Some(1), Vec::new(), &tail, &[]);
        assert_eq!(result.outcome, Outcome::Failed);
        assert_eq!(
            result.cause.as_deref(),
            Some("restic exited 1: Fatal: unable to open config file")
        );
        assert_eq!(
            classify(Some(130), Vec::new(), &[], &[]).outcome,
            Outcome::Interrupted
        );
        assert_eq!(
            classify(None, Vec::new(), &[], &[]).outcome,
            Outcome::Failed,
            "a restic killed by OOM or a crash failed; it was not interrupted"
        );
    }
}
