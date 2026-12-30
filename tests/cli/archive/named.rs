//! `tend archive PATH...`: naming a project is consent, and only inactivity is waived.
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};

use serde_json::Value;

use super::{items, project};
use crate::fixture::{Sandbox, assert_success, cargo_project, git, write};

/// The pushed project `code/demo`, just modified, in a set without `archive_after`.
fn sandbox() -> Sandbox {
    let s = project();
    s.config(&format!(
        "backup_set(name = \"code\", roots = [\"{}\"], to = [dest])\n",
        s.path("code").display()
    ));
    write(&s.path("code/demo/note"), "preserve me");
    s
}

fn archive(s: &Sandbox, mode: &str, project: &str) -> Value {
    let path = s.path(project);
    s.tend_json(&["archive", path.to_str().unwrap(), mode, "--json"])
}

#[test]
fn a_named_project_needs_neither_archive_after_nor_inactivity() {
    let s = sandbox();
    s.init_repo("repo");
    // Another project of the set is not named, so it stays.
    write(&s.path("code/other/file"), "stays");
    git(&s.path("code/other"), &["init"]);
    let plan = archive(&s, "--dry-run", "code/demo");
    let entries = plan["data"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{plan}");
    assert_eq!(entries[0]["verdict"], "candidate", "{plan}");
    assert!(plan["data"]["bytes"].as_u64().unwrap() > 0, "{plan}");
    assert!(s.path("code/demo").exists());
    let report = archive(&s, "--apply", "code/demo");
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["data"]["entries"][0]["verdict"], "archived");
    let marker = s.path("code/demo.tend");
    assert!(marker.is_file() && !s.path("code/demo").exists());
    assert_success(&s, &["restore", marker.to_str().unwrap()]);
    assert_eq!(s.read("code/demo/note"), "preserve me");
}

#[test]
fn work_that_is_only_here_is_refused_with_the_reason() {
    let s = sandbox();
    s.init_repo("repo");
    let repo = s.path("code/demo");
    let refused = |why: &str| {
        let report = archive(&s, "--apply", "code/demo");
        let entry = &report["data"]["entries"][0];
        assert_eq!(report["ok"], false, "{report}");
        assert_eq!(entry["verdict"], "blocked", "{report}");
        assert_eq!(entry["reason"], why, "{report}");
        assert!(repo.exists() && !s.path("code/demo.tend").exists());
    };
    write(&repo.join("note"), "edited");
    refused("staged, modified or untracked files");
    git(&repo, &["commit", "-am", "local only"]);
    refused("no matching origin tracking tip for refs/heads/main");
}

#[test]
fn a_refused_project_shows_its_size_discards_and_blockers() {
    let s = sandbox();
    let repo = s.path("code/demo");
    cargo_project(&repo, false);
    write(&repo.join(".gitignore"), "target/\n.env\n");
    write(&repo.join(".env"), "SECRET=kept");
    let plan = archive(&s, "--dry-run", "code/demo");
    let entry = &plan["data"]["entries"][0];
    assert_eq!(entry["verdict"], "blocked", "{plan}");
    let blockers = items(entry, "blockers", &repo);
    let names: Vec<_> = blockers.iter().map(|b| b.0.as_str()).collect();
    assert_eq!(names, [".env", "target"], "{plan}");
    let blocked: u64 = blockers.iter().map(|b| b.1).sum();
    assert!(entry["bytes"].as_u64().unwrap() > blocked, "{plan}");
}

#[test]
fn a_path_that_is_no_repository_root_in_a_set_is_refused() {
    let s = sandbox();
    write(&s.path("code/demo/src/lib"), "part of a repository");
    write(&s.path("code/plain/file"), "no repository");
    write(&s.path("outside/file"), "in no set");
    git(&s.path("outside"), &["init"]);
    symlink(s.path("code/demo"), s.path("code/link")).unwrap();
    for (path, why) in [
        ("code/demo/src", "not the root of a Git repository"),
        ("code/plain", "not the root of a Git repository"),
        ("code/demo/note", "not a directory"),
        ("code/link", "a symbolic link: name the checkout itself"),
        ("code/link/", "a symbolic link: name the checkout itself"),
        ("code/gone", "no such directory"),
        ("outside", "not in a backup set"),
    ] {
        let plan = archive(&s, "--dry-run", path);
        let entry = &plan["data"]["entries"][0];
        assert_eq!(entry["verdict"], "blocked", "{path}: {plan}");
        assert_eq!(entry["reason"], why, "{path}: {plan}");
    }
}

#[test]
fn a_named_archive_leaves_the_daily_passs_failure_alone() {
    let s = project();
    s.init_repo("repo");
    write(&s.path("code/bad.tend"), "conflict");
    git(
        &s.path("code"),
        &["clone", s.path("origin").to_str().unwrap(), "bad"],
    );
    assert!(!s.tend(&["archive", "--apply"]).status.success());
    let recorded = s.read("state/tend/archive-error.json");
    assert!(recorded.contains("bad"), "{recorded}");
    let marker = s.path("code/demo.tend");
    assert_success(&s, &["restore", marker.to_str().unwrap()]);
    assert_eq!(archive(&s, "--apply", "code/demo")["ok"], true);
    assert_eq!(s.read("state/tend/archive-error.json"), recorded);
}

#[test]
fn a_checkout_directory_that_cannot_be_moved_is_refused_before_any_copy() {
    let s = sandbox();
    let repo = s.path("code/demo");
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o555)).unwrap();
    let report = archive(&s, "--apply", "code/demo");
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o755)).unwrap();
    let entry = &report["data"]["entries"][0];
    assert_eq!(entry["verdict"], "failed", "{report}");
    assert_eq!(entry["reason"], "its directory is not writable", "{report}");
}

#[test]
fn a_failing_check_of_one_project_does_not_hide_that_another_was_archived() {
    let s = sandbox();
    s.init_repo("repo");
    let origin = s.path("origin");
    git(
        &s.path("code"),
        &["clone", origin.to_str().unwrap(), "next"],
    );
    // Open files can be listed only until the first project is gone, from its hold too.
    s.fake_tool(
        "lsof",
        &format!(
            "ls -d '{0}/code/demo' '{0}'/state/tend/archives/receipt-*/checkout 2>/dev/null \\\n\
             | grep -q . || exit 1\nprintf 'fcwd\\nn/\\n'",
            s.path("").display()
        ),
    );
    let (first, second) = (s.path("code/demo"), s.path("code/next"));
    let (first, second) = (first.to_str().unwrap(), second.to_str().unwrap());
    let report = s.tend_json(&["archive", first, second, "--apply", "--json"]);
    let verdicts: Vec<_> = report["data"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("{report}"))
        .iter()
        .map(|entry| entry["verdict"].as_str().unwrap())
        .collect();
    assert_eq!(verdicts, ["archived", "failed"], "{report}");
    assert!(s.path("code/next/note").exists());
}
