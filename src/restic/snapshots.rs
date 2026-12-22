//! A set's snapshots as the repository lists them.

use std::path::PathBuf;

use jiff::Timestamp;
use serde::Deserialize;

use super::{Failure, Halt, Restic};

/// One snapshot of a set.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SnapshotEntry {
    pub id: String,
    pub time: Timestamp,
    /// The roots it was made of; restic leaves out a root missing on disk.
    pub paths: Vec<PathBuf>,
}

impl Restic<'_> {
    /// Every snapshot of `set` from `machine`. A listing restic could not complete is no
    /// answer: it reports a snapshot it cannot read as `Ignoring ...` and still exits 0.
    pub fn snapshots(
        &self,
        machine: &str,
        set: &str,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Result<Vec<SnapshotEntry>, Halt>> {
        let args = ["snapshots", "--json", "--host", machine, "--tag"]
            .map(str::to_owned)
            .into_iter()
            .chain([format!("set:{set}")])
            .collect::<Vec<_>>();
        let run = self.run_task(&args, false, on_activity)?;
        if let Some(halt) = run.halted() {
            return Ok(Err(halt));
        }
        Ok(serde_json::from_str(&run.stdout).map_err(|e| Halt::Failed {
            failure: Failure::Other,
            cause: format!("cannot read restic's snapshot list: {e}"),
        }))
    }
}
