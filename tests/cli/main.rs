//! End-to-end: the `tend` binary against a real local restic repository and real git
//! repositories in a temporary directory. Needs `git` and `restic` on PATH.

#[cfg(test)]
mod clean;
#[cfg(test)]
mod daemon;
#[cfg(test)]
mod fixture;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use serde_json::Value;

use fixture::{Sandbox, backdate, cargo_project, describe, git, project, write};

#[test]
fn backup_keeps_exactly_what_the_ignore_files_and_git_say() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("project");
    fs::create_dir(&root).unwrap();
    project(&root);
    sandbox.config(&format!(
        "backup_set(name = \"proj\", roots = [\"{}\"], to = [dest])\n",
        root.display()
    ));
    let init = sandbox.tend(&["init", "dest"]);
    assert!(init.status.success(), "{}", describe(&init));

    let backup = sandbox.tend(&["backup"]);
    assert_eq!(backup.status.code(), Some(0), "{}", describe(&backup));

    let paths = sandbox.snapshot_paths();
    let has = |relative: &str| paths.contains(&root.join(relative));
    for kept in [
        "src/main.rs",
        ".env",
        "gen/tracked.txt",
        "vendor/lib/src.c",
        "vendor/lib/.git/HEAD",
        "vendor/lib/.gitignore",
        ".git/HEAD",
        "w1",
        "wXstar",
        "wtrail",
    ] {
        assert!(has(kept), "{kept} missing from the snapshot");
    }
    for dropped in [
        "target",
        "gen/output.bin",
        "vendor/loose.txt",
        "vendor/lib/target",
        "w[1]",
        "w*star",
        "w$HOME",
        "wtrail ",
    ] {
        assert!(!has(dropped), "{dropped} is in the snapshot");
    }

    let status = sandbox.tend_json(&["status", "--json"]);
    let pair = &status["data"]["pairs"][0];
    assert_eq!(pair["last_attempt"]["outcome"], "complete", "{status:#}");
    assert_eq!(
        pair["last_complete"]["id"],
        pair["last_attempt"]["summary"]["snapshot_id"]
    );
}

#[test]
fn an_unreadable_file_makes_the_backup_incomplete() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("data");
    write(&root.join("ok.txt"), "fine");
    write(&root.join("locked.txt"), "secret");
    fs::set_permissions(root.join("locked.txt"), fs::Permissions::from_mode(0o000)).unwrap();
    sandbox.config(&format!(
        "backup_set(name = \"data\", roots = [\"{}\"], to = [dest])\n",
        root.display()
    ));
    assert!(sandbox.tend(&["init", "dest"]).status.success());

    let backup = sandbox.tend(&["backup"]);
    fs::set_permissions(root.join("locked.txt"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(backup.status.code(), Some(3), "{}", describe(&backup));

    let status = sandbox.tend_json(&["status", "--json"]);
    let pair = &status["data"]["pairs"][0];
    assert_eq!(pair["last_attempt"]["outcome"], "incomplete");
    let problem = &pair["last_attempt"]["problems"][0];
    assert_eq!(
        problem["path"],
        root.join("locked.txt").display().to_string(),
        "{status:#}"
    );
    assert!(pair["last_complete"].is_null(), "{status:#}");
}

#[test]
fn check_config_rejects_what_would_back_up_the_wrong_thing() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("data");
    fs::create_dir(&root).unwrap();
    let cases = [
        ("exclude = [\"!keep\"], to = [dest]", "invalid-exclude"),
        ("to = [\"elsewhere\"]", "unknown-destination"),
        ("to = []", "no-destination"),
    ];
    for (arguments, code) in cases {
        sandbox.config(&format!(
            "backup_set(name = \"data\", roots = [\"{}\"], {arguments})\n",
            root.display()
        ));
        let output = sandbox.tend(&["check-config", "--json"]);
        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["ok"], false);
        let codes: Vec<_> = report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["code"].as_str().unwrap().to_owned())
            .collect();
        assert!(codes.iter().any(|c| c == code), "{arguments}: {codes:?}");
    }
}

