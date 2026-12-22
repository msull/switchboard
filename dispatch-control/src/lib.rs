//! What Dispatch's port speaks: one JSON line in, one JSON line out, on
//! `<Dispatch data dir>/dispatch.sock`, served by `dispatch run`. A
//! client sees tickets as views (never Dispatch's records), asks for an
//! artifact's text, and answers decisions, reorders a queue or takes an
//! issue exactly as the command line would. This crate depends on
//! nothing of Dispatch's or Switchboard's, so the app can show tickets
//! without knowing how they are stored, and a runner on another
//! machine looks the same through a forwarded socket.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

mod client;

pub use client::Client;

/// The socket's file name under Dispatch's data directory.
pub const SOCKET_FILE: &str = "dispatch.sock";

/// One request line: `{"op":"...","kind":"status",...}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub op: String,
    #[serde(flatten)]
    pub body: Body,
}

impl Request {
    #[must_use]
    pub fn new(op: impl Into<String>, body: Body) -> Self {
        Self {
            op: op.into(),
            body,
        }
    }

    pub fn parse(line: &str) -> Result<Self, String> {
        parse_line(line)
    }

    #[must_use]
    pub fn to_line(&self) -> String {
        to_line(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Body {
    /// Every ticket and what the runner is.
    Status,
    /// One ticket in full.
    Ticket { id: String },
    /// The text of a file under a ticket's directory (an artifact, a
    /// review round). `path` is the absolute path a view named.
    Artifact { ticket: String, path: PathBuf },
    /// Answer a pending decision; the runner acts on it on its next pass.
    Decide {
        ticket: String,
        decision: String,
        answer: String,
        #[serde(default)]
        note: Option<String>,
        /// Who answers, when not the owner: `mcp:<device>` for an
        /// orchestrating agent, held to the project's supervisor table.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// A project's queue, reordered when `order` is given.
    Queue {
        project: String,
        #[serde(default)]
        order: Vec<String>,
    },
    /// Make a ticket from the project's source and queue it. `base`
    /// holds `take --base` values, `pr <spec>` for the pull-request form.
    Take {
        project: String,
        issue: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        base: Vec<String>,
    },
    /// A parked ticket back to active.
    Resume { ticket: String },
    /// Close a ticket: its worktrees are removed, and its branch,
    /// directory and record are kept. On a ticket already closed with
    /// its trees kept, the removal is tried again. The answer is the
    /// ticket as it stands, `closing` once the intent is saved; the
    /// runner's next pass does the rest: that work asks the caller's
    /// own control socket, so it is not done while the caller waits on
    /// this reply.
    Close {
        ticket: String,
        #[serde(default)]
        reason: Option<String>,
        /// Who closes, when not the owner: `mcp:<device>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// Where tickets' trees go: read it, set it (`path`), and with
    /// `migrate` move every idle ticket's tree there.
    Worktrees {
        #[serde(default)]
        path: Option<PathBuf>,
        #[serde(default)]
        migrate: bool,
    },
    /// A ticket's events after the cursor `since`, from the runner's
    /// event log.
    Events {
        ticket: String,
        #[serde(default)]
        since: u64,
    },
    /// Start a new supervisor session for the project, replacing the
    /// current one. The answer is the status at once, the intent saved;
    /// the runner's next pass does the work, which asks the caller's own
    /// control socket.
    SupervisorFresh { project: String },
    /// A ticket's tokens by model and its agents' time, per session,
    /// attempt and stage, read from the transcripts its sessions wrote.
    Usage { ticket: String },
    /// What `dispatch brief <project>` prints, as a view.
    Brief { project: String },
    /// A message to the project's current supervisor through the owner
    /// channel, saved before it is typed; the runner types it into the
    /// pane once it is ready. `by` is who sent it, `mcp:<device>`, set by
    /// the app from the paired device, never by the device.
    SupervisorAsk {
        project: String,
        text: String,
        by: String,
        /// The sender's paired device id, set by the app: only that
        /// device reads or withdraws the message by id. An older app
        /// sends none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
    },
    /// Where an owner-channel message stands. With `device`, a message
    /// another device sent reads as unknown; an older app sends none.
    SupervisorAskStatus {
        project: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
    },
    /// Take back an owner-channel message that is still queued: refused
    /// with `NOT_QUEUED` once a delivery carries it. Only the device that
    /// sent it may.
    SupervisorAskWithdraw {
        project: String,
        id: String,
        device: String,
    },
    /// Park a ticket, as `dispatch park` does; the runner stops its work
    /// on its next pass. `by` stamps who parked it.
    Park {
        ticket: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        by: Option<String>,
    },
    /// One ticket's report, as `dispatch report <ticket> --json` prints.
    Report { ticket: String },
}

impl Body {
    /// The request's kind, as the line names it.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Ticket { .. } => "ticket",
            Self::Artifact { .. } => "artifact",
            Self::Decide { .. } => "decide",
            Self::Queue { .. } => "queue",
            Self::Take { .. } => "take",
            Self::Resume { .. } => "resume",
            Self::Close { .. } => "close",
            Self::Worktrees { .. } => "worktrees",
            Self::Events { .. } => "events",
            Self::SupervisorFresh { .. } => "supervisor-fresh",
            Self::Usage { .. } => "usage",
            Self::Brief { .. } => "brief",
            Self::SupervisorAsk { .. } => "supervisor-ask",
            Self::SupervisorAskStatus { .. } => "supervisor-ask-status",
            Self::SupervisorAskWithdraw { .. } => "supervisor-ask-withdraw",
            Self::Park { .. } => "park",
            Self::Report { .. } => "report",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "kebab-case")]
pub enum Reply {
    Status(Status),
    Ticket(TicketView),
    Artifact {
        text: String,
    },
    Decided(DecisionView),
    Queue {
        order: Vec<String>,
    },
    Taken(TicketView),
    Worktrees(WorktreesView),
    Events(EventsView),
    Usage(UsageView),
    Brief(BriefView),
    Ask(AskView),
    /// A ticket's report as `dispatch report --json` prints it.
    Report(serde_json::Value),
    Failed {
        reason: String,
    },
}

/// The first words of a refusal of an owner-channel message to a
/// project with no supervisor session.
pub const NO_SUPERVISOR: &str = "no supervisor";

/// The first words of a refusal of an owner-channel message while the
/// project already holds as many untyped ones as it keeps.
pub const QUEUE_FULL: &str = "queue full";

/// The first words of a refusal to read or withdraw an owner-channel
/// message: an unknown id, or one another device sent, which answer
/// alike.
pub const NO_SUCH_MESSAGE: &str = "no such message";

/// The first words of a refusal to withdraw an owner-channel message
/// that is no longer queued: a delivery carries it, or it was typed.
pub const NOT_QUEUED: &str = "not queued";

/// The supervisor's standing in a brief or a receipt when the app could
/// not be asked; never read as not running.
pub const STANDING_UNKNOWN: &str = "unknown";

/// A supervisor session's standing in words, from whether its pane runs
/// and why a prompt now would be refused (`None`: it would type). The
/// app and `dispatch brief` both word it here, so they agree.
#[must_use]
pub fn supervisor_state(running: bool, refusal: Option<&str>) -> String {
    match (running, refusal) {
        (false, _) => "not running".to_owned(),
        (true, None) => "running, idle".to_owned(),
        (true, Some("busy")) => "running, busy".to_owned(),
        (true, Some(word)) => format!("running, not ready: {word}"),
    }
}

/// Why a queued owner-channel message waits, from the same inputs as
/// `supervisor_state`.
#[must_use]
pub fn queued_reason(running: bool, refusal: Option<&str>) -> String {
    match (running, refusal) {
        (false, _) => {
            "no supervisor running; queued until it is resumed, dropped if it is replaced"
                .to_owned()
        }
        (true, None) => "supervisor idle; typed on the runner's next pass".to_owned(),
        (true, Some(word)) => format!("supervisor {word}"),
    }
}

/// A brief's supervisor line with the session's standing after it.
#[must_use]
pub fn with_standing(line: &str, standing: &str) -> String {
    format!("{line}; {standing}")
}

/// What `dispatch brief <project>` prints, as data: what a supervisor,
/// or an agent driving the project, reads first.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BriefView {
    pub project: String,
    /// The supervisor's standing in one line.
    pub supervisor: String,
    /// Whether the runner runs the build on disk, in one line.
    pub build: String,
    /// The project's slots in one line; empty from an older runner.
    #[serde(default)]
    pub slots: String,
    /// The project's open tickets.
    pub tickets: Vec<BriefTicket>,
    /// Every decision waiting on the owner.
    pub waiting: Vec<BriefDecision>,
    /// The project's last events, as `dispatch events` prints them.
    pub events: Vec<String>,
    /// The event log's last seq, to follow from.
    pub follow_from: u64,
    pub subscriptions: Vec<BriefSubscription>,
    pub worktrees: Vec<BriefWorktree>,
    /// Where the supervisor keeps its hand-off, and its text if any.
    pub handoff_path: PathBuf,
    pub handoff: Option<String>,
    /// Owner-channel messages not delivered yet: queued, or typed and
    /// not yet seen in the supervisor's conversation.
    pub asks: Vec<AskView>,
    /// The supervisor's record id, for a reader that adds its standing
    /// to `supervisor` (the app, `dispatch brief`); `None` with no
    /// session.
    pub supervisor_session: Option<String>,
}

/// One open ticket in a brief.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BriefTicket {
    pub id: String,
    /// Its source, stage, state and cost so far, in one line.
    pub line: String,
}

/// One decision waiting on the owner, in a brief.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BriefDecision {
    pub ticket: String,
    pub decision: String,
    pub stage: String,
    pub name: String,
    pub question: String,
    pub options: Vec<String>,
    /// The exact command line that answers it, `<answer>` left open.
    pub decide: String,
}

/// One subscription in a brief: what the runner has not typed yet.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BriefSubscription {
    pub ticket: String,
    pub since: u64,
    pub undelivered: usize,
    /// The last few undelivered lines.
    pub lines: Vec<String>,
}

