//! How a verifier's verdict moves `damaged`: each verifier clears only its own finding.

use std::collections::BTreeSet;

use jiff::Timestamp;

use crate::state::{Damaged, Verifier};

/// `by` found damage: marks the destination, keeping when it was first marked.
pub fn found(damaged: &mut Option<Damaged>, by: Verifier, cause: &str, now: Timestamp) {
    let entry = damaged.get_or_insert_with(|| Damaged {
        since: now,
        cause: String::new(),
        found_by: BTreeSet::new(),
    });
    cause.clone_into(&mut entry.cause);
    entry.found_by.insert(by);
}

/// `by` passed: withdraws its finding. `damaged` clears once no verifier's finding remains,
/// so a passing check, blind to file contents, leaves a drill's finding standing.
pub fn passed(damaged: &mut Option<Damaged>, by: Verifier) {
    if let Some(entry) = damaged {
        entry.found_by.remove(&by);
        if entry.found_by.is_empty() {
            *damaged = None;
        }
    }
}
