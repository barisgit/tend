//! `tend agent print` on Linux: a systemd user service, never installed implicitly.

use std::process::ExitCode;

use crate::locations::Locations;

pub fn print(locations: &Locations, program: &str) -> ExitCode {
    let path = locations.expand(program);
    let program = path.to_string_lossy();
    // ExecStart is systemd syntax, not shell syntax. Reject specifiers and extra words.
    if !path.is_absolute()
        || !program
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._+-".contains(&c))
    {
        eprintln!("--program needs an absolute path using letters, digits and /._+-");
        return ExitCode::FAILURE;
    }
    let timeout = crate::daemon::STOP_GRACE.as_secs() + 15;
    println!("[Unit]
Description=tend backups and cleanup

[Service]
ExecStart={program} daemon
Environment=PATH=%h/.local/bin:%h/.nix-profile/bin:%h/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
Restart=always
RestartSec=10s
KillMode=mixed
TimeoutStopSec={timeout}s
UMask=0077

[Install]
WantedBy=default.target");
    ExitCode::SUCCESS
}
