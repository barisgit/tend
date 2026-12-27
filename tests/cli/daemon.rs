//! `tend daemon` and `tend check` end to end: real restic repositories, with `pmset`,
//! `osascript` and, for one destination, `restic` itself replaced by scripts on PATH.

use std::fs::{self, File};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::fixture::{
    Sandbox, assert_success, backdate, cargo_project, describe, noise, which, write,
};

/// Four destinations backed up every 2 s: two healthy, one with the wrong password and one
/// whose restic hangs. The healthy two back up, forget and check without waiting for the
/// others; the watchdog kills the hung one; the failing ones raise an overdue alert.
#[test]
fn the_daemon_keeps_healthy_destinations_going_whatever_the_others_do() {
    let sandbox = daemon_sandbox();
    let daemon = Daemon::start(&sandbox);
    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        let status = sandbox.tend_json(&["status", "--json"]);
        if settled(&sandbox, &status) {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon did not settle\nstatus: {status:#}\nlog:\n{}\nnotifications:\n{}",
            daemon.log(),
            sandbox.read("notifications")
        );
        thread::sleep(Duration::from_millis(500));
    };
    let log = daemon.stop();

    for name in ["good1", "good2"] {
        // A backup that completes as the daemon stops skips its forget, so one more
        // snapshot than the policy keeps may remain.
        assert!(
            snapshots(&sandbox, name) <= 2,
            "forget keeps only the newest\n{log}"
        );
        assert_eq!(destination(&status, name)["damaged"], Value::Null);
    }
    assert_eq!(pair(&status, "badpw")["retry"]["failures"], 1);
    assert!(log.contains("hang: backup code made no progress"), "{log}");
    assert!(
        !log.contains("hang: backup code complete"),
        "the hung worker never finishes\n{log}"
    );
    let after = sandbox.tend(&["status"]);
    let text = String::from_utf8_lossy(&after.stdout);
    assert!(text.contains("daemon: not running"), "{text}");
    assert!(text.contains("failed: hung (1x)"), "{text}");
    assert!(text.contains("failed: wrong-password (1x)"), "{text}");
}

/// What the test waits for: both healthy destinations backed up twice, a forget removed
/// the older snapshot and each passed one check; the wrong password and the hang are
/// recorded; an overdue alert went out.
fn settled(sandbox: &Sandbox, status: &Value) -> bool {
    let healthy = ["good1", "good2"].iter().all(|name| {
        let log = sandbox.read("daemon.log");
        let backups = format!("{name}: backup code complete");
        log.matches(&backups).count() >= 2
            && log
                .lines()
                .any(|line| line.contains(&backups) && line.contains("1 snapshot(s) removed"))
            && destination(status, name)["cursor"]["bucket"] == 2
            && !pair(status, name)["forget"]["last_complete"].is_null()
    });
    healthy
        && pair(status, "badpw")["last_attempt"]["failure"] == "wrong-password"
        && pair(status, "hang")["last_attempt"]["failure"] == "hung"
        && if cfg!(target_os = "linux") {
            sandbox.read("daemon.log").contains("alert overdue")
                && sandbox.read("notifications").is_empty()
        } else {
            sandbox.read("notifications").contains("overdue")
        }
}

