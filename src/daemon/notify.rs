//! Delivers alerts as macOS notifications through `osascript`.

use std::process::Command;

use super::log;
use crate::schedule::Alert;

/// `AppleScript` receiving the title and message as arguments, so no text is ever parsed
/// as `AppleScript`.
const SCRIPT: [&str; 3] = [
    "on run argv",
    "display notification (item 2 of argv) with title (item 1 of argv)",
    "end run",
];

/// Logs the alert and posts it as a notification; a failed post is logged, not retried.
pub fn deliver(alert: &Alert) {
    log(&format!("alert {}: {}", alert.key, alert.message));
    let mut command = Command::new("osascript");
    for line in SCRIPT {
        command.args(["-e", line]);
    }
    let title = format!("tend: {}", alert.kind.as_str());
    match command.arg(title).arg(&alert.message).output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => log(&format!(
            "notification failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(e) => log(&format!("notification failed: cannot run osascript: {e}")),
    }
}
