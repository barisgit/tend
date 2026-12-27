//! The daemon's workers: one child process per destination plus cleanup, archive and disk usage, their
//! event pipes and the watchdog.
//!
//! launchd restarts a crashed daemon but not a hung child, so the daemon watches each worker's
//! progress counter: a worker whose counter has not moved for the stall window is stuck (a
//! dead connection, a hung mount), not slow, and its whole process group is killed. A slow
//! upload keeps moving restic's counters and is never killed.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;
use jiff::Timestamp;
use rustix::process::{Pid, Signal, kill_process_group};

use super::{WorkerEvent, log};
use crate::schedule::Task;
use crate::state::WorkerPid;

/// The cleanup worker's label; destination names cannot contain brackets.
pub const CLEANUP: &str = "[cleanup]";
pub const ARCHIVE: &str = "[archive]";
pub const USAGE: &str = "[usage]";
pub(super) const ARCHIVE_ENV: &str = "TEND_ARCHIVE_WORKER";

/// How long `stop_all` waits for workers to record an interrupted attempt before killing them.
pub const STOP_GRACE: Duration = Duration::from_secs(30);

/// A worker that ended, and the task it was killed in if the watchdog killed it.
pub struct Ended {
    pub destination: String,
    pub hung: Option<(Task, Timestamp)>,
    /// When the watchdog killed it; whatever recorded state after this is newer.
    pub killed: Option<SystemTime>,
}

struct Worker {
    child: Child,
    task: Option<(Task, Timestamp)>,
    counter: Option<u64>,
    last_advance: Instant,
    killed: Option<SystemTime>,
}

/// The running workers, keyed by destination name, [`CLEANUP`], [`ARCHIVE`] or
/// [`USAGE`].
pub struct Children {
    stall: Duration,
    workers: BTreeMap<String, Worker>,
    events: mpsc::Receiver<(String, WorkerEvent)>,
    sender: mpsc::Sender<(String, WorkerEvent)>,
}

impl Children {
    pub fn new(stall: Duration) -> Self {
        let (sender, events) = mpsc::channel();
        Self {
            stall,
            workers: BTreeMap::new(),
            events,
            sender,
        }
    }

    pub fn is_running(&self, destination: &str) -> bool {
        self.workers.contains_key(destination)
    }

    /// Whether work runs that a daily archive waits for: any but measuring disk usage,
    /// which would otherwise hold backups while the archive drains.
    pub fn busy(&self) -> bool {
        self.workers.keys().any(|label| label != USAGE)
    }

    /// The running workers, labelled by destination, for the daemon record.
    pub fn running(&self) -> Vec<WorkerPid> {
        self.workers
            .iter()
            .map(|(destination, worker)| WorkerPid {
                label: destination.clone(),
                pid: worker.child.id(),
            })
            .collect()
    }

    /// Starts `tend <args>` labelled `destination` in its own process group, so a kill
    /// reaches restic and rule processes.
    pub fn spawn(&mut self, destination: &str, args: &[&OsStr]) -> anyhow::Result<()> {
        let exe = std::env::current_exe().context("cannot find the tend binary")?;
        let mut command = Command::new(exe);
        if destination == ARCHIVE {
            command.env(ARCHIVE_ENV, "1");
        }
        let mut child = command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .with_context(|| format!("cannot start the worker for {destination}"))?;
        let stdout = child.stdout.take().context("worker stdout")?;
        let sender = self.sender.clone();
        let name = destination.to_owned();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(event) = serde_json::from_str(&line)
                    && (name != ARCHIVE || matches!(event, WorkerEvent::Progress { .. }))
                    && sender.send((name.clone(), event)).is_err()
                {
                    break;
                }
            }
        });
        self.workers.insert(
            destination.to_owned(),
            Worker {
                child,
                task: None,
                counter: None,
                last_advance: Instant::now(),
                killed: None,
            },
        );
        Ok(())
    }

    /// Applies pending events, kills stalled workers and returns the workers that ended.
    pub fn poll(&mut self) -> Vec<Ended> {
        while let Ok((destination, event)) = self.events.try_recv() {
            let Some(worker) = self.workers.get_mut(&destination) else {
                continue;
            };
            match event {
                WorkerEvent::Task { task } => {
                    worker.task = Some((task, Timestamp::now()));
                    worker.counter = None;
                    worker.last_advance = Instant::now();
                }
                WorkerEvent::Progress { counter } => {
                    if worker.counter != Some(counter) {
                        worker.counter = Some(counter);
                        worker.last_advance = Instant::now();
                    }
                }
            }
        }
        for (destination, worker) in &mut self.workers {
            if worker.killed.is_none() && worker.last_advance.elapsed() > self.stall {
                let task = match &worker.task {
                    Some((task, _)) => task.to_string(),
                    None if destination == ARCHIVE => "archive".to_owned(),
                    None if destination == USAGE => "measurement".to_owned(),
                    None => "startup".to_owned(),
                };
                log(&format!(
                    "{destination}: {task} made no progress for {}s; killing it",
                    self.stall.as_secs()
                ));
                worker.killed = Some(SystemTime::now());
                signal(&worker.child, Signal::KILL);
            }
        }
        self.reap()
    }

    /// Asks every worker to stop (SIGTERM to its group: restic removes its lock and the worker
    /// records the attempt as interrupted), then kills what is left after [`STOP_GRACE`].
    pub fn stop_all(&mut self) {
        for worker in self.workers.values() {
            signal(&worker.child, Signal::TERM);
        }
        let deadline = Instant::now() + STOP_GRACE;
        while !self.workers.is_empty() && Instant::now() < deadline {
            self.reap();
            thread::sleep(Duration::from_millis(100));
        }
        for worker in self.workers.values_mut() {
            signal(&worker.child, Signal::KILL);
            let _ = worker.child.wait();
        }
        self.workers.clear();
    }

    fn reap(&mut self) -> Vec<Ended> {
        let mut ended = Vec::new();
        self.workers.retain(|destination, worker| {
            let status = match worker.child.try_wait() {
                Ok(None) => return true,
                Ok(Some(status)) => status.to_string(),
                Err(e) => format!("unknown ({e})"),
            };
            // 0: done; 75: another tend process held the destination and the worker said so.
            if worker.killed.is_none()
                && !matches!(status.as_str(), "exit status: 0" | "exit status: 75")
            {
                log(&format!("{destination}: worker ended with {status}"));
            }
            ended.push(Ended {
                destination: destination.clone(),
                killed: worker.killed,
                hung: worker.killed.and_then(|_| worker.task.take()),
            });
            false
        });
        ended
    }
}

fn signal(child: &Child, signal: Signal) {
    // The group exists while its leader is unreaped; ESRCH means it is already gone.
    let _ = kill_process_group(Pid::from_child(child), signal);
}
