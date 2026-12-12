//! The files a workflow run exchanges with its agents: probing for the
//! one it waits on, copying a finished round into the data directory,
//! and deleting the round files the run named once the user is done.
//! Outside any run, listing a directory's names finds a ticket's plan
//! review rounds.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Enough of a file's metadata to tell that it stopped changing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub modified: SystemTime,
    pub len: u64,
}

/// What a probe found: the stamp, the file's first line, trimmed, and
/// whether its owner's-notes section reports a point `not done`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    pub stamp: FileStamp,
    pub first_line: String,
    /// Every probe reads it; only a run that gave the reviewer the
    /// owner's notes is judged on it.
    pub notes_not_done: bool,
}

pub trait RoundFiles: Send + Sync {
    /// `None` while the file does not exist.
    fn probe(&self, path: &Path) -> Option<Probed>;
    /// Copy each file that exists into `dir` (created as needed) under
    /// its own name; a missing file is skipped, not an error. `note`,
    /// when given, is written beside them as `user-feedback.md`.
    fn snapshot(&self, files: &[PathBuf], dir: &Path, note: Option<&str>) -> Result<(), String>;
    /// Delete the files; a file already gone is fine.
    fn remove(&self, files: &[PathBuf]) -> Result<(), String>;
    /// The names of the files in `dir`, in no set order; none when it
    /// cannot be read.
    fn names(&self, dir: &Path) -> Vec<String>;
}
