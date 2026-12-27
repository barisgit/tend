//! `tend daemon`: the resident scheduler launchd or systemd keeps alive.
//!
//! Each pass re-reads config.star and state, decides per destination what is due (by the
//! age of each destination's last success) and starts one worker process per destination
//! with due work, so destinations never wait for each other and a stuck upload never stalls
//! scheduling. A cleanup worker runs hourly and at once on low disk, beside the destinations'
//! workers (`schedule::cleanup_due`). An opted-in daily archive gets an exclusive slot after
//! due backups drain, before another cleanup can start. With
//! `usage(...)`, a worker nothing waits for measures disk usage. Passes run every `poll`, at once on wake from sleep and when free disk space
//! drops below the low-disk level; triggers that arrive together coalesce into one pass. The
//! watchdog ([`children`]) kills workers whose restic progress stalls. Alerts are delivered as
//! log entries and, on macOS, notifications, at most daily per condition.

mod archive;
mod children;
#[cfg(target_os = "macos")]
mod log_rotation;
mod notify;
mod orphans;
mod probes;
pub mod worker;

use std::ffi::OsStr;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::bail;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::config::{self, Config};
use crate::disk;
use crate::locations::Locations;
use crate::schedule::{self, Alert, CleanTrigger, DestinationRecords, Task};
use crate::state::{DaemonRecord, Lock, LockError, StateDir, UsageRecord};
use crate::upkeep;
use crate::usage;
pub use children::STOP_GRACE;
use children::{ARCHIVE, CLEANUP, Children, USAGE};
use probes::WakeDetector;
pub use worker::{archive_progress, progress};

/// Default time between passes.
pub const DEFAULT_POLL: Duration = Duration::from_secs(60);
/// Default stall window: longer than restic's own 15-minute backend retry loop.
pub const DEFAULT_STALL: Duration = Duration::from_mins(30);
/// How often the loop looks at workers, signals and the clocks.
const TICK: Duration = Duration::from_millis(250);
/// How often free disk space is probed between passes.
const DISK_PROBE: Duration = Duration::from_secs(10);

/// What a worker tells the daemon on stdout, one JSON object per line.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum WorkerEvent {
    /// A task started.
    Task { task: Task },
    /// The current task's progress counter moved.
    Progress { counter: u64 },
}

/// Daemon timing; the defaults serve real use, tests shorten them.
pub struct Options {
    pub poll: Duration,
    pub stall: Duration,
}

/// A timestamped line on stderr: the daemon's log (the `LaunchAgent` sends it to a file).
pub fn log(message: &str) {
    eprintln!(
        "{} {message}",
        Timestamp::now()
            .round(jiff::Unit::Second)
            .unwrap_or_default()
    );
}

