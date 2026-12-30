//! Offline inventory of real Git repositories.
use crate::fixture::{CACHEDIR_TAG, Sandbox, assert_success, git, write};
use serde_json::json;
use std::fs;

fn sandbox() -> Sandbox {
    let s = Sandbox::new();
    let root = s.path("code");
    fs::create_dir(&root).unwrap();
    s.config(&format!(
        "backup_set(name = 'code', roots = [{root:?}], to = [dest])\nusage(roots = [{root:?}])"
    ));
    git(&root, &["init", "-q"]);
    s
}

#[test]
fn projects_reports_local_work_and_only_non_artifact_ignored_files() {
    let s = sandbox();
    let root = s.path("code");
    write(
        &root.join(".gitignore"),
        ".env\n.DS_Store\ntarget/\nlocal/\n",
    );
    write(&root.join("Cargo.toml"), "initial");
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "base"]);
    git(
        &root,
        &["remote", "add", "origin", "https://example.invalid/repo"],
    );
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&root, &["commit", "--allow-empty", "-qm", "local"]);
    write(&root.join("Cargo.toml"), "stash");
    git(&root, &["stash", "-q"]);
    write(&root.join("Cargo.toml"), "changed");
    write(&root.join("new"), "untracked");
    write(&root.join(".env"), "1234");
    write(&root.join("local/notes"), "abcdef");
    write(&root.join(".DS_Store"), "skip");
    write(&root.join("target/CACHEDIR.TAG"), CACHEDIR_TAG);
    let report = s.tend_json(&["projects", "--json"]);
    assert_eq!(report["ok"], true, "{report}");
    let row = &report["data"]["projects"][0];
    assert_eq!(row["path"], json!(root));
    assert_eq!(row["set"], "code");
    assert_eq!(row["bytes"], json!(null));
    assert_eq!(row["branch"], "main");
    assert!(row["last_commit"].is_string());
    assert_eq!(row["has_remote"], true);
    for key in ["unpushed", "stashes", "changed", "untracked"] {
        assert_eq!(row[key], 1, "{key}: {row}");
    }
    assert_eq!(
        row["ignored"],
        json!({"count":2,"bytes":10,"largest":["local/notes",".env"]})
    );
    assert!(assert_success(&s, &["projects"]).contains("last fetch or push"));
}

#[test]
fn projects_lists_nested_and_linked_checkouts_bare_stores_and_git_failures_separately() {
    let s = sandbox();
    let root = s.path("code");
    git(&root, &["commit", "--allow-empty", "-qm", "base"]);
    git(&root, &["worktree", "add", "-q", "--detach", "linked"]);
    git(&root, &["worktree", "add", "-q", "--detach", "../outside"]);
    git(&root, &["init", "-q", "nested"]);
    git(&root, &["init", "-q", "--bare", "bare"]);
    write(&root.join("broken/.git"), "not git");
    assert_success(&s, &["usage", "--measure"]);
    let report = s.tend_json(&["projects", "--json"]);
    let rows = report["data"]["projects"].as_array().unwrap();
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert!(rows[0]["bytes"].is_u64());
    assert_eq!(rows[0]["worktrees"], json!([s.path("outside")]));
    assert_eq!(rows[1]["kind"], "bare");
    assert!(rows[2]["error"].is_string());
    assert!(rows[2]["changed"].is_null());
    assert_eq!(rows[3]["kind"], "linked");
    assert!(rows[3]["branch"].is_null());
    assert_eq!(rows[4]["branch"], "main");
    assert!(rows[4]["last_commit"].is_null());
    assert_eq!(rows[4]["has_remote"], false);
}

#[test]
fn projects_keeps_nested_work_out_of_its_parent() {
    let s = sandbox();
    let root = s.path("code");
    git(&root, &["init", "-q", "child"]);
    git(&root, &["init", "-q", "--bare", "store.git"]);
    write(&root.join("child/local"), "only here");
    write(&root.join("child/.gitignore"), ".env\n");
    write(&root.join("child/.env"), "only here");
    git(&root.join("child"), &["add", ".gitignore"]);
    git(&root.join("child"), &["commit", "-qm", "first"]);
    let report = s.tend_json(&["projects", "--json"]);
    let rows = &report["data"]["projects"];
    for (i, n) in [0, 1].into_iter().enumerate() {
        assert_eq!(rows[i]["untracked"], n, "{rows}");
        assert_eq!(rows[i]["ignored"]["count"], n, "{rows}");
        assert_eq!(rows[i]["unpushed"], n, "{rows}");
    }
}

