//! Moving into the hold, restoring and purging.

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{act, back_up, check, contents, films, hold, json, sandbox, set, tend, text, token};
use crate::fixture::{Sandbox, backdate, cargo_project, describe, git, write};

fn folder(sandbox: &Sandbox, id: &str) -> PathBuf {
    sandbox.path("state/tend/removed").join(id)
}

fn listed(sandbox: &Sandbox) -> Value {
    json(sandbox, &["removed"])["data"].clone()
}

/// The one item a restore or purge reports.
fn change(sandbox: &Sandbox, args: &[&str]) -> Value {
    let report = json(sandbox, &[&["removed"], args].concat());
    let item = report["data"]["items"][0].clone();
    let done = item["status"] == "restored" || item["status"] == "purged";
    assert_eq!(report["ok"], done, "{report:#}");
    item
}

fn restore(sandbox: &Sandbox, id: &str) -> Value {
    change(sandbox, &["--restore", id])
}

fn purge(sandbox: &Sandbox, id: &str) -> Value {
    change(sandbox, &["--purge", id, "--permanent"])
}

fn error(item: &Value) -> &str {
    item["error"]
        .as_str()
        .unwrap_or_else(|| panic!("no error: {item:#}"))
}

#[test]
fn a_removed_folder_is_held_as_it_was_with_what_was_accepted() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let before = contents(&films);
    let checked = check(&sandbox, &films);
    let item = act(&sandbox, &films, &checked);
    assert_eq!(item["status"], "held", "{item:#}");
    assert!(!films.exists());
    let id = item["id"].as_str().unwrap();
    let held = listed(&sandbox);
    let listed = &held["items"][0];
    assert_eq!(listed["id"], id);
    assert_eq!(listed["path"], text(&films));
    assert_eq!(listed["status"], "held");
    assert_eq!(listed["facts"], checked["facts"], "what the user accepted");
    assert_eq!(listed["bytes"], checked["bytes"]);
    assert_eq!(listed["bytes_left"], checked["bytes"]);
    assert_eq!(held["bytes"], checked["bytes"]);
    let path = Path::new(listed["held_path"].as_str().unwrap());
    assert_eq!(contents(path), before);
}

#[test]
fn a_restore_needs_no_valid_config_and_leaves_nothing_behind() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let before = contents(&films);
    let id = hold(&sandbox, &films);
    write(&sandbox.path("config.star"), "nonsense(");
    assert_eq!(restore(&sandbox, &id)["status"], "restored");
    assert_eq!(contents(&films), before);
    assert_eq!(listed(&sandbox), json!({"items": [], "bytes": 0}));
    assert_eq!(
        error(&restore(&sandbox, &id)),
        "nothing is held under this id"
    );
    assert_eq!(
        error(&purge(&sandbox, "../../sets")),
        "nothing is held under this id"
    );
}

#[test]
fn a_warning_needs_accept() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let checked = check(&sandbox, &films);
    let args = ["remove", text(&films), "--token", token(&checked)];
    let report = json(&sandbox, &args);
    let item = &report["data"]["items"][0];
    assert_eq!(item["status"], "refused", "{report:#}");
    assert!(error(item).contains("--accept"));
    assert!(films.exists());
}

/// It still takes its space, so nobody should have to remember it.
#[test]
fn status_shows_what_is_held() {
    let sandbox = sandbox();
    let empty = json(&sandbox, &["status"]);
    assert_eq!(empty["data"]["removed"], json!({"items": 0, "bytes": 0}));
    hold(&sandbox, &films(&sandbox));
    let status = json(&sandbox, &["status"]);
    let expected = json!({"items": 1, "bytes": listed(&sandbox)["bytes"]});
    assert_eq!(status["data"]["removed"], expected);
    let status = tend(&sandbox, &["status"]);
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(
        status.contains("removed by hand: 1 item(s) held, still taking"),
        "{status}"
    );
}