/// One open worktree in a brief.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BriefWorktree {
    pub ticket: String,
    pub lane: String,
    pub path: PathBuf,
}

/// An owner-channel message to a project's supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AskView {
    pub id: String,
    pub project: String,
    pub text: String,
    pub by: String,
    /// `queued` (nothing typed; can be withdrawn), `typed` (keys sent,
    /// not yet seen in the conversation), `delivered` (seen there),
    /// `dropped` (the supervisor it was for was replaced or killed) or
    /// `withdrawn`. The app adds `answered` from the transcript.
    pub state: String,
    /// The supervisor session it was typed into.
    pub session: Option<String>,
    pub created_ms: u64,
    pub delivered_ms: Option<u64>,
    /// The supervisor session it was accepted for; `None` on a message
    /// from before this was kept, which goes to the current one.
    pub to: Option<String>,
    /// The conversation (resume handle) it was typed into.
    pub resume: Option<String>,
    /// Why it was dropped, why a typed one is unconfirmed, or, filled
    /// in by the app, why a queued one waits.
    pub reason: Option<String>,
    /// The supervisor's standing, filled in by the app (`running, idle`,
    /// `not running`, ...).
    pub supervisor: Option<String>,
}

/// Tokens one model spent, summed over the messages counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Tokens {
    /// Uncached input; cache writes and reads are counted apart.
    pub input: u64,
    /// Output, thinking included.
    pub output: u64,
    /// Written to the prompt cache, both lifetimes.
    pub cache_write: u64,
    /// The part of `cache_write` kept for an hour, which costs more.
    pub cache_write_1h: u64,
    /// Read from the prompt cache.
    pub cache_read: u64,
    /// Messages counted, each once however many records it spanned.
    pub messages: u64,
}

impl Tokens {
    /// `other` added into these.
    pub fn add(&mut self, other: &Tokens) {
        self.input += other.input;
        self.output += other.output;
        self.cache_write += other.cache_write;
        self.cache_write_1h += other.cache_write_1h;
        self.cache_read += other.cache_read;
        self.messages += other.messages;
    }
}

/// Every model's tokens in `from` added into `into`.
pub fn add_models(into: &mut BTreeMap<String, Tokens>, from: &BTreeMap<String, Tokens>) {
    for (model, t) in from {
        into.entry(model.clone()).or_default().add(t);
    }
}

/// Where a session's figures came from, or why it has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UsageSource {
    /// Read from its transcripts.
    #[default]
    Transcript,
    /// A transcript is gone; its figures are the ones read before.
    Record,
    /// No transcript was ever recorded or read for it.
    NotFound,
    /// A Codex or command session: only its span is known.
    NotCounted,
    /// Neither the record nor the pipeline copy says what ran it.
    KindUnknown,
}

/// One session a ticket started, as counted.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionUsage {
    /// `agent`, `rebaser`, `plan reviewer`, `planner`, `round N
    /// reviewer <name>`, `round N fixer` or `rewriter`.
    pub role: String,
    /// `claude`, `codex` or `command`; empty when unknown.
    pub kind: String,
    /// The kind was read from the ticket's pipeline copy, which a
    /// restart may have replaced since.
    pub kind_from_pipeline: bool,
    /// Switchboard's record id; none for a command reviewer.
    pub session: Option<String>,
    /// Where the figures came from, or why there are none.
    pub source: UsageSource,
    /// Tokens by model name.
    pub models: BTreeMap<String, Tokens>,
    /// First to last counted record; for a session not counted, its
    /// round's or attempt's span.
    pub span_ms: u64,
    /// Inside turns, less the time an `AskUserQuestion` waited.
    pub active_ms: u64,
    /// `AskUserQuestion` calls waiting on their answers.
    pub asking_ms: u64,
    /// Between turns.
    pub idle_ms: u64,
}

/// One attempt's sessions, and their tokens added up.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AttemptUsage {
    /// The attempt's stage.
    pub stage: String,
    /// The attempt's number within its stage.
    pub n: u32,
    /// The attempt's context.
    pub context: String,
    /// Its sessions' tokens by model name.
    pub models: BTreeMap<String, Tokens>,
    /// In the order the attempt names them.
    pub sessions: Vec<SessionUsage>,
}

/// One stage's tokens, its attempts added up.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StageUsage {
    /// The stage's name.
    pub stage: String,
    /// Its attempts' tokens by model name.
    pub models: BTreeMap<String, Tokens>,
}

/// A ticket's usage, rolled up for a reader.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageView {
    /// The ticket's id.
    pub ticket: String,
    /// Across every attempt.
    pub models: BTreeMap<String, Tokens>,
    /// In the order the stages first ran.
    pub stages: Vec<StageUsage>,
    /// In attempt order.
    pub attempts: Vec<AttemptUsage>,
    /// Sessions whose source is `NotCounted`.
    pub not_counted: u32,
    /// Sessions whose source is `NotFound`.
    pub not_found: u32,
    /// Sessions whose source is `KindUnknown`.
    pub kind_unknown: u32,
}

/// A ticket's events after a cursor, from the runner's log.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EventsView {
    /// This ticket's events with `seq > since`, in order, none withdrawn
    /// and no `void` lines.
    pub events: Vec<EventView>,
    /// The highest seq read, of any ticket, or `since`: the next cursor.
    pub last: u64,
    /// Seqs this ticket's `void` lines in the batch withdraw, so a
    /// client drops ones it cached earlier.
    pub withdrawn: Vec<u64>,
}

/// One line of the runner's event log, as a reader needs it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EventView {
    pub seq: u64,
    pub at_ms: u64,
    /// The attempt's or decision's stage, else the ticket's stage then.
    pub stage: String,
    /// What happened, as the log's word: `stage`, `attempt-ended`,
    /// `answered`, ...
    pub kind: String,
    /// One short line for a person.
    pub text: String,
    /// The attempt it is about, as stage and number.
    pub attempt: Option<(String, u32)>,
    /// The decision it is about, by id.
    pub decision: Option<String>,
    /// The commit it names.
    pub head: Option<String>,
    /// The pull request it names.
    pub url: Option<String>,
}

/// The worktree root after a `worktrees` request, and what a migration
/// moved or left where it was (ticket id, why).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreesView {
    pub root: PathBuf,
    pub moved: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

impl Reply {
    pub fn failed(reason: impl Into<String>) -> Self {
        Self::Failed {
            reason: reason.into(),
        }
    }

    pub fn parse(line: &str) -> Result<Self, String> {
        parse_line(line)
    }

    #[must_use]
    pub fn to_line(&self) -> String {
        to_line(self)
    }
}

/// Which build of `dispatch` a process runs, or a file on disk holds.
/// A runner keeps the binary it started with after the file is
/// replaced, so what it recorded at its start is compared with the file
/// now: unequal means it runs an older build.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BuildId {
    /// The app version the binary was built from; blank when the runner
    /// predates this field.
    pub version: String,
    /// The executable's modification time in ms, as `stat` showed it
    /// when the process started; 0 when unknown.
    pub mtime_ms: u64,
    /// The executable's length in bytes, beside `mtime_ms`.
    pub len: u64,
}

impl BuildId {
    /// The file at `path` as `stat` shows it now, following symlinks,
    /// stamped with `version`; `None` when it cannot be read.
    #[must_use]
    pub fn of_exe(path: &Path, version: &str) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        Some(Self {
            version: version.to_owned(),
            mtime_ms,
            len: meta.len(),
        })
    }

    /// For a person: `0.8.1 (12345678 bytes, mtime 1730000000000 ms)`, or
    /// `unknown` for a runner from before builds were recorded.
    #[must_use]
    pub fn label(&self) -> String {
        if self.version.is_empty() {
            return "unknown".to_owned();
        }
        if self.mtime_ms == 0 && self.len == 0 {
            return self.version.clone();
        }
        format!(
            "{} ({} bytes, mtime {} ms)",
            self.version, self.len, self.mtime_ms
        )
    }
}

/// Why a runner counts as older than the binary it would restart into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleWhy {
    /// The runner records no build: it started before builds were.
    Unrecorded,
    /// The runner was built from another app version.
    Version,
    /// Same version, but the file on disk is not the one it started.
    Build,
}

