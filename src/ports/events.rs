//! Session events: what hooks tell us about a session, independent of
//! where the signal came from.

use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::core::{RecordId, StopPending};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    SessionStart,
    PromptSubmitted,
    ToolFinished,
    /// A turn started by a background task's notification or a harness
    /// reminder, not by the owner.
    PromptInjected,
    PermissionRequested {
        tool: Option<String>,
    },
    PermissionDenied,
    Stopped {
        last_message: Option<String>,
        /// What the Stop listed as still in flight; `None` when the
        /// hook line had neither list (an older helper or Claude Code).
        #[serde(default)]
        pending: Option<StopPending>,
    },
    /// The turn ended on an API error; `reason` is the provider's short
    /// code (`rate_limit`, `authentication_failed`, ...).
    StopFailed {
        reason: Option<String>,
    },
    Notification {
        kind: String,
    },
    SessionEnded {
        reason: Option<String>,
    },
    /// The hook helper showed the agent its owed lines beside a tool
    /// result; `receipt` names them (`core::owed::parse_receipt`). Comes
    /// from the same log line as a `ToolFinished`, and at the same `at`.
    OwedShown {
        receipt: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEvent {
    pub at: SystemTime,
    /// Per-helper-process sequence, for stable ordering within one
    /// instant. The hook helper runs once per event, so it is always 0
    /// from there.
    pub seq: u64,
    /// From `SWITCHBOARD_RECORD_ID` in the pane's environment, when present.
    pub record_id: Option<RecordId>,
    /// The provider's session id (Claude Code `session_id`).
    pub provider_session_id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub transcript_path: Option<PathBuf>,
    pub kind: EventKind,
    /// What began a `SessionStart`: `startup`, `resume`, `clear`,
    /// `compact` or `fork`. `None` on other events and from an older
    /// helper.
    #[serde(default)]
    pub source: Option<String>,
}

/// Append-first log reader. The socket is only a wake-up; `poll` reads
/// from the checkpointed offset and returns new events in order.
pub trait EventSource: Send {
    fn poll(&mut self) -> Vec<SessionEvent>;
    /// Persist the consumed offset; called after the core applied them.
    fn checkpoint(&mut self);
}
