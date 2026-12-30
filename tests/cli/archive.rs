//! Archiving leaves a durable pointer, never a partial or overwritten checkout.
use super::fixture::{Sandbox, assert_success, cargo_project, git, write};
use std::os::unix::fs::PermissionsExt as _;
use std::{fs, path::Path, process::Command};

pub fn age(path: &Path) {
    assert!(
        Command::new("find")
            .arg(path)
            .args(["-exec", "touch", "-h", "-t", "202001010000", "{}", "+"])
            .status()
            .unwrap()
            .success()
    );
}

pub fn project() -> Sandbox {
    let s = Sandbox::new();
    let repo = s.path("code/demo");
    write(&repo.join("note"), "preserve me");
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["add", "note"]);
    git(&repo, &["commit", "-m", "initial"]);
    let origin = s.path("origin");
    let origin = origin.to_str().unwrap();
    git(&repo, &["init", "--bare", origin]);
    git(&repo, &["remote", "add", "origin", origin]);
    git(&repo, &["push", "-u", "origin", "main"]);
    age(&repo);
    s.config(&format!(
        "backup_set(name = \"code\", roots = [\"{}\"], to = [dest], archive_after = \"60d\")\n",
        s.path("code").display()
    ));
    s
}

#[test]
fn archive_round_trip_preserves_git_and_never_overwrites() {
    let s = project();
    let head = s.path("code/demo/.git/HEAD");
    fs::set_permissions(&head, fs::Permissions::from_mode(0o444)).unwrap();
    let marker = s.path("code/demo.tend");
    let restore = ["restore", "--", marker.to_str().unwrap()];
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["entries"][0]["verdict"], "candidate", "{plan}");
    assert!(!marker.exists() && !s.path("repo").exists());
    s.init_repo("repo");
    assert_success(&s, &["archive", "--apply"]);
    assert!(marker.is_file() && !s.path("code/demo").exists());
    let misplaced = s.path("demo.tend");
    fs::copy(&marker, &misplaced).unwrap();
    let rejected = s.tend_json(&["restore", "--json", misplaced.to_str().unwrap()]);
    assert_eq!(rejected["ok"], false);
    assert_eq!(rejected["diagnostics"][0]["code"], "restore-failed");
    assert!(!s.path("demo").exists());
    write(&s.path("code/demo/new"), "keep");
    assert!(!s.tend(&restore).status.success());
    assert_eq!(s.read("code/demo/new"), "keep");
    fs::rename(s.path("code/demo"), s.path("other")).unwrap();
    let saved = s.read("code/demo.tend");
    let mut bad: serde_json::Value = serde_json::from_str(&saved).unwrap();
    bad["digest"] = "wrong".into();
    write(&marker, &bad.to_string());
    assert!(!s.tend(&restore).status.success());
    assert!(marker.exists() && !s.path("code/demo").exists());
    write(&marker, &saved);
    assert_success(&s, &restore);
    assert_eq!(s.read("code/demo/note"), "preserve me");
    assert_eq!(head.metadata().unwrap().permissions().mode() & 0o777, 0o444);
    git(&s.path("code/demo"), &["fsck", "--full"]);
    assert!(!marker.exists());
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    assert_eq!(
        plan["data"]["entries"][0]["reason"], "recent activity",
        "{plan}"
    );
}

