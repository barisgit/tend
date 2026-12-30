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

fn set(root: &Path, exclude: &[&str], keep: &[&str]) -> BackupSet {
    let lines = |lines: &[&str]| lines.iter().map(|s| (*s).to_owned()).collect();
    BackupSet {
        name: "t".to_owned(),
        roots: vec![root.to_path_buf()],
        written: vec![root.to_path_buf()],
        archive_after: None,
        exclude: lines(exclude),
        keep: lines(keep),
        to: vec![],
    }
}

fn walk(root: &Path, exclude: &[&str]) -> WalkReport {
    super::walk(&set(root, exclude, &[]), Path::new("/nonexistent-state"))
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
    // `*` drops every top-level entry except .git, which no line can exclude.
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
    let set = set(&root, &exclude, &[]);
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
    assert_eq!(report.fell_back.as_ref(), report.errors.first());
}

/// It may re-include what an outer `.resticignore` drops; the set's own `exclude` it never could.
#[test]
fn an_unreadable_resticignore_stops_the_ones_above_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    write(&root.join(".resticignore"), "*.db\n");
    write(&root.join("outer.db"), "dropped");
    write(&root.join("app/.resticignore/not-a-file"), "");
    write(&root.join("app/data/only.db"), "maybe re-included");
    write(&root.join("app/data/a.log"), "dropped by the set");
    git(&root.join("app/data"), &["init", "-q"]);
    write(&root.join("app/data/.git/info/exclude"), "only.db\n");
    let report = walk(&root, &["*.log"]);
    assert_eq!(excluded(&report, &root), ["app/data/a.log", "outer.db"]);
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
}

/// Also inside a directory git ignores, which would otherwise fold into one exclusion.
#[test]
fn an_unreadable_resticignore_keeps_what_lies_below_it_in_an_ignored_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    git(&root, &["init", "-q"]);
    write(&root.join(".gitignore"), "app/\n");
    write(&root.join("app/build.o"), "dropped");
    write(&root.join("app/config/.resticignore/not-a-file"), "");
    write(&root.join("app/config/only.db"), "maybe re-included");
    write(&root.join("app/config/a.log"), "dropped by the set");
    let report = walk(&root, &["*.log"]);
    assert_eq!(
        excluded(&report, &root),
        ["app/build.o", "app/config/a.log"]
    );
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

#[test]
fn keep_lines_rescue_what_git_ignores_but_never_what_the_set_drops() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    git(&root, &["init", "-q"]);
    write(&root.join(".gitignore"), ".env*\nsecret/\n");
    write(&root.join(".env"), "kept");
    write(&root.join("app/.env.local"), "kept");
    write(&root.join("secret/.env"), "inside an ignored directory");
    write(&root.join("dropped/.env"), "set exclude");
    write(&root.join("deeper/.resticignore"), ".env\n");
    write(&root.join("deeper/.env"), "resticignore drop");
    let report = super::walk(
        &set(&root, &["dropped/.env"], &[".env", ".env.*"]),
        Path::new("/nonexistent-state"),
    );
    assert_eq!(
        excluded(&report, &root),
        ["deeper/.env", "dropped/.env", "secret"]
    );
    assert_eq!(
        excluded(&walk(&root, &[]), &root),
        [
            ".env",
            "app/.env.local",
            "deeper/.env",
            "dropped/.env",
            "secret"
        ],
        "keep is opt-in"
    );
}

#[test]
fn a_walk_under_one_kept_directory_agrees_with_the_full_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path());
    write(&root.join("vendor/lib/out/deep/x.o"), "o");
    write(&root.join("vendor/lib/.DS_Store"), "finder");
    let set = set(&root, &["*.tmp", ".DS_Store"], &[]);
    let state = Path::new("/nonexistent-state");
    let full = super::walk(&set, state);
    let coverage = Coverage::new([&full]);
    let under = |report: &WalkReport, dir: &Path| {
        let mut paths: Vec<_> = report
            .excluded
            .iter()
            .filter(|e| e.path.starts_with(dir) && e.path != dir)
            .map(|e| (e.path.clone(), e.reason.clone()))
            .collect();
        paths.sort_by(|a, b| a.0.cmp(&b.0));
        paths
    };
    let mut dirs = vec![root.clone()];
    let mut checked = 0;
    while let Some(next) = dirs.pop() {
        if coverage.covers(&next) && !full.excluded.iter().any(|e| e.path == next) {
            let part = super::walk_under(&set, state, &next, &mut || {});
            assert!(part.errors.is_empty(), "{:?}", part.errors);
            assert_eq!(
                under(&part, &next),
                under(&full, &next),
                "{}",
                next.display()
            );
            checked += 1;
        }
        for entry in fs::read_dir(&next).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() && entry.file_name() != ".git" {
                dirs.push(entry.path());
            }
        }
    }
    assert!(checked >= 5, "{checked}");
    let excluded = super::walk_under(&set, state, &root.join("data/inner"), &mut || {});
    assert!(
        !excluded.errors.is_empty(),
        "a dropped directory is no selection"
    );
}

