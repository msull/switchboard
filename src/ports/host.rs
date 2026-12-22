//! Process host: where session processes live. The tmux adapter is the
//! product; a fake plays scripted state in tests. From the process-host
//! spike's proposed trait.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

/// Host-side name of a session: `RecordId::host_name()`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostId(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    pub id: HostId,
    pub cwd: PathBuf,
    /// `None` runs the user's login shell; `Some` runs this argv.
    pub command: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    /// Names from `env` that the first process gets and the host does
    /// not keep afterwards, so no other client of the host can read
    /// them back: the launch token and secret values.
    pub hidden: Vec<String>,
    /// A directory that comes first on this session's `PATH`, and on no
    /// other session's: Switchboard's helpers, for an agent.
    pub path_prefix: Option<PathBuf>,
    /// Raw output stream is appended here (`pipe-pane`).
    pub scrollback: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    Running { pid: u32, command: String },
    Exited { code: Option<i32> },
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostStatus {
    pub id: HostId,
    pub liveness: Liveness,
    pub cwd: Option<PathBuf>,
    pub last_activity: Option<SystemTime>,
    /// Pane title (OSC 0/2), which Claude Code and shell integration set.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    pub description: String,
    /// Sessions outlive the app.
    pub persistent: bool,
}

/// A scrollback pipe's boundary, owned by the live pane. Log files
/// append across restarts, so a path alone cannot identify a launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeStart {
    pub pid: u32,
    pub device: u64,
    pub inode: u64,
    pub offset: u64,
}

#[derive(Debug, Default)]
pub struct HostList {
    pub statuses: Vec<HostStatus>,
    pub pipes: HashMap<HostId, PipeStart>,
}

pub trait ProcessHost: Send + Sync {
    /// Usable at all? The app shows the reason when not (tmux missing).
    fn probe(&self) -> Result<HostInfo, String>;
    /// Every session on the host, warm or dead-but-kept. One call, for
    /// the whole board.
    fn list(&self) -> std::io::Result<Vec<HostStatus>>;
    /// Include verified raw log boundaries when the host supports them.
    fn list_with_pipes(&self) -> std::io::Result<HostList> {
        Ok(HostList {
            statuses: self.list()?,
            ..HostList::default()
        })
    }
    /// Fails if a session with this id already exists.
    fn spawn(&self, spec: &SpawnSpec) -> std::io::Result<()>;
    fn status(&self, id: &HostId) -> std::io::Result<HostStatus>;
    /// Rendered screen and history, most recent `lines` (None = all).
    fn snapshot(&self, id: &HostId, lines: Option<usize>) -> std::io::Result<String>;
    /// Raw bytes to the process (keystrokes).
    fn write(&self, id: &HostId, bytes: &[u8]) -> std::io::Result<()>;
    /// `text` then Enter. Text on one line goes as typed keys. Text with
    /// a line break goes as one paste, bracketed when the process asked
    /// for bracketed paste, so a blank line inside it does not submit the
    /// part before. Enter must follow as a separate write after a pause
    /// (a newline in the same chunk reads as a pasted line break to a
    /// TUI), and that pause must not stall the caller: the host reports
    /// only whether the text went out. Callers on the frame use this one;
    /// worker threads use `send_line`.
    fn write_line(&self, id: &HostId, text: &str) -> std::io::Result<()>;
    /// `write_line` for a caller off the frame, which wants the send whole:
    /// text, the pause and Enter have all happened when this returns, so
    /// a queue of these cannot interleave, and a failed Enter is reported.
    fn send_line(&self, id: &HostId, text: &str) -> std::io::Result<()> {
        self.write_line(id, text)
    }
    /// `text` typed as keys, its line breaks as LF, then Enter after the
    /// pause: one prompt that a TUI such as Claude Code takes as typed by
    /// a person, where a paste of more than three lines is marked as
    /// pasted (`spikes/20261207-2116-typed-newline`). Whole like
    /// `send_line`, for a caller off the frame. The default sends it as
    /// `send_line` does, for a host that cannot type a line break.
    fn send_typed(&self, id: &HostId, text: &str) -> std::io::Result<()> {
        self.send_line(id, text)
    }
    /// Take values out of a running session's host-side environment,
    /// where any client of the host could read them; the processes
    /// already running keep theirs. Removes every name in `hidden`, and
    /// every other name the session holds that is not in `keep`, so a
    /// secret renamed since the spawn goes too. The default does
    /// nothing, for a host that keeps no environment of its own.
    fn hide_env(&self, id: &HostId, hidden: &[String], keep: &[String]) -> std::io::Result<()> {
        let _ = (id, hidden, keep);
        Ok(())
    }
    fn kill(&self, id: &HostId) -> std::io::Result<()>;
    /// Ends every session and returns once the server has exited.
    fn shut_down(&self) -> std::io::Result<()>;
    /// The argv an external terminal runs to attach to this session.
    fn attach_command(&self, id: &HostId) -> Vec<String>;
    /// The pid of the server that hosts the sessions, or `None` when no
    /// server is running. Asking never starts one. The default answers
    /// `None`, so a host with no server process (or a fake that does not
    /// care) need not implement it.
    fn server_pid(&self) -> std::io::Result<Option<u32>> {
        Ok(None)
    }
}
