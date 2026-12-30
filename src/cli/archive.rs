//! Offline preview, archiving of inactive or named projects, and restore.
use super::{backup, output};
use crate::archive::{self, Session};
use crate::diagnostic::{Code, Diagnostic};
use crate::{config::Config, locations::Locations, state::StateDir};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn report_error(command: &str, error: &anyhow::Error, code: Code, json: bool) -> ExitCode {
    let busy = error
        .downcast_ref::<crate::state::LockError>()
        .is_some_and(|e| matches!(e, crate::state::LockError::Busy(_)));
    if json {
        let message = format!("{error:#}");
        let diagnostic = if busy {
            backup::busy(message)
        } else {
            Diagnostic::error(code, message)
        };
        output::print_json(command, false, &[diagnostic], ());
    } else {
        output::error(format_args!("{error:#}"));
    }
    if busy {
        ExitCode::from(backup::BUSY)
    } else {
        ExitCode::FAILURE
    }
}

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    paths: &[PathBuf],
    apply: bool,
    json: bool,
) -> ExitCode {
    let session = Session {
        config,
        locations,
        state,
    };
    let entries = match session.run(paths, apply, &mut crate::daemon::archive_progress()) {
        Ok(entries) => entries,
        Err(e) => return report_error("archive", &e, Code::ArchiveFailed, json),
    };
    let failed = entries.iter().filter(|e| e.verdict == "failed").count();
    let eligible = entries
        .iter()
        .filter(|e| matches!(e.verdict, "candidate" | "archived"));
    // An inactive project that cannot go is no news; one the user asked to archive is.
    let named = !paths.is_empty();
    let refused = named && apply && entries.iter().any(|e| e.verdict == "blocked");
    let ok = failed == 0 && !refused;
    let bytes = eligible.clone().map(|e| e.bytes).sum::<u64>();
    let count = eligible.count();
    if json {
        output::print_json(
            "archive",
            ok,
            &[],
            serde_json::json!({"dry_run": !apply, "entries": entries, "count":count,"bytes":bytes, "failed":failed}),
        );
    } else if std::env::var_os("TEND_ARCHIVE_WORKER").is_some() {
        for e in entries.iter().filter(|e| e.verdict == "failed") {
            eprintln!("archive {}: {}", e.path.display(), e.reason);
        }
        eprintln!(
            "archive: {count} archived, up to {}; {failed} failed",
            output::bytes(bytes)
        );
    } else {
        for entry in &entries {
            if !apply || named || entry.verdict != "blocked" {
                println!(
                    "{}  {}  {}  {}",
                    entry.verdict,
                    output::bytes(entry.bytes),
                    entry.path.display(),
                    entry.reason
                );
                let items = [("discard", &entry.discards), ("blocks", &entry.blockers)];
                for (kind, items) in items {
                    for item in items {
                        let path = item.path.strip_prefix(&entry.path).unwrap_or(&item.path);
                        println!(
                            "  {kind:<7}  {}  {}  {}",
                            output::bytes(item.bytes),
                            path.display(),
                            item.why
                        );
                    }
                }
            }
        }
        let what = if apply {
            "archived"
        } else {
            "offline candidates"
        };
        println!(
            "{count} {what}, up to {}; {failed} failed",
            output::bytes(bytes)
        );
        if !named && !config.archiving_enabled() {
            println!("No backup set has archive_after configured.");
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub fn restore(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    marker: &Path,
    json: bool,
) -> ExitCode {
    let path = match archive::restore(
        &Session {
            config,
            locations,
            state,
        },
        marker,
    ) {
        Ok(path) => path,
        Err(e) => return report_error("restore", &e, Code::RestoreFailed, json),
    };
    if json {
        output::print_json("restore", true, &[], serde_json::json!({"path":path}));
    } else {
        println!("Restored {}", path.display());
    }
    ExitCode::SUCCESS
}