#[test]
fn a_path_that_changed_since_the_check_stays() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let checked = check(&sandbox, &films);
    let changed = |checked: &Value, says: &str| {
        let item = act(&sandbox, &films, checked);
        assert_eq!(item["status"], "changed", "{item:#}");
        assert_eq!(item["id"], Value::Null);
        assert!(error(&item).contains(says), "{item:#}");
        assert_eq!(listed(&sandbox)["items"], json!([]));
    };
    write(&films.join("c.mov"), "new");
    changed(&checked, "3 files");
    assert!(films.join("c.mov").exists());

    // Less than the token saw is no news.
    fs::remove_file(films.join("c.mov")).unwrap();
    fs::remove_file(films.join("a.mov")).unwrap();
    let away = sandbox.path("home/away");
    fs::rename(&films, &away).unwrap();
    changed(&checked, "no longer there");
    super::films(&sandbox);
    changed(&checked, "something else is there now");
    fs::remove_dir_all(&films).unwrap();
    symlink(&away, &films).unwrap();
    changed(&checked, "something else is there now");
    fs::remove_file(&films).unwrap();
    fs::rename(&away, &films).unwrap();
    assert_eq!(act(&sandbox, &films, &checked)["status"], "held");
}

#[test]
fn a_commit_made_since_the_check_stops_the_removal() {
    let sandbox = sandbox();
    let app = sandbox.path("home/code/app");
    write(&app.join("a"), "a");
    git(&app, &["init", "-q"]);
    git(&app, &["add", "-A"]);
    git(&app, &["commit", "-qm", "one"]);
    back_up(&sandbox);
    let checked = check(&sandbox, &app);
    git(&app, &["commit", "-q", "--allow-empty", "-m", "two"]);
    back_up(&sandbox);
    let item = act(&sandbox, &app, &checked);
    assert_eq!(item["status"], "changed", "{item:#}");
    assert!(error(&item).contains("2 commits"), "{item:#}");
    // What has become a reason to refuse is not a change to accept.
    let checked = check(&sandbox, &app);
    let linked = sandbox.path("home/linked");
    git(&app, &["worktree", "add", "-q", text(&linked)]);
    assert_eq!(act(&sandbox, &app, &checked)["status"], "refused");
}

#[test]
fn one_path_that_fails_does_not_stop_the_others() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let (one, two) = (films.join("a.mov"), films.join("more"));
    let checks = [&one, &two].map(|path| check(&sandbox, path));
    let run = |tokens: [&str; 2]| {
        let args = ["remove", text(&one), text(&two), "--accept", "--token"];
        json(&sandbox, &[&args[..], &tokens].concat())
    };
    // Tokens in the wrong order move nothing.
    let swapped = run([token(&checks[1]), token(&checks[0])]);
    assert_eq!(
        swapped["data"]["items"][0]["status"], "refused",
        "{swapped:#}"
    );
    assert_eq!(
        swapped["data"]["items"][1]["status"], "refused",
        "{swapped:#}"
    );
    let garbled = run([token(&checks[0]), "nonsense"]);
    assert_eq!(garbled["diagnostics"][0]["code"], "remove-failed");
    assert!(one.exists() && two.exists());

    fs::remove_file(&one).unwrap();
    let report = run([token(&checks[0]), token(&checks[1])]);
    assert_eq!(report["ok"], false);
    let items = &report["data"]["items"];
    assert_eq!(items[0]["status"], "changed", "{report:#}");
    assert_eq!(items[1]["status"], "held", "{report:#}");
    let id = items[1]["id"].as_str().unwrap();
    let report = json(&sandbox, &["removed", "--restore", "none", id]);
    assert_eq!(report["ok"], false);
    assert_eq!(report["data"]["items"][0]["status"], "failed");
    assert_eq!(report["data"]["items"][1]["status"], "restored");
    assert!(two.join("b.mov").exists());
}