/// Damage end to end: losing a data pack marks the destination damaged and pauses forget; the
/// repair the alert names (index repair, a backup that stores the data again) and a passing
/// check and drill clear it.
#[test]
fn a_check_marks_a_destination_damaged_until_a_check_passes() {
    let sandbox = Sandbox::new();
    sandbox.config(&format!(
        "backup_set(name = \"code\", roots = [\"{}\"], to = [dest])\n",
        sandbox.path("src").display()
    ));
    fs::create_dir_all(sandbox.path("src")).unwrap();
    fs::write(sandbox.path("src/blob.bin"), noise(256 * 1024)).unwrap();
    sandbox.init_repo("repo");
    assert_success(&sandbox, &["backup"]);

    let first = assert_success(&sandbox, &["check", "dest"]);
    assert!(first.contains("bucket 1/20"), "{first}");
    assert_eq!(
        cursor(&sandbox),
        (2, 1),
        "a passing check advances the cursor"
    );

    fs::remove_file(sandbox.largest_pack()).unwrap();
    let output = sandbox.tend(&["check", "dest"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("repair index"),
        "{}",
        describe(&output)
    );
    let status = sandbox.tend_json(&["status", "--json"]);
    assert!(
        !destination(&status, "dest")["damaged"].is_null(),
        "{status:#}"
    );
    assert_eq!(
        status["data"]["needs_you"][0]["kind"], "damaged",
        "{status:#}"
    );
    assert_eq!(
        cursor(&sandbox),
        (2, 1),
        "damage keeps the bucket to re-read it"
    );

    let backup = assert_success(&sandbox, &["backup"]);
    assert!(backup.contains("forget: paused"), "{backup}");

    let repair = sandbox.restic("repo", &["repair", "index"]);
    assert!(repair.status.success(), "{}", describe(&repair));
    let backup = assert_success(&sandbox, &["backup"]);
    assert!(
        backup.contains("-> dest: complete"),
        "stored again: {backup}"
    );
    let cleared = assert_success(&sandbox, &["check", "dest"]);
    assert!(cleared.contains("bucket 2/20"), "{cleared}");
    let status = sandbox.tend_json(&["status", "--json"]);
    assert_eq!(destination(&status, "dest")["damaged"], Value::Null);
    assert_eq!(cursor(&sandbox), (3, 1));
}

/// A lookup of dropped paths that hangs is killed on its own: the backup before it stays
/// complete and counts no failure.
#[test]
fn a_hung_comparison_does_not_fail_the_backup() {
    let sandbox = Sandbox::new();
    let config = |exclude: &str| {
        sandbox.config(&format!(
            "backup_set(name = \"code\", roots = [\"{}\"], to = [dest], exclude = [{exclude}])\n",
            sandbox.path("src").display()
        ));
        let every = sandbox
            .read("config.star")
            .replacen("repo =", "every = \"5s\", repo =", 1);
        fs::write(sandbox.path("config.star"), every).unwrap();
    };
    config("");
    write(&sandbox.path("src/main.rs"), "fn main() {}");
    write(&sandbox.path("src/notes/idea.txt"), "idea");
    sandbox.init_repo("repo");
    assert_success(&sandbox, &["backup"]);
    config("\"notes/\"");
    sandbox.fake_tool(
        "restic",
        &format!(
            "case \" $* \" in *\" ls \"*) exec sleep 600;; esac\nexec '{}' \"$@\"",
            which("restic").display()
        ),
    );
    sandbox.fake_tool("pmset", "echo \"Now drawing from 'AC Power'\"");
    sandbox.fake_tool("osascript", "true");
    let daemon = Daemon::start(&sandbox);
    wait_for(&daemon, || {
        daemon
            .log()
            .contains("dest: compare code made no progress")
            .then_some(())
    });
    let status = sandbox.tend_json(&["status", "--json"]);
    daemon.stop();
    let pair = pair(&status, "dest");
    assert_eq!(pair["last_attempt"]["outcome"], "complete", "{status:#}");
    assert_eq!(pair["retry"]["failures"], 0, "{status:#}");
}

/// The comparison may stall before restic is asked, on its own state file. The backup before it
/// stays complete and is not due again, so the destination's other sets get their turn.
#[test]
fn a_comparison_stalled_on_its_baseline_neither_fails_nor_repeats_the_backup() {
    let sandbox = Sandbox::new();
    let set = |name: &str| {
        let root = sandbox.path(name);
        write(&root.join("a.txt"), name);
        format!(
            "backup_set(name = \"{name}\", roots = [\"{}\"], to = [dest])\n",
            root.display()
        )
    };
    sandbox.config(&(set("code") + &set("docs")));
    sandbox.init_repo("repo");
    // Reading a FIFO nobody writes to blocks, as a hung filesystem does.
    let sets = sandbox.path("state/tend/dests/dest/sets");
    fs::create_dir_all(&sets).unwrap();
    let fifo = Command::new("mkfifo")
        .arg(sets.join("code.selection"))
        .status();
    assert!(fifo.unwrap().success());
    sandbox.fake_tool("pmset", "echo \"Now drawing from 'AC Power'\"");
    sandbox.fake_tool("osascript", "true");
    let daemon = Daemon::start(&sandbox);
    wait_for(&daemon, || {
        daemon
            .log()
            .contains("dest: backup docs complete")
            .then_some(())
    });
    let status = sandbox.tend_json(&["status", "--json"]);
    let log = daemon.stop();
    assert!(log.contains("dest: compare code made no progress"), "{log}");
    let pairs = status["data"]["pairs"].as_array().unwrap();
    let code = pairs.iter().find(|pair| pair["set"] == "code").unwrap();
    assert_eq!(code["last_attempt"]["outcome"], "complete", "{status:#}");
    assert_eq!(code["retry"]["failures"], 0, "{status:#}");
    let postponed = &code["comparison_postponed"];
    assert_eq!(postponed["error"]["failure"], "hung", "{status:#}");
    assert_eq!(snapshots(&sandbox, "repo"), 2, "one of each set\n{log}");
}

/// A daemon killed outright leaves its worker running unwatched and holding the destination
/// lock; the next daemon finds it in the daemon record and stops its process group.
#[test]
fn a_new_daemon_stops_the_workers_a_killed_daemon_left_behind() {
    let sandbox = Sandbox::new();
    sandbox.config(&format!(
        "backup_set(name = \"code\", roots = [\"{}\"], to = [dest])\n",
        sandbox.path("src").display()
    ));
    write(&sandbox.path("src/main.rs"), "fn main() {}");
    sandbox.fake_tool("restic", "exec sleep 600");
    sandbox.fake_tool("pmset", "echo \"Now drawing from 'AC Power'\"");
    sandbox.fake_tool("osascript", "true");

    let mut first = Daemon::start_logging(&sandbox, "first.log");
    let worker = wait_for(&first, || {
        let status = sandbox.tend_json(&["status", "--json"]);
        status["data"]["daemon"]["record"]["workers"][0]["pid"].as_i64()
    });
    let worker = rustix::process::Pid::from_raw(i32::try_from(worker).unwrap()).unwrap();
    first.child.kill().unwrap();
    first.child.wait().unwrap();
    assert!(group_alive(worker), "the worker outlives a killed daemon");

    let second = Daemon::start_logging(&sandbox, "second.log");
    wait_for(&second, || (!group_alive(worker)).then_some(()));
    let log = second.stop();
    assert!(
        log.contains(&format!(
            "orphaned worker dest (pid {})",
            worker.as_raw_nonzero()
        )),
        "{log}"
    );
    assert!(
        !log.contains("ignored SIGTERM"),
        "it stops on SIGTERM\n{log}"
    );
}

#[cfg(target_os = "macos")]
/// Under launchd the daemon's stderr is `~/Library/Logs/tend.log`; once that passes 10 MiB
/// the daemon moves it to `tend.log.1` and goes on logging into a fresh file.
#[test]
fn the_daemon_rotates_its_launchd_log() {
    let sandbox = Sandbox::new();
    sandbox.config("");
    let log = "home/Library/Logs/tend.log";
    let old = format!("old\n{}\n", "x".repeat(10 * 1024 * 1024));
    write(&sandbox.path(log), &old);
    let stderr = File::options()
        .append(true)
        .open(sandbox.path(log))
        .unwrap();
    let child = sandbox
        .command(&["daemon", "--poll", "1"])
        .env("HOME", sandbox.path("home"))
        .stdout(stderr.try_clone().unwrap())
        .stderr(stderr)
        .spawn()
        .unwrap();
    let daemon = Daemon {
        sandbox: &sandbox,
        child,
        log,
    };
    wait_for(&daemon, || daemon.log().contains("rotated").then_some(()));
    let fresh = daemon.stop();
    assert!(fresh.len() < 4096, "{}", &fresh[..200]);
    assert!(fresh.contains("daemon stopped"), "{fresh}");
    let rotated = sandbox.read("home/Library/Logs/tend.log.1");
    assert!(rotated.starts_with("old\n"), "the old log moved aside");
}

/// Polls `probe` for 30 s; panics with the end of the daemon's log if it never yields.
/// The cleanup worker removes a delete-mode rule's artifact while the `hang` destination's
/// backup is stuck: cleanup never waits for backups.
#[test]
fn the_daemon_cleans_beside_a_hung_backup() {
    let sandbox = daemon_sandbox();
    let work = sandbox.path("work");
    cargo_project(&work.join("p"), true);
    backdate(&work.join("p/target"));
    let config = sandbox.read("config.star")
        + &format!(
            "load(\"std.star\", \"std_artifacts\", \"std_idle\")\n\
         rule(name = \"art\", mode = \"delete\", evaluate = std_idle, \
         scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
            work.display()
        );
    fs::write(sandbox.path("config.star"), config).unwrap();
    let daemon = Daemon::start(&sandbox);
    let status = wait_for(&daemon, || {
        let status = sandbox.tend_json(&["status", "--json"]);
        (!status["data"]["cleanup"].is_null()).then_some(status)
    });
    let log = daemon.log();
    assert!(!work.join("p/target").exists(), "{status:#}\n{log}");
    assert!(work.join("p/Cargo.toml").exists());
    // The trigger is `low-disk` when the Mac running the test has under 50 GiB free.
    let trigger = status["data"]["cleanup"]["trigger"].as_str().unwrap();
    assert!(["hourly", "low-disk"].contains(&trigger), "{status:#}");
    assert_eq!(status["data"]["cleanup"]["removed"], 1, "{status:#}");
    assert!(
        log.contains(&format!("cleanup ({trigger}): removed 1")),
        "{log}"
    );
    assert!(
        !log.contains("hang: backup code made no progress"),
        "cleanup finished before the watchdog freed the hung destination\n{log}"
    );
    daemon.stop();
}

pub fn wait_for<T>(daemon: &Daemon, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(found) = probe() {
            return found;
        }
        let log = daemon.log();
        let tail: Vec<&str> = log.lines().rev().take(40).collect();
        assert!(
            Instant::now() < deadline,
            "timed out\nlog (last lines, newest first):\n{}",
            tail.join("\n")
        );
        thread::sleep(Duration::from_millis(200));
    }
}

