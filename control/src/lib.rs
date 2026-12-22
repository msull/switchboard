//! The wire contract of Switchboard's control port: what another process
//! may ask the app to do or tell it, one JSON line per request and one per
//! reply over a Unix socket in the data directory. Dispatch speaks this;
//! so does the app's `adapters::control`. It is deliberately not the
//! app's `AppAction`: adapter results and startup actions never travel.
//!
//! Every request carries an operation id, `op`. A command's reply is
//! terminal: `persisted`, `launched`, or `failed`. The app stores `op` on
//! every record a command makes and in an append-only operations log, so
//! `find` and `op.status` answer for a reply that was lost.

pub mod client;
pub mod owner_notes;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub use client::Client;

/// The socket's file name inside Switchboard's data directory.
pub const SOCKET_FILE: &str = "control.sock";

/// Injected into every pane so hooks and shells can report the record
/// they belong to without relying on cwd.
pub const RECORD_ID_ENV: &str = "SWITCHBOARD_RECORD_ID";

/// Injected into the pane the app starts, beside the record id, and kept
/// off the tmux server, so a window or split opened by hand has none: a
/// random token, new at every spawn, whose hash is the record's
/// `token_hash`. A record id is
/// no proof of identity; holding this is what lets `env.resolve` answer,
/// and what lets `session.ask` mark the holder's own record, and only
/// that one.
pub const RECORD_TOKEN_ENV: &str = "SWITCHBOARD_RECORD_TOKEN";

/// The shortest prefix a session id may be given as: the MCP server
/// resolves nothing shorter, and the remote port refuses it, so that its
/// prefix read is no listing of every session.
pub const SESSION_PREFIX_MIN: usize = 8;

/// Switchboard's data directory as a command run in a pane finds it:
/// `SWITCHBOARD_DATA_DIR`, else the app's Application Support dir.
#[must_use]
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SWITCHBOARD_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
    home.join("Library/Application Support/Switchboard")
}

/// The record id and launch token this pane was given.
///
/// # Errors
/// Either is unset or empty: the caller is not inside a Switchboard
/// session.
pub fn credentials() -> Result<(String, String), String> {
    let get = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    match (get(RECORD_ID_ENV), get(RECORD_TOKEN_ENV)) {
        (Some(id), Some(token)) => Ok((id, token)),
        _ => Err(format!(
            "{RECORD_ID_ENV} and {RECORD_TOKEN_ENV} are not set: run this inside a Switchboard session"
        )),
    }
}

/// A command's operation id, named for the `program` that sent it so
/// `operations.log` and `op.status` say who asked: unique enough without
/// a crate for it.
#[must_use]
pub fn op_id(program: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{program}-{}-{nanos}", std::process::id())
}

/// Whether `op` is one Dispatch gives a record it makes for its own
/// use: a ticket's project, or a worker session in it (the planner,
/// an implementer, a reviewer), named `<ticket>-<nonce>` as two runs
/// of eight hex digits. A supervisor's records are the owner's to
/// watch and are named `sup-<project>-<nonce>`, and a record the owner
/// made has no op. The remote port lists a worker record, and tells a
/// subscriber about it, only when asked with `scope=all`.
#[must_use]
pub fn is_dispatch_worker_op(op: &str) -> bool {
    let hex = |s: &str| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit());
    op.split_once('-')
        .is_some_and(|(ticket, nonce)| hex(ticket) && hex(nonce))
}

/// An environment set's name as Switchboard accepts it:
/// `[a-z0-9][a-z0-9-]*`, so it cannot hold a `/` and alias another set's
/// Keychain account.
#[must_use]
pub fn valid_set_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `SessionView::card` for an agent at work. The app's card label reads
/// this, so a client matching on it cannot drift from the app.
pub const CARD_WORKING: &str = "working";
/// `SessionView::card` for an agent alive at its prompt, nothing pending.
pub const CARD_IDLE: &str = "idle";

/// `Reply::Failed`'s reason when the app took the request but did not
/// answer before the port gave up waiting. The request may still be
/// applied on a later frame, so a client reads this as a lost reply,
/// not a refusal.
pub const NO_ANSWER: &str = "the app did not answer in time";

/// Part of `Reply::Failed`'s reason when an arm or a subscription on a
/// paired host found no fresh read of the ticket or project and one is
/// under way, started by that call or an earlier one. `switchboard-item`
/// matches on it to send the same call again while the read runs.
pub const ARM_STILL_READING: &str = "run the same command again";

/// The Dispatch runner's proof of who it is, sent on `session.new` and
/// `session.clone` when they name environment sets: its own record id
/// and launch token. The app attaches sets only when `session` is the
/// runner's record and `token` is the one its latest spawn was given.
/// A credential: never logged, and its `Debug` leaves the token out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchProof {
    /// The runner's record id, as text.
    pub session: String,
    /// The runner's launch token.
    pub token: String,
}

impl std::fmt::Debug for LaunchProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchProof")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

/// One request line. `body` is flattened beside `op`, so a line reads
/// `{"op":"...","kind":"session.new",...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

    /// Parse one line as it arrives on the socket.
    pub fn parse(line: &str) -> Result<Self, String> {
        parse_line(line)
    }

    /// One line, newline included, ready for the socket.
    #[must_use]
    pub fn to_line(&self) -> String {
        to_line(self)
    }
}

/// How recovery treats a request whose reply was lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Makes a record: found again with `find {op}`.
    Creation,
    /// Harmless to repeat.
    Idempotent,
    /// A repeat can spend money: never repeated without a human.
    NonReplayable,
    /// Changes nothing.
    Query,
}

/// The owner's notes a plan review's reviewer is given: appended,
/// unrendered, after the definition's rendered prompt, so braces in a
/// note are never expanded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerNotes {
    /// After the first-round prompt (`review_first`).
    pub first: String,
    /// After every later round's prompt (`review_round`).
    pub round: String,
}