#[test]
fn a_missing_second_destination_keeps_the_checkout() {
    let s = project();
    s.init_repo("repo");
    s.config(&format!(
        r#"missing = destination(name="other", repo="{}", password=password_file("{}"))
backup_set(name="code", roots=["{}"], to=[dest, missing], archive_after="60d")
"#,
        s.path("missing").display(),
        s.path("password").display(),
        s.path("code").display()
    ));
    let report = s.tend_json(&["archive", "--apply", "--json"]);
    assert_eq!(report["data"]["failed"], 1, "{report}");
    assert!(
        report["data"]["entries"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("other"),
        "{report}"
    );
    assert_eq!(s.read("code/demo/note"), "preserve me");
    assert!(!s.path("code/demo.tend").exists());
    let status = s.tend_json(&["status", "--json"]);
    assert!(
        status["data"]["needs_you"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["kind"] == "archive-error")
    );
    s.init_repo("missing");
    assert_success(&s, &["archive", "--apply"]);
    let status = s.tend_json(&["status", "--json"]);
    assert!(
        !status["data"]["needs_you"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["kind"] == "archive-error")
    );
    let snapshots = s.restic("repo", &["snapshots", "--json"]);
    let ids: Vec<serde_json::Value> = serde_json::from_slice(&snapshots.stdout).unwrap();
    assert_eq!(ids.len(), 1, "retries must reuse verified copies");
    fs::rename(s.path("repo"), s.path("offline")).unwrap();
    assert_success(&s, &["restore", s.path("code/demo.tend").to_str().unwrap()]);
    assert_eq!(s.read("code/demo/note"), "preserve me");
}

#[test]
fn cannot_archive_from_stale_tracking_refs_or_over_a_marker() {
    let s = project();
    s.init_repo("repo");
    for args in [&["archive"][..], &["archive", "--dry-run", "--apply"]] {
        assert!(!s.tend(args).status.success());
    }
    let apply = || s.tend_json(&["archive", "--apply", "--json"]);
    git(&s.path("origin"), &["update-ref", "-d", "refs/heads/main"]);
    let report = apply();
    assert_eq!(report["data"]["failed"], 1, "{report}");
    let reason = &report["data"]["entries"][0]["reason"];
    assert_eq!(reason, "no matching origin tip for refs/heads/main");
    assert!(!s.path("code/demo.tend").exists());
    git(&s.path("code/demo"), &["push", "origin", "main"]);
    write(&s.path("code/demo.tend"), "other data");
    let report = apply();
    let entry = &report["data"]["entries"][0];
    assert_eq!(entry["verdict"], "failed", "{report}");
    let reason = entry["reason"].as_str().unwrap();
    assert!(reason.starts_with("both checkout and marker exist"));
    assert_eq!(s.read("code/demo.tend"), "other data");
    assert_eq!(s.read("code/demo/note"), "preserve me");
}

#[test]
fn a_crash_never_turns_a_held_checkout_into_disposable_scratch() {
    let s = project();
    let held = "state/tend/archives/receipt-interrupted/checkout/note";
    write(&s.path(held), "preserve this edited original");
    let output = s.tend(&["archive", "--apply"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("interrupted archive"));
    assert_eq!(s.read(held), "preserve this edited original");
    assert_eq!(s.read("code/demo/note"), "preserve me");
}

#[test]
fn a_second_set_covering_the_same_project_blocks_archive() {
    let s = project();
    let root = s.path("code");
    s.config(&format!(
        r#"backup_set(name="code", roots=["{}"], to=[dest], archive_after="60d")
backup_set(name="another", roots=["{}"], to=[dest])
"#,
        root.display(),
        root.display()
    ));
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["entries"][0]["verdict"], "blocked", "{plan}");
}

#[test]
fn a_lost_checkpoint_is_replaced_only_after_fresh_verification() {
    let s = project();
    s.init_repo("repo");
    assert_success(&s, &["archive", "--apply"]);
    let marker = s.path("code/demo.tend");
    assert_success(&s, &["restore", marker.to_str().unwrap()]);
    let checkpoint = s
        .path("state/tend/archives")
        .read_dir()
        .unwrap()
        .map(|x| x.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "id"))
        .unwrap();
    let missing = "0".repeat(64);
    fs::write(&checkpoint, &missing).unwrap();
    age(&s.path("code/demo"));
    assert_success(&s, &["archive", "--apply"]);
    assert_ne!(fs::read_to_string(checkpoint).unwrap(), missing);
    assert!(marker.exists());
}

fn commit(repo: &Path, files: &[&str]) {
    git(repo, &[&["add", "-f", "--"], files].concat());
    git(repo, &["commit", "-m", "fixture"]);
    git(repo, &["push"]);
}

fn config(s: &Sandbox, options: &str) {
    s.config(&format!(
        "backup_set(name = \"code\", roots = [\"{}\"], to = [dest], archive_after = \"60d\"{options})\n",
        s.path("code").display()
    ));
}

