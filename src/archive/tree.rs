//! Inspect whole work trees, never following links. The fingerprint covers the same
//! paths, types, permissions, bytes and symlink targets on both sides of a restore, and the
//! permissions of the work tree's own directory.
//! Discarded paths stay out of it. Their names, types, sizes, times and inodes get a separate
//! fingerprint to detect changes between selection and removal.
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Result, ensure};
use blake3::Hasher;

pub(super) struct Measure {
    /// Allocated bytes of the whole tree, omitted subtrees included.
    pub bytes: u64,
    /// File bytes outside omitted subtrees: what a restore writes.
    pub logical: u64,
    pub idle: Duration,
    /// Everything outside omitted subtrees, contents included when measured with contents.
    pub digest: String,
    /// [`Self::digest`] without the directory itself, as version 1 markers recorded it.
    pub digest_v1: String,
    /// Metadata of the directory and everything outside omitted subtrees. Status times are in it,
    /// so it changes with an extended attribute, which `digest` does not see.
    pub metadata: String,
    /// Metadata of everything inside omitted subtrees.
    pub omitted: String,
}

fn field(hash: &mut Hasher, bytes: &[u8]) {
    hash.update(&bytes.len().to_le_bytes());
    hash.update(bytes);
}

fn sorted_paths(dir: &Path, progress: &mut dyn FnMut()) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        paths.push(entry?.path());
        progress();
    }
    paths.sort_unstable();
    Ok(paths)
}

/// The preview needs only metadata. On apply hash every selected file, including the Git
/// database. `omit` holds paths relative to `root`; each must exist. `progress` is
/// called for every entry and every chunk hashed, never on a timer.
pub(super) fn measure(
    root: &Path,
    contents: bool,
    omit: &BTreeSet<PathBuf>,
    progress: &mut dyn FnMut(),
) -> Result<Measure> {
    let mut hash = Hasher::new();
    let mut metadata = Hasher::new();
    let mut omitted = Hasher::new();
    let top = root.symlink_metadata()?;
    ensure!(
        top.is_dir() && top.uid() == rustix::process::geteuid().as_raw(),
        "not an owned directory"
    );
    fingerprint(&mut metadata, Path::new(""), &top);
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut bytes = 0;
    let mut logical = 0u64;
    let mut found = 0;
    let mut pending = vec![(root.to_owned(), false)];
    while let Some((dir, inside)) = pending.pop() {
        for path in sorted_paths(&dir, progress)? {
            progress();
            let rel = path.strip_prefix(root)?;
            let meta = path.symlink_metadata()?;
            ensure_plain(rel, &meta, &top)?;
            // Files, not directories: removing a build directory (tend's own cleanup)
            // changes its parent's mtime but is not work on the project.
            if !meta.is_dir() {
                newest = newest.max(meta.modified()?);
            }
            bytes += meta.blocks() * 512;
            let starts = !inside && omit.contains(rel);
            if inside || starts {
                ensure!(
                    !starts || discard_type_matches(rel, &meta),
                    "discarded path has the wrong type"
                );
                found += usize::from(starts);
                fingerprint(&mut omitted, rel, &meta);
                if meta.is_dir() {
                    pending.push((path, true));
                }
                continue;
            }
            fingerprint(&mut metadata, rel, &meta);
            field(&mut hash, rel.as_os_str().as_encoded_bytes());
            // macOS gives a restored symlink umask-dependent permission bits.
            let mode = if meta.is_symlink() {
                meta.mode() & 0o170_000 // S_IFMT: the type bits only
            } else {
                meta.mode()
            };
            hash.update(&mode.to_le_bytes());
            if meta.is_dir() {
                pending.push((path, false));
            } else if meta.is_symlink() {
                ensure!(!rel.starts_with(".git"), "symlink in Git metadata");
                field(
                    &mut hash,
                    fs::read_link(path)?.as_os_str().as_encoded_bytes(),
                );
            } else {
                ensure!(meta.is_file(), "special file");
                logical = logical.saturating_add(meta.len());
                if contents {
                    hash.update(&meta.len().to_le_bytes());
                    hash_file(&path, &meta, &mut hash, progress)?;
                }
            }
        }
    }
    ensure!(found == omit.len(), "an omitted path is missing");
    let digest_v1 = hash.finalize().to_hex().to_string();
    hash.update(&top.mode().to_le_bytes());
    Ok(Measure {
        bytes,
        logical,
        idle: SystemTime::now().duration_since(newest).unwrap_or_default(),
        digest: hash.finalize().to_hex().to_string(),
        digest_v1,
        metadata: metadata.finalize().to_hex().to_string(),
        omitted: omitted.finalize().to_hex().to_string(),
    })
}

