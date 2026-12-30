//! Declared commands, with a fake tool in the sandbox: they run when their `due` says so and
//! no failure holds them back, only in delete mode and a real pass, with a
//! reduced environment, never while an `unless_running` process lives, within their timeout,
//! and are checked by `check-config`.

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::fixture::{Sandbox, describe, write};

const LEDGER: &str = "state/tend/clean/ledger.jsonl";

/// An executable script at `tools/<name>` (not on PATH) that appends its arguments to
/// `<name>.ran` and writes its environment, working directory and that directory's entries
/// beside it, then runs `rest`.
fn tool(sandbox: &Sandbox, name: &str, rest: &str) -> PathBuf {
    let path = sandbox.path(&format!("tools/{name}"));
    let out = sandbox.path(name);
    write(
        &path,
        &format!(
            "#!/bin/sh\necho \"$@\" >> '{o}.ran'\nenv > '{o}.env'\npwd > '{o}.pwd'\nls -A > '{o}.ls'\n{rest}\n",
            o = out.display()
        ),
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// `command(name = ..., argv = ..., due = <always>, mode = "delete")`, with `extra` arguments.
fn command(name: &str, argv: &[&str], extra: &str) -> String {
    format!(
        "command(name = \"{name}\", argv = {argv:?}, due = lambda ctx: True, mode = \"delete\"{extra})\n"
    )
}

/// A ledger holding runs of `name`: (minutes ago, result) each, oldest first.
fn ledger(sandbox: &Sandbox, name: &str, runs: &[(i64, &str)]) {
    let mut text = String::new();
    for (n, (minutes, result)) in runs.iter().enumerate() {
        let at = jiff::Timestamp::now() - jiff::SignedDuration::from_mins(*minutes);
        let _ = write!(
            text,
            "{{\"at\":\"{at}\",\"id\":\"1-1-{n}\",\"event\":\"command-start\",\"command\":\"{name}\",\"argv\":[]}}\n\
             {{\"at\":\"{at}\",\"id\":\"1-1-{n}\",\"event\":\"command-end\",\"result\":\"{result}\",\"exit\":1,\"freed_about\":0,\"detail\":\"exit 1\"}}\n"
        );
    }
    write(&sandbox.path(LEDGER), &text);
}

/// `due` of command `name` answered by tend's contained child, for `ctx.low_disk` and a last
/// run (`finished` seconds ago, `low_disk`, `ok`).
fn due(sandbox: &Sandbox, name: &str, low_disk: bool, last: Option<(u64, bool, bool)>) -> bool {
    let now = jiff::Timestamp::now().as_second().unsigned_abs();
    let last_run = last.map_or(Value::Null, |(ago, low_disk, ok)| {
        serde_json::json!({"finished": now - ago, "low_disk": low_disk, "ok": ok})
    });
    let request = serde_json::json!({
        "ctx": {"now": now, "home": "/", "low_disk": low_disk, "free_bytes": 0},
        "last_run": last_run,
    });
    let mut child = sandbox
        .command(&["due-eval", name])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", describe(&output));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn ledger_events(sandbox: &Sandbox) -> Vec<String> {
    sandbox
        .read(LEDGER)
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["event"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

/// The command saw `PATH` and `HOME`, and nothing of tend's own environment.
fn assert_only_path_and_home(env: &str) {
    let names: Vec<&str> = env.lines().filter_map(|l| l.split('=').next()).collect();
    assert!(names.contains(&"PATH") && names.contains(&"HOME"), "{env}");
    for leaked in ["TEND_TEST_SECRET", "XDG_STATE_HOME", "RESTIC_CACHE_DIR"] {
        assert!(
            !names.contains(&leaked),
            "{leaked} reached the command: {env}"
        );
    }
}

#[test]
fn a_due_command_runs_with_only_path_and_home_in_an_empty_writable_directory() {
    let sandbox = Sandbox::new();
    // pnpm writes a temp file in its working directory, which fails in a read-only `/`.
    let prune = tool(
        &sandbox,
        "prune",
        "echo temp > ./_tmp_1 || exit 1\necho pruned 3 packages",
    );
    sandbox.config(&command("prune", &[prune.to_str().unwrap(), "--all"], ""));
    let output = sandbox
        .command(&["clean", "--json"])
        .env("TEND_TEST_SECRET", "leak")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let ran = &report["data"]["ran"][0];
    assert_eq!(ran["result"], "done", "{report:#}");
    assert_eq!(ran["argv"][0], prune.display().to_string());
    assert_eq!(ran["detail"], "pruned 3 packages");
    assert!(ran["freed_about"].is_i64(), "{report:#}");
    assert_eq!(sandbox.read("prune.ran"), "--all\n");
    // tend's own directory under the temp directory, empty at the start and gone after the run.
    let cwd = PathBuf::from(sandbox.read("prune.pwd").trim_end());
    assert_eq!(cwd.parent(), Some(sandbox.path("tmp").as_path()));
    let name = cwd.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("tend-command-"), "{}", cwd.display());
    assert_eq!(sandbox.read("prune.ls"), "");
    assert_eq!(fs::read_dir(sandbox.path("tmp")).unwrap().count(), 0);
    assert_only_path_and_home(&sandbox.read("prune.env"));
    assert_eq!(ledger_events(&sandbox), ["command-start", "command-end"]);
    let status = sandbox.tend_json(&["status", "--json"]);
    let cleanup = &status["data"]["cleanup"];
    assert_eq!(cleanup["commands_ran"], 1, "{status:#}");
    let record = &cleanup["commands"]["prune"];
    assert_eq!(record["last_run"]["ok"], true, "{status:#}");
}

#[test]
fn std_every_is_due_after_its_period_after_a_failure_and_once_per_low_disk_episode() {
    let sandbox = Sandbox::new();
    sandbox.config(
        "load(\"std.star\", \"std_every\")\n\
         command(name = \"weekly\", argv = [\"/bin/echo\"], due = std_every(\"7d\"))\n\
         command(name = \"eager\", argv = [\"/bin/echo\"], due = std_every(\"7d\", low_disk = True))\n",
    );
    let hour = 3600;
    let week = 7 * 24 * hour;
    for (name, low_disk, last, expected) in [
        ("weekly", false, None, true),
        ("weekly", false, Some((hour, false, true)), false),
        ("weekly", false, Some((week + 1, false, true)), true),
        ("weekly", false, Some((hour, false, false)), true),
        ("weekly", true, Some((hour, false, true)), false),
        ("eager", true, Some((hour, false, true)), true),
        ("eager", true, Some((hour, true, true)), false),
        ("eager", false, Some((hour, false, true)), false),
    ] {
        assert_eq!(
            due(&sandbox, name, low_disk, last),
            expected,
            "{name}, low disk {low_disk}, last run {last:?}"
        );
    }

    // A real pass records the run, so the next plan sees it. A name may start with a dash.
    sandbox.config(
        "load(\"std.star\", \"std_every\")\n\
         command(name = \"-weekly\", argv = [\"/bin/echo\"], due = std_every(\"7d\"), mode = \"delete\")\n",
    );
    ledger(&sandbox, "-weekly", &[(8 * 24 * 60, "done")]);
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["runs"][0]["verdict"], "would-run", "{plan:#}");
    let pass = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(pass["data"]["ran"][0]["result"], "done", "{pass:#}");
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["runs"][0]["verdict"], "not-due", "{plan:#}");
}

#[test]
fn a_failing_due_is_the_commands_error_and_backoff_overrides_due() {
    let sandbox = Sandbox::new();
    sandbox.config(
        "command(name = \"broken\", argv = [\"/bin/echo\"], due = lambda ctx: ctx.nope, mode = \"delete\")\n\
         command(name = \"vague\", argv = [\"/bin/echo\"], due = lambda ctx: \"yes\", mode = \"delete\")\n",
    );
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["ok"], true, "{check:#}");
    let output = sandbox.tend(&["clean", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let runs = &report["data"]["runs"];
    assert_eq!(runs[0]["verdict"], "error", "{report:#}");
    assert!(
        runs[0]["detail"].as_str().unwrap().contains("nope"),
        "{report:#}"
    );
    assert!(
        runs[1]["detail"]
            .as_str()
            .unwrap()
            .contains("True or False"),
        "{report:#}"
    );
    assert_eq!(report["data"]["ran"], serde_json::json!([]));
    let status = sandbox.tend_json(&["status", "--json"]);
    let record = &status["data"]["cleanup"]["commands"]["broken"];
    assert!(
        record["due_error"].as_str().unwrap().contains("nope"),
        "{status:#}"
    );

    // A run that failed 5 minutes ago waits its 15 minutes, though due says yes.
    sandbox.config(&command("retry", &["/bin/echo"], ""));
    ledger(&sandbox, "retry", &[(5, "failed")]);
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let run = &plan["data"]["runs"][0];
    assert_eq!(run["verdict"], "not-due", "{plan:#}");
    assert!(
        run["detail"].as_str().unwrap().contains("backing off"),
        "{plan:#}"
    );
    ledger(&sandbox, "retry", &[(20, "failed")]);
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["runs"][0]["verdict"], "would-run", "{plan:#}");
}

/// A `due` failing two passes in a row needs the user, until it evaluates; a pass limited to
/// one rule evaluates no `due` and changes nothing.
#[test]
fn a_delete_command_whose_due_fails_twice_alerts_until_it_evaluates() {
    let sandbox = Sandbox::new();
    let broken = "command(name = \"broken\", argv = [\"/bin/echo\"], due = lambda ctx: ctx.nope, mode = \"delete\")\n";
    fs::create_dir_all(sandbox.path("work")).unwrap();
    let rule = format!(
        "rule(name = \"r\", scan = artifacts(roots = [\"{}\"], table = []))\n",
        sandbox.path("work").display()
    );
    sandbox.config(&(broken.to_owned() + &rule));
    let needs_you = |sandbox: &Sandbox| {
        sandbox.tend_json(&["status", "--json"])["data"]["needs_you"].to_string()
    };
    sandbox.tend(&["clean", "--json"]);
    assert!(!needs_you(&sandbox).contains("command-error"));
    sandbox.tend(&["clean", "--rule", "r", "--json"]);
    assert!(
        !needs_you(&sandbox).contains("command-error"),
        "a --rule pass counted"
    );
    sandbox.tend(&["clean", "--json"]);
    let alerts = needs_you(&sandbox);
    assert!(
        alerts.contains("command-error") && alerts.contains("due failed"),
        "{alerts}"
    );

    sandbox.config(&command(
        "broken",
        &["/bin/echo"],
        ", unless_running = [\"tend-test-none\"]",
    ));
    sandbox.tend(&["clean", "--json"]);
    assert!(!needs_you(&sandbox).contains("command-error"));
}

/// Two failed runs in a row need the user; an interrupted run between them does not reset the
/// count, a successful one clears it.
#[test]
fn a_delete_command_failing_twice_alerts_until_a_run_succeeds() {
    let sandbox = Sandbox::new();
    let flaky = tool(&sandbox, "flaky", "exit 3");
    sandbox.config(&command("flaky", &[flaky.to_str().unwrap()], ""));
    ledger(&sandbox, "flaky", &[(30, "failed"), (25, "interrupted")]);
    let pass = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(pass["data"]["ran"][0]["result"], "failed", "{pass:#}");
    let status = sandbox.tend_json(&["status", "--json"]);
    let alerts = status["data"]["needs_you"].to_string();
    assert!(
        alerts.contains("command-error") && alerts.contains("flaky"),
        "{status:#}"
    );

    let fixed = tool(&sandbox, "fixed", "");
    sandbox.config(&command("flaky", &[fixed.to_str().unwrap()], ""));
    ledger(&sandbox, "flaky", &[(8 * 60, "failed"), (7 * 60, "failed")]);
    let pass = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(pass["data"]["ran"][0]["result"], "done", "{pass:#}");
    let status = sandbox.tend_json(&["status", "--json"]);
    assert!(
        !status["data"]["needs_you"]
            .to_string()
            .contains("command-error"),
        "{status:#}"
    );
}

#[test]
fn dry_run_and_suggest_mode_print_the_argv_and_never_run() {
    let sandbox = Sandbox::new();
    let act = tool(&sandbox, "act", "");
    let sug = tool(&sandbox, "sug", "");
    sandbox.config(
        &(command("act", &[act.to_str().unwrap(), "x"], "")
            + &format!(
                "command(name = \"sug\", argv = [\"{}\"], due = lambda ctx: True)\n",
                sug.display()
            )),
    );
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let runs = plan["data"]["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{plan:#}");
    for run in runs {
        assert_eq!(run["verdict"], "would-run", "{plan:#}");
    }
    assert_eq!(
        runs[0]["argv"],
        serde_json::json!([act.display().to_string(), "x"])
    );
    let text = sandbox.tend(&["clean", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains(&format!("{} x", act.display())), "{stdout}");
    assert_eq!(sandbox.read("act.ran") + &sandbox.read("sug.ran"), "");

    let real = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(real["data"]["ran"].as_array().unwrap().len(), 1, "{real:#}");
    assert_eq!(sandbox.read("act.ran"), "x\n");
    assert_eq!(sandbox.read("sug.ran"), "", "a suggest-mode command ran");
}

/// The busy process names the tool after a flag, as `node --flag …/pnpm` or a launcher does:
/// found by that argument.
#[test]
fn a_command_waits_while_an_unless_running_process_lives() {
    let sandbox = Sandbox::new();
    let prune = tool(&sandbox, "prune", "");
    let name = format!("tendbusy{}", std::process::id());
    let mut holder = Command::new("/bin/sh")
        .args(["-c", "sleep 60; :", "launcher", "--flag", &name])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    sandbox.config(&command(
        "prune",
        &[prune.to_str().unwrap()],
        &format!(", unless_running = [\"{name}\"]"),
    ));
    let report = sandbox.tend_json(&["clean", "--json"]);
    let _ = holder.kill();
    let _ = holder.wait();
    let run = &report["data"]["runs"][0];
    assert_eq!(run["verdict"], "blocked:G3", "{report:#}");
    assert!(
        run["detail"].as_str().unwrap().contains(&name),
        "{report:#}"
    );
    assert_eq!(report["data"]["ran"], serde_json::json!([]));
    assert_eq!(sandbox.read("prune.ran"), "");

    // A blocked pass is not a run: the next pass runs it.
    let again = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(again["data"]["ran"][0]["result"], "done", "{again:#}");
}

fn alive(pid: &str) -> bool {
    // A CI subreaper can retain an exited grandchild as a zombie. `kill -0` still
    // succeeds for that PID even though the helper can no longer run.
    let output = Command::new("ps")
        .args(["-A", "-o", "pid=,stat="])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", describe(&output));
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .any(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some(pid.trim()) && !fields.next().unwrap().starts_with('Z')
        })
}

/// A helper the tool leaves running goes with it.
#[test]
fn what_a_command_started_ends_when_it_exits() {
    let sandbox = Sandbox::new();
    let pid = sandbox.path("helper.pid");
    let leaves = tool(
        &sandbox,
        "leaves",
        &format!("sleep 30 &\necho $! > '{}'", pid.display()),
    );
    sandbox.config(&command("leaves", &[leaves.to_str().unwrap()], ""));
    let start = Instant::now();
    let report = sandbox.tend_json(&["clean", "--json"]);
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(report["data"]["ran"][0]["result"], "done", "{report:#}");
    assert!(
        !alive(&fs::read_to_string(&pid).unwrap()),
        "the helper outlived its command"
    );

    // A helper in a session of its own escapes the group but holds the output open: the pass
    // gives its output up instead of waiting for it.
    let detached = tool(
        &sandbox,
        "detached",
        "/usr/bin/perl -e 'use POSIX; if (!fork) { POSIX::setsid(); sleep 20; exit }'",
    );
    sandbox.config(&command("detached", &[detached.to_str().unwrap()], ""));
    let start = Instant::now();
    let report = sandbox.tend_json(&["clean", "--json"]);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(report["data"]["ran"][0]["result"], "done", "{report:#}");
}

/// Stopping tend (the daemon stopping its cleanup worker) kills the command and records it.
#[test]
fn a_stopped_tend_kills_and_records_its_command() {
    let sandbox = Sandbox::new();
    let pid = sandbox.path("child.pid");
    let slow = tool(
        &sandbox,
        "slow",
        &format!("sleep 30 &\necho $! > '{}'\nwait", pid.display()),
    );
    sandbox.config(&command("slow", &[slow.to_str().unwrap()], ""));
    let mut tend = sandbox
        .command(&["clean"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !pid.exists() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(100));
    let status = Command::new("kill")
        .args(["-TERM", &tend.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    tend.wait().unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "{:?}",
        start.elapsed()
    );
    assert!(
        !alive(&fs::read_to_string(&pid).unwrap()),
        "the command outlived tend"
    );
    let ledger = sandbox.read(LEDGER);
    assert!(ledger.contains("\"result\":\"interrupted\""), "{ledger}");
    // An interrupted run is retried at the next pass.
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["runs"][0]["verdict"], "would-run", "{plan:#}");
}

/// The tool's own child keeps the output pipe open: the whole process group must go.
#[test]
fn a_command_past_its_timeout_is_killed_and_backs_off() {
    let sandbox = Sandbox::new();
    let slow = tool(&sandbox, "slow", "sleep 30\necho finished >> \"$0.done\"");
    sandbox.config(&command(
        "slow",
        &[slow.to_str().unwrap()],
        ", timeout = \"1s\"",
    ));
    let start = Instant::now();
    let output = sandbox.tend(&["clean", "--json"]);
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["data"]["ran"][0]["result"], "timed-out",
        "{report:#}"
    );
    let status = sandbox.tend_json(&["status", "--json"]);
    let slow_record = &status["data"]["cleanup"]["commands"]["slow"];
    assert_eq!(slow_record["failures"], 1, "{status:#}");
    assert!(
        slow_record["error"].as_str().unwrap().contains("timed out"),
        "{status:#}"
    );
    let ledger = sandbox.read(LEDGER);
    assert!(ledger.contains("\"result\":\"timed-out\""), "{ledger}");
    // Not retried at once: the failure backs off.
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["runs"][0]["verdict"], "not-due", "{plan:#}");
}