/// `(path relative to the project, bytes, why)` of an entry's discards or blockers.
fn items(entry: &serde_json::Value, kind: &str, repo: &Path) -> Vec<(String, u64, String)> {
    let mut items: Vec<_> = entry[kind]
        .as_array()
        .unwrap_or_else(|| panic!("{entry}"))
        .iter()
        .map(|item| {
            let path = Path::new(item["path"].as_str().unwrap());
            (
                path.strip_prefix(repo).unwrap().display().to_string(),
                item["bytes"].as_u64().unwrap(),
                item["why"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    items.sort();
    items
}

/// A Rust project with a signed `target`, a tracked symlink and a gitignored `.env`.
fn rust_project() -> (Sandbox, std::path::PathBuf) {
    let s = project();
    let repo = s.path("code/demo");
    write(&repo.join(".gitignore"), "target/\n.env\n");
    cargo_project(&repo, true);
    assert!(
        Command::new("sh")
            .current_dir(&repo)
            .args(["-c", "umask 077 && ln -s Cargo.toml link"])
            .status()
            .unwrap()
            .success()
    );
    commit(&repo, &[".gitignore", "Cargo.toml", "link"]);
    write(&repo.join(".env"), "SECRET=kept");
    age(&repo);
    (s, repo)
}

fn preview(s: &Sandbox) -> serde_json::Value {
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    plan["data"]["entries"][0].clone()
}

#[test]
fn only_standard_artifacts_are_discarded_and_keep_lines_unblock() {
    let (s, repo) = rust_project();
    let entry = preview(&s);
    assert_eq!(entry["verdict"], "blocked", "{entry}");
    let blockers = items(&entry, "blockers", &repo);
    assert_eq!(blockers.len(), 1, "{entry}");
    assert_eq!(blockers[0].0, ".env", "{entry}");
    config(&s, ", keep = [\".env\"]");
    let entry = preview(&s);
    assert_eq!(entry["verdict"], "candidate", "{entry}");
    let discards = items(&entry, "discards", &repo);
    assert_eq!(discards.len(), 1, "{entry}");
    assert_eq!(
        (discards[0].0.as_str(), discards[0].2.as_str()),
        ("target", "cargo-target")
    );
    assert!(discards[0].1 > 0, "{entry}");
    assert!(items(&entry, "blockers", &repo).is_empty(), "{entry}");
}

#[test]
fn an_archive_without_its_artifacts_restores_what_backup_keeps() {
    let (s, repo) = rust_project();
    config(&s, ", keep = [\".env\"], exclude = [\"/demo/.DS_Store\"]");
    write(&repo.join(".DS_Store"), "finder metadata");
    write(&repo.join("folder/.DS_Store"), "kept by the set");
    age(&repo);
    let entry = preview(&s);
    assert_eq!(entry["verdict"], "candidate", "{entry}");
    assert_eq!(items(&entry, "discards", &repo)[0].0, ".DS_Store");
    s.init_repo("repo");
    let report = s.tend_json(&["archive", "--apply", "--json"]);
    let marker = s.path("code/demo.tend");
    assert!(marker.is_file() && !repo.exists(), "{report}");
    let uploaded = s.snapshot_paths();
    assert!(uploaded.contains(Path::new("/.env")), "{uploaded:?}");
    assert!(!uploaded.contains(Path::new("/.DS_Store")), "{uploaded:?}");
    assert!(
        uploaded.contains(Path::new("/folder/.DS_Store")),
        "{uploaded:?}"
    );
    assert!(
        !uploaded.iter().any(|p| p.starts_with("/target")),
        "{uploaded:?}"
    );
    assert!(s.read("code/demo.tend").contains("\"target\""));
    assert!(!s.read("code/demo.tend").contains(".DS_Store"));
    assert_success(&s, &["restore", "--", marker.to_str().unwrap()]);
    assert_eq!(s.read("code/demo/.env"), "SECRET=kept");
    assert_eq!(
        fs::read_link(repo.join("link")).unwrap(),
        Path::new("Cargo.toml")
    );
    assert!(!repo.join("target").exists());
    assert!(!repo.join(".DS_Store").exists());
    assert_eq!(s.read("code/demo/folder/.DS_Store"), "kept by the set");
    git(&repo, &["fsck", "--full"]);
}

#[test]
fn the_finder_exception_is_only_for_excluded_untracked_regular_files() {
    let s = project();
    let repo = s.path("code/demo");
    config(&s, ", exclude = [\".DS_Store\"]");
    write(&repo.join("tracked/.DS_Store"), "tracked data");
    write(&repo.join("dir/.DS_Store/data"), "nested data");
    commit(&repo, &["tracked/.DS_Store"]);
    std::os::unix::fs::symlink("note", repo.join(".DS_Store")).unwrap();
    age(&repo);
    let entry = preview(&s);
    assert_eq!(entry["verdict"], "blocked", "{entry}");
    let blockers = items(&entry, "blockers", &repo);
    let names: Vec<_> = blockers.iter().map(|b| b.0.as_str()).collect();
    assert_eq!(names, [".DS_Store", "dir/.DS_Store", "tracked/.DS_Store"]);
    assert!(items(&entry, "discards", &repo).is_empty(), "{entry}");
}

#[test]
fn every_other_exclusion_blocks_with_its_path_and_size() {
    let s = project();
    let repo = s.path("code/demo");
    write(
        &repo.join(".gitignore"),
        "*.mp4\n.DS_Store\ntarget/\nnode_modules/\n",
    );
    write(&repo.join("package.json"), "{}");
    write(&repo.join("node_modules/.package-lock.json"), "{}");
    write(&repo.join("node_modules/patched.js"), "kept by backup");
    cargo_project(&repo, false);
    commit(
        &repo,
        &[
            ".gitignore",
            "package.json",
            "Cargo.toml",
            "node_modules/patched.js",
        ],
    );
    fs::write(repo.join("clip.mp4"), vec![7u8; 1 << 20]).unwrap();
    write(&repo.join(".DS_Store"), "finder");
    age(&repo);
    let blockers = |s: &Sandbox| {
        let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
        let entry = &plan["data"]["entries"][0];
        assert_eq!(entry["verdict"], "blocked", "{plan}");
        (
            items(entry, "blockers", &repo),
            items(entry, "discards", &repo),
        )
    };
    let (found, discards) = blockers(&s);
    assert_eq!(discards.len(), 1, "{discards:?}");
    assert_eq!(discards[0].0, ".DS_Store");
    let names: Vec<&str> = found.iter().map(|b| b.0.as_str()).collect();
    assert_eq!(
        names,
        ["clip.mp4", "node_modules/.package-lock.json", "target"],
        "{found:?}"
    );
    assert!(found[0].1 >= 1 << 20, "{found:?}");
    assert!(found[2].2.contains("signature"), "{found:?}");
    // A file the backup keeps inside an artifact keeps the artifact too.
    fs::remove_file(repo.join("clip.mp4")).unwrap();
    fs::remove_file(repo.join(".DS_Store")).unwrap();
    cargo_project(&repo, true);
    age(&repo);
    let (found, discards) = blockers(&s);
    assert_eq!(discards.len(), 1, "{discards:?}");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, "node_modules/.package-lock.json");
}

#[test]
fn the_sets_own_exclude_and_real_untracked_work_still_block() {
    let s = project();
    let repo = s.path("code/demo");
    config(&s, ", exclude = [\"secret\", \"target\"]");
    write(&repo.join(".gitignore"), "vault/\ntarget/\n");
    cargo_project(&repo, true);
    commit(&repo, &[".gitignore", "Cargo.toml"]);
    write(&repo.join("vault/secret"), "never uploaded either");
    age(&repo);
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    let entry = &plan["data"]["entries"][0];
    assert_eq!(entry["verdict"], "blocked", "{plan}");
    assert!(
        entry["reason"].as_str().unwrap().contains("excluded"),
        "{plan}"
    );
    let found = items(entry, "blockers", &repo);
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(
        (found[0].0.as_str(), found[1].0.as_str()),
        ("vault", "vault/secret")
    );
    fs::remove_dir_all(repo.join("vault")).unwrap();
    write(&repo.join("secret"), "never uploaded");
    age(&repo);
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["entries"][0]["verdict"], "blocked", "{plan}");
    fs::remove_file(repo.join("secret")).unwrap();
    age(&repo);
    // A standard artifact is left out whichever statement excludes it.
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["entries"][0]["verdict"], "candidate", "{plan}");
    write(&repo.join("draft.md"), "unpushed thought");
    age(&repo);
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["entries"][0]["verdict"], "blocked", "{plan}");
}

