//! Whole-directory archives outside scheduled backup retention.

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, ensure};
use serde::Deserialize;

use super::{Progress, Restic, Stream, Summary, Tail, plain, run_streaming};

/// Definitive mismatch, unlike a transport failure: an apply retry may replace
/// its local checkpoint, never the snapshot or a published marker.
#[derive(Debug)]
pub struct InvalidArchive(pub &'static str);

impl std::fmt::Display for InvalidArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for InvalidArchive {}

const TAG: &str = "tend:archive";

fn full_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Deserialize)]
struct Snapshot {
    id: String,
    hostname: String,
    tags: Vec<String>,
}

impl Restic<'_> {
    /// Back up `path` by its name alone, so the snapshot holds that directory with its own
    /// metadata, not its absolute ancestors. `exclude` holds exact absolute lines; restic matches
    /// them against its working directory joined with each entry, so `PWD` names `path`'s parent
    /// as given rather than the inherited directory.
    pub fn archive(
        &self,
        machine: &str,
        path: &Path,
        exclude: &Path,
        progress: &mut dyn FnMut(),
    ) -> anyhow::Result<String> {
        let base = std::env::current_dir()?;
        let exclude = base.join(exclude);
        let (parent, name) = path
            .parent()
            .zip(path.file_name())
            .context("archive path has no name")?;
        let (output, _) = self.archive_output(
            || {
                let mut cmd = self.command_from(&base);
                cmd.current_dir(parent)
                    .env("PWD", parent)
                    .args(["backup", "--exclude-file"]);
                cmd.arg(&exclude).args([
                    "--json",
                    "--force",
                    "--one-file-system",
                    "--host",
                    machine,
                    "--tag",
                    TAG,
                    "--",
                ]);
                cmd.arg(name);
                cmd
            },
            progress,
        )?;
        let id = serde_json::from_slice::<Summary>(&output)?
            .snapshot_id
            .context("missing archive snapshot ID")?;
        ensure!(full_id(&id), "invalid archive snapshot ID");
        Ok(id)
    }

    /// The caller owns a fresh private staging directory and its trusted parent.
    /// A failed restore can leave partial contents there; never publish them.
    pub fn restore_archive(
        &self,
        machine: &str,
        id: &str,
        target: &Path,
        progress: &mut dyn FnMut(),
    ) -> anyhow::Result<()> {
        ensure!(
            full_id(id),
            InvalidArchive("expected a full archive snapshot ID")
        );
        // A missing ID and an unreadable snapshot both print `[]`. Only a complete,
        // warning-free listing of this machine's archives proves the snapshot is gone.
        let (output, warnings) = self.archive_output(
            || {
                let mut cmd = self.command();
                cmd.args(["snapshots", "--json", "--host", machine, "--tag", TAG]);
                cmd
            },
            progress,
        )?;
        ensure!(
            warnings.is_empty(),
            "cannot list archives: {}",
            warnings.join("; ")
        );
        let snapshots: Vec<Snapshot> = serde_json::from_slice(&output)?;
        ensure!(
            snapshots
                .iter()
                .any(|s| s.id == id && s.hostname == machine && s.tags == [TAG]),
            InvalidArchive("archive snapshot missing")
        );
        let meta = fs::symlink_metadata(target)?;
        ensure!(
            meta.is_dir()
                && meta.mode() & 0o777 == 0o700
                && meta.uid() == rustix::process::geteuid().as_raw()
                && fs::read_dir(target)?.next().is_none(),
            "archive restore requires an empty, owned directory with mode 0700"
        );
        self.archive_output(
            || {
                let mut cmd = self.command();
                // Independently reread every restored file in the caller, with progress.
                // restic's extra --verify read would be silent to the watchdog.
                cmd.args(["restore", "--json", "--target"])
                    .arg(target)
                    .arg(id);
                cmd
            },
            progress,
        )?;
        Ok(())
    }

    fn archive_output(
        &self,
        command: impl Fn() -> Command,
        progress: &mut dyn FnMut(),
    ) -> anyhow::Result<(Vec<u8>, Vec<String>)> {
        let (exit, last, errors) = self.retry_dead_locks(
            || {
                let mut counter = 0;
                let mut last = Vec::new();
                let mut errors = Tail::default();
                let exit = run_streaming(command(), &mut |stream, line| match stream {
                    Stream::Stdout => {
                        if let Ok(p) = serde_json::from_str::<Progress>(line)
                            && p.counter() > counter
                        {
                            counter = p.counter();
                            progress();
                        }
                        if !line.is_empty() {
                            line.as_bytes().clone_into(&mut last);
                        }
                    }
                    Stream::Stderr => {
                        if let Some(message) = plain(line) {
                            errors.push(&message);
                        }
                    }
                })?;
                Ok((exit, last, errors))
            },
            |r| r.0,
        )?;
        ensure!(
            exit == Some(0),
            "restic archive operation failed ({exit:?}): {}",
            errors.0.join("; ")
        );
        Ok((last, errors.0))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::process::Command;

    use anyhow::Context as _;

    use crate::config::{DEFAULT_EVERY, Destination, Keep, Password};
    use crate::locations::Locations;
    use crate::restic::{BackupRequest, ForgetRequest, Restic, TaskResult};

    #[test]
    fn restored_bytes_advance_the_watchdog_even_when_totals_stay_flat() {
        let counter = |line: &str| {
            serde_json::from_str::<super::Progress>(line)
                .unwrap()
                .counter()
        };
        assert!(
            counter(r#"{"total_bytes":10,"bytes_restored":5}"#)
                > counter(r#"{"total_bytes":10,"bytes_restored":1}"#)
        );
    }

    #[test]
    fn archive_round_trip() -> anyhow::Result<()> {
        let temp = tempfile::tempdir_in("/tmp")?;
        let root = temp.path();
        // Isolate restic's cache without changing the environment of parallel tests.
        if std::env::var_os("TEND_ARCHIVE_FIXTURE").is_none() {
            let status = Command::new(std::env::current_exe()?)
                .arg("--exact")
                .arg(std::thread::current().name().context("missing test name")?)
                .env("TEND_ARCHIVE_FIXTURE", "1")
                .env("RESTIC_CACHE_DIR", root.join("cache"))
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        round_trip(root)
    }

    fn set_snapshot(restic: &Restic, request: &BackupRequest) -> anyhow::Result<String> {
        restic
            .backup(request, &mut |_| {})?
            .summary
            .and_then(|summary| summary.snapshot_id)
            .context("missing set snapshot")
    }

    fn forget_all_but(restic: &Restic, newest: &str, keep: &Keep) -> anyhow::Result<()> {
        let request = ForgetRequest {
            machine: "host",
            set: "archive",
            newest,
            needed: &[],
            keep,
        };
        let done = TaskResult::Done {
            removed: 1,
            kept_for_roots: 0,
        };
        assert_eq!(restic.forget(&request, &mut || {})?, done);
        Ok(())
    }

    fn round_trip(root: &std::path::Path) -> anyhow::Result<()> {
        fs::write(root.join("password"), "fixture")?;
        let destination = Destination {
            name: "archive".into(),
            repo: root.join("repo").display().to_string(),
            password: Password::File {
                path: root.join("password").display().to_string(),
            },
            every: DEFAULT_EVERY,
            keep: Keep {
                daily: 1,
                weekly: 0,
                monthly: 0,
                within_hours: 0,
            },
        };
        let locations = Locations::from_env(None)?;
        let restic = Restic::new(&destination, &locations);
        restic.init()?;
        let source = root.join("source");
        fs::create_dir_all(source.join(".git"))?;
        fs::write(source.join(".git/HEAD"), "ref: refs/heads/main")?;
        fs::write(source.join(".gitignore"), "ignored\n")?;
        fs::write(source.join("ignored"), [0, 255])?;
        symlink("ignored", source.join("link"))?;
        fs::write(root.join("discard"), "")?;
        let id = restic.archive("host", &source, &root.join("discard"), &mut || {})?;
        assert_eq!(id.len(), 64);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));

        let exclude = root.join("exclude");
        fs::write(&exclude, "")?;
        let request = BackupRequest {
            machine: "host",
            set: "archive",
            roots: &[source],
            exclude_file: &exclude,
        };
        let normal = set_snapshot(&restic, &request)?;
        let target = tempfile::tempdir_in(root)?;
        let target = target.path();
        fs::set_permissions(target, fs::Permissions::from_mode(0o700))?;
        for (host, bad_id) in [
            ("other", id.as_str()),
            ("host", &id[..8]),
            ("host", "latest"),
            ("host", &normal),
        ] {
            assert!(
                restic
                    .restore_archive(host, bad_id, target, &mut || {})
                    .is_err()
            );
            assert!(fs::read_dir(target)?.next().is_none());
        }
        forget_all_but(
            &restic,
            &set_snapshot(&restic, &request)?,
            &destination.keep,
        )?;
        restic.restore_archive("host", &id, target, &mut || {})?;
        assert_eq!(fs::read_dir(target)?.count(), 1);
        let restored = target.join("source");
        assert_eq!(fs::read(restored.join("ignored"))?, [0, 255]);
        assert_eq!(
            fs::read_to_string(restored.join(".git/HEAD"))?,
            "ref: refs/heads/main"
        );
        assert_eq!(
            fs::read_link(restored.join("link"))?,
            std::path::Path::new("ignored")
        );
        assert_eq!(fs::read_dir(&restored)?.count(), 4);
        assert!(
            restic
                .restore_archive("host", &id, target, &mut || {})
                .is_err()
        );
        Ok(())
    }
}