#[test]
fn check_config_rejects_unresolvable_and_invalid_commands() {
    let sandbox = Sandbox::new();
    sandbox.config(&command("gone", &["tend-test-no-such-tool"], ""));
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["ok"], false, "{check:#}");
    assert_eq!(
        check["diagnostics"][0]["code"], "command-unresolved",
        "{check:#}"
    );
    // The daemon still loads it: an unresolvable command fails its run, not the backups.
    let output = sandbox.tend(&["clean", "--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["data"]["ran"][0]["result"], "failed", "{report:#}");
    let detail = report["data"]["ran"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("not on PATH"), "{report:#}");

    // A relative path resolves in no environment; durations and process names are checked.
    for (argv, extra) in [
        ("bin/tool", ""),
        ("tool/.", ""),
        ("/bin/echo", ", timeout = \"soon\""),
        ("/bin/echo", ", unless_running = [\"/usr/bin/pnpm\"]"),
    ] {
        sandbox.config(&command("bad", &[argv], extra));
        let check = sandbox.tend_json(&["check-config", "--json"]);
        assert_eq!(
            check["diagnostics"][0]["code"], "invalid-command",
            "{check:#}"
        );
    }
    // std_every checks its period as the config loads.
    sandbox.config(
        "load(\"std.star\", \"std_every\")\n\
         command(name = \"bad\", argv = [\"/bin/echo\"], due = std_every(\"weekly\"))\n",
    );
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["diagnostics"][0]["code"], "starlark", "{check:#}");
}

mod on_demand;
