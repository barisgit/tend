//! Declared commands as cleanup actions, and the `unless_running` process check.
//!
//! A command runs with its declared argv (`argv[0]` resolved when the config loaded), no shell,
//! `cwd` `/`, an environment of only `PATH` and `HOME`, stdin closed, in its own process group,
//! which is killed when the command times out, once it exits, and when tend is told to stop.
//! What it frees is the change in free space around the run: approximate, since anything else
//! writing meanwhile counts too.

use std::collections::HashSet;
use std::io::Read;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde::{Deserialize, Serialize};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::low_level::emulate_default_handler;

use crate::config::DeclaredCommand;

/// How often a running command's exit is polled.
const POLL: Duration = Duration::from_millis(50);
/// How often the daemon's watchdog hears that a long command is still running.
const PROGRESS: Duration = Duration::from_secs(10);
/// Output kept per stream, for the last line shown as the result's detail.
const TAIL: usize = 4096;
/// How long the output streams may stay open once the command's group is gone.
const CLOSE: Duration = Duration::from_secs(1);

/// How a command run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunResult {
    /// Exited 0.
    Done,
    /// Exited non-zero, was killed by a signal, or could not start.
    Failed,
    /// Ran past its timeout and was killed.
    TimedOut,
    /// tend was told to stop (SIGTERM, SIGINT, SIGHUP) and killed it first.
    Interrupted,
}

impl RunResult {
    pub fn label(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::TimedOut => "timed out",
            Self::Interrupted => "interrupted",
        }
    }
}

/// What one run did.
pub struct Outcome {
    pub result: RunResult,
    pub exit: Option<i32>,
    /// The command's last output line, or why it failed.
    pub detail: Option<String>,
}

/// Why the wait for a command ended.
enum Ended {
    Exited,
    TimedOut,
    Interrupted(i32),
    Lost(String),
}

/// The signal (SIGTERM, SIGINT, SIGHUP) that asked tend to stop while commands run; 0 for none.
/// Registered at the first run: until then the signals keep their default action.
fn stop_signal() -> &'static Arc<AtomicUsize> {
    static SIGNAL: OnceLock<Arc<AtomicUsize>> = OnceLock::new();
    SIGNAL.get_or_init(|| {
        let flag = Arc::new(AtomicUsize::new(0));
        for signal in [SIGTERM, SIGINT, SIGHUP] {
            let value = usize::try_from(signal).unwrap_or_default();
            let _ = signal_hook::flag::register_usize(signal, Arc::clone(&flag), value);
        }
        flag
    })
}

/// Ends tend as the stop signal would have, once a run has been recorded. While commands run,
/// SIGTERM, SIGINT and SIGHUP only set a flag so the command can be killed and recorded first.
pub fn stop_if_asked() {
    let signal = stop_signal().load(Ordering::Relaxed);
    if signal != 0 {
        let _ = emulate_default_handler(i32::try_from(signal).unwrap_or(SIGTERM));
        std::process::exit(1);
    }
}

/// Runs `command` within its timeout; `progress` is called every [`PROGRESS`] meanwhile.
pub fn execute(command: &DeclaredCommand, home: &Path, progress: &mut dyn FnMut()) -> Outcome {
    let failed = |detail: String| Outcome {
        result: RunResult::Failed,
        exit: None,
        detail: Some(detail),
    };
    let program = match &command.program {
        Ok(program) => program,
        Err(why) => return failed(why.clone()),
    };
    stop_signal();
    let mut child = Command::new(program);
    child
        .args(&command.argv[1..])
        .current_dir("/")
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(path) = std::env::var_os("PATH") {
        child.env("PATH", path);
    }
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("cannot start {}: {e}", program.display())),
    };
    let stdout = child.stdout.take().map(tail);
    let stderr = child.stderr.take().map(tail);
    let ended = wait(&child, command.timeout, progress);
    // Whatever the command started ends with it. The leader is not reaped until then, so its
    // pid, the group id, cannot be reused in between.
    let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
    let status = child.wait();
    let (stdout, stderr) = (last_line(stdout), last_line(stderr));
    match (ended, status) {
        (Ended::Exited, Ok(status)) if status.success() => Outcome {
            result: RunResult::Done,
            exit: Some(0),
            detail: stdout.or(stderr),
        },
        (Ended::Exited, Ok(status)) => Outcome {
            result: RunResult::Failed,
            exit: status.code(),
            detail: Some(
                stderr
                    .or(stdout)
                    .map_or_else(|| status.to_string(), |line| format!("{status}: {line}")),
            ),
        },
        (Ended::TimedOut, _) => Outcome {
            result: RunResult::TimedOut,
            exit: None,
            detail: Some(format!(
                "killed after {} s (timeout)",
                command.timeout.as_secs()
            )),
        },
        (Ended::Interrupted(signal), _) => Outcome {
            result: RunResult::Interrupted,
            exit: None,
            detail: Some(format!("killed: tend received signal {signal}")),
        },
        (Ended::Lost(why), _) => failed(why),
        (Ended::Exited, Err(e)) => failed(format!("lost the command: {e}")),
    }
}

