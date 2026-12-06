//! Starlark evaluation in a child process the parent can kill: `tend config-eval` before the
//! config is evaluated in process, and `tend rule-eval` for a rule's `evaluate`.
//!
//! Starlark's own limits (`eval::limit`: call stack, ticks, heap, deadline) end loops between
//! statements, but one builtin operation is not interrupted, and constant folding runs while
//! the file compiles. Measured on starlark 0.14.3: `sorted(range(1000000000))` grew to
//! 2.4 GB in 21 s and then panicked; `"a" * 1000000000` reached 2 GB and ran 2 s past a 2 s
//! deadline. macOS rejects `RLIMIT_AS` and `RLIMIT_DATA` (EINVAL), so the parent watches the
//! child instead: it is killed after [`TIMEOUT`] or once its resident memory passes [`MEMORY`].

use std::ffi::OsStr;
use std::io::{Read, Write as _};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context as _;

/// Wall time a child may take.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// Resident memory a child may reach.
pub const MEMORY: u64 = 512 << 20;
/// How often the child's exit is polled.
const POLL: Duration = Duration::from_millis(20);
/// How often the child's memory is sampled (`ps`), once it has run this long.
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
    let ended = supervise(&mut child);
    let _ = writer.join();
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    ended.map(|success| Answer {
        success,
        stdout,
        stderr,
    })
}

/// Waits for the child within the limits: `Ok(success)` when it exits, `Err(why)` after
/// killing it.
fn supervise(child: &mut Child) -> Result<bool, String> {
    let start = Instant::now();
    let mut next_sample = start + SAMPLE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => {}
            Err(e) => return Err(format!("lost: {e}")),
        }
        let over = if start.elapsed() > TIMEOUT {
            Some(format!(
                "stopped after {} s (time limit)",
                TIMEOUT.as_secs()
            ))
        } else if Instant::now() >= next_sample {
            next_sample = Instant::now() + SAMPLE;
            resident_bytes(child.id())
                .filter(|&bytes| bytes > MEMORY)
                .map(|bytes| {
                    format!(
                        "stopped at {} MiB (memory limit {} MiB)",
                        bytes >> 20,
                        MEMORY >> 20
                    )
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

/// Resident set size of `pid` from `ps`; `None` when it cannot be read (the process ended).
fn resident_bytes(pid: u32) -> Option<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kib: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    Some(kib * 1024)
}

fn reader(mut source: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = source.read_to_end(&mut bytes);
        bytes
    })
}
