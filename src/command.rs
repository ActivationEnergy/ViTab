//! Typed command errors, structured status messages, and descriptive undo/redo labels.

use std::fmt;

use thiserror::Error;

/// Severity level for TUI bottom-bar status messages (`✓` / `i` / `!` / `✗`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusLevel {
    Success,
    #[default]
    Info,
    Warn,
    Error,
}

/// Structured status bar message carrying an explicit severity level so the renderer
/// never has to sniff text prefixes to choose colors or icons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMessage {
    pub level: StatusLevel,
    pub text: String,
}

impl StatusMessage {
    pub fn success(text: impl Into<String>) -> Self {
        Self {
            level: StatusLevel::Success,
            text: text.into(),
        }
    }

    pub fn info(text: impl Into<String>) -> Self {
        Self {
            level: StatusLevel::Info,
            text: text.into(),
        }
    }

    pub fn warn(text: impl Into<String>) -> Self {
        Self {
            level: StatusLevel::Warn,
            text: text.into(),
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            level: StatusLevel::Error,
            text: text.into(),
        }
    }

    /// Infers a sensible [`StatusLevel`] from a legacy untyped status string.
    pub fn from_inferred(text: impl Into<String>) -> Self {
        let text = text.into();
        let lower = text.to_ascii_lowercase();
        let level = if lower.starts_with("error:")
            || lower.starts_with("invalid ")
            || lower.starts_with("failed ")
            || lower.starts_with("write failed")
            || lower.starts_with("unknown ")
            || lower.starts_with("cannot ")
            || lower.starts_with("refusing ")
        {
            StatusLevel::Error
        } else if lower.starts_with("no ")
            || lower.starts_with("pattern not found")
            || lower.starts_with("deselect ")
            || lower.starts_with("move selection")
            || lower.starts_with("format headers/metadata")
            || lower.starts_with("return from ")
            || lower.starts_with("select ")
            || lower.starts_with("use ")
            || lower.contains("already at")
            || lower.contains("nothing to ")
            || lower.contains("warning")
            || lower.contains("press ctrl+c again")
        {
            StatusLevel::Warn
        } else if lower.starts_with("wrote ")
            || lower.starts_with("saved ")
            || lower.starts_with("yanked ")
            || lower.starts_with("copied ")
            || lower.starts_with("unpacked ")
            || lower.starts_with("sorted ")
            || lower.starts_with("filtered ")
            || lower.starts_with("cleaned ")
            || lower.starts_with("switched ")
            || lower.starts_with("undone")
            || lower.starts_with("redone")
        {
            StatusLevel::Success
        } else {
            StatusLevel::Info
        };
        Self { level, text }
    }
}

impl fmt::Display for StatusMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl AsRef<str> for StatusMessage {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

/// Typed error returned by `:` Ex command parsing and execution.
#[derive(Debug, Error)]
pub enum ExError {
    #[error("Unknown command: :{name}{hint}")]
    UnknownCommand { name: String, hint: String },
    #[error("Invalid syntax: {0}")]
    InvalidSyntax(String),
    #[error("Write refused: {0}")]
    WriteRefused(String),
    #[error("{0}")]
    Operation(String),
}

impl From<String> for ExError {
    fn from(s: String) -> Self {
        Self::Operation(s)
    }
}

impl From<ExError> for String {
    fn from(e: ExError) -> Self {
        e.to_string()
    }
}
