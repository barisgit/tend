//! Engine guards, independent of any rule: rules cannot add, skip or weaken
//! them. G1 path invariants, G3 busy (`lsof`), G4 idle. Every failure to check blocks.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use unicode_normalization::UnicodeNormalization as _;

use super::scan::Candidate;
use crate::locations::canonical;
use crate::walk;

/// A candidate must be untouched this long (G4).
pub const IDLE: Duration = Duration::from_hours(24);

/// Paths G1 never lets a candidate be, contain or lie inside. Protect both the configured
/// path and its canonical target so retiring a checkout cannot break a symlink to a key.
pub struct Protected {
    pub home: PathBuf,
    /// Set and rule roots: a candidate may not be one or an ancestor of one.
    pub roots: Vec<PathBuf>,
    /// Quarantine, state, config, password files and local restic repositories.
    pub own: Vec<PathBuf>,
    /// Device of the quarantine: a rename into it works only on the same filesystem.
    pub quarantine_dev: Option<u64>,
}

impl Protected {
    pub fn new(
        home: &Path,
        roots: impl IntoIterator<Item = PathBuf>,
        quarantine: &Path,
        own: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        let quarantine = canonical(quarantine);
        let quarantine_dev = quarantine
            .ancestors()
            .find_map(|dir| dir.symlink_metadata().ok())
            .map(|meta| meta.dev());
        Self {
            home: canonical(home),
            roots: roots.into_iter().map(|r| canonical(&r)).collect(),
            own: std::iter::once(quarantine)
                .chain(own.into_iter().flat_map(|path| [canonical(&path), path]))
                .collect(),
            quarantine_dev,
        }
    }
}

/// G1: path invariants. `Err` carries why the path is refused. tend's own paths (the
/// quarantine, state, config, repositories) are refused first and without exception.
pub fn g1(candidate: &Candidate, protected: &Protected) -> Result<(), String> {
    let path = &candidate.path;
    if let Some(own) = protected
        .own
        .iter()
        .find(|o| o.starts_with(path) || path.starts_with(o))
    {
        return Err(format!("overlaps tend's {}", own.display()));
    }
    if !path.is_absolute() || protected.home.starts_with(path) {
        return Err("is the home directory or one of its ancestors".to_owned());
    }
    let meta = path
        .symlink_metadata()
        .map_err(|e| format!("cannot stat: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err("is a symlink".to_owned());
    }
    if protected.quarantine_dev != Some(meta.dev()) {
        return Err("lies on another filesystem than tend's quarantine".to_owned());
    }
    if let Some(root) = protected.roots.iter().find(|r| r.starts_with(path)) {
        return Err(format!("is or contains root {}", root.display()));
    }
    if path
        .components()
        .any(|c| c == Component::Normal(".git".as_ref()))
    {
        return Err("lies inside a .git directory".to_owned());
    }
    if candidate.measure.contains_git {
        return Err("contains a .git entry (a repository)".to_owned());
    }
    if candidate.measure.unreadable > 0 {
        let count = candidate.measure.unreadable;
        return Err(format!("{count} entries inside could not be read"));
    }
    tracked_files(path)
}

/// Fails when git tracks any file at or under `path`, or when git cannot say.
pub(crate) fn tracked_files(path: &Path) -> Result<(), String> {
    match tracked(path)?.len() {
        0 => Ok(()),
        count => Err(format!("holds {count} git-tracked file(s)")),
    }
}

/// Whether git tracks the file `path` itself, under exactly this spelling.
pub(super) fn is_tracked(path: &Path) -> Result<bool, String> {
    Ok(tracked(path)?.iter().any(|file| file == path))
}

/// The files git tracks at or under `path`; none outside a work tree.
///
/// The pathspec is relative to the work tree and literal, so glob characters in names match
/// only themselves, and ignores ASCII case: on a case-insensitive filesystem an index entry
/// under `Build/` is a file in `build/`. On a case-sensitive one that finds too much, which
/// only refuses more. git compares bytes, while a name on disk and its index entry may differ in
/// Unicode normalisation (macOS writes NFD; an index entry made with `core.precomposeunicode`
/// is NFC, one made on Linux keeps whatever bytes it had). With precomposition off, so git
/// leaves argv alone, the path is asked under its original, NFC and NFD spellings.
fn tracked(path: &Path) -> Result<Vec<PathBuf>, String> {
    let Some(work_tree) = path
        .ancestors()
        .skip(1)
        .find(|dir| dir.join(".git").symlink_metadata().is_ok())
    else {
        return Ok(Vec::new());
    };
    let relative = path
        .strip_prefix(work_tree)
        .map_err(|e| format!("cannot place in {}: {e}", work_tree.display()))?;
    let pathspecs = spellings(relative.as_os_str()).into_iter().map(|name| {
        let mut pathspec = OsString::from(":(literal,icase)");
        pathspec.push(name);
        pathspec
    });
    let output = walk::git(work_tree)
        // The environment may switch pathspec magic off.
        .args([
            "--no-literal-pathspecs",
            "-c",
            "core.precomposeunicode=false",
        ])
        .args(["ls-files", "-z", "--"])
        .args(pathspecs)
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| work_tree.join(OsStr::from_bytes(name)))
        .collect())
}

