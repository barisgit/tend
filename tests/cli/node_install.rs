//! `node_modules` without a state file: deleted only as an install that a git-tracked `bun.lock`
//! lists and records in full, and proven again right before the deletion.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use serde_json::Value;

use crate::archive;
use crate::fixture::{Sandbox, backdate, git, which, write};

const BUN_LOCK: &str = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "mono", },
    "packages/app": { "name": "@mono/app", },
    "packages/nameless": {},
  },
  "packages": {
    "lodash": ["lodash@4.17.21", "", { "os": [ "a,]", "\\\",}", ], }, "sha512-x"],

    "@types/node": ["@types/node@22.0.0", "", {}, "sha512-x"],

    "alias": ["lodash@4.17.20", "", {}, "sha512-x"],

    "lib": ["lib@workspace:packages/lib"],

    "sdk": ["sdk@./vendor/sdk.tgz", {}, "sha512-x"],

    "tool": ["tool@github:owner/tool#abc123", {}, "owner-tool-abc123"],

    "@mono/app/semver": ["semver@7.6.0", "", {}, "sha512-x"],

    "lodash/inner": ["inner@1.0.0", "", {}, "sha512-x"],
  }
}
"#;

fn package(modules: &Path, dir: &str, name: &str) {
    let manifest = format!("{{\"name\": \"{name}\", \"version\": \"0.0.1\"}}");
    write(&modules.join(dir).join("package.json"), &manifest);
    write(&modules.join(dir).join("index.js"), "code");
}

/// A project directory with an idle install of `packages`.
fn install(project: &Path, packages: &[&str]) {
    write(&project.join("package.json"), "{}");
    let modules = project.join("node_modules");
    for name in packages {
        package(&modules, name, name);
    }
    fs::create_dir_all(modules.join(".bin")).unwrap();
    symlink("../lodash/index.js", modules.join(".bin/tool")).unwrap();
    backdate(&modules);
}

/// A repository with an idle install of lodash that its tracked `bun.lock` proves.
fn proven(repo: &Path) {
    install(repo, &["lodash"]);
    write(&repo.join("bun.lock"), BUN_LOCK);
    track(repo, &["bun.lock"]);
}

fn track(repo: &Path, files: &[&str]) {
    git(repo, &["init", "-q"]);
    git(repo, &[&["add", "-f"], files].concat());
}

/// A real pass of a delete-mode rule over `work`, after `sets`.
fn clean(sandbox: &Sandbox, work: &Path, sets: &str) -> Value {
    sandbox.config(&format!(
        "load(\"std.star\", \"std_artifacts\")\n{sets}\
         rule(name = \"del\", mode = \"delete\", scan = artifacts(roots = [\"{}\"], table = std_artifacts))\n",
        work.display()
    ));
    sandbox.tend_json(&["clean", "--json"])
}

/// Asserts each project's verdict and that exactly the `would-delete` ones lost their
/// `node_modules`.
fn assert_outcome(report: &Value, work: &Path, expected: &[(&str, &str)]) {
    let found: BTreeMap<String, &str> = report["data"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let project = Path::new(f["project"].as_str().unwrap());
            let project = project.strip_prefix(work).unwrap().display().to_string();
            (project, f["verdict"].as_str().unwrap())
        })
        .collect();
    let expected: BTreeMap<String, &str> = expected
        .iter()
        .map(|(project, verdict)| ((*project).to_owned(), *verdict))
        .collect();
    assert_eq!(found, expected, "{report:#}");
    for (project, verdict) in expected {
        let kept = work.join(&project).join("node_modules").exists();
        assert_eq!(kept, verdict != "would-delete", "{project}: {report:#}");
    }
}

const UNPROVEN: &str = "suggest:no-signature";

