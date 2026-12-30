//! The restore drill end to end through `tend check`: real restic repositories, real
//! restores, a corrupted pack, and a `restic` on PATH whose `restore` reports chosen errors.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::fixture::{Sandbox, assert_success, describe, git, noise, which, write};

/// A sandbox backing up `data` to `dest`, initialised.
fn sandbox() -> Sandbox {
    let sandbox = Sandbox::new();
    sandbox.config(&format!(
        "backup_set(name = \"data\", roots = [\"{}\"], to = [dest])\n",
        sandbox.path("data").display()
    ));
    sandbox.init_repo("repo");
    sandbox
}

/// Changes a file's mtime and so its ctime: it no longer matches the snapshot.
fn touch(path: &Path) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
}

/// Overwrites bytes in the middle of a pack, where its largest blob lies.
fn corrupt(pack: &Path) {
    let mut bytes = fs::read(pack).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle..][..8].copy_from_slice(b"CORRUPT!");
    fs::set_permissions(pack, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(pack, bytes).unwrap();
}

fn upkeep(status: &Value) -> &Value {
    &status["data"]["destinations"][0]
}

/// Every sampled file, names restic would read as patterns included, comes back byte for
/// byte; the scratch directory is gone afterwards.
#[test]
fn a_drill_restores_sampled_files_byte_for_byte() {
    let sandbox = sandbox();
    for name in [
        "plain.txt",
        "st*r",
        "br[1]",
        "$HOME",
        "trail ",
        "sub/deep.txt",
    ] {
        write(&sandbox.path("data").join(name), name);
    }
    fs::write(sandbox.path("data/blob.bin"), noise(100 * 1024)).unwrap();
    assert_success(&sandbox, &["backup"]);

    let check = sandbox.tend_json(&["check", "dest", "--json"]);
    assert_eq!(check["ok"], true, "{check:#}");
    let drill = &check["data"]["drill"];
    assert_eq!(drill["result"], "passed", "{check:#}");
    assert_eq!(drill["sets"][0]["sampled"], 7, "{check:#}");
    assert_eq!(drill["sets"][0]["verified"], 7, "{check:#}");
    assert!(!sandbox.path("state/tend/dests/dest/drill").exists());

    let status = sandbox.tend_json(&["status", "--json"]);
    assert_eq!(
        upkeep(&status)["last_drill"]["verdict"],
        "passed",
        "{status:#}"
    );
    let text = assert_success(&sandbox, &["status"]);
    assert!(text.contains("passed") && text.contains("7/7"), "{text}");
}

