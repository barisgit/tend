//! `tend clean` deleting for real, in sandboxes under /tmp: only a signed, uncovered, idle,
//! unused artifact of a delete-mode rule goes; the quarantine, its ledger and recovery; rule
//! limits; G1 against a buggy rule.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

use crate::fixture::{Sandbox, backdate, cargo_project, describe, git, which, write};

fn ledger(sandbox: &Sandbox) -> Vec<Value> {
    sandbox
        .read("state/tend/clean/ledger.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Verdict per project directory under `base`.
fn verdicts(report: &Value, base: &Path) -> BTreeMap<String, String> {
    report["data"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| {
            let path = Path::new(f["path"].as_str().unwrap());
            let project = path.parent()?.strip_prefix(base).ok()?;
            let verdict = f["verdict"].as_str().unwrap().to_owned();
            Some((project.display().to_string(), verdict))
        })
        .collect()
}

/// One cargo project per verdict under `work`, plus a suggest-mode rule's project and a file
/// outside both that a symlink in the deletable candidate points to.
fn verdict_projects(sandbox: &Sandbox, work: &Path) {
    write(&sandbox.path("precious/notes.txt"), "hand-made");
    for name in [
        "signed", "unsigned", "covered", "tracked", "nested", "open", "fresh",
    ] {
        cargo_project(&work.join(name), name != "unsigned");
    }
    git(&work.join("tracked"), &["init", "-q"]);
    git(&work.join("tracked"), &["add", "-f", "target/debug/app"]);
    fs::create_dir_all(work.join("nested/target/dep")).unwrap();
    git(&work.join("nested/target/dep"), &["init", "-q"]);
    cargo_project(&sandbox.path("suggest/only"), true);
    // Deletion must not follow a symlink out of the candidate.
    symlink(sandbox.path("precious"), work.join("signed/target/escape")).unwrap();
    for name in ["signed", "unsigned", "covered", "tracked", "nested", "open"] {
        backdate(&work.join(name).join("target"));
    }
    backdate(&sandbox.path("suggest/only/target"));
}

#[test]
fn a_real_pass_removes_only_what_every_check_allows() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    let precious = sandbox.path("precious/notes.txt");
    verdict_projects(&sandbox, &work);
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         backup_set(name = \"b\", roots = [\"{work}/covered\"], to = [dest])\n\
         rule(name = \"del\", mode = \"delete\", scan = artifacts(roots = [\"{work}\"], table = std_artifacts))\n\
         rule(name = \"sug\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        sandbox.path("suggest").display(),
        work = work.display(),
    ));
    let mut holder = Command::new("sh")
        .arg("-c")
        .arg("exec 3< debug/app; sleep 60")
        .current_dir(work.join("open/target"))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));

    let output = sandbox.tend(&["clean", "--json"]);
    let _ = holder.kill();
    let _ = holder.wait();
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let expected = [
        ("signed", "would-delete"),
        ("unsigned", "suggest:no-signature"),
        ("covered", "suggest:covered"),
        ("tracked", "blocked:G1"),
        ("nested", "blocked:G1"),
        ("open", "blocked:G3"),
        ("fresh", "blocked:G4"),
    ];
    let expected: BTreeMap<String, String> = expected
        .iter()
        .map(|(p, v)| ((*p).to_owned(), (*v).to_owned()))
        .collect();
    assert_eq!(verdicts(&report, &work), expected, "{report:#}");
    assert!(!work.join("signed/target").exists(), "{report:#}");
    for name in ["unsigned", "covered", "tracked", "nested", "open", "fresh"] {
        assert!(work.join(name).join("target/debug/app").exists(), "{name}");
    }
    assert!(
        sandbox.path("suggest/only/target").exists(),
        "suggest mode acted"
    );
    assert_eq!(fs::read_to_string(&precious).unwrap(), "hand-made");

    let actions = report["data"]["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 1, "{report:#}");
    assert_eq!(actions[0]["result"], "removed");
    assert!(actions[0]["freed"].as_u64().unwrap() > 0);
    let lines = ledger(&sandbox);
    let events: Vec<&str> = lines.iter().map(|l| l["event"].as_str().unwrap()).collect();
    assert_eq!(events, ["intent", "removed"], "{lines:?}");
    assert_eq!(lines[0]["id"], actions[0]["id"]);
    assert_eq!(
        lines[0]["path"],
        work.join("signed/target").display().to_string()
    );
    let quarantine = sandbox.path("state/tend/clean/quarantine");
    assert_eq!(fs::read_dir(quarantine).unwrap().count(), 0);
}

/// `lsof` reports a file open inside the quarantined copy, as when a build starts between the
/// plan and the rename: the candidate goes back where it was.
#[test]
fn a_candidate_opened_after_the_rename_is_put_back() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    cargo_project(&work.join("p"), true);
    backdate(&work.join("p/target"));
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         rule(name = \"del\", mode = \"delete\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        work.display()
    ));
    let quarantine = sandbox.path("state/tend/clean/quarantine");
    fs::create_dir_all(&quarantine).unwrap();
    sandbox.fake_tool(
        "lsof",
        &format!(
            "'{}' \"$@\"\nfor d in {}/*; do [ -e \"$d\" ] && printf 'p1\\nf3\\nn%s/debug/app\\n' \"$d\"; done\nexit 0",
            which("lsof").display(),
            fs::canonicalize(&quarantine).unwrap().display()
        ),
    );
    // State reached through the /tmp symlink, while lsof names /private/tmp.
    let state = sandbox.path("state").display().to_string();
    let output = sandbox
        .command(&["clean", "--json"])
        .env(
            "XDG_STATE_HOME",
            state.replacen("/private/tmp/", "/tmp/", 1),
        )
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", describe(&output)));
    let action = &report["data"]["actions"][0];
    assert_eq!(action["result"], "restored", "{report:#}");
    assert!(work.join("p/target/debug/app").exists());
    let events: Vec<String> = ledger(&sandbox)
        .iter()
        .map(|l| l["event"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(events, ["intent", "restored"]);
}

/// The project moves into a backed-up tree between the plan and the action, leaving a
/// symlink behind: the old path now leads to covered files, so nothing is deleted.
#[test]
fn a_candidate_whose_path_now_leads_elsewhere_is_refused() {
    let sandbox = Sandbox::new();
    let (work, backed) = (sandbox.path("work"), sandbox.path("backed"));
    cargo_project(&work.join("p"), true);
    write(&work.join("p/target/notes.txt"), "hand-made");
    backdate(&work.join("p/target"));
    fs::create_dir_all(&backed).unwrap();
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         backup_set(name = \"b\", roots = [\"{}\"], to = [dest])\n\
         rule(name = \"del\", mode = \"delete\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        backed.display(),
        work.display()
    ));
    // The plan's G1 asks git about the project; the move happens right after that answer.
    git(&work.join("p"), &["init", "-q"]);
    let real_git =
        String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout).unwrap();
    sandbox.fake_tool(
        "git",
        &format!(
            "'{g}' \"$@\"; s=$?\nif [ -d '{w}/p' ] && [ ! -L '{w}/p' ]; then mv '{w}/p' '{b}/p' && ln -s '{b}/p' '{w}/p'; fi\nexit $s",
            g = real_git.trim(),
            w = work.display(),
            b = backed.display()
        ),
    );
    let report = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(
        report["data"]["actions"],
        serde_json::json!([]),
        "{report:#}"
    );
    let finding = &report["data"]["findings"][0];
    assert_eq!(finding["verdict"], "blocked:G1", "{report:#}");
    assert!(backed.join("p/target/notes.txt").exists());
}

