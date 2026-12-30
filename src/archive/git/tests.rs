use super::*;
use tempfile::TempDir;

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH"))
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
        .args(args)
        .output()
        .expect("run git");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .expect("git output")
        .trim()
        .to_owned()
}

fn fixture() -> TempDir {
    let root = scratch().expect("sandbox");
    let p = root.path();
    git(p, &["init", "-b", "main"]);
    fs::write(p.join(".gitignore"), "ignored\n").expect("ignore file");
    git(p, &["add", ".gitignore"]);
    git(p, &["commit", "-m", "initial"]);
    git(
        p,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
    );
    git(p, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    root
}

#[test]
fn requires_every_branch_and_a_clean_tree() {
    let root = fixture();
    let p = root.path();
    let head = git(p, &["rev-parse", "HEAD"]);
    assert_eq!(inspect(p, false).expect("clean"), head);
    git(p, &["branch", "side"]);
    assert!(inspect(p, false).is_err());
    git(p, &["update-ref", "refs/remotes/origin/side", "HEAD"]);
    assert_eq!(inspect(p, false).expect("both pushed"), head);
    fs::write(p.join("ignored"), "archived with the tree").expect("ignored file");
    fs::write(p.join(".DS_Store"), "finder").expect("finder metadata");
    assert_eq!(inspect(p, false).expect("ignored and Finder files"), head);
    fs::write(p.join("draft"), "unpushed").expect("untracked file");
    assert!(inspect(p, false).is_err());
}

#[test]
fn online_reads_live_origin_and_compares_annotated_tag_objects() {
    let root = fixture();
    let p = root.path();
    let remote = scratch().expect("origin");
    let url = remote.path().to_str().expect("path");
    git(p, &["init", "--bare", url]);
    git(p, &["remote", "set-url", "origin", url]);
    git(p, &["push", "-u", "origin", "main"]);
    assert_eq!(origin(p).expect("origin"), url);
    let head = git(p, &["rev-parse", "HEAD"]);
    assert_eq!(inspect(p, true).expect("pushed"), head);
    git(p, &["tag", "-a", "v1", "-m", "release"]);
    assert_eq!(inspect(p, false).expect("preview includes tags"), head);
    assert!(inspect(p, true).is_err());
    git(p, &["push", "origin", "v1"]);
    git(p, &["pack-refs", "--all"]);
    assert_eq!(inspect(p, true).expect("pushed tag"), head);
    git(remote.path(), &["update-ref", "refs/tags/v1", &head]);
    assert!(inspect(p, true).is_err());
    git(p, &["tag", "-d", "v1"]);
    git(remote.path(), &["update-ref", "-d", "refs/heads/main"]);
    assert!(inspect(p, true).is_err());
}

#[test]
fn clone_with_symbolic_origin_head_packed_refs_and_tag_only_history() {
    let source = fixture();
    let p = source.path();
    git(p, &["commit", "--allow-empty", "-m", "release"]);
    git(p, &["tag", "-a", "release", "-m", "tag-only history"]);
    git(p, &["reset", "--hard", "HEAD^"]);
    git(p, &["branch", "side"]);
    let clone = scratch().expect("clone");
    let dest = clone.path();
    git(
        dest,
        &["clone", "--no-local", p.to_str().expect("path"), "."],
    );
    let head = git(p, &["rev-parse", "HEAD"]);
    assert_eq!(
        git(dest, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/main"
    );
    assert_eq!(inspect(dest, false).expect("preview"), head);
    assert_eq!(inspect(dest, true).expect("live"), head);
}

#[test]
fn rejects_detached_stashed_hidden_and_reflog_only_work() {
    let root = fixture();
    let p = root.path();
    git(p, &["switch", "--detach"]);
    assert!(inspect(p, false).is_err());
    git(p, &["switch", "main"]);
    git(p, &["update-index", "--assume-unchanged", ".gitignore"]);
    assert!(inspect(p, false).is_err());
    git(p, &["update-index", "--no-assume-unchanged", ".gitignore"]);
    git(p, &["commit", "--allow-empty", "-m", "local"]);
    git(p, &["reset", "--hard", "HEAD^"]);
    assert!(
        inspect(p, false)
            .expect_err("reflog")
            .to_string()
            .contains("local-only")
    );
    fs::write(p.join(".gitignore"), "changed").expect("change");
    git(p, &["stash"]);
    assert!(
        inspect(p, false)
            .expect_err("stash")
            .to_string()
            .contains("stash")
    );
}

#[test]
fn rejects_linked_worktrees_and_gitlinks() {
    let root = fixture();
    let p = root.path();
    let other = scratch().expect("worktree");
    let path = other.path().to_str().expect("path");
    git(p, &["worktree", "add", "--detach", path]);
    assert!(inspect(other.path(), false).is_err());
    assert!(
        inspect(p, false)
            .expect_err("linked")
            .to_string()
            .contains("worktrees")
    );
    git(p, &["worktree", "remove", path]);
    inspect(p, false).expect("no linked worktrees remain");
    let head = git(p, &["rev-parse", "HEAD"]);
    git(
        p,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            &head,
            "module",
        ],
    );
    assert!(
        inspect(p, false)
            .expect_err("gitlink")
            .to_string()
            .contains("submodule")
    );
    git(p, &["commit", "-m", "module"]);
    git(p, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(p, &["update-index", "--force-remove", "module"]);
    assert!(
        inspect(p, false)
            .expect_err("staged gitlink deletion")
            .to_string()
            .contains("staged")
    );
}

#[test]
fn never_executes_local_config_or_discloses_credentials() {
    let root = fixture();
    let p = root.path();
    let index = p.join(".git/index");
    let before = fs::metadata(&index)
        .expect("index")
        .modified()
        .expect("mtime");
    git(p, &["config", "core.fsmonitor", "touch marker; false"]);
    git(p, &["config", "filter.trap.clean", "touch marker; cat"]);
    git(p, &["config", "diff.external", "touch marker; false"]);
    git(p, &["config", "diff.trap.textconv", "touch marker; cat"]);
    fs::write(p.join(".git/info/attributes"), "* filter=trap diff=trap\n").expect("attrs");
    inspect(p, false).expect("no helpers");
    assert!(!p.join("marker").exists());
    assert_eq!(
        before,
        fs::metadata(index)
            .expect("index")
            .modified()
            .expect("mtime")
    );
    fs::write(p.join(".gitignore"), "changed\n").expect("dirty tracked file");
    assert!(inspect(p, false).is_err());
    assert!(!p.join("marker").exists());
    for url in [
        "https://secret@example.org/repo",
        "https://example.org/repo?secret",
        "ext::touch marker",
        "file:///tmp/secret",
    ] {
        git(p, &["remote", "set-url", "origin", url]);
        let error = inspect(p, true).expect_err("unsafe URL");
        assert!(!format!("{error:#}").contains("secret"));
        assert!(origin(p).is_err());
        assert!(!p.join("marker").exists());
    }
}

#[test]
fn refs_of_other_tools_are_refused_by_namespace_and_count() {
    let root = fixture();
    let p = root.path();
    let commit = git(p, &["commit-tree", "HEAD^{tree}", "-m", "checkpoint"]);
    git(p, &["update-ref", "refs/tool/checkpoints/1", &commit]);
    git(p, &["update-ref", "refs/tool/checkpoints/2", "HEAD"]);
    git(p, &["update-ref", "refs/other", "HEAD"]);
    let error = inspect(p, false).expect_err("local-only refs");
    assert_eq!(
        error.to_string(),
        "local refs outside branches and tags: refs/other (1), refs/tool (2)"
    );
}