/// `name` as given, plus its NFC and NFD forms when they differ.
fn spellings(name: &OsStr) -> Vec<OsString> {
    let mut all = vec![name.to_owned()];
    if let Some(text) = name.to_str() {
        for form in [text.nfc().collect::<String>(), text.nfd().collect()] {
            let form = OsString::from(form);
            if !all.contains(&form) {
                all.push(form);
            }
        }
    }
    all
}

/// Open files and working directories of every process, from one `lsof` per pass.
pub struct OpenFiles {
    /// Names, with control characters as [`caret`] writes them.
    files: Vec<PathBuf>,
    cwds: Vec<PathBuf>,
    /// Device and inode of each, for a file opened under another name.
    nodes: HashSet<(u64, u64)>,
}

impl OpenFiles {
    /// Runs `lsof`; `Err` means every candidate counts as busy.
    pub fn snapshot() -> Result<Self, String> {
        let output = Command::new("lsof")
            .args(["-nP", "-w", "-F", "fnDi"])
            .output()
            .map_err(|e| format!("cannot run lsof: {e}"))?;
        if !output.status.success() || output.stdout.is_empty() {
            return Err(format!(
                "lsof listing unavailable or incomplete ({})",
                output.status
            ));
        }
        let mut open = Self {
            files: Vec::new(),
            cwds: Vec::new(),
            nodes: HashSet::new(),
        };
        let (mut cwd, mut dev) = (false, None);
        for line in output.stdout.split(|&b| b == b'\n') {
            match line.split_first() {
                Some((b'f', fd)) => (cwd, dev) = (fd == b"cwd", None),
                Some((b'D', number)) => {
                    let hex = std::str::from_utf8(number).ok();
                    let hex = hex.and_then(|text| text.strip_prefix("0x"));
                    dev = hex.and_then(|text| u64::from_str_radix(text, 16).ok());
                }
                Some((b'i', number)) => {
                    let ino = std::str::from_utf8(number).ok();
                    open.nodes
                        .extend(dev.zip(ino.and_then(|text| text.parse().ok())));
                }
                Some((b'n', name)) if name.first() == Some(&b'/') => {
                    let path = caret(&unescape(name));
                    if cwd {
                        open.cwds.push(path);
                    } else {
                        open.files.push(path);
                    }
                }
                _ => {}
            }
        }
        Ok(open)
    }

    /// An open file or working directory at or under `path`.
    pub fn under(&self, path: &Path) -> Option<&Path> {
        let path = caret(path.as_os_str().as_bytes());
        self.files
            .iter()
            .chain(&self.cwds)
            .find(|f| f.starts_with(&path))
            .map(PathBuf::as_path)
    }

