//! Git work that would go with a folder.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{act, back_up, check, codes, contents, fact, sandbox};
use crate::fixture::{Sandbox, git, write};

/// A backed-up repository with one commit, pushed to a remote outside the backup set.
fn repository(sandbox: &Sandbox) -> PathBuf {
    let app = sandbox.path("home/code/app");
    write(&app.join("a.txt"), "a\n");
    write(&app.join("b.txt"), "b\n");
    let remote = sandbox.path("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(&app, &["init", "-q"]);
    git(&app, &["add", "-A"]);
    git(&app, &["commit", "-qm", "first"]);
    git(&app, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&app, &["push", "-q", "origin", "main"]);
    git(&app, &["fetch", "-q"]);
    app
}

/// The check after a backup, so only git's warnings are left.
fn checked(sandbox: &Sandbox, path: &Path) -> Value {
    back_up(sandbox);
    check(sandbox, path)
}

#[test]
fn work_that_is_nowhere_else_is_counted_and_named() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    let pushed = checked(&sandbox, &app);
    assert_eq!(pushed["verdict"], "clear", "{pushed:#}");

    write(&app.join("a.txt"), "stashed\n");
    git(&app, &["stash", "-q"]);
    write(&app.join("a.txt"), "stashed again\n");
    git(&app, &["stash", "-q"]);
    // On a branch that is not checked out, and on none.
    git(&app, &["checkout", "-qb", "idea"]);
    for n in 0..6 {
        git(
            &app,
            &["commit", "-q", "--allow-empty", "-m", &format!("idea {n}")],
        );
    }
    git(&app, &["checkout", "-q", "--detach", "main"]);
    git(&app, &["commit", "-q", "--allow-empty", "-m", "loose"]);
    write(&app.join("a.txt"), "changed\n");
    fs::remove_file(app.join("b.txt")).unwrap();
    write(&app.join("new/n.txt"), "n");
    let check = checked(&sandbox, &app);
    assert_eq!(check["verdict"], "confirm");
    let expected = ["uncommitted", "untracked", "unpushed", "stashed"];
    assert_eq!(codes(&check, "warn"), expected, "{check:#}");
    assert_eq!(
        fact(&check, "uncommitted"),
        "~/code/app has 2 uncommitted changes: a.txt, b.txt"
    );
    assert_eq!(
        fact(&check, "untracked"),
        "~/code/app has 1 untracked file: new/n.txt"
    );
    assert_eq!(fact(&check, "stashed").matches("WIP on main").count(), 2);
    let unpushed = fact(&check, "unpushed");
    assert!(
        unpushed.contains("has 7 commits on no remote branch"),
        "{unpushed}"
    );
    assert!(
        unpushed.matches("idea ").count() == 5 && unpushed.ends_with(", ..."),
        "{unpushed}"
    );

    // Below the work tree only its own files go; the commits stay.
    let new = super::check(&sandbox, &app.join("new"));
    assert_eq!(codes(&new, "warn"), ["untracked"], "{new:#}");
    let kept = super::check(&sandbox, &app.join(".git"));
    let expected = ["inside-git", "unpushed", "stashed"];
    assert_eq!(codes(&kept, "warn"), expected, "{kept:#}");
}

/// Repositories deeper down, bare ones and ones without any commit are looked at too.
#[test]
fn every_repository_inside_is_looked_at() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    let all = sandbox.path("home/code/all");
    fs::create_dir(&all).unwrap();
    fs::rename(&app, all.join("app")).unwrap();
    let nested = all.join("app/vendor/lib");
    write(&nested.join("l.c"), "l");
    git(&nested, &["init", "-q"]);
    let bare = all.join("bare.git");
    fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    git(
        &all.join("app"),
        &["push", "-q", bare.to_str().unwrap(), "main"],
    );
    let check = checked(&sandbox, &all);
    assert_eq!(codes(&check, "warn").len(), 2, "{check:#}");
    assert_eq!(
        fact(&check, "untracked"),
        "~/code/all/app/vendor/lib has 1 untracked file: l.c"
    );
    assert!(fact(&check, "unpushed").starts_with("~/code/all/bare.git has 1 commit on no"));
}

