//! A marker is data, never a command. Its name determines the one sibling that may be
//! restored. Only configured destinations and full, tagged snapshot IDs are accepted.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::selection::{self, Item, Judge, Selection};
use super::{Session, git, safe_path, tree, walk_checkout};
use crate::clean::{self, OpenFiles};
use crate::config::BackupSet;
use crate::restic::{InvalidArchive, Restic};

/// Largest marker written or read back.
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    /// 1: the snapshot and the digest hold what is in the checkout; 2: its directory too.
    version: u8,
    machine: String,
    set: String,
    project: String,
    origin: String,
    head: String,
    archived_at: jiff::Timestamp,
    bytes: u64,
    logical: u64,
    digest: String,
    /// Standard artifacts left out of the archive, relative to the project: rebuild them.
    discarded: Vec<String>,
    snapshots: BTreeMap<String, String>,
}

pub(super) fn path_for(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .context("invalid project name")?;
    Ok(path.with_file_name(format!("{name}.tend")))
}

fn idle(
    path: &Path,
    after: Duration,
    omit: &BTreeSet<PathBuf>,
    progress: &mut dyn FnMut(),
) -> Result<tree::Measure> {
    let measure = tree::measure(path, true, omit, progress)?;
    ensure!(measure.idle >= after, "project changed");
    ensure_closed(path)?;
    Ok(measure)
}

fn ensure_closed(path: &Path) -> Result<()> {
    ensure!(
        OpenFiles::snapshot()
            .map_err(anyhow::Error::msg)?
            .under(path)
            .is_none(),
        "project in use"
    );
    Ok(())
}

/// The checkout as selected and measured: what every later check must still find.
struct Selected {
    omit: BTreeSet<PathBuf>,
    after: Duration,
    digest: String,
    omitted: String,
}

impl Selected {
    fn check(&self, path: &Path, progress: &mut dyn FnMut()) -> Result<()> {
        let now = idle(path, self.after, &self.omit, progress)?;
        ensure!(now.digest == self.digest, "selected files changed");
        ensure!(now.omitted == self.omitted, "discarded artifacts changed");
        Ok(())
    }
}

impl Session<'_> {
    pub(super) fn archive(
        &self,
        set: &BackupSet,
        path: &Path,
        after: Duration,
        discards: &[Item],
        judge: &Judge<'_>,
        progress: &mut dyn FnMut(),
    ) -> Result<()> {
        ensure!(!set.to.is_empty(), "no archive destination");
        let head = git::inspect(path, true)?;
        // It could not be moved, and its restored copies would stay behind as scratch.
        ensure!(
            path.symlink_metadata()?.mode() & 0o200 != 0,
            "its directory is not writable"
        );
        let omit = selection::omit(path, discards)?;
        let measure = idle(path, after, &omit, progress)?;
        // Confirm the selection after measuring, then compare fingerprints again
        // after backup and inside the private hold.
        let report = walk_checkout(set, &self.locations.state_dir, path, progress)?;
        let open = OpenFiles::snapshot().map_err(anyhow::Error::msg)?;
        let again = Selection::of(&report, path, judge, &open);
        ensure!(
            again.blockers.is_empty() && again.discards == discards,
            "selection changed since the preview"
        );
        let selected = Selected {
            omit,
            after,
            digest: measure.digest.clone(),
            omitted: measure.omitted,
        };
        let mut marker = Marker {
            version: 2,
            machine: self.config.machine.clone(),
            set: set.name.clone(),
            project: path
                .file_name()
                .and_then(|s| s.to_str())
                .context("invalid name")?
                .into(),
            origin: git::origin(path)?,
            head,
            archived_at: jiff::Timestamp::now(),
            bytes: measure.bytes,
            logical: measure.logical,
            digest: measure.digest,
            discarded: selected
                .omit
                .iter()
                // Finder metadata needs no rebuild, and many files would overflow the marker.
                .filter(|p| !selection::finder_metadata_name(p))
                .map(|p| {
                    p.to_str()
                        .map(str::to_owned)
                        .context("invalid discard name")
                })
                .collect::<Result<_>>()?,
            snapshots: BTreeMap::new(),
        };
        let dir = self.locations.state_dir.join("archives");
        fs::create_dir_all(&dir)?;
        ensure!(
            path.symlink_metadata()?.dev() == dir.metadata()?.dev(),
            "archive hold requires the same volume"
        );
        let exclude = exclude_file(&dir, discards)?;
        let source = Source {
            path,
            metadata: &measure.metadata,
            exclude: exclude.path(),
        };
        for name in &set.to {
            let dest = self
                .config
                .destination(name)
                .context("unknown destination")?;
            ensure!(
                self.state.upkeep(name)?.damaged.is_none(),
                "{name} marked damaged"
            );
            let restic = Restic::new(dest, self.locations);
            let id = marker
                .copy(&restic, &dir, &source, name, progress)
                .with_context(|| format!("archive to {name}"))?;
            marker.snapshots.insert(name.clone(), id);
        }
        ensure!(git::inspect(path, true)? == marker.head, "Git HEAD changed");
        selected
            .check(path, progress)
            .context("changed during backup")?;
        marker.retire(path, &dir, &selected, progress)
    }
}

