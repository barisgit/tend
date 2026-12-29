//! `tend browse`: live and from the last usage sample.

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;

use serde_json::{Value, json};

use super::{films, json, sandbox, set, tend, text};
use crate::fixture::{Sandbox, describe, write};

fn browse(sandbox: &Sandbox, args: &[&str]) -> Value {
    let report = json(sandbox, &[&["browse"], args].concat());
    assert_eq!(report["ok"], true, "{report:#}");
    report["data"].clone()
}

fn entry<'a>(data: &'a Value, name: &str) -> &'a Value {
    let mut entries = data["entries"].as_array().unwrap().iter();
    let found = entries.find(|entry| entry["name"] == name);
    found.unwrap_or_else(|| panic!("no {name} in {data:#}"))
}

#[test]
fn a_level_is_listed_with_what_each_entry_holds() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let home = sandbox.path("home");
    fs::write(films.join("more/big"), vec![1; 3 << 20]).unwrap();
    fs::write(home.join("file"), vec![1; 1 << 20]).unwrap();
    let data = browse(&sandbox, &[]);
    assert_eq!(data["dir"], text(&home));
    assert_eq!(
        data["parent"],
        text(&sandbox.path("")).trim_end_matches('/')
    );
    assert_eq!(data["roots"], json!([home]));
    assert_eq!(data["sampled_at"], Value::Null);
    assert_eq!(data["since"], Value::Null);
    assert!(data["volume"]["total"].as_u64() > data["volume"]["free"].as_u64());
    assert_eq!(data["volume"]["measured"], Value::Null);
    let first = &data["entries"][0]["name"];
    assert_eq!(first, "films", "the largest comes first");

    let shown = tend(&sandbox, &["browse"]);
    let shown = String::from_utf8(shown.stdout).unwrap();
    assert!(shown.contains("films/"), "{shown}");
}

#[test]
fn an_entry_says_what_it_is_and_whether_it_may_be_opened_or_removed() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    let home = sandbox.path("home");
    fs::write(films.join("more/big"), vec![1; 3 << 20]).unwrap();
    write(&home.join("file"), "f");
    symlink(&films, home.join("link")).unwrap();
    let data = browse(&sandbox, &[]);
    let listed = entry(&data, "films");
    assert_eq!(listed["path"], text(&films));
    assert_eq!(listed["kind"], "dir");
    assert!(listed["bytes"].as_u64().unwrap() >= 3 << 20, "{listed:#}");
    assert_eq!(listed["can_open"], true);
    assert_eq!(listed["blocked"], Value::Null);
    let file = entry(&data, "file");
    assert_eq!(
        (&file["kind"], &file["can_open"]),
        (&json!("file"), &json!(false))
    );
    let link = entry(&data, "link");
    assert_eq!(
        (&link["kind"], &link["can_open"]),
        (&json!("link"), &json!(false))
    );
    assert!(
        link["bytes"].as_u64().unwrap() < 1 << 20,
        "a link is not followed"
    );
    // A backup root cannot be removed, but is there to be browsed.
    let code = entry(&data, "code");
    assert_eq!(code["can_open"], true);
    assert!(
        code["blocked"]
            .as_str()
            .unwrap()
            .contains("backup set code"),
        "{code:#}"
    );
}

#[test]
fn what_cannot_be_opened_is_listed_with_the_reason() {
    let sandbox = sandbox();
    let home = sandbox.path("home");
    write(&home.join("sealed/x"), "x");
    fs::set_permissions(home.join("sealed"), fs::Permissions::from_mode(0o000)).unwrap();
    write(&home.join("Documents/x"), "x");
    let data = browse(&sandbox, &[]);
    let sealed = entry(&data, "sealed");
    assert_eq!(sealed["can_open"], false);
    assert_eq!(sealed["bytes"], Value::Null);
    assert_eq!(sealed["blocked"], "cannot be read");
    let private = cfg!(target_os = "macos");
    let documents = entry(&data, "Documents");
    assert_eq!(documents["can_open"], !private);
    assert_eq!(documents["bytes"].is_null(), private, "{documents:#}");
    let inside = home.join("Documents");
    for (dir, fails) in [
        (home.join("sealed"), true),
        (home.join("nothing"), true),
        (home.join("Documents/x"), true),
        (inside, private),
    ] {
        let report = json(&sandbox, &["browse", text(&dir)]);
        assert_eq!(report["ok"], !fails, "{report:#}");
        if fails {
            assert_eq!(report["diagnostics"][0]["code"], "browse-failed");
        }
    }
    fs::set_permissions(home.join("sealed"), fs::Permissions::from_mode(0o755)).unwrap();
}