#[test]
fn a_drop_inside_a_verified_discard_does_not_block_its_parent() {
    let (s, repo) = rust_project();
    config(&s, ", keep = [\".env\"], exclude = [\".DS_Store\"]");
    write(&repo.join("target/debug/.DS_Store"), "metadata");
    age(&repo);
    let entry = preview(&s);
    assert_eq!(entry["verdict"], "candidate", "{entry}");
    assert_eq!(items(&entry, "discards", &repo)[0].0, "target");
}

#[test]
fn a_missing_sibling_root_reports_failure_without_blocking_a_complete_checkout() {
    let s = project();
    s.config(&format!(
        r#"backup_set(name="code", roots=["{}", "{}"], to=[dest], archive_after="60d")
"#,
        s.path("code").display(),
        s.path("missing").display()
    ));
    let plan = s.tend_json(&["archive", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["failed"], 1, "{plan}");
    assert_eq!(plan["data"]["count"], 1, "{plan}");
}

#[test]
fn disabling_archives_hides_the_previous_failure() {
    let s = project();
    write(&s.path("code/demo.tend"), "conflict");
    assert!(!s.tend(&["archive", "--apply"]).status.success());
    s.config(&format!(
        r#"backup_set(name="code", roots=["{}"], to=[dest])"#,
        s.path("code").display()
    ));
    let status = s.tend_json(&["status", "--json"]);
    assert!(
        !status["data"]["needs_you"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["kind"] == "archive-error")
    );
}

#[test]
fn a_busy_archive_destination_is_not_a_failed_attempt() {
    let s = project();
    let lock = s.path("state/tend/dests/dest/lock");
    write(&lock, "");
    let held = fs::File::open(lock).unwrap();
    held.lock().unwrap();
    let output = s.tend(&["archive", "--apply", "--json"]);
    assert_eq!(output.status.code(), Some(75));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["diagnostics"][0]["code"], "busy");
    assert!(!s.path("state/tend/archive-error.json").exists());
    assert!(s.path("code/demo/note").exists());
}

