//! Walk contract: exactly which paths a set leaves out, and coverage from the same walk.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Coverage, Reason, WalkReport};
use crate::config::BackupSet;

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(status.status.success(), "git {args:?}: {status:?}");
}

fn walk(root: &Path, exclude: &[&str]) -> WalkReport {
    let set = BackupSet {
        name: "t".to_owned(),
        roots: vec![root.to_path_buf()],
        exclude: exclude.iter().map(|s| (*s).to_owned()).collect(),
        to: vec![],
    };
    super::walk(&set, Path::new("/nonexistent-state"))
}

fn excluded(report: &WalkReport, root: &Path) -> Vec<String> {
    let mut paths: Vec<String> = report
        .excluded
        .iter()
        .map(|e| e.path.strip_prefix(root).unwrap().display().to_string())
        .collect();
    paths.sort();
    paths
}

/// A repository exercising every keep/drop rule; returns its canonical root.
fn fixture(dir: &Path) -> PathBuf {
    let root = fs::canonicalize(dir).unwrap();
    git(&root, &["init", "-q"]);
    write(
        &root.join(".gitignore"),
        "target/\nvendor/\nbuild/\ndata/\n*.log\n.env\nscratch/\n",
    );
    write(&root.join(".resticignore"), "!.env\ndata/\nscratch/\n");
    write(&root.join("src/main.rs"), "fn main() {}");
    write(&root.join("target/debug/app"), "binary");
    write(&root.join("app.log"), "log");
    write(&root.join(".env"), "SECRET=1");
    write(&root.join("notes.tmp"), "tmp");
    // A nested repository under an ignored directory is rescued, with its own ignore files.
    write(&root.join("vendor/lib/lib.rs"), "pub fn f() {}");
    write(&root.join("vendor/lib/.gitignore"), "out/\n");
    write(&root.join("vendor/lib/out/gen.o"), "o");
    git(&root.join("vendor/lib"), &["init", "-q"]);
    write(&root.join("vendor/loose.txt"), "dropped");
    // A force-added file under an ignored directory is backed up.
    write(&root.join("build/keep.txt"), "tracked");
    write(&root.join("build/out.bin"), "generated");
    // .resticignore is the user's word: a repository under `data/` is not rescued.
    write(&root.join("data/inner/file.txt"), "x");
    git(&root.join("data/inner"), &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["add", "-f", "build/keep.txt"]);
    git(&root, &["commit", "-qm", "fixture"]);
    root
}

#[test]
fn keeps_rescued_repositories_and_tracked_files_and_drops_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path());
    let report = walk(&root, &["*.tmp"]);
    assert_eq!(
        excluded(&report, &root),
        [
            "app.log",
            "build/out.bin",
            "data",
            "notes.tmp",
            "target",
            "vendor/lib/out",
            "vendor/loose.txt",
        ],
        "errors: {:?}",
        report.errors
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let reason = |name: &str| {
        let path = root.join(name);
        report
            .excluded
            .iter()
            .find(|e| e.path == path)
            .unwrap()
            .reason
            .clone()
    };
    assert_eq!(
        reason("notes.tmp"),
        Reason::SetExclude {
            pattern: "*.tmp".to_owned()
        }
    );
    assert!(matches!(reason("data"), Reason::Resticignore { pattern, .. } if pattern == "data/"));
    assert!(matches!(reason("target"), Reason::Gitignore { pattern, .. } if pattern == "target/"));
}

#[test]
fn exclude_lines_and_gitignore_never_reach_inside_a_kept_dot_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path());
    let report = walk(&root, &["objects/", "*"]);
    // `*` drops every top-level entry except .git, which no line can exclude (D5).
    assert!(
        report
            .excluded
            .iter()
            .all(|e| e.path.file_name().unwrap() != ".git")
    );
    assert!(
        !report
            .excluded
            .iter()
            .any(|e| e.path.starts_with(root.join(".git")))
    );
}

