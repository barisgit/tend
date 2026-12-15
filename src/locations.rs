//! Where tend reads its configuration and keeps its state.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

/// Home directory, config file, state directory and daemon log for one tend process.
#[derive(Debug, Clone)]
pub struct Locations {
    pub home: PathBuf,
    pub config_file: PathBuf,
    pub state_dir: PathBuf,
    /// The daemon's log under launchd (the `LaunchAgent`'s stdout and stderr), which the
    /// daemon rotates.
    #[cfg(target_os = "macos")]
    pub log_file: PathBuf,
}

impl Locations {
    /// Reads `HOME`, `XDG_CONFIG_HOME` and `XDG_STATE_HOME`; `config` overrides the config file.
    pub fn from_env(config: Option<PathBuf>) -> anyhow::Result<Self> {
        let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
        let xdg = |name: &str, fallback: &str| {
            env::var_os(name)
                .filter(|value| !value.is_empty())
                .map_or_else(|| home.join(fallback), PathBuf::from)
        };
        let config_file =
            config.unwrap_or_else(|| xdg("XDG_CONFIG_HOME", ".config").join("tend/config.star"));
        let state_dir = xdg("XDG_STATE_HOME", ".local/state").join("tend");
        Ok(Self {
            #[cfg(target_os = "macos")]
            log_file: home.join("Library/Logs/tend.log"),
            home,
            config_file,
            state_dir,
        })
    }

    /// tend's quarantine (G5): deletions pass through it, so it must share a volume with what
    /// rules clean and lie outside every set root. G1 refuses it without exception.
    pub fn quarantine_dir(&self) -> PathBuf {
        self.state_dir.join("clean/quarantine")
    }

    /// Expands a leading `~/` (or a bare `~`) to the home directory.
    pub fn expand(&self, raw: &str) -> PathBuf {
        if raw == "~" {
            self.home.clone()
        } else if let Some(rest) = raw.strip_prefix("~/") {
            self.home.join(rest)
        } else {
            Path::new(raw).to_path_buf()
        }
    }
}

/// `path` with its deepest existing ancestor canonicalized, so it compares with canonical
/// paths before it exists (`/tmp/x` is `/private/tmp/x`).
pub fn canonical(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(real) = fs::canonicalize(ancestor) {
            let rest = path.strip_prefix(ancestor).unwrap_or(Path::new(""));
            return if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
        }
    }
    path.to_path_buf()
}
