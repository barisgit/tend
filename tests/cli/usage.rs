//! `tend usage` and the daemon's measurements: real files, allocated without writing them.

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Output;

use jiff::{SignedDuration, Timestamp};
use rustix::fs::{FallocateFlags, fallocate};
use serde_json::{Value, json};

use crate::daemon::{Daemon, wait_for};
use crate::fixture::{Sandbox, backdate, cargo_project, describe, write};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// Allocates `bytes` on disk for `path`.
fn allocate(path: &Path, bytes: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = File::options()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    fallocate(&file, FallocateFlags::empty(), 0, bytes).unwrap();
}

/// A sandbox whose home folder is its `home`, with `usage(roots = <roots>)`.
fn sandbox(roots: &str) -> Sandbox {
    let sandbox = Sandbox::new();
    fs::create_dir(sandbox.path("home")).unwrap();
    sandbox.config(&format!("usage(roots = {roots})\n"));
    sandbox
}

fn usage(sandbox: &Sandbox, args: &[&str]) -> Output {
    let args = [&["usage"], args].concat();
    let mut command = sandbox.command(&args);
    command.env("HOME", sandbox.path("home")).output().unwrap()
}

fn usage_json(sandbox: &Sandbox, args: &[&str]) -> Value {
    let output = usage(sandbox, &[args, &["--json"]].concat());
    assert!(output.status.success(), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report:#}");
    report["data"].clone()
}

/// The rows' paths under the home folder, with whole tenths of a GiB of `field`. Rows below that
/// are left out: on Linux a directory itself takes a few KiB.
fn rows(sandbox: &Sandbox, list: &Value, field: &str) -> Vec<(String, u64)> {
    let rows = list.as_array().unwrap().iter().map(|row| {
        let path = Path::new(row["path"].as_str().unwrap());
        let path = path.strip_prefix(sandbox.path("home")).unwrap();
        (
            path.display().to_string(),
            row[field].as_u64().unwrap() * 10 / GIB,
        )
    });
    rows.filter(|(_, tenths)| *tenths > 0).collect()
}

fn named(rows: &[(&str, u64)]) -> Vec<(String, u64)> {
    rows.iter().map(|(p, n)| ((*p).to_owned(), *n)).collect()
}

/// Every byte counts once: overlapping roots, a second hard link, and links to directories.
/// What cannot be read is counted, not fatal.
#[test]
fn a_measurement_counts_every_allocated_byte_once() {
    let sandbox = sandbox("[\"~\", \"~/data\", \"~\"]");
    let home = sandbox.path("home");
    allocate(&home.join("data/films/a"), 520 * MIB);
    allocate(&home.join("projects/store/lib"), 420 * MIB);
    fs::create_dir_all(home.join("projects/app/deps")).unwrap();
    fs::hard_link(
        home.join("projects/store/lib"),
        home.join("projects/app/deps/lib"),
    )
    .unwrap();
    symlink(home.join("data"), home.join("shortcut")).unwrap();
    symlink("/", home.join("everything")).unwrap();
    // Sparse: a length without blocks.
    let sparse = File::create(home.join("sparse")).unwrap();
    sparse.set_len(100 * GIB).unwrap();
    let locked = home.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let data = usage_json(&sandbox, &["--measure"]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let measured = &data["measured"];
    assert_eq!(measured["roots"], json!([home]), "{data:#}");
    let bytes = measured["bytes"].as_u64().unwrap();
    assert!((940 * MIB..945 * MIB).contains(&bytes), "{data:#}");
    let root = rustix::process::geteuid().is_root();
    assert_eq!(measured["unreadable"], u64::from(!root), "{data:#}");
    assert_eq!(
        rows(&sandbox, &data["biggest"], "bytes"),
        named(&[("data/films", 5), ("projects/store", 4)]),
        "{data:#}"
    );
    assert_eq!(data["compared_with"], Value::Null);
    let volume = &measured["volume"];
    assert!(volume["used_bytes"].as_u64().unwrap() >= bytes, "{data:#}");
    assert!(volume["unmeasured_bytes"].is_u64(), "{data:#}");

    // Reading the sample again measures nothing.
    fs::remove_dir_all(home.join("data")).unwrap();
    assert_eq!(usage_json(&sandbox, &[]), data);
    let text = usage(&sandbox, &[]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains("~/data/films"), "{stdout}");
    assert!(stdout.contains("of it not measured"), "{stdout}");
}

#[test]
fn growth_since_the_last_sample_is_named_where_it_happened() {
    let sandbox = sandbox("[\"~\"]");
    let home = sandbox.path("home");
    allocate(&home.join("a/b/logs/old"), 300 * MIB);
    allocate(&home.join("same/file"), 300 * MIB);
    allocate(&home.join("films/film"), 1300 * MIB);
    let first = usage_json(&sandbox, &["--measure"]);
    assert_eq!(first["grown"], json!([]));

    allocate(&home.join("a/b/logs/new"), 1300 * MIB);
    // Emptying one folder does not hide the growth of a new one beside it.
    fs::remove_file(home.join("films/film")).unwrap();
    allocate(&home.join("fresh/file"), 1300 * MIB);
    let second = usage_json(&sandbox, &["--measure"]);
    assert_eq!(second["compared_with"], first["measured"]["at"]);
    let grown = rows(&sandbox, &second["grown"], "bytes");
    assert_eq!(
        grown,
        named(&[("a/b/logs", 12), ("fresh", 10)]),
        "{second:#}"
    );
    let now = rows(&sandbox, &second["grown"], "now_bytes");
    assert_eq!(now, named(&[("a/b/logs", 15), ("fresh", 12)]), "{second:#}");
    let text = usage(&sandbox, &[]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    let row = stdout.lines().find(|l| l.contains("+1.2 GiB")).unwrap();
    assert!(row.ends_with("~/a/b/logs"), "{stdout}");

    // A damaged record is as good as none, and the next measurement replaces it.
    write(&sandbox.path("state/tend/usage.json"), "{\"task\":");
    assert_eq!(usage_json(&sandbox, &[])["measured"], Value::Null);
    let text = usage(&sandbox, &[]);
    assert!(text.status.success(), "{}", describe(&text));
    assert!(String::from_utf8_lossy(&text.stdout).contains("No measurement of these roots"));
    let third = usage_json(&sandbox, &["--measure"]);
    assert_eq!(third["compared_with"], Value::Null, "{third:#}");
    assert!(!third["measured"].is_null(), "{third:#}");
}

/// The files in private folders are not counted, whichever way a root leads there; elsewhere
/// those names are ordinary. A root through the data volume is the same place as one from `/`.
#[cfg(target_os = "macos")]
#[test]
fn folders_behind_a_privacy_prompt_are_passed_over_and_said_so() {
    let sandbox = Sandbox::new();
    let home = sandbox.path("home");
    for private in [
        "Desktop/file",
        "Documents/work/file",
        "Library/Containers/app/file",
        "stuff/Old.photoslibrary/file",
    ] {
        allocate(&home.join(private), 10 * MIB);
    }
    allocate(&home.join("code/Documents/file"), 10 * MIB);
    symlink(home.join("Documents/work"), home.join("work")).unwrap();
    let again = format!("/System/Volumes/Data{}", home.display());
    sandbox.config(&format!(
        "usage(roots = [\"~\", \"~/Desktop\", \"~/work\", \"{again}/code\", \"{again}/Documents\"])\n"
    ));
    let data = usage_json(&sandbox, &["--measure"]);
    let measured = &data["measured"];
    assert_eq!(measured["roots"], json!([home]), "{data:#}");
    let bytes = measured["bytes"].as_u64().unwrap();
    assert!((10 * MIB..11 * MIB).contains(&bytes), "{data:#}");
    let skipped = [
        "Desktop",
        "Documents",
        "Documents/work",
        "Library/Containers",
        "stuff/Old.photoslibrary",
    ];
    let skipped = skipped.map(|folder| home.join(folder));
    assert_eq!(measured["skipped"], json!(skipped), "{data:#}");
    let text = usage(&sandbox, &[]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains("~/Library/Containers"), "{stdout}");

    sandbox.config("usage(roots = [\"~/work\"])\n");
    let none = usage(&sandbox, &["--measure"]);
    assert_eq!(none.status.code(), Some(1), "{}", describe(&none));
    let stderr = String::from_utf8_lossy(&none.stderr);
    assert!(stderr.contains("privacy prompt"), "{stderr}");
}

#[test]
fn a_measurement_that_cannot_happen_says_why() {
    let sandbox = Sandbox::new();
    let run = |args: &[&str], code: i32, diagnostic: &str| {
        let output = usage(&sandbox, &[args, &["--json"]].concat());
        assert_eq!(output.status.code(), Some(code), "{}", describe(&output));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["ok"], false, "{report:#}");
        let found = &report["diagnostics"][0]["code"];
        assert_eq!(found, diagnostic, "{report:#}");
        report
    };
    sandbox.config("");
    run(&[], 1, "usage-not-configured");
    assert!(!sandbox.path("state/tend/usage.json").exists());

    for twice_or_empty in [
        "usage(roots = [])\n",
        "usage(roots = [\"/tmp\"])\n".repeat(2).as_str(),
    ] {
        sandbox.config(twice_or_empty);
        run(&[], 1, "starlark");
    }

    let gone = sandbox.path("gone").display().to_string();
    sandbox.config(&format!("usage(roots = [\"{gone}\"])\n"));
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["diagnostics"][0]["code"], "root-missing", "{check:#}");
    let failed = run(&["--measure"], 1, "usage-failed");
    assert_eq!(failed["data"]["failed"]["in_a_row"], 1, "{failed:#}");
    assert!(failed["data"]["failed"]["retry_at"].is_string());
    let cause = failed["data"]["failed"]["cause"].as_str().unwrap();
    assert!(cause.contains("gone is missing"), "{cause}");

    let lock = File::create(sandbox.path("state/tend/usage.lock")).unwrap();
    lock.lock().unwrap();
    run(&["--measure"], 75, "busy");
    // The running one is on record as failed until it ends: that is not news yet.
    let running = usage_json(&sandbox, &[]);
    assert_eq!(running["measuring"], true, "{running:#}");
    assert_eq!(running["failed"], Value::Null, "{running:#}");
    let text = usage(&sandbox, &[]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.starts_with("measuring now"), "{stdout}");
    drop(lock);
    assert_eq!(usage_json(&sandbox, &[])["failed"]["in_a_row"], 1);
}

/// A root that is a file or missing costs only itself: the config, and with it backups, stays
/// valid, and the others are measured.
#[test]
fn a_bad_root_stops_neither_the_config_nor_the_other_roots() {
    let sandbox = sandbox("[\"~/good\", \"~/file\", \"~/gone\"]");
    let home = sandbox.path("home");
    write(&home.join("good/a"), "x");
    write(&home.join("file"), "x");
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["ok"], true, "{check:#}");
    let data = usage_json(&sandbox, &["--measure"]);
    let measured = &data["measured"];
    assert_eq!(measured["roots"], json!([home.join("good")]), "{data:#}");
    let unavailable = json!([home.join("file"), home.join("gone")]);
    assert_eq!(measured["unavailable"], unavailable, "{data:#}");
    let text = usage(&sandbox, &[]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains("~/gone is missing"), "{stdout}");
}

