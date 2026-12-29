//! Folders macOS guards with a privacy prompt. The daemon must never cause one, so a
//! measurement never opens them, whichever way it reaches them.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::{fs, io};

/// Under the home folder.
const FOLDERS: [&str; 28] = [
    ".Trash",
    "Desktop",
    "Documents",
    "Downloads",
    "Library/Application Support/AddressBook",
    "Library/Application Support/CallHistoryDB",
    "Library/Application Support/CloudDocs",
    "Library/Application Support/FileProvider",
    "Library/Application Support/MobileSync",
    "Library/Application Support/com.apple.TCC",
    "Library/Calendars",
    "Library/CloudStorage",
    "Library/Containers",
    "Library/Cookies",
    "Library/Daemon Containers",
    "Library/Group Containers",
    "Library/HomeKit",
    "Library/Mail",
    "Library/Messages",
    "Library/Mobile Documents",
    "Library/Photos",
    "Library/Reminders",
    "Library/Safari",
    "Movies/TV",
    "Music/Music",
    "Music/iTunes",
    "Pictures/Photo Booth Library",
    "Pictures/iPhoto Library",
];

/// Media libraries, wherever they are.
const LIBRARIES: [&str; 5] = [
    "photoslibrary",
    "migratedphotolibrary",
    "aplibrary",
    "musiclibrary",
    "tvlibrary",
];

/// Where macOS mounts the volume whose folders also appear under `/`, such as `/Users`.
const DATA_VOLUME: &str = "/System/Volumes/Data";

pub struct PrivateFolders {
    macos: bool,
    folders: Vec<PathBuf>,
}

impl PrivateFolders {
    /// `home` is canonical. Only macOS has such folders.
    pub fn new(home: &Path, macos: bool) -> Self {
        let home = from_top(home);
        Self {
            macos,
            folders: FOLDERS.iter().map(|folder| home.join(folder)).collect(),
        }
    }

    /// Whether `path`, free of symlinks, is a private folder or lies in one.
    pub fn hold(&self, path: &Path) -> bool {
        let path = from_top(path);
        self.macos
            && (self.folders.iter().any(|folder| within(&path, folder))
                || path.ancestors().any(is_library))
    }

    /// A private folder that exists inside `path`, free of symlinks. Media libraries are only
    /// found by walking.
    pub fn inside(&self, path: &Path) -> Option<&Path> {
        let path = from_top(path);
        let found = self
            .folders
            .iter()
            .find(|folder| within(folder, &path) && folder.symlink_metadata().is_ok());
        found.filter(|_| self.macos).map(PathBuf::as_path)
    }

    /// Whether `path` is the second way to what a walk from `/` finds at `/Users` and others.
    pub fn repeat(&self, path: &Path) -> bool {
        self.macos && path == Path::new(DATA_VOLUME)
    }
}

/// `path` as reached from `/` instead of through [`DATA_VOLUME`].
fn from_top(path: &Path) -> PathBuf {
    path.strip_prefix(DATA_VOLUME)
        .map_or_else(|_| path.to_path_buf(), |rest| Path::new("/").join(rest))
}

/// `path` without symlinks, and from `/` where it is there too.
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    let top = from_top(&path);
    let same = |a: &fs::Metadata, b: &fs::Metadata| (a.dev(), a.ino()) == (b.dev(), b.ino());
    let there = top == Path::new("/")
        || matches!((fs::symlink_metadata(&top), fs::symlink_metadata(&path)),
                    (Ok(a), Ok(b)) if same(&a, &b));
    Ok(if there { top } else { path })
}

/// `path.starts_with(folder)`, ignoring case as the macOS filesystem does.
fn within(path: &Path, folder: &Path) -> bool {
    let mut parts = path.components();
    folder.components().all(|expected| {
        parts
            .next()
            .is_some_and(|part| part.as_os_str().eq_ignore_ascii_case(expected.as_os_str()))
    })
}

fn is_library(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| LIBRARIES.iter().any(|l| e.eq_ignore_ascii_case(l)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_macos_has_private_folders_and_their_neighbours_are_measured() {
        let home = Path::new("/Users/me");
        let macos = PrivateFolders::new(home, true);
        for private in [
            "Documents",
            "documents/work",
            "Library/Containers/app/Data",
            "Pictures/Holiday.photoslibrary/originals",
            "/Volumes/disk/Old.photoslibrary",
        ] {
            assert!(macos.hold(&home.join(private)), "{private}");
            let linux = PrivateFolders::new(home, false);
            assert!(!linux.hold(&home.join(private)), "{private}");
            let other_way = format!("/System/Volumes/Data/Users/me/{private}");
            assert!(macos.hold(Path::new(&other_way)), "{private}");
        }
        let through_data = PrivateFolders::new(Path::new("/System/Volumes/Data/Users/me"), true);
        assert!(through_data.hold(&home.join("Desktop")));
        for open in [
            "",
            "Library",
            "Library/Caches",
            "Documents-old",
            "code/Documents",
        ] {
            assert!(!macos.hold(&home.join(open)), "{open}");
        }
        // A walk from `/` meets the data volume's folders at `/Users` and the like.
        assert!(macos.repeat(Path::new("/System/Volumes/Data")));
        assert!(!macos.repeat(Path::new("/System/Volumes")));
    }
}
