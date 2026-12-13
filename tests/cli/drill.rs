//! The restore drill end to end through `tend check`: real restic repositories, real
//! restores, a corrupted pack.

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::SystemTime;

use serde_json::Value;

use crate::fixture::{Sandbox, assert_success, describe, noise, write};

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
    let mut corrupted = intact.clone();
    corrupted[intact.len() / 2..][..8].copy_from_slice(b"CORRUPT!");
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&pack, &corrupted).unwrap();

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