#[test]
fn samples_from_an_impossible_time_count_as_none() {
    let sandbox = sandbox("[\"~\"]");
    let (first, last) = (Timestamp::MIN, Timestamp::MAX);
    record(&sandbox, last, [(first, 1, 1), (last, 40, 40)]);
    low_disk_pass(&sandbox);
    assert_eq!(usage_json(&sandbox, &[])["measured"], Value::Null);
    let text = usage(&sandbox, &[]);
    assert!(text.status.success(), "{}", describe(&text));
    let status = sandbox.tend(&["status"]);
    assert!(status.status.success(), "{}", describe(&status));
    // The daemon measures at once.
    sandbox.fake_tool("pmset", "echo \"Now drawing from 'AC Power'\"");
    sandbox.fake_tool("osascript", "exit 0");
    let daemon = Daemon::start_at(&sandbox, &sandbox.path("home"));
    wait_for(&daemon, || {
        daemon.log().contains("disk usage: measured").then_some(())
    });
    daemon.stop();
    let data = usage_json(&sandbox, &[]);
    assert!(data["measured"]["at"].is_string(), "{data:#}");
    assert_eq!(data["compared_with"], Value::Null, "{data:#}");
    assert_eq!(data["failed"], Value::Null, "{data:#}");
}

/// A process that measures, or looks like it, protects what it has open like any other.
#[test]
fn a_file_open_beside_a_usage_lock_still_blocks_cleanup() {
    let sandbox = Sandbox::new();
    let work = cleanable(&sandbox);
    write(&sandbox.path("tend/usage.lock"), "");
    let _lock = File::open(sandbox.path("tend/usage.lock")).unwrap();
    let _open = File::open(work.join("p/target/debug/app")).unwrap();
    let report = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let finding = &report["data"]["findings"][0];
    assert_eq!(finding["verdict"], "blocked:G3", "{report:#}");
}

