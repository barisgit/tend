//! What a check found out about a path: facts in words, never "safe" or "backed up".

use serde::{Deserialize, Serialize};

/// What a fact does to the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    /// The user must accept it.
    Warn,
    /// tend does not remove the path.
    Refuse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fact {
    pub code: String,
    pub level: Level,
    /// Reads on from the path: `is a mount point`.
    pub text: String,
    #[serde(skip)]
    pub(super) warned: Option<Warned>,
}

/// What a warning is about and how much of it there is, so a later check can tell what is new.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Warned {
    pub about: String,
    pub count: u64,
}

impl Fact {
    pub(super) fn info(code: &str, text: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            level: Level::Info,
            text: text.into(),
            warned: None,
        }
    }

    pub(super) fn refuse(code: &str, text: impl Into<String>) -> Self {
        Self {
            level: Level::Refuse,
            ..Self::info(code, text)
        }
    }

    /// `subject` tells apart warnings with the same code, such as those of two repositories.
    pub(super) fn warn(code: &str, subject: &str, count: u64, text: impl Into<String>) -> Self {
        Self {
            level: Level::Warn,
            warned: Some(Warned {
                about: format!("{code} {subject}"),
                count,
            }),
            ..Self::info(code, text)
        }
    }
}

/// `1 file`, `3 files`.
pub(super) fn count(n: u64, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}
