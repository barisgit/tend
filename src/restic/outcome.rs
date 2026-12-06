//! Classifies a finished `restic backup` from its exit code and error lines (restic 0.19.1).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What a backup attempt achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// A snapshot holds everything the filter admitted (exit 0, or 3 with only vanished paths).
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
    /// Skipped paths that count against completeness (vanished paths are dropped).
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
    let real: Vec<Problem> = problems
        .into_iter()
        .filter(|p| !vanished(p, roots))
        .collect();
    let failed = |cause: String| Classified {
        outcome: Outcome::Failed,
        cause: Some(cause),
        problems: Vec::new(),
    };
    match exit {
        // Exit 3 with every reported path vanished is complete; exit 3 naming nothing is not.
        Some(code @ (0 | 3)) if real.is_empty() && (code == 0 || reported_any) => Classified {
            outcome: Outcome::Complete,
            cause: None,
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
                problems: real,
            }
        }
        Some(130) => Classified {
            outcome: Outcome::Interrupted,
            cause: Some("interrupted".to_owned()),
            problems: Vec::new(),
        },
        None => failed("restic was killed by a signal".to_owned()),
        Some(10) => failed("repository does not exist (run tend init)".to_owned()),
        Some(11) => failed("repository is locked by another restic process".to_owned()),
        Some(12) => failed("wrong repository password".to_owned()),
        Some(code) => failed(fatal_line(stderr_tail).map_or_else(
            || format!("restic exited {code}"),
            |line| format!("restic exited {code}: {line}"),
        )),
    }
}

/// A path that disappeared while restic read it, such as a build cleaning `target/`. Benign
/// unless it is a root: a missing root means the backup missed everything under it.
fn vanished(problem: &Problem, roots: &[PathBuf]) -> bool {
    problem.message.contains("no such file or directory")
        && !roots.iter().any(|root| Path::new(&problem.path) == root)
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
    fn errors_on_exit_zero_make_the_run_incomplete() {
        let denied = problem("/r/secret", "open /r/secret: permission denied");
        let result = classify(Some(0), vec![denied.clone()], &[], &[PathBuf::from("/r")]);
        assert_eq!(result.outcome, Outcome::Incomplete);
        assert_eq!(result.problems, vec![denied]);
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
