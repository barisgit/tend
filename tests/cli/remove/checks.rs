//! What a dry run refuses, warns about and lets through, git aside.

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use super::{act, back_up, check, codes, fact, films, json, sandbox, set, tend, text, token};
use crate::fixture::{Sandbox, cargo_project, describe, write};

fn assert_refused(sandbox: &Sandbox, path: &Path, code: &str) -> Value {
    let check = check(sandbox, path);
    assert_eq!(check["verdict"], "refused", "{check:#}");
    assert_eq!(codes(&check, "refuse"), [code], "{check:#}");
    assert_eq!(check["token"], Value::Null);
    assert_eq!(check["bytes"], 0);
    check
}

#[test]
fn what_tend_and_its_backups_need_is_refused() {
    let sandbox = sandbox();
    let repo = sandbox.path("home/backups/repo");
    let work = sandbox.path("home/code/work");
    write(&work.join("x"), "x");
    sandbox.config(&format!(
        "backup_set(name = \"code\", roots = [\"{}\"], to = [dest])\n\
         local = destination(name = \"local\", repo = \"{}\", password = password_file(\"{}\"))\n",
        work.display(),
        repo.display(),
        sandbox.path("password").display()
    ));
    write(&repo.join("data/ab/pack"), "p");
    write(&sandbox.path("home/backups/note"), "n");
    // The state directory lies in home for this test, as it does in real use.
    write(&sandbox.path("home/state/tend/sets/x.json"), "{}");
    write(&sandbox.path("home/state/tend/removed/old/object"), "held");
    let refused = |path: &Path, says: &str| {
        let args = ["remove", text(path), "--dry-run", "--json"];
        let mut command = sandbox.command(&args);
        command.env("HOME", sandbox.path("home"));
        command.env("XDG_STATE_HOME", sandbox.path("home/state"));
        let output = command.output().unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let item = &report["data"]["items"][0];
        assert_eq!(codes(item, "refuse"), ["protected"], "{item:#}");
        assert!(fact(item, "protected").starts_with(says), "{item:#}");
    };
    refused(Path::new("/"), "");
    refused(&sandbox.path(""), "holds ");
    refused(&sandbox.path("home"), "is your home folder");
    refused(&sandbox.path("home/code"), "holds ~/code/work, a root");
    refused(&work, "is ~/code/work, a root");
    refused(&sandbox.path("home/backups"), "holds ~/backups/repo");
    refused(&repo, "is ~/backups/repo");
    refused(&repo.join("data/ab"), "lies in ~/backups/repo");
    refused(&sandbox.path("home/state"), "holds ");
    refused(&sandbox.path("home/state/tend/sets"), "lies in ");
    refused(&sandbox.path("home/state/tend/removed/old"), "lies in ");
    refused(&sandbox.path("config.star"), "is ");
    refused(&sandbox.path("password"), "is ");
    refused(Path::new(env!("CARGO_BIN_EXE_tend")), "is ");
}

/// macOS shows `/Users` and `/System/Volumes/Data/Users`, and one name in any letter case.
#[test]
#[cfg(target_os = "macos")]
fn another_spelling_of_a_protected_folder_is_still_refused() {
    let sandbox = sandbox();
    let root = sandbox.path("home/code");
    let data = Path::new("/System/Volumes/Data").join(root.strip_prefix("/").unwrap());
    assert_refused(&sandbox, &data, "protected");
    assert_refused(&sandbox, &sandbox.path("home/CODE"), "protected");
    assert_refused(&sandbox, &sandbox.path("HOME"), "protected");
    // `/tmp` is a link macOS made itself, and how tend shows the folder.
    let films = films(&sandbox);
    let short = Path::new("/").join(films.strip_prefix("/private").unwrap());
    let check = check(&sandbox, &short);
    assert_eq!(check["path"], text(&films), "{check:#}");
    assert_eq!(check["verdict"], "confirm");
}

