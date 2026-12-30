//! End-to-end: the `tend` binary against a real local restic repository and real git
//! repositories in a temporary directory. Needs `git` and `restic` on PATH.

#[cfg(test)]
mod archive;
#[cfg(test)]
mod clean;
#[cfg(test)]
mod commands;
#[cfg(test)]
mod daemon;
#[cfg(test)]
mod drill;
#[cfg(test)]
mod fixture;
#[cfg(test)]
mod forget;
#[cfg(test)]
mod loss;
#[cfg(test)]
mod node_install;
mod projects;
#[cfg(test)]
mod remove;
#[cfg(test)]
mod usage;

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

/// git's index keeps the spelling a file was added under, while the disk and the ignore line may
/// use another case or Unicode form. The file is backed up under the disk's name, from a root
/// above the directory and from one that is the directory.
#[test]
fn a_tracked_file_is_backed_up_whatever_case_git_knows_it_under() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("project");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    // Index, disk and ignore line: another case, also outside ASCII, and NFC against NFD.
    let dirs = [
        ("Gen", "gen"),
        ("\u{dc}ber", "\u{fc}ber"),
        ("caf\u{e9}", "cafe\u{301}"),
    ];
    for (index, disk) in dirs {
        write(&root.join(index).join("a.txt"), "force-added");
        git(&root, &["add", "-f", &format!("{index}/a.txt")]);
        // Through another name: macOS sees the two spellings as one directory.
        fs::rename(root.join(index), root.join("aside")).unwrap();
        fs::rename(root.join("aside"), root.join(disk)).unwrap();
        write(&root.join(disk).join("output.bin"), "generated");
    }
    write(&root.join(".gitignore"), "gen/\n\u{fc}ber/\ncafe\u{301}/\n");
    // As in a clone configured on Linux: git itself then compares exactly.
    git(&root, &["config", "core.ignorecase", "false"]);
    write(&root.join("inner/.gitignore"), "*.txt\n");
    write(&root.join("Inner/b.txt"), "force-added");
    git(&root, &["add", "-f", "Inner/b.txt"]);
    let inner = root.join("inner");
    if !inner.join("b.txt").exists() {
        fs::rename(root.join("Inner/b.txt"), inner.join("b.txt")).unwrap();
    }

    sandbox.config(&format!(
        "backup_set(name = \"all\", roots = [\"{}\"], to = [dest])\n\
         backup_set(name = \"inner\", roots = [\"{}\"], to = [dest])\n",
        root.display(),
        inner.display()
    ));
    sandbox.init_repo("repo");
    for set in ["all", "inner"] {
        let output = sandbox.tend(&["backup", set]);
        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
        let paths = sandbox.snapshot_paths();
        assert!(paths.contains(&inner.join("b.txt")), "{set}: {paths:?}");
        for (_, disk) in dirs.iter().filter(|_| set == "all") {
            let dir = root.join(disk);
            assert!(paths.contains(&dir.join("a.txt")), "{disk}: {paths:?}");
            assert!(!paths.contains(&dir.join("output.bin")), "{disk}");
        }
    }
    let check = sandbox.tend_json(&["check", "dest", "--json"]);
    assert_eq!(check["ok"], true, "{check:#}");
}

#[test]
fn init_backup_and_check_report_their_results_as_json() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("data");
    write(&root.join("file.txt"), "data");
    sandbox.config(&format!(
        "backup_set(name = \"data\", roots = [\"{}\"], to = [dest])\n",
        root.display()
    ));
    let init = sandbox.tend_json(&["init", "dest", "--json"]);
    assert_eq!(init["data"]["created"], true, "{init:#}");
    let again = sandbox.tend_json(&["init", "dest", "--json"]);
    assert_eq!(again["data"]["created"], false, "{again:#}");

    let backup = sandbox.tend(&["backup", "--json"]);
    assert_eq!(backup.status.code(), Some(0), "{}", describe(&backup));
    let report: Value = serde_json::from_slice(&backup.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report:#}");
    let result = &report["data"]["results"][0];
    assert_eq!(result["set"], "data");
    assert_eq!(result["attempt"]["outcome"], "complete", "{report:#}");
    assert_eq!(result["forget"]["result"], "done", "{report:#}");

    let check = sandbox.tend_json(&["check", "dest", "--json"]);
    assert_eq!(check["ok"], true, "{check:#}");
    assert_eq!(check["data"]["result"], "passed", "{check:#}");
    assert_eq!(check["data"]["bucket"], 1, "{check:#}");
}