/// Every command and query the port accepts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Body {
    // --- commands: creations
    #[serde(rename = "project.add")]
    ProjectAdd {
        space: String,
        name: String,
        root: PathBuf,
    },
    #[serde(rename = "session.new")]
    SessionNew {
        project: String,
        name: String,
        /// Named `session_kind` on the wire because `kind` is the tag.
        session_kind: SessionKind,
        cwd: PathBuf,
        launch: Launch,
        /// An agent's first prompt, on its command line; never keys into
        /// a starting pane.
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        notes: String,
        /// Variables set on every spawn of the session, resumes
        /// included: paths and names, never secret values. Not written
        /// when empty, so an older app reads the same request.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        /// Environment sets granted to the session, which
        /// `switchboard-env exec` resolves for its children. Names only.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env_sets: Vec<String>,
        /// The record whose hand-placed working-set pins this session
        /// takes over in place, at the same rect. Not written when
        /// `None`, so an older app reads the same request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<String>,
        /// What Dispatch says the session is for, so a Recent sessions
        /// set can hide its unattended ones. Not written when `None`,
        /// so an older app reads the same request; an older app ignores
        /// the key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch_role: Option<DispatchRole>,
        /// The runner's proof, needed when `env_sets` is not empty: any
        /// other request that names sets is refused whole. Not written
        /// when `None`; an older app ignores the key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<LaunchProof>,
    },
    /// A new Claude Code session whose conversation is a copy of
    /// `source`'s whole transcript, in the source's project and cwd,
    /// launched with `prompt` as its first turn. Refused for a source
    /// with no transcript.
    #[serde(rename = "session.clone")]
    SessionClone {
        source: String,
        name: String,
        prompt: String,
        #[serde(default)]
        notes: String,
        /// The clone's own environment sets; never the source's, since
        /// a clone may be a different operator.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env_sets: Vec<String>,
        /// What Dispatch says the session is for, so a Recent sessions
        /// set can hide its unattended ones. Not written when `None`,
        /// so an older app reads the same request; an older app ignores
        /// the key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch_role: Option<DispatchRole>,
        /// The runner's proof, needed when `env_sets` is not empty: any
        /// other request that names sets is refused whole. Not written
        /// when `None`; an older app ignores the key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<LaunchProof>,
    },
    /// A standing agent: a session whose identity is the directory
    /// `<data dir>/standing/<name>/`, which holds its instructions and
    /// the notes, ledger and hand-off it keeps, in the app's "Standing
    /// agents" project. `instructions` is the owner's text for its
    /// instructions file (an existing file is kept when absent);
    /// `launch_flags` are extra flags for the agent's command line.
    #[serde(rename = "standing.new")]
    StandingNew {
        name: String,
        /// Claude Code when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        launch_flags: Vec<String>,
        /// Each launch asks Claude Code for Remote Control under the
        /// agent's name; refused for Codex. An app that predates the key
        /// ignores it and makes the agent without it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        remote_control: bool,
    },
    #[serde(rename = "space.new")]
    SpaceNew { name: String },
    #[serde(rename = "set.new")]
    SetNew { space: String, name: String },
    #[serde(rename = "workflow.start")]
    WorkflowStart {
        source: String,
        plan: PathBuf,
        definition: String,
        /// Where the reviewer runs; the source session's directory when
        /// absent. Codex writes only inside its directory, so a review
        /// whose files live elsewhere names that place here.
        #[serde(default)]
        reviewer_cwd: Option<PathBuf>,
        /// Extra flags for the reviewer's command line, ahead of its
        /// first prompt: a model, or the allow rule a Claude Code
        /// reviewer needs to write its feedback where the caller put
        /// the review.
        #[serde(default)]
        reviewer_args: Vec<String>,
        /// The owner's objection the run opens with as its first round,
        /// for the planner to answer before the reviewer reads the
        /// plan: a rerun carrying the owner's `revise`. Absent, the
        /// reviewer starts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_round: Option<String>,
        /// The mark for the reviewer and the planner the run makes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch_role: Option<DispatchRole>,
        /// The owner's notes the reviewer holds the plan to, appended
        /// to each of its prompts. Absent, its prompts are the
        /// definition's alone and the round's verdict is its first line.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_notes: Option<OwnerNotes>,
    },

    // --- commands: idempotent state
    #[serde(rename = "project.remove")]
    ProjectRemove { project: String },
    #[serde(rename = "session.kill")]
    SessionKill { session: String },
    #[serde(rename = "session.remove")]
    SessionRemove { session: String },
    /// Kill a standing agent and remove its record; its directory, and
    /// so its memory, stays.
    #[serde(rename = "standing.remove")]
    StandingRemove { session: String },
    /// Whether a standing Claude Code agent asks for Remote Control at
    /// each launch. It applies at the next launch: nothing is killed.
    /// `on` is refused for Codex.
    #[serde(rename = "standing.remote-control")]
    StandingRemoteControl { session: String, on: bool },
    #[serde(rename = "session.notes")]
    SessionNotes { session: String, text: String },
    #[serde(rename = "session.waiting")]
    SessionWaiting {
        session: String,
        on: bool,
        #[serde(default)]
        reason: String,
    },
    /// The session's own question to the owner, shown on its card until
    /// the owner replies or dismisses it; `message: null` clears it.
    /// Taken only with the session's own launch token.
    #[serde(rename = "session.ask")]
    SessionAsk {
        session: String,
        token: String,
        #[serde(default)]
        message: Option<String>,
        /// How the owner answers: `"confirm"`, `"choice"` or `"text"`;
        /// absent for a plain ask. Not `kind`, which is the tag.
        #[serde(default)]
        ask_kind: Option<String>,
        /// A choice ask's options, in order.
        #[serde(default)]
        choices: Vec<String>,
    },
    /// Answer Claude Code's folder trust question with yes; nothing is
    /// sent unless the pane was last seen showing it.
    #[serde(rename = "session.trust")]
    SessionTrust { session: String },
    /// The session record moves to another project's board; its pane
    /// and its cards stay.
    #[serde(rename = "session.move")]
    SessionMove { session: String, project: String },
    /// The project's directory moved (a worktree relocated); its
    /// sessions' own records keep the cwd they were launched with.
    #[serde(rename = "project.root")]
    ProjectRoot { project: String, root: PathBuf },
    #[serde(rename = "project.rename")]
    ProjectRename { project: String, name: String },
    #[serde(rename = "set.sync")]
    SetSync { set: String, items: Vec<Pin> },
    #[serde(rename = "workflow.definitions.install")]
    DefinitionInstall { definition: Definition },
    #[serde(rename = "workflow.pause")]
    WorkflowPause { run: String },
    #[serde(rename = "workflow.finalize")]
    WorkflowFinalize { run: String },
    #[serde(rename = "workflow.remove")]
    WorkflowRemove { run: String },
    /// Stop, start or restart the Dispatch runner the app runs, as the
    /// overview's buttons do. A restart keeps the runner's autostart on
    /// throughout, so an app that dies between the kill and the start
    /// still brings the runner back.
    #[serde(rename = "dispatch.runner")]
    DispatchRunner { action: RunnerVerb },
    /// Create the environment set when it is missing, replace each named
    /// variable, and replace `aws` when given. A secret's value never
    /// travels here: it goes through `env.secret.store`. Accepted only
    /// while the owner has unlocked environment setup in the app.
    #[serde(rename = "env.set.upsert")]
    EnvSetUpsert {
        name: String,
        #[serde(default)]
        vars: Vec<EnvVarView>,
        #[serde(default)]
        aws: Option<AwsMethod>,
    },
    /// Store one secret of a set in the Keychain, adding the variable to
    /// the set when it is missing. Only `Persisted` is logged as its
    /// reply; the value never reaches a record or a log.
    #[serde(rename = "env.secret.store")]
    EnvSecretStore {
        set: String,
        name: String,
        value: String,
    },
    /// Grant a set to exactly one of a project, a session or the
    /// Dispatch runner, or take the grant back with `remove`.
    #[serde(rename = "env.grant")]
    EnvGrant {
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        session: Option<String>,
        #[serde(default)]
        runner: bool,
        set: String,
        #[serde(default)]
        remove: bool,
    },

    // --- commands: non-replayable
    #[serde(rename = "session.send")]
    SessionSend { session: String, text: String },
    /// Type `text` into the session's pane only if it is ready for a
    /// prompt: a running Claude Code agent between turns, with no answer
    /// of the owner's waiting and no keys of the owner's lately. The
    /// check and the typing are one step in the app; a refusal is a
    /// `Failed` reply naming the reason (`SessionView::prompt_refusal`).
    /// A method of its own rather than a flag on `session.send`, so an
    /// app that does not know it refuses the line instead of typing.
    #[serde(rename = "session.prompt")]
    SessionPrompt { session: String, text: String },
    /// Resume an agent's conversation from its resume handle, with no
    /// terminal opened. A running pane is left alone, and a session that
    /// cannot be resumed is refused: it never launches fresh. Never
    /// repeated by recovery, since it starts a paid turn.
    #[serde(rename = "session.resume")]
    SessionResume { session: String },
    /// Kill a standing agent's pane and start a fresh session in its
    /// directory with its launch prompt; never a resume. It starts a
    /// paid turn, so it is never repeated by recovery.
    #[serde(rename = "standing.restart")]
    StandingRestart { session: String },
    /// The owner's answers to a standing agent's items, chosen on a
    /// paired device's board: each recorded as tapped in one save, then
    /// typed into the agent's pane once it is between turns, as the
    /// Mac card's Send does. One answer that cannot be taken refuses
    /// them all. Taken only from the remote port as the owner; the
    /// control socket refuses it, since an agent there could claim the
    /// owner's tap. Never repeated by recovery, since it types.
    #[serde(rename = "standing.answer")]
    StandingAnswer {
        name: String,
        #[serde(default)]
        answers: Vec<ItemPick>,
        #[serde(default)]
        own: Vec<ItemOwn>,
    },
    /// Restart the app's tmux server: every session, shell, command and
    /// service it runs ends, approved autostart services start again,
    /// and no agent is resumed. Refused unless the owner has allowed it
    /// from the app's confirmation in the last five minutes, and then
    /// once only. A caller inside a session may be ended before it reads
    /// the reply. Never repeated by recovery.
    #[serde(rename = "host.restart")]
    HostRestart,
    /// Start a new run of a command session that is not running: the
    /// dead pane is cleared and the command launched fresh. Only a
    /// runnable record (user-made, or an approved project entry) is
    /// started; a running one is left alone. Never repeated by recovery,
    /// since a command can do anything once more.
    #[serde(rename = "session.run")]
    SessionRun { session: String },
    #[serde(rename = "workflow.continue")]
    WorkflowContinue { run: String },
    /// The owner's objection to a converged or capped plan review: opens
    /// round `round` (the run's round count plus one) with `text` as its
    /// feedback, prompts the planner, then the reviewer re-reads. Starts
    /// a paid planner turn, so it is never repeated by recovery.
    #[serde(rename = "workflow.object")]
    WorkflowObject {
        run: String,
        round: u32,
        text: String,
    },

    // --- queries
    #[serde(rename = "projects")]
    Projects {
        #[serde(default)]
        space: Option<String>,
    },
    #[serde(rename = "spaces")]
    Spaces,
    #[serde(rename = "sets")]
    Sets { space: String },
    #[serde(rename = "sessions")]
    Sessions { project: String },
    #[serde(rename = "session")]
    Session { session: String },
    #[serde(rename = "waiting")]
    Waiting,
    #[serde(rename = "workflow")]
    Workflow { run: String },
    #[serde(rename = "workflows")]
    Workflows { project: String },
    /// Every record the operation made. The field is `operation`, not
    /// `op`, which is this request's own id.
    #[serde(rename = "find")]
    Find { operation: String },
    #[serde(rename = "op.status")]
    OpStatus { operation: String },
    /// The last `lines` of a running session's pane (40 when absent),
    /// with the project's secret values replaced by their names.
    #[serde(rename = "session.screen")]
    SessionScreen {
        session: String,
        #[serde(default)]
        lines: Option<u32>,
    },
    /// The variables of the session's granted sets, for
    /// `switchboard-env`. Answered only to the holder of the session's
    /// launch token (`SWITCHBOARD_RECORD_TOKEN`); never logged.
    #[serde(rename = "env.resolve")]
    EnvResolve { session: String, token: String },
    /// Every environment set: names, variable names, which are secret,
    /// and the AWS method. Plain values are included; secret ones never.
    #[serde(rename = "env.sets")]
    EnvSets,
    /// The names of the environment sets granted to the Dispatch
    /// runner's record, for `dispatch check`. Names only.
    #[serde(rename = "env.runner")]
    EnvRunner,
    /// One call on a standing agent's items, from `switchboard-item` in
    /// its own pane: taken only with the session's launch token, and
    /// only for a standing agent's record. Answered `text` (an opened
    /// item's key, or what was recorded).
    #[serde(rename = "session.item")]
    SessionItem {
        session: String,
        token: String,
        call: ItemCall,
    },
    /// A standing agent's items as lines of text, for the helper's
    /// `list`; `filter` is `"open"`, `"due"` or `"waits"` (the items
    /// waiting on a ticket), absent for every item.
    /// Taken only with the session's launch token.
    #[serde(rename = "session.items")]
    SessionItems {
        session: String,
        token: String,
        #[serde(default)]
        filter: Option<String>,
    },
    /// A standing agent's items by its name, with the secret values of
    /// its project's and its record's sets masked.
    #[serde(rename = "standing.items")]
    StandingItems { name: String },
    /// A program in the session's pane (`switchboard-mcp`) had a connect
    /// to `target` (`host:port`) refused with `EHOSTUNREACH`; `control`
    /// says whether `/usr/bin/nc` reached the same address. Taken only
    /// with the session's launch token.
    #[serde(rename = "session.lan-refused")]
    SessionLanRefused {
        session: String,
        token: String,
        target: String,
        control: bool,
    },
    /// One of the helper's reads beyond `list`: one item in full, the
    /// closed or searched list, or an export. Answered `text`, with the
    /// secret values of the agent's project's and record's sets masked.
    /// Taken only with the session's launch token. A kind of its own, so
    /// an app that predates it refuses it rather than answering a list.
    #[serde(rename = "session.items.read")]
    SessionItemsRead {
        session: String,
        token: String,
        read: ItemRead,
    },
}