#[test]
fn a_linked_worktree_may_go_but_not_the_repository_others_need() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    let linked = sandbox.path("home/code/linked");
    git(
        &app,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    git(
        &linked,
        &["commit", "-q", "--allow-empty", "-m", "on no branch"],
    );
    let main = checked(&sandbox, &app);
    assert_eq!(main["verdict"], "refused", "{main:#}");
    assert_eq!(codes(&main, "refuse"), ["worktrees"]);
    assert_eq!(main["bytes"], 0, "{main:#}");
    assert!(fact(&main, "worktrees").contains("code/linked"));
    let worktree = check(&sandbox, &linked);
    assert_eq!(
        codes(&worktree, "warn"),
        ["linked-worktree", "unpushed"],
        "{worktree:#}"
    );
    assert!(fact(&worktree, "unpushed").contains("has 1 commit on no branch"));

    // Together they may go.
    let both = sandbox.path("home/code/both");
    fs::create_dir(&both).unwrap();
    for name in ["app", "linked"] {
        fs::rename(sandbox.path("home/code").join(name), both.join(name)).unwrap();
    }
    git(&both.join("app"), &["worktree", "repair", "../linked"]);
    let both = checked(&sandbox, &both);
    assert_eq!(codes(&both, "refuse"), [""; 0], "{both:#}");
    assert_eq!(codes(&both, "warn"), ["unpushed"], "{both:#}");

    // A worktree on a disk that is away is not gone.
    let app = sandbox.path("home/code/both/app");
    let linked = sandbox.path("home/code/both/linked");
    git(&app, &["worktree", "lock", linked.to_str().unwrap()]);
    fs::rename(&linked, sandbox.path("away")).unwrap();
    assert_eq!(codes(&check(&sandbox, &app), "refuse"), ["worktrees"]);
    git(&app, &["worktree", "unlock", linked.to_str().unwrap()]);
    assert_eq!(codes(&check(&sandbox, &app), "refuse"), [""; 0]);
}

/// A folder may come from anywhere: looking at it must run nothing its repository names, and leave
/// the repository as it was. A file only the filter could judge is not called changed or unchanged.
#[test]
fn a_repository_can_neither_run_programs_nor_be_written_to() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    write(&app.join(".gitattributes"), "a.txt filter=evil\n");
    git(&app, &["add", "-A"]);
    git(&app, &["commit", "-qm", "attributes"]);
    git(&app, &["push", "-q", "origin", "main"]);
    let ran = sandbox.path("ran");
    let program = sandbox.path("evil.sh");
    write(
        &program,
        &format!("#!/bin/sh\necho \"$0 $*\" >> '{}'\ncat\n", ran.display()),
    );
    fs::set_permissions(
        &program,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let program = program.to_str().unwrap();
    let hooks = app.join(".git/hooks");
    for hook in ["post-index-change", "reference-transaction"] {
        fs::create_dir_all(&hooks).unwrap();
        fs::copy(program, hooks.join(hook)).unwrap();
    }
    for key in [
        "filter.evil.clean",
        "filter.evil.smudge",
        "filter.evil.process",
        "filter.a=b.clean",
        "core.fsmonitor",
        "diff.external",
        "diff.evil.textconv",
        "gpg.program",
        "core.pager",
        "core.sshCommand",
    ] {
        git(&app, &["config", key, program]);
    }
    git(&app, &["config", "filter.evil.required", "true"]);
    git(&app, &["config", "log.showSignature", "true"]);
    // Same length and an old index: git has to read the file, through the filter.
    fs::write(app.join("a.txt"), "z\n").unwrap();
    fs::write(app.join("b.txt"), "z\n").unwrap();
    let before = contents(&app);
    back_up(&sandbox);
    let _ = fs::remove_file(&ran);
    let check = check(&sandbox, &app);
    assert!(!ran.exists(), "{}", fs::read_to_string(&ran).unwrap());
    assert_eq!(
        codes(&check, "warn"),
        ["uncommitted", "check-incomplete"],
        "{check:#}"
    );
    assert_eq!(
        fact(&check, "uncommitted"),
        "~/code/app has 1 uncommitted change: b.txt"
    );
    assert!(
        fact(&check, "check-incomplete").ends_with("does not run: a.txt"),
        "{check:#}"
    );
    let item = act(&sandbox, &app, &check);
    assert_eq!(item["status"], "held", "{item:#}");
    assert!(!ran.exists(), "{}", fs::read_to_string(&ran).unwrap());
    let id = item["id"].as_str().unwrap();
    assert_eq!(
        contents(&sandbox.path("state/tend/removed").join(id).join("object")),
        before
    );
}