/// Another tend process holds the destination and the cleanup: each command says so in its
/// envelope with a `busy` diagnostic and exits 75.
#[test]
fn busy_commands_report_the_envelope_and_exit_75() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("data");
    write(&root.join("file.txt"), "data");
    sandbox.config(&format!(
        "backup_set(name = \"data\", roots = [\"{}\"], to = [dest], archive_after = \"60d\")\n",
        root.display()
    ));
    let _held: Vec<fs::File> = ["state/tend/dests/dest/lock", "state/tend/clean/lock"]
        .iter()
        .map(|lock| {
            write(&sandbox.path(lock), "");
            let file = fs::File::open(sandbox.path(lock)).unwrap();
            file.lock().unwrap();
            file
        })
        .collect();
    let run = |args: &[&str]| {
        let output = sandbox.tend(args);
        assert_eq!(output.status.code(), Some(75), "{}", describe(&output));
        let report: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", describe(&output)));
        assert_eq!(report["ok"], false, "{report:#}");
        assert_eq!(report["diagnostics"][0]["code"], "busy", "{report:#}");
        report
    };

    for args in [["archive", "--apply"], ["restore", "demo.tend"]] {
        run(&[args[0], args[1], "--json"]);
        let output = sandbox.tend(&args);
        assert_eq!(output.status.code(), Some(75), "{}", describe(&output));
        assert_eq!(output.stdout, b"");
    }
    let backup = run(&["backup", "--json"]);
    assert_eq!(backup["data"]["skipped"][0]["destination"], "dest");
    let check = run(&["check", "dest", "--json"]);
    assert_eq!(check["data"]["result"], "busy", "{check:#}");
    let clean = run(&["clean", "--json"]);
    assert_eq!(
        clean["data"]["skipped"], "another tend process is cleaning",
        "{clean:#}"
    );
}

