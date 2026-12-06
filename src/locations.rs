//! Where tend reads its configuration and keeps its state.

use std::env;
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
            log_file: home.join("Library/Logs/tend.log"),
            home,
            config_file,
            state_dir,
        })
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