#[test]
fn what_git_cannot_tell_is_said() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    git(&app, &["update-index", "--assume-unchanged", "a.txt"]);
    write(&app.join("a.txt"), "hidden change\n");
    let hidden = checked(&sandbox, &app);
    assert_eq!(codes(&hidden, "warn"), ["hidden-changes"], "{hidden:#}");
    git(&app, &["update-index", "--no-assume-unchanged", "a.txt"]);
    git(&app, &["checkout", "-q", "a.txt"]);

    write(&app.join(".git/HEAD"), "nonsense");
    let broken = checked(&sandbox, &app);
    assert!(
        codes(&broken, "warn").contains(&"check-incomplete"),
        "{broken:#}"
    );
    assert!(
        broken.to_string().contains("only in ~/code/app"),
        "{broken:#}"
    );
}

/// Another worktree needs the repository whatever else git can still tell about it.
#[test]
fn a_damaged_repository_still_says_which_worktrees_need_it() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    let linked = sandbox.path("home/code/linked");
    git(
        &app,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    let index = app.join(".git/index");
    let intact = fs::read(&index).unwrap();
    write(&index, "not an index");
    let corrupt = check(&sandbox, &app);
    assert_eq!(codes(&corrupt, "refuse"), ["worktrees"], "{corrupt:#}");
    assert!(
        codes(&corrupt, "warn").contains(&"check-incomplete"),
        "{corrupt:#}"
    );

    // Where the other worktree lies cannot be told.
    fs::write(&index, intact).unwrap();
    let registration = app.join(".git/worktrees/linked/gitdir");
    let mode = |mode| {
        fs::set_permissions(
            &registration,
            std::os::unix::fs::PermissionsExt::from_mode(mode),
        )
        .unwrap();
    };
    mode(0o000);
    let unreadable = check(&sandbox, &app);
    assert_eq!(
        codes(&unreadable, "refuse"),
        ["worktrees"],
        "{unreadable:#}"
    );
    mode(0o644);
    write(&registration, "\n");
    let empty = check(&sandbox, &app);
    assert_eq!(codes(&empty, "refuse"), ["worktrees"], "{empty:#}");
}

/// `git submodule deinit` empties the folder and keeps the repository, with all work in it.
#[test]
fn the_repository_of_a_deinitialized_submodule_is_looked_at() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    let origin = |name: &str| {
        let lib = sandbox.path(name);
        write(&lib.join("l.c"), "l\n");
        git(&lib, &["init", "-q"]);
        git(&lib, &["add", "-A"]);
        git(&lib, &["commit", "-qm", name]);
        lib
    };
    let add = |dir: &Path, name: &str| {
        let lib = origin(name);
        let allow = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
        ];
        git(dir, &[&allow[..], &[lib.to_str().unwrap(), name]].concat());
        git(dir, &["commit", "-qm", "submodule"]);
    };
    add(&app, "outer");
    add(&app.join("outer"), "inner");
    let inner = app.join("outer/inner");
    git(
        &inner,
        &["commit", "-q", "--allow-empty", "-m", "only here"],
    );
    write(&inner.join("l.c"), "stashed\n");
    git(&inner, &["stash", "push", "-qm", "kept"]);
    git(&app, &["add", "outer"]);
    git(&app, &["commit", "-qm", "bump"]);
    git(&app, &["push", "-q", "origin", "main"]);

    let told_once = || {
        let checked = check(&sandbox, &app);
        let facts = checked["facts"].to_string();
        assert_eq!(facts.matches(" only here").count(), 1, "{checked:#}");
        assert_eq!(facts.matches("On main: kept").count(), 1, "{checked:#}");
        assert!(!facts.contains("check-incomplete"), "{checked:#}");
    };
    told_once();
    // Its repository still names the folder as its work tree.
    fs::rename(app.join("outer"), sandbox.path("home/away")).unwrap();
    told_once();
    fs::rename(sandbox.path("home/away"), app.join("outer")).unwrap();
    git(&app, &["submodule", "deinit", "-q", "-f", "outer"]);
    told_once();
}