/// Runs until SIGTERM or SIGINT; then stops the workers and exits 0.
pub fn run(locations: &Locations, state: &StateDir, options: &Options) -> anyhow::Result<ExitCode> {
    let lock = match state.lock_daemon() {
        Ok(lock) => lock,
        Err(LockError::Busy(_)) => bail!("another tend daemon is running"),
        Err(LockError::Io(e)) => return Err(e),
    };
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, Arc::clone(&stop))?;
    }
    let previous = state.read_daemon()?.unwrap_or_default();
    let mut daemon = Daemon {
        locations,
        state,
        lock,
        record: DaemonRecord {
            pid: std::process::id(),
            started: Some(Timestamp::now()),
            notified: previous.notified,
            ..DaemonRecord::default()
        },
        children: Children::new(options.stall),
        waiting: false,
        cleanup_spawned: None,
        usage_spawned: None,
        draining: false,
        killed_archive: None,
    };
    log(&format!(
        "daemon started (pid {}, config {}, pass every {}s)",
        std::process::id(),
        locations.config_file.display(),
        options.poll.as_secs()
    ));
    orphans::stop(&previous.workers);
    let mut wake = WakeDetector::new();
    let mut next_pass = Instant::now();
    let mut next_disk = Instant::now() + DISK_PROBE;
    let mut low_disk = false;
    while !stop.load(Ordering::Relaxed) {
        let mut ended = daemon.children.poll();
        daemon.record_workers();
        if let Some(slept) = wake.woke() {
            log(&format!("woke after {}s asleep", slept.as_secs()));
            next_pass = Instant::now();
        }
        if Instant::now() >= next_disk {
            next_disk = Instant::now() + DISK_PROBE;
            let low = disk::is_low(disk::free_bytes(&locations.home));
            if low && !low_disk {
                log("free disk space dropped below the low-disk level");
                next_pass = Instant::now();
            }
            low_disk = low;
        }
        daemon.record_hung(&mut ended, options.stall);
        daemon.record_killed_archive();
        if Instant::now() >= next_pass {
            daemon.pass();
            next_pass = Instant::now() + options.poll;
        }
        thread::sleep(TICK);
    }
    log("stopping: asking workers to end");
    daemon.children.stop_all();
    daemon.record_workers();
    if daemon.record_killed_archive() {
        log("archive: the killed worker's failure is not recorded: cleanup is still locked");
    }
    log("daemon stopped");
    Ok(ExitCode::SUCCESS)
}

struct Daemon<'a> {
    locations: &'a Locations,
    state: &'a StateDir,
    lock: Lock,
    record: DaemonRecord,
    children: Children,
    /// Whether the last pass held work back for power, to log only the change.
    waiting: bool,
    /// When this daemon last started a cleanup worker.
    cleanup_spawned: Option<Timestamp>,
    /// When this daemon last started a disk usage measurement.
    usage_spawned: Option<Timestamp>,
    /// A due archive is waiting for the current batch of workers to finish.
    draining: bool,
    /// When the watchdog killed the archive worker whose failure is not yet recorded.
    killed_archive: Option<SystemTime>,
}