#[test]
#[cfg(target_os = "macos")]
fn what_macos_guards_is_refused_wherever_it_is() {
    let sandbox = sandbox();
    let home = sandbox.path("home");
    write(&home.join("Documents/letter"), "l");
    write(&home.join("Library/Mail/m"), "m");
    write(&home.join("pictures/Old.photoslibrary/db"), "d");
    // macOS itself opens a new photo library for a moment, which refuses it as in use.
    sandbox.fake_tool("lsof", "printf 'p1\\nfcwd\\nn/\\n'");
    assert_refused(&sandbox, &home.join("Documents"), "private");
    assert_refused(&sandbox, &home.join("Documents/letter"), "private");
    assert_refused(&sandbox, &home.join("Library"), "private");
    let pictures = assert_refused(&sandbox, &home.join("pictures"), "private");
    assert!(fact(&pictures, "private").contains("Old.photoslibrary"));
}

#[test]
fn a_path_that_is_not_the_users_to_move_is_refused() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    assert_refused(&sandbox, &sandbox.path("home/nothing"), "missing");
    write(&sandbox.path("elsewhere/x"), "x");
    assert_refused(&sandbox, &sandbox.path("elsewhere"), "outside");
    assert_refused(&sandbox, Path::new("/usr/bin"), "outside");

    symlink(&films, sandbox.path("home/link")).unwrap();
    let through = assert_refused(&sandbox, &sandbox.path("home/link/more"), "link-in-path");
    assert!(fact(&through, "link-in-path").ends_with("home/link"));
    let back = sandbox.path("home/link/../films");
    assert_refused(&sandbox, &back, "link-in-path");

    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(&films, 0o555);
    assert_refused(&sandbox, &films.join("more"), "permission");
    assert_refused(&sandbox, &films, "permission");
    mode(&films, 0o755);
    // What tend cannot see may be a mount or a private folder.
    mode(&films.join("more"), 0o000);
    let unseen = assert_refused(&sandbox, &films, "unreadable");
    assert!(fact(&unseen, "unreadable").contains("films/more"));
    mode(&films.join("more"), 0o755);

    write(&films.join("old.tend"), "just notes");
    assert_eq!(check(&sandbox, &films)["verdict"], "confirm");
    let marker = r#"{"version":1,"machine":"test","set":"code","project":"demo","origin":"o",
        "head":"h","archived_at":"2026-01-01T00:00:00Z","bytes":1,"logical":1,"digest":"d",
        "discarded":[],"snapshots":{}}"#;
    write(&films.join("demo.tend"), marker);
    assert_refused(&sandbox, &films, "archive");
    assert_refused(&sandbox, &films.join("demo.tend"), "archive");
}

/// A usage root is the user's to clean up too, though it is not in home.
#[test]
fn a_usage_root_outside_home_may_be_cleaned_up() {
    let sandbox = sandbox();
    let scratch = sandbox.path("scratch");
    write(&scratch.join("x/y"), "y");
    sandbox.config(&set(
        &sandbox,
        &format!("usage(roots = [\"{}\"])\n", scratch.display()),
    ));
    assert_eq!(check(&sandbox, &scratch.join("x"))["verdict"], "confirm");
}

#[test]
fn what_a_process_uses_is_refused_and_so_is_not_knowing() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let odd = sandbox.path("home/\u{10d}ep \\ x");
    write(&odd.join("f"), "f");
    {
        let _open = (
            File::open(films.join("more/b.mov")).unwrap(),
            File::open(odd.join("f")).unwrap(),
        );
        let open = assert_refused(&sandbox, &films, "open");
        assert!(fact(&open, "open").contains("more/b.mov"), "{open:#}");
        assert_refused(&sandbox, &odd, "open");
    }
    assert_eq!(check(&sandbox, &films)["verdict"], "confirm");
    let mut inside = sandbox.command(&["remove", text(&films), "--dry-run"]);
    inside
        .env("HOME", sandbox.path("home"))
        .current_dir(films.join("more"));
    let output = inside.output().unwrap();
    assert!(
        describe(&output).contains("refused"),
        "{}",
        describe(&output)
    );

    sandbox.fake_tool("lsof", "exit 1");
    assert_refused(&sandbox, &films, "open");
}