/// Exact restic exclude lines for the discarded artifacts. A crash may leave the file; the
/// next apply sweeps it.
fn exclude_file(dir: &Path, discards: &[Item]) -> Result<NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix(".tend-exclude-")
        .tempfile_in(dir)?;
    for item in discards {
        let line = crate::walk::exact_line(&item.path).context("unnameable discard")?;
        writeln!(file, "{line}")?;
    }
    file.as_file().sync_all()?;
    Ok(file)
}

/// What a copy is made of.
struct Source<'a> {
    path: &'a Path,
    metadata: &'a str,
    exclude: &'a Path,
}

impl Marker {
    /// Record each new snapshot immediately. If a later copy fails, verify and reuse
    /// earlier IDs on retry rather than accumulating daily, unretained snapshots. The key holds
    /// the metadata too: verifying cannot tell that a copy lacks a newer extended attribute.
    fn copy(
        &self,
        restic: &Restic<'_>,
        dir: &Path,
        source: &Source<'_>,
        name: &str,
        progress: &mut dyn FnMut(),
    ) -> Result<String> {
        let key = serde_json::to_vec(&(
            &self.machine,
            &self.set,
            source.path,
            &self.digest,
            source.metadata,
            name,
        ))?;
        let checkpoint = dir.join(format!("{}.id", blake3::hash(&key)));
        progress();
        room(dir, self.logical)?;
        if checkpoint.try_exists()? {
            let id = fs::read_to_string(&checkpoint)?;
            let check = private_dir(dir)?;
            match self.verify(restic, &id, check.path(), progress) {
                Ok(_) => return Ok(id),
                Err(e) if e.is::<InvalidArchive>() => fs::remove_file(&checkpoint)?,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("verify {id} (checkpoint {})", checkpoint.display())
                    });
                }
            }
        }
        let id = restic.archive(&self.machine, source.path, source.exclude, progress)?;
        write_new(&checkpoint, id.as_bytes()).with_context(|| format!("record snapshot {id}"))?;
        progress();
        let check = private_dir(dir)?;
        self.verify(restic, &id, check.path(), progress)
            .with_context(|| format!("verify {id} (checkpoint {})", checkpoint.display()))?;
        Ok(id)
    }

    /// Restores the copy into the empty directory `scratch` and returns the verified checkout.
    fn verify(
        &self,
        restic: &Restic<'_>,
        id: &str,
        scratch: &Path,
        progress: &mut dyn FnMut(),
    ) -> Result<PathBuf> {
        room(scratch, self.logical)?;
        let checkout = scratch.join(&self.project);
        let whole = self.version > 1;
        if !whole {
            fs::DirBuilder::new().mode(0o700).create(&checkout)?;
        }
        let target = if whole { scratch } else { &checkout };
        restic.restore_archive(&self.machine, id, target, progress)?;
        let found = tree::measure(&checkout, true, &BTreeSet::new(), progress)?;
        let digest = if whole { found.digest } else { found.digest_v1 };
        ensure!(
            digest == self.digest,
            InvalidArchive("restored tree differs from source")
        );
        Ok(checkout)
    }

    /// Persist the marker before the rename. Keep an independent receipt outside the
    /// scan root so a crash, lost pointer or partial removal never hides the snapshot IDs.
    fn retire(
        &self,
        path: &Path,
        dir: &Path,
        selected: &Selected,
        progress: &mut dyn FnMut(),
    ) -> Result<()> {
        let parent = path.parent().context("missing parent")?;
        let receipt = tempfile::Builder::new()
            .prefix("receipt-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(dir)?;
        let held = receipt.path().join("checkout");
        let marker = path_for(path)?;
        let mut data = serde_json::to_vec_pretty(self)?;
        data.push(b'\n');
        ensure!(data.len() as u64 <= MAX_BYTES, "archive marker too large");
        write_new(&receipt.path().join("marker.json"), &data)?;
        write_new(
            &receipt.path().join("path"),
            path.as_os_str().as_encoded_bytes(),
        )?;
        let receipt = receipt.keep();
        File::open(dir)?.sync_all()?;
        write_new(&marker, &data)?;
        if let Err(e) = clean::hold(path, &held) {
            if fs::read(&marker)? == data {
                fs::remove_file(&marker)?;
            }
            bail!("original not moved: {e}");
        }
        let mut check = || -> Result<()> {
            File::open(&receipt)?.sync_all()?;
            File::open(parent)?.sync_all()?;
            ensure!(fs::read(&marker)? == data, "marker changed");
            // Catch descriptors carried across rename before reading any held file.
            // Neither this nor the scan after hashing is a write lock.
            ensure_closed(&held)?;
            selected
                .check(&held, progress)
                .context("held checkout changed")?;
            Ok(())
        };
        if let Err(e) = check() {
            clean::publish(&held, path)
                .with_context(|| format!("{e:#}; original held at {}", held.display()))?;
            // A marker next to a live checkout would block every later run.
            if fs::read(&marker).is_ok_and(|now| now == data) {
                fs::remove_file(&marker)?;
            }
            bail!("{e:#}; original restored");
        }
        clean::remove_verified(&held)
            .with_context(|| format!("partial removal at {}", held.display()))
    }
}