impl Daemon<'_> {
    /// One scheduling pass; problems are logged and alerted, never fatal (launchd would only
    /// restart into the same problem).
    fn pass(&mut self) {
        #[cfg(target_os = "macos")]
        match log_rotation::rotate(&self.locations.log_file, log_rotation::ROTATE_AT) {
            Ok(true) => log("rotated the log: the previous one is tend.log.1"),
            Ok(false) => {}
            Err(e) => log(&format!("cannot rotate the log: {e}")),
        }
        let now = Timestamp::now();
        let free = disk::free_bytes(&self.locations.home);
        let (alerts, config_loaded) = match config::load(self.locations) {
            Ok(config) => {
                self.record.blocked = None;
                let mut alerts = self.schedule(&config, now);
                self.archive(&config, now);
                match self.state.archive_error(config.archiving_enabled()) {
                    Ok(Some(message)) => alerts.push(Alert::archive_error(&message)),
                    Ok(None) => (),
                    Err(e) => log(&format!("cannot read archive status: {e:#}")),
                }
                let usage = (!config.usage_roots.is_empty()).then(|| usage::read(self.state, now));
                let cause = usage
                    .as_ref()
                    .and_then(|u| usage::cause(&u.samples, &config.usage_roots, self.locations));
                alerts.extend(self.clean(&config, now, disk::is_low(free), cause.as_deref()));
                if let Some(usage) = usage {
                    self.measure(&config, &usage, now);
                }
                (alerts, true)
            }
            Err(errors) => {
                let detail = errors.first().map_or_else(String::new, ToString::to_string);
                if self.record.blocked.as_deref() != Some(detail.as_str()) {
                    log(&format!(
                        "config.star does not load; nothing is scheduled: {detail}"
                    ));
                }
                let alert = Alert::config_invalid(detail.lines().next().unwrap_or_default());
                self.record.blocked = Some(detail);
                (vec![alert], false)
            }
        };
        // Without a config the other conditions are unknown, not cleared: keep their rate
        // limits so they do not all fire again once it loads.
        let unknown = (!config_loaded).then(|| self.record.notified.clone());
        for alert in schedule::to_deliver(&alerts, &mut self.record.notified, now) {
            notify::deliver(alert);
        }
        for (key, at) in unknown.into_iter().flatten() {
            self.record.notified.entry(key).or_insert(at);
        }
        self.record.workers = self.children.running();
        self.record.last_pass = Some(now);
        self.record.free_bytes = free;
        if let Err(e) = self.state.write_daemon(&self.lock, &self.record) {
            log(&format!("cannot write the daemon record: {e:#}"));
        }
    }

    /// Starts workers for destinations with due work and returns the alerts state raises.
    fn schedule(&mut self, config: &Config, now: Timestamp) -> Vec<Alert> {
        let records = match DestinationRecords::load(config, self.state) {
            Ok(records) => records,
            Err(e) => {
                log(&format!("cannot read state: {e:#}"));
                return Vec::new();
            }
        };
        let due: Vec<&str> = records
            .iter()
            .filter(|r| !self.children.is_running(&r.destination.name))
            .filter(|r| !schedule::plan(r.destination, &r.pairs, &r.upkeep, now).is_empty())
            .map(|r| r.destination.name.as_str())
            .collect();
        if !due.is_empty() && !self.draining && !self.children.is_running(ARCHIVE) {
            let power = probes::power();
            let allowed = power.allows_work();
            if allowed == self.waiting {
                log(&if allowed {
                    "power is fine again; resuming".to_owned()
                } else {
                    format!("on battery ({power:?}); due work waits for power")
                });
                self.waiting = !allowed;
            }
            if allowed {
                for destination in due {
                    let args = [
                        OsStr::new("--config"),
                        self.locations.config_file.as_os_str(),
                        OsStr::new("worker"),
                        OsStr::new(destination),
                    ];
                    match self.children.spawn(destination, &args) {
                        Ok(()) => log(&format!("{destination}: work is due; worker started")),
                        Err(e) => log(&format!("{destination}: {e:#}")),
                    }
                }
            }
        }
        schedule::alerts(&records, now)
    }

    fn archive(&mut self, config: &Config, now: Timestamp) {
        if self.children.is_running(ARCHIVE) {
            return;
        }
        let slot = archive::reserve(
            &self.locations.state_dir,
            now,
            config.archiving_enabled(),
            || probes::power().allows_work(),
            self.children.busy(),
        );
        self.draining = matches!(slot, Ok(archive::Slot::Drain));
        match slot {
            Ok(archive::Slot::Start) => {
                let args = [
                    OsStr::new("--config"),
                    self.locations.config_file.as_os_str(),
                    OsStr::new("archive"),
                    OsStr::new("--apply"),
                ];
                match self.children.spawn(ARCHIVE, &args) {
                    Ok(()) => log("archive: worker started"),
                    Err(e) => log(&format!("archive: {e:#}")),
                }
            }
            Err(e) => log(&format!("cannot reserve the daily archive: {e:#}")),
            Ok(archive::Slot::Free | archive::Slot::Drain) => {}
        }
    }

    /// Starts the cleanup worker when a pass is due and returns the alerts cleanup raises.
    /// The power gate holds it except under low disk.
    fn clean(
        &mut self,
        config: &Config,
        now: Timestamp,
        low_disk: bool,
        cause: Option<&str>,
    ) -> Vec<Alert> {
        let last = match self.state.read_clean() {
            Ok(last) => last,
            Err(e) => {
                log(&format!("cannot read the cleanup record: {e:#}"));
                return Vec::new();
            }
        };
        let due = (config.cleans()
            && !self.draining
            && !self.children.is_running(ARCHIVE)
            && !self.children.is_running(CLEANUP))
        .then(|| schedule::cleanup_due(last.as_ref(), self.cleanup_spawned, low_disk, now))
        .flatten();
        if let Some(trigger) = due
            && (trigger == CleanTrigger::LowDisk || probes::power().allows_work())
        {
            let args = [
                OsStr::new("--config"),
                self.locations.config_file.as_os_str(),
                OsStr::new("clean-worker"),
                OsStr::new("--trigger"),
                OsStr::new(trigger.as_str()),
            ];
            self.cleanup_spawned = Some(now);
            match self.children.spawn(CLEANUP, &args) {
                Ok(()) => log(&format!("cleanup ({}): worker started", trigger.as_str())),
                Err(e) => log(&format!("cleanup: {e:#}")),
            }
        }
        schedule::cleanup_alerts(last.as_ref(), cause)
    }

    /// Starts the disk usage measurement when it is due. Nothing waits for it. It leaves a due
    /// cleanup, asked first in every pass, and a due archive ahead of it.
    fn measure(&mut self, config: &Config, usage: &UsageRecord, now: Timestamp) {
        let held = self.draining
            || [ARCHIVE, CLEANUP, USAGE]
                .iter()
                .any(|label| self.children.is_running(label));
        if held
            || !schedule::usage_due(usage, &config.usage_roots, self.usage_spawned, now)
            || !probes::power().allows_work()
        {
            return;
        }
        let args = [
            OsStr::new("--config"),
            self.locations.config_file.as_os_str(),
            OsStr::new("usage-worker"),
        ];
        self.usage_spawned = Some(now);
        match self.children.spawn(USAGE, &args) {
            Ok(()) => log("disk usage: measurement started"),
            Err(e) => log(&format!("disk usage: {e:#}")),
        }
    }

    /// Writes the daemon record when the set of running workers changed since the last write.
    fn record_workers(&mut self) {
        let running = self.children.running();
        if running == self.record.workers {
            return;
        }
        self.record.workers = running;
        if let Err(e) = self.state.write_daemon(&self.lock, &self.record) {
            log(&format!("cannot write the daemon record: {e:#}"));
        }
    }

    /// Records the task of each worker the watchdog killed, under that destination's lock.
    /// A killed archive worker's failure waits for the cleanup lock.
    fn record_hung(&mut self, ended: &mut [children::Ended], stall: Duration) {
        for end in ended {
            if end.destination == ARCHIVE {
                if let Some(at) = end.killed {
                    self.killed_archive = Some(at);
                    if self.record_killed_archive() {
                        log(
                            "archive: cleanup is locked; the killed worker's failure is recorded once it is free",
                        );
                    }
                }
                continue;
            }
            let Some((task, started)) = end.hung.take() else {
                continue;
            };
            let cause = format!(
                "restic made no progress for {}s; tend's watchdog killed it",
                stall.as_secs()
            );
            let result = self
                .state
                .lock_destination(&end.destination)
                .map_err(anyhow::Error::from)
                .and_then(|lock| {
                    upkeep::record_hung(self.state, &lock, &end.destination, &task, started, &cause)
                });
            if let Err(e) = result {
                log(&format!(
                    "{}: cannot record the killed {task}: {e:#}",
                    end.destination
                ));
            }
        }
    }

    /// Records a killed archive worker's failure when the cleanup lock is free, unless a newer
    /// pass recorded its result first. Returns whether it is still waiting for the lock.
    fn record_killed_archive(&mut self) -> bool {
        let Some(at) = self.killed_archive else {
            return false;
        };
        match archive::record_killed(self.state, at) {
            Ok(archive::Killed::Busy) => return true,
            Ok(archive::Killed::Recorded) => {}
            Ok(archive::Killed::Superseded) => {
                log("archive: a newer pass recorded its result over the killed worker's failure");
            }
            Err(e) => log(&format!("cannot record archive failure: {e:#}")),
        }
        self.killed_archive = None;
        false
    }
}