#[test]
fn files_no_set_selects_need_consent() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let outside = check(&sandbox, &films);
    assert_eq!(outside["verdict"], "confirm");
    assert_eq!(codes(&outside, "warn"), ["not-selected"]);
    assert!(
        fact(&outside, "not-selected").contains("2 files"),
        "{outside:#}"
    );

    let app = sandbox.path("home/code/app");
    write(&app.join(".resticignore"), "*.log\ncache/\n");
    write(&app.join("a.txt"), "a");
    write(&app.join("a.log"), "a");
    write(&app.join("cache/one"), "1");
    write(&app.join("cache/two"), "2");
    back_up(&sandbox);
    let partly = check(&sandbox, &app);
    assert_eq!(codes(&partly, "warn"), ["not-selected"], "{partly:#}");
    let says = fact(&partly, "not-selected");
    assert!(
        says.starts_with("backup set code leaves out 3 files"),
        "{says}"
    );
    assert_eq!(
        codes(&check(&sandbox, &app.join("a.log")), "warn"),
        ["not-selected"]
    );
    assert_eq!(
        codes(&check(&sandbox, &app.join("cache")), "warn"),
        ["not-selected"]
    );
    // The pattern `cache/` names no file, so a file with that name is selected.
    let kept = check(&sandbox, &app.join("a.txt"));
    assert_eq!(kept["verdict"], "clear", "{kept:#}");
    assert_eq!(codes(&kept, "info"), ["selected", "last-backup"]);
}

