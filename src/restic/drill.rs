//! Reading snapshots: `ls` of chosen paths, for the restore drill and for finding what a rule
//! change dropped, and the drill's one batched `restore --verify`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use jiff::Timestamp;
use serde::Deserialize;

use super::{
    EXIT_INTERRUPTED, Failure, Problem, Restic, Stream, Tail, failure, is_network, plain,
    run_streaming,
};
use super::{backup::problem, maintain::PROGRESS_FPS};

/// Why a drill command gave no answer about the data: retried like any task, never damage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Halt {
    Failed { failure: Failure, cause: String },
    Interrupted,
}

impl std::fmt::Display for Halt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Failed { cause, .. } => cause,
            Self::Interrupted => "interrupted",
        })
    }
}

/// Which snapshot to list.
#[derive(Debug, Clone, Copy)]
pub enum Snapshot<'a> {
    /// The newest one of a set from a machine.
    Latest {
        machine: &'a str,
        set: &'a str,
    },
    Id(&'a str),
}

/// What a snapshot recorded for the listed paths it holds. A listed directory comes with its
/// direct children, never deeper.
#[derive(Debug)]
pub struct Listing {
    pub snapshot: String,
    pub files: Vec<SnapshotFile>,
    pub dirs: Vec<PathBuf>,
    /// Everything else, such as symlinks.
    pub others: Vec<PathBuf>,
}

/// A regular file as the snapshot recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotFile {
    pub path: PathBuf,
    pub size: u64,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
}

/// restic's `ls --json` lines: the snapshot, then one node per listed path.
#[derive(Deserialize)]
#[serde(tag = "struct_type", rename_all = "snake_case")]
enum LsLine {
    Snapshot {
        id: String,
    },
    Node {
        #[serde(rename = "type")]
        kind: String,
        path: PathBuf,
        size: Option<u64>,
        mtime: Timestamp,
        ctime: Timestamp,
    },
}

impl Restic<'_> {
    /// Lists `paths` in `snapshot`. Only the subtrees leading to them are read, never the
    /// whole snapshot; paths it does not hold are left out.
    pub fn list(
        &self,
        snapshot: Snapshot,
        paths: &[PathBuf],
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Result<Listing, Halt>> {
        let mut args: Vec<OsString> = ["ls", "--json"].map(OsString::from).into();
        match snapshot {
            Snapshot::Latest { machine, set } => {
                args.extend(["--host", machine, "--tag"].map(OsString::from));
                args.extend([format!("set:{set}").into(), "latest".into()]);
            }
            Snapshot::Id(id) => args.push(id.into()),
        }
        args.extend(paths.iter().map(|p| p.as_os_str().to_owned()));
        let run = self.run_drill(&args, false, on_activity)?;
        if run.exit != Some(0) {
            return Ok(Err(halt(run.exit, &run.tail.0)));
        }
        let mut snapshot = None;
        let (mut files, mut dirs, mut others) = (Vec::new(), Vec::new(), Vec::new());
        for line in run.stdout.lines() {
            match serde_json::from_str::<LsLine>(line) {
                Ok(LsLine::Snapshot { id }) => snapshot = Some(id),
                Ok(LsLine::Node {
                    kind,
                    path,
                    size,
                    mtime,
                    ctime,
                }) => match (kind.as_str(), size) {
                    ("file", Some(size)) => files.push(SnapshotFile {
                        path,
                        size,
                        mtime,
                        ctime,
                    }),
                    ("dir", _) => dirs.push(path),
                    _ => others.push(path),
                },
                Err(_) => {}
            }
        }
        let snapshot = snapshot.context("restic ls printed no snapshot")?;
        Ok(Ok(Listing {
            snapshot,
            files,
            dirs,
            others,
        }))
    }

    /// Restores the paths `include_file` names from `snapshot` into `target`, verifying what
    /// it wrote. Returns the files restic could not restore or verify: damage, unless the
    /// cause is the network or the local disk.
    pub fn restore(
        &self,
        snapshot: &str,
        include_file: &Path,
        target: &Path,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Result<Vec<Problem>, Halt>> {
        let mut args: Vec<OsString> = ["restore", "--json", "--verify", "--target"]
            .map(OsString::from)
            .into();
        args.push(target.as_os_str().to_owned());
        args.push("--include-file".into());
        args.push(include_file.as_os_str().to_owned());
        // The drill compares contents; extended attributes are not part of that.
        args.extend(["--exclude-xattr", "*", snapshot].map(OsString::from));
        let run = self.run_drill(&args, true, on_activity)?;
        // restore ran to its end only with 0, or 1 for per-file errors; an interrupt, a
        // signal or a lock or password failure says nothing about the files.
        if !matches!(run.exit, Some(0 | 1)) {
            return Ok(Err(halt(run.exit, &run.tail.0)));
        }
        let (damage, transient): (Vec<Problem>, Vec<Problem>) = run
            .problems
            .into_iter()
            .partition(|p| !is_network(&p.message) && !is_local(&p.message));
        if !damage.is_empty() || run.exit == Some(0) {
            return Ok(Ok(damage));
        }
        // Per-file network errors decide the kind, not restic's closing "There were N errors".
        let mut lines = run.tail.0;
        lines.extend(transient.into_iter().map(|p| p.message));
        Ok(Err(halt(run.exit, &lines)))
    }

    /// Runs a drill command; per-file errors are kept apart from the plain error tail.
    fn run_drill(
        &self,
        args: &[OsString],
        progress: bool,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<DrillRun> {
        self.retry_dead_locks(
            || {
                if self.stopped() {
                    return Ok(DrillRun {
                        exit: Some(EXIT_INTERRUPTED),
                        ..DrillRun::default()
                    });
                }
                let mut command = self.command();
                command.args(args);
                if progress {
                    command.env("RESTIC_PROGRESS_FPS", PROGRESS_FPS);
                }
                let mut run = DrillRun::default();
                run.exit = run_streaming(command, &mut |stream, line| {
                    on_activity();
                    match stream {
                        Stream::Stdout => {
                            run.stdout.push_str(line);
                            run.stdout.push('\n');
                        }
                        Stream::Stderr => {
                            if let Some(problem) = problem(line).filter(|p| !p.path.is_empty()) {
                                run.problems.push(problem);
                            } else if let Some(text) = plain(line) {
                                run.tail.push(&text);
                            }
                        }
                    }
                })
                .with_context(|| format!("restic {}", args[0].to_string_lossy()))?;
                Ok(run)
            },
            |run| run.exit,
        )
    }
}

#[derive(Default)]
struct DrillRun {
    exit: Option<i32>,
    stdout: String,
    /// Per-file errors.
    problems: Vec<Problem>,
    tail: Tail,
}

/// Why a run that did not succeed gave no answer, from its exit and error lines.
fn halt(exit: Option<i32>, lines: &[String]) -> Halt {
    if exit == Some(EXIT_INTERRUPTED) {
        return Halt::Interrupted;
    }
    let (failure, cause) = failure(exit, lines);
    Halt::Failed { failure, cause }
}

/// A restore error caused by the scratch directory's disk, not the repository.
fn is_local(message: &str) -> bool {
    message.contains("no space left on device")
}