#[test]
fn a_workspace_loses_only_the_installs_its_lockfile_lists() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    let repo = work.join("mono");
    let member = |name: &str| repo.join("packages").join(name);
    let mut lock = BUN_LOCK.to_owned();
    for name in ["own", "nested", "tracked", "fresh", "covered"] {
        let workspace = format!("\"packages/{name}\": {{ \"name\": \"@mono/app\" }},\n");
        lock = lock.replacen("\"packages/app\"", &(workspace + "\"packages/app\""), 1);
        install(&member(name), &["semver"]);
    }
    install(&repo, &["lodash", "@types/node"]);
    package(&repo.join("node_modules"), "alias", "lodash");
    write(&repo.join("node_modules/.vite/deps/chunk.js"), "cache");
    write(&repo.join("bun.lock"), &lock);
    // Links are part of an install; what they lead to is not.
    write(&member("lib/index.js"), "hand-made");
    install(&member("app"), &["semver"]);
    let modules = member("app").join("node_modules");
    symlink("../../lib", modules.join("lib")).unwrap();
    fs::create_dir_all(modules.join("@mono")).unwrap();
    symlink("../../../lib", modules.join("@mono/lib")).unwrap();
    for dir in [&repo.join("node_modules"), &modules] {
        backdate(dir);
    }
    install(&member("stray"), &["semver"]);
    install(&member("nameless"), &["semver"]);
    write(&member("own/bun.lock"), &lock);
    git(&member("nested"), &["init", "-q"]);
    write(&member("fresh/node_modules/semver/new.js"), "code");
    track(
        &repo,
        &["bun.lock", "packages/tracked/node_modules/semver/index.js"],
    );

    let set = format!(
        "backup_set(name = \"b\", roots = [\"{}\"], to = [dest])\n",
        member("covered").display()
    );
    let report = clean(&sandbox, &work, &set);
    assert_outcome(
        &report,
        &work,
        &[
            ("mono", "would-delete"),
            ("mono/packages/app", "would-delete"),
            ("mono/packages/stray", UNPROVEN),
            ("mono/packages/nameless", UNPROVEN),
            // An untracked lockfile of its own; another repository.
            ("mono/packages/own", UNPROVEN),
            ("mono/packages/nested", UNPROVEN),
            // The guards hold as for any candidate.
            ("mono/packages/tracked", "blocked:G1"),
            ("mono/packages/covered", "suggest:covered"),
            ("mono/packages/fresh", "blocked:G4"),
        ],
    );
    let lib = fs::read_to_string(member("lib/index.js")).unwrap();
    assert_eq!(lib, "hand-made");
    let findings = report["data"]["findings"].as_array().unwrap();
    let lockfile = repo.join("bun.lock").display().to_string();
    assert!(
        findings.iter().any(|f| f["lockfile"] == lockfile),
        "{report:#}"
    );
}

/// A change to an install's `node_modules`.
type Edit<'a> = &'a dyn Fn(&Path);

#[test]
fn anything_the_lockfile_does_not_record_keeps_the_install() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    let edits: [(&str, Edit); 14] = [
        ("loose-file", &|m| write(&m.join("notes.txt"), "hand-made")),
        ("dot-entry", &|m| {
            write(&m.join(".secrets/key"), "hand-made");
        }),
        ("scoped-file", &|m| {
            write(&m.join("@types/a.txt"), "hand-made");
        }),
        ("unrecorded", &|m| package(m, "our-sdk", "our-sdk")),
        ("empty-manifest", &|m| {
            write(&m.join("lodash/package.json"), "{}");
        }),
        ("other-name", &|m| package(m, "lodash", "our-lodash")),
        // Recorded, but as `lodash/node_modules/inner` and as a member's.
        ("nested-record", &|m| package(m, "inner", "inner")),
        ("member-record", &|m| package(m, "semver", "semver")),
        // Bun links a workspace; a real directory is somebody's copy.
        ("copied-workspace", &|m| package(m, "lib", "lib")),
        // The tarball may be long gone.
        ("local-tarball", &|m| package(m, "sdk", "sdk")),
        ("git-source", &|m| package(m, "tool", "tool")),
        ("script-in-bin", &|m| {
            write(&m.join(".bin/mine"), "hand-made");
        }),
        ("only-tools", &|m| {
            fs::remove_dir_all(m.join("lodash")).unwrap();
            write(&m.join(".cache/x"), "cache");
        }),
        ("empty-scope", &|m| {
            fs::remove_dir_all(m.join("lodash")).unwrap();
            fs::create_dir(m.join("@types")).unwrap();
        }),
    ];
    for (name, edit) in &edits {
        let modules = work.join(name).join("node_modules");
        proven(&work.join(name));
        edit(&modules);
    }
    let report = clean(&sandbox, &work, "");
    let expected: Vec<_> = edits.iter().map(|(name, _)| (*name, UNPROVEN)).collect();
    assert_outcome(&report, &work, &expected);
}

