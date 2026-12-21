//! Sandboxes and fixtures for the end-to-end tests.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use serde_json::Value;

const PASSWORD: &str = "tend-test-password";

pub struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Sandbox {
    pub fn new() -> Self {
        // Under /tmp: cleanup tests delete for real, and only ever inside these sandboxes.
        let dir = tempfile::Builder::new()
            .prefix("tend-test-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::write(root.join("password"), PASSWORD).unwrap();
        fs::create_dir(root.join("tmp")).unwrap();
        Self { _dir: dir, root }
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// Writes config.star; `body` follows a machine and a `dest` destination.
    pub fn config(&self, body: &str) {
        let head = format!(
            "machine = \"test\"\ndest = destination(name = \"dest\", repo = \"{}\", \
             password = password_file(\"{}\"))\n",
            self.path("repo").display(),
            self.path("password").display(),
        );
        fs::write(self.path("config.star"), head + body).unwrap();
    }

    pub fn tend(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// `tend <args>` in the sandbox; the sandbox's `bin` comes first on PATH so tests can stand
    /// in for macOS tools.
    pub fn command(&self, args: &[&str]) -> Command {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![self.path("bin")];
        dirs.extend(std::env::split_paths(&path));
        let mut command = Command::new(env!("CARGO_BIN_EXE_tend"));
        command
            .arg("--config")
            .arg(self.path("config.star"))
            .args(args)
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .env("TMPDIR", self.path("tmp"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("RESTIC_CACHE_DIR", self.path("cache"))
            // As left by a git hook: no command may read another repository's index.
            .env("GIT_INDEX_FILE", self.path("no-such-index"));
        command
    }

    /// Puts an executable shell script named `name` first on tend's PATH.
    pub fn fake_tool(&self, name: &str, script: &str) {
        let path = self.path("bin").join(name);
        write(&path, &format!("#!/bin/sh\n{script}\n"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs restic against the repository at `repo` (relative to the sandbox).
    pub fn restic(&self, repo: &str, args: &[&str]) -> Output {
        Command::new("restic")
            .arg("-r")
            .arg(self.path(repo))
            .arg("--password-file")
            .arg(self.path("password"))
            .args(args)
            .env("RESTIC_CACHE_DIR", self.path("cache"))
            .output()
            .unwrap()
    }

    /// A sandbox file's text; empty when it does not exist yet.
    pub fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap_or_default()
    }

    pub fn init_repo(&self, repo: &str) {
        let output = self.restic(repo, &["init"]);
        assert!(output.status.success(), "{}", describe(&output));
    }

    pub fn tend_json(&self, args: &[&str]) -> Value {
        let output = self.tend(args);
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", describe(&output)))
    }

    /// The largest pack file of the sandbox's repository: the data pack of an incompressible
    /// file larger than everything else.
    pub fn largest_pack(&self) -> PathBuf {
        let data = self.path("repo/data");
        fs::read_dir(&data)
            .unwrap()
            .flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap())
            .map(|entry| entry.unwrap().path())
            .max_by_key(|path| fs::metadata(path).unwrap().len())
            .expect("the backup wrote a pack")
    }

    /// Every path in the latest snapshot.
    pub fn snapshot_paths(&self) -> BTreeSet<PathBuf> {
        let output = self.restic("repo", &["ls", "--json", "latest"]);
        assert!(output.status.success(), "{}", describe(&output));
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|node| node["path"].as_str().map(PathBuf::from))
            .collect()
    }
}

/// Runs tend, asserts it succeeded and returns its stdout.
pub fn assert_success(sandbox: &Sandbox, args: &[&str]) -> String {
    let output = sandbox.tend(args);
    assert!(
        output.status.success(),
        "tend {args:?}: {}",
        describe(&output)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Incompressible bytes, so their data pack is the largest file under `repo/data`.
pub fn noise(len: usize) -> Vec<u8> {
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed.to_le_bytes()[0]
        })
        .collect()
}

/// Where `tool` is on the test's own PATH, ahead of any fake.
pub fn which(tool: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(tool))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{tool} is not on PATH"))
}

pub fn describe(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

pub fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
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
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        describe(&output)
    );
}

pub const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# cache\n";

/// A project repository with every case the exclude file must get right.
pub fn project(root: &Path) {
    git(root, &["init", "-q"]);
    write(
        &root.join(".gitignore"),
        "target/\nvendor/\ngen/\n.env\nw\\[1\\]\nw\\*star\nw$HOME\nwtrail\\ \n",
    );
    write(&root.join(".resticignore"), "!.env\n");
    write(&root.join("src/main.rs"), "fn main() {}");
    write(&root.join("target/CACHEDIR.TAG"), CACHEDIR_TAG);
    write(&root.join("target/debug/app"), "binary");
    write(&root.join(".env"), "SECRET=1");
    write(&root.join("gen/tracked.txt"), "force-added");
    write(&root.join("gen/output.bin"), "generated");
    write(&root.join("vendor/lib/src.c"), "int f;");
    write(&root.join("vendor/lib/target/obj.o"), "o");
    write(&root.join("vendor/lib/.gitignore"), "target/\n");
    git(&root.join("vendor/lib"), &["init", "-q"]);
    write(&root.join("vendor/loose.txt"), "dropped");
    // Excluded names restic would read as patterns, and the siblings those patterns would hit.
    for name in ["w[1]", "w*star", "w$HOME", "wtrail "] {
        write(&root.join(name), "excluded");
    }
    for name in ["w1", "wXstar", "wtrail"] {
        write(&root.join(name), "kept");
    }
    git(root, &["add", "-A"]);
    git(root, &["add", "-f", "gen/tracked.txt"]);
    git(root, &["commit", "-qm", "fixture"]);
}

/// Backdates a tree so G4 sees it idle. macOS's daily `tmp_cleaner` deletes empty directories
/// under /tmp unmodified for 3 days, so an empty one gets a file first.
pub fn backdate(path: &Path) {
    let old = SystemTime::now() - Duration::from_hours(24 * 30);
    if fs::read_dir(path).unwrap().next().is_none() {
        fs::write(path.join(".keep"), "").unwrap();
    }
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            backdate(&entry.path());
        } else if kind.is_symlink() {
            let status = Command::new("touch")
                .args(["-h", "-t", "202001010000"])
                .arg(entry.path())
                .status()
                .unwrap();
            assert!(status.success());
        } else {
            File::options()
                .write(true)
                .open(entry.path())
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    }
    File::open(path).unwrap().set_modified(old).unwrap();
}

pub fn cargo_project(dir: &Path, signed: bool) {
    write(&dir.join("Cargo.toml"), "[package]\n");
    write(&dir.join("target/debug/app"), "binary");
    if signed {
        write(&dir.join("target/CACHEDIR.TAG"), CACHEDIR_TAG);
    }
}