fn group_alive(leader: rustix::process::Pid) -> bool {
    rustix::process::test_kill_process_group(leader).is_ok()
}

fn daemon_sandbox() -> Sandbox {
    let sandbox = Sandbox::new();
    write(&sandbox.path("src/main.rs"), "fn main() {}");
    write(&sandbox.path("wrong-password"), "not the password");
    for repo in ["good1", "good2", "badpw", "hang"] {
        sandbox.init_repo(repo);
    }
    let restic = which("restic");
    sandbox.fake_tool(
        "restic",
        &format!(
            "case \"$*\" in *{}*) exec sleep 600;; esac\nexec '{}' \"$@\"",
            sandbox.path("hang").display(),
            restic.display()
        ),
    );
    sandbox.fake_tool("pmset", "echo \"Now drawing from 'AC Power'\"");
    sandbox.fake_tool(
        "osascript",
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'",
            sandbox.path("notifications").display()
        ),
    );
    let destination = |name: &str, password: &str| {
        format!(
            "{name} = destination(name = \"{name}\", repo = \"{}\", password = \
             password_file(\"{}\"), every = \"2s\", keep = keep(daily = 1))\n",
            sandbox.path(name).display(),
            sandbox.path(password).display()
        )
    };
    let config = [
        "machine = \"test\"\n".to_owned(),
        destination("good1", "password"),
        destination("good2", "password"),
        destination("badpw", "wrong-password"),
        destination("hang", "password"),
        format!(
            "backup_set(name = \"code\", roots = [\"{}\"], to = [good1, good2, badpw, hang])\n",
            sandbox.path("src").display()
        ),
    ];
    fs::write(sandbox.path("config.star"), config.concat()).unwrap();
    sandbox
}