#[test]
fn only_a_tracked_and_readable_bun_lock_counts() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    proven(&work.join("tracked"));
    let untracked = work.join("untracked");
    proven(&untracked);
    git(&untracked, &["rm", "-q", "--cached", "bun.lock"]);
    // The index holds files below a directory of that name, the disk a file.
    let directory = work.join("directory");
    install(&directory, &["lodash"]);
    write(&directory.join("bun.lock/README"), "tracked");
    track(&directory, &["bun.lock/README"]);
    fs::remove_dir_all(directory.join("bun.lock")).unwrap();
    write(&directory.join("bun.lock"), BUN_LOCK);
    let broken = work.join("broken");
    proven(&broken);
    write(&broken.join("bun.lock"), &BUN_LOCK[..BUN_LOCK.len() - 4]);
    let npm = work.join("npm");
    install(&npm, &["lodash"]);
    let lock = r#"{"packages": {"node_modules/lodash": {}}}"#;
    write(&npm.join("package-lock.json"), lock);
    track(&npm, &["package-lock.json"]);
    install(&work.join("no-repository"), &["lodash"]);
    write(&work.join("no-repository/bun.lock"), BUN_LOCK);

    let report = clean(&sandbox, &work, "");
    assert_outcome(
        &report,
        &work,
        &[
            ("tracked", "would-delete"),
            ("untracked", UNPROVEN),
            ("directory", UNPROVEN),
            ("broken", UNPROVEN),
            ("npm", UNPROVEN),
            ("no-repository", UNPROVEN),
        ],
    );
}

/// Between the plan and the action one install gains a file and another's lockfile leaves
/// git's index: neither is still proven, so neither goes.
#[test]
fn the_proof_is_taken_again_right_before_the_deletion() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    for name in ["edited", "untracked"] {
        proven(&work.join(name));
    }
    // The plan's last question to git is G1's about the second candidate: both change once it
    // is answered.
    sandbox.fake_tool(
        "git",
        &format!(
            "'{git}' \"$@\"; s=$?\ncase \"$*\" in *untracked*node_modules*)\n\
             [ -e '{work}/edited/node_modules/notes.txt' ] || {{ echo hand-made > '{work}/edited/node_modules/notes.txt'\n\
             '{git}' -C '{work}/untracked' rm -q --cached bun.lock; }};; esac\nexit $s",
            git = which("git").display(),
            work = work.display(),
        ),
    );
    let report = clean(&sandbox, &work, "");
    let expected = [("edited", UNPROVEN), ("untracked", UNPROVEN)];
    assert_outcome(&report, &work, &expected);
    for finding in report["data"]["findings"].as_array().unwrap() {
        assert_eq!(finding["detail"], "at action time", "{finding:#}");
    }
}

/// A build writes into a package while the second proof runs: the idle check sees it.
#[test]
fn a_file_arriving_during_the_second_proof_makes_the_install_fresh() {
    let sandbox = Sandbox::new();
    let work = sandbox.path("work");
    proven(&work.join("p"));
    sandbox.fake_tool(
        "git",
        &format!(
            "'{git}' \"$@\"; s=$?\ncase \"$*\" in *bun.lock*)\n\
             [ -e '{seen}' ] && echo new > '{work}/p/node_modules/lodash/new.js'; : > '{seen}';; esac\nexit $s",
            git = which("git").display(),
            seen = sandbox.path("seen").display(),
            work = work.display(),
        ),
    );
    let report = clean(&sandbox, &work, "");
    assert_outcome(&report, &work, &[("p", "blocked:G4")]);
    let detail = report["data"]["findings"][0]["detail"].as_str().unwrap();
    assert!(detail.starts_with("at action time"), "{report:#}");
}

/// Archive removes the whole checkout, so it still wants the package manager's own signature.
#[test]
fn archive_does_not_take_a_lockfile_as_proof() {
    let sandbox = archive::project();
    let repo = sandbox.path("code/demo");
    install(&repo, &["lodash"]);
    write(&repo.join(".gitignore"), "node_modules/\n");
    write(&repo.join("bun.lock"), BUN_LOCK);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "install"]);
    git(&repo, &["push", "-q"]);
    archive::age(&repo);
    let plan = sandbox.tend_json(&["archive", "--dry-run", "--json"]);
    let entry = &plan["data"]["entries"][0];
    assert_eq!(entry["verdict"], "blocked", "{plan:#}");
    let blocker = &entry["blockers"][0];
    assert_eq!(
        blocker["path"],
        repo.join("node_modules").display().to_string(),
        "{plan:#}"
    );
    assert!(
        blocker["why"].as_str().unwrap().contains("signature"),
        "{plan:#}"
    );
}