/// A project whose `target` a delete-mode rule removes; returns the folder it is in.
fn cleanable(sandbox: &Sandbox) -> PathBuf {
    let work = sandbox.path("work");
    cargo_project(&work.join("p"), true);
    backdate(&work.join("p/target"));
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         usage(roots = [\"~\"])\n\
         rule(name = \"art\", mode = \"delete\", scan = artifacts(roots = [\"{}\"], \
         table = std_artifacts))\n",
        work.display()
    ));
    work
}

/// Both due at once, cleanup goes first, and the measurement starts only after it.
#[test]
fn the_daemon_measures_after_a_due_cleanup() {
    let sandbox = Sandbox::new();
    write(&sandbox.path("home/file"), "x");
    let work = cleanable(&sandbox);
    sandbox.fake_tool("pmset", "echo \"Now drawing from 'AC Power'\"");
    sandbox.fake_tool("osascript", "exit 0");
    let daemon = Daemon::start_at(&sandbox, &sandbox.path("home"));
    wait_for(&daemon, || {
        daemon.log().contains("disk usage: measured").then_some(())
    });
    let log = daemon.stop();
    let cleaned = log.find("): removed 1").expect("the cleanup's end");
    let started = log.find("disk usage: measurement started").unwrap();
    assert!(cleaned < started, "{log}");
    assert!(!work.join("p/target").exists());
    let data = usage_json(&sandbox, &[]);
    assert_eq!(data["measured"]["entries"], 1, "{data:#}");
}