/// The index says `Target/`, the disk `target/`: on a case-insensitive filesystem they are the
/// same tracked file, on a case-sensitive one tend refuses more than it must.
#[test]
fn a_file_tracked_under_another_case_blocks() {
    let sandbox = Sandbox::new();
    let project = sandbox.path("work/p");
    cargo_project(&project, true);
    fs::rename(project.join("target"), project.join("Target")).unwrap();
    git(&project, &["init", "-q"]);
    git(&project, &["add", "-f", "Target/debug/app"]);
    fs::rename(project.join("Target"), project.join("target")).unwrap();
    backdate(&project.join("target"));
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         rule(name = \"del\", mode = \"delete\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        sandbox.path("work").display()
    ));
    let report = sandbox.tend_json(&["clean", "--json"]);
    let finding = &report["data"]["findings"][0];
    assert_eq!(finding["verdict"], "blocked:G1", "{report:#}");
    assert!(project.join("target/debug/app").exists());
}

/// A crash between the rename and the removal leaves an intent without a completion; the
/// next pass removes what is in the quarantine and closes intents that never moved anything.
#[test]
fn the_next_pass_recovers_an_interrupted_one() {
    let sandbox = Sandbox::new();
    let quarantine = sandbox.path("state/tend/clean/quarantine");
    write(&quarantine.join("1-1-1/debug/app"), "binary");
    let never_moved = sandbox.path("work/p/target");
    write(&never_moved.join("debug/app"), "binary");
    let intent = |id: &str, path: &Path| {
        format!(
            "{{\"at\":\"2026-12-01T00:00:00Z\",\"id\":\"{id}\",\"event\":\"intent\",\"rule\":\"r\",\"path\":\"{}\"}}\n",
            path.display()
        )
    };
    let gone = sandbox.path("work/q/target");
    write(
        &sandbox.path("state/tend/clean/ledger.jsonl"),
        &(intent("1-1-1", &gone) + &intent("1-1-2", &never_moved) + "{\"torn"),
    );
    sandbox.config("");

    let report = sandbox.tend_json(&["clean", "--json"]);
    let recovered = report["data"]["recovered"].as_array().unwrap();
    let results: Vec<(&str, &str)> = recovered
        .iter()
        .map(|a| (a["id"].as_str().unwrap(), a["result"].as_str().unwrap()))
        .collect();
    assert_eq!(
        results,
        [("1-1-1", "removed"), ("1-1-2", "failed")],
        "{report:#}"
    );
    assert!(!quarantine.join("1-1-1").exists());
    assert!(never_moved.join("debug/app").exists());
    let again = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(again["data"]["recovered"], serde_json::json!([]));
}