impl StaleWhy {
    /// The reason as a clause: "it runs <this>".
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Self::Unrecorded => "a build from before builds were recorded",
            Self::Version => "a build of another app version",
            Self::Build => "a build other than the `dispatch` on disk",
        }
    }
}

/// Whether the runner that recorded `runner` is older than what a
/// restart would run: an app at `wanted_version`, and the binary
/// `on_disk` when it could be read. The first rule that matches names
/// the reason. Builds compare for inequality only: an install may keep
/// the archive's times, so a later file is not always a newer mtime.
#[must_use]
pub fn stale(
    runner: &BuildId,
    wanted_version: &str,
    on_disk: Option<&BuildId>,
) -> Option<StaleWhy> {
    if runner.version.is_empty() {
        return Some(StaleWhy::Unrecorded);
    }
    if runner.version != wanted_version {
        return Some(StaleWhy::Version);
    }
    let known = |b: &BuildId| b.mtime_ms != 0 && b.len != 0;
    match on_disk {
        Some(disk)
            if known(runner)
                && known(disk)
                && (runner.mtime_ms != disk.mtime_ms || runner.len != disk.len) =>
        {
            Some(StaleWhy::Build)
        }
        _ => None,
    }
}

/// The runner and everything it drives.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// Dispatch's data directory, where tickets and their files live.
    pub data_dir: PathBuf,
    /// Where tickets' trees go unless a pipeline says otherwise.
    pub worktrees: PathBuf,
    /// The projects with a pipeline file, each with its queue.
    pub projects: Vec<ProjectView>,
    pub tickets: Vec<TicketView>,
    /// The build the runner started with. Blank from a runner older than
    /// this field, which reads as stale.
    pub runner: BuildId,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectView {
    pub name: String,
    /// Ticket ids in queue order.
    pub queue: Vec<String>,
    /// The policy's limit on tickets with something running at once.
    pub slots: u32,
    /// The policy's limit on decisions that may wait on the user before
    /// nothing new starts.
    pub waiting_on_me: u32,
    /// Active tickets that hold one of `slots`: a running attempt or a
    /// resource, at a stage that counts.
    pub running: u32,
    /// Active tickets at a stage outside the limit (`counts = false`),
    /// which hold no slot whatever runs there.
    #[serde(default)]
    pub waiting_outside: u32,
    /// Pending decisions across the project's tickets, against
    /// `waiting_on_me`.
    pub pending: u32,
    /// The policy's floor for free space on the worktrees' volume, in
    /// GB; nothing new starts under it.
    #[serde(default)]
    pub min_free_gb: u32,
    /// Free space on the worktrees' volume now, in GB.
    #[serde(default)]
    pub free_gb: Option<u32>,
    /// The project's supervisor, when its live pipeline has a
    /// `[supervisor]` table.
    #[serde(default)]
    pub supervisor: Option<SupervisorView>,
}

/// A project's supervisor session as the page shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorView {
    /// Switchboard's record id of the session now, if there is one.
    pub session: Option<String>,
    /// When the session now was asked for, in Unix ms; 0 without one.
    pub created_ms: u64,
    /// The `[supervisor]` table changed since the session was seeded.
    pub seed_stale: bool,
    /// How many sessions it replaced.
    pub replaced: u32,
    /// A fresh one is asked for and the runner has yet to start it.
    pub fresh_pending: bool,
    /// Why the last fresh, resume or kill failed.
    pub error: Option<String>,
    /// The decisions, by name, the supervisor may answer; every other
    /// one is the owner's. `None` is a runner too old to say, which is
    /// never the same as an empty list.
    pub decides: Option<Vec<String>>,
}

impl ProjectView {
    /// `2 of 4 slots in use`, and `, 4 waiting outside the limit` when
    /// tickets stand at stages that hold no slot.
    #[must_use]
    pub fn slots_line(&self) -> String {
        let outside = match self.waiting_outside {
            0 => String::new(),
            n => format!(", {n} waiting outside the limit"),
        };
        format!("{} of {} slots in use{outside}", self.running, self.slots)
    }

    /// Nothing new starts: every slot is taken, or too much waits.
    #[must_use]
    pub fn held(&self) -> Option<String> {
        if self.running >= self.slots {
            Some(format!("all {} slots in use", self.slots))
        } else {
            self.held_outside_slots()
        }
    }

    /// `held` for a ticket that needs no slot: the other limits.
    #[must_use]
    pub fn held_outside_slots(&self) -> Option<String> {
        if let Some(free) = self.free_gb.filter(|free| *free < self.min_free_gb) {
            Some(format!(
                "{free} GB free on the worktrees' volume, the policy wants {}",
                self.min_free_gb
            ))
        } else if self.pending >= self.waiting_on_me {
            Some(format!(
                "{} decision(s) waiting, the limit is {}",
                self.pending, self.waiting_on_me
            ))
        } else {
            None
        }
    }
}

/// Where a ticket stands: the record as a reader needs it, with the
/// pipeline's stage names resolved and every id as a string.
// Each flag is one fact of the record for a reader to test by name.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketView {
    pub id: String,
    pub project: String,
    /// The source's kind: `github` for an issue, `pull-request` for
    /// someone else's work, `task-file` or `manual`.
    pub kind: String,
    pub number: Option<u64>,
    /// What names a manual ticket, which has no number: the tracker key
    /// it was taken with (`ABC-123`), or its own id when taken without
    /// one. `None` for every other source.
    pub key: Option<String>,
    pub title: String,
    pub body: String,
    pub url: Option<String>,
    pub labels: Vec<String>,
    /// `active`, `parking`, `parked`, `closing` or `closed`.
    pub state: String,
    /// Why, for a parked or closed ticket.
    pub reason: Option<String>,
    /// The pipeline's stages in order.
    pub stages: Vec<String>,
    /// Beside `stages`, each stage's external gate check (`pr-checks`,
    /// `pr-merged`, `review-finalized`), or `None`.
    pub stage_checks: Vec<Option<String>>,
    /// Index into `stages` of the current one; past the end when done.
    pub stage: usize,
    pub tree: Option<PathBuf>,
    /// The tree is removed: the ticket closed. `tree` still says where
    /// it was.
    pub tree_removed: bool,
    /// Why a close left the trees in place, when it did.
    pub trees_kept: Option<String>,
    /// `close` would start a close: parked, or active with nothing
    /// open. A tree with changes is refused only when it runs.
    pub closable: bool,
    /// `close` would try the removal of the kept trees again.
    pub trees_retryable: bool,
    /// The paths a close would remove, in the order it removes them:
    /// each lane with a repository of its own, then the ticket's tree.
    /// Empty for a pipeline that works in place.
    pub removes: Vec<PathBuf>,
    pub lanes: Vec<LaneView>,
    pub attempts: Vec<AttemptView>,
    pub decisions: Vec<DecisionView>,
    /// The Switchboard project the ticket's sessions live under.
    pub root_project: Option<String>,
    /// The session a card shows: the latest attempt's.
    pub current_session: Option<String>,
    /// The resources the ticket holds.
    pub holds: Vec<String>,
    /// What the ticket waits for: a repository's first clone, as `the
    /// clone of the tree` or `the clone of lane <name>`, or a resource
    /// and who holds it, as `my-dev, held by baea8dbe (#56)`.
    pub waiting_for: Option<String>,
    /// The ticket stands at a stage outside the project's `slots`.
    #[serde(default)]
    pub outside_limit: bool,
    /// That the ticket waits for a slot, in the words to show: `waiting
    /// for a slot`, or `answered, waiting for a slot` when the owner's
    /// answer is what waits.
    #[serde(default)]
    pub slot_wait: Option<String>,
    /// The lanes served for its stages that are not stopped.
    pub services: Vec<ServiceView>,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// The files a reader opens next, filled for a single ticket's view
    /// and left empty in a status, which reads no directories.
    pub paths: PathsView,
    /// Every restart, oldest first.
    pub restarts: Vec<RestartView>,
    /// The pipeline's `[after] park` command of the latest park, once
    /// started.
    pub park_command: Option<CommandView>,
    /// The pipeline's `[after] close` command, once a close started it.
    pub close_command: Option<CommandView>,
}

/// One run of a pipeline's `[after]` command.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandView {
    /// Its output.
    pub log: PathBuf,
    pub started_ms: u64,
    /// `None` while it may still run.
    pub ended_ms: Option<u64>,
    /// Why it failed; `None` once ended is exit 0.
    pub failed: Option<String>,
}

impl CommandView {
    /// How `show` reads it after `park command` or `close command`:
    /// `: running since <when>`, `: ok` or ` failed: <why>`, then the log.
    #[must_use]
    pub fn line(&self, name: &str, since: &str) -> String {
        let log = self.log.display();
        match (&self.ended_ms, &self.failed) {
            (None, _) => format!("{name}: running since {since}; {log}"),
            (Some(_), None) => format!("{name}: ok; {log}"),
            (Some(_), Some(why)) => format!("{name} failed: {why}; {log}"),
        }
    }
}

