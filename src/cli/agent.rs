//! `tend agent print`: the `LaunchAgent` plist that keeps `tend daemon` running (D19).
//!
//! It only prints; installing and loading it is the user's step (README), later nix-darwin's.

use std::env;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::locations::Locations;

/// The launchd label; also the plist's file name under `~/Library/LaunchAgents/`.
pub const LABEL: &str = "tend.daemon";
/// Seconds launchd waits after SIGTERM before SIGKILL: longer than the daemon's grace for its
/// workers, which run in their own process groups and would otherwise outlive a killed daemon.
const EXIT_TIMEOUT: u64 = crate::daemon::STOP_GRACE.as_secs() + 15;
/// Where launchd keeps a PATH without restic.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

pub fn print(locations: &Locations, program: &str) -> ExitCode {
    let program = locations.expand(program);
    if !program.is_file() {
        eprintln!(
            "warning: {} does not exist yet; copy the release binary there before loading the agent",
            program.display()
        );
    }
    let restic_dir = find_on_path("restic").and_then(|p| p.parent().map(Path::to_path_buf));
    let path = if let Some(dir) = &restic_dir {
        format!("{}:{SYSTEM_PATH}", dir.display())
    } else {
        eprintln!("warning: restic is not on PATH; the agent's PATH holds only system directories");
        SYSTEM_PATH.to_owned()
    };
    let log = locations.home.join("Library/Logs/tend.log");
    print!("{}", plist(&program, &path, &log));
    ExitCode::SUCCESS
}

/// The plist: started at login and restarted whenever it exits (`KeepAlive`), as a background
/// process with low I/O priority; stdout and stderr (the daemon's log) go to `log`.
fn plist(program: &Path, path: &str, log: &Path) -> String {
    let mut text = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
        "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        "<plist version=\"1.0\">\n<dict>\n"
    ));
    let string = |text: &mut String, key: &str, value: &str| {
        let _ = writeln!(
            text,
            "  <key>{key}</key>\n  <string>{}</string>",
            escape(value)
        );
    };
    string(&mut text, "Label", LABEL);
    let _ = writeln!(
        text,
        "  <key>ProgramArguments</key>\n  <array>\n    <string>{}</string>\n    <string>daemon</string>\n  </array>",
        escape(&program.display().to_string())
    );
    for key in ["RunAtLoad", "KeepAlive", "LowPriorityIO"] {
        let _ = writeln!(text, "  <key>{key}</key>\n  <true/>");
    }
    string(&mut text, "ProcessType", "Background");
    let _ = writeln!(
        text,
        "  <key>ExitTimeOut</key>\n  <integer>{EXIT_TIMEOUT}</integer>"
    );
    let _ = writeln!(
        text,
        "  <key>EnvironmentVariables</key>\n  <dict>\n    <key>PATH</key>\n    <string>{}</string>\n  </dict>",
        escape(path)
    );
    let log = log.display().to_string();
    string(&mut text, "StandardOutPath", &log);
    string(&mut text, "StandardErrorPath", &log);
    text.push_str("</dict>\n</plist>\n");
    text
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_keeps_the_daemon_alive_at_a_fixed_path() {
        let text = plist(
            Path::new("/Users/me/.local/bin/tend"),
            "/opt/restic/bin:/usr/bin",
            Path::new("/Users/me/Library/Logs/tend.log"),
        );
        for expected in [
            "<string>/Users/me/.local/bin/tend</string>\n    <string>daemon</string>",
            "<key>KeepAlive</key>\n  <true/>",
            "<key>ExitTimeOut</key>\n  <integer>45</integer>",
            "<string>/opt/restic/bin:/usr/bin</string>",
        ] {
            assert!(text.contains(expected), "{expected} missing from\n{text}");
        }
    }
}