#[test]
fn archive_protects_the_password_needed_to_restore() {
    let s = project();
    let config = s.read("config.star").replace(
        s.path("password").to_str().unwrap(),
        s.path("code/demo/note").to_str().unwrap(),
    );
    write(&s.path("config.star"), &config);
    assert_eq!(preview(&s)["reason"], "protected tend path");
}

#[test]
fn archive_resolves_repository_and_password_from_the_callers_directory() {
    let s = project();
    let config = s
        .read("config.star")
        .replace(s.path("repo").to_str().unwrap(), "repo")
        .replace(s.path("password").to_str().unwrap(), "password");
    write(&s.path("config.star"), &config);
    for args in [
        ["init", "dest"],
        ["archive", "--apply"],
        ["restore", "code/demo.tend"],
    ] {
        let output = s.command(&args).current_dir(s.path("")).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            super::fixture::describe(&output)
        );
    }
    assert_eq!(s.read("code/demo/note"), "preserve me");
}

#[test]
fn commands_report_missing_config_in_json() {
    let s = Sandbox::new();
    for args in [
        &["archive", "--dry-run", "--json"][..],
        &["restore", "demo.tend", "--json"],
        &["status", "--json"],
        &["backup", "--json"],
        &["check", "dest", "--json"],
        &["init", "dest", "--json"],
        &["clean", "--dry-run", "--json"],
    ] {
        let output = s.tend(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["command"], args[0]);
        assert_eq!(report["ok"], false);
        assert_eq!(report["diagnostics"][0]["code"], "config-unreadable");
    }
}

#[test]
fn only_a_regular_file_can_be_a_cache_signature() {
    let (s, repo) = rust_project();
    config(&s, ", keep = [\".env\"]");
    let tag = repo.join("target/CACHEDIR.TAG");
    fs::rename(&tag, s.path("tag")).unwrap();
    std::os::unix::fs::symlink(s.path("tag"), &tag).unwrap();
    age(&repo);
    let entry = preview(&s);
    assert_eq!(entry["verdict"], "blocked", "{entry}");
    fs::remove_file(&tag).unwrap();
    assert!(Command::new("mkfifo").arg(&tag).status().unwrap().success());
    age(&repo);
    assert_eq!(preview(&s)["verdict"], "blocked");
}

#[test]
fn a_writer_finishing_at_the_first_held_open_file_scan_keeps_the_checkout() {
    let s = project();
    s.init_repo("repo");
    s.fake_tool(
        "lsof",
        &format!(
            r#"
for file in '{}/state/tend/archives'/receipt-*/checkout/note; do
    if test -f "$file"; then echo edited > "$file"; fi
done
printf 'fcwd\nn/\n'
"#,
            s.path("").display()
        ),
    );
    let report = s.tend_json(&["archive", "--apply", "--json"]);
    assert_eq!(report["data"]["failed"], 1, "{report}");
    assert_eq!(s.read("code/demo/note"), "edited\n");
    assert!(!s.path("code/demo.tend").exists());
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