/// A restart: the ticket put at a stage under a fresh copy of the live
/// pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RestartView {
    /// When it applied.
    pub at_ms: u64,
    /// The stage it stood at.
    pub from: String,
    /// The stage it was put at.
    pub to: String,
    /// The copy earlier attempts ran under.
    pub before: PathBuf,
    /// The copy the restart wrote.
    pub after: PathBuf,
    /// Attempts discarded, as `stage/n`.
    pub discarded: Vec<String>,
    /// Branches moved back, as `key from → to` with short heads.
    pub reset: Vec<String>,
    /// Lanes whose setup runs again.
    pub setup_again: Vec<String>,
}

impl TicketView {
    /// How a lane's last bring-up reads in `show`: `brought_up`'s words,
    /// then what the resolution review of its conflict made of it, once
    /// one began. `None` for a lane never brought up.
    #[must_use]
    pub fn lane_brought_up(&self, l: &LaneView) -> Option<String> {
        let by = l.brought_up_by?;
        let text = brought_up(by, l.brought_up_commits, l.rebase_conflicts);
        let pass = l
            .rebase_conflicts
            .and_then(|_| self.attempts.iter().find(|a| reviews_resolution(a, l)));
        Some(match pass {
            Some(a) => format!("{text}, {}", review_outcome(a)),
            None => text,
        })
    }

    /// What a resolution review read, in the same words: the conflicted
    /// bring-up of its lane.
    #[must_use]
    pub fn resolution_conflict(&self, a: &AttemptView) -> Option<String> {
        let l = self.lanes.iter().find(|l| reviews_resolution(a, l))?;
        Some(rebased_with_conflicts(l.rebase_conflicts?, Some(a)))
    }
}

/// `a` is the resolution review of the lane's last bring-up.
fn reviews_resolution(a: &AttemptView, l: &LaneView) -> bool {
    a.stage == RESOLUTION && a.context == l.name && l.resolution == Some(a.n)
}

/// Where a ticket's documents are, and its pull request.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsView {
    /// The plan as it stands: an open review's copy, else the newest
    /// complete one; `plan_files` has it per lane.
    pub plan: Option<PathBuf>,
    /// The stage whose attempt wrote `plan`; none from an older runner.
    pub plan_stage: Option<String>,
    /// `plan` is a plan review's copy, its review open or finished.
    pub plan_reviewed: bool,
    /// `plan` is a plan review's copy whose review is still open, so the
    /// planner may still be editing it.
    pub plan_reviewing: bool,
    /// The newest round of that review, from its feedback files or a
    /// `revise` answer; none before the first round's feedback.
    pub plan_round: Option<u32>,
    /// The latest review round's findings: a code review round's
    /// aggregated feedback, else the plan review's latest round file.
    pub round_file: Option<PathBuf>,
    /// The latest code review summary.
    pub review_summary: Option<PathBuf>,
    /// The latest notes for a human gate; `notes_files` has them per
    /// lane.
    pub notes: Option<PathBuf>,
    /// The last pull request an attempt bound to.
    pub pr_url: Option<String>,
    /// That pull request's head when the attempt bound it.
    pub pr_head: Option<String>,
    /// The plan review's round files, first to last.
    pub plan_rounds: Vec<PlanRoundView>,
    /// The plan as it stands, one file per lane when the stage that last
    /// wrote it runs per lane, in pipeline lane order, a lane's open
    /// review copy standing in for its own lane; else the one `plan`
    /// names.
    pub plan_files: Vec<LaneFile>,
    /// The notes, the same way.
    pub notes_files: Vec<LaneFile>,
    /// `plan` is, or a rerun started from, a failed plan review's copy
    /// the owner had revised; none from an older runner.
    pub plan_revised: Option<PlanRevision>,
}

/// The failed plan review attempt whose revised copy the shown plan is
/// or was started from.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanRevision {
    /// That attempt's number.
    pub attempt: u32,
    /// Who answered `revise` (`you` or `supervisor`).
    pub by: String,
    /// That attempt's copy.
    pub path: PathBuf,
}

/// One lane's copy of a ticket's document, or the ticket's only one.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LaneFile {
    /// The lane it was written in; none for a stage that runs once.
    pub lane: Option<String>,
    /// The stage whose attempt wrote it.
    pub stage: String,
    /// Where it is.
    pub path: PathBuf,
    /// Written by a plan review whose review is still open, so the
    /// planner may still be editing it.
    pub reviewing: bool,
    /// The newest round of the plan review that wrote it, as
    /// `PathsView::plan_round` counts; none for any other writer.
    pub round: Option<u32>,
}

/// One plan review round's files.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanRoundView {
    /// The round's number, from 1.
    pub n: u32,
    /// The reviewer's feedback file.
    pub feedback: PathBuf,
    /// The response, when it exists.
    pub response: Option<PathBuf>,
    /// Who opened the round with an objection to the finished review
    /// (`you` or `supervisor`, Dispatch's `BY_HAND` and
    /// `BY_SUPERVISOR`); none for the reviewer's own round. The ticket
    /// page matches `supervisor` to title the round "owner, via the
    /// supervisor" and reads any other value as the owner.
    pub by: Option<String>,
}

/// A lane served for a stage, as Switchboard's service session.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceView {
    pub lane: String,
    /// Where it answers, once it has a port.
    pub url: Option<String>,
    /// `before`, `starting`, `ready`, `failed: <why>` or `stopped`.
    pub state: String,
    pub session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)] // independent facts about the lane
pub struct LaneView {
    pub name: String,
    pub worktree: PathBuf,
    pub branch: String,
    pub chosen: bool,
    pub setup_done: bool,
    /// The lane's worktree is removed: the ticket closed.
    pub removed: bool,
    /// The commit the lane was cut from, or the base it was last
    /// brought up to.
    pub base_sha: Option<String>,
    /// The latest head an attempt in this lane recorded.
    pub head: Option<String>,
    /// The last head a refresh pushed to the lane's branch.
    pub pushed_head: Option<String>,
    /// The lane's last bring-up resolved a rebase that conflicted: how
    /// many commits conflicted, 0 when they could not be listed.
    pub rebase_conflicts: Option<u32>,
    /// The `n` of the resolution review of that bring-up, once one began.
    pub resolution: Option<u32>,
    /// Who brought the lane up last, once it was.
    pub brought_up_by: Option<BroughtUpBy>,
    /// That bring-up rebased commits of the branch's own rather than
    /// moving it.
    pub brought_up_commits: bool,
    /// Dispatch's clone holding the lane's branch; filled in a single
    /// ticket's view only.
    pub clone: Option<PathBuf>,
    /// The lanes whose pull requests merge before this one's, from the
    /// ticket's pipeline.
    pub merge_after: Vec<String>,
    /// The merge also waits for the whole base pipeline on their merge
    /// commit.
    pub merge_after_run: bool,
    /// The merge also waits for this step of that pipeline to pass.
    pub merge_after_step: Option<String>,
    /// For a pull request's lane, the head the ticket stands at: the
    /// last move's, else the head when taken.
    pub pr_ticket_head: Option<String>,
    /// What the last git fetch of the pull request's branch found.
    pub pr_seen_head: Option<String>,
    /// What the provider last said the open pull request's head was.
    pub pr_reported_head: Option<String>,
    /// Every fast-forward of the lane to a new head, oldest first.
    pub pr_moves: Vec<HeadMoveView>,
    /// The base the ticket was taken on for this lane, when it is not
    /// the pipeline's: `feature-x`, `feature-x (PR #12)`, `commit
    /// 1a2b3c4d`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
}

/// A pull request's lane fast-forwarded to a new head before a stage.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HeadMoveView {
    /// The stage whose start it came before.
    pub stage: String,
    /// The head before the move.
    pub from: String,
    /// The head after it.
    pub to: String,
    /// When it moved, in milliseconds.
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AttemptView {
    pub stage: String,
    pub n: u32,
    pub context: String,
    /// The pull request head the attempt was made at, when its lane has
    /// moved to a new one since; absent when it is current.
    pub made_at_head: Option<String>,
    /// `agent`, `workflow`, `review` or `gate-only`.
    pub kind: String,
    /// `starting`, `running`, `complete`, `failed` or `cancelled`.
    pub state: String,
    pub reason: Option<String>,
    /// The Switchboard session, when the attempt has one.
    pub session: Option<String>,
    /// The Switchboard review run, when the attempt has one.
    pub run: Option<String>,
    /// Artifact name and its file.
    pub artifacts: Vec<(String, PathBuf)>,
    /// The head the attempt's result is bound to, once complete.
    pub head: Option<String>,
    /// The stage's checks, once the agent stopped and they started: the
    /// head they ran at and their exit, none while they run.
    pub checks: Option<ChecksView>,
    /// The pull request a `pr-checks` gate is bound to, once looked up.
    pub pr: Option<PullRequestView>,
    /// A code review attempt's rounds, first to last.
    pub rounds: Vec<ReviewRoundView>,
    /// The history rewrite a code review attempt made as it completed.
    pub rewrite: Option<RewriteView>,
    /// When each nudge was typed into the agent's session after it
    /// stopped with its tree not clean, in ms.
    pub nudges: Vec<u64>,
    /// The artifact names that are secret: listed, never read.
    pub secret: Vec<String>,
    /// The secret artifacts whose files were deleted.
    pub forgotten: Vec<String>,
    /// While the open attempt's merge question is held behind another
    /// lane's merge, what it waits for: `backend's merge`. `None` once
    /// released, never held, or the attempt ended.
    pub waits: Option<String>,
    /// When that wait began, in ms.
    pub waits_since_ms: Option<u64>,
    /// The open attempt's sessions whose missing artifact is not yet
    /// counted against them, because their last Stop listed background
    /// work or a wakeup the app still holds them for.
    pub held: Vec<HeldView>,
    /// The files the stage's evidence directory held when Dispatch last
    /// listed it: as its writer finished, or while a human gate is open
    /// on every pass; empty without one.
    pub evidence: Vec<EvidenceView>,
    /// Paths under the evidence directory kept on disk but not listed,
    /// because they were over a cap.
    pub evidence_over_cap: Vec<String>,
    /// When the evidence directory was removed, in ms.
    pub evidence_swept_ms: Option<u64>,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
}

