//! Repository upkeep: `forget`, `prune` and the rotating `check`.

use anyhow::Context as _;
use serde::Deserialize;

use super::{
    EXIT_INTERRUPTED, Failure, Halt, Restic, Stream, Tail, failure, is_network, plain,
    run_streaming,
};
use crate::config::Keep;

/// Packs are split into this many `--read-data-subset` buckets; one is read per check.
pub const CHECK_BUCKETS: u32 = 20;
/// Progress lines per second for prune and check. Piped and with `--json`, both are silent
/// until they finish, which the daemon's watchdog could not tell from a hang; with this set
/// they print a progress line every few seconds (restic 0.19.1).
pub(super) const PROGRESS_FPS: &str = "0.2";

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
    /// restic found errors in the repository: the destination is damaged.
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
#[derive(Default)]
pub(super) struct TaskRun {
    exit: Option<i32>,
    pub(super) stdout: String,
    /// Error messages, in order (JSON error lines and plain stderr).
    errors: Tail,
    /// The first snapshot restic could not read and went on without, exiting 0.
    ignored: Option<String>,
}

impl TaskRun {
    /// Why the run gave no complete answer about the repository's snapshots; `None` when it
    /// did.
    pub(super) fn halted(&self) -> Option<Halt> {
        match task_end(self) {
            Some(TaskResult::Interrupted) => Some(Halt::Interrupted),
            Some(TaskResult::Failed { failure, cause }) => Some(Halt::Failed { failure, cause }),
            _ => self.ignored.as_ref().map(|line| Halt::Failed {
                failure: if is_network(line) {
                    Failure::Network
                } else {
                    Failure::Other
                },
                cause: format!("restic could not read a snapshot: {line}"),
            }),
        }
    }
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
        let run = self.run_task(&args, false, on_activity)?;
        Ok(match task_end(&run) {
            Some(end) => end,
            None => TaskResult::Done {
                removed: removed_snapshots(&run.stdout),
            },
        })
    }

    /// Removes data no snapshot references; repository-wide, takes an exclusive lock.
    pub fn prune(&self, on_activity: &mut dyn FnMut()) -> anyhow::Result<TaskResult> {
        let run = self.run_task(&["prune".to_owned()], true, on_activity)?;
        Ok(task_end(&run).unwrap_or(TaskResult::Done { removed: 0 }))
    }

    /// Checks the repository structure and reads bucket `bucket` of [`CHECK_BUCKETS`]. Plain
    /// output, not `--json`: only plain output reports progress while reading data.
    pub fn check(&self, bucket: u32, on_activity: &mut dyn FnMut()) -> anyhow::Result<CheckResult> {
        let args = [
            "check".to_owned(),
            format!("--read-data-subset={bucket}/{CHECK_BUCKETS}"),
        ];
        let run = self.run_task(&args, true, on_activity)?;
        Ok(check_result(&run))
    }

    /// Runs an upkeep command. `on_activity` fires when output moves on: a line that differs
    /// from the one before once restic's elapsed-time prefix is ignored, so a stalled
    /// progress line that only repeats does not count.
    pub(super) fn run_task(
        &self,
        args: &[String],
        progress: bool,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<TaskRun> {
        self.retry_dead_locks(
            || {
                if self.stopped() {
                    return Ok(TaskRun {
                        exit: Some(EXIT_INTERRUPTED),
                        ..TaskRun::default()
                    });
                }
                let mut command = self.command();
                command.args(args);
                if progress {
                    command.env("RESTIC_PROGRESS_FPS", PROGRESS_FPS);
                }
                let mut stdout = String::new();
                let mut errors = Tail::default();
                let mut ignored = None;
                let mut last = String::new();
                let exit = run_streaming(command, &mut |stream, line| {
                    let moved = without_elapsed(line);
                    if moved != last {
                        moved.clone_into(&mut last);
                        on_activity();
                    }
                    match stream {
                        Stream::Stdout => {
                            stdout.push_str(line);
                            stdout.push('\n');
                        }
                        Stream::Stderr => {
                            if let Some(text) = plain(line) {
                                if text.starts_with("Ignoring ") {
                                    ignored.get_or_insert_with(|| text.clone());
                                }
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
                    ignored,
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
        Some(EXIT_INTERRUPTED) => Some(TaskResult::Interrupted),
        exit => {
            let (failure, cause) = failure(exit, &run.errors.0);
            Some(TaskResult::Failed { failure, cause })
        }
    }
}

/// A progress line without its `[m:ss]` elapsed-time prefix.
fn without_elapsed(line: &str) -> &str {
    line.strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .map_or(line, |(_, text)| text)
}

fn check_result(run: &TaskRun) -> CheckResult {
    match run.exit {
        Some(0) => CheckResult::Passed,
        Some(EXIT_INTERRUPTED) => CheckResult::Interrupted,
        exit => {
            let (failure, cause) = failure(exit, &run.errors.0);
            // Only restic's own verdict about the data is damage; a check that never reached
            // it (network, lock, password command) is a failure to retry. A backend that
            // dropped mid-read also ends in that verdict: when every error behind it is a
            // network error, it is a network failure. Retries restic recovered from sit
            // beside real errors and do not hide them.
            let is_verdict = |line: &String| {
                line.contains("repository contains errors")
                    || line.contains("repository is damaged")
            };
            let verdict = run.errors.0.iter().any(is_verdict);
            let mut causes = run
                .errors
                .0
                .iter()
                .filter(|line| !is_verdict(line))
                .peekable();
            let network = causes.peek().is_some() && causes.all(|line| is_network(line));
            if verdict && !network {
                let first = run
                    .errors
                    .0
                    .iter()
                    .find(|line| !is_verdict(line) && !is_network(line))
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
            ignored: None,
        }
    }

    #[test]
    fn a_check_that_finds_errors_is_damage_but_one_that_cannot_reach_the_repository_is_not() {
        // restic 0.19.1's plain stderr for a missing pack.
        let found = run(
            Some(1),
            "",
            &[
                "pack 1f37: does not exist",
                "The repository is damaged and must be repaired. Please follow the troubleshooting guide",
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
        let dropped = run(
            Some(1),
            "",
            &[
                "download error: Get \"https://host/data/1f\": dial tcp: i/o timeout",
                "Fatal: repository contains errors",
            ],
        );
        assert!(
            matches!(
                check_result(&dropped),
                CheckResult::Failed {
                    failure: Failure::Network,
                    ..
                }
            ),
            "a backend lost mid-read is not damage"
        );
        let flaky = run(
            Some(1),
            "",
            &[
                "Load(<data/1f>, 0, 0) returned error, retrying after 1s: dial tcp: i/o timeout",
                "pack 2e: does not exist",
                "Fatal: repository contains errors",
            ],
        );
        assert_eq!(
            check_result(&flaky),
            CheckResult::Damaged {
                cause: "pack 2e: does not exist".to_owned()
            },
            "damage found over a flaky link is still damage, named by its own error"
        );
        assert!(matches!(
            check_result(&run(Some(12), "", &[])),
            CheckResult::Failed {
                failure: Failure::WrongPassword,
                ..
            }
        ));
        let clean = run(Some(0), "no errors were found", &[]);
        assert_eq!(check_result(&clean), CheckResult::Passed);
    }

    #[test]
    fn a_progress_line_that_only_advances_its_clock_is_not_progress() {
        assert_eq!(
            without_elapsed("[1:23] 10.00%  5 / 50 packs"),
            without_elapsed("[1:28] 10.00%  5 / 50 packs")
        );
        assert_eq!(without_elapsed("load indexes"), "load indexes");
    }

    #[test]
    fn forget_counts_removed_snapshots_in_every_group() {
        let stdout = r#"[{"keep":[{}],"remove":[{},{}]},{"keep":[{}],"remove":null}]"#;
        assert_eq!(removed_snapshots(stdout), 2);
    }
}
