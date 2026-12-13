//! Starlark evaluation in a child process the parent can kill: `tend config-eval` before the
//! config is evaluated in process, and `tend rule-eval` for a rule's `evaluate`.
//!
//! Starlark's own limits (`eval::limit`: call stack, ticks, heap, deadline) end loops between
//! statements, but one builtin operation is not interrupted, and constant folding runs while
//! the file compiles. Measured on starlark 0.14.3: `sorted(range(1000000000))` grew to
//! 2.4 GB in 21 s and then panicked; `"a" * 1000000000` reached 2 GB and ran 2 s past a 2 s
//! deadline. macOS rejects `RLIMIT_AS` and `RLIMIT_DATA` (EINVAL), so the parent watches the
//! child instead: it is killed once it has used [`CPU_TIME`] or its resident memory passes
//! [`MEMORY`].
//!
//! The time limit counts CPU time, not wall time: the daemon and its children run at
//! background priority, and on a busy Mac a 5 ms evaluation waited 10 s for a CPU. A child
//! that waits has done no work, so it is not stopped for waiting.

use std::ffi::OsStr;
use std::io::{Read, Write as _};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context as _;

/// CPU time a child may use.
pub const CPU_TIME: Duration = Duration::from_secs(10);
/// Resident memory a child may reach.
pub const MEMORY: u64 = 512 << 20;
/// How often the child's exit is polled.
const POLL: Duration = Duration::from_millis(20);
/// How often the child's memory and CPU time are sampled (`ps`), once it has run this long.
const SAMPLE: Duration = Duration::from_millis(100);

/// How a child that ended by itself ended.
pub struct Answer {
    pub success: bool,
    pub stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Answer {
    /// The child's error line, without the `error: ` prefix.
    pub fn error(&self) -> String {
        let text = String::from_utf8_lossy(&self.stderr);
        let text = text.trim();
        let message = text.strip_prefix("error: ").unwrap_or(text);
        if message.is_empty() {
            "the process ended without an answer".to_owned()
        } else {
            message.to_owned()
        }
    }
}

/// Runs `tend <args>` with `input` on stdin; `Err` says why the child was stopped or could
/// not start.
pub fn run(args: &[&OsStr], input: Vec<u8>) -> Result<Answer, String> {
    let exe = std::env::current_exe().map_err(|e| format!("not started: {e}"))?;
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("not started: {e}"))?;
    let streams = (|| {
        let mut stdin = child.stdin.take().context("stdin")?;
        let writer = thread::spawn(move || stdin.write_all(&input));
        let stdout = reader(child.stdout.take().context("stdout")?);
        let stderr = reader(child.stderr.take().context("stderr")?);
        anyhow::Ok((writer, stdout, stderr))
    })();
    let (writer, stdout, stderr) = match streams {
        Ok(streams) => streams,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("not started: {e}"));
        }
    };
    let ended = supervise(&mut child, CPU_TIME);
    let _ = writer.join();
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    ended.map(|success| Answer {
        success,
        stdout,
        stderr,
    })
}

/// Waits for the child within the limits, `cpu_time` and [`MEMORY`]: `Ok(success)` when it
/// exits, `Err(why)` after killing it.
fn supervise(child: &mut Child, cpu_time: Duration) -> Result<bool, String> {
    let mut next_sample = Instant::now() + SAMPLE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => {}
            Err(e) => return Err(format!("lost: {e}")),
        }
        let over = if Instant::now() >= next_sample {
            next_sample = Instant::now() + SAMPLE;
            usage(child.id()).and_then(|(bytes, used)| {
                if used > cpu_time {
                    Some(format!(
                        "stopped after {} s of CPU time (time limit)",
                        cpu_time.as_secs()
                    ))
                } else if bytes > MEMORY {
                    Some(format!(
                        "stopped at {} MiB (memory limit {} MiB)",
                        bytes >> 20,
                        MEMORY >> 20
                    ))
                } else {
                    None
                }
            })
        } else {
            None
        };
        if let Some(why) = over {
            let _ = child.kill();
            let _ = child.wait();
            return Err(why);
        }
        thread::sleep(POLL);
    }
}

/// Resident set size and CPU time of `pid` from `ps`; `None` when they cannot be read (the
/// process ended).
fn usage(pid: u32) -> Option<(u64, Duration)> {
    let output = Command::new("/bin/ps")
        .args(["-o", "rss=,time=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split_whitespace();
    let kib: u64 = fields.next()?.parse().ok()?;
    // `[[hours:]minutes:]seconds.hundredths`
    let seconds = fields.next()?.split(':').try_fold(0.0, |total, part| {
        Some(total * 60.0 + part.parse::<f64>().ok()?)
    })?;
    Some((kib * 1024, Duration::from_secs_f64(seconds)))
}

fn reader(mut source: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = source.read_to_end(&mut bytes);
        bytes
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn(script: &str) -> Child {
        Command::new("sh").args(["-c", script]).spawn().unwrap()
    }

    #[test]
    fn a_child_that_waits_past_the_limit_is_not_stopped() {
        // A child waiting without CPU, like one starved at background priority on a busy Mac.
        let mut child = spawn("sleep 2");
        assert_eq!(supervise(&mut child, Duration::from_secs(1)), Ok(true));
    }

    #[test]
    fn a_child_that_computes_past_the_limit_is_stopped() {
        let mut child = spawn("while :; do :; done");
        let start = Instant::now();
        let why = supervise(&mut child, Duration::from_secs(1)).unwrap_err();
        assert!(why.contains("time limit"), "{why}");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }
}