impl Body {
    #[must_use]
    pub fn class(&self) -> Class {
        match self {
            Self::ProjectAdd { .. }
            | Self::SessionNew { .. }
            | Self::SessionClone { .. }
            | Self::SpaceNew { .. }
            | Self::SetNew { .. }
            | Self::WorkflowStart { .. }
            | Self::StandingNew { .. } => Class::Creation,
            Self::ProjectRemove { .. }
            | Self::SessionKill { .. }
            | Self::SessionRemove { .. }
            | Self::StandingRemove { .. }
            | Self::StandingRemoteControl { .. }
            | Self::SessionNotes { .. }
            | Self::SessionWaiting { .. }
            | Self::SessionAsk { .. }
            | Self::SessionLanRefused { .. }
            | Self::SessionTrust { .. }
            | Self::SessionMove { .. }
            | Self::ProjectRename { .. }
            | Self::ProjectRoot { .. }
            | Self::SetSync { .. }
            | Self::DefinitionInstall { .. }
            | Self::WorkflowPause { .. }
            | Self::WorkflowFinalize { .. }
            | Self::WorkflowRemove { .. }
            | Self::DispatchRunner {
                action: RunnerVerb::Stop | RunnerVerb::Start,
            }
            | Self::EnvSetUpsert { .. }
            | Self::EnvSecretStore { .. }
            | Self::EnvGrant { .. } => Class::Idempotent,
            // A repeat would stop a second runner.
            Self::DispatchRunner {
                action: RunnerVerb::Restart,
            }
            | Self::SessionSend { .. }
            | Self::SessionPrompt { .. }
            | Self::SessionResume { .. }
            | Self::StandingRestart { .. }
            | Self::StandingAnswer { .. }
            // A repeat would end every session again.
            | Self::HostRestart
            | Self::SessionRun { .. }
            | Self::WorkflowContinue { .. }
            | Self::WorkflowObject { .. }
            // A repeat of an open would make a second item.
            | Self::SessionItem { .. } => Class::NonReplayable,
            Self::Projects { .. }
            | Self::Spaces
            | Self::Sets { .. }
            | Self::Sessions { .. }
            | Self::Session { .. }
            | Self::Waiting
            | Self::Workflow { .. }
            | Self::Workflows { .. }
            | Self::Find { .. }
            | Self::OpStatus { .. }
            | Self::SessionScreen { .. }
            | Self::EnvResolve { .. }
            | Self::EnvSets
            | Self::EnvRunner
            | Self::SessionItems { .. }
            | Self::SessionItemsRead { .. }
            | Self::StandingItems { .. } => Class::Query,
        }
    }

    #[must_use]
    pub fn is_command(&self) -> bool {
        self.class() != Class::Query
    }

    /// The `kind` string of the line, for logs.
    #[must_use]
    pub fn kind(&self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|v| v.get("kind")?.as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

/// What `dispatch.runner` asks of the Dispatch runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunnerVerb {
    Stop,
    Start,
    Restart,
}

impl RunnerVerb {
    /// The word on the command line and in the request's `action`.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Start => "start",
            Self::Restart => "restart",
        }
    }
}

/// How `switchboard-env exec` gets AWS credentials for an environment
/// set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "lowercase")]
pub enum AwsMethod {
    /// `aws-vault exec <profile> -- <command>`.
    Vault { profile: String },
    /// `AWS_PROFILE=<profile>`, after a check that its SSO session is
    /// still valid.
    Sso { profile: String },
    /// The set's own `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`
    /// secrets (and `AWS_SESSION_TOKEN` when it has one).
    Static,
}

/// One variable of an environment set. A secret's `value` is always
/// empty on the wire except in an `env` reply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVarView {
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub secret: bool,
}

/// One environment set as `env.sets` reports it: no secret values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvSetView {
    pub name: String,
    pub vars: Vec<EnvVarView>,
    #[serde(default)]
    pub aws: Option<AwsMethod>,
}

/// What Dispatch says a session it asks for is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DispatchRole {
    /// Runs without the owner: a stage agent, reviewer, fixer or lane
    /// service.
    Unattended,
    /// Waits on the owner: a held stage or a supervisor.
    Attended,
}

/// What a session runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum SessionKind {
    Claude,
    Codex,
    Shell,
    Command,
    Service,
}

/// A reviewer's agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentKind {
    Claude,
    Codex,
}

/// What to run in the pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Launch {
    /// The login shell (and for an agent, the agent's own command).
    Shell,
    /// A command; for an agent, extra flags for its composed command,
    /// such as `["--model", "haiku"]`.
    Argv(Vec<String>),
    Command {
        command: String,
        shell: String,
    },
}

/// A complete workflow definition, as the app's Definitions dialog holds
/// one. Templates take `{plan}`, `{feedback}`, `{response}`, `{round}`,
/// `{cap}`, `{no_feedback}`, and `{text}` in `respond_to_user`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definition {
    pub name: String,
    pub reviewer: AgentKind,
    pub review_first: String,
    pub review_round: String,
    pub respond: String,
    pub respond_to_user: String,
    pub handoff: String,
    pub no_feedback: String,
    #[serde(default)]
    pub cap: Option<u32>,
}

/// One card of a working set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Pin {
    pub target: PinTarget,
    pub rect: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum PinTarget {
    Session { session: String },
    File { project: String, path: PathBuf },
}

/// One option the owner chose for an item (`standing.answer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemPick {
    pub key: String,
    /// The option's word, as the item lists it.
    pub word: String,
}

/// One answer in the owner's own words (`standing.answer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemOwn {
    pub key: String,
    pub text: String,
}

/// One call `switchboard-item` makes on its agent's items. Keys are
/// read without case (`d97` is `D97`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case")]
pub enum ItemCall {
    /// A new item, or a child of `parent`. Options make it a question
    /// for the owner; `todo` makes it something the owner does.
    Open {
        #[serde(default)]
        parent: Option<String>,
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        options: Vec<ItemOptionView>,
        #[serde(default)]
        todo: bool,
        #[serde(default)]
        links: Vec<String>,
        /// Long text kept beside the body, cut to the store's cap.
        #[serde(default)]
        detail: String,
    },
    /// Changes an open item's title, body, detail or options. `None`
    /// and an empty `options` leave a field as it is; an empty body or
    /// detail clears it. `recommend` moves the mark to that option.
    Amend {
        key: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        detail: Option<String>,
        #[serde(default)]
        options: Vec<ItemOptionView>,
        #[serde(default)]
        recommend: Option<String>,
    },
    /// The owner's answer as they typed it, recorded by the agent.
    Answer {
        key: String,
        words: String,
    },
    /// The item waits on a time (`due`, RFC 3339), an event, or a
    /// Dispatch ticket, and then `next` is done; `authorized` says the
    /// owner already agreed to it. Only the ticket fires: `ticket` names
    /// it, `host` where it runs (absent for this machine), and `what`
    /// the change that ends the wait (`decision`, the default, `stage`,
    /// `done` or `failed`).
    Wait {
        key: String,
        #[serde(default)]
        due: Option<String>,
        #[serde(default)]
        event: Option<String>,
        next: String,
        #[serde(default)]
        authorized: bool,
        #[serde(default)]
        note: Option<String>,
        #[serde(default)]
        ticket: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        what: Option<String>,
    },
    Done {
        key: String,
        #[serde(default)]
        note: Option<String>,
    },
    Drop {
        key: String,
        #[serde(default)]
        note: Option<String>,
    },
    Note {
        key: String,
        text: String,
    },
    /// The agent is told of each decision of `project` that waits,
    /// those there now included. `host` is where the project runs
    /// (absent for this machine); `decisions` is `owner`, the default,
    /// for those its supervisor may not answer, or `all`.
    Subscribe {
        project: String,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        decisions: Option<String>,
    },
    /// Ends `Subscribe`; what was not told yet is not told any more.
    Unsubscribe {
        project: String,
        #[serde(default)]
        host: Option<String>,
    },
}