#[test]
fn clean_dry_run_gives_each_candidate_the_engine_verdict() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    cargo_project(&work.join("idle"), true);
    backdate(&work.join("idle/target"));
    cargo_project(&work.join("unsigned"), false);
    backdate(&work.join("unsigned/target"));
    cargo_project(&work.join("recent"), true);
    cargo_project(&work.join("tracked"), true);
    git(&work.join("tracked"), &["init", "-q"]);
    git(&work.join("tracked"), &["add", "-f", "target/debug/app"]);
    backdate(&work.join("tracked/target"));
    cargo_project(&work.join("backedup"), true);
    backdate(&work.join("backedup/target"));
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         backup_set(name = \"b\", roots = [\"{0}/backedup\"], to = [dest])\n\
         rule(name = \"art\", scan = artifacts(roots = [\"{0}\"], table = std_artifacts))\n",
        work.display()
    ));

    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let verdicts: BTreeSet<(String, String)> = plan["data"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let path = Path::new(f["path"].as_str().unwrap());
            let project = path.parent().unwrap().strip_prefix(&work).unwrap();
            let verdict = f["verdict"].as_str().unwrap();
            (project.display().to_string(), verdict.to_owned())
        })
        .collect();
    let expected = [
        ("backedup", "suggest:covered"),
        ("idle", "would-delete"),
        ("recent", "blocked:G4"),
        ("tracked", "blocked:G1"),
        ("unsigned", "suggest:no-signature"),
    ]
    .map(|(p, v)| (p.to_owned(), v.to_owned()));
    assert_eq!(verdicts, BTreeSet::from(expected), "{plan:#}");
    assert!(
        work.join("idle/target/debug/app").exists(),
        "a dry run deleted"
    );
}

/// macOS git converts argv pathspecs to NFC (`core.precomposeunicode`), so a decomposed (NFD)
/// index entry under a decomposed directory name must still be found.
#[test]
fn g1_finds_a_tracked_file_whose_name_is_decomposed_unicode() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    let project = work.join("cafe\u{301}");
    cargo_project(&project, true);
    git(&work, &["init", "-q"]);
    git(&work, &["config", "core.precomposeunicode", "true"]);
    let tracked = "cafe\u{301}/target/debug/app";
    git(
        &work,
        &["-c", "core.precomposeunicode=false", "add", "-f", tracked],
    );
    backdate(&project.join("target"));
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         rule(name = \"art\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        work.display()
    ));

    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let findings = plan["data"]["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{plan:#}");
    assert_eq!(findings[0]["verdict"], "blocked:G1", "{plan:#}");
}

#[test]
fn a_rule_function_narrows_findings_and_cannot_touch_the_filesystem() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    cargo_project(&work.join("a"), true);
    cargo_project(&work.join("b"), true);
    let rule = |evaluate: &str| {
        format!(
            "load(\"std.star\", \"std_artifacts\")\n{evaluate}\n\
             rule(name = \"r\", scan = artifacts(roots = [\"{}\"], table = std_artifacts), \
             evaluate = pick)\n",
            work.display()
        )
    };
    sandbox.config(&rule(
        "def pick(entries, ctx):\n    \
         return [finding(e, why = \"only a\") for e in entries if e.path.endswith(\"/a/target\")]",
    ));
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    let findings = plan["data"]["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{plan:#}");
    assert_eq!(findings[0]["why"], "only a");

    // A failing rule yields no findings and an error; other rules would still run.
    sandbox.config(&rule("def pick(entries, ctx):\n    fail(\"boom\")"));
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert!(
        plan["data"]["findings"].as_array().unwrap().is_empty(),
        "{plan:#}"
    );
    let error = plan["data"]["rule_errors"][0]["error"].as_str().unwrap();
    assert!(error.contains("boom"), "{error}");

    // Rules get no file or process access: the config does not load.
    sandbox.config(&rule(
        "def pick(entries, ctx):\n    return open(\"/etc/passwd\")",
    ));
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["diagnostics"][0]["code"], "starlark", "{check:#}");
}

#[test]
fn a_missing_root_fails_only_its_own_set() {
    let sandbox = Sandbox::new();
    let present = sandbox.path("present");
    write(&present.join("file.txt"), "data");
    sandbox.config(&format!(
        "backup_set(name = \"here\", roots = [\"{}\"], to = [dest])\n\
         backup_set(name = \"gone\", roots = [\"{}\"], to = [dest])\n",
        present.display(),
        sandbox.path("unplugged-disk").display()
    ));
    let check = sandbox.tend_json(&["check-config", "--json"]);
    assert_eq!(check["ok"], true, "{check:#}");
    assert!(
        check["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "root-missing"),
        "{check:#}"
    );
    assert!(sandbox.tend(&["init", "dest"]).status.success());

    let here = sandbox.tend(&["backup", "here"]);
    assert_eq!(here.status.code(), Some(0), "{}", describe(&here));
    let gone = sandbox.tend(&["backup", "gone"]);
    assert_eq!(gone.status.code(), Some(1), "{}", describe(&gone));

    // A destination the selected set does not use backs nothing up, which is not success.
    sandbox.config(&format!(
        "other = destination(name = \"other\", repo = \"/nonexistent\", \
         password = password_file(\"/nonexistent\"))\n\
         backup_set(name = \"here\", roots = [\"{}\"], to = [dest])\n",
        present.display()
    ));
    let none = sandbox.tend(&["backup", "here", "--dest", "other"]);
    assert_eq!(none.status.code(), Some(1), "{}", describe(&none));
}