/// One file of an attempt's evidence directory.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EvidenceView {
    /// Absolute, so the app can open or reveal it as it is.
    pub path: PathBuf,
    /// The path under the evidence directory.
    pub rel: String,
    pub bytes: u64,
    pub modified_ms: u64,
}

/// One session's hold, as `show` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HeldView {
    /// The held agent's Switchboard session id.
    pub session: String,
    /// Background task kinds, then `wakeup` or `recurring wakeup`.
    pub pending: Vec<String>,
    /// The earliest one-shot wakeup's fire time, in ms.
    pub wakeup_at_ms: Option<u64>,
    /// When the app stops holding it, in ms.
    pub until_ms: u64,
}

impl AttemptView {
    /// Whether the artifact `name` is secret, so nothing may ask to
    /// read it.
    #[must_use]
    pub fn is_secret(&self, name: &str) -> bool {
        self.secret.iter().any(|s| s == name)
    }

    /// Whether the file at `path` is one of this attempt's secret
    /// artifacts.
    #[must_use]
    pub fn secret_at(&self, path: &std::path::Path) -> bool {
        self.artifacts
            .iter()
            .any(|(name, p)| p == path && self.is_secret(name))
    }
}

/// A code review attempt's rewrite of its branch's commits.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RewriteView {
    /// `fold` or `one`.
    pub mode: String,
    /// The head the checks passed at.
    pub before: String,
    /// The head the rewrite produced, once it did.
    pub after: Option<String>,
    /// Commits ahead of the base before the rewrite.
    pub from: u32,
    /// Commits ahead of the base after it.
    pub to: u32,
    /// Why history was left as it was.
    pub skipped: Option<String>,
    /// The names folded messages carried that neither their commit nor
    /// the tree has.
    pub stale: Vec<String>,
    /// What became of those messages: "being rewritten" while the
    /// rewriter runs, "rewritten, a → b", "rewritten, a → b, but …" when
    /// the reworded message still names something (with "; kept as
    /// rewritten" once accepted), "kept as written", or why a rewrite
    /// failed; absent while it is first asked.
    pub message: Option<String>,
    /// The head carrying the reworded messages, once the branch moved
    /// there.
    pub message_head: Option<String>,
    /// Whether the last rewrite failed or left a message that still names
    /// something; `message` says how.
    pub message_failed: bool,
    /// The session of the agent rewording them, once it started.
    pub message_session: Option<String>,
}

/// One round of a code review: what every reviewer read, what each
/// said, and what became of the findings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewRoundView {
    pub n: u32,
    pub base: String,
    pub head: String,
    /// `reviewing`, `converged`, `findings`, `fixing`, `fixed`,
    /// `accepted` or `failed: <why>`.
    pub state: String,
    pub open_points: u32,
    /// The head after the implementer's commits, once it stopped.
    pub head_after: Option<String>,
    /// Each reviewer's name and state: `starting`, `running`, `clean`,
    /// `findings` or `failed: <why>`.
    pub reviewers: Vec<(String, String)>,
    /// The aggregated findings, once every reviewer finished.
    pub feedback: Option<PathBuf>,
    /// The implementer's response to them, once written.
    pub response: Option<PathBuf>,
    /// When each nudge was typed into the implementer's session, in ms.
    pub nudges: Vec<u64>,
    /// The owner's note scoping the round's fix pass: the one the round
    /// took, or an answer's not yet acted on while the round waits.
    pub fix_note: Option<String>,
    /// How the fix pass reads `fix_note`: the points it selects, or that
    /// all pass. `None` from an older runner.
    pub fix_selection: Option<String>,
    /// The points the fixer skipped under a fix note that names no
    /// number, once its pass finished: `<id>: <reason>` each. Empty from
    /// an older runner.
    pub fix_skipped: Vec<String>,
}

/// How an attempt's or a round's nudges read on the page: `None` for
/// none, else `nudged once` or `nudged N times`.
#[must_use]
pub fn nudged(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("nudged once".into()),
        n => Some(format!("nudged {n} times")),
    }
}

/// The most of any ticket file `Body::Artifact` reads, in source bytes.
/// Switchboard's port caps a file it reads at the same number, so a file
/// Dispatch reads is never refused again on the way to a device.
pub const FILE_TEXT_MAX: u64 = 768 * 1024;

const TOO_LARGE: &str = "too large (";

/// The reason Dispatch refuses an artifact over [`FILE_TEXT_MAX`] with. It
/// starts with a stable prefix carrying the size, which [`too_large_len`]
/// reads back, so a client never matches the free text after it.
#[must_use]
pub fn too_large_reason(path: &Path, len: u64) -> String {
    format!(
        "{TOO_LARGE}{len} bytes): {} is over the {FILE_TEXT_MAX} bytes shown inline; open it instead",
        path.display()
    )
}

/// The size in a reason [`too_large_reason`] wrote, or `None` for any
/// other reason, including a runner's from before the prefix existed.
#[must_use]
pub fn too_large_len(reason: &str) -> Option<u64> {
    let rest = reason.strip_prefix(TOO_LARGE)?;
    let (len, _) = rest.split_once(" bytes)")?;
    len.parse().ok()
}

/// The stage name of a resolution review's attempts: the one review
/// pass a conflicted bring-up gets after the pipeline's last code review.
pub const RESOLUTION: &str = "resolution";

/// How many commits a rebase conflicted in, as the page and a
/// resolution reviewer read it: `1 commit`, `N commits`, or `commits it
/// could not list` for 0.
#[must_use]
pub fn commit_count(commits: u32) -> String {
    match commits {
        0 => "commits it could not list".to_owned(),
        1 => "1 commit".to_owned(),
        n => format!("{n} commits"),
    }
}

/// Who rewrote a lane's branch onto its new base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BroughtUpBy {
    /// git alone: the branch moved, or rebased without a conflict.
    Git,
    /// A rebaser agent finished the rebase.
    Rebaser,
    /// A rebase finished by hand, adopted by a `recheck` or `rerun`
    /// answer.
    Hand,
    /// A rebaser failed or was cancelled with no answer since: the record
    /// cannot tell whether it or a hand rebase finished the work.
    Stopped,
}

/// How a bring-up reads in the event log and in `show`. `commits` is
/// whether the branch had commits of its own; `conflicts` is how many of
/// them conflicted (0 when they could not be listed), `None` when no
/// conflict is on record.
#[must_use]
pub fn brought_up(by: BroughtUpBy, commits: bool, conflicts: Option<u32>) -> String {
    if !commits {
        return "brought up with no commits of its own".to_owned();
    }
    let who = match by {
        BroughtUpBy::Git => return "rebased cleanly".to_owned(),
        BroughtUpBy::Rebaser => "rebased by the rebaser",
        BroughtUpBy::Hand => "rebased by hand (adopted)",
        BroughtUpBy::Stopped => "rebased after the rebaser stopped",
    };
    match conflicts {
        Some(n) => format!("{who}, conflicts in {}", commit_count(n)),
        None => who.to_owned(),
    }
}

/// How a bring-up that had conflicts reads on the page:
/// how many commits conflicted, then what its resolution review (the
/// `resolution` attempt `pass`) made of it, once one began.
#[must_use]
pub fn rebased_with_conflicts(commits: u32, pass: Option<&AttemptView>) -> String {
    let text = format!("rebased with conflicts in {}", commit_count(commits));
    match pass {
        Some(a) => format!("{text}, {}", review_outcome(a)),
        None => text,
    }
}

