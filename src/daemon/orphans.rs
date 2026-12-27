//! Workers a killed daemon left behind. A daemon killed outright cannot stop its workers: they
//! run on unwatched (no stall watchdog) and hold their destination's lock. The daemon record
//! lists the running workers, so the next daemon stops the ones still alive the way a stopping
//! daemon would: SIGTERM to the group (the worker records the attempt as interrupted and restic
//! removes its lock), then SIGKILL after [`STOP_GRACE`].

use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, getpgid, kill_process_group, test_kill_process_group};

use super::{STOP_GRACE, log};
use crate::state::WorkerPid;

/// Stops every recorded worker that is still a tend worker leading its own process group.
pub fn stop(recorded: &[WorkerPid]) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let prefix = format!("{} ", exe.display());
    let orphans: Vec<Pid> = recorded
        .iter()
        .filter_map(|worker| {
            let pid = Pid::from_raw(i32::try_from(worker.pid).ok()?)?;
            is_worker(pid, &prefix, &worker.label).then(|| {
                log(&format!(
                    "orphaned worker {} (pid {}) from a previous daemon; stopping it",
                    worker.label, worker.pid
                ));
                pid
            })
        })
        .collect();
    for &group in &orphans {
        let _ = kill_process_group(group, Signal::TERM);
    }
    let deadline = Instant::now() + STOP_GRACE;
    while orphans.iter().any(|&g| alive(g)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    for &group in orphans.iter().filter(|&&g| alive(g)) {
        log(&format!(
            "orphaned worker (pid {}) ignored SIGTERM; killing it",
            group.as_raw_nonzero()
        ));
        let _ = kill_process_group(group, Signal::KILL);
    }
}

/// Guards against pid reuse: the process leads its own group (workers start with
/// `process_group(0)`) and its command line is this binary running `worker`,
/// `clean-worker` or `usage-worker`, or the recorded daemon archive invocation.
fn is_worker(pid: Pid, exe_prefix: &str, label: &str) -> bool {
    if getpgid(Some(pid)).ok() != Some(pid) {
        return false;
    }
    let Ok(output) = Command::new("ps")
        .args(["-o", "command=", "-p"])
        .arg(pid.as_raw_nonzero().to_string())
        .output()
    else {
        return false;
    };
    let command = String::from_utf8_lossy(&output.stdout);
    let Some(args) = command.strip_prefix(exe_prefix) else {
        return false;
    };
    if label == super::children::ARCHIVE {
        return args.starts_with("--config ") && args.trim_end().ends_with(" archive --apply");
    }
    if label == super::children::USAGE {
        return args.trim_end().ends_with(" usage-worker");
    }
    args.contains(" worker ") || args.contains(" clean-worker ")
}

fn alive(group: Pid) -> bool {
    test_kill_process_group(group).is_ok()
}
