//! Inspect a repository without giving Git its configuration, hooks or a writable index.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

mod remote;
#[cfg(test)]
mod tests;

type Refs = BTreeMap<String, String>;

pub(super) fn origin(path: &Path) -> Result<String> {
    remote::url(&path.join(".git"))
}

pub(super) fn inspect(path: &Path, online: bool) -> Result<String> {
    let path = path.canonicalize().context("cannot resolve repository")?;
    let dir = path.join(".git");
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "not a standalone Git worktree"
    );
    for name in [
        "worktrees",
        "modules",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "index.lock",
        "HEAD.lock",
    ] {
        absent(&dir.join(name), name)?;
    }
    let url = origin(&path)?;
    let view = view(&dir)?;
    let index = dir.join("index");
    ensure!(index.symlink_metadata()?.is_file(), "invalid Git index");
    fs::copy(index, view.path().join("index")).context("cannot copy Git index")?;
    let head = text(
        command().env("GIT_DIR", view.path()),
        &["symbolic-ref", "--quiet", "HEAD"],
    )
    .context("detached or invalid HEAD")?;
    let head = head.trim_end();
    ensure!(
        head.starts_with("refs/heads/"),
        "HEAD is not a local branch"
    );
    clean(view.path(), &path)?;
    let refs = references(view.path())?;
    let tip = refs.get(head).context("unborn or missing HEAD branch")?;
    let live = online
        .then(|| remote::advertised(&url, &path))
        .transpose()?;
    verify(view.path(), &refs, live.as_ref())?;
    Ok(tip.clone())
}

fn absent(path: &Path, name: &str) -> Result<()> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => bail!("unsupported Git state: {name}"),
    }
}

fn scratch() -> Result<TempDir> {
    Ok(tempfile::Builder::new()
        .prefix("tend-git-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?)
}

/// Git has no switch for disabling repository-local config. Expose only the data
/// files needed by read-only plumbing, also for a local origin's upload-pack.
fn view(dir: &Path) -> Result<TempDir> {
    for name in [
        "commondir",
        "shallow",
        "objects/info/alternates",
        "info/grafts",
        "reftable",
    ] {
        absent(&dir.join(name), name)?;
    }
    let temp = scratch()?;
    copy_refs(&dir.join("refs"), &temp.path().join("refs"))?;
    for name in ["HEAD", "packed-refs"] {
        let source = dir.join(name);
        if name == "packed-refs" && !source.try_exists()? {
            continue;
        }
        ensure!(source.symlink_metadata()?.is_file(), "invalid Git {name}");
        fs::copy(source, temp.path().join(name))?;
    }
    // Ignore patterns only; the walk honors them too, so ignored files match on both sides.
    let exclude = dir.join("info/exclude");
    if exclude.symlink_metadata().is_ok_and(|m| m.is_file()) {
        fs::create_dir(temp.path().join("info"))?;
        fs::copy(exclude, temp.path().join("info/exclude"))?;
    }
    let objects = dir.join("objects");
    ensure!(
        objects.symlink_metadata()?.is_dir(),
        "invalid Git object directory"
    );
    symlink(objects, temp.path().join("objects"))?;
    Ok(temp)
}

fn copy_refs(source: &Path, target: &Path) -> Result<()> {
    ensure!(
        source.symlink_metadata()?.is_dir(),
        "invalid Git refs directory"
    );
    fs::create_dir(target)?;
    for entry in source.read_dir()? {
        let entry = entry?;
        let dest = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_refs(&entry.path(), &dest)?;
        } else {
            ensure!(
                entry.file_type()?.is_file()
                    && entry.path().extension().is_none_or(|ext| ext != "lock"),
                "linked or locked Git ref"
            );
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn command() -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir("/")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ]);
    cmd
}

// Diagnostics from Git can contain credentials, paths or arbitrary remote output.
fn run(cmd: &mut Command, args: &[&str]) -> Result<Vec<u8>> {
    let out = cmd.args(args).output().context("cannot start Git")?;
    ensure!(
        out.status.success() && out.stderr.is_empty(),
        "git {} failed or reported warnings",
        args[0]
    );
    Ok(out.stdout)
}

fn text(cmd: &mut Command, args: &[&str]) -> Result<String> {
    String::from_utf8(run(cmd, args)?).context("non-UTF-8 Git metadata")
}

fn clean(dir: &Path, path: &Path) -> Result<()> {
    let repo = || {
        let mut cmd = command();
        cmd.env("GIT_DIR", dir).env("GIT_WORK_TREE", path);
        cmd
    };
    let files = run(&mut repo(), &["ls-files", "-v", "--stage", "-z"])?;
    for entry in files.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        ensure!(
            entry.starts_with(b"H "),
            "unmerged, assume-unchanged or skip-worktree entry"
        );
        ensure!(!entry.starts_with(b"H 160000 "), "submodule in index");
    }
    let status = run(
        &mut repo(),
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            // `all` would also hide a staged deletion of HEAD's last gitlink.
            "--ignore-submodules=dirty",
        ],
    )?;
    // Finder writes `.DS_Store` into folders it shows. Selection checks excluded paths separately.
    let finder = |e: &[u8]| {
        e.strip_prefix(b"?? ")
            .and_then(|p| p.rsplit(|&b| b == b'/').next())
            == Some(b".DS_Store".as_slice())
    };
    ensure!(
        status.split(|&b| b == 0).all(|e| e.is_empty() || finder(e)),
        "staged, modified or untracked files"
    );
    Ok(())
}

