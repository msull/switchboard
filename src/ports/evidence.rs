//! Reading a ticket's evidence for a side pane: a picture off this
//! Mac's disk. A paired host's files come through `ports::paired_hosts`
//! and land as the same [`FileBody`].

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// The largest picture read, here or served to a paired Mac that asks
/// for large ones. By default the runner lists no evidence file over 25 MB,
/// so every picture it lists is under this.
pub const LARGE_IMAGE_CAP: u64 = 32 * 1024 * 1024;

/// A picture as read: its file's bytes and the pixel size its header
/// says, so one too large to draw is known before it is decoded.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    pub bytes: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
}

/// The size alone: the bytes run to megabytes, and an action holding
/// one may be logged.
impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Picture({}x{}, {} bytes)",
            self.width,
            self.height,
            self.bytes.len()
        )
    }
}

/// A file of an attempt as a pane shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileBody {
    Picture(Picture),
    Text {
        text: String,
        /// The host left part of it out.
        cut: bool,
    },
}

/// One picture to read: `ticket` and `key` come back with the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRequest {
    pub ticket: String,
    /// The file's key, as `core::tickets::file_key` names it.
    pub key: String,
    pub path: PathBuf,
}

/// A read's answer, or in one line why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRead {
    pub ticket: String,
    pub key: String,
    pub result: Result<FileBody, String>,
}

/// Pictures off the disk. `read` returns at once; the work runs on a
/// thread of the adapter's own and comes back through `poll`.
pub trait EvidenceReader: Send {
    /// Read one picture: a regular file only, never through a link, and
    /// at most [`LARGE_IMAGE_CAP`].
    fn read(&self, request: EvidenceRequest);
    /// What was read since the last call.
    fn poll(&self) -> Vec<EvidenceRead>;
}