/// Refuses what neither an archive nor a discard may hold.
fn ensure_plain(rel: &Path, meta: &fs::Metadata, top: &fs::Metadata) -> Result<()> {
    ensure!(meta.dev() == top.dev(), "nested filesystem");
    ensure!(meta.uid() == top.uid(), "mixed ownership");
    ensure!(
        rel.file_name().is_none_or(|n| n != ".git") || rel == Path::new(".git"),
        "nested repository"
    );
    ensure!(
        rel.extension().is_none_or(|s| s != "tend"),
        "contains an archive marker"
    );
    Ok(())
}

fn discard_type_matches(path: &Path, meta: &fs::Metadata) -> bool {
    if super::selection::finder_metadata_name(path) {
        meta.is_file()
    } else {
        meta.is_dir()
    }
}

/// Metadata only, so it is cheap for discarded contents, which can be large and are never read.
fn fingerprint(hash: &mut Hasher, rel: &Path, meta: &fs::Metadata) {
    field(hash, rel.as_os_str().as_encoded_bytes());
    for value in [
        u64::from(meta.mode()),
        meta.len(),
        meta.ino(),
        meta.mtime().cast_unsigned(),
        meta.mtime_nsec().cast_unsigned(),
        meta.ctime().cast_unsigned(),
        meta.ctime_nsec().cast_unsigned(),
    ] {
        hash.update(&value.to_le_bytes());
    }
}

fn hash_file(
    path: &Path,
    meta: &fs::Metadata,
    hash: &mut Hasher,
    progress: &mut dyn FnMut(),
) -> Result<()> {
    let mut file = File::open(path)?;
    let opened = file.metadata()?;
    ensure!(
        opened.ino() == meta.ino() && opened.dev() == meta.dev(),
        "file replaced"
    );
    let mut bytes = 0;
    let mut buf = [0; 16384];
    loop {
        let count = file.read(&mut buf)?;
        if count == 0 {
            break;
        }
        hash.update(&buf[..count]);
        bytes += count as u64;
        progress();
    }
    ensure!(bytes == meta.len(), "file changed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;

    use super::measure;

    #[test]
    fn omitted_subtrees_leave_the_digest_but_any_change_in_them_is_seen() {
        let temp = tempfile::tempdir().unwrap();
        let (full, selected) = (temp.path().join("full"), temp.path().join("selected"));
        for root in [&full, &selected] {
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        }
        fs::create_dir_all(full.join("target/debug")).unwrap();
        fs::write(full.join("target/debug/app"), "binary").unwrap();
        let omit = BTreeSet::from([PathBuf::from("target")]);
        let before = measure(&full, true, &omit, &mut || {}).unwrap();
        let restored = measure(&selected, true, &BTreeSet::new(), &mut || {}).unwrap();
        assert_eq!(before.digest, restored.digest);
        assert!(
            before.logical
                < measure(&full, true, &BTreeSet::new(), &mut || {})
                    .unwrap()
                    .logical
        );
        fs::write(full.join("target/debug/new"), "appeared after selection").unwrap();
        let after = measure(&full, true, &omit, &mut || {}).unwrap();
        assert_eq!(after.digest, before.digest);
        assert_ne!(after.omitted, before.omitted);
        fs::remove_dir_all(full.join("target")).unwrap();
        assert!(
            measure(&full, true, &omit, &mut || {}).is_err(),
            "a vanished omission"
        );
    }

    #[test]
    fn a_metadata_only_measure_reports_progress_for_every_entry() {
        let temp = tempfile::tempdir().unwrap();
        for i in 0..30 {
            fs::create_dir_all(temp.path().join(format!("d{i}"))).unwrap();
            fs::write(temp.path().join(format!("d{i}/f")), "x").unwrap();
        }
        let mut ticks = 0;
        measure(temp.path(), false, &BTreeSet::new(), &mut || ticks += 1).unwrap();
        assert!(
            ticks >= 120,
            "enumeration and metadata for 60 entries: {ticks}"
        );
    }
}