#[test]
fn a_restore_replaces_nothing_and_needs_the_original_folder() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let more = films.join("more");
    let inner = hold(&sandbox, &more);
    write(&more.join("mine"), "new");
    let item = restore(&sandbox, &inner);
    assert_eq!(item["status"], "failed", "{item:#}");
    assert!(error(&item).contains("not replaced"), "{item:#}");
    assert_eq!(fs::read_to_string(more.join("mine")).unwrap(), "new");
    // Not even an empty folder, which a plain rename replaces.
    fs::remove_file(more.join("mine")).unwrap();
    assert_eq!(restore(&sandbox, &inner)["status"], "failed");
    fs::remove_dir(&more).unwrap();

    // Its folder is held itself: that one goes back first.
    let outer = hold(&sandbox, &films);
    let item = restore(&sandbox, &inner);
    assert!(
        error(&item).contains(&format!("restore {outer}")),
        "{item:#}"
    );
    assert_eq!(restore(&sandbox, &outer)["status"], "restored");

    let away = sandbox.path("home/away");
    fs::rename(&films, &away).unwrap();
    let item = restore(&sandbox, &inner);
    assert!(error(&item).contains("is gone; create it"), "{item:#}");
    // A link in its place must not lead the item elsewhere.
    symlink(&away, &films).unwrap();
    assert_eq!(restore(&sandbox, &inner)["status"], "failed");
    assert!(!away.join("more").exists());
    fs::remove_file(&films).unwrap();
    assert_eq!(
        listed(&sandbox)["items"][0]["status"],
        "held",
        "the receipt stays"
    );
    fs::create_dir(&films).unwrap();
    assert_eq!(restore(&sandbox, &inner)["status"], "restored");
    assert!(more.join("b.mov").exists());
}

#[test]
fn a_purge_needs_consent_and_a_closed_item() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    // Package caches are read-only, and still have to go.
    let sealed = films.join("cache/pkg");
    write(&sealed.join("f"), "f");
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o555)).unwrap();
    let id = hold(&sandbox, &films);
    let output = tend(&sandbox, &["removed", "--purge", &id]);
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let object = folder(&sandbox, &id).join("object");
    {
        let _open = File::open(object.join("a.mov")).unwrap();
        let item = purge(&sandbox, &id);
        assert_eq!(item["status"], "failed", "{item:#}");
        assert!(error(&item).ends_with("is open"), "{item:#}");
    }
    assert_eq!(listed(&sandbox)["items"][0]["status"], "held");
    let report = json(&sandbox, &["removed", "--purge", &id, "--permanent"]);
    assert_eq!(report["data"]["items"][0]["status"], "purged", "{report:#}");
    assert!(report["data"]["free_before"].is_u64() && report["data"]["free_after"].is_u64());
    assert!(!folder(&sandbox, &id).exists() && !films.exists());
}

/// The state a purge leaves that was killed half way.
#[test]
fn an_interrupted_purge_shows_and_only_another_purge_goes_on() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let id = hold(&sandbox, &films);
    let folder = folder(&sandbox, &id);
    write(&folder.join("purging"), "");
    fs::remove_dir_all(folder.join("object/more")).unwrap();
    let item = listed(&sandbox)["items"][0].clone();
    assert_eq!(item["status"], "partial", "{item:#}");
    assert!(
        item["bytes_left"].as_u64() < item["bytes"].as_u64(),
        "{item:#}"
    );
    assert!(error(&restore(&sandbox, &id)).contains("already deleted"));
    let other = sandbox.path("home/other");
    write(&other, "o");
    hold(&sandbox, &other);
    let clean = tend(&sandbox, &["clean"]);
    assert!(clean.status.success(), "{}", describe(&clean));
    assert!(folder.join("object/a.mov").exists());
    assert_eq!(purge(&sandbox, &id)["status"], "purged");
    assert!(!folder.exists());
    assert_eq!(listed(&sandbox)["items"].as_array().unwrap().len(), 1);
}