/// The low-disk alert names what grew, and goes out once whatever it says later.
#[test]
fn the_low_disk_alert_names_what_grew_and_is_not_repeated_when_that_changes() {
    let sandbox = sandbox("[\"~\"]");
    sandbox.fake_tool("pmset", "echo \"Now drawing from 'AC Power'\"");
    let notifications = sandbox.path("notifications").display().to_string();
    sandbox.fake_tool(
        "osascript",
        &format!("printf '%s\\n' \"$*\" >> '{notifications}'"),
    );
    let now = low_disk_pass(&sandbox);
    grown(&sandbox, now, 21, 9);
    let alerts = |daemon: &Daemon| daemon.log().matches("alert low-disk").count();
    let daemon = Daemon::start_at(&sandbox, &sandbox.path("home"));
    wait_for(&daemon, || (alerts(&daemon) > 0).then_some(()));
    let log = daemon.log();
    assert!(log.contains("Free space is 18.0 GiB. Since "), "{log}");
    assert!(
        log.contains(": ~/logs +21.0 GiB, ~/cache/x +9.0 GiB. Run: tend usage"),
        "{log}"
    );

    grown(&sandbox, now, 25, 30);
    let passes = || {
        sandbox.tend_json(&["status", "--json"])["data"]["daemon"]["record"]["last_pass"].clone()
    };
    for _ in 0..2 {
        let before = passes();
        wait_for(&daemon, || (passes() != before).then_some(()));
    }
    assert_eq!(alerts(&daemon), 1, "{}", daemon.log());
    if cfg!(target_os = "macos") {
        let sent = sandbox.read("notifications");
        assert_eq!(sent.matches("Free space is").count(), 1, "{sent}");
    }
    let mut status = sandbox.command(&["status"]);
    let status = status.env("HOME", sandbox.path("home")).output().unwrap();
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        text.contains("~/cache/x +30.0 GiB, ~/logs +25.0 GiB"),
        "{text}"
    );
    daemon.stop();
}

/// Records a cleanup pass that just ended and left space low.
fn low_disk_pass(sandbox: &Sandbox) -> Timestamp {
    let now = Timestamp::now();
    let cleaned = json!({
        "started": now, "finished": now, "trigger": "low-disk", "low_disk": true,
        "free_before": 18 * GIB, "free_after": 18 * GIB, "removed": 0, "freed_bytes": 0,
        "restored": 0, "failed": 0, "suggested_bytes": 0, "refused": 0, "rule_failures": {},
        "quarantine": []
    });
    let last = sandbox.path("state/tend/clean/last.json");
    write(&last, &cleaned.to_string());
    now
}

/// Records two samples, five days apart, between which `logs` and `cache/x` grew.
fn grown(sandbox: &Sandbox, now: Timestamp, logs: u64, cache: u64) {
    let before = now - SignedDuration::from_hours(5 * 24);
    let samples = [(before, 1, 1), (now, 1 + logs, 1 + cache)];
    record(sandbox, now, samples);
}

/// Records samples with GiB in `logs` and `cache/x`, and `at` as the time of everything else.
fn record(sandbox: &Sandbox, at: Timestamp, samples: [(Timestamp, u64, u64); 2]) {
    let home = sandbox.path("home");
    let samples = samples.map(|(at, logs, cache)| {
        json!({
            "at": at, "duration_ms": 1, "declared": [home], "roots": [home],
            "unavailable": [], "bytes": (logs + cache) * GIB, "entries": 1, "unreadable": 0,
            "unreadable_dirs": [], "skipped": [], "volume": null, "shrunk": [],
            "dirs": {
                home.to_str().unwrap(): (logs + cache) * GIB,
                home.join("logs").to_str().unwrap(): logs * GIB,
                home.join("cache").to_str().unwrap(): cache * GIB,
                home.join("cache/x").to_str().unwrap(): cache * GIB,
            }
        })
    });
    let record = json!({
        "task": {"last_attempt": at, "last_complete": at, "error": null,
                 "retry": {"failures": 0, "not_before": at}},
        "samples": samples
    });
    // As tend writes it: whole, or not at all.
    let new = sandbox.path("state/tend/usage.new");
    write(&new, &record.to_string());
    fs::rename(new, sandbox.path("state/tend/usage.json")).unwrap();
}