#[test]
fn a_walk_reports_progress_for_every_entry_it_reads_or_measures() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for i in 0..40 {
        write(&root.join(format!("src/f{i}")), "kept");
        write(&root.join(format!("cache/c{i}")), "dropped and measured");
    }
    let set = set(&root, &["cache"], &[]);
    let state = Path::new("/nonexistent-state");
    let mut ticks = 0;
    let full = super::walk_with_progress(&set, state, &mut || ticks += 1);
    assert_eq!(excluded(&full, &root), ["cache"]);
    assert!(full.entries >= 40, "{}", full.entries);
    assert!(
        ticks >= 2 * full.entries + 40,
        "{ticks} ticks for {} entries and 40 measured",
        full.entries
    );
    let mut ticks = 0;
    let part = super::walk_under(&set, state, &root.join("src"), &mut || ticks += 1);
    assert!(part.errors.is_empty(), "{:?}", part.errors);
    assert!(ticks >= 80 && ticks >= 2 * part.entries, "{ticks}");
}

/// History and working trees are sampled apart: neither crowds the other out, however many
/// files it has. A dropped repository's `.git` and what a symlink inside one points at are
/// not backed up, so never drawn.
#[test]
fn a_sample_draws_from_git_directories_beside_the_working_trees() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("elsewhere/file"), "x");
    write(&root.join("repo/only.txt"), "x");
    git(&root.join("repo"), &["init", "-q", "--template="]);
    for n in 0..100 {
        write(&root.join(format!("repo/.git/objects/{n}/blob")), "x");
    }
    std::os::unix::fs::symlink(outside.path(), root.join("repo/.git/link")).unwrap();
    git(&root, &["init", "-q", "dropped"]);

    let draw = |count| {
        let everything = Box::new(|_: &Path, _: &fs::Metadata| true);
        let set = set(&root, &["dropped/"], &[]);
        let state = Path::new("/nonexistent-state");
        super::sample(&set, state, count, everything, &mut || {})
    };
    let few = draw(30);
    let only = root.join("repo/only.txt");
    assert_eq!(few.len(), 31, "{few:?}");
    assert!(few.contains(&only), "{few:?}");
    let in_git = root.join("repo/.git");
    assert!(few.iter().all(|p| *p == only || p.starts_with(&in_git)));

    let all = draw(1000);
    assert!(all.contains(&in_git.join("HEAD")), "{all:?}");
    assert!(!all.iter().any(|p| p.starts_with(in_git.join("link"))));
    assert!(!all.iter().any(|p| p.starts_with(root.join("dropped"))));
}

/// Coverage, coverage at action time and the drill's sample know a file that git tracks under
/// another case as the walk does.
#[test]
fn a_file_tracked_under_another_case_is_kept_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    git(&root, &["init", "-q"]);
    write(&root.join("Gen/a.txt"), "tracked");
    git(&root, &["add", "Gen/a.txt"]);
    fs::rename(root.join("Gen"), root.join("aside")).unwrap();
    fs::rename(root.join("aside"), root.join("gen")).unwrap();
    write(&root.join("gen/out.bin"), "generated");
    write(&root.join(".gitignore"), "gen/\n");
    let set = set(&root, &[], &[]);
    let state = Path::new("/nonexistent-state");
    let report = super::walk(&set, state);
    assert_eq!(excluded(&report, &root), ["gen/out.bin"]);
    let gen_dir = root.join("gen");
    assert!(Coverage::new([&report]).covers(&gen_dir));
    assert!(super::covered_now(
        std::slice::from_ref(&set),
        state,
        &gen_dir
    ));
    let drawn = super::sample(&set, state, 30, Box::new(|_, _| true), &mut || {});
    assert!(drawn.contains(&gen_dir.join("a.txt")), "{drawn:?}");
    assert!(!drawn.contains(&gen_dir.join("out.bin")), "{drawn:?}");
}