/// A linked worktree stops working without any part of its repository, bare or not, and removing
/// only a part is no way around that.
#[test]
fn no_part_of_a_repository_others_need_may_go() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    let alone = check(&sandbox, &app.join(".git/objects"));
    assert_eq!(alone["verdict"], "confirm", "{alone:#}");
    assert!(codes(&alone, "warn").contains(&"inside-git"), "{alone:#}");

    let bare = sandbox.path("home/code/bare");
    let (app_text, bare_text) = (app.to_str().unwrap(), bare.to_str().unwrap());
    git(&app, &["clone", "-q", "--bare", app_text, bare_text]);
    let part = check(&sandbox, &bare.join("objects"));
    assert!(codes(&part, "warn").contains(&"inside-git"), "{part:#}");
    for (repository, worktrees) in [(&app, ["../one", "../two"]), (&bare, ["main", "idea"])] {
        for worktree in worktrees {
            git(repository, &["worktree", "add", "-q", "--detach", worktree]);
        }
    }
    let inside = [
        app.join(".git/objects"),
        app.join(".git/worktrees/one"),
        app.join(".git/HEAD"),
        bare.join("objects"),
        bare.join("refs/heads"),
    ];
    for path in &inside {
        let refused = check(&sandbox, path);
        assert_eq!(codes(&refused, "refuse"), ["worktrees"], "{refused:#}");
        assert_eq!(refused["token"], Value::Null);
    }
    // A worktree in the folder of its repository is no part of it.
    for path in [bare.join("main"), bare.join("main/a.txt")] {
        let free = check(&sandbox, &path);
        assert_eq!(codes(&free, "refuse"), [""; 0], "{free:#}");
        assert!(!codes(&free, "warn").contains(&"inside-git"), "{free:#}");
    }
}

/// Two checks of one repository that could not finish are two warnings, both accepted.
#[test]
fn two_unfinished_checks_of_one_repository_can_be_accepted() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    write(&app.join(".gitattributes"), "*.txt filter=own\n");
    git(&app, &["config", "filter.own.clean", "cat"]);
    write(&app.join("a.txt"), "z\n");
    write(&app.join("b.txt"), "z\n");
    let one = check(&sandbox, &app);
    // A branch whose commit is gone ends the look at the commits.
    write(&app.join(".git/refs/heads/gone"), &"1".repeat(40));
    let two = check(&sandbox, &app);
    let unfinished = |check: &Value| {
        let codes = codes(check, "warn");
        codes.iter().filter(|c| **c == "check-incomplete").count()
    };
    assert_eq!((unfinished(&one), unfinished(&two)), (1, 2), "{two:#}");
    let args = ["remove", app.to_str().unwrap(), "--accept", "--token"];
    let report = super::json(&sandbox, &[&args[..], &[super::token(&one)]].concat());
    let item = &report["data"]["items"][0];
    assert_eq!(item["status"], "changed", "the second is new: {item:#}");
    let item = act(&sandbox, &app, &two);
    assert_eq!(item["status"], "held", "{item:#}");
}

/// What a repository keeps is no tool's output, whatever file lies beside it.
#[test]
fn a_signed_build_folder_that_is_a_repository_is_not_build_output() {
    let sandbox = sandbox();
    let code = sandbox.path("home/code/app");
    crate::fixture::cargo_project(&code, true);
    write(&code.join(".resticignore"), "target/\n");
    let target = code.join("target");
    assert_eq!(check(&sandbox, &target)["verdict"], "clear");
    let app = repository(&sandbox);
    fs::rename(app.join(".git"), target.join(".git")).unwrap();
    git(&target, &["add", "-A"]);
    git(&target, &["commit", "-qm", "kept"]);
    git(&target, &["push", "-q", "origin", "main"]);
    for path in [&target, &code] {
        let check = check(&sandbox, path);
        assert!(codes(&check, "warn").contains(&"not-selected"), "{check:#}");
        assert!(
            !codes(&check, "info").contains(&"build-output"),
            "{check:#}"
        );
    }
}

#[test]
fn checkpoint_refs_are_not_unpushed_branches_but_removal_still_warns() {
    let sandbox = sandbox();
    let app = repository(&sandbox);
    git(&app, &["commit", "-q", "--allow-empty", "-m", "checkpoint"]);
    git(&app, &["update-ref", "refs/checkpoints/one", "HEAD"]);
    git(&app, &["update-ref", "refs/checkpoints/two", "HEAD"]);
    git(&app, &["reset", "--hard", "-q", "origin/main"]);
    let report = sandbox.tend_json(&["projects", "--json"]);
    let row = &report["data"]["projects"][0];
    assert_eq!(row["unpushed"], 0, "{report}");
    assert_eq!(
        row["other_refs"],
        serde_json::json!({"count":1,"namespaces":["refs/checkpoints"]})
    );
    let check = checked(&sandbox, &app);
    assert_eq!(codes(&check, "warn"), ["other-refs"], "{check}");
    assert!(
        fact(&check, "other-refs")
            .contains("1 commit reachable only from other refs (refs/checkpoints)")
    );
}
