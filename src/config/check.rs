//! Environment checks for `tend check-config`: restic, commands, roots, secrets and
//! repositories.
//!
//! Root, secret and repository problems are warnings: a locked keychain or an unplugged
//! disk must not fail a rebuild. A command whose program does not resolve is an error. These
//! checks never read a secret and never touch the network.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use super::{Config, Password};
use crate::diagnostic::{Code, Diagnostic};
use crate::locations::Locations;
use crate::restic::{self, Repository};

/// Returns the errors and warnings the environment adds to a valid config.
pub fn check(config: &Config, locations: &Locations) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if !config.destinations.is_empty() {
        check_restic(&mut diagnostics);
    }
    for command in &config.commands {
        if let Err(why) = &command.program {
            diagnostics.push(
                Diagnostic::error(
                    Code::CommandUnresolved,
                    format!("command {}: {why}", command.name),
                )
                .hint("write argv[0] as an absolute path, or put the tool on PATH"),
            );
        }
    }
    let roots = config
        .sets
        .iter()
        .flat_map(|set| {
            set.roots
                .iter()
                .map(move |root| (format!("backup set {}", set.name), root))
        })
        .chain(config.rules.iter().flat_map(|rule| {
            rule.roots
                .iter()
                .map(move |root| (format!("rule {}", rule.name), root))
        }))
        .chain(
            config
                .usage_roots
                .iter()
                .map(|root| ("usage".to_owned(), root)),
        );
    for (owner, root) in roots {
        if !root.is_dir() {
            diagnostics.push(Diagnostic::warning(
                Code::RootMissing,
                format!(
                    "{owner}: root {} is missing or not a directory",
                    root.display()
                ),
            ));
        }
    }
    for destination in &config.destinations {
        if let Some(problem) = secret_problem(&destination.password, locations) {
            diagnostics.push(
                Diagnostic::warning(
                    Code::SecretUnavailable,
                    format!("destination {}: {problem}", destination.name),
                )
                .hint(secret_hint(&destination.password)),
            );
        }
        if let Repository::Local(path) = Repository::parse(&destination.repo, locations)
            && !path.join("config").is_file()
        {
            diagnostics.push(
                Diagnostic::warning(
                    Code::RepositoryNotInitialised,
                    format!(
                        "destination {}: no restic repository at {}",
                        destination.name,
                        path.display()
                    ),
                )
                .hint(format!("run: tend init {}", destination.name)),
            );
        }
    }
    diagnostics
}

fn secret_problem(password: &Password, locations: &Locations) -> Option<String> {
    match password {
        Password::Keychain { service } => {
            // Without -w, `security` reports whether the item exists without reading the secret.
            let found = Command::new("/usr/bin/security")
                .args(["find-generic-password", "-s", service])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            (!found).then(|| format!("no Keychain item with service {service:?}"))
        }
        Password::File { path } => {
            let path = locations.expand(path);
            match fs::metadata(&path) {
                Ok(meta) if meta.len() > 0 => None,
                Ok(_) => Some(format!("password file {} is empty", path.display())),
                Err(e) => Some(format!("cannot read password file {}: {e}", path.display())),
            }
        }
    }
}

fn secret_hint(password: &Password) -> String {
    match password {
        Password::Keychain { service } => {
            format!("store it with: security add-generic-password -a \"$USER\" -s {service} -w")
        }
        Password::File { path } => format!(
            "write the repository password to {}",
            Path::new(path).display()
        ),
    }
}

fn check_restic(diagnostics: &mut Vec<Diagnostic>) {
    match restic::version() {
        Err(e) => diagnostics.push(
            Diagnostic::error(Code::ResticMissing, format!("cannot run restic: {e}"))
                .hint("install restic 0.19.1 or later"),
        ),
        Ok(version) if version < restic::MIN_VERSION => diagnostics.push(Diagnostic::error(
            Code::ResticTooOld,
            format!(
                "restic {} is older than the required {}",
                restic::format_version(version),
                restic::format_version(restic::MIN_VERSION)
            ),
        )),
        Ok(_) => {}
    }
}