/// The last *complete* backup of every destination counts, whatever later attempts wrote, and a
/// moved file is as new as its move.
#[test]
fn what_is_newer_than_a_complete_backup_needs_consent() {
    let sandbox = sandbox();
    let app = sandbox.path("home/code/app");
    write(&app.join("a.txt"), "a");
    write(&app.join("sub/b.txt"), "b");
    let never = check(&sandbox, &app);
    assert_eq!(codes(&never, "warn"), ["changed"], "{never:#}");
    assert!(fact(&never, "changed").contains("no complete backup to dest"));

    back_up(&sandbox);
    assert_eq!(check(&sandbox, &app)["verdict"], "clear");

    // Its modification time says nothing: archives and copies set it back.
    write(&app.join("sub/b.txt"), "changed");
    let old = SystemTime::now() - Duration::from_hours(1000);
    File::options()
        .write(true)
        .open(app.join("sub/b.txt"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let changed = check(&sandbox, &app);
    assert_eq!(codes(&changed, "warn"), ["changed"], "{changed:#}");
    assert!(
        fact(&changed, "changed").starts_with("1 file ("),
        "{changed:#}"
    );

    write(&sandbox.path("home/old/one"), "1");
    write(&sandbox.path("home/old/two"), "2");
    back_up(&sandbox);
    fs::rename(sandbox.path("home/old"), app.join("moved")).unwrap();
    let moved = check(&sandbox, &app);
    assert!(
        fact(&moved, "changed").starts_with("2 files ("),
        "{moved:#}"
    );
    let within = check(&sandbox, &app.join("moved/one"));
    assert_eq!(codes(&within, "warn"), ["changed"], "{within:#}");
}

/// A file the last complete backup left out is in no snapshot, though the set selects it now and
/// it is older than that backup. Without that backup's own selection nothing can be told.
#[test]
fn what_the_last_backup_left_out_needs_consent() {
    let sandbox = sandbox();
    let app = sandbox.path("home/code/app");
    write(&app.join("a.txt"), "a");
    write(&app.join("films/b.mov"), "b");
    write(&app.join(".resticignore"), "films/\n");
    back_up(&sandbox);
    write(&app.join(".resticignore"), "");
    for path in ["films", "films/b.mov"] {
        let film = check(&sandbox, &app.join(path));
        assert_eq!(codes(&film, "warn"), ["left-out"], "{film:#}");
        assert!(fact(&film, "left-out").contains("1 file ("), "{film:#}");
    }
    assert_eq!(check(&sandbox, &app.join("a.txt"))["verdict"], "clear");

    fs::remove_file(sandbox.path("state/tend/dests/dest/sets/code.selection")).unwrap();
    let unknown = check(&sandbox, &app.join("a.txt"));
    assert_eq!(codes(&unknown, "warn"), ["check-incomplete"], "{unknown:#}");
}

/// A second destination without a complete backup is named, though the first has one.
#[test]
fn every_destination_of_the_set_counts() {
    let sandbox = sandbox();
    let app = sandbox.path("home/code/app");
    write(&app.join("a.txt"), "a");
    back_up(&sandbox);
    let root = sandbox.path("home/code");
    sandbox.config(&format!(
        "away = destination(name = \"away\", repo = \"{}\", password = password_file(\"{}\"))\n\
         backup_set(name = \"code\", roots = [\"{}\"], to = [dest, away])\n",
        sandbox.path("away").display(),
        sandbox.path("password").display(),
        root.display()
    ));
    let check = check(&sandbox, &app);
    assert_eq!(codes(&check, "warn"), ["changed"], "{check:#}");
    assert!(fact(&check, "changed").ends_with("to away"), "{check:#}");
    assert!(fact(&check, "last-backup").contains("to dest"), "{check:#}");
}

/// The signature its tool wrote is enough, for the path itself and for what a project holds; a
/// name is not.
#[test]
fn build_output_is_clear_only_with_its_signature() {
    let sandbox = sandbox();
    let code = sandbox.path("home/code");
    for (name, signed) in [("signed", true), ("bare", false)] {
        cargo_project(&code.join(name), signed);
        write(&code.join(name).join(".resticignore"), "target/\n");
    }
    back_up(&sandbox);
    let target = check(&sandbox, &code.join("signed/target"));
    assert_eq!(target["verdict"], "clear", "{target:#}");
    assert_eq!(codes(&target, "info"), ["build-output"]);
    let project = check(&sandbox, &code.join("signed"));
    assert_eq!(project["verdict"], "clear", "{project:#}");
    assert_eq!(
        codes(&project, "info"),
        ["selected", "build-output", "last-backup"]
    );
    for path in ["bare", "bare/target"] {
        let bare = check(&sandbox, &code.join(path));
        assert_eq!(codes(&bare, "warn"), ["not-selected"], "{bare:#}");
    }
}

/// Links are removed themselves, sockets and dangling links are no obstacle, and hard links count
/// once.
#[test]
fn odd_files_are_moved_as_they_are() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    fs::write(films.join("big"), vec![1; 1 << 20]).unwrap();
    fs::hard_link(films.join("big"), films.join("same")).unwrap();
    symlink("/nowhere", films.join("dangling")).unwrap();
    drop(UnixListener::bind(films.join("s")).unwrap());
    let link = sandbox.path("home/link");
    symlink(&films, &link).unwrap();
    let whole = check(&sandbox, &films);
    let bytes = whole["bytes"].as_u64().unwrap();
    assert!((1 << 20..3 << 19).contains(&bytes), "{bytes}");
    let item = act(&sandbox, &link, &check(&sandbox, &link));
    assert_eq!(item["status"], "held", "{item:#}");
    assert!(link.symlink_metadata().is_err() && films.join("a.mov").exists());
    let item = act(&sandbox, &films, &whole);
    assert_eq!(item["status"], "held", "{item:#}");
}

/// The answers keep the order of the arguments, whatever each one is.
#[test]
fn a_dry_run_answers_for_every_path_and_changes_nothing() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let before = super::contents(&sandbox.path("home"));
    let gone = sandbox.path("home/gone");
    let report = json(
        &sandbox,
        &["remove", text(&gone), text(&films), "--dry-run"],
    );
    let items = report["data"]["items"].as_array().unwrap();
    assert_eq!(items[0]["path"], text(&gone));
    assert_eq!(items[0]["verdict"], "refused");
    assert_eq!(items[1]["path"], text(&films));
    assert_ne!(token(&items[1]), "");
    let shown = tend(&sandbox, &["remove", text(&films), "--dry-run"]);
    let shown = String::from_utf8(shown.stdout).unwrap();
    assert!(shown.contains("needs --accept"), "{shown}");
    assert!(
        shown.contains(&format!(
            "tend remove '{}' --accept --token ",
            films.display()
        )),
        "{shown}"
    );
    assert_eq!(super::contents(&sandbox.path("home")), before);
    assert!(!sandbox.path("state/tend/removed").exists());
}