/// `status --included` lists the folders that hold the backed-up bytes: a folder of small
/// projects is one row, a repository's history is its own, bytes too few for a row of their own
/// (`clone/README`) land in the root's, and excluded bytes count nowhere.
#[test]
fn status_lists_the_folders_holding_the_backed_up_bytes() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("data");
    for photo in ["a.png", "b.png", "c.png"] {
        write(&root.join("photos").join(photo), &"p".repeat(256 * 1024));
    }
    for project in 0..10 {
        write(&root.join(format!("projects/p{project}/main.c")), "x");
    }
    write(&root.join("clone/README"), "x");
    git(&root.join("clone"), &["init", "-q"]);
    write(
        &root.join("clone/.git/history.pack"),
        &"h".repeat(256 * 1024),
    );
    write(&root.join("target/huge.bin"), &"t".repeat(1024 * 1024));
    sandbox.config(&format!(
        "backup_set(name = \"data\", roots = [\"{}\"], exclude = [\"target/\"], to = [dest])\n",
        root.display()
    ));
    sandbox.init_repo("repo");
    let backup = sandbox.tend(&["backup"]);
    assert_eq!(backup.status.code(), Some(0), "{}", describe(&backup));

    let status = sandbox.tend_json(&["status", "--json"]);
    let walk = &status["data"]["sets"][0]["walk"];
    let listed: Vec<(String, u64)> = walk["largest_included"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let path = Path::new(f["path"].as_str().unwrap());
            let relative = path.strip_prefix(&root).unwrap().display().to_string();
            (relative, f["bytes"].as_u64().unwrap())
        })
        .collect();
    let paths: Vec<&str> = listed.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, ["photos", "clone/.git", "projects", ""], "{walk:#}");
    assert!(listed[0].1 >= 3 * 256 * 1024, "{walk:#}");
    let total = walk["included_bytes"].as_u64().unwrap();
    assert!(total < 2 * 1024 * 1024, "target/ is counted: {walk:#}");
    assert_eq!(
        listed.iter().map(|(_, b)| b).sum::<u64>(),
        total,
        "{walk:#}"
    );

    let text = sandbox.tend(&["status", "--included"]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    let row = stdout
        .lines()
        .find(|l| l.ends_with("/data/photos/"))
        .unwrap_or_else(|| panic!("{}", describe(&text)));
    assert!(row.contains('%'), "{row}");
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

#[test]
fn clean_text_lists_what_acts_and_folds_suggestions_into_one_line() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    cargo_project(&work.join("idle"), true);
    cargo_project(&work.join("tracked"), true);
    git(&work.join("tracked"), &["init", "-q"]);
    git(&work.join("tracked"), &["add", "-f", "target/debug/app"]);
    for name in ["a-small", "z-large"] {
        cargo_project(&work.join(name), false);
    }
    write(
        &work.join("z-large/target/debug/more"),
        &"x".repeat(100_000),
    );
    for name in ["idle", "tracked", "a-small", "z-large"] {
        backdate(&work.join(name).join("target"));
    }
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         rule(name = \"art\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        work.display()
    ));
    let text = |args: &[&str]| {
        let output = sandbox.tend(args);
        assert!(output.status.success(), "{}", describe(&output));
        String::from_utf8(output.stdout).unwrap()
    };
    let target = |name: &str| work.join(name).join("target").display().to_string();

    let compact = text(&["clean", "--dry-run"]);
    assert!(compact.contains(&target("idle")), "{compact}");
    assert!(compact.contains(&target("tracked")), "{compact}");
    assert!(!compact.contains(&target("a-small")), "{compact}");
    let folded: Vec<&str> = compact
        .lines()
        .filter(|l| l.starts_with("suggest:no-signature"))
        .collect();
    assert_eq!(folded.len(), 1, "{compact}");
    assert!(folded[0].contains(" 2 "), "{compact}");
    assert!(
        folded[0].ends_with(&format!("largest {}", target("z-large"))),
        "{compact}"
    );

    let all = text(&["clean", "--dry-run", "--all"]);
    for name in ["idle", "tracked", "a-small", "z-large"] {
        assert!(all.contains(&target(name)), "{name}: {all}");
    }
    let plan = sandbox.tend_json(&["clean", "--dry-run", "--json"]);
    assert_eq!(
        plan["data"]["findings"].as_array().unwrap().len(),
        4,
        "{plan:#}"
    );
}

#[test]
fn colour_only_reaches_a_terminal_that_takes_it_and_never_json() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    cargo_project(&work.join("p"), true);
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n\
         rule(name = \"art\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        work.display()
    ));
    // CLICOLOR_FORCE stands in for a terminal under `--color auto`; NO_COLOR still wins.
    let escapes = |args: &[&str], env: &[(&str, &str)]| {
        let mut command = sandbox.command(args);
        command.env_remove("NO_COLOR").env_remove("CLICOLOR_FORCE");
        command.envs(env.iter().copied());
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", describe(&output));
        String::from_utf8_lossy(&output.stdout).contains('\x1b')
    };
    let force = ("CLICOLOR_FORCE", "1");
    for args in [&["clean", "--dry-run"][..], &["--help"]] {
        assert!(!escapes(args, &[]), "{args:?} coloured into a pipe");
        assert!(escapes(args, &[force]), "{args:?} uncoloured on a terminal");
        assert!(
            !escapes(args, &[force, ("NO_COLOR", "1")]),
            "{args:?} under NO_COLOR"
        );
        let never = [&["--color", "never"][..], args].concat();
        assert!(!escapes(&never, &[force]), "{never:?}");
        let always = [&["--color=always"][..], args].concat();
        assert!(escapes(&always, &[]), "{always:?}");
    }
    assert!(!escapes(
        &["clean", "--dry-run", "--json", "--color", "always"],
        &[]
    ));
}

#[test]
fn tend_without_a_command_prints_help_and_succeeds() {
    let sandbox = Sandbox::new();
    let output = sandbox.tend(&[]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("Usage: tend"), "{help}");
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