#[test]
fn projects_keeps_known_changes_and_ignored_files_when_the_index_hides_work() {
    let s = sandbox();
    let root = s.path("code");
    write(&root.join(".gitignore"), ".env\n");
    write(&root.join("hidden"), "first");
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "first"]);
    git(&root, &["update-index", "--assume-unchanged", "hidden"]);
    write(&root.join(".gitignore"), ".env\n*.tmp\n");
    write(&root.join(".env"), "local");
    let row = &s.tend_json(&["projects", "--json"])["data"]["projects"][0];
    assert!(row["error"].is_string());
    assert_eq!(row["changed"], 1, "{row}");
    assert_eq!(row["ignored"]["count"], 1);
}

#[test]
fn projects_reports_a_broken_stash_instead_of_zero() {
    let s = sandbox();
    write(&s.path("code/.git/refs/stash"), "");
    let row = &s.tend_json(&["projects", "--json"])["data"]["projects"][0];
    assert!(row["error"].is_string(), "{row}");
    assert!(row["stashes"].is_null());
    assert_eq!(row["changed"], 0);
}

#[test]
fn projects_lists_overlapping_sets_once_under_the_first_set() {
    let s = sandbox();
    let root = s.path("code");
    s.config(&format!("backup_set(name='z', roots=[{root:?}], to=[dest])\nbackup_set(name='a', roots=[{root:?}], to=[dest])"));
    let report = s.tend_json(&["projects", "--json"]);
    let rows = report["data"]["projects"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["set"], "z");
}

#[test]
fn projects_does_not_invent_deletions_in_a_bare_worktree_hub() {
    let s = sandbox();
    let root = s.path("code");
    write(&root.join("file"), "tracked");
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "first"]);
    git(&root, &["clone", "--bare", "-q", ".", "hub/.bare"]);
    write(&root.join("hub/.git"), "gitdir: ./.bare\n");
    let report = s.tend_json(&["projects", "--json"]);
    let rows = report["data"]["projects"].as_array().unwrap();
    assert_eq!(rows[1]["kind"], "bare", "{rows:?}");
    assert!(rows[1]["changed"].is_null());
    assert_eq!(rows.len(), 2);
}

#[test]
fn projects_keeps_a_separate_git_directory_out_of_file_counts() {
    let s = sandbox();
    let root = s.path("code");
    fs::create_dir(root.join("child")).unwrap();
    git(
        &root,
        &["init", "-q", "--separate-git-dir=child/.store", "child"],
    );
    let report = s.tend_json(&["projects", "--json"]);
    let rows = report["data"]["projects"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["untracked"], 0, "{rows:?}");
}

#[test]
fn projects_still_reports_ignored_files_when_git_cannot_compare_head() {
    let s = sandbox();
    let root = s.path("code");
    write(&root.join(".gitignore"), ".env\n");
    git(&root, &["add", ".gitignore"]);
    git(&root, &["commit", "-qm", "first"]);
    write(&root.join(".env"), "local");
    // Status needs HEAD's tree, but Git can still enumerate ignored files from the index.
    let output = std::process::Command::new("git")
        .current_dir(&root)
        .args(["rev-parse", "HEAD^{tree}"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let oid = String::from_utf8(output.stdout).unwrap();
    let (dir, file) = oid.trim().split_at(2);
    fs::rename(
        root.join(".git/objects").join(dir).join(file),
        s.path("tree"),
    )
    .unwrap();
    let row = &s.tend_json(&["projects", "--json"])["data"]["projects"][0];
    assert!(row["error"].is_string(), "{row}");
    assert!(row["changed"].is_null());
    assert_eq!(row["ignored"]["largest"], json!([".env"]), "{row}");
}