/// The cleanup lock excludes any active verification or restore. Never sweep a
/// receipt: its checkout can be the original, including edits made during the move.
pub(super) fn prepare(locations: &crate::locations::Locations) -> Result<()> {
    check_receipts(&locations.state_dir.join("archives"), None)
}

/// Restore inspects only holds for its target; only archive may sweep abandoned scratch.
fn check_receipts(dir: &Path, target: Option<&Path>) -> Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "invalid archive state directory"
    );
    for item in dir.read_dir()? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("receipt-") {
            let held = item.path().join("checkout");
            if !held.try_exists()? {
                continue;
            }
            let original = item.path().join("path");
            ensure!(
                target.is_some_and(|path| fs::read(&original)
                    .is_ok_and(|bytes| bytes != path.as_os_str().as_encoded_bytes())),
                "interrupted archive; inspect original at {}",
                held.display()
            );
        } else if target.is_none()
            && name.starts_with(".tend-exclude-")
            && item.file_type()?.is_file()
        {
            fs::remove_file(item.path())?;
        } else if target.is_none()
            && name.starts_with(".tend-archive-")
            && item.file_type()?.is_dir()
        {
            // Scratch is never the original, but do not follow a mounted replacement.
            ensure!(
                item.metadata()?.dev() == dir.metadata()?.dev(),
                "mounted staging directory"
            );
            clean::remove_verified(&item.path())?;
        }
    }
    Ok(())
}