/// A path tend is told may lead over links; without them it finds nothing.
#[test]
fn a_link_on_the_way_to_what_tend_needs_is_refused() {
    let sandbox = sandbox();
    let (links, real) = (sandbox.path("home/links"), sandbox.path("home/real"));
    for name in ["state", "conf", "repos", "secrets", "work"] {
        fs::create_dir_all(real.join(name)).unwrap();
        fs::create_dir_all(&links).unwrap();
        symlink(Path::new("../real").join(name), links.join(name)).unwrap();
    }
    fs::create_dir(real.join("repos/r")).unwrap();
    write(&real.join("secrets/p"), "p");
    let binary = sandbox.path("home/.local/bin/tend");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    symlink(env!("CARGO_BIN_EXE_tend"), &binary).unwrap();
    let config = format!(
        "machine = \"test\"\n\
         d = destination(name = \"d\", repo = \"{0}/repos/r\", password = password_file(\"{0}/secrets/p\"))\n\
         backup_set(name = \"work\", roots = [\"{0}/work\"], to = [d])\n",
        links.display()
    );
    write(&real.join("conf/config.star"), &config);
    let mut paths = vec![links.clone(), binary];
    paths.extend(["state", "conf", "repos", "secrets", "work"].map(|name| links.join(name)));
    let output = Command::new(env!("CARGO_BIN_EXE_tend"))
        .arg("--config")
        .arg(links.join("conf/config.star"))
        .args(["remove", "--dry-run", "--json"])
        .args(&paths)
        .env("HOME", sandbox.path("home"))
        .env("XDG_STATE_HOME", links.join("state"))
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    for (path, item) in paths
        .iter()
        .zip(report["data"]["items"].as_array().unwrap())
    {
        let shown = path.display();
        assert_eq!(codes(item, "refuse"), ["protected"], "{shown}: {item:#}");
    }
}

/// `venv/pyvenv.cfg` proves nothing when anything of that name does.
#[test]
fn an_empty_or_odd_signature_proves_no_build_output() {
    let sandbox = sandbox();
    let code = sandbox.path("home/code");
    write(&code.join("empty/venv/pyvenv.cfg"), "");
    write(&code.join("dir/venv/pyvenv.cfg/x"), "");
    write(&code.join("other/venv/pyvenv.cfg"), "notes = mine\n");
    write(&code.join("real/venv/pyvenv.cfg"), "home = /usr/bin\n");
    for name in ["empty", "dir", "other", "real"] {
        write(&code.join(name).join("venv/original.txt"), "o");
        write(&code.join(name).join(".resticignore"), "venv/\n");
        let check = check(&sandbox, &code.join(name).join("venv"));
        let expected = if name == "real" { "clear" } else { "confirm" };
        assert_eq!(check["verdict"], expected, "{name}: {check:#}");
    }
}

/// The name it was opened by lies elsewhere, but the file is the same.
#[test]
fn a_file_open_under_another_name_is_in_use() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let other = sandbox.path("home/other.mov");
    fs::hard_link(films.join("more/b.mov"), &other).unwrap();
    let _open = File::open(&other).unwrap();
    let open = assert_refused(&sandbox, &films, "open");
    assert!(fact(&open, "open").contains("more/b.mov"), "{open:#}");
}

/// What is held is neither backed up nor measured.
#[test]
fn no_root_may_lie_in_the_hold() {
    let sandbox = sandbox();
    let inner = sandbox.path("state/tend/removed/x/object");
    fs::create_dir_all(&inner).unwrap();
    symlink(&inner, sandbox.path("home/link")).unwrap();
    let roots = [
        inner.parent().unwrap().parent().unwrap(),
        &inner,
        &sandbox.path("home/link"),
    ];
    for root in roots {
        let root = root.display();
        for config in [
            format!("backup_set(name = \"s\", roots = [\"{root}\"], to = [dest])\n"),
            set(&sandbox, &format!("usage(roots = [\"{root}\"])\n")),
        ] {
            sandbox.config(&config);
            let report = json(&sandbox, &["check-config"]);
            assert_eq!(report["ok"], false, "{config}{report:#}");
            assert!(report.to_string().contains("root-in-hold"), "{report:#}");
        }
    }
}

/// Undo must bring a link back under the name it had, whatever letters it was asked for by.
#[test]
#[cfg(target_os = "macos")]
fn a_link_keeps_the_letters_it_has_on_disk() {
    let sandbox = sandbox();
    let link = sandbox.path("home/Link");
    symlink("nowhere", &link).unwrap();
    let asked = check(&sandbox, &sandbox.path("home/lINK"));
    assert_eq!(asked["path"], text(&link), "{asked:#}");
}
