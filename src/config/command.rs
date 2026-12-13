//! Declared commands: a tool's own pruning (`pnpm store prune`) the engine runs when the
//! command's `due` function says so.
//! The declaration is the user's trust statement, so the argv is fixed in config.star and
//! `argv[0]` is resolved to an absolute path when the config loads.

use std::env;
use std::fmt;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{ConfigFunction, Mode};

/// Time a command may run when its declaration names no `timeout`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(10);

/// One `command(name = ..., argv = [...], due = ...)`.
#[derive(Clone)]
pub struct DeclaredCommand {
    pub name: String,
    /// As written in config.star.
    pub argv: Vec<String>,
    /// `argv[0]` as an absolute path, or why it does not resolve on this process's `PATH`.
    /// Not a load error: the daemon's `PATH` may lack a tool the shell has, and that must not
    /// stop backups; `check-config` reports it as an error and a run fails.
    pub program: Result<PathBuf, String>,
    /// `due(ctx)`: whether it should run now; failure backoff still gates it.
    pub due: ConfigFunction,
    /// Process names (executable or argument basename) it waits for.
    pub unless_running: Vec<String>,
    /// `delete` lets the engine run it; `suggest` only shows it.
    pub mode: Mode,
    pub timeout: Duration,
}

impl fmt::Debug for DeclaredCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeclaredCommand")
            .field("name", &self.name)
            .field("argv", &self.argv)
            .field("program", &self.program)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl DeclaredCommand {
    /// The argv that runs: the resolved program, then the declared arguments.
    pub fn resolved_argv(&self) -> Vec<String> {
        let program = self
            .program
            .as_ref()
            .map_or_else(|_| self.argv[0].clone(), |p| p.display().to_string());
        std::iter::once(program)
            .chain(self.argv[1..].iter().cloned())
            .collect()
    }
}

/// Why `program` (already `~`-expanded) can resolve in no environment: empty, or a relative
/// path. A config error, unlike a bare name missing from this process's `PATH`.
pub fn invalid(program: &Path) -> Option<String> {
    if program.as_os_str().is_empty() {
        Some("argv[0] is empty".to_owned())
    } else if program.as_os_str().as_encoded_bytes().contains(&b'/') && !program.is_absolute() {
        Some(format!(
            "argv[0] {} is a relative path; write a bare name or an absolute path",
            program.display()
        ))
    } else {
        None
    }
}

/// `program` as an absolute path to an executable file: an absolute path is taken as written,
/// a bare name is looked up on `PATH`.
pub fn resolve(program: &Path) -> Result<PathBuf, String> {
    if program.is_absolute() {
        return if executable(program) {
            Ok(program.to_path_buf())
        } else {
            Err(format!("{} is not an executable file", program.display()))
        };
    }
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| executable(candidate))
        .ok_or_else(|| {
            format!(
                "{} is not on PATH ({})",
                program.display(),
                path.to_string_lossy()
            )
        })
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}