/// A running `tend daemon` with short timings, stopped with SIGTERM.
pub struct Daemon<'a> {
    sandbox: &'a Sandbox,
    child: Child,
    log: &'static str,
}

impl<'a> Daemon<'a> {
    pub fn start(sandbox: &'a Sandbox) -> Self {
        Self::start_logging(sandbox, "daemon.log")
    }

    /// Starts a daemon whose stderr goes to `log` in the sandbox.
    fn start_logging(sandbox: &'a Sandbox, log: &'static str) -> Self {
        let command = sandbox.command(&["daemon", "--poll", "1", "--stall", "10"]);
        Self::spawn(sandbox, log, command)
    }

    /// Starts a daemon whose home folder is `home`.
    pub fn start_at(sandbox: &'a Sandbox, home: &Path) -> Self {
        let mut command = sandbox.command(&["daemon", "--poll", "1", "--stall", "10"]);
        command.env("HOME", home);
        Self::spawn(sandbox, "daemon.log", command)
    }

    fn spawn(sandbox: &'a Sandbox, log: &'static str, mut command: Command) -> Self {
        let file = File::create(sandbox.path(log)).unwrap();
        let child = command.stdout(Stdio::null()).stderr(file).spawn().unwrap();
        Self {
            sandbox,
            child,
            log,
        }
    }