    /// Whether a process has the file or directory `meta` describes open, under any name.
    pub fn has(&self, meta: &Metadata) -> bool {
        self.nodes.contains(&(meta.dev(), meta.ino()))
    }

    /// Whether one of `inodes` on `dev` is open, under any name.
    pub fn has_any(&self, dev: u64, inodes: &HashSet<u64>) -> bool {
        self.nodes
            .iter()
            .any(|(d, inode)| *d == dev && inodes.contains(inode))
    }

    /// G3: a file open at or under the candidate, or a process working in its project.
    pub fn g3(&self, candidate: &Candidate) -> Result<(), String> {
        if let Some(file) = self.under(&candidate.path) {
            return Err(format!("{} is open", file.display()));
        }
        let project = caret(candidate.project.as_os_str().as_bytes());
        if let Some(cwd) = self.cwds.iter().find(|c| c.starts_with(&project)) {
            return Err(format!("a process works in {}", cwd.display()));
        }
        Ok(())
    }
}

/// A name as `lsof` prints it, back in the bytes on disk: outside a UTF-8 locale, as under launchd
/// or ssh, it writes `\xc4` for each byte that is not ASCII, and a backslash as `\\` in any.
fn unescape(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    let mut rest = name;
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        let (decoded, length) = match (byte, after) {
            (b'\\', [b'x', high, low, ..]) => {
                let digit = |d: &u8| {
                    char::from(*d)
                        .to_digit(16)
                        .and_then(|d| u8::try_from(d).ok())
                };
                match (digit(high), digit(low)) {
                    (Some(high), Some(low)) => (high * 16 + low, 3),
                    _ => (byte, 0),
                }
            }
            (b'\\', [b'\\', ..]) => (b'\\', 1),
            (b'\\', [b'b', ..]) => (0x08, 1),
            (b'\\', [b'f', ..]) => (0x0c, 1),
            (b'\\', [b'n', ..]) => (b'\n', 1),
            (b'\\', [b't', ..]) => (b'\t', 1),
            (b'\\', [b'r', ..]) => (b'\r', 1),
            _ => (byte, 0),
        };
        out.push(decoded);
        rest = &rest[length..];
    }
    out
}

/// `name` with each control character as `lsof` prints most of them: `^A` for the byte 1, and `^?`
/// for the byte 255. A name may hold a real `^A` too, so the two cannot be told apart; written
/// alike on both sides of a comparison, either matches.
fn caret(name: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(name.len());
    for &byte in name {
        match byte {
            0..0x20 => out.extend([b'^', byte + 0x40]),
            0xff => out.extend(*b"^?"),
            _ => out.push(byte),
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

/// G4: nothing in the candidate changed within [`IDLE`].
pub fn g4(candidate: &Candidate, now: SystemTime) -> Result<(), String> {
    let idle = now
        .duration_since(candidate.measure.newest)
        .unwrap_or_default();
    if idle < IDLE {
        let hours = idle.as_secs() / 3600;
        return Err(format!("changed {hours} h ago (needs 24 h idle)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_name_lsof_escapes_is_the_one_on_disk() {
        for (printed, name) in [
            (r"/a/\xc4\x8cep \xc3\xa9", "/a/\u{10c}ep \u{e9}"),
            ("/a/\u{10c}ep", "/a/\u{10c}ep"),
            (r"/a/b\\xc4", r"/a/b\xc4"),
            (r"/a/b\nc\\", "/a/b\nc\\"),
            (r"/a/b\bc\fd\x7f", "/a/b\u{8}c\u{c}d\u{7f}"),
        ] {
            assert_eq!(super::unescape(printed.as_bytes()), name.as_bytes());
        }
    }

    #[test]
    fn a_control_character_lsof_prints_with_a_caret_matches() {
        for (printed, name) in [("/a/b^Ac", "/a/b\u{1}c"), ("/a/b^Ac", "/a/b^Ac")] {
            let printed = super::caret(&super::unescape(printed.as_bytes()));
            assert_eq!(printed, super::caret(name.as_bytes()), "{name:?}");
        }
    }
}