#[test]
fn a_git_failure_backs_the_repository_up_without_its_ignore_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    write(&root.join(".git"), "gitdir: /nonexistent/worktree\n");
    write(&root.join(".gitignore"), "*.bin\n");
    write(&root.join("big.bin"), "data");
    let report = walk(&root, &[]);
    assert!(report.excluded.is_empty(), "{:?}", report.excluded);
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
}

#[test]
fn coverage_matches_the_exclusions() {
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path());
    let report = walk(&root, &[]);
    let coverage = Coverage::new([&report]);
    assert!(!coverage.covers(&root.join("target")));
    assert!(!coverage.covers(&root.join("target/debug/app")));
    assert!(
        coverage.covers(&root.join("vendor")),
        "holds a rescued repository"
    );
    assert!(coverage.covers(&root.join("build")), "holds a tracked file");
    assert!(coverage.covers(&root.join("src")));
    assert!(!coverage.covers(Path::new("/elsewhere/target")));
}

#[test]
fn coverage_now_agrees_with_a_full_walk_for_every_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path());
    write(&root.join("vendor/lib/out/deep/x.o"), "o");
    let exclude = ["*.tmp", "src/"];
    let report = walk(&root, &exclude);
    let coverage = Coverage::new([&report]);
    let set = BackupSet {
        name: "t".to_owned(),
        roots: vec![root.clone()],
        exclude: exclude.iter().map(|s| (*s).to_owned()).collect(),
        to: vec![],
    };
    let mut dirs = vec![root.clone()];
    let mut checked = 0;
    while let Some(next) = dirs.pop() {
        for entry in fs::read_dir(&next).unwrap().flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() && entry.file_name() != ".git" {
                let now = super::covered_now(std::slice::from_ref(&set), Path::new("/x"), &path);
                assert_eq!(now, coverage.covers(&path), "{}", path.display());
                checked += 1;
                dirs.push(path);
            }
        }
    }
    assert!(checked >= 10, "{checked}");
}

#[test]
fn the_exclude_file_lists_exactly_the_excluded_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path());
    let report = walk(&root, &[]);
    let text = report.exclude_file();
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    let expected: Vec<String> = [
        "app.log",
        "build/out.bin",
        "data",
        "target",
        "vendor/lib/out",
        "vendor/loose.txt",
    ]
    .iter()
    .map(|p| root.join(p).display().to_string())
    .collect();
    assert_eq!(lines, expected);
}

#[test]
fn info_exclude_patterns_are_anchored_at_the_work_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    git(&root, &["init", "-q"]);
    write(&root.join(".git/info/exclude"), "*.dat\n!/important.dat\n");
    write(&root.join("important.dat"), "keep");
    write(&root.join("cache.dat"), "drop");
    write(
        &root.join("sub/important.dat"),
        "drop: the ! line is anchored",
    );
    let report = walk(&root, &[]);
    assert_eq!(excluded(&report, &root), ["cache.dat", "sub/important.dat"]);
}

#[test]
fn an_unreadable_resticignore_turns_git_ignore_files_off_below_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    git(&root, &["init", "-q"]);
    write(&root.join(".gitignore"), "build/\n");
    write(&root.join(".resticignore"), "!build/\n");
    write(&root.join("build/firmware.bin"), "the only copy");
    let resticignore = root.join(".resticignore");
    fs::set_permissions(&resticignore, fs::Permissions::from_mode(0o000)).unwrap();
    let report = walk(&root, &[]);
    fs::set_permissions(&resticignore, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(report.excluded.is_empty(), "{:?}", report.excluded);
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
}

#[test]
fn a_byte_order_mark_does_not_cost_the_first_line() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    git(&root, &["init", "-q"]);
    write(&root.join(".gitignore"), "build/\n");
    write(&root.join(".resticignore"), "\u{feff}!build/\n");
    write(&root.join("build/firmware.bin"), "the only copy");
    let report = walk(&root, &[]);
    assert!(report.excluded.is_empty(), "{:?}", report.excluded);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}