fn room(dir: &Path, logical: u64) -> Result<()> {
    let free = crate::disk::free_bytes(dir).context("cannot measure free space")?;
    ensure!(
        free >= logical.saturating_add(1 << 30),
        "insufficient space to restore with 1 GiB reserve"
    );
    Ok(())
}

fn private_dir(parent: &Path) -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .prefix(".tend-archive-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?)
}

fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

/// Idle counts file times only; a restored project starts a fresh period.
fn fresh(checkout: &Path) -> Result<()> {
    File::open(checkout.join(".git/HEAD"))?.set_modified(std::time::SystemTime::now())?;
    Ok(())
}

/// Whether the regular file at `path` is a marker: all that leads to an archived project. One that
/// cannot be read may be.
pub fn is_marker(path: &Path, meta: &fs::Metadata) -> bool {
    path.extension().is_some_and(|s| s == "tend")
        && meta.len() <= MAX_BYTES
        && fs::read(path).map_or(true, |text| serde_json::from_slice::<Marker>(&text).is_ok())
}

/// Restore from the first intact copy. A failed trial never touches the final path.
pub fn restore(session: &Session<'_>, input: &Path) -> Result<PathBuf> {
    let _lock = session.state.lock_clean()?;
    let meta = input.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_BYTES && input.extension().is_some_and(|s| s == "tend"),
        "expected a regular .tend marker"
    );
    let path = input.canonicalize()?;
    let original = fs::read(&path)?;
    let marker: Marker = serde_json::from_slice(&original)?;
    let target = path.with_extension("");
    ensure!(
        matches!(marker.version, 1 | 2) && marker.machine == session.config.machine,
        "unsupported marker or wrong machine"
    );
    ensure!(
        target.file_name().and_then(|n| n.to_str()) == Some(&marker.project)
            && path_for(&target)? == path,
        "marker name mismatch"
    );
    let set = session
        .config
        .set(&marker.set)
        .context("unknown backup set")?;
    safe_path(
        set,
        &clean::protected(session.config, session.locations),
        &target,
    )?;
    ensure!(
        !target.try_exists()?,
        "refusing to overwrite {}",
        target.display()
    );
    let parent = path.parent().context("missing parent")?;
    let dir = session.locations.state_dir.join("archives");
    check_receipts(&dir, Some(&target))?;
    fs::create_dir_all(&dir)?;
    ensure!(
        dir.metadata()?.dev() == parent.metadata()?.dev(),
        "restore requires state on the same volume"
    );
    let mut errors = Vec::new();
    for name in &set.to {
        let Some(id) = marker.snapshots.get(name) else {
            continue;
        };
        let attempt = || -> Result<_> {
            let _lock = session.state.lock_destination(name)?;
            let dest = session
                .config
                .destination(name)
                .context("unknown destination")?;
            let temp = private_dir(&dir)?;
            let checkout = marker.verify(
                &Restic::new(dest, session.locations),
                id,
                temp.path(),
                &mut || {},
            )?;
            Ok((temp, checkout))
        };
        match attempt() {
            Err(e) => errors.push(format!("{name}: {e:#}")),
            Ok((_temp, checkout)) => {
                fresh(&checkout)?;
                clean::publish(&checkout, &target)?;
                finish_restore(parent, &path, &meta, &original).with_context(|| {
                    format!(
                        "checkout restored at {}; could not finish marker cleanup",
                        target.display()
                    )
                })?;
                return Ok(target);
            }
        }
    }
    bail!("no usable archive copy: {}", errors.join("; "))
}

fn finish_restore(
    parent: &Path,
    marker: &Path,
    meta: &fs::Metadata,
    original: &[u8],
) -> Result<()> {
    let directory = File::open(parent)?;
    directory.sync_all()?;
    let current = marker.symlink_metadata()?;
    ensure!(
        current.ino() == meta.ino() && current.dev() == meta.dev() && fs::read(marker)? == original,
        "marker replaced; left in place"
    );
    fs::remove_file(marker)?;
    directory.sync_all()?;
    Ok(())
}
