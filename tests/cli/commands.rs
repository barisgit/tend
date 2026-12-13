//! Declared commands, with a fake tool in the sandbox: they run when due (`every` after the
//! last completed run, daily under low disk), only in delete mode and a real pass, with a
//! reduced environment, never while an `unless_running` process lives, within their timeout,
//! and are checked by `check-config`.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::fixture::{Sandbox, describe, write};

const LEDGER: &str = "state/tend/clean/ledger.jsonl";

/// An executable script at `tools/<name>` (not on PATH) that appends its arguments to
/// `<name>.ran` and writes its environment and working directory beside it, then runs `rest`.
fn tool(sandbox: &Sandbox, name: &str, rest: &str) -> PathBuf {
    let path = sandbox.path(&format!("tools/{name}"));
    let out = sandbox.path(name);
    write(
        &path,
        &format!(
            "#!/bin/sh\necho \"$@\" >> '{o}.ran'\nenv > '{o}.env'\npwd > '{o}.pwd'\n{rest}\n",
            o = out.display()
        ),
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// `command(name = ..., argv = ..., every = "7d", mode = "delete")`, with `extra` arguments.
fn command(name: &str, argv: &[&str], extra: &str) -> String {
    format!(
        "command(name = \"{name}\", argv = {argv:?}, every = \"7d\", mode = \"delete\"{extra})\n"
    )
}

/// A ledger with one run of `name` that ended `hours` ago with `result`.
fn ran_before(sandbox: &Sandbox, name: &str, hours: i64, result: &str) {
    let at = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(hours);
    write(
        &sandbox.path(LEDGER),
        &format!(
            "{{\"at\":\"{at}\",\"id\":\"1-1-0\",\"event\":\"command-start\",\"command\":\"{name}\",\"argv\":[]}}\n\
             {{\"at\":\"{at}\",\"id\":\"1-1-0\",\"event\":\"command-end\",\"result\":\"{result}\",\"exit\":0,\"freed_about\":0,\"detail\":null}}\n"
        ),
    );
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
fn a_due_command_runs_with_only_path_and_home_then_waits_its_interval() {
    let sandbox = Sandbox::new();
    let prune = tool(&sandbox, "prune", "echo pruned 3 packages");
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
    assert_eq!(sandbox.read("prune.pwd"), "/\n");
    assert_only_path_and_home(&sandbox.read("prune.env"));
    assert_eq!(ledger_events(&sandbox), ["command-start", "command-end"]);
    let status = sandbox.tend_json(&["status", "--json"]);
    let cleanup = &status["data"]["cleanup"];
    assert_eq!(cleanup["commands_ran"], 1, "{status:#}");
    let record = &cleanup["commands"]["prune"];
    assert!(
        record["last_done"].is_string() && record["next_due"].is_string(),
        "{status:#}"
    );

    // Done a moment ago, due in 7 days: the next pass leaves it.
    let again = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(again["data"]["runs"][0]["verdict"], "not-due", "{again:#}");
    assert_eq!(again["data"]["ran"], serde_json::json!([]));
    assert_eq!(sandbox.read("prune.ran"), "--all\n");
}

#[test]
fn a_command_is_due_after_every_and_daily_under_low_disk() {
    let sandbox = Sandbox::new();
    let prune = tool(&sandbox, "prune", "");
    sandbox.config(&command("prune", &[prune.to_str().unwrap()], ""));
    ran_before(&sandbox, "prune", 7 * 24 + 1, "done");
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["runs"][0]["verdict"], "would-run", "{plan:#}");

    // A day since the last run, a month between runs: due only under low disk, which this
    // machine's free space decides.
    sandbox.config(&format!(
        "command(name = \"prune\", argv = [\"{}\"], every = \"30d\", mode = \"delete\")\n",
        prune.display()
    ));
    ran_before(&sandbox, "prune", 25, "done");
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let expected = if plan["data"]["low_disk"] == true {
        "would-run"
    } else {
        "not-due"
    };
    assert_eq!(plan["data"]["runs"][0]["verdict"], expected, "{plan:#}");
    ran_before(&sandbox, "prune", 23, "done");
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["runs"][0]["verdict"], "not-due", "{plan:#}");
    assert_eq!(sandbox.read("prune.ran"), "");
}

#[test]
fn dry_run_and_suggest_mode_print_the_argv_and_never_run() {
    let sandbox = Sandbox::new();
    let act = tool(&sandbox, "act", "");
    let sug = tool(&sandbox, "sug", "");
    sandbox.config(
        &(command("act", &[act.to_str().unwrap(), "x"], "")
            + &format!(
                "command(name = \"sug\", argv = [\"{}\"], every = \"7d\")\n",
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
    Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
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
    sandbox.config("command(name = \"bad\", argv = [\"/bin/echo\"], every = \"weekly\")\n");
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(
        check["diagnostics"][0]["code"], "invalid-command",
        "{check:#}"
    );
}