/// What `session.items.read` asks for. Dates are `YYYY-MM-DD`, read
/// from local midnight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "read", rename_all = "snake_case")]
pub enum ItemRead {
    /// One item with its answer, history and detail.
    Show { key: String },
    /// Closed items (oldest close first), or every item, narrowed by
    /// close date and by a case-insensitive search.
    List {
        #[serde(default)]
        closed: bool,
        #[serde(default)]
        since: Option<String>,
        #[serde(default)]
        search: Option<String>,
    },
    /// Every item as markdown, or as JSON when `json`; `since` keeps the
    /// items with any history at or after that date.
    Export {
        #[serde(default)]
        since: Option<String>,
        #[serde(default)]
        json: bool,
    },
}

/// One option of a question item: the word the owner answers with and
/// what choosing it does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemOptionView {
    pub word: String,
    #[serde(default)]
    pub consequence: String,
    #[serde(default)]
    pub recommended: bool,
}

/// What an item waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemWaitView {
    #[serde(default)]
    pub due_ms: Option<u64>,
    #[serde(default)]
    pub event: Option<String>,
    pub next: String,
    #[serde(default)]
    pub authorized: bool,
    /// The Dispatch ticket the item waits on, when it does.
    #[serde(default)]
    pub ticket: Option<ItemTicketWaitView>,
    /// The line the due time fired with, once it fired; a ticket wait
    /// beside it ended with it.
    #[serde(default)]
    pub due_fired: Option<String>,
    #[serde(default)]
    pub due_fired_ms: Option<u64>,
    /// When the agent was handed the due line.
    #[serde(default)]
    pub due_sent_ms: Option<u64>,
    /// The due time had passed before due times fired, so it never does.
    #[serde(default)]
    pub due_off: bool,
}

/// A wait on a Dispatch ticket, armed or fired.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemTicketWaitView {
    pub ticket: String,
    /// Where the ticket runs; absent for this machine.
    pub host: Option<String>,
    /// `decision`, `stage`, `done` or `failed`.
    pub what: String,
    /// The line the wait fired with, once it fired.
    pub fired: Option<String>,
    pub fired_ms: Option<u64>,
    /// When the agent was handed the line, typed or shown at a tool call.
    pub sent_ms: Option<u64>,
}

/// An answer recorded and not yet carried out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemAnswerView {
    pub words: String,
    /// `"typed"` or `"tapped"`.
    pub by: String,
    pub at_ms: u64,
}

/// One line of an item's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemHistoryView {
    pub at_ms: u64,
    /// `"asked"`, `"answered"`, `"changed"`, `"carried_out"` or `"note"`.
    pub kind: String,
    pub text: String,
}

/// One item of a standing agent's, as `standing.items` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemView {
    pub key: String,
    #[serde(default)]
    pub parent: Option<String>,
    /// `"needs_answer"`, `"owner_todo"`, `"waiting"`, `"done"` or
    /// `"dropped"`.
    pub state: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub options: Vec<ItemOptionView>,
    #[serde(default)]
    pub waits_on: Option<ItemWaitView>,
    /// A waiting item whose due time has passed.
    #[serde(default)]
    pub due: bool,
    #[serde(default)]
    pub answer: Option<ItemAnswerView>,
    #[serde(default)]
    pub history: Vec<ItemHistoryView>,
    #[serde(default)]
    pub links: Vec<String>,
    pub opened_ms: u64,
    #[serde(default)]
    pub closed_ms: Option<u64>,
    /// Long text kept beside the body.
    #[serde(default)]
    pub detail: String,
    /// How many characters the cap left out of `detail`; 0 when whole.
    #[serde(default)]
    pub detail_left_out: u64,
    /// History lines this reply left out to fit its size cap, the oldest
    /// first; the host still has them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub history_left_out: u64,
    /// Characters of `detail` this reply left out to fit its size cap;
    /// the host still has them, unlike those of `detail_left_out`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub detail_shortened: u64,
    /// Characters of `body` this reply left out to fit its size cap; the
    /// host still has them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub body_shortened: u64,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // the signature serde calls
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Grid units, not pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// What kind of record an id names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordKind {
    Project,
    Session,
    Space,
    Set,
    Run,
}

/// One record a command made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Made {
    pub kind: RecordKind,
    pub id: String,
}

/// Whether the pane exists and what it is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Liveness {
    Running,
    Exited { code: Option<i32> },
    Missing,
}

/// One session as the port reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct SessionView {
    pub id: String,
    pub project: String,
    pub name: String,
    pub kind: SessionKind,
    pub cwd: PathBuf,
    pub notes: String,
    pub liveness: Liveness,
    /// The card's word: `CARD_WORKING`, `CARD_IDLE`, "waiting on you", ...
    pub card: String,
    pub last_exit: Option<i32>,
    /// When the agent last reported that it finished a turn (Claude
    /// Code's Stop hook), in milliseconds since the epoch.
    pub last_stop_at_ms: Option<u64>,
    /// How long the pane has printed nothing, when it is running.
    pub quiet_secs: Option<u64>,
    /// When the pane last printed, in milliseconds since the epoch, for
    /// a client that derives quiet itself. An older app omits it.
    #[serde(default)]
    pub last_activity_ms: Option<u64>,
    /// When the record was last seen alive (a hook event, the pane
    /// printing, the pane going), in milliseconds since the epoch, so an
    /// ended session has an age. An older app omits it.
    #[serde(default)]
    pub last_seen_ms: Option<u64>,
    pub waiting: bool,
    pub waiting_reason: Option<String>,
    /// The pane shows Claude Code's own folder trust question, which
    /// comes before any hook and which `session.trust` answers.
    #[serde(default)]
    pub trust_question: bool,
    /// Why a `session.prompt` now would be refused, or `None` when it
    /// would type. An older app omits it.
    #[serde(default)]
    pub prompt_refusal: Option<String>,
    /// The provider's session id, once the agent has one.
    pub resume_id: Option<String>,
    pub op: Option<String>,
    /// What the agent's last Stop listed as still in flight: background
    /// task kinds (`shell`, `subagent general-purpose`), then `wakeup` or
    /// `recurring wakeup` per cron. Empty from an older app.
    #[serde(default)]
    pub pending: Vec<String>,
    /// The earliest one-shot wakeup's fire time, in milliseconds since
    /// the epoch.
    #[serde(default)]
    pub wakeup_at_ms: Option<u64>,
    /// Until when the last Stop is not the end of the agent's work: the
    /// wakeup's time plus a grace, or a cap on background work. `None`
    /// when nothing is pending; an older app omits it.
    #[serde(default)]
    pub held_until_ms: Option<u64>,
    /// The agent's transcript file as last seen, for a reader that
    /// counts what the session spent. An older app omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<PathBuf>,
    /// The pane's process id while it runs, which leads the pane's
    /// process group. An older app omits it.
    #[serde(default)]
    pub pid: Option<u32>,
    /// A standing agent's run of silent replies to wakes since its last
    /// shown reply. Omitted when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silent: Option<SilentView>,
    /// When set, lists order and age the row by this instead of its
    /// other times, in milliseconds since the epoch: a standing agent's
    /// last shown reply, held while a wake runs or after a silent one.
    /// Omitted when not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_ms: Option<u64>,
}

