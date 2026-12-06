//! Repository upkeep: `forget`, `prune` and the rotating `check` (D11).

use anyhow::Context as _;
use serde::Deserialize;

use super::{Failure, Restic, Stream, Tail, failure, plain, run_streaming};
use crate::config::Keep;

/// Packs are split into this many `--read-data-subset` buckets; one is read per check.
pub const CHECK_BUCKETS: u32 = 20;

/// How a forget or prune ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskResult {
    /// `removed` counts the snapshots a forget removed (0 for prune).
    Done {
        removed: usize,
    },
    Failed {
        failure: Failure,
        cause: String,
    },
    Interrupted,
}

/// How a check ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckResult {
    Passed,
    /// restic found errors in the repository: the destination is damaged (D21).
    Damaged {
        cause: String,
    },
    /// The check could not run to a verdict (network, lock, password).
    Failed {
        failure: Failure,
        cause: String,
    },
    Interrupted,
}

/// A finished upkeep command.
struct TaskRun {
    exit: Option<i32>,
    stdout: String,
    /// Error messages, in order (JSON error lines and plain stderr).
    errors: Tail,
}

impl Restic<'_> {
    /// Removes this machine's snapshots of `set` beyond `keep`, grouped by host and tags.
    pub fn forget(
        &self,
        machine: &str,
        set: &str,
        keep: &Keep,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<TaskResult> {
        let mut args = vec![
            "forget".to_owned(),
            "--json".to_owned(),
            "--host".to_owned(),
            machine.to_owned(),
            "--tag".to_owned(),
            format!("set:{set}"),
            "--group-by".to_owned(),
            "host,tags".to_owned(),
        ];
        args.extend(keep.restic_args());
        let run = self.run_task(&args, on_activity)?;
        Ok(match task_end(&run) {
            Some(end) => end,
            None => TaskResult::Done {
                removed: removed_snapshots(&run.stdout),
            },
        })
    }

    /// Removes data no snapshot references; repository-wide, takes an exclusive lock.
    pub fn prune(&self, on_activity: &mut dyn FnMut()) -> anyhow::Result<TaskResult> {
        let run = self.run_task(&["prune".to_owned()], on_activity)?;
        Ok(task_end(&run).unwrap_or(TaskResult::Done { removed: 0 }))
    }

    /// Checks the repository structure and reads bucket `bucket` of [`CHECK_BUCKETS`].
    pub fn check(&self, bucket: u32, on_activity: &mut dyn FnMut()) -> anyhow::Result<CheckResult> {
        let args = [
            "check".to_owned(),
            "--json".to_owned(),
            format!("--read-data-subset={bucket}/{CHECK_BUCKETS}"),
        ];
        let run = self.run_task(&args, on_activity)?;
        Ok(check_result(&run))
    }

    fn run_task(&self, args: &[String], on_activity: &mut dyn FnMut()) -> anyhow::Result<TaskRun> {
        self.retry_dead_locks(
            || {
                let mut command = self.command();
                command.args(args);
                let mut stdout = String::new();
                let mut errors = Tail::default();
                let exit = run_streaming(command, &mut |stream, line| {
                    on_activity();
                    match stream {
                        Stream::Stdout => {
                            stdout.push_str(line);
                            stdout.push('\n');
                        }
                        Stream::Stderr => {
                            if let Some(text) = plain(line) {
                                errors.push(&text);
                            }
                        }
                    }
                })
                .with_context(|| format!("restic {}", args[0]))?;
                Ok(TaskRun {
                    exit,
                    stdout,
                    errors,
                })
            },
            |run| run.exit,
        )
    }
}

/// `None` when the task succeeded.
fn task_end(run: &TaskRun) -> Option<TaskResult> {
    match run.exit {
        Some(0) => None,
        Some(130) => Some(TaskResult::Interrupted),
        exit => {
            let (failure, cause) = failure(exit, &run.errors.0);
            Some(TaskResult::Failed { failure, cause })
        }
    }
}

fn check_result(run: &TaskRun) -> CheckResult {
    #[derive(Deserialize)]
    struct Summary {
        message_type: String,
        #[serde(default)]
        num_errors: u64,
    }
    let errors_found = run
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Summary>(line).ok())
        .any(|s| s.message_type == "summary" && s.num_errors > 0);
    match run.exit {
        Some(0) if !errors_found => CheckResult::Passed,
        Some(130) => CheckResult::Interrupted,
        exit => {
            let (failure, cause) = failure(exit, &run.errors.0);
            // Only restic's own verdict about the data is damage; a check that never reached
            // it (network, lock, password command) is a failure to retry.
            let damaged = errors_found
                || run.errors.0.iter().any(|line| {
                    line.contains("repository contains errors")
                        || line.contains("repository is damaged")
                });
            if damaged {
                let first = run
                    .errors
                    .0
                    .iter()
                    .find(|line| !line.starts_with("Fatal:"))
                    .or(run.errors.0.first())
                    .map_or(cause, |line| first_line(line));
                CheckResult::Damaged { cause: first }
            } else {
                CheckResult::Failed { failure, cause }
            }
        }
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or(text)
        .trim_end_matches(':')
        .to_owned()
}

/// Snapshots `restic forget --json` removed across all groups.
fn removed_snapshots(stdout: &str) -> usize {
    #[derive(Deserialize)]
    struct Group {
        #[serde(default)]
        remove: Option<Vec<serde_json::Value>>,
    }
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Vec<Group>>(line).ok())
        .flatten()
        .map(|group| group.remove.map_or(0, |r| r.len()))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(exit: Option<i32>, stdout: &str, errors: &[&str]) -> TaskRun {
        TaskRun {
            exit,
            stdout: stdout.to_owned(),
            errors: Tail(errors.iter().map(|&e| e.to_owned()).collect()),
        }
    }

    #[test]
    fn a_check_that_finds_errors_is_damage_but_one_that_cannot_reach_the_repository_is_not() {
        let found = run(
            Some(1),
            r#"{"message_type":"summary","num_errors":2}"#,
            &[
                "pack 1f37: does not exist",
                "Fatal: repository contains errors",
            ],
        );
        assert_eq!(
            check_result(&found),
            CheckResult::Damaged {
                cause: "pack 1f37: does not exist".to_owned()
            }
        );
        let offline = run(
            Some(1),
            "",
            &["Fatal: unable to open repository: dial tcp: i/o timeout"],
        );
        assert!(matches!(
            check_result(&offline),
            CheckResult::Failed {
                failure: Failure::Network,
                ..
            }
        ));
        assert!(matches!(
            check_result(&run(Some(12), "", &[])),
            CheckResult::Failed {
                failure: Failure::WrongPassword,
                ..
            }
        ));
        let clean = run(Some(0), r#"{"message_type":"summary","num_errors":0}"#, &[]);
        assert_eq!(check_result(&clean), CheckResult::Passed);
    }

    #[test]
    fn forget_counts_removed_snapshots_in_every_group() {
        let stdout = r#"[{"keep":[{}],"remove":[{},{}]},{"keep":[{}],"remove":null}]"#;
        assert_eq!(removed_snapshots(stdout), 2);
    }
}