#[test]
#[cfg(target_os = "macos")]
fn what_cannot_be_deleted_is_reported_and_kept() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let id = hold(&sandbox, &films);
    let stuck = folder(&sandbox, &id).join("object/more/b.mov");
    let flag = |flag: &str| {
        let status = std::process::Command::new("/usr/bin/chflags")
            .arg(flag)
            .arg(&stuck)
            .status();
        assert!(status.unwrap().success());
    };
    flag("uchg");
    let item = purge(&sandbox, &id);
    assert_eq!(item["status"], "partial", "{item:#}");
    assert!(error(&item).contains("b.mov"));
    assert_eq!(listed(&sandbox)["items"][0]["status"], "partial");
    flag("nouchg");
    assert_eq!(purge(&sandbox, &id)["status"], "purged");
}

/// A crash between the receipt and the move, or a hand in the hold.
#[test]
fn an_item_that_does_not_match_its_receipt_needs_a_look() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let id = hold(&sandbox, &films);
    let folder = folder(&sandbox, &id);
    fs::rename(folder.join("object"), &films).unwrap();
    let item = listed(&sandbox)["items"][0].clone();
    assert_eq!(item["status"], "needs_inspection", "{item:#}");
    assert_eq!(item["bytes_left"], 0);
    write(&folder.join("object/x"), "another");
    for refused in [restore(&sandbox, &id), purge(&sandbox, &id)] {
        assert_eq!(refused["status"], "failed");
        assert!(
            error(&refused).contains("not what was removed"),
            "{refused:#}"
        );
    }
    write(&folder.join("receipt.json"), "{");
    assert_eq!(listed(&sandbox)["items"][0]["path"], "");
    assert_eq!(purge(&sandbox, &id)["status"], "failed");
    assert!(folder.join("object/x").exists() && films.join("a.mov").exists());
}

#[test]
fn a_running_cleanup_is_waited_for_and_then_named() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let checked = check(&sandbox, &films);
    fs::create_dir_all(sandbox.path("state/tend/clean")).unwrap();
    let lock = File::create(sandbox.path("state/tend/clean/lock")).unwrap();
    lock.lock().unwrap();
    let args = [
        "remove",
        text(&films),
        "--accept",
        "--json",
        "--token",
        token(&checked),
    ];
    let output = tend(&sandbox, &args);
    assert_eq!(output.status.code(), Some(75), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["diagnostics"][0]["code"], "busy");
    assert!(films.exists());
    let waiting = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        drop(lock);
    });
    assert_eq!(act(&sandbox, &films, &checked)["status"], "held");
    waiting.join().unwrap();
}

/// Neither a cleanup rule over the hold's own volume, nor a measurement, nor a backup sees it.
#[test]
fn everything_else_passes_the_hold_over() {
    let sandbox = sandbox();
    let state = sandbox.path("state");
    let project = sandbox.path("home/project");
    cargo_project(&project, true);
    backdate(&project);
    sandbox.config(&set(
        &sandbox,
        &format!(
            "load(\"std.star\", \"std_artifacts\")\n\
             rule(name = \"a\", mode = \"delete\", scan = artifacts(roots = [\"{0}\"], table = std_artifacts))\n\
             usage(roots = [\"~\", \"{0}\"])\n",
            state.display()
        ),
    ));
    fs::write(project.join("big"), vec![1; 8 << 20]).unwrap();
    let id = hold(&sandbox, &project);
    let output = tend(&sandbox, &["usage", "--measure"]);
    assert!(output.status.success(), "{}", describe(&output));
    let usage = json(&sandbox, &["usage"]);
    let measured = usage["data"]["measured"]["bytes"].as_u64().unwrap();
    assert!(measured < 8 << 20, "{usage:#}");
    let clean = json(&sandbox, &["clean"]);
    assert_eq!(clean["data"]["findings"], json!([]), "{clean:#}");
    let object = folder(&sandbox, &id).join("object");
    assert!(object.join("target/debug/app").exists());
}