fn references(dir: &Path) -> Result<Refs> {
    let data = text(
        command().env("GIT_DIR", dir),
        &[
            "for-each-ref",
            "--format=%(objectname) %(objecttype) %(refname) %(symref)",
        ],
    )?;
    let mut refs = Refs::new();
    // Other tools' refs, and those of other remotes, by namespace: origin does not have them.
    let mut foreign = BTreeMap::<String, usize>::new();
    for line in data.lines() {
        let mut fields = line.split(' ');
        let [Some(oid), Some(kind), Some(name), Some(target)] =
            std::array::from_fn(|_| fields.next())
        else {
            bail!("invalid Git reference");
        };
        match name {
            "refs/stash" => bail!("repository has a stash"),
            "refs/remotes/origin/HEAD" if !target.is_empty() => continue,
            _ if name.starts_with("refs/tags/") => (),
            _ if name.starts_with("refs/heads/") || name.starts_with("refs/remotes/origin/") => {
                ensure!(kind == "commit", "branch does not point to a commit");
            }
            _ => {
                let depth = 2 + usize::from(name.starts_with("refs/remotes/"));
                let namespace = name.split('/').take(depth).collect::<Vec<_>>().join("/");
                *foreign.entry(namespace).or_insert(0) += 1;
                continue;
            }
        }
        ensure!(target.is_empty(), "symbolic ref: {name}");
        refs.insert(name.to_owned(), oid.to_owned());
    }
    let foreign: Vec<_> = foreign
        .iter()
        .map(|(n, count)| format!("{n} ({count})"))
        .collect();
    ensure!(
        foreign.is_empty(),
        "local refs outside branches and tags: {}",
        foreign.join(", ")
    );
    Ok(refs)
}

fn verify(dir: &Path, refs: &Refs, live: Option<&Refs>) -> Result<()> {
    let mut roots = Vec::new();
    for (name, oid) in refs {
        if let Some(branch) = name.strip_prefix("refs/remotes/origin/") {
            if live.is_none_or(|remote| remote.get(&format!("refs/heads/{branch}")) == Some(oid)) {
                roots.push(oid.as_str());
            }
            continue;
        }
        // Git has no standard remote-tracking tags. Preview treats local tags as
        // provisional roots; apply must match their exact (possibly annotated) IDs.
        if let Some(remote) = live {
            ensure!(
                remote.get(name) == Some(oid),
                "no matching origin tip for {name}"
            );
        } else if let Some(branch) = name.strip_prefix("refs/heads/") {
            ensure!(
                refs.get(&format!("refs/remotes/origin/{branch}")) == Some(oid),
                "no matching origin tracking tip for {name}"
            );
        }
        roots.push(oid.as_str());
    }
    // Explicit roots keep stale tracking refs and reflogs from hiding local-only history.
    let mut args = vec![
        "fsck",
        "--no-progress",
        "--connectivity-only",
        "--unreachable",
        "--no-reflogs",
    ];
    args.extend(roots);
    let extra = run(command().env("GIT_DIR", dir), &args)?;
    ensure!(extra.is_empty(), "unreachable or local-only Git objects");
    Ok(())
}