/// Waits for `child` to exit without reaping it, until its timeout or a stop signal.
fn wait(child: &Child, timeout: Duration, progress: &mut dyn FnMut()) -> Ended {
    let pid = Pid::from_child(child);
    let started = Instant::now();
    let mut heard = started;
    loop {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        match waitid(WaitId::Pid(pid), options) {
            Ok(Some(status)) if status.exited() || status.killed() || status.dumped() => {
                return Ended::Exited;
            }
            Ok(_) => {}
            Err(e) => return Ended::Lost(format!("lost the command: {e}")),
        }
        let signal = stop_signal().load(Ordering::Relaxed);
        if signal != 0 {
            return Ended::Interrupted(i32::try_from(signal).unwrap_or_default());
        }
        if started.elapsed() > timeout {
            return Ended::TimedOut;
        }
        if heard.elapsed() >= PROGRESS {
            heard = Instant::now();
            progress();
        }
        thread::sleep(POLL);
    }
}

/// Keeps the last [`TAIL`] bytes of a stream, delivered when it closes.
fn tail(mut source: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buffer = [0; 8192];
        while let Ok(n) = source.read(&mut buffer) {
            if n == 0 {
                break;
            }
            kept.extend_from_slice(&buffer[..n]);
            if kept.len() > 2 * TAIL {
                kept.drain(..kept.len() - TAIL);
            }
        }
        let _ = sender.send(kept);
    });
    receiver
}

/// The stream's last non-empty line. A process that left the command's group may hold the
/// stream open: after [`CLOSE`] its output is given up, not waited for.
fn last_line(stream: Option<mpsc::Receiver<Vec<u8>>>) -> Option<String> {
    let bytes = stream?.recv_timeout(CLOSE).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    Some(line.chars().take(300).collect())
}

/// The names of running processes other than tend and its ancestors (a shell running
/// `tend clean --rule pnpm` is not pnpm): each executable's basename and the
/// basename of every argument, so a script run by an interpreter or launcher (`node …/pnpm`,
/// `corepack pnpm`) is found by its own name. Matching too much only delays a rule.
pub struct Running(HashSet<String>);

impl Running {
    /// One `ps` listing; `Err` means every rule with `unless_running` counts as blocked.
    pub fn snapshot() -> Result<Self, String> {
        let list = |column: &str| {
            let output = Command::new("/bin/ps")
                .args(["-axww", "-o", column])
                .output()
                .map_err(|e| format!("cannot run ps: {e}"))?;
            if !output.status.success() || output.stdout.is_empty() {
                return Err(format!("ps listed nothing ({})", output.status));
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let parents: std::collections::HashMap<u32, u32> = list("pid=,ppid=")?
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace().map(str::parse);
                Some((fields.next()?.ok()?, fields.next()?.ok()?))
            })
            .collect();
        let mut own = HashSet::new();
        let mut pid = std::process::id();
        while pid > 1 && own.insert(pid.to_string()) {
            pid = parents.get(&pid).copied().unwrap_or(0);
        }
        let mut names = HashSet::new();
        for column in ["pid=,comm=", "pid=,args="] {
            for line in list(column)?.lines() {
                let line = line.trim_start();
                let (pid, rest) = line.split_once(' ').unwrap_or((line, ""));
                if own.contains(pid) {
                    continue;
                }
                let words: Vec<&str> = if column == "pid=,comm=" {
                    vec![rest.trim()]
                } else {
                    rest.split_whitespace().collect()
                };
                names.extend(
                    words
                        .into_iter()
                        .map(|w| w.rsplit('/').next().unwrap_or(w).to_owned()),
                );
            }
        }
        Ok(Self(names))
    }

    /// The first of `names` that is running.
    pub fn any<'n>(&self, names: &'n [String]) -> Option<&'n str> {
        names
            .iter()
            .find(|n| self.0.contains(n.as_str()))
            .map(String::as_str)
    }
}

/// Why a rule with `unless_running` may not act now, from `running` (a snapshot or why it
/// could not be taken); `None` when it may.
pub fn blocked(names: &[String], running: &Result<Running, String>) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    match running {
        Ok(running) => running.any(names).map(|name| format!("{name} is running")),
        Err(e) => Some(e.clone()),
    }
}
