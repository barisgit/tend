//! What `tend restore` gives back.
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

use rustix::fs::{XattrFlags, getxattr, setxattr};

use super::{age, project};
use crate::fixture::{assert_success, describe, write};

const XATTR: &str = "user.tend-test";

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn the_checkout_directory_keeps_its_own_mode_and_attributes() {
    let s = project();
    s.init_repo("repo");
    let (repo, marker) = (s.path("code/demo"), s.path("code/demo.tend"));
    set_mode(&repo, 0o751);
    setxattr(&repo, XATTR, b"kept", XattrFlags::empty()).unwrap();
    age(&repo);
    assert_success(&s, &["archive", "--apply"]);
    assert!(!repo.exists());
    assert_success(&s, &["restore", marker.to_str().unwrap()]);
    assert_eq!(mode(&repo), 0o751);
    let mut value = [0; 16];
    let len = getxattr(&repo, XATTR, &mut value[..]).unwrap();
    assert_eq!(&value[..len], b"kept");
}

/// The digest does not see attributes, so the first archive's copy would pass for the second's.
#[test]
fn an_attribute_set_after_a_restore_is_in_the_next_archive() {
    let s = project();
    s.init_repo("repo");
    let (repo, marker) = (s.path("code/demo"), s.path("code/demo.tend"));
    let round_trip = || {
        age(&repo);
        assert_success(&s, &["archive", "--apply"]);
        assert_success(&s, &["restore", marker.to_str().unwrap()]);
    };
    round_trip();
    let paths = [repo.clone(), repo.join("note")];
    for path in &paths {
        setxattr(path, XATTR, b"new", XattrFlags::empty()).unwrap();
    }
    round_trip();
    for path in &paths {
        let mut value = [0; 16];
        assert_eq!(getxattr(path, XATTR, &mut value[..]), Ok(3), "{path:?}");
    }
}

/// Its snapshot holds what is in the checkout, not the directory, and its digest says so.
#[test]
fn a_version_1_marker_stays_restorable() {
    let s = project();
    s.init_repo("repo");
    let source = s.path("source");
    write(&source.join(".git/HEAD"), "ref: refs/heads/main\n");
    write(&source.join("note"), "preserve me");
    set_mode(&source.join(".git"), 0o755);
    set_mode(&source.join(".git/HEAD"), 0o644);
    set_mode(&source.join("note"), 0o644);
    let output = Command::new("restic")
        .current_dir(&source)
        .arg("-r")
        .arg(s.path("repo"))
        .arg("--password-file")
        .arg(s.path("password"))
        .args(["backup", "--json", "--host", "test"])
        .args(["--tag", "tend:archive", "."])
        .env("RESTIC_CACHE_DIR", s.path("cache"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", describe(&output));
    let summary = String::from_utf8(output.stdout).unwrap();
    let summary: serde_json::Value = serde_json::from_str(summary.lines().last().unwrap()).unwrap();
    let marker = serde_json::json!({
        "version": 1,
        "machine": "test",
        "set": "code",
        "project": "old",
        "origin": "unused",
        "head": "unused",
        "archived_at": "2026-01-01T00:00:00Z",
        "bytes": 0,
        "logical": 32,
        // As tend wrote it before version 2.
        "digest": "fec97bcc970d32e3f8e9f6f560851812e442cc0070a6e1fc712f459ad453a5eb",
        "discarded": [],
        "snapshots": {"dest": summary["snapshot_id"]},
    });
    let path = s.path("code/old.tend");
    write(&path, &marker.to_string());
    assert_success(&s, &["restore", path.to_str().unwrap()]);
    assert_eq!(s.read("code/old/note"), "preserve me");
    assert!(!path.exists());
}

#[test]
fn restore_never_publishes_over_an_interrupted_retirement() {
    let s = project();
    s.init_repo("repo");
    assert_success(&s, &["archive", "--apply"]);
    let held = "state/tend/archives/receipt-interrupted/checkout/note";
    write(&s.path(held), "newer original");
    write(
        &s.path("state/tend/archives/receipt-interrupted/path"),
        s.path("code/demo").to_str().unwrap(),
    );
    let marker = s.path("code/demo.tend");
    let result = s.tend(&["restore", marker.to_str().unwrap()]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("interrupted archive"));
    assert!(marker.exists() && !s.path("code/demo").exists());
    assert_eq!(s.read(held), "newer original");
}