/// A corrupted data pack: the drill marks the destination damaged and forget pauses. A check
/// cannot clear what the drill found, nor can a drill with nothing left to compare; the next
/// drill that passes does.
#[test]
fn a_corrupted_pack_keeps_the_destination_damaged_until_a_drill_passes() {
    let sandbox = sandbox();
    write(&sandbox.path("data/small.txt"), "small");
    fs::write(sandbox.path("data/blob.bin"), noise(256 * 1024)).unwrap();
    assert_success(&sandbox, &["backup"]);
    let pack = sandbox.largest_pack();
    let intact = fs::read(&pack).unwrap();
    corrupt(&pack);

    let output = sandbox.tend(&["check", "dest", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let check: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(check["data"]["drill"]["result"], "damaged", "{check:#}");
    let damaged = &check["data"]["drill"]["sets"][0]["damaged"];
    assert_eq!(
        damaged[0],
        sandbox.path("data/blob.bin").display().to_string(),
        "{check:#}"
    );
    let status = sandbox.tend_json(&["status", "--json"]);
    assert!(
        upkeep(&status)["damaged"]["found_by"]
            .as_array()
            .unwrap()
            .contains(&Value::from("drill")),
        "{status:#}"
    );
    assert_eq!(upkeep(&status)["prune_hold"], "damaged", "{status:#}");
    assert_eq!(
        status["data"]["needs_you"][0]["kind"], "damaged",
        "{status:#}"
    );
    let backup = assert_success(&sandbox, &["backup"]);
    assert!(backup.contains("forget: paused"), "{backup}");

    // Repaired, but every file changed since the snapshot: the check passes, the drill is
    // inconclusive, and the drill's finding stands.
    fs::write(&pack, &intact).unwrap();
    touch(&sandbox.path("data/small.txt"));
    touch(&sandbox.path("data/blob.bin"));
    let output = sandbox.tend(&["check", "dest", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let check: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(check["data"]["result"], "passed", "{check:#}");
    assert_eq!(
        check["data"]["drill"]["result"], "inconclusive",
        "{check:#}"
    );
    assert_eq!(
        check["data"]["damaged"]["found_by"],
        serde_json::json!(["drill"]),
        "{check:#}"
    );

    assert_success(&sandbox, &["backup"]);
    let cleared = assert_success(&sandbox, &["check", "dest"]);
    assert!(cleared.contains("drill passed"), "{cleared}");
    let status = sandbox.tend_json(&["status", "--json"]);
    assert_eq!(upkeep(&status)["damaged"], Value::Null, "{status:#}");
    assert_eq!(
        status["data"]["needs_you"],
        serde_json::json!([]),
        "{status:#}"
    );
}

/// History that exists only in `.git`: a corrupted object there is found, though every file
/// of the working tree comes back intact.
#[test]
fn a_corrupted_git_object_is_damage() {
    let sandbox = sandbox();
    let repo = sandbox.path("data/project");
    write(&repo.join("README"), "kept");
    git(&repo, &["init", "-q", "--template="]);
    fs::write(repo.join("blob.bin"), noise(256 * 1024)).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "with blob"]);
    git(&repo, &["rm", "-q", "blob.bin"]);
    git(&repo, &["commit", "-qm", "without"]);
    assert_success(&sandbox, &["backup"]);
    let passed = assert_success(&sandbox, &["check", "dest"]);
    assert!(passed.contains("drill passed"), "{passed}");

    corrupt(&sandbox.largest_pack());
    let output = sandbox.tend(&["check", "dest", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let check: Value = serde_json::from_slice(&output.stdout).unwrap();
    let damaged = check["data"]["drill"]["sets"][0]["damaged"]
        .as_array()
        .unwrap();
    assert!(!damaged.is_empty(), "{check:#}");
    for path in damaged {
        let path = path.as_str().unwrap();
        assert!(path.contains("/project/.git/objects/"), "{check:#}");
    }
}

/// The longest path under `data` that can exist, NUL included: restored under any other
/// directory it cannot.
fn longest_path(sandbox: &Sandbox) -> PathBuf {
    let limit = if cfg!(target_os = "macos") {
        1024
    } else {
        4096
    };
    let mut long = sandbox.path("data");
    while long.as_os_str().len() + 202 < limit - 1 {
        long.push("d".repeat(200));
    }
    long.push("f".repeat(limit - 1 - long.as_os_str().len() - 1));
    long
}

/// Edits the recorded last drill so that it found `path` of each set damaged.
fn record_damage(sandbox: &Sandbox, paths: &[(&str, &Path)]) {
    let record = sandbox.path("state/tend/dests/dest/upkeep.json");
    let mut upkeep: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    upkeep["damaged"] = serde_json::json!({
        "since": "2026-12-01T00:00:00Z", "cause": "restore drill", "found_by": ["drill"]
    });
    upkeep["last_drill"]["verdict"] = "damaged".into();
    for set in upkeep["last_drill"]["sets"].as_array_mut().unwrap() {
        let of_set = paths.iter().filter(|(name, _)| set["set"] == *name);
        set["damaged"] = of_set.map(|(_, path)| path.to_str().unwrap()).collect();
    }
    fs::write(&record, upkeep.to_string()).unwrap();
}

fn check(sandbox: &Sandbox) -> Value {
    let output = sandbox.tend(&["check", "dest", "--json"]);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", describe(&output)))
}

/// A file whose path no longer fits once it is restored under the scratch directory is never
/// drawn, so never newly damaged. One an earlier drill found damaged cannot be tested again:
/// it stays damage, whatever else passes, until the file changes or is gone.
#[test]
fn a_path_too_long_to_restore_is_not_drawn_but_stays_damaged_until_it_changes() {
    let sandbox = sandbox();
    let long = longest_path(&sandbox);
    write(&long, "too long to restore");
    write(&sandbox.path("data/plain.txt"), "plain");
    let backup = assert_success(&sandbox, &["backup"]);
    assert!(backup.contains("complete"), "{backup}");
    let first = check(&sandbox);
    let drill = &first["data"]["drill"];
    assert_eq!(drill["result"], "passed", "{first:#}");
    assert_eq!(drill["sets"][0]["sampled"], 1, "{first:#}");

    for resolve in ["change", "remove"] {
        record_damage(&sandbox, &[("data", &long)]);
        for _ in 0..2 {
            let held = check(&sandbox);
            let drill = &held["data"]["drill"];
            assert_eq!(drill["result"], "damaged", "{held:#}");
            assert_eq!(drill["sets"][0]["verified"], 1, "{held:#}");
            assert_eq!(drill["sets"][0]["damaged"], serde_json::json!([long]));
            let cause = held["data"]["damaged"]["cause"].as_str().unwrap();
            assert!(cause.contains("too long to restore for a test"), "{cause}");
        }
        if resolve == "change" {
            touch(&long);
        } else {
            fs::remove_file(&long).unwrap();
        }
        assert_success(&sandbox, &["backup"]);
        let next = check(&sandbox);
        assert_eq!(next["data"]["drill"]["result"], "passed", "{next:#}");
        assert_eq!(next["data"]["damaged"], Value::Null, "{next:#}");
    }
}

/// A file an earlier drill found damaged and this one cannot test proves nothing: it stays
/// damaged while it cannot be looked at or the last snapshot lacks it, until a test passes, or it
/// is gone.
#[test]
fn a_damaged_file_that_cannot_be_tested_stays_damaged() {
    let sandbox = sandbox();
    let dir = sandbox.path("data/private");
    let file = dir.join("a.txt");
    write(&file, "a");
    write(&sandbox.path("data/plain.txt"), "plain");
    assert_success(&sandbox, &["backup"]);
    check(&sandbox);
    record_damage(&sandbox, &[("data", &file)]);
    let mode = |bits| fs::set_permissions(&dir, fs::Permissions::from_mode(bits)).unwrap();
    let held = |why: &str| {
        let report = check(&sandbox);
        mode(0o755);
        let drill = &report["data"]["drill"];
        assert_eq!(drill["result"], "damaged", "{why}: {report:#}");
        assert_eq!(drill["sets"][0]["verified"], 1, "{why}: {report:#}");
        assert_eq!(drill["sets"][0]["damaged"], serde_json::json!([file]));
        let cause = report["data"]["damaged"]["cause"].as_str().unwrap();
        assert!(cause.contains(why), "{why}: {cause}");
    };
    mode(0o000);
    held("cannot look at");
    mode(0o000);
    sandbox.tend(&["backup"]);
    mode(0o755);
    held("last snapshot does not hold it");

    assert_success(&sandbox, &["backup"]);
    let tested = check(&sandbox);
    assert_eq!(tested["data"]["drill"]["result"], "passed", "{tested:#}");
    assert_eq!(tested["data"]["damaged"], Value::Null, "{tested:#}");

    record_damage(&sandbox, &[("data", &file)]);
    fs::remove_dir_all(&dir).unwrap();
    let gone = check(&sandbox);
    assert_eq!(gone["data"]["damaged"], Value::Null, "{gone:#}");
}

/// A drill that ends early, with damage found in one set and no answer for the next, keeps
/// what the last drill found damaged in the sets it did not reach.
#[test]
fn a_drill_cut_short_keeps_the_findings_of_the_sets_it_did_not_reach() {
    let sandbox = Sandbox::new();
    let set = |name: &str| {
        let root = sandbox.path(name).display().to_string();
        format!("backup_set(name = \"{name}\", roots = [\"{root}\"], to = [dest])\n")
    };
    sandbox.config(&(set("data") + &set("later")));
    sandbox.init_repo("repo");
    let long = longest_path(&sandbox);
    write(&long, "too long to restore");
    let other = sandbox.path("later/a.txt");
    write(&other, "a");
    assert_success(&sandbox, &["backup"]);
    check(&sandbox);
    record_damage(&sandbox, &[("data", &long), ("later", &other)]);
    sandbox.fake_tool(
        "restic",
        &format!(
            "case \" $* \" in *' ls '*' set:later '*) echo 'Fatal: i/o timeout' >&2; exit 1;; esac\n\
             exec '{}' \"$@\"",
            which("restic").display()
        ),
    );
    let cut = check(&sandbox);
    let sets = &cut["data"]["drill"]["sets"];
    assert_eq!(sets[1]["set"], "later", "{cut:#}");
    assert_eq!(sets[1]["damaged"], serde_json::json!([other]), "{cut:#}");
}

/// Every file changed since the snapshot: the drill compares nothing, which is neither a pass
/// nor damage, and alerts nothing.
#[test]
fn a_drill_with_every_file_changed_is_inconclusive_and_alerts_nothing() {
    let sandbox = sandbox();
    write(&sandbox.path("data/a.txt"), "a");
    write(&sandbox.path("data/b.txt"), "b");
    assert_success(&sandbox, &["backup"]);
    touch(&sandbox.path("data/a.txt"));
    touch(&sandbox.path("data/b.txt"));

    let check = sandbox.tend_json(&["check", "dest", "--json"]);
    assert_eq!(check["ok"], true, "{check:#}");
    assert_eq!(
        check["data"]["drill"]["result"], "inconclusive",
        "{check:#}"
    );
    let status = sandbox.tend_json(&["status", "--json"]);
    assert_eq!(
        upkeep(&status)["last_drill"]["verdict"],
        "inconclusive",
        "{status:#}"
    );
    assert_eq!(upkeep(&status)["damaged"], Value::Null, "{status:#}");
    assert_eq!(
        status["data"]["needs_you"],
        serde_json::json!([]),
        "{status:#}"
    );
    let text = assert_success(&sandbox, &["status"]);
    assert!(text.contains("inconclusive"), "{text}");
}

/// A per-file network error from `restore` (restic then exits 1 with "There were 1 errors")
/// is a quiet retry, not damage.
#[test]
fn a_network_error_while_restoring_is_retried_not_damage() {
    let sandbox = sandbox();
    write(&sandbox.path("data/a.txt"), "a");
    assert_success(&sandbox, &["backup"]);
    fake_restore(&sandbox, &[NETWORK]);

    let output = sandbox.tend(&["check", "dest", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let check: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(check["data"]["result"], "passed", "{check:#}");
    assert_eq!(check["data"]["drill"]["result"], "failed", "{check:#}");
    assert_eq!(check["data"]["drill"]["failure"], "network", "{check:#}");
    assert_eq!(check["data"]["damaged"], Value::Null, "{check:#}");
    let status = sandbox.tend_json(&["status", "--json"]);
    assert_eq!(upkeep(&status)["damaged"], Value::Null, "{status:#}");
    assert_eq!(
        status["data"]["needs_you"],
        serde_json::json!([]),
        "{status:#}"
    );
}

/// Damage the first set's restore found stands when its scratch files cannot be removed, and when
/// the second set's restore then halts or its record cannot be read.
#[test]
fn damage_found_before_a_later_set_halts_is_kept() {
    let sandbox = Sandbox::new();
    sandbox.config(&format!(
        "backup_set(name = \"one\", roots = [\"{}\"], to = [dest])\n\
         backup_set(name = \"two\", roots = [\"{}\"], to = [dest])\n",
        sandbox.path("one").display(),
        sandbox.path("two").display()
    ));
    sandbox.init_repo("repo");
    write(&sandbox.path("one/a.txt"), "a");
    write(&sandbox.path("two/b.txt"), "b");
    assert_success(&sandbox, &["backup"]);
    fake_restore(&sandbox, &[CORRUPT, NETWORK]);

    let output = sandbox.tend(&["check", "dest", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let check: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(check["data"]["drill"]["result"], "damaged", "{check:#}");
    assert_eq!(
        check["data"]["damaged"]["found_by"],
        serde_json::json!(["drill"]),
        "{check:#}"
    );

    let drilled = |upkeep: &str| {
        write(&sandbox.path("state/tend/dests/dest/upkeep.json"), upkeep);
        fs::remove_file(sandbox.path("restore-calls")).unwrap();
        self::check(&sandbox)
    };
    let mut fresh: Value =
        serde_json::from_str(&sandbox.read("state/tend/dests/dest/upkeep.json")).unwrap();
    for finding in ["damaged", "last_drill"] {
        fresh[finding] = Value::Null;
    }
    write(&sandbox.path("state/tend/dests/dest/sets/two.json"), "torn");
    let check = drilled(&fresh.to_string());
    assert_eq!(check["data"]["drill"]["result"], "damaged", "{check:#}");
}

const NETWORK: &str =
    "Load(<data/1f2e>, 0, 0) failed: dial tcp 10.0.0.1:443: connect: connection refused";
const CORRUPT: &str = "decrypting blob 1f2e failed: ciphertext verification failed";

/// Replaces `restic restore` with one that reports `errors[n]` for its `n`th call as a
/// per-file error on the restore root and exits 1, as restic does; other commands run restic. It
/// leaves a file where the restored tree should be, which removing that tree fails on.
fn fake_restore(sandbox: &Sandbox, errors: &[&str]) {
    let calls = sandbox.path("restore-calls");
    let mut script = format!(
        "case \" $* \" in *\" restore --json \"*)\n\
         echo x >> '{}'\n\
         for a; do [ \"$last\" = --target ] && : > \"$a\"; last=$a; done\n\
         case $(wc -l < '{}' | tr -d ' ') in\n",
        calls.display(),
        calls.display()
    );
    for (n, error) in errors.iter().enumerate() {
        writeln!(
            script,
            "{}) echo '{{\"message_type\":\"error\",\"error\":{{\"message\":\"{error}\"}},\
             \"during\":\"restore\",\"item\":\"/\"}}' >&2;;",
            n + 1
        )
        .unwrap();
    }
    write!(
        script,
        "esac\necho 'Fatal: There were 1 errors' >&2\nexit 1;;\nesac\nexec '{}' \"$@\"",
        which("restic").display()
    )
    .unwrap();
    sandbox.fake_tool("restic", &script);
}