/// macOS refuses to create such a name, so only Linux shows one.
#[test]
#[cfg(target_os = "linux")]
fn a_name_that_is_not_utf_8_is_listed_and_blocked() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    let sandbox = sandbox();
    let odd = sandbox.path("home").join(OsStr::from_bytes(b"odd-\xff"));
    fs::create_dir(&odd).unwrap();
    let data = browse(&sandbox, &[]);
    let entry = entry(&data, "odd-\u{fffd}");
    assert_eq!(entry["can_open"], false);
    assert!(entry["blocked"].as_str().unwrap().contains("UTF-8"));
    let mut command = sandbox.command(&["remove", "--dry-run", "--json"]);
    let output = command
        .arg(&odd)
        .env("HOME", sandbox.path("home"))
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["data"]["items"][0]["facts"][0]["code"], "name",
        "{report:#}"
    );
}

#[test]
fn a_directory_with_thousands_of_entries_is_listed_whole() {
    let sandbox = sandbox();
    let many = sandbox.path("home/many");
    for n in 0..3000 {
        fs::create_dir_all(many.join(format!("dir{n}"))).unwrap();
        fs::write(many.join(format!("file{n}")), "").unwrap();
    }
    let data = browse(&sandbox, &[text(&many)]);
    let entries = data["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 6000);
    assert!(entries.iter().all(|entry| entry["bytes"].is_u64()));
}

#[test]
fn recorded_shows_the_last_sample_and_nothing_without_one() {
    let sandbox = sandbox();
    films(&sandbox);
    sandbox.config(&set(&sandbox, "usage(roots = [\"~\"])\n"));
    let empty = browse(&sandbox, &["--recorded"]);
    assert_eq!(empty["sampled_at"], Value::Null);
    assert_eq!(empty["entries"], json!([]));
    let shown = tend(&sandbox, &["browse", "--recorded"]);
    assert!(
        describe(&shown).contains("nothing recorded here"),
        "{}",
        describe(&shown)
    );

    // Two samples, written as the daemon keeps them; the files need not be that large.
    let home = sandbox.path("home");
    write(&home.join("new/x"), "x");
    write(&home.join("Documents/x"), "x");
    let gib = 1_u64 << 30;
    let sample = |hours: i64, dirs: &[(&str, u64)]| {
        let at = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(hours);
        let dirs: serde_json::Map<String, Value> = dirs
            .iter()
            .map(|(name, size)| {
                (
                    text(&home.join(name)).trim_end_matches('/').to_owned(),
                    json!(size),
                )
            })
            .collect();
        json!({
            "at": at, "duration_ms": 1, "declared": [home], "roots": [home],
            "unavailable": [], "bytes": 9 * gib, "entries": 9, "unreadable": 0,
            "unreadable_dirs": [], "skipped": [home.join("Documents")],
            "volume": {"used": 20 * gib, "free": gib, "measured": 9 * gib},
            "dirs": dirs, "shrunk": []
        })
    };
    let old = [("", 5 * gib), ("films", gib), ("gone", gib)];
    let new = [
        ("", 9 * gib),
        ("films", 4 * gib),
        ("films/more", 3 * gib),
        ("gone", gib),
        ("new", 2 * gib),
    ];
    let record = json!({
        "task": {"last_attempt": null, "last_complete": null, "error": null,
                 "failures": 0, "not_before": null, "retry": {"failures": 0, "not_before": null}},
        "samples": [sample(48, &old), sample(1, &new)]
    });
    write(&sandbox.path("state/tend/usage.json"), &record.to_string());
    let data = browse(&sandbox, &["--recorded"]);
    assert!(
        data["sampled_at"].is_string() && data["since"].is_string(),
        "{data:#}"
    );
    assert_eq!(data["volume"]["measured"], 9 * gib);
    let names: Vec<&str> = data["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["films", "new", "Documents"],
        "what is gone since is not shown"
    );
    assert_eq!(entry(&data, "films")["bytes"], 4 * gib);
    assert_eq!(entry(&data, "films")["grew"], 3 * gib);
    // The older sample lacks it, so it then held less than a sample keeps.
    assert_eq!(entry(&data, "new")["grew"], 2 * gib - (256 << 20));

    // Live, the sample's sizes stand and the rest is measured.
    let live = browse(&sandbox, &[]);
    assert_eq!(entry(&live, "films")["bytes"], 4 * gib);
    assert!(entry(&live, "code")["bytes"].is_u64());
    // The sample says nothing about a folder outside its roots.
    let outside = browse(&sandbox, &[text(Path::new("/usr")), "--recorded"]);
    assert_eq!(outside["sampled_at"], Value::Null);
}

/// What is held shows, but what it takes is `tend removed`'s to say.
#[test]
fn the_hold_is_not_measured() {
    let sandbox = sandbox();
    let films = films(&sandbox);
    fs::write(films.join("big"), vec![1; 3 << 20]).unwrap();
    super::hold(&sandbox, &films);
    let state = sandbox.path("state/tend");
    fs::create_dir_all(state.join("clean")).unwrap();
    let data = browse(&sandbox, &[text(&state)]);
    assert_eq!(entry(&data, "removed")["bytes"], Value::Null, "{data:#}");
    assert!(entry(&data, "clean")["bytes"].is_u64(), "{data:#}");

    let rule = |root: &Path| {
        let rule = format!("rule(name = \"r\", scan = children(\"{}\"))\n", text(root));
        sandbox.config(&set(&sandbox, &rule));
        let plan = json(&sandbox, &["clean", "--dry-run"]);
        assert_eq!(plan["ok"], true, "{plan:#}");
        let found = plan["data"]["findings"].as_array().unwrap().iter();
        let paths = found.map(|f| f["path"].as_str().unwrap().to_owned());
        paths.collect::<Vec<_>>()
    };
    let listed = rule(&state);
    assert!(listed.contains(&text(&state.join("clean")).to_owned()));
    let hold = state.join("removed");
    assert!(!listed.contains(&text(&hold).to_owned()), "{listed:?}");
    assert_eq!(rule(&sandbox.path("state")), [""; 0]);
    assert_eq!(rule(&hold), [""; 0]);
}

/// A name may hold what moves the cursor or starts a new row; `--json` has it as it is.
#[test]
fn no_name_reaches_the_terminal_with_its_control_characters() {
    let sandbox = sandbox();
    let name = "a\n\u{1b}[2Jb'\u{9b}1mc";
    let odd = sandbox.path("home/code").join(name);
    write(&odd.join("f\rg"), "f");
    let own = |output: std::process::Output, says: &str| {
        for text in [output.stdout, output.stderr] {
            let text = String::from_utf8(text).unwrap();
            let control = |c: char| c.is_control() && c != '\n';
            assert!(!text.contains(control) && !text.contains("a\n"), "{text:?}");
            if text.contains(says) {
                return text;
            }
        }
        panic!("no {says:?}");
    };
    let shown = r"a\n\u{1b}[2Jb'\u{9b}1mc";
    let code = sandbox.path("home/code");
    own(tend(&sandbox, &["browse", text(&code)]), shown);
    own(tend(&sandbox, &["browse", text(&odd)]), r"f\rg");
    let missing = odd.join("none");
    own(tend(&sandbox, &["browse", text(&missing)]), shown);
    assert_eq!(browse(&sandbox, &[text(&code)])["entries"][0]["name"], name);

    let asked = own(tend(&sandbox, &["remove", text(&odd), "--dry-run"]), shown);
    // The command it proposes names the path to a shell all the same.
    let command = asked.lines().last().unwrap().trim();
    let words = command.strip_prefix("tend ").unwrap();
    let script = format!("printf '%s' {words} | tail -n +1");
    let echoed = std::process::Command::new("bash")
        .args(["-c", &script])
        .output()
        .unwrap();
    let echoed = String::from_utf8(echoed.stdout).unwrap();
    assert!(echoed.contains(text(&odd)), "{echoed:?} from {command}");

    let gone = ["remove", text(&missing), "--accept", "--token", "1-a-1-1-1"];
    own(tend(&sandbox, &gone), shown);
    let id = super::hold(&sandbox, &odd);
    own(tend(&sandbox, &["removed"]), shown);
    fs::create_dir(&odd).unwrap();
    own(
        tend(&sandbox, &["removed", "--restore", &id, "x\ry"]),
        shown,
    );
    fs::remove_dir(&odd).unwrap();
    let purged = ["removed", "--permanent", "--purge", &id];
    own(tend(&sandbox, &purged), shown);
}
