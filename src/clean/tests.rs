use std::fs::{self, File};
use std::time::Duration;

use super::quarantine::{ActionResult, Quarantine};
use super::*;
use crate::state::StateDir;

/// Config validation refuses delete mode for `children`; were it bypassed, the engine still
/// deletes nothing, not even an old child that carries a build tool's signature.
#[test]
fn the_engine_never_deletes_a_child_even_for_a_delete_mode_rule() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let home = fs::canonicalize(temp.path()).unwrap();
    let old = SystemTime::now() - Duration::from_hours(24 * 90);
    let backdate = |path: &Path| File::open(path).unwrap().set_modified(old).unwrap();
    let child = home.join("cache/package");
    fs::create_dir_all(&child).unwrap();
    let tag = child.join("CACHEDIR.TAG");
    fs::write(&tag, "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    let file = home.join("cache/package.tgz");
    fs::write(&file, "x").unwrap();
    for path in [&tag, &child, &file] {
        backdate(path);
    }
    let locations = Locations {
        config_file: home.join("config.star"),
        state_dir: home.join("state"),
        #[cfg(target_os = "macos")]
        log_file: home.join("log"),
        home: home.clone(),
    };
    let config = Config {
        machine: "test".to_owned(),
        destinations: Vec::new(),
        sets: Vec::new(),
        rules: vec![Rule {
            name: "cache".to_owned(),
            roots: vec![home.join("cache")],
            scan: Scan::Children,
            mode: Mode::Delete,
            evaluate: None,
        }],
        commands: Vec::new(),
        usage_roots: Vec::new(),
    };
    let state = StateDir::new(locations.state_dir.clone());
    let report = run(&config, &locations, &state, None, "manual", &mut || {}).unwrap();
    let verdicts: Vec<_> = report.plan.findings.iter().map(|f| &f.verdict).collect();
    assert_eq!(verdicts, [&Verdict::SuggestNoSignature; 2]);
    assert!(report.actions.is_empty());
    assert!(tag.exists() && file.exists());
}

/// Cleanup deletes on a signature without asking, so a name alone must not be one.
#[test]
fn a_signature_holds_what_its_tool_writes() {
    let dir = tempfile::tempdir().unwrap();
    for (name, real) in [
        (
            "CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        ),
        ("pyvenv.cfg", "version = 3.13.1\nhome = /usr/bin\n"),
        (
            "CMakeCache.txt",
            "# comment\nCMAKE_CACHE_MAJOR_VERSION:INTERNAL=3\n",
        ),
        (
            ".package-lock.json",
            "{\"name\": \"a\", \"lockfileVersion\": 3}",
        ),
        (".modules.yaml", "layoutVersion: 5\n"),
        (
            ".yarn-state.yml",
            "# generated\n\n__metadata:\n  version: 1\n",
        ),
        (".yarn-integrity", "{\"lockfileEntries\": {}}"),
        ("of-a-users-own-row", "anything"),
    ] {
        let signed = |case: &str| {
            let candidate = dir.path().join(name).join(case);
            super::scan::signature(&candidate, &[name.to_owned()]).is_some()
        };
        let file = |case: &str, text: &str| {
            fs::create_dir_all(dir.path().join(name).join(case)).unwrap();
            fs::write(dir.path().join(name).join(case).join(name), text).unwrap();
        };
        file("real", real);
        file("empty", "");
        fs::create_dir_all(dir.path().join(name).join("dir").join(name).join("x")).unwrap();
        assert!(signed("real"), "{name}");
        assert!(
            !signed("empty") && !signed("dir") && !signed("missing"),
            "{name}"
        );
        if name != "of-a-users-own-row" {
            file("other", "notes = mine\n");
            assert!(!signed("other"), "{name}");
        }
    }
    let store = dir.path().join(".bun");
    let bun = || super::scan::signature(dir.path(), &[".bun".to_owned()]).is_some();
    fs::write(&store, "mine").unwrap();
    assert!(!bun(), "a file is no store");
    fs::remove_file(&store).unwrap();
    fs::create_dir(&store).unwrap();
    assert!(!bun());
    fs::create_dir(store.join("react@19.0.0")).unwrap();
    assert!(bun());
}

/// A repository inside a candidate may be the only copy of its commits, also a bare one and one
/// whose names a case-insensitive filesystem takes for git's. Files that only share the names are
/// ordinary output.
#[test]
fn a_repository_of_any_kind_inside_a_candidate_is_seen() {
    let dir = tempfile::tempdir().unwrap();
    let holds_one = |name: &str| super::scan::measure(&dir.path().join(name)).contains_git;
    let bare = dir.path().join("bare/mirror");
    let mut git = walk::git(dir.path());
    let status = git.args(["init", "-q", "--bare"]).arg(&bare).status();
    assert!(status.unwrap().success());
    assert!(holds_one("bare"));
    fs::rename(bare.join("HEAD"), bare.join("head")).unwrap();
    assert!(holds_one("bare"));

    fs::create_dir_all(dir.path().join("case/dep/.Git")).unwrap();
    assert!(holds_one("case"));

    let output = dir.path().join("output");
    fs::create_dir(&output).unwrap();
    for name in ["HEAD", "objects", "refs"] {
        fs::write(output.join(name), "x").unwrap();
    }
    assert!(!holds_one("output"));
    for name in ["HEAD", "objects", "refs"] {
        fs::create_dir_all(dir.path().join("folders").join(name)).unwrap();
    }
    assert!(!holds_one("folders"));
}

/// What was in use and could not go back, because a build had made its directory again, is never
/// deleted by a later pass, though nothing has it open any more.
#[test]
fn what_must_go_back_is_held_until_its_name_is_free() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let dir = fs::canonicalize(temp.path()).unwrap();
    let target = dir.join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("app"), "old").unwrap();
    let open = || Quarantine::open(&dir.join("quarantine"), dir.join("ledger")).unwrap();
    let mut quarantine = open();
    let moved = quarantine.move_in("rule", &target).unwrap();
    fs::create_dir(&target).unwrap();
    let action = quarantine.finish(&moved, &Err("no answer".to_owned()));
    assert_eq!(action.result, ActionResult::Held);

    let recovered = || open().recover().unwrap();
    for _ in 0..2 {
        let action = recovered().remove(0);
        assert_eq!(action.result, ActionResult::Held);
        // The recorded reason, not a new failure to list open files.
        let why = action.detail.unwrap();
        assert!(
            why.starts_with("cannot check open files: no answer;"),
            "{why}"
        );
    }
    fs::remove_dir(&target).unwrap();
    assert_eq!(recovered()[0].result, ActionResult::Restored);
    assert_eq!(fs::read_to_string(target.join("app")).unwrap(), "old");
    assert!(recovered().is_empty());
}
