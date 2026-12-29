//! Diagnostics: structured problems that commands report and agents can branch on.

use std::fmt;

use serde::Serialize;

/// How a diagnostic affects the command: errors fail it, warnings do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

/// Every diagnostic code tend emits. The `as_str` spelling is a stable contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    ConfigUnreadable,
    Starlark,
    MachineMissing,
    DuplicateName,
    InvalidName,
    UnknownDestination,
    NoDestination,
    RootMissing,
    RootNotDirectory,
    RootOverlap,
    RootHoldsQuarantine,
    RootInHold,
    InvalidExclude,
    InvalidMode,
    InvalidArtifact,
    InvalidCommand,
    CommandUnresolved,
    InvalidPassword,
    InvalidEvery,
    InvalidArchiveAfter,
    InvalidKeep,
    SecretUnavailable,
    RepositoryNotInitialised,
    ResticMissing,
    ResticTooOld,
    /// Another tend process holds the destination or the cleanup.
    Busy,
    ArchiveFailed,
    RestoreFailed,
    /// `tend usage` without a `usage(...)` declaration.
    UsageNotConfigured,
    /// A disk usage measurement did not finish.
    UsageFailed,
    /// `tend browse` cannot list the directory.
    BrowseFailed,
    /// `tend remove` or `tend removed` could not start.
    RemoveFailed,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConfigUnreadable => "config-unreadable",
            Self::Starlark => "starlark",
            Self::MachineMissing => "machine-missing",
            Self::DuplicateName => "duplicate-name",
            Self::InvalidName => "invalid-name",
            Self::UnknownDestination => "unknown-destination",
            Self::NoDestination => "no-destination",
            Self::RootMissing => "root-missing",
            Self::RootNotDirectory => "root-not-directory",
            Self::RootOverlap => "root-overlap",
            Self::RootHoldsQuarantine => "root-holds-quarantine",
            Self::RootInHold => "root-in-hold",
            Self::InvalidExclude => "invalid-exclude",
            Self::InvalidMode => "invalid-mode",
            Self::InvalidArtifact => "invalid-artifact",
            Self::InvalidCommand => "invalid-command",
            Self::CommandUnresolved => "command-unresolved",
            Self::InvalidPassword => "invalid-password",
            Self::InvalidEvery => "invalid-every",
            Self::InvalidArchiveAfter => "invalid-archive-after",
            Self::InvalidKeep => "invalid-keep",
            Self::SecretUnavailable => "secret-unavailable",
            Self::RepositoryNotInitialised => "repository-not-initialised",
            Self::ResticMissing => "restic-missing",
            Self::ResticTooOld => "restic-too-old",
            Self::Busy => "busy",
            Self::ArchiveFailed => "archive-failed",
            Self::RestoreFailed => "restore-failed",
            Self::UsageNotConfigured => "usage-not-configured",
            Self::UsageFailed => "usage-failed",
            Self::BrowseFailed => "browse-failed",
            Self::RemoveFailed => "remove-failed",
        }
    }
}

impl Serialize for Code {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// One problem with its code and, when known, how to fix it.
#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: Code,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Diagnostic {
    pub fn error(code: Code, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn warning(code: Code, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            ..Self::error(code, message)
        }
    }

    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let severity = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        write!(f, "{severity}[{}]: {}", self.code.as_str(), self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, "\n  hint: {hint}")?;
        }
        Ok(())
    }
}