    pub fn log(&self) -> String {
        self.sandbox.read(self.log)
    }

    /// Stops the daemon as launchd would and returns its log.
    pub fn stop(mut self) -> String {
        let pid = rustix::process::Pid::from_child(&self.child);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        let deadline = Instant::now() + Duration::from_secs(40);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the daemon ignored SIGTERM");
            thread::sleep(Duration::from_millis(100));
        };
        let log = self.log();
        assert!(status.success(), "{status}\n{log}");
        assert!(log.contains("daemon stopped"), "{log}");
        log
    }
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn pair<'a>(status: &'a Value, destination: &str) -> &'a Value {
    find(&status["data"]["pairs"], "destination", destination)
}

fn destination<'a>(status: &'a Value, name: &str) -> &'a Value {
    find(&status["data"]["destinations"], "name", name)
}

fn find<'a>(list: &'a Value, key: &str, value: &str) -> &'a Value {
    list.as_array()
        .and_then(|items| items.iter().find(|item| item[key] == value))
        .unwrap_or(&Value::Null)
}

fn cursor(sandbox: &Sandbox) -> (u64, u64) {
    let status = sandbox.tend_json(&["status", "--json"]);
    let cursor = &destination(&status, "dest")["cursor"];
    (
        cursor["bucket"].as_u64().unwrap(),
        cursor["cycle"].as_u64().unwrap(),
    )
}

fn snapshots(sandbox: &Sandbox, repo: &str) -> usize {
    let output = sandbox.restic(repo, &["snapshots", "--json"]);
    assert!(output.status.success(), "{}", describe(&output));
    serde_json::from_slice::<Value>(&output.stdout)
        .unwrap()
        .as_array()
        .unwrap()
        .len()
}

#[cfg(target_os = "linux")]
#[test]
fn agent_print_emits_a_user_unit_and_rejects_injected_directives() {
    let sandbox = Sandbox::new();
    let unit = sandbox.tend(&["agent", "print", "--program", "/opt/tend/bin/tend"]);
    assert!(unit.status.success(), "{}", describe(&unit));
    let text = String::from_utf8(unit.stdout).unwrap();
    assert!(
        text.contains("ExecStart=/opt/tend/bin/tend daemon\n"),
        "{text}"
    );
    assert!(text.contains("WantedBy=default.target"));
    let invalid = sandbox.tend(&["agent", "print", "--program", "/x\nExecStart=/bad"]);
    assert!(!invalid.status.success() && invalid.stdout.is_empty());
}