/// A run of silent replies: how many, and when the last came, in
/// milliseconds since the epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct SilentView {
    pub count: u32,
    #[serde(default)]
    pub last_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct ProjectView {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub space: String,
    pub op: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct SpaceView {
    pub id: String,
    pub name: String,
    pub op: Option<String>,
    /// The global space: a view of every space rather than a record. It
    /// holds sets (`set.new`, `sets`) but no projects, and cannot be
    /// renamed or removed. Its id is fixed.
    #[serde(default)]
    pub view: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct SetView {
    pub id: String,
    pub name: String,
    pub space: String,
    pub items: Vec<Pin>,
    pub op: Option<String>,
    /// What chooses the cards, for a set the user did not arrange by
    /// hand; `items` is then the members as they are laid out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<SetRule>,
}

/// What chooses a rule set's cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SetRule {
    /// Every session active within the last `hours`.
    Recent { hours: u32 },
}

/// Where a review run stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "state")]
pub enum RunState {
    Starting,
    AwaitingFeedback,
    AwaitingResponse,
    Converged,
    AtCap,
    Paused {
        reason: String,
        /// The awaited agent let the round down, rather than a user's
        /// Pause. A field rather than a variant so an older reader,
        /// which has no catch-all, still reads the reply.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        failed: bool,
    },
    Finalized,
    HandedOff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunView {
    pub id: String,
    pub project: String,
    pub definition: String,
    #[serde(flatten)]
    pub state: RunState,
    pub round: u32,
    pub cap: u32,
    pub source: String,
    pub plan: PathBuf,
    pub reviewer: String,
    pub planner: Option<String>,
    pub op: Option<String>,
}

/// One record an operation made, as `find` reports it: still present, or
/// logged and since removed in the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub kind: RecordKind,
    pub id: String,
    pub removed: bool,
    #[serde(default)]
    pub session: Option<SessionView>,
    #[serde(default)]
    pub run: Option<RunView>,
}

/// What `op.status` says about an operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "status")]
pub enum OpStatus {
    /// Never seen: nothing ran.
    Unknown,
    /// Received, and an effect of it is still running.
    InProgress,
    /// The app shut down with an effect of it running.
    Interrupted,
    /// The terminal reply, again.
    Done { reply: Box<Reply> },
}

/// One reply line.
// A reply is built once per request and written out as one line, so a
// large `Session` variant costs nothing worth a box at every site that
// makes or matches one.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "reply")]
pub enum Reply {
    /// The records were made and saved; nothing was launched.
    Persisted {
        made: Vec<Made>,
    },
    /// The records were saved and the launch effect ran.
    Launched {
        made: Vec<Made>,
    },
    Failed {
        reason: String,
    },
    Found {
        records: Vec<Found>,
    },
    OpStatus {
        status: OpStatus,
    },
    Projects {
        projects: Vec<ProjectView>,
    },
    Spaces {
        spaces: Vec<SpaceView>,
    },
    Sets {
        sets: Vec<SetView>,
    },
    Sessions {
        sessions: Vec<SessionView>,
    },
    Session {
        session: SessionView,
    },
    Waiting {
        sessions: Vec<SessionView>,
    },
    Workflow {
        run: RunView,
    },
    Workflows {
        runs: Vec<RunView>,
    },
    /// A pane's text, as `session.screen` asked for it.
    Screen {
        text: String,
    },
    /// What `env.resolve` resolved: the pairs to put in the child's
    /// environment, the AWS method, and each secret with no stored value
    /// as `<set>/VAR`.
    Env {
        pairs: Vec<(String, String)>,
        #[serde(default)]
        aws: Option<AwsMethod>,
        #[serde(default)]
        missing: Vec<String>,
    },
    /// Every environment set, as `env.sets` asked for them.
    EnvSets {
        sets: Vec<EnvSetView>,
    },
    /// The set names granted to the Dispatch runner's record, as
    /// `env.runner` asked for them; `None` when there is no runner record.
    EnvRunner {
        #[serde(default)]
        sets: Option<Vec<String>>,
    },
    /// A command's or query's answer as text for a person or an agent
    /// to read: an opened item's key, or a list of items.
    Text {
        text: String,
    },
    /// A standing agent's items, as `standing.items` asked for them.
    StandingItems {
        items: Vec<ItemView>,
    },
}

impl Reply {
    #[must_use]
    pub fn failed(reason: impl Into<String>) -> Self {
        Self::Failed {
            reason: reason.into(),
        }
    }

    /// Whether this is the port's `NO_ANSWER` failure rather than an
    /// answer from the app.
    #[must_use]
    pub fn is_no_answer(&self) -> bool {
        matches!(self, Self::Failed { reason } if reason == NO_ANSWER)
    }

    /// Parse one line as it arrives on the socket.
    pub fn parse(line: &str) -> Result<Self, String> {
        parse_line(line)
    }

    /// One line, newline included, ready for the socket.
    #[must_use]
    pub fn to_line(&self) -> String {
        to_line(self)
    }

    /// The ids a creation made, if this is a creation's reply.
    #[must_use]
    pub fn made(&self) -> &[Made] {
        match self {
            Self::Persisted { made } | Self::Launched { made } => made,
            _ => &[],
        }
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
    #[test]
    fn a_dispatch_worker_op_is_a_ticket_and_a_nonce() {
        assert!(super::is_dispatch_worker_op("2fac53cf-1a0b9b3f"));
        assert!(!super::is_dispatch_worker_op("sup-Switchboard-710de0ce"));
        assert!(!super::is_dispatch_worker_op("view-Delta-1a0b9b3f"));
        assert!(!super::is_dispatch_worker_op("pj"));
        assert!(!super::is_dispatch_worker_op("2fac53cf-1a0b9b3f-extra"));
        assert!(!super::is_dispatch_worker_op("2FAC53CG-1a0b9b3f"));
    }

    use super::*;

    fn round_trip_request(body: Body) {
        let req = Request::new("op-1", body);
        let line = req.to_line();
        assert!(line.ends_with('\n'));
        assert_eq!(Request::parse(line.trim_end()).unwrap(), req);
    }

    fn round_trip_reply(reply: &Reply) {
        let line = reply.to_line();
        assert_eq!(&Reply::parse(line.trim_end()).unwrap(), reply);
    }

    fn session() -> SessionView {
        SessionView {
            id: "s".into(),
            project: "p".into(),
            name: "investigator".into(),
            kind: SessionKind::Claude,
            cwd: "/tmp".into(),
            notes: String::new(),
            liveness: Liveness::Exited { code: Some(0) },
            card: "exited (0)".into(),
            last_exit: Some(0),
            last_stop_at_ms: Some(1),
            last_activity_ms: None,
            last_seen_ms: Some(4),
            quiet_secs: None,
            waiting: false,
            waiting_reason: None,
            trust_question: false,
            prompt_refusal: None,
            resume_id: Some("uuid".into()),
            op: Some("op-1".into()),
            pending: vec!["shell".into(), "wakeup".into()],
            wakeup_at_ms: Some(2),
            held_until_ms: Some(3),
            transcript: Some("/t/uuid.jsonl".into()),
            pid: None,
            silent: None,
            listed_ms: None,
        }
    }

    fn run() -> RunView {
        RunView {
            id: "r".into(),
            project: "p".into(),
            definition: "Dispatch: reviewer@abc".into(),
            state: RunState::Paused {
                reason: "by you".into(),
                failed: false,
            },
            round: 2,
            cap: 4,
            source: "s".into(),
            plan: "/plan.md".into(),
            reviewer: "rv".into(),
            planner: None,
            op: None,
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one case per variant
    fn every_request_round_trips_and_names_its_kind() {
        let bodies = vec![
            Body::ProjectAdd {
                space: "sp".into(),
                name: "#1".into(),
                root: "/r".into(),
            },
            Body::SessionNew {
                project: "p".into(),
                name: "n".into(),
                session_kind: SessionKind::Claude,
                cwd: "/r".into(),
                launch: Launch::Shell,
                prompt: Some("go".into()),
                notes: "ticket".into(),
                env: BTreeMap::from([("DISPATCH_INPUT_PLAN".into(), "/plan.md".into())]),
                env_sets: vec!["aws-dev".into()],
                replaces: Some("s0".into()),
                dispatch_role: Some(DispatchRole::Unattended),
                proof: Some(LaunchProof {
                    session: "r".into(),
                    token: "t".into(),
                }),
            },
            Body::SessionClone {
                source: "s1".into(),
                name: "rebaser".into(),
                prompt: "rebase".into(),
                notes: "ticket".into(),
                env_sets: vec!["aws-dev".into()],
                dispatch_role: Some(DispatchRole::Unattended),
                proof: None,
            },
            Body::SessionNew {
                project: "p".into(),
                name: "n".into(),
                session_kind: SessionKind::Command,
                cwd: "/r".into(),
                launch: Launch::Command {
                    command: "ls".into(),
                    shell: "/bin/zsh".into(),
                },
                prompt: None,
                notes: String::new(),
                env: BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
            Body::SpaceNew { name: "D".into() },
            Body::SetNew {
                space: "sp".into(),
                name: "queue".into(),
            },
            Body::WorkflowStart {
                source: "s".into(),
                plan: "/p.md".into(),
                definition: "d".into(),
                reviewer_cwd: Some("/att".into()),
                reviewer_args: vec!["--model".into(), "haiku".into()],
                owner_round: None,
                dispatch_role: Some(DispatchRole::Attended),
                owner_notes: Some(OwnerNotes {
                    first: "Hold {plan} to N1.".into(),
                    round: "Still N1.".into(),
                }),
            },
            Body::WorkflowStart {
                source: "s".into(),
                plan: "/p.md".into(),
                definition: "d".into(),
                reviewer_cwd: None,
                reviewer_args: Vec::new(),
                owner_round: Some("objection".into()),
                dispatch_role: None,
                owner_notes: None,
            },
            Body::ProjectRemove {
                project: "p".into(),
            },
            Body::SessionKill {
                session: "s".into(),
            },
            Body::SessionRemove {
                session: "s".into(),
            },
            Body::SessionNotes {
                session: "s".into(),
                text: "t".into(),
            },
            Body::SessionMove {
                session: "s".into(),
                project: "p".into(),
            },
            Body::ProjectRename {
                project: "p".into(),
                name: "n".into(),
            },
            Body::ProjectRoot {
                project: "p".into(),
                root: "/r2".into(),
            },
            Body::SessionWaiting {
                session: "s".into(),
                on: true,
                reason: "finalize?".into(),
            },
            Body::SessionAsk {
                session: "s".into(),
                token: "t".into(),
                message: Some("merge now?".into()),
                ask_kind: None,
                choices: vec![],
            },
            Body::SessionAsk {
                session: "s".into(),
                token: "t".into(),
                message: None,
                ask_kind: None,
                choices: vec![],
            },
            Body::SessionAsk {
                session: "s".into(),
                token: "t".into(),
                message: Some("which?".into()),
                ask_kind: Some("choice".into()),
                choices: vec!["a".into(), "b".into()],
            },
            Body::SessionTrust {
                session: "s".into(),
            },
            Body::SetSync {
                set: "set".into(),
                items: vec![Pin {
                    target: PinTarget::Session {
                        session: "s".into(),
                    },
                    rect: Rect {
                        x: 0,
                        y: 0,
                        w: 10,
                        h: 8,
                    },
                }],
            },
            Body::DefinitionInstall {
                definition: Definition {
                    name: "d".into(),
                    reviewer: AgentKind::Codex,
                    review_first: "a".into(),
                    review_round: "b".into(),
                    respond: "c".into(),
                    respond_to_user: "d".into(),
                    handoff: "e".into(),
                    no_feedback: "f".into(),
                    cap: Some(3),
                },
            },
            Body::WorkflowPause { run: "r".into() },
            Body::WorkflowFinalize { run: "r".into() },
            Body::WorkflowRemove { run: "r".into() },
            Body::SessionSend {
                session: "s".into(),
                text: "hi".into(),
            },
            Body::WorkflowContinue { run: "r".into() },
            Body::WorkflowObject {
                run: "r".into(),
                round: 2,
                text: "no".into(),
            },
            Body::Projects { space: None },
            Body::Spaces,
            Body::Sets { space: "sp".into() },
            Body::Sessions {
                project: "p".into(),
            },
            Body::Session {
                session: "s".into(),
            },
            Body::Waiting,
            Body::Workflow { run: "r".into() },
            Body::Workflows {
                project: "p".into(),
            },
            Body::Find {
                operation: "op".into(),
            },
            Body::OpStatus {
                operation: "op".into(),
            },
            Body::SessionScreen {
                session: "s".into(),
                lines: Some(20),
            },
            Body::EnvResolve {
                session: "s".into(),
                token: "t".into(),
            },
            Body::EnvSets,
            Body::EnvRunner,
            Body::SessionItems {
                session: "s".into(),
                token: "t".into(),
                filter: Some("due".into()),
            },
            Body::StandingItems { name: "ops".into() },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Open {
                    parent: Some("D1".into()),
                    title: "Merge?".into(),
                    body: "b".into(),
                    options: vec![ItemOptionView {
                        word: "merge".into(),
                        consequence: "it merges".into(),
                        recommended: true,
                    }],
                    todo: false,
                    links: vec!["https://example.com".into()],
                    detail: "## Why\n\nlong".into(),
                },
            },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Amend {
                    key: "d1".into(),
                    title: Some("Merge now?".into()),
                    body: None,
                    detail: Some(String::new()),
                    options: vec![ItemOptionView {
                        word: "go".into(),
                        consequence: "it goes".into(),
                        recommended: false,
                    }],
                    recommend: Some("go".into()),
                },
            },
            Body::SessionItemsRead {
                session: "s".into(),
                token: "t".into(),
                read: ItemRead::Show { key: "D1".into() },
            },
            Body::SessionItemsRead {
                session: "s".into(),
                token: "t".into(),
                read: ItemRead::List {
                    closed: true,
                    since: Some("2026-12-01".into()),
                    search: Some("merge".into()),
                },
            },
            Body::SessionItemsRead {
                session: "s".into(),
                token: "t".into(),
                read: ItemRead::Export {
                    since: None,
                    json: true,
                },
            },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Answer {
                    key: "d1".into(),
                    words: "merge".into(),
                },
            },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Wait {
                    key: "D1".into(),
                    due: Some("2026-12-04T10:00:00Z".into()),
                    event: Some("CI".into()),
                    next: "deploy".into(),
                    authorized: true,
                    note: None,
                    ticket: Some("8a0dd2c1".into()),
                    host: None,
                    what: Some("stage".into()),
                },
            },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Done {
                    key: "D1".into(),
                    note: Some("n".into()),
                },
            },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Drop {
                    key: "D1".into(),
                    note: None,
                },
            },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Note {
                    key: "D1".into(),
                    text: "t".into(),
                },
            },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Subscribe {
                    project: "Orchard".into(),
                    host: Some("studio".into()),
                    decisions: Some("all".into()),
                },
            },
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Unsubscribe {
                    project: "Orchard".into(),
                    host: None,
                },
            },
            Body::EnvSetUpsert {
                name: "aws-dev".into(),
                vars: vec![EnvVarView {
                    name: "REGION".into(),
                    value: "us-east-1".into(),
                    secret: false,
                }],
                aws: Some(AwsMethod::Vault {
                    profile: "dev".into(),
                }),
            },
            Body::EnvSecretStore {
                set: "aws-dev".into(),
                name: "TOKEN".into(),
                value: "v".into(),
            },
            Body::EnvGrant {
                project: None,
                session: None,
                runner: true,
                set: "aws-dev".into(),
                remove: false,
            },
        ];
        for body in bodies {
            assert!(!body.kind().is_empty(), "{body:?}");
            round_trip_request(body);
        }
        assert_eq!(Body::Spaces.kind(), "spaces");
        assert_eq!(
            Body::Find {
                operation: "x".into()
            }
            .kind(),
            "find"
        );
        assert_eq!(Body::Spaces.class(), Class::Query);
        assert_eq!(
            Body::SessionScreen {
                session: "s".into(),
                lines: None
            }
            .class(),
            Class::Query
        );
        assert_eq!(
            Request::parse(r#"{"op":"q","kind":"session.screen","session":"s"}"#)
                .unwrap()
                .body,
            Body::SessionScreen {
                session: "s".into(),
                lines: None
            }
        );
        assert_eq!(
            Body::SessionSend {
                session: "s".into(),
                text: String::new()
            }
            .class(),
            Class::NonReplayable
        );
        // A conditional send types as a send does: never repeated.
        let req = Request::parse(r#"{"op":"q","kind":"session.prompt","session":"s","text":"hi"}"#)
            .unwrap();
        assert_eq!(
            req.body,
            Body::SessionPrompt {
                session: "s".into(),
                text: "hi".into()
            }
        );
        assert_eq!(req.body.class(), Class::NonReplayable);
        assert_eq!(req.body.kind(), "session.prompt");
        let run = Body::SessionRun {
            session: "s".into(),
        };
        assert_eq!(run.class(), Class::NonReplayable);
        assert_eq!(run.kind(), "session.run");
        round_trip_request(run);
        round_trip_request(req.body);
        // A view from an older app has no refusal, which reads as none.
        let mut line = serde_json::to_value(session()).unwrap();
        line.as_object_mut().unwrap().remove("prompt_refusal");
        // Nor a transcript, which reads as none and is not written back.
        line.as_object_mut().unwrap().remove("transcript");
        // Nor when it was last seen, which reads as unknown.
        line.as_object_mut().unwrap().remove("last_seen_ms");
        let view: SessionView = serde_json::from_value(line).unwrap();
        assert_eq!(view.prompt_refusal, None);
        assert_eq!(view.last_seen_ms, None);
        assert_eq!(view.transcript, None);
        assert!(
            !serde_json::to_value(&view)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("transcript")
        );
        // A resume starts a paid turn: recovery never repeats it.
        assert_eq!(
            Body::SessionResume {
                session: "s".into()
            }
            .class(),
            Class::NonReplayable
        );
        // An objection starts a paid planner turn, as a resume does.
        let req = Request::parse(
            r#"{"op":"q","kind":"workflow.object","run":"r","round":3,"text":"no"}"#,
        )
        .unwrap();
        assert_eq!(
            req.body,
            Body::WorkflowObject {
                run: "r".into(),
                round: 3,
                text: "no".into()
            }
        );
        assert_eq!(req.body.class(), Class::NonReplayable);
    }

    #[test]
    fn an_ask_line_reads_with_or_without_a_message_and_is_idempotent() {
        let req = Request::parse(
            r#"{"op":"a","kind":"session.ask","session":"s","token":"t","message":"merge?"}"#,
        )
        .unwrap();
        assert_eq!(req.body.class(), Class::Idempotent);
        assert_eq!(req.body.kind(), "session.ask");
        let req =
            Request::parse(r#"{"op":"a","kind":"session.ask","session":"s","token":"t"}"#).unwrap();
        assert!(matches!(req.body, Body::SessionAsk { message: None, .. }));
    }

    #[test]
    fn a_lan_refusal_round_trips_and_is_idempotent() {
        let body = Body::SessionLanRefused {
            session: "s".into(),
            token: "t".into(),
            target: "192.0.2.1:43187".into(),
            control: true,
        };
        let line = Request::new("a", body.clone()).to_line();
        assert!(line.contains(r#""kind":"session.lan-refused""#), "{line}");
        let req = Request::parse(line.trim_end()).unwrap();
        assert_eq!(req.body, body);
        assert_eq!(req.body.class(), Class::Idempotent);
        assert_eq!(req.body.kind(), "session.lan-refused");
    }

    #[test]
    fn a_structured_ask_keeps_its_kind_tag_and_older_lines_read_as_plain() {
        let body = Body::SessionAsk {
            session: "s".into(),
            token: "t".into(),
            message: Some("pick".into()),
            ask_kind: Some("choice".into()),
            choices: vec!["a".into(), "b".into()],
        };
        let line = serde_json::to_string(&Request {
            op: "a".into(),
            body: body.clone(),
        })
        .unwrap();
        assert!(line.contains(r#""kind":"session.ask""#), "{line}");
        assert!(line.contains(r#""ask_kind":"choice""#), "{line}");
        assert_eq!(Request::parse(&line).unwrap().body, body);
        let req = Request::parse(
            r#"{"op":"a","kind":"session.ask","session":"s","token":"t","message":"m"}"#,
        )
        .unwrap();
        let Body::SessionAsk {
            ask_kind, choices, ..
        } = req.body
        else {
            panic!("not an ask");
        };
        assert_eq!(ask_kind, None);
        assert_eq!(choices, Vec::<String>::new());
    }

    #[test]
    fn a_workflow_start_line_without_an_owner_round_or_notes_still_reads() {
        let req = Request::parse(
            r#"{"op":"r","kind":"workflow.start","source":"s","plan":"/p.md","definition":"d"}"#,
        )
        .unwrap();
        assert!(matches!(
            req.body,
            Body::WorkflowStart {
                owner_round: None,
                owner_notes: None,
                ..
            }
        ));
        let line = serde_json::to_string(&req).unwrap();
        assert!(!line.contains("owner_round"), "{line}");
        assert!(!line.contains("owner_notes"), "{line}");
    }

    #[test]
    fn op_ids_carry_the_program_name() {
        assert!(op_id("switchboard-ask").starts_with("switchboard-ask-"));
    }

    #[test]
    fn env_lines_read_as_the_doc_writes_them_and_resolve_is_a_query() {
        let req =
            Request::parse(r#"{"op":"q","kind":"env.resolve","session":"s","token":"t"}"#).unwrap();
        assert_eq!(req.body.class(), Class::Query);
        let req = Request::parse(r#"{"op":"g","kind":"env.grant","runner":true,"set":"aws-dev"}"#)
            .unwrap();
        assert_eq!(req.body.class(), Class::Idempotent);
        let aws: AwsMethod = serde_json::from_str(r#"{"method":"vault","profile":"dev"}"#).unwrap();
        assert_eq!(
            aws,
            AwsMethod::Vault {
                profile: "dev".into()
            }
        );
        assert_eq!(
            serde_json::to_string(&AwsMethod::Static).unwrap(),
            r#"{"method":"static"}"#
        );
        // An older Dispatch's line, without sets, still reads.
        let req = Request::parse(
            r#"{"op":"c","kind":"session.clone","source":"s","name":"n","prompt":"p"}"#,
        )
        .unwrap();
        assert!(matches!(req.body, Body::SessionClone { env_sets, .. } if env_sets.is_empty()));
    }

    #[test]
    fn a_launch_proofs_debug_leaves_the_token_out() {
        let proof = LaunchProof {
            session: "runner-id".into(),
            token: "s3cret-token".into(),
        };
        let shown = format!("{proof:?}");
        assert!(shown.contains("runner-id"), "{shown}");
        assert!(!shown.contains("s3cret-token"), "{shown}");
        let body = Body::SessionClone {
            source: "s".into(),
            name: "n".into(),
            prompt: "p".into(),
            notes: String::new(),
            env_sets: vec!["dev".into()],
            dispatch_role: None,
            proof: Some(proof),
        };
        assert!(!format!("{body:?}").contains("s3cret-token"));
        // No proof writes no key, so an older app reads the same line.
        let line = Request::new(
            "c",
            Body::SessionClone {
                source: "s".into(),
                name: "n".into(),
                prompt: "p".into(),
                notes: String::new(),
                env_sets: Vec::new(),
                dispatch_role: None,
                proof: None,
            },
        )
        .to_line();
        assert!(!line.contains("proof"), "{line}");
    }

    #[test]
    fn an_env_runner_line_is_a_query() {
        let req = Request::parse(r#"{"op":"q","kind":"env.runner"}"#).unwrap();
        assert_eq!(req.body, Body::EnvRunner);
        assert_eq!(req.body.class(), Class::Query);
        let reply = Reply::parse(r#"{"reply":"env-runner","sets":["dev"]}"#).unwrap();
        assert_eq!(
            reply,
            Reply::EnvRunner {
                sets: Some(vec!["dev".into()])
            }
        );
    }

    #[test]
    fn a_host_restart_line_parses_and_is_never_replayed() {
        let req = Request::parse(r#"{"op":"h","kind":"host.restart"}"#).unwrap();
        assert_eq!(req.body, Body::HostRestart);
        assert_eq!(req.body.kind(), "host.restart");
        assert_eq!(req.body.class(), Class::NonReplayable);
        assert!(req.body.is_command());
        round_trip_request(Body::HostRestart);
    }

    #[test]
    fn a_runner_line_round_trips_for_each_verb_and_only_a_restart_is_non_replayable() {
        for (verb, class) in [
            (RunnerVerb::Stop, Class::Idempotent),
            (RunnerVerb::Start, Class::Idempotent),
            (RunnerVerb::Restart, Class::NonReplayable),
        ] {
            let body = Body::DispatchRunner { action: verb };
            assert_eq!(body.kind(), "dispatch.runner");
            assert_eq!(body.class(), class);
            round_trip_request(body);
        }
        let req =
            Request::parse(r#"{"op":"r","kind":"dispatch.runner","action":"restart"}"#).unwrap();
        assert_eq!(
            req.body,
            Body::DispatchRunner {
                action: RunnerVerb::Restart
            }
        );
    }

    #[test]
    fn a_resume_line_reads_as_the_doc_writes_it() {
        let req = Request::parse(r#"{"op":"r","kind":"session.resume","session":"s1"}"#).unwrap();
        assert_eq!(
            req.body,
            Body::SessionResume {
                session: "s1".into()
            }
        );
        assert_eq!(req.body.kind(), "session.resume");
        round_trip_request(req.body);
    }

    #[test]
    fn a_dispatch_role_rides_each_creation_line_and_none_writes_no_key() {
        let lines = [
            r#"{"op":"a","kind":"session.new","project":"p","name":"n","session_kind":"shell","cwd":"/r","launch":"shell"}"#,
            r#"{"op":"a","kind":"session.clone","source":"s","name":"n","prompt":"p"}"#,
            r#"{"op":"a","kind":"workflow.start","source":"s","plan":"/p.md","definition":"d"}"#,
        ];
        for line in lines {
            // An older Dispatch's line, with no role, reads as `None`
            // and writes back without the key.
            let req = Request::parse(line).unwrap();
            assert_eq!(dispatch_role(&req.body), None, "{line}");
            assert!(!req.to_line().contains("dispatch_role"), "{line}");
            for role in [DispatchRole::Unattended, DispatchRole::Attended] {
                let marked = line.replace(
                    r#""op":"a","#,
                    &format!(
                        r#""op":"a","dispatch_role":{},"#,
                        serde_json::to_string(&role).unwrap()
                    ),
                );
                let req = Request::parse(&marked).unwrap();
                assert_eq!(dispatch_role(&req.body), Some(role), "{marked}");
                let again = Request::parse(&req.to_line()).unwrap();
                assert_eq!(again, req);
            }
        }
        assert_eq!(
            serde_json::to_string(&DispatchRole::Unattended).unwrap(),
            r#""unattended""#
        );
    }

    fn dispatch_role(body: &Body) -> Option<DispatchRole> {
        match body {
            Body::SessionNew { dispatch_role, .. }
            | Body::SessionClone { dispatch_role, .. }
            | Body::WorkflowStart { dispatch_role, .. } => *dispatch_role,
            _ => None,
        }
    }

    #[test]
    fn a_session_new_without_replaces_writes_no_replaces_key() {
        let line = Request::new(
            "a",
            Body::SessionNew {
                project: "p".into(),
                name: "n".into(),
                session_kind: SessionKind::Shell,
                cwd: "/r".into(),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        )
        .to_line();
        assert!(!line.contains("replaces"), "{line}");
        let req = Request::parse(&line).unwrap();
        assert!(matches!(req.body, Body::SessionNew { replaces: None, .. }));
    }

    #[test]
    fn a_request_line_reads_as_the_doc_writes_it() {
        let req = Request::parse(r#"{"op":"a","kind":"session.kill","session":"s1"}"#).unwrap();
        assert_eq!(req.op, "a");
        assert_eq!(
            req.body,
            Body::SessionKill {
                session: "s1".into()
            }
        );
        assert!(Request::parse("not json").is_err());
        assert!(Request::parse(r#"{"op":"a","kind":"nothing"}"#).is_err());
    }

    #[test]
    fn an_item_call_is_non_replayable_and_its_reads_are_queries() {
        let call = Body::SessionItem {
            session: "s".into(),
            token: "t".into(),
            call: ItemCall::Note {
                key: "D1".into(),
                text: "x".into(),
            },
        };
        assert_eq!(call.class(), Class::NonReplayable);
        assert_eq!(call.kind(), "session.item");
        let list = Body::SessionItems {
            session: "s".into(),
            token: "t".into(),
            filter: None,
        };
        assert_eq!(list.class(), Class::Query);
        let read = Body::StandingItems { name: "ops".into() };
        assert_eq!(read.class(), Class::Query);
        assert_eq!(read.kind(), "standing.items");
        let show = Body::SessionItemsRead {
            session: "s".into(),
            token: "t".into(),
            read: ItemRead::Show { key: "D1".into() },
        };
        assert_eq!(show.class(), Class::Query);
        assert_eq!(show.kind(), "session.items.read");
        // The verb is the call's tag, so the body's own `kind` is free.
        let line = Request::new("o", call).to_line();
        assert!(line.contains(r#""verb":"note""#), "{line}");
    }

    // One literal per reply variant: the list is long because the wire is.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn every_reply_round_trips() {
        let made = vec![Made {
            kind: RecordKind::Session,
            id: "s".into(),
        }];
        let replies = vec![
            Reply::Persisted { made: made.clone() },
            Reply::Launched { made: made.clone() },
            Reply::failed("no"),
            Reply::Found {
                records: vec![Found {
                    kind: RecordKind::Session,
                    id: "s".into(),
                    removed: true,
                    session: None,
                    run: Some(run()),
                }],
            },
            Reply::OpStatus {
                status: OpStatus::Unknown,
            },
            Reply::OpStatus {
                status: OpStatus::Interrupted,
            },
            Reply::OpStatus {
                status: OpStatus::Done {
                    reply: Box::new(Reply::Launched { made }),
                },
            },
            Reply::Projects {
                projects: vec![ProjectView {
                    id: "p".into(),
                    name: "#1".into(),
                    root: "/r".into(),
                    space: "sp".into(),
                    op: None,
                }],
            },
            Reply::Spaces {
                spaces: vec![SpaceView {
                    id: "sp".into(),
                    name: "D".into(),
                    op: Some("o".into()),
                    view: false,
                }],
            },
            Reply::Sets {
                sets: vec![SetView {
                    id: "set".into(),
                    name: "q".into(),
                    space: "sp".into(),
                    items: vec![],
                    op: None,
                    rule: Some(SetRule::Recent { hours: 24 }),
                }],
            },
            Reply::Sessions {
                sessions: vec![session()],
            },
            Reply::Session { session: session() },
            Reply::Waiting {
                sessions: vec![session()],
            },
            Reply::Workflow { run: run() },
            Reply::Workflows { runs: vec![run()] },
            Reply::Screen {
                text: "$ ls\nsrc".into(),
            },
            Reply::Env {
                pairs: vec![("A".into(), "b".into())],
                aws: Some(AwsMethod::Sso {
                    profile: "p".into(),
                }),
                missing: vec!["aws-dev/TOKEN".into()],
            },
            Reply::EnvSets {
                sets: vec![EnvSetView {
                    name: "aws-dev".into(),
                    vars: vec![EnvVarView::default()],
                    aws: Some(AwsMethod::Static),
                }],
            },
            Reply::EnvRunner {
                sets: Some(vec!["dev".into()]),
            },
            Reply::EnvRunner { sets: None },
            Reply::Text { text: "D1".into() },
            Reply::StandingItems {
                items: vec![ItemView {
                    key: "D1.2".into(),
                    parent: Some("D1".into()),
                    state: "waiting".into(),
                    title: "t".into(),
                    body: String::new(),
                    options: vec![ItemOptionView {
                        word: "go".into(),
                        consequence: String::new(),
                        recommended: false,
                    }],
                    waits_on: Some(ItemWaitView {
                        due_ms: Some(5),
                        event: None,
                        next: "n".into(),
                        authorized: false,
                        ticket: Some(ItemTicketWaitView {
                            ticket: "8a0dd2c1".into(),
                            host: None,
                            what: "decision".into(),
                            fired: Some("line".into()),
                            fired_ms: Some(6),
                            sent_ms: None,
                        }),
                        due_fired: Some("due line".into()),
                        due_fired_ms: Some(7),
                        due_sent_ms: Some(8),
                        due_off: false,
                    }),
                    due: true,
                    answer: Some(ItemAnswerView {
                        words: "go".into(),
                        by: "tapped".into(),
                        at_ms: 4,
                    }),
                    history: vec![ItemHistoryView {
                        at_ms: 1,
                        kind: "asked".into(),
                        text: "t".into(),
                    }],
                    links: vec![],
                    opened_ms: 1,
                    closed_ms: None,
                    detail: "d".into(),
                    detail_left_out: 3,
                    history_left_out: 0,
                    detail_shortened: 0,
                    body_shortened: 0,
                }],
            },
        ];
        for reply in &replies {
            round_trip_reply(reply);
        }
    }

    #[test]
    fn a_paused_run_reads_without_the_failed_flag_and_writes_it_only_when_set() {
        let paused: RunState = serde_json::from_str(r#"{"state":"paused","reason":"x"}"#).unwrap();
        assert_eq!(
            paused,
            RunState::Paused {
                reason: "x".into(),
                failed: false
            }
        );
        assert_eq!(
            serde_json::to_string(&paused).unwrap(),
            r#"{"state":"paused","reason":"x"}"#
        );
        let failed = RunState::Paused {
            reason: "x".into(),
            failed: true,
        };
        let text = serde_json::to_string(&failed).unwrap();
        assert_eq!(text, r#"{"state":"paused","reason":"x","failed":true}"#);
        assert_eq!(serde_json::from_str::<RunState>(&text).unwrap(), failed);
    }

    #[test]
    fn standing_commands_parse_with_defaults_and_classes() {
        let req = Request::parse(r#"{"op":"o","kind":"standing.new","name":"ops"}"#).unwrap();
        assert_eq!(
            req.body,
            Body::StandingNew {
                name: "ops".into(),
                agent: None,
                instructions: None,
                launch_flags: Vec::new(),
                remote_control: false,
            }
        );
        assert_eq!(req.body.class(), Class::Creation);
        // False is not written, so an older app never sees the key.
        assert!(
            !serde_json::to_string(&req.body)
                .unwrap()
                .contains("remote_control")
        );
        let codex = Body::StandingNew {
            name: "rev".into(),
            agent: Some(AgentKind::Codex),
            instructions: Some("Review.".into()),
            launch_flags: vec!["--model".into(), "o4".into()],
            remote_control: false,
        };
        round_trip_request(codex);
        round_trip_request(Body::StandingNew {
            name: "ops".into(),
            agent: None,
            instructions: None,
            launch_flags: Vec::new(),
            remote_control: true,
        });
        let rc = Body::StandingRemoteControl {
            session: "s".into(),
            on: true,
        };
        assert_eq!(rc.kind(), "standing.remote-control");
        assert_eq!(rc.class(), Class::Idempotent);
        round_trip_request(rc);
        let restart = Body::StandingRestart {
            session: "s".into(),
        };
        assert_eq!(restart.kind(), "standing.restart");
        assert_eq!(restart.class(), Class::NonReplayable);
        let remove = Body::StandingRemove {
            session: "s".into(),
        };
        assert_eq!(remove.kind(), "standing.remove");
        assert_eq!(remove.class(), Class::Idempotent);
        let answer = Body::StandingAnswer {
            name: "ops".into(),
            answers: vec![ItemPick {
                key: "D1".into(),
                word: "merge".into(),
            }],
            own: vec![ItemOwn {
                key: "D2".into(),
                text: "later".into(),
            }],
        };
        assert_eq!(answer.kind(), "standing.answer");
        assert_eq!(answer.class(), Class::NonReplayable);
        round_trip_request(answer);
    }

    #[test]
    fn a_wait_view_from_before_due_times_fired_still_reads() {
        let old: ItemWaitView = serde_json::from_str(r#"{"due_ms":5,"next":"renew"}"#).unwrap();
        assert_eq!(old.due_ms, Some(5));
        assert_eq!(
            (
                old.due_fired,
                old.due_fired_ms,
                old.due_sent_ms,
                old.due_off
            ),
            (None, None, None, false)
        );
    }
}
