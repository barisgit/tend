//! Declared commands as cleanup actions, with a fake tool in the sandbox: they run only for a
//! delete-mode rule in a real pass, with a reduced environment, never while an `unless_running`
//! process lives, within their timeout, and are checked by `check-config`.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::fixture::{Sandbox, backdate, cargo_project, describe, write};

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

/// A command-only rule named `name` that runs command `name`.
fn rule(name: &str, mode: &str, extra: &str) -> String {
    format!(
        "def {name}_eval(entries, ctx):\n    return [run({name})]\n\
         rule(name = \"{name}\", scan = nothing(), mode = \"{mode}\", evaluate = {name}_eval{extra})\n"
    )
}

fn command(name: &str, argv: &[&str], extra: &str) -> String {
    format!("{name} = command(\"{name}\", argv = {argv:?}{extra})\n")
}

#[test]
fn a_delete_mode_command_runs_with_only_path_and_home() {
    let sandbox = Sandbox::new();
    let prune = tool(&sandbox, "prune", "echo pruned 3 packages");
    sandbox.config(
        &(command("prune", &[prune.to_str().unwrap(), "--all"], "") + &rule("prune", "delete", "")),
    );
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
    let env = sandbox.read("prune.env");
    let names: Vec<&str> = env.lines().filter_map(|l| l.split('=').next()).collect();
    assert!(names.contains(&"PATH") && names.contains(&"HOME"), "{env}");
    for leaked in ["TEND_TEST_SECRET", "XDG_STATE_HOME", "RESTIC_CACHE_DIR"] {
        assert!(
            !names.contains(&leaked),
            "{leaked} reached the command: {env}"
        );
    }
    let events: Vec<String> = sandbox
        .read("state/tend/clean/ledger.jsonl")
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["event"].to_string())
        .collect();
    assert_eq!(events, ["\"command-start\"", "\"command-end\""]);
    let status = sandbox.tend_json(&["status", "--json"]);
    assert_eq!(status["data"]["cleanup"]["commands_ran"], 1, "{status:#}");
}

#[test]
fn dry_run_and_suggest_mode_print_the_argv_and_never_run() {
    let sandbox = Sandbox::new();
    let act = tool(&sandbox, "act", "");
    let sug = tool(&sandbox, "sug", "");
    sandbox.config(
        &(command("act", &[act.to_str().unwrap(), "x"], "")
            + &command("sug", &[sug.to_str().unwrap()], "")
            + &rule("act", "delete", "")
            + &rule("sug", "suggest", "")),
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
    assert_eq!(
        sandbox.read("sug.ran"),
        "",
        "a suggest-mode rule ran its command"
    );
}

/// The busy process names the tool after a flag, as `node --flag …/pnpm` or a launcher does:
/// found by that argument.
#[test]
fn a_rule_waits_while_an_unless_running_process_lives() {
    let sandbox = Sandbox::new();
    let prune = tool(&sandbox, "prune", "");
    let work = sandbox.path("work");
    cargo_project(&work.join("p"), true);
    backdate(&work.join("p/target"));
    let name = format!("tendbusy{}", std::process::id());
    let mut holder = Command::new("/bin/sh")
        .args(["-c", "sleep 60; :", "launcher", "--flag", &name])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n{}\
         def both(entries, ctx):\n    return [finding(e) for e in entries] + [run(prune)]\n\
         rule(name = \"r\", mode = \"delete\", scan = artifacts(roots = [\"{}\"], table = std_artifacts), \
         evaluate = both, unless_running = [\"{name}\"])\n",
        command("prune", &[prune.to_str().unwrap()], ""),
        work.display()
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
    assert_eq!(
        report["data"]["findings"][0]["verdict"], "blocked:G3",
        "{report:#}"
    );
    assert_eq!(report["data"]["ran"], serde_json::json!([]));
    assert_eq!(sandbox.read("prune.ran"), "");
    assert!(work.join("p/target").exists());

    let again = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(again["data"]["ran"][0]["result"], "done", "{again:#}");
    assert!(!work.join("p/target").exists(), "{again:#}");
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
    sandbox.config(
        &(command("leaves", &[leaves.to_str().unwrap()], "") + &rule("leaves", "delete", "")),
    );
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
    sandbox.config(
        &(command("detached", &[detached.to_str().unwrap()], "") + &rule("detached", "delete", "")),
    );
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
    sandbox.config(&(command("slow", &[slow.to_str().unwrap()], "") + &rule("slow", "delete", "")));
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
    let ledger = sandbox.read("state/tend/clean/ledger.jsonl");
    assert!(ledger.contains("\"result\":\"interrupted\""), "{ledger}");
}

/// The tool's own child keeps the output pipe open: the whole process group must go.
#[test]
fn a_command_past_its_timeout_is_killed_and_fails_its_rule() {
    let sandbox = Sandbox::new();
    let slow = tool(&sandbox, "slow", "sleep 30\necho finished >> \"$0.done\"");
    sandbox.config(
        &(command("slow", &[slow.to_str().unwrap()], ", timeout = \"1s\"")
            + &rule("slow", "delete", "")),
    );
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
    let error = report["data"]["rule_errors"][0]["error"].as_str().unwrap();
    assert!(error.contains("timed out"), "{report:#}");
    let status = sandbox.tend_json(&["status", "--json"]);
    assert!(
        status["data"]["cleanup"]["rule_failures"]["slow"].is_object(),
        "{status:#}"
    );
    let ledger = sandbox.read("state/tend/clean/ledger.jsonl");
    assert!(ledger.contains("\"result\":\"timed-out\""), "{ledger}");
}

#[test]
fn check_config_rejects_unresolvable_and_undeclared_commands() {
    let sandbox = Sandbox::new();
    sandbox
        .config(&(command("gone", &["tend-test-no-such-tool"], "") + &rule("gone", "delete", "")));
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["ok"], false, "{check:#}");
    assert_eq!(
        check["diagnostics"][0]["code"], "command-unresolved",
        "{check:#}"
    );
    // The daemon still loads it: an unresolvable command fails its rule, not the backups.
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let error = plan["data"]["rule_errors"][0]["error"].as_str().unwrap();
    assert!(error.contains("not on PATH"), "{plan:#}");

    // A relative path resolves in no environment: a config error.
    for relative in ["bin/tool", "tool/."] {
        sandbox.config(&command("rel", &[relative], ""));
        let check = sandbox.tend_json(&["check-config", "--json"]);
        assert_eq!(
            check["diagnostics"][0]["code"], "invalid-command",
            "{check:#}"
        );
    }

    // A misspelt command variable fails as the config compiles.
    sandbox.config(&rule("typo", "delete", ""));
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["ok"], false, "{check:#}");
    assert_eq!(check["diagnostics"][0]["code"], "starlark", "{check:#}");

    // A name written as a string is only known when the rule runs: a rule error.
    sandbox.config(
        "def bad(entries, ctx):\n    return [run(\"nope\")]\n\
         rule(name = \"bad\", scan = nothing(), evaluate = bad)\n",
    );
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let error = plan["data"]["rule_errors"][0]["error"].as_str().unwrap();
    assert!(error.contains("names no declared command"), "{plan:#}");
}