/// What a resolution review (the `resolution` attempt `pass`) made of
/// the conflict it read.
fn review_outcome(a: &AttemptView) -> String {
    let points = |k: u32| {
        if k == 1 {
            "1 point".to_owned()
        } else {
            format!("{k} points")
        }
    };
    let last = a.rounds.last();
    match a.state.as_str() {
        "complete" => match last {
            Some(r) if r.state == "accepted" => {
                format!("accepted with {} open", points(r.open_points))
            }
            Some(r) if r.head_after.is_some() => {
                format!("reviewed: {} fixed", points(r.open_points))
            }
            _ => "reviewed".to_owned(),
        },
        "failed" | "cancelled" => "review failed".to_owned(),
        _ => "under review".to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PullRequestView {
    pub provider: String,
    pub repo: String,
    pub number: u64,
    pub url: String,
    /// The head the PR was at when last read.
    pub head: String,
    /// What its checks said then: `pending`, `passed`, `failed: <names>`,
    /// `none`, `merged`, `closed`, or `error: <why>`.
    pub checks: String,
    /// The commit it merged as, once merged and where the provider says.
    pub merge_commit: Option<String>,
    /// Every check and workflow run the last reading at its head saw,
    /// with checks seen earlier and absent then as `missing`. Absent
    /// from an older runner, which reads as empty.
    pub checks_read: Vec<CheckReadView>,
}

/// One check, commit status or workflow run a reading of a PR saw.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckReadView {
    pub name: String,
    /// The workflow of a check; empty for a commit status and a run.
    pub workflow: String,
    /// What triggered it: `push`, `pull_request`; may be empty.
    pub event: String,
    /// A workflow run, not one of its checks.
    pub run: bool,
    /// The provider's word, lower case, or `missing`.
    pub conclusion: String,
}

impl CheckReadView {
    /// `<workflow> / <name> (<event>): <conclusion>` for a check and
    /// `workflow <name> (<event>): <conclusion>` for a run, leaving out
    /// an empty workflow or event.
    #[must_use]
    pub fn line(&self) -> String {
        let event = if self.event.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.event)
        };
        if self.run {
            format!("workflow {}{event}: {}", self.name, self.conclusion)
        } else if self.workflow.is_empty() {
            format!("{}{event}: {}", self.name, self.conclusion)
        } else {
            format!(
                "{} / {}{event}: {}",
                self.workflow, self.name, self.conclusion
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChecksView {
    pub head: String,
    pub exit: Option<i32>,
    pub log: PathBuf,
    /// The check ran under `switchboard-env exec` with the runner's
    /// grants. Absent from an older runner, which reads as `false`.
    pub env: bool,
}

/// The reason a ticket closes with when its last stage is done, as
/// opposed to a close by hand or for an error.
pub const DONE_REASON: &str = "every stage is done";

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DecisionView {
    pub id: String,
    pub ticket: String,
    pub stage: String,
    /// The decision's name in the pipeline (`lanes`, `finalize`, ...).
    pub name: String,
    pub question: String,
    pub options: Vec<String>,
    /// The suggested answer; for a decision that takes several, the
    /// chosen options joined by commas.
    pub recommendation: Option<String>,
    /// Several options may be chosen at once (the `lanes` decision);
    /// the answer is the chosen ones joined by commas.
    pub multiple: bool,
    /// `pending`, `answered`, `acted` or `cancelled`; `cancelling` for
    /// one still pending on a closing ticket, which waits on no one.
    pub state: String,
    pub answer: Option<String>,
    pub note: Option<String>,
    pub made_ms: u64,
    /// Who answered it, once answered: `user` or Dispatch's own word.
    pub answered_by: Option<String>,
    /// When it was answered.
    pub answered_ms: Option<u64>,
    /// The options that are refused without a note; a client asks for
    /// the note before it sends one of these.
    pub needs_note: Vec<String>,
    /// The pull request head an answer was given at, when the lane of
    /// the attempt it is about has moved to a new one since.
    pub made_at_head: Option<String>,
    /// Where a note given with each answer goes: one entry per option of
    /// a pending decision, the one answer of an answered one. Empty from
    /// a runner that predates it, or whose pipeline copy is unreadable.
    pub note_routes: Vec<NoteRouteView>,
    /// The head of the attempt the decision is about, when it has one
    /// and that attempt recorded a head. `None` from an older runner.
    pub head: Option<String>,
    /// For a review's `fix` or `more` answered with a note, which points
    /// the note selects, or that all pass. `None` for any other decision
    /// and from an older runner.
    pub fix_selection: Option<String>,
}

/// Where a note given with `answer` goes. Neither `goes_to` nor
/// `refusal` is a note no agent reads (a `park`), which is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NoteRouteView {
    pub answer: String,
    /// The stages that read the note, in pipeline order.
    pub goes_to: Vec<String>,
    /// Why a note with this answer is refused, and what to answer
    /// instead.
    pub refusal: Option<String>,
}

impl NoteRouteView {
    /// The clause an answer's printers append: `note goes to: a, b`, or
    /// `no agent reads this note`. `None` for a refused note.
    #[must_use]
    pub fn clause(&self) -> Option<String> {
        self.refusal.is_none().then(|| goes_clause(&self.goes_to))
    }
}

/// The clause for a note that is accepted: `note goes to: a, b`, or `no
/// agent reads this note` when no stage reads it.
#[must_use]
pub fn goes_clause(goes_to: &[String]) -> String {
    if goes_to.is_empty() {
        "no agent reads this note".to_owned()
    } else {
        format!("note goes to: {}", goes_to.join(", "))
    }
}

/// One socket line as a request or reply.
fn parse_line<T: serde::de::DeserializeOwned>(line: &str) -> Result<T, String> {
    serde_json::from_str(line).map_err(|e| e.to_string())
}

/// A request or reply as one socket line, newline included.
fn to_line<T: Serialize>(value: &T) -> String {
    let mut s = serde_json::to_string(value).unwrap_or_default();
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_view_carries_its_key_and_reads_without_one() {
        let with: TicketView =
            serde_json::from_str(r#"{"id": "9f8e7d6c", "kind": "manual", "key": "ABC-123"}"#)
                .unwrap();
        assert_eq!(with.key.as_deref(), Some("ABC-123"));
        let without: TicketView =
            serde_json::from_str(r#"{"id": "a1b2c3d4", "kind": "github", "number": 42}"#).unwrap();
        assert_eq!(without.key, None);
        let back: TicketView =
            serde_json::from_str(&serde_json::to_string(&with).unwrap()).unwrap();
        assert_eq!(back, with);
    }

    #[test]
    fn a_too_large_reason_reads_back_its_size_and_nothing_else_does() {
        let path = Path::new("/data/t 1/evidence (old)/checks.log");
        let reason = too_large_reason(path, 900_000);
        assert_eq!(too_large_len(&reason), Some(900_000));
        assert!(reason.contains("(old)/checks.log is over the"), "{reason}");
        assert!(reason.ends_with("open it instead"), "{reason}");
        assert_eq!(
            too_large_len(
                "/data/t1/checks.log is 900000 bytes, over the 1048576 shown inline; open it instead"
            ),
            None
        );
        assert_eq!(too_large_len("no such file"), None);
        assert_eq!(too_large_len("too large (many bytes): x"), None);
    }

    #[test]
    fn stale_names_the_first_rule_that_matches() {
        let build = |version: &str, mtime_ms, len| BuildId {
            version: version.into(),
            mtime_ms,
            len,
        };
        let disk = build("", 2_000, 900);
        let cases = [
            (
                build("", 0, 0),
                "0.8.1",
                Some(&disk),
                Some(StaleWhy::Unrecorded),
            ),
            (
                build("", 2_000, 900),
                "0.8.1",
                None,
                Some(StaleWhy::Unrecorded),
            ),
            (
                build("0.8.0", 2_000, 900),
                "0.8.1",
                Some(&disk),
                Some(StaleWhy::Version),
            ),
            (
                build("0.8.1", 1_000, 900),
                "0.8.1",
                Some(&disk),
                Some(StaleWhy::Build),
            ),
            (
                build("0.8.1", 2_000, 800),
                "0.8.1",
                Some(&disk),
                Some(StaleWhy::Build),
            ),
            // An earlier mtime on disk still differs: inequality, not order.
            (
                build("0.8.1", 3_000, 900),
                "0.8.1",
                Some(&disk),
                Some(StaleWhy::Build),
            ),
            (build("0.8.1", 2_000, 900), "0.8.1", Some(&disk), None),
            (build("0.8.1", 2_000, 900), "0.8.1", None, None),
            // An unknown stat on either side says nothing.
            (build("0.8.1", 0, 0), "0.8.1", Some(&disk), None),
            (
                build("0.8.1", 1_000, 900),
                "0.8.1",
                Some(&build("", 0, 0)),
                None,
            ),
        ];
        for (runner, wanted, on_disk, why) in cases {
            assert_eq!(
                stale(&runner, wanted, on_disk),
                why,
                "{runner:?} {on_disk:?}"
            );
        }
    }

    #[test]
    fn a_status_from_an_older_runner_reads_with_a_blank_build() {
        let s: Status = serde_json::from_str(r#"{"tickets": []}"#).unwrap();
        assert_eq!(s.runner, BuildId::default());
        assert_eq!(stale(&s.runner, "0.8.1", None), Some(StaleWhy::Unrecorded));
        assert_eq!(s.runner.label(), "unknown");
    }

    #[test]
    fn of_exe_reads_the_file_as_it_is_now() {
        let path = std::env::current_exe().unwrap();
        let b = BuildId::of_exe(&path, "1.2.3").unwrap();
        assert_eq!(b.version, "1.2.3");
        assert!(b.len > 0 && b.mtime_ms > 0, "{b:?}");
        assert_eq!(BuildId::of_exe(Path::new("/no/such/file"), "1.2.3"), None);
    }

    #[test]
    fn paths_from_an_older_runner_read_with_no_plan_label() {
        let v: PathsView = serde_json::from_str(r#"{"plan": "/plan/1/plan.md"}"#).unwrap();
        assert_eq!(v.plan, Some(PathBuf::from("/plan/1/plan.md")));
        assert_eq!(v.plan_stage, None);
        assert!(!v.plan_reviewed && !v.plan_reviewing);
        assert_eq!(v.plan_round, None);
    }

    #[test]
    fn the_owner_channel_and_agent_bodies_round_trip_through_a_line() {
        let bodies = [
            Body::Decide {
                ticket: "t1".into(),
                decision: "d1".into(),
                answer: "go".into(),
                note: None,
                by: Some("mcp:laptop".into()),
            },
            Body::Brief {
                project: "Orchard".into(),
            },
            Body::SupervisorAsk {
                project: "Orchard".into(),
                text: "Status?".into(),
                by: "mcp:laptop".into(),
                device: Some("dev-1".into()),
            },
            Body::SupervisorAskStatus {
                project: "Orchard".into(),
                id: "ask-0123456789ab".into(),
                device: None,
            },
            Body::SupervisorAskWithdraw {
                project: "Orchard".into(),
                id: "ask-0123456789ab".into(),
                device: "dev-1".into(),
            },
            Body::Park {
                ticket: "t1".into(),
                reason: None,
                by: Some("mcp:laptop".into()),
            },
            Body::Report {
                ticket: "t1".into(),
            },
        ];
        for body in bodies {
            let request = Request::new("op-1", body);
            assert_eq!(Request::parse(request.to_line().trim_end()), Ok(request));
        }
        let reply = Reply::Report(serde_json::json!({"id": "t1", "cost": {"priced": 0}}));
        assert_eq!(Reply::parse(reply.to_line().trim_end()), Ok(reply));
        let reply = Reply::Ask(AskView {
            id: "ask-0123456789ab".into(),
            state: "queued".into(),
            ..AskView::default()
        });
        assert_eq!(Reply::parse(reply.to_line().trim_end()), Ok(reply));
    }

    #[test]
    fn the_supervisor_standing_is_worded_one_way_for_each_state() {
        let rows = [
            (
                false,
                None,
                "not running",
                "no supervisor running; queued until it is resumed, dropped if it is replaced",
            ),
            (
                false,
                Some("busy"),
                "not running",
                "no supervisor running; queued until it is resumed, dropped if it is replaced",
            ),
            (
                true,
                None,
                "running, idle",
                "supervisor idle; typed on the runner's next pass",
            ),
            (true, Some("busy"), "running, busy", "supervisor busy"),
            (
                true,
                Some("at a prompt (trust)"),
                "running, not ready: at a prompt (trust)",
                "supervisor at a prompt (trust)",
            ),
        ];
        for (running, refusal, state, reason) in rows {
            assert_eq!(supervisor_state(running, refusal), state);
            assert_eq!(queued_reason(running, refusal), reason);
        }
        assert_eq!(
            with_standing("supervisor: session s", STANDING_UNKNOWN),
            "supervisor: session s; unknown"
        );
    }

    #[test]
    fn an_ask_from_an_older_app_parses_with_no_device() {
        let line = r#"{"op":"o","kind":"supervisor-ask","project":"P","text":"t","by":"mcp:x"}"#;
        let request = Request::parse(line).unwrap();
        assert!(matches!(
            request.body,
            Body::SupervisorAsk { device: None, .. }
        ));
        let line = r#"{"op":"o","kind":"supervisor-ask-status","project":"P","id":"ask-1"}"#;
        assert!(matches!(
            Request::parse(line).unwrap().body,
            Body::SupervisorAskStatus { device: None, .. }
        ));
    }

    #[test]
    fn every_request_and_reply_round_trips_through_a_line() {
        let bodies = [
            Body::Status,
            Body::Ticket { id: "t1".into() },
            Body::Artifact {
                ticket: "t1".into(),
                path: "/d/t1/notes.md".into(),
            },
            Body::Decide {
                ticket: "t1".into(),
                decision: "d1".into(),
                answer: "frontend".into(),
                note: Some("only that".into()),
                by: None,
            },
            Body::Queue {
                project: "Orchard".into(),
                order: vec!["t2".into(), "t1".into()],
            },
            Body::Take {
                project: "Orchard".into(),
                issue: "104".into(),
                base: Vec::new(),
            },
            Body::Take {
                project: "Orchard".into(),
                issue: "104".into(),
                base: vec!["feature-x".into(), "pr web/12".into()],
            },
            Body::Resume {
                ticket: "t1".into(),
            },
            Body::Close {
                ticket: "t1".into(),
                reason: None,
                by: None,
            },
            Body::Close {
                ticket: "t1".into(),
                reason: Some("done elsewhere".into()),
                by: Some("mcp:laptop".into()),
            },
            Body::Worktrees {
                path: Some("/wt2".into()),
                migrate: true,
            },
        ];
        for body in bodies {
            let request = Request::new("op-1", body);
            assert_eq!(Request::parse(request.to_line().trim_end()), Ok(request));
        }
        let ticket = TicketView {
            id: "t1".into(),
            stages: vec!["investigate".into(), "lanes".into()],
            stage: 1,
            decisions: vec![DecisionView {
                id: "d1".into(),
                ticket: "t1".into(),
                state: "pending".into(),
                options: vec!["backend".into()],
                ..DecisionView::default()
            }],
            ..TicketView::default()
        };
        let replies = [
            Reply::Status(Status {
                data_dir: "/d".into(),
                worktrees: "/wt".into(),
                projects: vec![ProjectView {
                    name: "Orchard".into(),
                    queue: vec!["t1".into()],
                    slots: 2,
                    waiting_on_me: 2,
                    running: 1,
                    waiting_outside: 3,
                    pending: 1,
                    min_free_gb: 0,
                    free_gb: None,
                    supervisor: None,
                }],
                tickets: vec![ticket.clone()],
                runner: BuildId {
                    version: "0.8.1".into(),
                    mtime_ms: 1_000,
                    len: 900,
                },
            }),
            Reply::Ticket(ticket.clone()),
            Reply::Artifact {
                text: "# notes".into(),
            },
            Reply::Decided(ticket.decisions[0].clone()),
            Reply::Queue {
                order: vec!["t1".into()],
            },
            Reply::Taken(ticket),
            Reply::failed("no"),
        ];
        for reply in replies {
            assert_eq!(Reply::parse(reply.to_line().trim_end()), Ok(reply));
        }
    }

    #[test]
    fn the_slots_line_names_the_tickets_outside_the_limit_only_when_there_are_some() {
        let mut p = ProjectView {
            slots: 4,
            running: 2,
            ..ProjectView::default()
        };
        assert_eq!(p.slots_line(), "2 of 4 slots in use");
        p.waiting_outside = 4;
        assert_eq!(
            p.slots_line(),
            "2 of 4 slots in use, 4 waiting outside the limit"
        );
    }

    #[test]
    fn a_ticket_from_a_runner_without_the_close_fields_reads_them_as_unset() {
        let line = r#"{"reply":"ticket","id":"t","state":"closed","tree":"/wt/t","lanes":[{"name":"repo","worktree":"/wt/t"}]}"#;
        let Reply::Ticket(t) = Reply::parse(line).unwrap() else {
            panic!("a ticket")
        };
        assert!(!t.tree_removed && t.trees_kept.is_none() && !t.lanes[0].removed);
        let line = r#"{"op":"1","kind":"close","ticket":"t"}"#;
        assert_eq!(
            Request::parse(line).unwrap().body,
            Body::Close {
                ticket: "t".into(),
                reason: None,
                by: None,
            }
        );
    }

    #[test]
    fn a_take_without_a_base_is_written_as_before() {
        let take = Body::Take {
            project: "Orchard".into(),
            issue: "104".into(),
            base: Vec::new(),
        };
        let line = serde_json::to_string(&take).unwrap();
        assert!(!line.contains("base"), "{line}");
        let old: Body =
            serde_json::from_str(r#"{"kind":"take","project":"Orchard","issue":"104"}"#).unwrap();
        assert_eq!(old, take);
    }

    #[test]
    fn the_events_read_round_trips_through_a_line() {
        let request = Request::new(
            "e",
            Body::Events {
                ticket: "t1".into(),
                since: 41,
            },
        );
        assert_eq!(Request::parse(request.to_line().trim_end()), Ok(request));
        let reply = Reply::Events(EventsView {
            events: vec![EventView {
                seq: 42,
                at_ms: 1_000,
                stage: "investigate".into(),
                kind: "attempt-ended".into(),
                text: "investigate/1 complete".into(),
                attempt: Some(("investigate".into(), 1)),
                decision: None,
                head: Some("abc1234".into()),
                url: None,
            }],
            last: 44,
            withdrawn: vec![40],
        });
        assert_eq!(Reply::parse(reply.to_line().trim_end()), Ok(reply));
    }

    #[test]
    fn the_usage_read_round_trips_through_a_line() {
        let request = Request::new(
            "u",
            Body::Usage {
                ticket: "t1".into(),
            },
        );
        assert_eq!(request.body.kind(), "usage");
        assert!(request.to_line().contains(r#""kind":"usage""#));
        assert_eq!(Request::parse(request.to_line().trim_end()), Ok(request));
        let models = BTreeMap::from([(
            "claude-opus-5-5".to_owned(),
            Tokens {
                input: 1,
                output: 2,
                cache_write: 3,
                cache_write_1h: 2,
                cache_read: 4,
                messages: 1,
            },
        )]);
        let reply = Reply::Usage(UsageView {
            ticket: "t1".into(),
            models: models.clone(),
            stages: vec![StageUsage {
                stage: "plan".into(),
                models: models.clone(),
            }],
            attempts: vec![AttemptUsage {
                stage: "plan".into(),
                n: 1,
                context: "repo".into(),
                models: models.clone(),
                sessions: vec![
                    SessionUsage {
                        role: "agent".into(),
                        kind: "claude".into(),
                        session: Some("s1".into()),
                        models,
                        span_ms: 10,
                        active_ms: 5,
                        asking_ms: 2,
                        idle_ms: 3,
                        ..SessionUsage::default()
                    },
                    SessionUsage {
                        role: "round 1 reviewer lint".into(),
                        kind: "command".into(),
                        source: UsageSource::NotCounted,
                        ..SessionUsage::default()
                    },
                ],
            }],
            not_counted: 1,
            not_found: 0,
            kind_unknown: 0,
        });
        let line = reply.to_line();
        assert!(line.contains(r#""source":"not-counted""#), "{line}");
        assert_eq!(Reply::parse(line.trim_end()), Ok(reply));
        let Reply::Usage(v) = Reply::parse(r#"{"reply":"usage"}"#).unwrap() else {
            panic!("usage")
        };
        assert_eq!(v, UsageView::default());
    }

    #[test]
    fn a_reply_without_the_page_fields_reads_them_as_unset() {
        let line = r#"{"reply":"ticket","id":"t","lanes":[{"name":"repo"}],"decisions":[{"id":"d1","state":"answered"}],"paths":{"plan":"/d/plan.md"}}"#;
        let Reply::Ticket(t) = Reply::parse(line).unwrap() else {
            panic!("a ticket")
        };
        assert_eq!(t.lanes[0].clone, None);
        assert_eq!(
            (
                t.decisions[0].answered_by.as_ref(),
                t.decisions[0].answered_ms
            ),
            (None, None)
        );
        assert_eq!(t.paths.plan_rounds, Vec::new());
        let Reply::Events(v) = Reply::parse(r#"{"reply":"events"}"#).unwrap() else {
            panic!("events")
        };
        assert_eq!(v, EventsView::default());
        let line = r#"{"op":"1","kind":"events","ticket":"t"}"#;
        assert_eq!(
            Request::parse(line).unwrap().body,
            Body::Events {
                ticket: "t".into(),
                since: 0
            }
        );
    }

    #[test]
    fn a_line_with_fields_this_build_does_not_know_still_reads() {
        let line =
            r#"{"reply":"status","data_dir":"/d","tickets":[{"id":"t","extra":1}],"later":true}"#;
        let Reply::Status(status) = Reply::parse(line).unwrap() else {
            panic!("a status")
        };
        assert_eq!(status.tickets[0].id, "t");
    }

    #[test]
    fn an_attempt_without_a_rewrite_reads_as_none() {
        let a: AttemptView =
            serde_json::from_str(r#"{"stage": "review-code", "n": 1, "state": "complete"}"#)
                .unwrap();
        assert_eq!(a.rewrite, None);
        let a = AttemptView {
            rewrite: Some(RewriteView {
                mode: "fold".into(),
                before: "aaaa".into(),
                after: Some("bbbb".into()),
                from: 4,
                to: 2,
                skipped: None,
                stale: vec!["old_name".into()],
                message: Some("kept as written".into()),
                message_head: None,
                message_failed: false,
                message_session: None,
            }),
            ..a
        };
        let back: AttemptView = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn nudges_read_as_once_or_a_count() {
        assert_eq!(nudged(0), None);
        assert_eq!(nudged(1).as_deref(), Some("nudged once"));
        assert_eq!(nudged(3).as_deref(), Some("nudged 3 times"));
    }

    #[test]
    fn a_conflicted_bring_up_reads_with_its_review() {
        let round = |state: &str, open: u32, fixed: bool| ReviewRoundView {
            n: 1,
            state: state.into(),
            open_points: open,
            head_after: fixed.then(|| "fix00001".to_owned()),
            ..ReviewRoundView::default()
        };
        let pass = |state: &str, r: ReviewRoundView| AttemptView {
            stage: RESOLUTION.into(),
            n: 1,
            state: state.into(),
            rounds: vec![r],
            ..AttemptView::default()
        };
        assert_eq!(
            rebased_with_conflicts(1, None),
            "rebased with conflicts in 1 commit"
        );
        assert_eq!(
            rebased_with_conflicts(0, None),
            "rebased with conflicts in commits it could not list"
        );
        let cases = [
            (
                2,
                pass("complete", round("converged", 0, false)),
                "rebased with conflicts in 2 commits, reviewed",
            ),
            (
                1,
                pass("complete", round("fixed", 1, true)),
                "rebased with conflicts in 1 commit, reviewed: 1 point fixed",
            ),
            (
                2,
                pass("complete", round("fixed", 2, true)),
                "rebased with conflicts in 2 commits, reviewed: 2 points fixed",
            ),
            (
                2,
                pass("complete", round("accepted", 1, false)),
                "rebased with conflicts in 2 commits, accepted with 1 point open",
            ),
            (
                2,
                pass("complete", round("accepted", 2, false)),
                "rebased with conflicts in 2 commits, accepted with 2 points open",
            ),
            (
                2,
                pass("running", round("reviewing", 0, false)),
                "rebased with conflicts in 2 commits, under review",
            ),
            (
                2,
                pass("failed", round("failed: gone", 0, false)),
                "rebased with conflicts in 2 commits, review failed",
            ),
        ];
        for (commits, a, want) in cases {
            assert_eq!(rebased_with_conflicts(commits, Some(&a)), want);
        }
    }

    #[test]
    fn a_bring_up_reads_by_who_rewrote_it() {
        use BroughtUpBy::{Git, Hand, Rebaser, Stopped};
        let cases = [
            (
                Rebaser,
                false,
                Some(2),
                "brought up with no commits of its own",
            ),
            (Git, true, Some(0), "rebased cleanly"),
            (
                Rebaser,
                true,
                Some(2),
                "rebased by the rebaser, conflicts in 2 commits",
            ),
            (
                Hand,
                true,
                Some(1),
                "rebased by hand (adopted), conflicts in 1 commit",
            ),
            (
                Stopped,
                true,
                Some(2),
                "rebased after the rebaser stopped, conflicts in 2 commits",
            ),
            (
                Rebaser,
                true,
                Some(0),
                "rebased by the rebaser, conflicts in commits it could not list",
            ),
            (Rebaser, true, None, "rebased by the rebaser"),
            (Hand, true, None, "rebased by hand (adopted)"),
            (Stopped, true, None, "rebased after the rebaser stopped"),
        ];
        for (by, commits, conflicts, want) in cases {
            assert_eq!(brought_up(by, commits, conflicts), want);
        }
        assert_eq!(serde_json::to_string(&Rebaser).unwrap(), r#""rebaser""#);
    }

    #[test]
    fn a_lane_reads_its_bring_up_with_the_review_of_its_conflict() {
        let conflicted = LaneView {
            name: "repo".into(),
            rebase_conflicts: Some(2),
            resolution: Some(1),
            brought_up_by: Some(BroughtUpBy::Rebaser),
            brought_up_commits: true,
            ..LaneView::default()
        };
        let clean = LaneView {
            name: "web".into(),
            brought_up_by: Some(BroughtUpBy::Git),
            brought_up_commits: true,
            ..LaneView::default()
        };
        let view = TicketView {
            attempts: vec![AttemptView {
                stage: RESOLUTION.into(),
                n: 1,
                context: "repo".into(),
                state: "complete".into(),
                rounds: vec![ReviewRoundView {
                    n: 1,
                    state: "fixed".into(),
                    open_points: 1,
                    head_after: Some("fix00001".into()),
                    ..ReviewRoundView::default()
                }],
                ..AttemptView::default()
            }],
            lanes: vec![conflicted.clone(), clean.clone()],
            ..TicketView::default()
        };
        assert_eq!(
            view.lane_brought_up(&conflicted).as_deref(),
            Some("rebased by the rebaser, conflicts in 2 commits, reviewed: 1 point fixed")
        );
        assert_eq!(
            view.lane_brought_up(&clean).as_deref(),
            Some("rebased cleanly")
        );
        assert_eq!(view.lane_brought_up(&LaneView::default()), None);
    }
}