#[test]
fn a_runaway_rule_is_stopped_and_the_others_still_run() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    cargo_project(&work.join("p"), true);
    let rule = |name: &str, body: &str| {
        format!(
            "def {name}(entries, ctx):\n    {body}\n\
             rule(name = \"{name}\", scan = artifacts(roots = [\"{}\"], table = std_artifacts), evaluate = {name})\n",
            work.display()
        )
    };
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n{}{}{}",
        rule(
            "spin",
            "for i in range(2000000000):\n        pass\n    return []"
        ),
        rule("hog", "return [\"a\" * len(entries) * 1000000000]"),
        rule("good", "return [finding(e) for e in entries]"),
    ));
    let output = sandbox.tend(&["clean", "--dry-run", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors: BTreeMap<String, String> = report["data"]["rule_errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["rule"].as_str().unwrap().to_owned(),
                e["error"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    // Which limit ends each depends on the build's speed; a debug build is slower.
    assert!(errors["spin"].contains("limit"), "{errors:?}");
    assert!(errors["hog"].contains("limit"), "{errors:?}");
    assert!(!errors.contains_key("good"), "{errors:?}");
    assert_eq!(report["data"]["findings"].as_array().unwrap().len(), 1);

    // A real pass records the errors; status shows them.
    let real = sandbox.tend(&["clean"]);
    assert_eq!(real.status.code(), Some(1), "{}", describe(&real));
    let status = sandbox.tend_json(&["status", "--json"]);
    let failures = &status["data"]["cleanup"]["rule_failures"];
    assert!(
        failures["hog"]["error"].as_str().unwrap().contains("limit"),
        "{status:#}"
    );
    let text = sandbox.tend(&["status"]);
    assert!(
        String::from_utf8_lossy(&text.stdout).contains("rule spin"),
        "{}",
        describe(&text)
    );
}

/// Constant folding runs while the file compiles, before any limit inside Starlark applies:
/// the contained first evaluation stops it.
#[test]
fn a_config_that_explodes_while_compiling_is_stopped() {
    let sandbox = Sandbox::new();
    sandbox.config("def hog(entries, ctx):\n    return [\"a\" * 1000000000]\n");
    let check = sandbox.tend_json(&["check-config", "--json"]);
    let message = check["diagnostics"][0]["message"].as_str().unwrap();
    assert!(message.contains("limit"), "{check:#}");
}

/// Artifact rows that match the home directory, a directory holding a set root, and tend's
/// quarantine: a buggy delete-mode rule. G1 refuses each, and nothing is deleted.
#[test]
fn g1_refuses_home_a_root_and_the_quarantine_whatever_the_rule_says() {
    let sandbox = Sandbox::new();
    let home = sandbox.path("home");
    write(&home.join("CACHEDIR.TAG"), crate::fixture::CACHEDIR_TAG);
    write(&sandbox.path("data/proj/file.txt"), "kept");
    write(
        &sandbox.path("data/CACHEDIR.TAG"),
        crate::fixture::CACHEDIR_TAG,
    );
    write(
        &sandbox.path("state/tend/clean/quarantine/CACHEDIR.TAG"),
        crate::fixture::CACHEDIR_TAG,
    );
    for dir in ["home", "data", "state"] {
        backdate(&sandbox.path(dir));
    }
    sandbox.config(&format!(
        "bad = artifact(name = \"bad\", dirs = [\"home\", \"data\", \"quarantine\"], signatures = [\"CACHEDIR.TAG\"])\n\
         backup_set(name = \"b\", roots = [\"{0}/data/proj\"], to = [dest])\n\
         rule(name = \"bad\", mode = \"delete\", scan = artifacts(roots = [\"{0}\"], table = [bad]))\n",
        sandbox.path("").display()
    ));
    let output = sandbox
        .command(&["clean", "--json"])
        .env("HOME", &home)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", describe(&output)));
    let findings = report["data"]["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 3, "{report:#}");
    for finding in findings {
        assert_eq!(finding["verdict"], "blocked:G1", "{finding:#}");
    }
    assert_eq!(report["data"]["actions"], serde_json::json!([]));
    assert!(home.join("CACHEDIR.TAG").exists());
    assert!(sandbox.path("data/proj/file.txt").exists());
    assert!(
        sandbox
            .path("state/tend/clean/quarantine/CACHEDIR.TAG")
            .exists()
    );
}

#[test]
fn check_config_rejects_a_set_root_holding_the_quarantine() {
    let sandbox = Sandbox::new();
    sandbox.config(&format!(
        "backup_set(name = \"all\", roots = [\"{}\"], to = [dest])\n",
        sandbox.path("").display()
    ));
    let check = sandbox.tend_json(&["check-config", "--json"]);
    let codes: Vec<&str> = check["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"root-holds-quarantine"), "{check:#}");
}

#[test]
fn server_config_plans_signed_targets_without_a_repository_or_restic() {
    let sandbox = Sandbox::new();
    let project = sandbox.path("home/code/example");
    cargo_project(&project, true);
    backdate(&project.join("target"));
    let custom = sandbox.path("home/work/shared-target");
    fs::create_dir_all(custom.parent().unwrap()).unwrap();
    fs::rename(project.join("target"), &custom).unwrap();
    cargo_project(&project, true);
    backdate(&project.join("target"));
    write(
        &sandbox.path("config.star"),
        include_str!("../../examples/server.star"),
    );
    sandbox.fake_tool("restic", "exit 1");
    for args in [vec!["check-config"], vec!["clean", "--dry-run", "--all"]] {
        let output = sandbox
            .command(&args)
            .env("HOME", sandbox.path("home"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", describe(&output));
        if args[0] == "clean" {
            let text = String::from_utf8_lossy(&output.stdout);
            for path in ["code/example/target", "work/shared-target"] {
                assert!(text.contains(path), "{text}");
            }
        }
    }
}

#[test]
fn a_partial_open_file_listing_cannot_authorize_deletion() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    cargo_project(&work.join("p"), true);
    backdate(&work.join("p/target"));
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         rule(name = \"del\", mode = \"delete\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        work.display()
    ));
    sandbox.fake_tool("lsof", "printf 'p1\\nf3\\nn/other\\n'; exit 1");
    let report = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(verdicts(&report, &work)["p"], "blocked:G3", "{report:#}");
    assert!(work.join("p/target").exists());
}

#[test]
fn std_idle_selects_a_week_normally_and_two_days_under_pressure() {
    use std::io::Write as _;
    let sandbox = Sandbox::new();
    sandbox.config("load(\"std.star\", \"std_idle\", \"std_artifacts\")\n\
        rule(name = \"builds\", scan = artifacts(roots = [\"~/code\"], table = std_artifacts), evaluate = std_idle)\n");
    for (low_disk, days) in [(false, 7), (true, 2)] {
        let entry = |age| {
            serde_json::json!({
                "path": format!("/p{age}/target"), "name": "target", "artifact": "cargo-target",
                "project": format!("/p{age}"), "bytes": 1, "idle_days": age, "signature": "CACHEDIR.TAG"
            })
        };
        let request = serde_json::json!({
            "ctx": {"now": 1_800_000_000, "home": "/home/test", "low_disk": low_disk, "free_bytes": 0},
            "entries": [entry(days - 1), entry(days)]
        });
        let mut child = sandbox
            .command(&["rule-eval", "builds"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", describe(&output));
        let selected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(selected.len(), 1, "{selected:?}");
        assert_eq!(selected[0]["path"], format!("/p{days}/target"));
    }
}

/// `children(dir)` lists what lies directly in a cache, files too, each with its size and the
/// age of its newest modification. It only suggests: a real pass leaves everything. Symlinks
/// are left out and a missing directory has no children.
#[test]
fn children_of_a_cache_are_suggested_with_size_and_age_and_never_deleted() {
    let sandbox = Sandbox::new();
    let cache = sandbox.path("cache-dir");
    write(&cache.join("old@1/lib/index.js"), &"x".repeat(50_000));
    write(&cache.join("old.crate"), "crate");
    backdate(&cache);
    write(&cache.join("new@2/index.js"), "x");
    // Unpacked with an old date inside a directory made today: today counts.
    write(&cache.join("unpacked@3/index.js"), "x");
    backdate(&cache.join("unpacked@3"));
    write(&cache.join("unpacked@3/added.js"), "x");
    write(&sandbox.path("precious/notes.txt"), "hand-made");
    symlink(sandbox.path("precious"), cache.join("link")).unwrap();
    let rule = |arguments: &str| {
        sandbox.config(&format!(
            "load(\"std.star\", \"std_idle\")\n\
             rule(name = \"cache\", scan = children(\"{}\"){arguments})\n\
             rule(name = \"none\", scan = children(\"{}\"))\n",
            cache.display(),
            sandbox.path("no-such-cache").display()
        ));
    };
    let names = |report: &Value| -> Vec<(String, String)> {
        let mut found: Vec<_> = report["data"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                assert_eq!(f["verdict"], "suggest:no-signature", "{f:#}");
                let path = Path::new(f["path"].as_str().unwrap());
                let name = path.strip_prefix(&cache).unwrap().display().to_string();
                (name, f["why"].as_str().unwrap().to_owned())
            })
            .collect();
        found.sort();
        found
    };
    let pairs = |expected: &[(&str, &str)]| -> Vec<(String, String)> {
        let owned = expected
            .iter()
            .map(|(name, why)| ((*name).to_owned(), (*why).to_owned()));
        owned.collect()
    };

    rule("");
    let report = sandbox.tend_json(&["clean", "--json"]);
    assert_eq!(report["ok"], true, "{report:#}");
    assert_eq!(
        names(&report),
        pairs(&[
            ("new@2", "modified 0 d ago"),
            ("old.crate", "modified 30 d ago"),
            ("old@1", "modified 30 d ago"),
            ("unpacked@3", "modified 0 d ago"),
        ])
    );
    let bytes = |name: &str| {
        let all = report["data"]["findings"].as_array().unwrap();
        let path = cache.join(name).display().to_string();
        let found = all.iter().find(|f| f["path"] == path.as_str()).unwrap();
        found["bytes"].as_u64().unwrap()
    };
    assert!(bytes("old@1") >= 50_000 && bytes("old.crate") > 0);
    assert!(cache.join("old@1/lib/index.js").exists());
    assert!(cache.join("old.crate").exists());
    assert!(sandbox.path("precious/notes.txt").exists());

    rule(", evaluate = std_idle");
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(
        names(&plan),
        pairs(&[("old.crate", "idle 30 d"), ("old@1", "idle 30 d")])
    );
}

#[test]
fn check_config_refuses_to_delete_children() {
    let sandbox = Sandbox::new();
    sandbox.config("rule(name = \"cache\", mode = \"delete\", scan = children(\"~/cache\"))\n");
    let output = sandbox.tend(&["check-config", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = &report["diagnostics"][0];
    assert_eq!(error["code"], "invalid-mode", "{report:#}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("not supported yet"), "{message}");
}
