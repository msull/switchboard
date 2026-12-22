//! One step of one ticket. The runner reads what Switchboard says about
//! the ticket's sessions and runs, decides, and acts through the port,
//! writing the ticket before and after every request. Nothing here
//! retries on its own: a failure is a decision.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use dispatch_control as wire_dispatch;
use switchboard_control::{self as wire, Body, Reply, Request, RunState};

use crate::UsageError;
use crate::after::AfterKind;
use crate::base::{Lookup, Verdict};
use crate::bitbucket::{Bitbucket, bitbucket_repo};
use crate::clone::CloneState;
use crate::git::{Adopted, Confine, Network, Push, Rebased, Repo, is_clean_beside, yyyymmdd};
use crate::github::{CheckReading, Checks, Gh, PullRequests, github_repo};
use crate::health::Health;
use crate::pictures::{relist_open_gates, remedy_evidence, retaken};
use crate::pipeline::{
    Context, DeployWait, Gate, Lane, NoteRoute, OnDirty, Pipeline, Rate, Stage, StageKind, Write,
    base_context, env_key, env_sets,
};
use crate::port::Port;
use crate::report::rates_with;
use crate::restart::{DISCARDED_BY, SUPERSEDED_BY};
use crate::review::{checks_key, find_reviewer_mut, reviewer_key};
use crate::services::{SERVICE, push_stuck, stuck_answer, stuck_pending, withdraw_stuck};
use crate::store::{
    DataDir, Lock, Settings, expand_home, read_project, read_ticket, shell_unsafe, write_project,
    write_ticket_stamped,
};
use crate::template::Vars;
use crate::ticket::{
    Attempt, AttemptKind, AttemptState, BaseKind, CheckGroup, CheckRead, CloseProgress, Decision,
    DecisionKind, DecisionState, Evidence, EvidenceFile, Forgotten, GateRun, HELD_IDLE_POLLS,
    HeadMove, HeadReading, Held, LaneRecord, MergeWait, Operation, OrphanKill, ProjectState,
    PullRequestRecord, PullRequestSource, RELAUNCH, RefreshConflict, Refreshed, Released,
    RoundState, RunSession, SETTLE_POLLS, STOP_IDLE_POLLS, STUCK, ServiceState, Settle, SlotWait,
    SourceSnapshot, Ticket, TicketBase, TicketState, TranscriptRef, WaitUntil, held_polls_after,
};

/// What a fetch of one pull request's lane did to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Advance {
    /// The lane already stood where the remote does, or at a rewrite
    /// the owner resumed past.
    Same,
    /// Fast-forwarded to the remote's new head.
    Moved,
    /// The ticket was parked instead.
    Parked,
}

/// A day in ms: how often the evidence sweep runs, and the unit of
/// `evidence_keep_days`.
const DAY_MS: u64 = 86_400_000;

/// How often a `pr-checks` gate reads the provider.
pub const PR_POLL_MS: u64 = 60_000;
/// How long lookups may keep failing before the gate asks.
pub const PR_ERROR_GRACE_MS: u64 = 3_600_000;
/// How long after the tree's head moves a `none` reading waits rather
/// than asks: a provider attaches a new head's checks a little after the
/// push, so for a minute or so a repository with CI reads as one without.
pub const PR_YOUNG_HEAD_MS: u64 = 120_000;
/// How long after Dispatch's own push a provider that still reports the
/// head from before it is waited on rather than asked about: git said
/// the remote took the push, so the provider's reading is the stale one.
/// It exceeds `PR_POLL_MS` so at least one re-read falls inside it.
pub const PR_PUSH_LAG_MS: u64 = 120_000;

/// How long a merged lane's base pipeline may run, or fail to be read,
/// before a lane waiting on it is asked about its merge anyway.
pub const BASE_RUN_WAIT_MS: u64 = 3_600_000;

/// The pseudo-stage a refresh rebaser's attempts and questions carry:
/// not in any pipeline, so no stage mistakes them for its own.
pub const REFRESH: &str = "refresh";

/// The pseudo-stage of the one review pass a conflicted bring-up gets
/// after the pipeline's last code review stage, and of its question: not
/// in any pipeline, so no stage mistakes them for its own.
pub const RESOLUTION: &str = dispatch_control::RESOLUTION;

/// The pseudo-stage the cut's questions carry: not in any pipeline, so
/// no stage mistakes them for its own.
pub const CUT: &str = "cut";

/// How long a killed check may take to read as gone before a park or a
/// close sends SIGKILL to its group and goes on, saying so in the
/// cancellation reason: well past the seconds a test run takes to exit
/// on TERM.
pub const STOP_LIMIT_MS: u64 = 120_000;

/// The line typed into an agent's session when it stops with its tree
/// not clean, before the question.
pub const NUDGE_TEXT: &str = "The stage is not done: the tree is not clean. Commit your work, or revert anything that is not part of it, then stop.";

/// The ledger intent of a nudge. Recorded on the attempt before it is
/// sent, so recovery neither repeats it nor asks about it.
pub(crate) const NUDGE: &str = "nudge";
/// The ledger intent of `workflow.object`, the owner's objection.
pub(crate) const REVISE: &str = "revise";

/// Everything the runner acts through.
pub struct Runner {
    pub data: DataDir,
    pub port: Box<dyn Port>,
    pub git: Box<dyn Repo>,
    /// Pull requests on GitHub, for the `pr-checks` and `pr-merged`
    /// gates; `gh` unless a test swaps in a fake.
    pub prs: Box<dyn PullRequests>,
    /// The same on Bitbucket Cloud, through its API.
    pub bitbucket: Box<dyn PullRequests>,
    /// The writer lock while a transaction runs; saves inside it write
    /// straight through, saves outside it take the lock for the write.
    held: Option<Lock>,
    /// Set when `unlocked` could not take the writer lock back inside a
    /// transaction: what the transaction read before is stale, so every
    /// write is refused until it ends.
    lock_lost: bool,
    /// The disk hold as last logged, so a full disk is one line, not
    /// one a second.
    low_disk: Option<String>,
    /// Checks a park, a close or a lost check's restart killed and is
    /// waiting on, by key: when the first kill was sent. Not saved: a
    /// restarted runner rebuilds an entry from the gate's recorded
    /// group, with the time of that group's first kill.
    stopping: BTreeMap<String, u64>,
    /// What this runner's calls to Switchboard and the providers did,
    /// for `runner.json`. Kept in memory only. A `RefCell` because the
    /// provider calls run in `&self` methods that hold a borrow of
    /// `self` while they call; each use is one statement that never
    /// holds the borrow across another call.
    pub health: RefCell<Health>,
    /// Who the commands run through this runner are for: `supervisor`
    /// when a project's supervisor session ran them, `None` for the
    /// owner, the port and the runner itself. Stamped on what they take,
    /// answer, park, resume and close.
    pub actor: Option<String>,
    /// The resource each ticket was last logged waiting for, by ticket
    /// id, so a wait is one line, not one a second.
    pub(crate) held_back: BTreeMap<String, String>,
    /// The ticket each ticket was last logged waiting on for the
    /// project's base tree, by ticket id. Apart from `held_back`, which
    /// `take_holds` rewrites every pass.
    pub(crate) base_waits: BTreeMap<String, String>,
    /// `switchboard-env` beside this executable, when it is there: what
    /// an agent with environment sets is told to run its commands
    /// through, and what wraps a command gate with `env`.
    pub env_bin: Option<PathBuf>,
    /// The Switchboard record this runner's pane belongs to and that
    /// launch's token, read at start; `None` for a runner started by
    /// hand, which can run no command gate with `env`.
    pub credentials: Option<RunnerCredentials>,
    /// When this runner last swept closed tickets' evidence. Not saved:
    /// a restarted runner sweeps again at once, which removes nothing
    /// new.
    last_evidence_sweep_ms: Option<u64>,
    /// The build this process started with, read once by `run` before
    /// its first pass; the status reply carries it. Blank for a runner
    /// made for a one-off command.
    pub build: dispatch_control::BuildId,
    /// Set by `step_all`: this process is the runner that steps tickets,
    /// so an `[after]` command it starts is one it can poll. A CLI or the
    /// port's runner never steps, and leaves the command to the runner.
    pub(crate) stepping: bool,
    /// The slot limit as the ticket being stepped sees it.
    slot: SlotPass,
}

/// One ticket's pass against the project's `slots`: set by `step_one`
/// before the step, settled into `Ticket::slot_wait` after it.
struct SlotPass {
    /// A slot is free. True outside `step_one`.
    room: bool,
    /// The stage the pass began at.
    stage: usize,
    /// A start was held back for want of a slot.
    start: bool,
    /// The contexts whose fixer or rebaser was held back.
    remedies: BTreeSet<String>,
    /// The contexts whose pull request was read.
    read: BTreeSet<String>,
}

impl Default for SlotPass {
    fn default() -> Self {
        Self {
            room: true,
            stage: 0,
            start: false,
            remedies: BTreeSet::new(),
            read: BTreeSet::new(),
        }
    }
}

/// The runner's own Switchboard record and launch token, from
/// `SWITCHBOARD_RECORD_ID` and `SWITCHBOARD_RECORD_TOKEN`. The token
/// goes only into a gate run under `switchboard-env exec`, which
/// resolves the runner's grants with it.
#[derive(Clone)]
pub struct RunnerCredentials {
    pub record: String,
    pub token: String,
}

impl std::fmt::Debug for RunnerCredentials {
    // The token is as private as the pane's environment: never printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunnerCredentials")
            .field("record", &self.record)
            .finish_non_exhaustive()
    }
}

impl RunnerCredentials {
    /// The record id and token of the pane this process runs in, when it
    /// has both.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let record = std::env::var(wire::RECORD_ID_ENV).ok()?;
        let token = std::env::var(wire::RECORD_TOKEN_ENV).ok()?;
        (!record.is_empty() && !token.is_empty()).then_some(Self { record, token })
    }
}

/// `request` with the runner's proof added, when it is a `session.new`
/// or `session.clone` that names environment sets and the runner has
/// credentials; `None` sends it as it is. The app attaches sets only for
/// the runner's own record and token. The proof is added here, on the
/// way out, so the request a ledger keeps never holds the token; with no
/// credentials the app refuses the request, naming the set.
fn with_proof(request: &Request, credentials: Option<&RunnerCredentials>) -> Option<Request> {
    let creds = credentials?;
    let mut proven = request.clone();
    let proof = match &mut proven.body {
        Body::SessionNew {
            env_sets, proof, ..
        }
        | Body::SessionClone {
            env_sets, proof, ..
        } if !env_sets.is_empty() => proof,
        _ => return None,
    };
    *proof = Some(wire::LaunchProof {
        session: creds.record.clone(),
        token: creds.token.clone(),
    });
    Some(proven)
}

/// The executable `name` beside the running one (the app bundle's
/// `Contents/MacOS`), when that file exists.
#[must_use]
pub fn bin_beside_exe(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?.join(name);
    bin.is_file().then_some(bin)
}

/// `switchboard-env` beside the running executable, when it exists.
#[must_use]
pub fn env_bin_beside_exe() -> Option<PathBuf> {
    bin_beside_exe("switchboard-env")
}

/// `switchboard-ask` beside the running executable, when it exists.
#[must_use]
pub fn ask_bin_beside_exe() -> Option<PathBuf> {
    bin_beside_exe("switchboard-ask")
}

/// A path as a prompt tells an agent to type it: quoted for a shell
/// when it holds a space.
#[must_use]
pub fn shell_path(bin: &Path) -> String {
    let path = bin.display().to_string();
    if path.contains(char::is_whitespace) {
        format!("'{}'", path.replace('\'', "'\\''"))
    } else {
        path
    }
}

/// The prompt sentence an agent with environment sets gets: how to run
/// a command with their credentials.
#[must_use]
pub fn env_sentence(bin: &Path) -> String {
    let path = shell_path(bin);
    format!(
        "Commands that need credentials run through `{path} exec -- <command>`; never look for credential files or profiles."
    )
}

/// Where a stop of an attempt's checks or command reviewers stands: a
/// park's, a close's, a failed round's, or one before lost checks start
/// again or a lost reviewer fails.
pub(crate) enum GateStop {
    /// Nothing of the checks is left, or none were running.
    Gone,
    /// Killed, and something of them still runs within the limit.
    Waiting,
    /// Still running at the limit, so stepped up to SIGKILL: the clause
    /// the cancellation reason carries.
    OverLimit(String),
}

impl GateStop {
    /// Two stops of one pass as one: waiting if either waits, otherwise
    /// every over-limit clause.
    pub(crate) fn and(self, other: GateStop) -> GateStop {
        match (self, other) {
            (GateStop::Waiting, _) | (_, GateStop::Waiting) => GateStop::Waiting,
            (GateStop::OverLimit(a), GateStop::OverLimit(b)) => {
                GateStop::OverLimit(format!("{a}; {b}"))
            }
            (GateStop::OverLimit(s), GateStop::Gone) | (GateStop::Gone, GateStop::OverLimit(s)) => {
                GateStop::OverLimit(s)
            }
            (GateStop::Gone, GateStop::Gone) => GateStop::Gone,
        }
    }
}

/// Whose process group a stop is after.
#[derive(Clone, Copy)]
pub(crate) enum Owner<'a> {
    /// The attempt's checks, or its review round's.
    Checks,
    /// A command reviewer of the attempt.
    Reviewer {
        /// The reviewer's round: a command reviewer has the same name
        /// in every round, so this tells its record apart.
        round: u32,
        /// The reviewer's name in the stage's `reviewers`.
        name: &'a str,
    },
}

impl<'a> Owner<'a> {
    /// What logs call it.
    fn what(self, key: &str) -> String {
        match self {
            Owner::Checks => format!("checks {key}"),
            Owner::Reviewer { name, .. } => format!("reviewer {name} {key}"),
        }
    }

    /// The `OrphanKill::reviewer` it records: `None` is the checks.
    fn reviewer(self) -> Option<&'a str> {
        match self {
            Owner::Checks => None,
            Owner::Reviewer { name, .. } => Some(name),
        }
    }
}

/// The contexts a stage runs in: `(name, cwd, lane)`.
pub(crate) type Contexts = Vec<(String, PathBuf, Option<String>)>;

/// What the project's base tree is ready for, right before a deploy of
/// a lane's base starts in it.
pub(crate) enum BaseRefresh {
    /// At the base, set up: start the command.
    Ready,
    /// Another ticket's deploy runs in it: start nothing yet.
    Wait,
    /// It could not be brought to the base; the attempt fails with this.
    Fail(String),
}

/// What one ticket's step changed in the project's counts: a slot
/// taken, and questions asked without one.
struct Stepped {
    took_slot: bool,
    asked: u32,
}

impl Runner {
    #[must_use]
    pub fn new(data: DataDir, port: Box<dyn Port>, git: Box<dyn Repo>) -> Self {
        // The field takes ownership of `data`, so the path it needs is
        // taken first.
        let env_file = data.root.join("env");
        Self {
            data,
            port,
            git,
            prs: Box::new(Gh),
            bitbucket: Box::new(Bitbucket::new(env_file)),
            held: None,
            lock_lost: false,
            low_disk: None,
            stopping: BTreeMap::new(),
            health: RefCell::new(Health::default()),
            actor: None,
            held_back: BTreeMap::new(),
            base_waits: BTreeMap::new(),
            env_bin: None,
            credentials: None,
            last_evidence_sweep_ms: None,
            build: dispatch_control::BuildId::default(),
            stepping: false,
            slot: SlotPass::default(),
        }
    }

    /// Whole gigabytes free on the volume that holds the worktrees;
    /// `None` when that cannot be read, which holds nothing back.
    #[must_use]
    pub fn free_gb(&self) -> Option<u32> {
        let mut dir = self.data.worktrees_dir();
        while !dir.exists() {
            dir = dir.parent()?.to_path_buf();
        }
        match self.git.free_bytes(&dir) {
            Ok(bytes) => Some(u32::try_from(bytes / 1_000_000_000).unwrap_or(u32::MAX)),
            Err(e) => {
                log::warn!("free space at {} unreadable: {e:#}", dir.display());
                None
            }
        }
    }

    /// Why a full disk holds new starts for `policy`, if it does; logged
    /// when it begins and when it ends.
    fn disk_hold(&mut self, policy: &crate::pipeline::Policy, free_gb: Option<u32>) -> bool {
        let hold = free_gb
            .filter(|free| *free < policy.min_free_gb)
            .map(|free| {
                format!(
                    "{free} GB free on the worktrees' volume, the policy wants {}",
                    policy.min_free_gb
                )
            });
        if hold != self.low_disk {
            match &hold {
                Some(why) => log::warn!("nothing new starts: {why}"),
                None => log::info!("free space is back above the policy's floor"),
            }
            self.low_disk.clone_from(&hold);
        }
        hold.is_some()
    }

    /// Run `f` as one read-modify-write under the writer lock: nothing
    /// from the terminal lands between the reads and the writes inside.
    /// Nested calls share the outer lock.
    pub fn transaction<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.held.is_some() {
            return f(self);
        }
        self.held = Some(self.data.lock()?);
        let result = f(self);
        self.held = None;
        self.lock_lost = false;
        result
    }

    /// Run slow external work with the writer lock let go, and take the
    /// lock again before returning if it was held. The work gets only
    /// the repository: `self` is borrowed by this call, so the compiler
    /// keeps the closure from reaching the runner's saves. It must touch
    /// no record either way, and the caller reads what it needs again
    /// once this returns. Paths are computed before the call. A lock
    /// that cannot be taken back fails the rest of the transaction:
    /// a later save would otherwise take the lock for itself and write
    /// over whatever landed in the gap.
    fn unlocked<T>(&mut self, slow: impl FnOnce(&mut dyn Repo) -> T) -> Result<T> {
        let was_held = self.held.take().is_some();
        let out = slow(&mut *self.git);
        if was_held {
            match self.data.lock() {
                Ok(lock) => self.held = Some(lock),
                Err(e) => {
                    self.lock_lost = true;
                    return Err(e);
                }
            }
        }
        Ok(out)
    }

    fn write_record(&self, write: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.lock_lost {
            bail!("the writer lock was lost mid-transaction; nothing more is written");
        }
        if self.held.is_some() {
            write()
        } else {
            self.data.with_lock(write)
        }
    }
}

/// What `dispatch decide` writes as the answerer.
pub const BY_HAND: &str = "you";
/// Who answered a decision Dispatch resolved from a provider.
pub const BY_DISPATCH: &str = "dispatch";
/// Who answered the `rerun` a resume authorised for an attempt its park
/// cancelled mid-run.
pub const BY_RESUME: &str = "resume";
/// Who answered, parked, resumed, closed or took when the command came
/// from a project's supervisor session.
pub const BY_SUPERVISOR: &str = "supervisor";
/// The prefix of who acted when an orchestrating agent did, through
/// Switchboard's remote port: `mcp:<device name>`.
pub const BY_AGENT_PREFIX: &str = "mcp:";

/// Whether `by` answers only what the project's `[supervisor]` table's
/// `decides` lists: a supervisor session, or an orchestrating agent,
/// which gets no wider a grant than the supervisor it talks to.
#[must_use]
pub fn bound_by_table(by: &str) -> bool {
    by == BY_SUPERVISOR || by.starts_with(BY_AGENT_PREFIX)
}

/// The largest note `dispatch decide --file` reads, in bytes.
pub const NOTE_FILE_MAX: u64 = 64 * 1024;

/// Every decision Dispatch asks of its own accord, by name, beside the
/// ones a pipeline's gates name. A template may name any of these and a
/// supervisor's `decides` may list all but `stuck`, whose answer is the
/// owner's; a test holds the list to the ask sites.
pub const DECISIONS: &[&str] = &[
    "finalize",
    "paused",
    "rerun",
    "pr",
    "branch",
    "lanes",
    REFRESH,
    "review-cap",
    "review-code",
    "message",
    RESOLUTION,
    "lost-send",
    STUCK,
    SERVICE,
    RELAUNCH,
    crate::base::BASE,
];

/// The decision a `pr-merged` gate asks when it names none.
pub const DEFAULT_MERGE: &str = "merge";

/// What a decision asks, before it is a record.
pub struct Ask<'a> {
    pub stage: &'a str,
    pub name: &'a str,
    pub kind: DecisionKind,
    pub question: String,
    pub options: &'a [&'a str],
    pub recommendation: Option<String>,
    pub attempt: Option<(String, u32)>,
}

/// An answered decision not yet acted on: its index, name, answer and
/// attempt.
type Answered = (usize, String, String, Option<(String, u32)>);

/// A lane the cut has yet to record: its index in the pipeline's lanes,
/// its pull request for a ticket from pull requests, and its branch.
struct LaneCut {
    index: usize,
    pr: Option<PullRequestSource>,
    branch: String,
}

/// What `to_cut` finds.
struct ToCut {
    /// The ticket's tree, cut or not.
    tree: PathBuf,
    lanes: Vec<LaneCut>,
    /// The contexts still to make.
    todo: Vec<Uncut>,
}

/// A context the cut has yet to make: the ticket's tree or a lane with
/// a repository of its own, with everything its clone and worktree
/// need.
struct Uncut {
    what: String,
    url: String,
    clone: PathBuf,
    remote: String,
    dir: PathBuf,
    branch: String,
    start: String,
    pr: Option<PullRequestSource>,
    extra: Option<(String, String)>,
    /// `start` is a commit the lane is pinned to, not a remote's branch:
    /// read in the clone after the fetch, and the ticket parked naming it
    /// when the clone does not have it.
    commit_pin: bool,
    /// The branch or pull request `take --base` named, checked after the
    /// fetch: the ticket parks when the clone does not have it.
    base: Option<crate::ticket::TicketBase>,
}

/// What the cut does with a branch an earlier ticket left with commits,
/// as the `branch` decision answered: check it out as it is, or rename
/// it to the name given and cut a new one.
#[derive(Debug, Clone)]
enum Existing {
    Reuse,
    Fresh(String),
}

impl Runner {
    // --- records

    pub fn load_ticket(&self, id: &str) -> Result<Ticket> {
        read_ticket(&self.data.ticket_file(id))
    }

    pub fn save_ticket(&self, t: &mut Ticket, now_ms: u64) -> Result<()> {
        self.write_record(|| write_ticket_stamped(&self.data, t, now_ms))
    }

    pub fn load_project(&self, name: &str) -> Result<ProjectState> {
        let path = self.data.project_file(name);
        if crate::store::record_exists(&path) {
            read_project(&path)
        } else {
            Ok(ProjectState {
                name: name.to_owned(),
                ..ProjectState::default()
            })
        }
    }

    pub fn save_project(&self, ps: &ProjectState) -> Result<()> {
        let path = self.data.project_file(&ps.name);
        self.write_record(|| write_project(&path, ps))
    }

    /// Reorder a project's queue from the terminal: every id named comes
    /// first in that order, the rest keep theirs. One transaction.
    pub fn reorder_queue(&mut self, project: &str, order: &[&str]) -> Result<ProjectState> {
        self.transaction(|r| {
            let mut ps = r.load_project(project)?;
            let mut next: Vec<String> = Vec::new();
            for id in order {
                if !ps.queue.iter().any(|q| q == id) {
                    bail!("{id} is not in {project}'s queue");
                }
                next.push((*id).to_owned());
            }
            for id in &ps.queue {
                if !next.contains(id) {
                    next.push(id.clone());
                }
            }
            ps.queue = next;
            r.save_project(&ps)?;
            Ok(ps)
        })
    }

    /// The pipeline a ticket runs under: its own copy.
    pub fn pipeline_of(&self, t: &Ticket) -> Result<Pipeline> {
        Pipeline::of_ticket(t)
    }

    /// The rates a ticket's tokens are priced at: the defaults under
    /// the project's live `[policy] rates`, which are a price list and
    /// not part of what the ticket was promised, read as `slots` is. The
    /// ticket's own copy stands in when the live file is unreadable,
    /// then the defaults alone.
    #[must_use]
    pub fn rates_for(&self, t: &Ticket) -> BTreeMap<String, Rate> {
        let project = std::fs::read_to_string(self.data.pipeline(&t.project))
            .ok()
            .and_then(|text| Pipeline::parse(&text).ok())
            .or_else(|| self.pipeline_of(t).ok())
            .map(|p| p.policy.rates)
            .unwrap_or_default();
        rates_with(&project)
    }

    /// Every ticket on disk.
    pub fn tickets(&self) -> Result<Vec<Ticket>> {
        self.data
            .ticket_files()?
            .iter()
            .map(|p| read_ticket(p))
            .collect()
    }

    // --- take

    /// Make the ticket: its record, its copy of the pipeline, its place
    /// at the end of the queue. Nothing is asked of Switchboard yet.
    pub fn take(
        &mut self,
        project: &str,
        pipeline_text: &str,
        source: SourceSnapshot,
        now_ms: u64,
    ) -> Result<Ticket> {
        self.take_on(project, pipeline_text, source, BTreeMap::new(), now_ms)
    }

    /// `take`, with the bases `take --base` named, by key (see
    /// `crate::base::parse`): each context is cut there, not at the
    /// pipeline's base. A ticket from pull requests takes none.
    pub fn take_on(
        &mut self,
        project: &str,
        pipeline_text: &str,
        mut source: SourceSnapshot,
        bases: BTreeMap<String, crate::ticket::TicketBase>,
        now_ms: u64,
    ) -> Result<Ticket> {
        if !bases.is_empty() && source.is_pull_request() {
            bail!(
                "--base is not taken with `take ... pr`: a pull request's lanes are its branches"
            );
        }
        source.taken_by.clone_from(&self.actor);
        let pipeline = Pipeline::parse(pipeline_text)?;
        pipeline.validate_for_take()?;
        if pipeline.project.name != project {
            bail!(
                "the pipeline file names project {:?}, not {project:?}",
                pipeline.project.name
            );
        }
        self.transaction(|r| {
            r.take_locked(project, &pipeline, pipeline_text, source, bases, now_ms)
        })
    }

    fn take_locked(
        &mut self,
        project: &str,
        pipeline: &Pipeline,
        pipeline_text: &str,
        mut source: SourceSnapshot,
        bases: BTreeMap<String, crate::ticket::TicketBase>,
        now_ms: u64,
    ) -> Result<Ticket> {
        // A manual ticket taken without a key is known by its own id,
        // drawn first so the id printed is the one its branch names.
        let id = Ticket::new_id();
        if source.is_manual() && source.key.is_none() {
            source.identity.clone_from(&id);
        }
        // Once per project, not per data directory: another project on
        // the same repository (a trial of the pipeline at another model,
        // say) may hold the same issue at the same time.
        for existing in self.tickets()? {
            if existing.project == project
                && same_ticket(&existing.source, &source)
                && !matches!(existing.state, TicketState::Closed { .. })
            {
                bail!(
                    "{} is already ticket {} ({})",
                    source.identity,
                    existing.id,
                    existing.state.label()
                );
            }
        }
        // The tree's path reaches the repository's own tooling; one it
        // may not survive is refused before anything is made.
        if pipeline.cuts_worktrees()
            && let Some(why) = shell_unsafe(&self.worktree_root(pipeline))
        {
            bail!("worktrees: {why}; set another with `dispatch worktrees <path>`");
        }
        // Every name the cut will record, rendered now: a template that
        // cannot name this ticket's branch refuses the take, not a cut
        // later. A ticket from pull requests keeps theirs.
        if pipeline.cuts_worktrees() && source.pull_requests.is_empty() {
            crate::branch::names(pipeline, &source)?;
        }
        let dir = self.data.ticket_dir(&id);
        std::fs::create_dir_all(&dir)?;
        let pipeline_file = dir.join("pipeline.toml");
        crate::store::atomic_write(&pipeline_file, pipeline_text.as_bytes())?;
        let mut ticket = Ticket {
            version: crate::store::RECORD_VERSION,
            id: id.clone(),
            project: project.to_owned(),
            source,
            pipeline_fingerprint: Pipeline::fingerprint(pipeline_text),
            pipeline_file,
            lanes: Vec::new(),
            tree: None,
            stage: 0,
            attempts: Vec::new(),
            decisions: Vec::new(),
            ledger: Vec::new(),
            processes: Vec::new(),
            root_project: None,
            rework: BTreeMap::new(),
            refreshed_stage: None,
            pr_sync_due: false,
            tree_refreshed: None,
            state: TicketState::Active,
            state_by: None,
            close: CloseProgress::default(),
            restarts: Vec::new(),
            restart: None,
            park_command: None,
            park_held: false,
            entered: Vec::new(),
            holds: Vec::new(),
            services: Vec::new(),
            transcripts: BTreeMap::new(),
            bases,
            slot_given_up: false,
            slot_wait: None,
            created_ms: now_ms,
            updated_ms: now_ms,
        };
        self.save_ticket(&mut ticket, now_ms)?;
        let mut ps = self.load_project(project)?;
        ps.queue.push(id);
        // The supervisor follows it from here, seated or not: the cursor
        // holds the backlog for the next one.
        self.follow_locked(&ticket, &mut ps, now_ms)?;
        self.save_project(&ps)?;
        Ok(ticket)
    }

    /// Where a pipeline's tickets' trees go: its own `worktrees`, else
    /// the data directory's setting or default.
    #[must_use]
    pub(crate) fn worktree_root(&self, p: &Pipeline) -> PathBuf {
        p.project
            .worktrees
            .clone()
            .unwrap_or_else(|| self.data.worktrees_dir())
    }

    /// The project's base tree: where its record says, else beside the
    /// tickets' trees as `base-<project>`. The recorded path wins, so a
    /// deploy running there keeps its cwd when the root moves and every
    /// pipeline of the project shares one tree.
    pub(crate) fn base_tree(&self, ps: &ProjectState, p: &Pipeline) -> PathBuf {
        ps.base_tree
            .clone()
            .unwrap_or_else(|| base_tree_under(&self.worktree_root(p), &p.project.name))
    }

    /// The other ticket of `project` whose deploy of a lane's base is
    /// running in the project's base tree, if any. An attempt counts
    /// only when its stage, in that ticket's own pipeline, falls back
    /// to the lane its context names, so a lane that is merely called
    /// `<lane>@base` in another pipeline is not taken for one.
    fn base_deploy_running(&self, project: &str, except: Option<&str>) -> Result<Option<String>> {
        for o in self.tickets()? {
            if o.project != project || except == Some(o.id.as_str()) {
                continue;
            }
            if !o.attempts.iter().any(|a| a.is_open() && a.gate.is_some()) {
                continue;
            }
            // A pipeline that cannot be read cannot rule its deploys
            // out, and moving the tree under one would break it.
            let Ok(op) = self.pipeline_of(&o) else {
                return Ok(Some(o.id));
            };
            let base = o.attempts.iter().any(|a| {
                a.is_open()
                    && a.gate.is_some()
                    && op
                        .stages
                        .iter()
                        .filter(|s| s.name == a.stage)
                        .filter_map(Stage::fallback_lane)
                        .any(|l| a.context == base_context(l))
            });
            if base {
                return Ok(Some(o.id));
            }
        }
        Ok(None)
    }

    /// Set where tickets' trees go (`path`; `None` leaves it), and with
    /// `migrate` move every ticket's tree that is not under the root
    /// there: git moves the ticket's tree, each lane clone is re-pointed
    /// at its tree inside it, the records and the Switchboard projects
    /// follow. A ticket with something running, or whose pipeline names
    /// its own `worktrees`, is left where it is.
    pub fn set_worktrees(
        &mut self,
        path: Option<PathBuf>,
        migrate: bool,
        now_ms: u64,
    ) -> Result<wire_dispatch::WorktreesView> {
        if let Some(path) = path {
            let path = expand_home(&path);
            if let Some(why) = shell_unsafe(&path) {
                bail!("{why}");
            }
            if !path.is_absolute() {
                bail!("{} is not an absolute path", path.display());
            }
            self.data.write_settings(&Settings {
                worktrees: Some(path),
            })?;
        }
        let root = self.data.worktrees_dir();
        let mut view = wire_dispatch::WorktreesView {
            root: root.clone(),
            ..Default::default()
        };
        if !migrate {
            return Ok(view);
        }
        self.transaction(|r| {
            for mut t in r.tickets()? {
                let Some(tree) = t.tree.clone() else {
                    continue;
                };
                if matches!(
                    t.state,
                    TicketState::Closing { .. } | TicketState::Closed { .. }
                ) || tree.parent() == Some(&*root)
                {
                    continue;
                }
                let p = match r.pipeline_of(&t) {
                    Ok(p) => p,
                    Err(e) => {
                        view.skipped.push((t.id.clone(), format!("pipeline: {e}")));
                        continue;
                    }
                };
                if p.project.worktrees.is_some() {
                    continue;
                }
                // A park command has no attempt, and would have the tree
                // moved under it.
                if t.attempts.iter().any(Attempt::is_open)
                    || t.park_command
                        .as_ref()
                        .is_some_and(|c| c.ended_ms.is_none())
                {
                    view.skipped
                        .push((t.id.clone(), "something is running in it".into()));
                    continue;
                }
                let mut ps = r.load_project(&t.project)?;
                match r.move_tree(&mut t, &mut ps, &p, &root, now_ms) {
                    Ok(()) => view.moved.push(t.id.clone()),
                    Err(e) => view.skipped.push((t.id.clone(), format!("{e:#}"))),
                }
                r.save_project(&ps)?;
            }
            for project in r.projects()? {
                r.migrate_base_tree(&project, &root, &mut view)?;
            }
            Ok(())
        })?;
        Ok(view)
    }

    /// A project's base tree moved under `root` as a ticket's tree is,
    /// listed in `view` under the project's name. Left where it is while
    /// a deploy runs in it, or when the project's pipeline names its own
    /// `worktrees`.
    fn migrate_base_tree(
        &mut self,
        project: &str,
        root: &Path,
        view: &mut wire_dispatch::WorktreesView,
    ) -> Result<()> {
        let mut ps = self.load_project(project)?;
        let Some(from) = ps.base_tree.clone() else {
            return Ok(());
        };
        let to = base_tree_under(root, project);
        if from == to {
            return Ok(());
        }
        let skip = |view: &mut wire_dispatch::WorktreesView, why: String| {
            view.skipped.push((project.to_owned(), why));
        };
        let p = match crate::supervisor::live_pipeline(&self.data, project) {
            Ok(p) => p,
            Err(e) => {
                skip(view, format!("base tree: pipeline: {e:#}"));
                return Ok(());
            }
        };
        if p.project.worktrees.is_some() {
            skip(
                view,
                "base tree: the pipeline names its own worktrees".into(),
            );
            return Ok(());
        }
        if self.base_deploy_running(project, None)?.is_some() {
            skip(view, "base tree: a deploy is running in it".into());
            return Ok(());
        }
        let clone = self.data.repo_dir(project);
        let lanes: Vec<&Lane> = p.lanes.iter().filter(|l| l.repo.is_some()).collect();
        if from.exists() {
            if let Err(e) = self.git.worktree_move(&clone, &from, &to) {
                skip(view, format!("base tree: {e:#}"));
                return Ok(());
            }
            // The tree is at `to` from here on, so the record follows it
            // even when a lane clone is not re-pointed; a record left at
            // `from` would have the next deploy build a second tree.
            for lane in &lanes {
                let dir = to.join(&lane.path);
                if dir.is_dir() {
                    let lane_clone = self.data.lane_repo_dir(project, &lane.name);
                    if let Err(e) = self.git.worktree_repair(&lane_clone, &dir) {
                        skip(view, format!("base tree: lane {}: {e:#}", lane.name));
                    }
                }
            }
        } else {
            // Deleted by hand: the clones' entries for it name nothing.
            let mut gone = vec![(clone, from.clone())];
            for lane in &lanes {
                let lane_clone = self.data.lane_repo_dir(project, &lane.name);
                gone.push((lane_clone, from.join(&lane.path)));
            }
            for (repo, dir) in gone {
                if let Err(e) = self.git.worktree_remove(&repo, &dir) {
                    skip(view, format!("base tree: {e:#}"));
                }
            }
        }
        ps.base_tree = Some(to.clone());
        self.save_project(&ps)?;
        log::info!("project {project}: base tree moved to {}", to.display());
        view.moved.push(project.to_owned());
        Ok(())
    }

    fn move_tree(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        root: &Path,
        now_ms: u64,
    ) -> Result<()> {
        let from = t.tree.clone().expect("checked by the caller");
        let to = root.join(&t.id);
        let clone = self.data.repo_dir(&p.project.name);
        self.git.worktree_move(&clone, &from, &to)?;
        t.tree = Some(to.clone());
        for lane in &mut t.lanes {
            let Ok(rest) = lane.worktree.strip_prefix(&from) else {
                continue;
            };
            lane.worktree = to.join(rest);
            let has_repo = p.lane(&lane.name).is_some_and(|l| l.repo.is_some());
            if has_repo {
                let lane_clone = self.data.lane_repo_dir(&p.project.name, &lane.name);
                self.git.worktree_repair(&lane_clone, &lane.worktree)?;
            }
        }
        self.save_ticket(t, now_ms)?;
        log::info!("ticket {} tree moved to {}", t.id, to.display());
        // The Switchboard projects point at the trees.
        let mut roots: Vec<(String, PathBuf)> = Vec::new();
        if let Some(project) = &t.root_project
            && let Some(tree) = &t.tree
        {
            roots.push((project.clone(), tree.clone()));
        }
        for lane in &t.lanes {
            if let Some(project) = &lane.project
                && !roots.iter().any(|(p, _)| p == project)
            {
                roots.push((project.clone(), lane.worktree.clone()));
            }
        }
        for (project, root) in roots {
            self.send(
                t,
                ps,
                None,
                "root",
                Body::ProjectRoot { project, root },
                now_ms,
            )?;
        }
        Ok(())
    }

    // --- the ledger

    /// One command to Switchboard, written down before and after. The
    /// reply's records are applied to the ticket by `intent`.
    pub(crate) fn send(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        attempt: Option<(String, u32)>,
        intent: &str,
        body: Body,
        now_ms: u64,
    ) -> Result<Reply> {
        let op = format!(
            "{}-{}",
            t.id,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        t.ledger
            .push(Operation::new(op.clone(), &body, attempt, intent, now_ms));
        self.save_ticket(t, now_ms)?;
        let result = self.call(Some(&t.id), &Request::new(op.clone(), body));
        let entry = t
            .ledger
            .iter_mut()
            .rev()
            .find(|o| o.op == op)
            .expect("just pushed");
        match &result {
            Ok(reply) => entry.reply = Some(reply.clone()),
            Err(e) => entry.error = Some(e.to_string()),
        }
        // The outcome is written down either way: a recorded failure is
        // what recovery reads on the next start.
        if let Ok(reply) = &result {
            apply_reply(t, ps, intent, reply);
        }
        self.save_ticket(t, now_ms)?;
        result
            .map_err(SocketDown::from)
            .with_context(|| format!("{intent}: the control socket failed"))
    }

    /// One request for the queue's working set, written to the
    /// project's `view_op` before it is sent and its reply after. It is
    /// the project's, so it is counted on no ticket's health, even when
    /// a ticket's close or step is the one that asked.
    pub(crate) fn send_view(
        &mut self,
        ps: &mut ProjectState,
        intent: &str,
        body: Body,
        now_ms: u64,
    ) -> Result<Reply> {
        let op = format!(
            "view-{}-{}",
            ps.name,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        ps.view_op = Some(Operation::new(op.clone(), &body, None, intent, now_ms));
        self.save_project(ps)?;
        let result = self.uncharged(|r| r.call(None, &Request::new(op, body)));
        if let Some(entry) = ps.view_op.as_mut() {
            match &result {
                Ok(reply) => entry.reply = Some(reply.clone()),
                Err(e) => entry.error = Some(e.to_string()),
            }
        }
        // The outcome is written down either way: a recorded failure is
        // what makes the next `sync_queue` redraw after a lost `set.sync`.
        if let Ok(reply) = &result {
            crate::view::apply_view_reply(ps, intent, reply);
        }
        self.save_project(ps)?;
        result
            .map_err(SocketDown::from)
            .with_context(|| format!("{intent}: the control socket failed"))
    }

    /// `f` with no ticket current. `call` charges every request to the
    /// ticket `health.current` names, which a step or a close sets for
    /// its whole run, so a request of the project's own is made with it
    /// taken out and put back after.
    pub(crate) fn uncharged<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let current = self.health.borrow_mut().current.take();
        let result = f(self);
        self.health.borrow_mut().current = current;
        result
    }

    /// A query: never in the ledger, since it changes nothing.
    pub(crate) fn ask(&mut self, body: Body) -> Result<Reply> {
        self.call(
            None,
            &Request::new(format!("q-{}", uuid::Uuid::new_v4().simple()), body),
        )
        .map_err(SocketDown::from)
        .context("the control socket failed")
    }

    /// One request to Switchboard, timed and counted in `health` for
    /// `ticket`, or the ticket being stepped when `None`. Every call to
    /// the port goes through here rather than through a wrapper of the
    /// port, which a test that swaps `port` would bypass.
    pub(crate) fn call(
        &mut self,
        ticket: Option<&str>,
        request: &Request,
    ) -> std::io::Result<Reply> {
        let started = std::time::Instant::now();
        let result = match with_proof(request, self.credentials.as_ref()) {
            Some(proven) => self.port.call(&proven),
            None => self.port.call(request),
        };
        self.health.borrow_mut().port_call(ticket, started, &result);
        result
    }

    // --- one step

    /// A request whose reply never came (the socket failed, or a
    /// restart) is resolved before anything else is asked. Recovery
    /// sends only queries and idempotent requests, so it launches
    /// nothing.
    fn recover_unanswered(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        now_ms: u64,
    ) -> Result<()> {
        let pending = t.unsettled();
        let recovered = !pending.is_empty();
        for i in pending {
            self.recover_one(t, ps, i, now_ms)?;
        }
        // A pass that changes nothing else must still keep the reply.
        if recovered {
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// Advance one ticket as far as this poll allows.
    pub fn step(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        now_ms: u64,
    ) -> Result<()> {
        if !t.active() {
            return Ok(());
        }
        // A file put into an open gate's directory by hand moves nothing
        // else on the record, and every reader waits for the record.
        if relist_open_gates(t, p) {
            self.save_ticket(t, now_ms)?;
        }
        self.recover_unanswered(t, ps, now_ms)?;
        self.fail_stranded(t, ps, now_ms)?;
        let had_slot = ticket_costs_slot(t, Some(p));
        self.act_on_answers(t, ps, p, now_ms)?;
        if !t.active() {
            return Ok(());
        }
        // A ticket free to be stepped without a slot (a gate's question)
        // may have been sent back to a stage that needs one. One that had
        // a slot when the pass began keeps it through its answers.
        if !had_slot && needs_slot(t, p) {
            if self.waits_for_slot(t, p) {
                self.slot.start = true;
                return self.let_go_queued(t, ps, p, now_ms);
            }
            if t.slot_given_up && !outside_limit(t, p) && !self.stranded(t, p)? {
                t.slot_given_up = false;
                self.save_ticket(t, now_ms)?;
            }
        }
        // A `waiting off` lost on the socket, or held back behind an
        // older request never answered, is sent again until it lands.
        if t.pending_decisions().is_empty() && marks_unsettled(t) {
            self.unmark(t, ps, now_ms)?;
        }
        // The ticket's trees come before any stage: a worktree of
        // Dispatch's clone on the ticket's branch, cut from what the
        // remote has now, and every lane inside it. The user's checkout
        // is never involved.
        if trees_uncut(t, p) {
            self.cut_trees(t, ps, p, now_ms)?;
            // A cut held by a question leaves the ticket active with its
            // trees not all there; no stage runs until they are.
            if !t.active() || trees_uncut(t, p) {
                return Ok(());
            }
        }
        // The first stage's entry: the trees as cut, before anything ran.
        if t.stage == 0 && t.entered.is_empty() && t.attempts.is_empty() && t.tree.is_some() {
            self.record_entry(t, now_ms);
            self.save_ticket(t, now_ms)?;
        }
        // Services the ticket has left behind are stopped and the holds
        // its stage no longer needs dropped before anything else, so
        // neither a wait for a hold, a refresh question nor the
        // pipeline's end keeps a resource held.
        if self.release_left(t, ps, p, now_ms)? || !t.active() {
            return Ok(());
        }
        let Some(stage) = p.stages.get(t.stage).cloned() else {
            return self.begin_close(t, ps, wire_dispatch::DONE_REASON, now_ms);
        };
        // A stage for lanes the ticket did not choose has nothing to run
        // in: it advances with no attempt, no hold and no question.
        if Self::skipped(t, &stage) {
            log::info!(
                "ticket {} {}: none of its lanes is chosen; skipped",
                t.id,
                stage.name
            );
            return self.advance(t, now_ms);
        }
        // The hold comes before the lanes are brought up, so a ticket
        // waiting for a resource starts nothing (no rebase, no rebaser,
        // no refresh question) and its branch is brought up to its base
        // when its work actually starts. Holding the resource while a
        // rebaser runs costs no more than the stage's own work would.
        if self.take_holds(t, ps, p, &stage, now_ms)? || !t.active() {
            return Ok(());
        }
        if self.refresh_lanes(t, ps, p, &stage, now_ms)? || !t.active() {
            return Ok(());
        }
        self.sync_pull_requests(t, ps, p, &stage, now_ms)?;
        if !t.active() {
            return Ok(());
        }
        if self.resolution_passes(t, ps, p, now_ms)? || !t.active() {
            return Ok(());
        }
        // Agent, workflow and review stages are held per context
        // (`held_in`); attempts still running are watched either way.
        match stage.kind() {
            StageKind::GateOnly => {
                // A gate-only stage's questions are about the whole
                // stage, so any pending one for it holds it.
                let held = t
                    .decisions
                    .iter()
                    .any(|d| d.pending() && d.stage == stage.name);
                // The merge decision is pending by design while the
                // provider is watched, so that gate polls through it.
                let watches = matches!(
                    &stage.gate,
                    Some(Gate::External { check, .. }) if check == "pr-merged"
                );
                if !held || watches {
                    self.gate_only(t, ps, p, &stage, now_ms)?;
                }
            }
            StageKind::Agent => self.agent_stage(t, ps, p, &stage, now_ms)?,
            StageKind::Workflow => self.workflow_stage(t, ps, p, &stage, now_ms)?,
            StageKind::Review => self.review_stage(t, ps, p, &stage, now_ms)?,
        }
        Ok(())
    }

    /// Each lane's branch brought up to its base once per stage entry,
    /// so a plan that sat is not implemented, reviewed or readied on
    /// stale code. A branch with no commits of its own just moves; one
    /// with commits is rebased, and when that conflicts the policy's
    /// `rebaser` continues the lane's last agent to resolve it, up to
    /// `max_rebases`, then the user is asked. True while the stage must
    /// wait: a rebaser at work, or a question open. Pull-request tickets
    /// are someone else's branch and are left alone, as is a stage that
    /// launches nothing (`lanes`, a human look, the merge watch).
    fn refresh_lanes(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<bool> {
        if !p.policy.refresh || !p.cuts_worktrees() || !t.source.pull_requests.is_empty() {
            return Ok(false);
        }
        let open = t
            .attempts
            .iter()
            .filter(|a| a.stage == REFRESH && a.is_open())
            .max_by_key(|a| a.n)
            .cloned();
        if let Some(a) = open {
            let lane = t.lanes.iter().find(|l| l.name == a.context).cloned();
            let Some(lane) = lane else {
                return Ok(true);
            };
            let shape = Self::refresh_stage(p, stage);
            let trust = p.policy.trust_folders;
            self.poll_agent(
                t,
                ps,
                p,
                &a,
                &shape,
                &lane.worktree,
                Some(&lane.name),
                trust,
                now_ms,
            )?;
            let still_open = t
                .attempts
                .iter()
                .any(|x| x.stage == REFRESH && x.n == a.n && x.is_open());
            if !still_open {
                // Whatever the rebaser did is read on the next pass.
                t.refreshed_stage = None;
                self.save_ticket(t, now_ms)?;
            }
            return Ok(true);
        }
        if t.decisions
            .iter()
            .any(|d| d.pending() && (d.name == REFRESH || d.name == crate::base::BASE))
        {
            return Ok(true);
        }
        if t.refreshed_stage == Some(t.stage) {
            if drop_stale_conflicts(t) {
                self.save_ticket(t, now_ms)?;
            }
            return Ok(false);
        }
        // A rerun question about a rebaser carries the pseudo-stage. It
        // holds only a stage not yet refreshed: a rebaser stopping
        // clears the mark, so one asked in this stage always lands here,
        // while one an older runner left pending past a refreshed stage
        // is about a superseded attempt and must not freeze it.
        if t.decisions
            .iter()
            .any(|d| d.pending() && d.stage == REFRESH)
        {
            return Ok(true);
        }
        // A lane whose rebaser was held back for want of a slot is read
        // again once there is one, not fetched and rebased every pass.
        if t.slot_wait == Some(SlotWait::Start) && self.waits_for_slot(t, p) {
            self.slot.start = true;
            return Ok(true);
        }
        // The tree is brought up before the lane skip rule: that rule keeps
        // deployed lane code still, and the services serve the lanes'
        // worktrees, not the tree.
        if stage.kind() != StageKind::GateOnly {
            self.refresh_tree(t, p, now_ms)?;
        }
        // The stage that opens a `needs` run (an implementer that may
        // deploy its lane) is brought up like any stage that launches
        // something, once its hold is taken.
        if !refresh_runs_at(p, t.stage) {
            t.refreshed_stage = Some(t.stage);
            drop_stale_conflicts(t);
            self.save_ticket(t, now_ms)?;
            return Ok(false);
        }
        let mut waits = false;
        for i in 0..t.lanes.len() {
            // A lane whose pull request merged is done: its branch may
            // be gone, and a rebase onto a base holding it conflicts.
            let done = merged_in(t, p, &t.lanes[i].name);
            if t.lanes[i].chosen && !done && self.refresh_lane(t, ps, p, stage, i, now_ms)? {
                waits = true;
            }
        }
        if !waits {
            drop_stale_conflicts(t);
            // A stage held on a lane is not refreshed yet: whatever
            // releases the hold (an answer, a rebaser stopping, a park
            // and resume that withdrew the question) must find the lanes
            // still to be read.
            t.refreshed_stage = Some(t.stage);
        }
        self.save_ticket(t, now_ms)?;
        Ok(waits)
    }

    /// The review of each chosen lane's conflict resolution, when its
    /// last bring-up resolved a conflict after the pipeline's last code
    /// review stage, whether or not that bring-up pushed: one reviewer
    /// reads only what the resolution changed, before the stage's own
    /// work (at `ready`, before the checks are read). A pass that
    /// completes on a fix pushes it to the lane's open PR. True while
    /// one is open, failed or asked about, which holds the stage.
    fn resolution_passes(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        now_ms: u64,
    ) -> Result<bool> {
        if !t.source.pull_requests.is_empty() {
            return Ok(false);
        }
        let Some(shape) = resolution_stage(p) else {
            return Ok(false);
        };
        let mut holds = false;
        for i in 0..t.lanes.len() {
            let lane = t.lanes[i].clone();
            let Some(moved) = resolution_due(p, &lane) else {
                continue;
            };
            let last = resolution_of(t, &lane.name, moved).cloned();
            let (ctx, cwd) = (lane.name.as_str(), lane.worktree.as_path());
            match last {
                Some(a) if a.state == AttemptState::Complete => continue,
                Some(a) if a.is_open() => {
                    self.poll_review(t, ps, p, &shape, &a, cwd, Some(ctx), now_ms)?;
                    // Pushed on the transition only, so a refused push is
                    // not retried every tick while the stage waits.
                    if resolution_of(t, &lane.name, moved)
                        .is_some_and(|x| x.n == a.n && x.state == AttemptState::Complete)
                    {
                        self.push_resolution_fix(t, p, i, now_ms)?;
                    }
                }
                Some(a) => {
                    if !held_in(t, RESOLUTION, ctx) && may_rerun(t, &a) {
                        self.start_resolution(t, ps, p, &shape, &lane, now_ms)?;
                    } else if asks_again(t, &a, false) {
                        self.ask_rerun(t, ps, &a, now_ms)?;
                    }
                }
                None => {
                    if !held_in(t, RESOLUTION, ctx) {
                        self.start_resolution(t, ps, p, &shape, &lane, now_ms)?;
                    }
                }
            }
            holds = true;
            if !t.active() {
                break;
            }
        }
        Ok(holds)
    }

    /// `lane`'s resolution review started, unless the ticket must wait
    /// for a slot: a gate-only stage is stepped without one.
    fn start_resolution(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        shape: &Stage,
        lane: &LaneRecord,
        now_ms: u64,
    ) -> Result<()> {
        if self.waits_for_slot(t, p) {
            self.slot.start = true;
            return Ok(());
        }
        let ctx = lane.name.as_str();
        self.start_review(t, ps, p, shape, ctx, &lane.worktree, Some(ctx), now_ms)
    }

    /// A lane's branch the refresh rewrote, pushed when the lane has an
    /// open pull request, with a lease on the head the lane's records
    /// last saw, so a stage that reads the PR does not find it at the old
    /// head and ask for the one push there is. A lane without a PR pushes
    /// nothing. A refused or failed push, or a provider that cannot be
    /// read, is logged, not an error: the `pr` question about the head is
    /// the fallback. Returns the head the remote now holds when the push
    /// went through or found it there already.
    fn push_refreshed(
        &mut self,
        t: &Ticket,
        p: &Pipeline,
        i: usize,
        remote: &str,
    ) -> Result<Option<String>> {
        let Some(seen) = pr_head_seen(t, &t.lanes[i]) else {
            return Ok(None);
        };
        self.push_lane(t, p, i, remote, &seen)
    }

    /// The push behind `push_refreshed` and `push_resolution_fix`: lane
    /// `i`'s head pushed to its open PR's branch with a lease on `seen`,
    /// the head the remote is believed to hold. Same contract as
    /// `push_refreshed`: anything short of a push is logged and `None`.
    fn push_lane(
        &mut self,
        t: &Ticket,
        p: &Pipeline,
        i: usize,
        remote: &str,
        seen: &str,
    ) -> Result<Option<String>> {
        let lane = &t.lanes[i];
        let (id, name, branch) = (&t.id, &lane.name, &lane.branch);
        // The PR is looked up the way the pipeline's PR stage will look
        // it up, through that stage's provider.
        let Some((stage, provider)) = pr_stage(p) else {
            return Ok(None);
        };
        let head = self.git.head(&lane.worktree)?;
        if same_commit(&head, seen) {
            return Ok(None);
        }
        let origin = self.git.remote_url(&lane.worktree)?;
        let target = match pr_target(t, p, stage, Some(name), provider, origin) {
            Ok(target) => target,
            Err(why) => {
                log::info!("ticket {id} lane {name}: {why}; {branch} not pushed");
                return Ok(None);
            }
        };
        match self.find_pr(&target) {
            Ok(Some(pr)) if pr.state == "open" => {}
            Ok(_) => {
                log::info!(
                    "ticket {id} lane {name}: no open pull request for {branch}; nothing pushed"
                );
                return Ok(None);
            }
            Err(e) => {
                log::warn!(
                    "ticket {id} lane {name}: the pull request for {branch} could not be read, so it is not pushed: {e:#}"
                );
                return Ok(None);
            }
        }
        match self
            .git
            .push_with_lease(&lane.worktree, remote, branch, seen)
        {
            Ok(Push::Pushed) => {
                log::info!("ticket {id} lane {name}: pushed {branch} over {seen} (lease)");
                Ok(Some(head))
            }
            Ok(Push::UpToDate) => {
                log::info!(
                    "ticket {id} lane {name}: {remote}'s {branch} already at {head}; nothing pushed"
                );
                Ok(Some(head))
            }
            Ok(Push::Refused) => {
                log::info!(
                    "ticket {id} lane {name}: {remote} moved off {seen}; {branch} not pushed, left to the pr question"
                );
                Ok(None)
            }
            Err(e) => {
                log::warn!("ticket {id} lane {name}: push of {branch} failed: {e:#}");
                Ok(None)
            }
        }
    }

    /// `push_refreshed`, and the head it left on the remote recorded
    /// on the lane as its `pushed`.
    fn record_push(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        i: usize,
        remote: &str,
        now_ms: u64,
    ) -> Result<()> {
        if let Some(head) = self.push_refreshed(t, p, i, remote)? {
            t.lanes[i].pushed = Some(crate::ticket::PushedHead {
                head,
                at_ms: now_ms,
            });
        }
        Ok(())
    }

    /// A completed resolution pass's head pushed to lane `i`'s open PR
    /// and recorded as its `pushed`, with the lease on the head the
    /// bring-up pushed. Not `pr_head_seen`: the pass records the fix head
    /// as its own, which would make the lease the head being pushed. A
    /// lane whose `pushed` predates the bring-up pushed nothing at it,
    /// and that head is not the remote's to lease on, so it is left to
    /// the `pr` question; an accepted pass is at the pushed head already
    /// and pushes nothing.
    fn push_resolution_fix(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        i: usize,
        now_ms: u64,
    ) -> Result<()> {
        let refreshed_at = t.lanes[i].refreshed.as_ref().map_or(0, |r| r.at_ms);
        let Some(seen) = t.lanes[i]
            .pushed
            .as_ref()
            .filter(|x| x.at_ms >= refreshed_at)
            .map(|x| x.head.clone())
        else {
            return Ok(());
        };
        let Some(lane) = p.lane(&t.lanes[i].name) else {
            return Ok(());
        };
        let remote = p.lane_remote(lane).to_owned();
        if let Some(head) = self.push_lane(t, p, i, &remote, &seen)? {
            t.lanes[i].pushed = Some(crate::ticket::PushedHead {
                head,
                at_ms: now_ms,
            });
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// The ticket's tree brought up to the project's base, when none of
    /// its chosen lanes lives on the tree's branch (such a lane's own
    /// refresh moves the tree, and keeps its `base_sha` with it). It
    /// never holds the stage: a tree with changes is left alone, and a
    /// rebase that stops, on a conflict or for another reason, is
    /// aborted and left with a warning, since the rebaser and its
    /// question are about lanes. A git error is
    /// logged rather than returned, so a tree that cannot be fetched
    /// does not stop a stage whose lanes are fine; only the record's
    /// write is returned. A bring-up moves the `base_sha` of every
    /// repo-less lane with the tree, chosen or not, so a lane chosen
    /// later counts from where the tree now sits.
    fn refresh_tree(&mut self, t: &mut Ticket, p: &Pipeline, now_ms: u64) -> Result<()> {
        let Some(tree) = t.tree.clone() else {
            return Ok(());
        };
        if t.close.tree_removed
            || t.lanes.iter().any(|l| {
                l.chosen && !l.removed && p.lane(&l.name).is_some_and(|x| x.repo.is_none())
            })
        {
            return Ok(());
        }
        let up = match self.bring_up_tree(t, p, &tree, now_ms) {
            Ok(Some(up)) => up,
            Ok(None) => return Ok(()),
            Err(e) => {
                log::warn!("ticket {} root: the tree was not brought up: {e:#}", t.id);
                return Ok(());
            }
        };
        for l in &mut t.lanes {
            if !l.removed && p.lane(&l.name).is_some_and(|x| x.repo.is_none()) {
                l.base_sha = Some(up.to.clone());
            }
        }
        if let Some(b) = t.bases.get_mut(crate::base::ROOT) {
            b.leaving = None;
        }
        t.tree_refreshed = Some(up);
        self.save_ticket(t, now_ms)
    }

    /// `refresh_tree`'s git work on `tree`: the bring-up it made, if any.
    fn bring_up_tree(
        &mut self,
        t: &Ticket,
        p: &Pipeline,
        tree: &Path,
        now_ms: u64,
    ) -> Result<Option<Refreshed>> {
        let clone = self.data.repo_dir(&p.project.name);
        let remote = p.project.remote.clone();
        let onto = crate::base::tree_start(t, p);
        let recorded = t
            .bases
            .get(crate::base::ROOT)
            .is_some_and(TicketBase::follows);
        let branch = tree_branch(t, p, None)?;
        if self.git.rebase_in_progress(tree)? {
            log::info!(
                "ticket {} root: the tree is mid-rebase{}; left alone",
                t.id,
                self.at_head(tree)
            );
            return Ok(None);
        }
        self.git.fetch(&clone, &remote)?;
        let onto_sha = self.git.rev_parse(&clone, &onto)?;
        // A detached `HEAD` is not the branch: a rebase there would move
        // the detached commit and record a bring-up of a branch it never
        // touched.
        if self.git.branch_head(tree, &branch)?.is_none() {
            log::info!(
                "ticket {} root: the tree is not on {branch}; left alone",
                t.id
            );
            return Ok(None);
        }
        let behind = self.git.behind(tree, &onto)?;
        // The tree's cut commit lives on its repo-less lanes. On a
        // recorded base the tree asks nothing: it follows a fast-forward
        // or a move already agreed, and is otherwise left with a warning.
        let old = t
            .lanes
            .iter()
            .filter(|l| !l.removed && p.lane(&l.name).is_some_and(|x| x.repo.is_none()))
            .find_map(|l| l.base_sha.clone());
        if recorded {
            if self.up_on(tree, &onto_sha, old.as_deref())? {
                return Ok(None);
            }
            let leaving = t
                .bases
                .get(crate::base::ROOT)
                .and_then(|b| b.leaving.clone());
            if let Some(old) = &old
                && !self.git.is_ancestor(tree, old, &onto_sha)?
                && leaving.as_deref() != Some(old.as_str())
            {
                log::warn!(
                    "ticket {} root: {onto} no longer holds {old}, the commit the tree sits on (a force push?); the tree is left as it is",
                    t.id
                );
                return Ok(None);
            }
        } else if behind == 0 {
            return Ok(None);
        }
        // Lanes nested in the tree are untracked content to it, so the
        // plain `is_clean` would always find changes.
        let lanes: Vec<PathBuf> = t
            .lanes
            .iter()
            .filter(|l| !l.removed)
            .map(|l| l.worktree.clone())
            .collect();
        let changes = crate::git::tree_changes(&*self.git, tree, &lanes)?;
        if !changes.is_empty() {
            let paths: Vec<String> = changes.iter().map(|c| c.display().to_string()).collect();
            log::info!(
                "ticket {} root: {behind} behind {onto} but the tree has changes in {}; left alone",
                t.id,
                paths.join(", ")
            );
            return Ok(None);
        }
        // Read before anything moves.
        let from = self.git.merge_base(tree, "HEAD", &onto).unwrap_or_default();
        let commits = self.git.branch_ahead(&clone, &branch, &onto)? > 0;
        let from_old = old.as_deref().unwrap_or_default();
        let stopped = match self.rebase_lane(tree, &onto, from_old, recorded)? {
            Rebased::Done => None,
            Rebased::Conflict => Some(format!("a rebase onto {onto} conflicts")),
            Rebased::Failed(git) => Some(format!(
                "the tree could not be rebased onto {onto}, and not for a conflict (git: {git})"
            )),
        };
        if let Some(why) = stopped {
            log::warn!(
                "ticket {} root: {why}; the tree is left{}",
                t.id,
                self.at_head(tree)
            );
            return Ok(None);
        }
        let after = self.git.head(tree)?;
        log::info!(
            "ticket {} root: brought up {from} -> {onto_sha} ({behind} behind)",
            t.id
        );
        Ok(Some(Refreshed {
            from,
            to: onto_sha,
            commits,
            notes: None,
            at_ms: now_ms,
            conflict: None,
            after: Some(after),
        }))
    }

    /// One lane's branch against its base; true when the stage must
    /// wait on a rebaser or a question for it.
    // One pass of reads in order, each needing the one before; split, the
    // halves would pass a dozen locals between them.
    #[allow(clippy::too_many_lines)]
    fn refresh_lane(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        i: usize,
        now_ms: u64,
    ) -> Result<bool> {
        let Some(lane) = p.lane(&t.lanes[i].name).cloned() else {
            return Ok(false);
        };
        let (clone, remote, mut onto) = self.ticket_base_ref(t, p, &lane);
        let worktree = t.lanes[i].worktree.clone();
        // Mid-rebase, `HEAD` is not the branch, so nothing read from it
        // is the branch's, and the stage must not run in a tree someone
        // is rebasing, whether or not the base moved.
        if self.git.rebase_in_progress(&worktree)? {
            let why = format!(
                "is mid-rebase{}; finish it (git rebase --continue) or abort it by hand",
                self.at_head(&worktree)
            );
            return self.hold_lane(t, ps, stage, i, &why, now_ms);
        }
        self.git.fetch(&clone, &remote)?;
        // A recorded branch is read before its ref: a deleted one is a
        // reading, not an error, and a merged or force-pushed one is
        // asked about before anything moves.
        let recorded = crate::base::recorded(t, &lane).is_some_and(TicketBase::follows);
        if recorded {
            let at = (stage.name.as_str(), i);
            let Some(to) = self.verdict_at_refresh(t, ps, p, at, &lane, &clone, now_ms)? else {
                return Ok(true);
            };
            onto = to;
        }
        let onto_sha = self.git.rev_parse(&clone, &onto)?;
        if t.lanes[i].base_sha.as_deref() == Some(onto_sha.as_str()) {
            if recorded && left_base(t, &lane) {
                self.save_ticket(t, now_ms)?;
            }
            return Ok(false);
        }
        // Read before anything moves. A detached `HEAD` is not the
        // branch: a rebase there would move the detached commit and
        // record a bring-up of the branch it never touched.
        let Some(head_before) = self.git.branch_head(&worktree, &t.lanes[i].branch)? else {
            let why = format!("is not on {}; check it out by hand", t.lanes[i].branch);
            return self.hold_lane(t, ps, stage, i, &why, now_ms);
        };
        let behind = self.git.behind(&worktree, &onto)?;
        // On a recorded base the behind count says nothing about a base
        // that dropped commits, so "up" is ancestry: `onto` is under the
        // head and the old base is not still in it without being in
        // `onto`. Any other lane is up when nothing is behind.
        let base_sha = t.lanes[i].base_sha.clone();
        let up = if recorded {
            self.up_on(&worktree, &onto_sha, base_sha.as_deref())?
        } else {
            behind == 0
        };
        // A tree with work in it (uncommitted edits, say) is left
        // alone this stage; the base moves under it and is read again
        // on the next stage, or on a recheck.
        if !up && !self.git.is_clean(&worktree)? {
            log::info!(
                "ticket {} lane {}: {behind} behind {onto} but the tree is not clean; left alone",
                t.id,
                lane.name
            );
            return Ok(false);
        }
        // A lane with no `base_sha` (its base unread at the cut, or cut
        // before the field) sits on its fork point from `onto`. It is
        // recorded while the lane is behind, before anything moves, so
        // the bring-up after a rebaser still reads it. A lane not behind
        // whose fork point is `onto` never moved and has nothing to
        // record; one whose fork point cannot be read is brought up from
        // an unknown base. Once a rebaser has run since the lane last
        // moved, a fork point still missing was unreadable before it,
        // and the one read now is the rebaser's work, so the base stays
        // unknown and that work is checked.
        if t.lanes[i].base_sha.is_none() && !rebased_since_moved(t, &t.lanes[i]) {
            let fork = self.git.merge_base(&worktree, "HEAD", &onto).ok();
            let never_moved = up && fork.as_deref() == Some(onto_sha.as_str());
            t.lanes[i].base_sha = fork;
            if never_moved {
                self.save_ticket(t, now_ms)?;
                return Ok(false);
            }
        }
        // A branch with no commits of its own sits at `sat_on`, the
        // commit it was cut from or last moved to, or `onto` when that
        // is unknown; the head read above says whether it still does.
        let from = t.lanes[i].base_sha.clone().unwrap_or_default();
        let sat_on = if from.is_empty() { &onto_sha } else { &from };
        let commits = head_before != *sat_on;
        let outcome = if up {
            Rebased::Done
        } else {
            self.rebase_lane(&worktree, &onto, &from, recorded)?
        };
        // Not a conflict, so no rebaser: what git said is the owner's to
        // put right, and a `recheck` runs the rebase again.
        if let Rebased::Failed(git) = outcome {
            let why = format!(
                "could not be rebased onto {onto}, and not for a conflict (git: {git}); put that right"
            );
            return self.hold_lane(t, ps, stage, i, &why, now_ms);
        }
        if outcome == Rebased::Done {
            log::info!(
                "ticket {} lane {}: base moved {from} -> {onto_sha}; branch brought up ({behind} behind)",
                t.id,
                lane.name
            );
            // Before the save, so a crash repeats the push rather than
            // skipping it.
            self.record_push(t, p, i, &remote, now_ms)?;
            // Nothing behind means a rebaser (or a hand rebase) already
            // did the work; its notes go to the next reviewer.
            let notes = if up && commits {
                rebaser_notes(t, &lane.name, t.lanes[i].refreshed.as_ref())
            } else {
                None
            };
            let after = self.git.head(&worktree)?;
            let conflict = Self::resolved_conflict(t, p, i, &head_before);
            let refreshed = Refreshed {
                from,
                to: onto_sha.clone(),
                commits,
                notes,
                at_ms: now_ms,
                conflict,
                after: Some(after),
            };
            if recorded {
                spread_bring_up(t, p, &lane, &refreshed, &onto_sha);
            }
            t.lanes[i].refreshed = Some(refreshed);
            t.lanes[i].base_sha = Some(onto_sha);
            if recorded {
                left_base(t, &lane);
            }
            self.save_ticket(t, now_ms)?;
            return Ok(false);
        }
        self.record_conflict(t, i, &head_before, &from, &onto_sha, now_ms)?;
        // A conflict: the rebaser, within the cap, else a question.
        let tried = t
            .attempts
            .iter()
            .filter(|a| a.stage == REFRESH && a.context == lane.name)
            .count();
        let rebaser = p.policy.rebaser.clone();
        match rebaser {
            Some(_) if tried < p.policy.max_rebases as usize && self.waits_for_slot(t, p) => {
                self.slot.start = true;
            }
            Some(operator) if tried < p.policy.max_rebases as usize => {
                self.start_refresh_rebaser(t, ps, p, i, &operator, &onto, now_ms)?;
            }
            _ => {
                let why = if rebaser.is_none() {
                    "the policy names no rebaser".to_owned()
                } else {
                    format!("max_rebases ({}) is spent", p.policy.max_rebases)
                };
                let files =
                    self.files_in_conflict(t, &lane.name, &worktree, &head_before, &onto_sha);
                let question = format!(
                    "{} ({}): the branch is behind {onto} and a rebase onto it conflicts{}; {why}. Rebase it by hand in {}, then answer recheck",
                    stage.name,
                    lane.name,
                    in_files(&files),
                    worktree.display()
                );
                self.ask_refresh(t, ps, stage, question, now_ms)?;
            }
        }
        Ok(true)
    }

    /// The files a merge of `head` with `onto` conflicts in, for a
    /// question to name; none when they cannot be read.
    fn files_in_conflict(
        &self,
        t: &Ticket,
        lane: &str,
        worktree: &Path,
        head: &str,
        onto: &str,
    ) -> Vec<String> {
        self.git
            .conflicting_files(worktree, head, onto)
            .unwrap_or_else(|e| {
                log::info!(
                    "ticket {} lane {lane}: the conflicting files could not be read: {e:#}",
                    t.id
                );
                Vec::new()
            })
    }

    /// Lane `i` cannot be refreshed until its owner puts something
    /// right, in the worktree or in what git needs to rebase it (`why`
    /// says which and how): the stage waits on a `refresh` question.
    /// Always true.
    fn hold_lane(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        stage: &Stage,
        i: usize,
        why: &str,
        now_ms: u64,
    ) -> Result<bool> {
        let lane = &t.lanes[i];
        log::info!(
            "ticket {} lane {}: the worktree {why}; the stage waits",
            t.id,
            lane.name
        );
        let question = format!(
            "{} ({}): the worktree {} {why}, then answer recheck",
            stage.name,
            lane.name,
            lane.worktree.display()
        );
        self.ask_refresh(t, ps, stage, question, now_ms)?;
        Ok(true)
    }

    /// The verdict at a stage-start refresh on lane `i`'s recorded base,
    /// acted on: the ref to bring the lane up to (moved when the provider
    /// retargeted), or `None` once a `base` question holds the stage.
    #[allow(clippy::too_many_arguments)]
    fn verdict_at_refresh(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        (stage, i): (&str, usize),
        lane: &Lane,
        clone: &Path,
        now_ms: u64,
    ) -> Result<Option<String>> {
        match self.read_base(t, p, i, lane, clone) {
            Verdict::Follow => {}
            Verdict::Retarget { into } => self.record_retarget(t, lane, &into, now_ms)?,
            Verdict::Ask(asked) => {
                self.ask_base(t, ps, p, stage, i, lane, &asked, now_ms)?;
                return Ok(None);
            }
        }
        Ok(Some(self.ticket_base_ref(t, p, lane).2))
    }

    /// The verdict on lane `i`'s recorded branch or pull-request base,
    /// read after the fetch in `clone`: whether its ref is still there,
    /// the base's own pull request (looked for only while the base is not
    /// the pipeline's own branch), the ticket's pull request when the
    /// base merged, and whether the lane's base commit is still under the
    /// branch. An unreadable provider is logged and kept apart.
    fn read_base(
        &mut self,
        t: &Ticket,
        p: &Pipeline,
        i: usize,
        lane: &Lane,
        clone: &Path,
    ) -> Verdict {
        let Some(base) = crate::base::recorded(t, lane).cloned() else {
            return Verdict::Follow;
        };
        let start = crate::base::start_of(p, Some(lane), &base);
        let head = self.git.rev_parse(clone, &start).ok();
        let pipeline_base = crate::base::pipeline_branch(p, Some(lane));
        let lookup = self.base_lookup(t, p, lane, &base, &pipeline_base);
        let ticket_pr_base = match &lookup {
            Lookup::Merged { .. } => self.ticket_pr_base(t, p, i),
            _ => None,
        };
        let base_sha = t.lanes[i].base_sha.clone();
        let ancestor = match (&base_sha, &head) {
            (Some(sha), Some(at)) => self.git.is_ancestor(clone, sha, at).unwrap_or_else(|e| {
                log::info!(
                    "ticket {} lane {}: whether {sha} is under {start} could not be read: {e:#}",
                    t.id,
                    lane.name
                );
                true
            }),
            _ => true,
        };
        crate::base::verdict(&crate::base::Reading {
            base: &base,
            base_sha: base_sha.as_deref(),
            pipeline_base: &pipeline_base,
            head: head.as_deref(),
            lookup,
            ticket_pr_base: ticket_pr_base.as_deref(),
            ancestor,
        })
    }

    /// The base's own pull request: by number for a pull-request base,
    /// by head branch for a branch. A remote on no provider Dispatch
    /// reads has none, so it counts as not merged.
    fn base_lookup(
        &self,
        t: &Ticket,
        p: &Pipeline,
        lane: &Lane,
        base: &TicketBase,
        pipeline_base: &str,
    ) -> Lookup {
        if base.name == pipeline_base {
            return Lookup::NotMerged;
        }
        let def = lane.repo.is_some().then_some(lane);
        let url = p.remote_url(def, crate::base::remote_of(p, def));
        let Some((provider, repo)) = url.and_then(|url| provider_repo(&url)) else {
            return Lookup::NotMerged;
        };
        let prs = self.prs_for(provider);
        let found = match (base.kind, base.pr) {
            (BaseKind::Pr, Some(n)) => prs.by_number(&repo, n).map(Some),
            _ => prs.find(&repo, &base.name),
        };
        self.health.borrow_mut().gh_call(&found);
        match found {
            Ok(Some(pr)) if pr.state == "merged" => Lookup::Merged {
                number: pr.number,
                into: pr.base,
                head: pr.head,
            },
            Ok(_) => Lookup::NotMerged,
            Err(e) => {
                log::warn!(
                    "ticket {} lane {}: the base {}'s pull request could not be read: {e:#}",
                    t.id,
                    lane.name,
                    base.label()
                );
                Lookup::Unreadable(format!("{e:#}"))
            }
        }
    }

    /// The branch lane `i`'s own pull request goes into, read the way
    /// the pipeline's PR stage reads it; `None` when it has none or it
    /// could not be read.
    fn ticket_pr_base(&self, t: &Ticket, p: &Pipeline, i: usize) -> Option<String> {
        let (stage, provider) = pr_stage(p)?;
        let lane = &t.lanes[i];
        let origin = self.git.remote_url(&lane.worktree).ok().flatten();
        let target = pr_target(t, p, stage, Some(&lane.name), provider, origin).ok()?;
        match self.find_pr(&target) {
            Ok(Some(pr)) => Some(pr.base),
            Ok(None) => None,
            Err(e) => {
                log::info!(
                    "ticket {} lane {}: its pull request could not be read: {e:#}",
                    t.id,
                    lane.name
                );
                None
            }
        }
    }

    /// The provider moved the ticket's pull request to `into` after its
    /// base merged there: recorded as the base, with the lane's base
    /// commit left behind at the next bring-up, and nothing asked.
    fn record_retarget(
        &mut self,
        t: &mut Ticket,
        lane: &Lane,
        into: &str,
        now_ms: u64,
    ) -> Result<()> {
        let key = crate::base::key_of(lane).to_owned();
        let leaving = t
            .lanes
            .iter()
            .find(|l| l.name == lane.name)
            .and_then(|l| l.base_sha.clone());
        let Some(base) = t.bases.get_mut(&key) else {
            return Ok(());
        };
        log::info!(
            "ticket {} lane {}: the base {} merged into {into} and the provider moved the pull request there; {into} recorded as the base",
            t.id,
            lane.name,
            base.label()
        );
        move_base(base, into, leaving);
        self.save_ticket(t, now_ms)
    }

    /// A `keep` answer: the merge the question was about is recorded as
    /// kept, so it is not asked about again while the branch exists.
    fn base_keep(&self, t: &mut Ticket, p: &Pipeline) {
        t.refreshed_stage = None;
        let Some(key) = offered_key(t) else {
            return;
        };
        let lane = p.lanes.iter().find(|l| crate::base::key_of(l) == key);
        let (Some(lane), Some(base)) = (lane, t.bases.get(&key).cloned()) else {
            return;
        };
        let pipeline_base = crate::base::pipeline_branch(p, Some(lane));
        let kept = match self.base_lookup(t, p, lane, &base, &pipeline_base) {
            Lookup::Merged { number, .. } => {
                log::info!(
                    "ticket {} {key}: the base {} stays after its PR #{number} merged",
                    t.id,
                    base.label()
                );
                Some(number)
            }
            other => {
                log::info!(
                    "ticket {} {key}: `keep` found the base {} {other:?}; it is read again",
                    t.id,
                    base.label()
                );
                None
            }
        };
        if let Some(b) = t.bases.get_mut(&key) {
            b.kept = kept.or(b.kept);
            b.offer = None;
        }
    }

    /// Whether the branch at `worktree` is up on `onto` for a recorded
    /// base: `onto` is under its head, and `base_sha` is not still in it
    /// while gone from `onto` (a base squashed or force-pushed away).
    fn up_on(&self, worktree: &Path, onto: &str, base_sha: Option<&str>) -> Result<bool> {
        if !self.git.is_ancestor(worktree, onto, "HEAD")? {
            return Ok(false);
        }
        Ok(match base_sha {
            Some(b) => {
                !self.git.is_ancestor(worktree, b, "HEAD")?
                    || self.git.is_ancestor(worktree, b, onto)?
            }
            None => true,
        })
    }

    /// The rebase of a lane onto `onto`: from its base commit `from`
    /// with `--onto` on a recorded base while that commit is still under
    /// the head, so only the ticket's own commits are replayed; plainly
    /// otherwise (any other lane, or a branch someone already rewrote).
    fn rebase_lane(
        &mut self,
        worktree: &Path,
        onto: &str,
        from: &str,
        recorded: bool,
    ) -> Result<Rebased> {
        if recorded && !from.is_empty() && self.git.is_ancestor(worktree, from, "HEAD")? {
            return self.git.rebase_from(worktree, onto, from);
        }
        self.git.rebase_onto(worktree, onto)
    }

    /// The `base` question about lane `i`'s recorded base, with what a
    /// `move` would move to kept on the record, so a runner restart
    /// acts on the answer as asked. One is asked at a time, and its
    /// context's `offer` is the only one set, so `move` and `keep` act on
    /// the base the question names; another context is read again once
    /// it is answered.
    #[allow(clippy::too_many_arguments)]
    fn ask_base(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &str,
        i: usize,
        lane: &Lane,
        asked: &crate::base::Asked,
        now_ms: u64,
    ) -> Result<()> {
        if t.decisions
            .iter()
            .any(|d| d.pending() && d.name == crate::base::BASE)
        {
            return Ok(());
        }
        let key = crate::base::key_of(lane).to_owned();
        let Some(base) = t.bases.get(&key).cloned() else {
            return Ok(());
        };
        let l = &t.lanes[i];
        let commits = l.base_sha.as_ref().and_then(|b| {
            self.git
                .commits(&l.worktree, b, "HEAD")
                .ok()
                .map(|c| c.len() as u64)
        });
        let remote = crate::base::remote_of(p, Some(lane));
        let question = crate::base::question(
            &format!("{stage} ({})", l.name),
            &base,
            asked,
            remote,
            commits,
        );
        for (k, b) in &mut t.bases {
            b.offer = asked.offer.clone().filter(|_| *k == key);
        }
        self.save_ticket(t, now_ms)?;
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage,
                name: crate::base::BASE,
                kind: DecisionKind::Permission,
                question,
                options: asked.options,
                recommendation: None,
                attempt: None,
            },
            now_ms,
        )
    }

    /// The `refresh` question about a lane the stage waits on, answered
    /// `recheck` once the owner has put it right by hand.
    fn ask_refresh(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        stage: &Stage,
        question: String,
        now_ms: u64,
    ) -> Result<()> {
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &stage.name,
                name: REFRESH,
                kind: DecisionKind::Permission,
                question,
                options: &["recheck", "park"],
                recommendation: None,
                attempt: None,
            },
            now_ms,
        )
    }

    /// A rebase that stopped, on the lane's record before anything is
    /// asked or launched: the head and base a review last read, kept from
    /// the first time it stopped, since the stage is held until a
    /// bring-up and nothing reads the branch meanwhile, and the base and
    /// commits that conflict now.
    fn record_conflict(
        &mut self,
        t: &mut Ticket,
        i: usize,
        head: &str,
        from: &str,
        onto_sha: &str,
        now_ms: u64,
    ) -> Result<()> {
        let worktree = t.lanes[i].worktree.clone();
        let base = if from.is_empty() {
            self.git.merge_base(&worktree, head, onto_sha).ok()
        } else {
            Some(from.to_owned())
        };
        let commits = match base.map(|base| {
            self.git
                .conflicting_commits(&worktree, &base, head, onto_sha)
        }) {
            Some(Ok(commits)) => commits,
            Some(Err(e)) => {
                log::warn!(
                    "ticket {} lane {}: the conflicting commits could not be read: {e:#}",
                    t.id,
                    t.lanes[i].name
                );
                Vec::new()
            }
            None => Vec::new(),
        };
        let stage = t.stage;
        let lane = &mut t.lanes[i];
        match &mut lane.conflict {
            Some(c) => {
                onto_sha.clone_into(&mut c.to);
                c.commits = commits;
                c.stage = stage;
            }
            None => {
                lane.conflict = Some(RefreshConflict {
                    before: head.to_owned(),
                    from: from.to_owned(),
                    to: onto_sha.to_owned(),
                    commits,
                    stage,
                    at_ms: now_ms,
                });
            }
        }
        self.save_ticket(t, now_ms)
    }

    /// The lane's recorded conflict, taken off it at a bring-up: kept
    /// for the bring-up when the branch was rewritten since the rebase
    /// stopped (a rebaser or a hand rebase resolved it), dropped when
    /// git rebased the untouched branch cleanly onto a newer base.
    fn resolved_conflict(
        t: &mut Ticket,
        p: &Pipeline,
        i: usize,
        head_before: &str,
    ) -> Option<RefreshConflict> {
        let mut conflict = t.lanes[i].conflict.take()?;
        if conflict.before == head_before {
            log::info!(
                "ticket {} lane {}: the branch was never rewritten after its conflict; nothing to review",
                t.id,
                t.lanes[i].name
            );
            return None;
        }
        conflict.stage = t.stage;
        if !p.stages.iter().any(|s| s.kind() == StageKind::Review) {
            log::info!(
                "ticket {} lane {}: the conflict's resolution gets no review: the pipeline has no code review stage",
                t.id,
                t.lanes[i].name
            );
        }
        Some(conflict)
    }

    /// The clone that holds a lane's commits: the lane's own, for a lane
    /// with a repository of its own, else the project's.
    pub fn lane_clone(&self, p: &Pipeline, lane: &Lane) -> PathBuf {
        if lane.repo.is_some() {
            self.data.lane_repo_dir(&p.project.name, &lane.name)
        } else {
            self.data.repo_dir(&p.project.name)
        }
    }

    /// Where a lane's base is read: its clone, the remote fetched there,
    /// and the remote-tracking ref of its base (or its pinned commit).
    fn lane_base_ref(&self, p: &Pipeline, lane: &Lane) -> (PathBuf, String, String) {
        if lane.repo.is_some() {
            (
                self.data.lane_repo_dir(&p.project.name, &lane.name),
                p.lane_remote(lane).to_owned(),
                p.lane_start(lane),
            )
        } else {
            (
                self.data.repo_dir(&p.project.name),
                p.project.remote.clone(),
                format!("{}/{}", p.project.remote, p.project.base),
            )
        }
    }

    /// `lane_base_ref`, with the start this ticket's recorded base gives
    /// the lane (`take --base`), when it has one.
    fn ticket_base_ref(&self, t: &Ticket, p: &Pipeline, lane: &Lane) -> (PathBuf, String, String) {
        let (clone, remote, start) = self.lane_base_ref(p, lane);
        match crate::base::recorded(t, lane) {
            Some(b) => (clone, remote, crate::base::start_of(p, Some(lane), b)),
            None => (clone, remote, start),
        }
    }

    /// The shape a refresh rebaser's attempt is watched under: the
    /// stage it holds, with no gate and its notes as the one artifact.
    fn refresh_stage(p: &Pipeline, stage: &Stage) -> Stage {
        let mut shape = stage.clone();
        REFRESH.clone_into(&mut shape.name);
        shape.operator.clone_from(&p.policy.rebaser);
        shape.review = None;
        shape.gate = None;
        shape.writes = vec![Write::named("notes")];
        shape.prompt = None;
        shape
    }

    /// The policy's rebaser, continued from the lane's last finished
    /// agent so it knows the change's intent, asked to rebase the
    /// branch onto its moved base and to leave it alone when a
    /// conflict's intent is unclear.
    #[allow(clippy::too_many_arguments)]
    fn start_refresh_rebaser(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        lane: usize,
        operator: &str,
        onto: &str,
        now_ms: u64,
    ) -> Result<()> {
        let name = t.lanes[lane].name.clone();
        let cwd = t.lanes[lane].worktree.clone();
        let branch = t.lanes[lane].branch.clone();
        let n = next_n(t, REFRESH);
        let dir = self.attempt_dir(t, REFRESH, n, &name)?;
        let notes = dir.join("notes.md");
        let artifacts = BTreeMap::from([("notes".to_owned(), notes.clone())]);
        let vars = arg_vars(t, p, REFRESH, Some(&name), &artifacts, None);
        let guidance = p
            .operators
            .get(operator)
            .map_or("", |o| o.guidance.as_str());
        let mut prompt = rebase_notes(t, p, Some(&name), Rebaser::Refresh);
        match guidance_prelude(guidance, &vars) {
            Ok(guidance) => prompt.push_str(&guidance),
            Err(e) => return self.fail_unrendered(t, ps, (REFRESH, &name), n, &e, now_ms),
        }
        let plan = plan_clause(t, p, Some(&name));
        let rebase = rebase_clause(t, p, Some(&name), onto);
        let checks = p
            .stages
            .iter()
            .find_map(|s| match &s.gate {
                Some(gate @ Gate::Command { .. }) => Some(
                    lane_gate_argv(gate, Some(&name))
                        .cloned()
                        .unwrap_or_default()
                        .join(" "),
                ),
                _ => None,
            })
            .filter(|c| !c.is_empty())
            .map(|c| format!(" The checks are: {c}."))
            .unwrap_or_default();
        let _ = write!(
            prompt,
            "The branch {branch} in {} is behind {onto}, and a rebase onto it stops on conflicts. Fetch, rebase the branch onto {onto}{rebase}, resolve every conflict keeping the change's intent{plan}, finish the rebase with git rebase --continue (a rebase left stopped holds the stage), run the checks, and do not push; Dispatch pushes the branch.{checks} If a conflict's intent is unclear, abort the rebase, leave the branch as it was, and say why. Write what you did to {}.",
            cwd.display(),
            notes.display()
        );
        let evidence = remedy_evidence(p, operator, &dir, &notes, &mut prompt)?;
        let clone_of = lane_clone_of(t, &name);
        log::info!(
            "ticket {} lane {name}: the branch conflicts with {onto}; {operator} starting{}",
            t.id,
            clone_of
                .as_deref()
                .map(|s| format!(" from {s}"))
                .unwrap_or_default()
        );
        let spec = AgentSpec {
            operator: operator.to_owned(),
            vars,
            prompt,
            artifacts,
            clone_of,
            pr: None,
            rework: None,
            env: BTreeMap::new(),
            env_sets: env_sets(p.operators.get(operator), None),
            evidence,
            role: wire::DispatchRole::Unattended,
        };
        self.launch_agent(t, ps, p, REFRESH, &name, &cwd, n, spec, now_ms)
    }

    /// Closing is a sequence, not a flag, as parking is: the intent is
    /// written first (`write_close_intent`), then `finish_closing` runs
    /// the rest from that saved intent. Reaching the end of the pipeline
    /// enters here.
    fn begin_close(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.write_close_intent(t, ps, reason, now_ms)?;
        self.finish_closing(t, ps, now_ms)
    }

    /// The ticket saved `Closing` and moved from the queue to the
    /// project's closing list. Once this returns, a pass finishes the
    /// close whatever happens to the caller.
    fn write_close_intent(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        log::info!("ticket {} closing: {reason}", t.id);
        t.state = TicketState::Closing {
            reason: reason.into(),
        };
        t.state_by.clone_from(&self.actor);
        // A close supersedes a restart held part way.
        t.restart = None;
        self.save_ticket(t, now_ms)?;
        ps.queue.retain(|id| id != &t.id);
        if !ps.closing.contains(&t.id) {
            ps.closing.push(t.id.clone());
        }
        self.save_project(ps)
    }

    /// The rest of a close, from the saved intent, safe to run again at
    /// any point: unanswered requests resolved, every process read back
    /// as gone, pending decisions cancelled, the session unmarked, the
    /// trees removed (lanes of their own repositories first), the card
    /// taken off the set, and only then `Closed`. Each step is skipped
    /// once its flag is saved; one that cannot finish now (a process
    /// still alive, the socket down) leaves the ticket `Closing` for the
    /// next pass.
    pub(crate) fn finish_closing(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        now_ms: u64,
    ) -> Result<()> {
        let TicketState::Closing { reason } = t.state.clone() else {
            return Ok(());
        };
        // One finisher at a time: the tree removal below lets the writer
        // lock go, and a pass or a hand close reaching this ticket then
        // leaves it to whoever holds the claim. Held until this returns.
        let Some(_close) = self.data.claim_close(&t.id)? else {
            log::info!("ticket {} closing: another dispatch is finishing it", t.id);
            return Ok(());
        };
        // A kill between the ticket's save and the project's leaves the
        // id in the queue; from here on it is only in `closing`.
        let was_queued = ps.queue.contains(&t.id);
        ps.queue.retain(|id| id != &t.id);
        let was_listed = ps.closing.contains(&t.id);
        if !was_listed {
            ps.closing.push(t.id.clone());
        }
        if was_queued || !was_listed {
            self.save_project(ps)?;
        }
        // A lost `session.waiting off` of an earlier run is resolved
        // before anything is asked again; `step` never visits a closing
        // ticket to do it. An op recovery already settled is left alone;
        // a close can take several passes. A lost queue-set request is
        // the project's `view_op`, resolved by `sync_queue`.
        let pending = t.unsettled();
        if !pending.is_empty() {
            let mut failed = None;
            for i in pending {
                if let Err(e) = self.recover_one(t, ps, i, now_ms) {
                    failed = Some(e);
                    break;
                }
            }
            // Recovery decides about attempts as if the ticket were
            // running; `fail_attempt_with` never parks a closing ticket,
            // and the intent to close is saved again here before any
            // error is returned, so nothing recovery does can leave the
            // ticket in another state on the closing list.
            t.state = TicketState::Closing {
                reason: reason.clone(),
            };
            self.save_ticket(t, now_ms)?;
            if let Some(e) = failed {
                return Err(e);
            }
        }
        // A launch Switchboard is still working on would bring up a
        // session after the processes below were read back as gone.
        if !t.unsettled_creations().is_empty() {
            log::info!("ticket {} closing: a launch is still in flight", t.id);
            return Ok(());
        }
        // Every launch has settled, so no reply can open an attempt
        // again; one still open is the close's to end, before its
        // processes are killed below.
        if self.cancel_open_attempts(t, &reason, now_ms)? {
            log::info!("ticket {} closing: a check is still running", t.id);
            return Ok(());
        }
        if !self.retire_keeping_usage(t, ps, now_ms)? {
            log::info!("ticket {} closing: a process is still alive", t.id);
            return Ok(());
        }
        // A ticket at `try` with no tester yet is closable while its
        // services start, so their `before` may still run.
        if !self.stop_services(t, ps, now_ms)? {
            log::info!("ticket {} closing: a service is still stopping", t.id);
            return Ok(());
        }
        // Then the close command, with the holds, secrets and trees still
        // there; only the stepping runner starts it.
        if !self.after_done(t, AfterKind::Close, now_ms)? {
            log::info!("ticket {} closing: waiting on its close command", t.id);
            return Ok(());
        }
        let p = self.pipeline_of(t).ok();
        self.forget_secrets(t, p.as_ref(), now_ms)?;
        if !t.holds.is_empty() {
            t.holds.clear();
            self.save_ticket(t, now_ms)?;
        }
        if !t.close.decisions_cancelled || !t.pending_decisions().is_empty() {
            for d in &mut t.decisions {
                if d.pending() {
                    d.state = DecisionState::Cancelled;
                }
            }
            t.close.decisions_cancelled = true;
            // A decision raised since the last unmark marked the session
            // waiting again.
            t.close.waiting_cleared = false;
            self.save_ticket(t, now_ms)?;
        }
        // Sent on every run until a reply is recorded: it is idempotent,
        // and a mark left on would keep counting the ticket as waiting.
        if !t.close.waiting_cleared {
            self.unmark(t, ps, now_ms)?;
            t.close.waiting_cleared = true;
            self.save_ticket(t, now_ms)?;
        }
        if t.close.trees_kept.is_none() {
            // The removal lets the writer lock go, and a `take` or a
            // reorder may land in the gap: the project is read again
            // whatever the removal did, so no caller saves a stale copy
            // over it. Anything held only in memory is saved first.
            if self.load_project(&ps.name)? != *ps {
                self.save_project(ps)?;
            }
            let removed = self.remove_trees(t, now_ms);
            *ps = self.load_project(&ps.name)?;
            removed?;
        }
        if !t.close.card_cleared {
            let others: Vec<Ticket> = ps
                .queue
                .iter()
                .filter_map(|id| self.load_ticket(id).ok())
                .collect();
            let project = ps.name.clone();
            crate::view::sync_queue(self, ps, &project, &others, now_ms)?;
            t.close.card_cleared = true;
            self.save_ticket(t, now_ms)?;
        }
        log::info!("ticket {} closed: {reason}", t.id);
        mark_closed(t, reason, now_ms);
        self.save_ticket(t, now_ms)?;
        ps.closing.retain(|id| id != &t.id);
        self.save_project(ps)
    }

    /// The ticket's trees out of Dispatch's clones with `git worktree
    /// remove`, never forced: each lane with a repository of its own
    /// first (it is nested in the ticket's tree, and would otherwise be
    /// untracked content there), then the ticket's tree, each flag saved
    /// as it is read back. A refusal does not hold the close, which
    /// would retry forever on a stray file: why goes in `trees_kept`,
    /// and the tree stays with its work, its files named. A pipeline that
    /// works in place removes nothing; that tree is the user's checkout.
    ///
    /// With `allow_untracked` on the record, a tree whose changes are all
    /// untracked has them copied under the ticket's `untracked/<now_ms>`
    /// first (`remove_one`), and the removal is still unforced.
    fn remove_trees(&mut self, t: &mut Ticket, now_ms: u64) -> Result<()> {
        let p = match self.pipeline_of(t) {
            Ok(p) => p,
            Err(e) => {
                t.close.trees_kept = Some(format!("pipeline copy unreadable: {e:#}"));
                return self.save_ticket(t, now_ms);
            }
        };
        let (lanes, tree) = close_trees(t, &p);
        // Owned copies: the borrowed paths would hold `t` borrowed
        // through the loop below, which replaces it.
        let lanes: Vec<LaneRecord> = lanes.iter().map(|&i| t.lanes[i].clone()).collect();
        let tree = tree.map(Path::to_path_buf);
        // Each removal lets the writer lock go and reads the record
        // back, so anything held only in memory is saved first.
        if (!lanes.is_empty() || tree.is_some()) && self.load_ticket(&t.id)? != *t {
            self.save_ticket(t, now_ms)?;
        }
        let state = t.state.clone();
        let aside = self
            .data
            .ticket_dir(&t.id)
            .join("untracked")
            .join(now_ms.to_string());
        let mut kept: Vec<String> = Vec::new();
        for lane in lanes {
            let clone = self.data.lane_repo_dir(&p.project.name, &lane.name);
            let removed = self.remove_one(
                t,
                &state,
                &clone,
                (Some(&lane.name), &lane.worktree),
                &aside.join("lanes").join(&lane.name),
                now_ms,
            )?;
            match removed {
                Ok(()) => {
                    log::info!("ticket {} lane {} removed", t.id, lane.name);
                    for l in t.lanes.iter_mut().filter(|l| l.name == lane.name) {
                        l.removed = true;
                    }
                    self.save_ticket(t, now_ms)?;
                }
                Err(why) => kept.push(format!("lane {}: {why}", lane.name)),
            }
        }
        // A lane still in the tree would refuse the tree's removal too.
        if kept.is_empty()
            && let Some(tree) = tree
        {
            let repo = self.data.repo_dir(&p.project.name);
            let removed =
                self.remove_one(t, &state, &repo, (None, &tree), &aside.join("tree"), now_ms)?;
            match removed {
                Ok(()) => {
                    log::info!("ticket {} tree removed", t.id);
                    t.close.tree_removed = true;
                    for lane in &mut t.lanes {
                        lane.removed = true;
                    }
                    self.save_ticket(t, now_ms)?;
                }
                Err(why) => kept.push(why),
            }
        }
        // The mark is written as found, and only here: a retry killed
        // mid-removal keeps it, so the next `dispatch close` retries.
        let found = (!kept.is_empty()).then(|| kept.join("; "));
        if let Some(why) = &found {
            log::warn!("ticket {} trees kept: {why}", t.id);
        }
        if t.close.trees_kept != found {
            t.close.trees_kept = found;
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// One worktree, `dir` of `repo` (a lane's by name, or the ticket's
    /// tree), removed with the writer lock let go and `t` read back
    /// after. The inner `Err` is why it was kept, for `trees_kept`: git's
    /// refusal and the tree's changes by status.
    ///
    /// With `allow_untracked` set and every change untracked, the files
    /// are copied to `aside` first, its path saved on the record before
    /// anything is written there, and deleted from the tree only once
    /// every one copied. A failed copy takes the partial copy and its
    /// record away again and leaves the tree as it was.
    fn remove_one(
        &mut self,
        t: &mut Ticket,
        state: &TicketState,
        repo: &Path,
        (lane, dir): (Option<&str>, &Path),
        aside: &Path,
        now_ms: u64,
    ) -> Result<std::result::Result<(), String>> {
        let named = [(lane.unwrap_or_default().to_owned(), dir.to_path_buf())];
        let read = |git: &dyn Repo| match lane {
            Some(_) => crate::git::dirty(git, None, &named, &[]),
            None => crate::git::dirty(git, Some(dir), &[], &[]),
        };
        let listed = |trees: &[crate::git::DirtyTree]| -> String {
            if trees.is_empty() {
                String::new()
            } else {
                format!("; {}", crate::git::listing(trees, "tree"))
            }
        };
        let untracked: Vec<PathBuf> = if t.close.allow_untracked && dir.exists() {
            let found = match read(&*self.git) {
                Ok(found) => found,
                Err(e) => return Ok(Err(format!("untracked files not copied: {e:#}"))),
            };
            let changes: Vec<&crate::git::Change> = found.iter().flat_map(|d| &d.changes).collect();
            if !changes.is_empty() && changes.iter().all(|c| c.untracked()) {
                changes.iter().map(|c| c.path.clone()).collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        if untracked.is_empty() {
            let removed = self.unlocked(|git| git.worktree_remove(repo, dir))?;
            self.reread_unchanged(t, state)?;
            return Ok(removed.map_err(|e| {
                let found = read(&*self.git).unwrap_or_default();
                format!("{e:#}{}", listed(&found))
            }));
        }
        // An earlier pass's copy is never written into or cleaned up as
        // this one's partial copy.
        if std::fs::symlink_metadata(aside).is_ok() {
            return Ok(Err(format!(
                "untracked files not copied: {} is already there{}",
                aside.display(),
                listed(&read(&*self.git).unwrap_or_default())
            )));
        }
        t.close.untracked_kept.push(aside.to_path_buf());
        self.save_ticket(t, now_ms)?;
        let done = self.unlocked(|git| {
            if let Err(e) = crate::git::copy_out(dir, aside, &untracked) {
                return Err((false, format!("untracked files not copied: {e:#}")));
            }
            crate::git::remove_listed(dir, &untracked)
                .and_then(|()| git.worktree_remove(repo, dir))
                .map_err(|e| (true, format!("{e:#}")))
        })?;
        self.reread_unchanged(t, state)?;
        let Err((copied, why)) = done else {
            log::info!(
                "ticket {}: {} untracked files copied to {}",
                t.id,
                untracked.len(),
                aside.display()
            );
            return Ok(Ok(()));
        };
        let found = read(&*self.git).unwrap_or_default();
        if copied {
            return Ok(Err(format!(
                "{why}{}; untracked files copied to {}",
                listed(&found),
                aside.display()
            )));
        }
        if let Err(e) = std::fs::remove_dir_all(aside)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("ticket {}: {} not removed: {e}", t.id, aside.display());
        }
        t.close.untracked_kept.retain(|k| k != aside);
        self.save_ticket(t, now_ms)?;
        Ok(Err(format!("{why}{}", listed(&found))))
    }

    /// Every process of a closing ticket retired, then, once none is
    /// left running, its counts kept (`keep_usage`). True when none is
    /// running any more.
    fn retire_keeping_usage(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        now_ms: u64,
    ) -> Result<bool> {
        if !self.retire_processes(t, ps, &t.processes.clone(), now_ms)? {
            return Ok(false);
        }
        self.keep_usage(t, ps, now_ms)?;
        Ok(true)
    }

    /// The counts read into `usage.json` as the ticket closes, its
    /// sessions retired and their transcripts noted, so the counts
    /// outlive the transcripts Claude Code deletes. The files are read
    /// with the writer lock let go, as `remove_trees` does, and merged
    /// under it again; the project is read again after, so a `take` or
    /// a reorder that landed in the gap is not written over. A failure
    /// to read or write the counts is logged and never holds the close.
    fn keep_usage(&mut self, t: &mut Ticket, ps: &mut ProjectState, now_ms: u64) -> Result<()> {
        let path = self.data.usage_file(&t.id);
        let cache = match crate::store::read_usage(&path) {
            Ok(cache) => cache,
            Err(e) => {
                log::warn!("ticket {}: usage not kept: {e:#}", t.id);
                return Ok(());
            }
        };
        if self.load_ticket(&t.id)? != *t {
            self.save_ticket(t, now_ms)?;
        }
        if self.load_project(&ps.name)? != *ps {
            self.save_project(ps)?;
        }
        let state = t.state.clone();
        let refs = t.transcripts.clone();
        let scanned =
            self.unlocked(|_| crate::usage::rescan(&cache, &refs, &crate::usage::RealDisk, now_ms));
        *ps = self.load_project(&ps.name)?;
        let scanned = scanned?;
        self.reread_unchanged(t, &state)?;
        if scanned.files.is_empty() {
            return Ok(());
        }
        let written = self.write_record(|| crate::usage::merge_and_write(&path, scanned).map(drop));
        if let Err(e) = written {
            log::warn!("ticket {}: usage not kept: {e:#}", t.id);
        }
        Ok(())
    }

    /// `report --refresh`: the transcripts and plan review sessions a
    /// ticket does not yet record, asked of Switchboard with no lock
    /// held, then added under the lock to the record as it stands
    /// then, so a pass in the gap is never written over. Returns a line
    /// for each session Switchboard no longer has.
    pub fn refresh_usage(&mut self, id: &str, now_ms: u64) -> Result<Vec<String>> {
        let t = self.load_ticket(id)?;
        let p = self.pipeline_of(&t).ok();
        let mut removed = Vec::new();
        let mut runs: Vec<((String, u32), String, RunSession)> = Vec::new();
        let mut views: Vec<(String, wire::SessionView)> = Vec::new();
        for a in t.attempts.iter().filter(|a| a.run_sessions.is_empty()) {
            let Some(run) = a.run.clone() else {
                continue;
            };
            let Reply::Workflow { run } = self.ask(Body::Workflow { run })? else {
                removed.push(format!(
                    "{} #{} plan review: run record removed",
                    a.stage, a.n
                ));
                continue;
            };
            let roles = std::iter::once(("reviewer", run.reviewer))
                .chain(run.planner.map(|x| ("planner", x)));
            for (role, session) in roles {
                if let Ok(view) = self.session_view(&session)? {
                    runs.push((
                        (a.stage.clone(), a.n),
                        role.to_owned(),
                        RunSession {
                            session: session.clone(),
                            agent: kind_word(view.kind).to_owned(),
                        },
                    ));
                    views.push((session, view));
                }
            }
        }
        for x in crate::usage::sessions_of(&t, p.as_ref()) {
            let Some(session) = x.session else {
                continue;
            };
            let recorded = t.transcripts.get(&session).is_some_and(|refs| {
                // A ref from an app too old to name its file is asked
                // again, so the path can be filled in.
                refs.iter().any(|r| r.agent != "claude" || r.path.is_some())
            });
            if recorded || views.iter().any(|(s, _)| s == &session) {
                continue;
            }
            match self.session_view(&session)? {
                Ok(view) => views.push((session, view)),
                Err(reason) if reason == NO_SUCH_SESSION => removed.push(format!(
                    "{} #{} {}: session record removed",
                    x.stage, x.n, x.role
                )),
                Err(reason) => log::warn!("session {session}: query failed: {reason}"),
            }
        }
        if runs.is_empty() && views.is_empty() {
            return Ok(removed);
        }
        self.data.with_lock(|| {
            let mut t = self.load_ticket(id)?;
            for ((stage, n), role, run) in runs {
                if let Some(a) = find_attempt_mut(&mut t, &stage, n) {
                    a.run_sessions.entry(role).or_insert(run);
                }
            }
            for (session, view) in &views {
                note_transcript(&mut t, session, view, now_ms);
            }
            write_ticket_stamped(&self.data, &mut t, now_ms)
        })?;
        Ok(removed)
    }

    /// `t` read again after the writer lock was let go, refused unless
    /// it is still in `state`. Only the finisher holding the ticket's
    /// `closing.lock` writes a ticket being closed or retried, so a
    /// change here is a bug or a hand-edited record, and nothing is
    /// saved over it.
    fn reread_unchanged(&self, t: &mut Ticket, state: &TicketState) -> Result<()> {
        *t = self.load_ticket(&t.id)?;
        if &t.state != state {
            bail!(
                "ticket {} changed while the writer lock was let go: {}",
                t.id,
                t.state.label()
            );
        }
        Ok(())
    }

    /// The paths that would refuse a ticket's trees' removal, read
    /// before anything is written: each lane with a repository of its
    /// own on its own terms, and the ticket's tree with those lanes left
    /// out.
    ///
    /// With `allow_untracked`, changes that are all untracked pass:
    /// `remove_trees` copies them aside. Otherwise the refusal lists
    /// every tree's files with their status, and says when the flag
    /// would have closed it, or that it covers untracked files only.
    ///
    /// A ticket whose pipeline copy cannot be read passes: without it
    /// nothing is removed (`remove_trees` keeps the trees and says why),
    /// so nothing can be lost, and the close a parked ticket needs most
    /// is not refused.
    fn preflight_trees(&self, t: &Ticket, allow_untracked: bool) -> Result<()> {
        let Ok(p) = self.pipeline_of(t) else {
            return Ok(());
        };
        let (lanes, tree) = close_trees(t, &p);
        let lanes: Vec<(String, PathBuf)> = lanes
            .iter()
            .map(|&i| (t.lanes[i].name.clone(), t.lanes[i].worktree.clone()))
            .collect();
        let found = crate::git::dirty(&*self.git, tree, &lanes, &[])?;
        if found.is_empty() {
            return Ok(());
        }
        let all_untracked = found
            .iter()
            .flat_map(|d| &d.changes)
            .all(crate::git::Change::untracked);
        if all_untracked && allow_untracked {
            return Ok(());
        }
        let hint = match (all_untracked, allow_untracked) {
            (true, _) => format!(
                ", or the owner runs dispatch close {} --allow-untracked to copy them aside",
                t.id
            ),
            (false, true) => " (--allow-untracked covers untracked files only)".to_owned(),
            (false, false) => String::new(),
        };
        bail!(
            "ticket {} has changes in its trees: {}; commit or clean it, then close again{hint}",
            t.id,
            crate::git::listing(&found, "tree")
        )
    }

    /// Close a ticket by hand: its worktrees removed, its branch, its
    /// directory, its record and its Switchboard projects kept. Refused,
    /// with nothing written, while anything of it runs (park it first,
    /// so the cancellation sequence runs) or a tree has changes. The
    /// ticket comes back as it stands: `Closed`, or `Closing` when a
    /// process is still going and the next pass finishes it. On a closed
    /// ticket whose trees were kept, the removal is tried again.
    ///
    /// `drop_evidence` removes the ticket's evidence directories as the
    /// close finishes; on a ticket already closed it removes them now.
    pub fn close_by_hand(
        &mut self,
        ticket: &str,
        reason: Option<&str>,
        drop_evidence: bool,
        now_ms: u64,
    ) -> Result<Ticket> {
        self.close_checked(ticket, reason, true, drop_evidence, false, now_ms)
    }

    /// `close_by_hand` that also closes over untracked files: when every
    /// change in a tree is untracked, they are copied under the ticket's
    /// `untracked/` directory and the tree is removed, still unforced.
    /// The owner's alone (`dispatch close --allow-untracked`); a tracked
    /// change still refuses.
    pub fn close_allowing_untracked(
        &mut self,
        ticket: &str,
        reason: Option<&str>,
        drop_evidence: bool,
        now_ms: u64,
    ) -> Result<Ticket> {
        self.close_checked(ticket, reason, true, drop_evidence, true, now_ms)
    }

    /// `close_by_hand` for a caller that must not wait on Switchboard:
    /// the same checks, but only the intent is written and the ticket
    /// comes back `Closing` for the runner's next pass to finish. The
    /// port answers Switchboard's own page with this, because the rest
    /// of a close asks Switchboard's control socket, which the page's
    /// thread is blocked from answering until this reply arrives.
    pub fn request_close(
        &mut self,
        ticket: &str,
        reason: Option<&str>,
        drop_evidence: bool,
        now_ms: u64,
    ) -> Result<Ticket> {
        self.close_checked(ticket, reason, false, drop_evidence, false, now_ms)
    }

    /// A retry on a closed ticket takes this call's `allow_untracked`,
    /// `false` included, so the page's or an agent's plain close never
    /// copies files out under an earlier call's flag; a ticket still
    /// closing only ever gains it, as it does `drop`.
    fn close_checked(
        &mut self,
        ticket: &str,
        reason: Option<&str>,
        finish: bool,
        drop: bool,
        allow_untracked: bool,
        now_ms: u64,
    ) -> Result<Ticket> {
        self.transaction(|r| {
            let mut t = r.load_ticket(ticket)?;
            match &t.state {
                TicketState::Closed { .. } if drop => {
                    fix_closed_ms(&mut t);
                    drop_evidence(&mut t, "dropped at close", now_ms);
                    t.close.allow_untracked = allow_untracked;
                    r.save_ticket(&mut t, now_ms)?;
                    if t.close.trees_kept.is_some() {
                        r.retry_removal(&mut t, now_ms)?;
                    }
                    return Ok(t);
                }
                TicketState::Parking { .. } => {
                    bail!("ticket {ticket} is still parking; try again when it is parked")
                }
                TicketState::Active if t.attempts.iter().any(Attempt::is_open) => {
                    let open: Vec<String> = t
                        .attempts
                        .iter()
                        .filter(|a| a.is_open())
                        .map(|a| format!("{}/{}", a.stage, a.context))
                        .collect();
                    bail!(
                        "ticket {ticket} has {} open; park it first, so the cancellation sequence runs",
                        open.join(", ")
                    )
                }
                TicketState::Closed { .. } if t.close.trees_kept.is_some() => {
                    if t.close.allow_untracked != allow_untracked {
                        t.close.allow_untracked = allow_untracked;
                        r.save_ticket(&mut t, now_ms)?;
                    }
                    r.retry_removal(&mut t, now_ms)?;
                    return Ok(t);
                }
                TicketState::Closed { .. } => bail!("ticket {ticket} is already closed"),
                // Saved for the finisher, which drops them as it closes.
                // Trees already kept are forgotten with the flag, since
                // the finisher removes only while none are recorded.
                TicketState::Closing { .. } => {
                    let retries = allow_untracked && t.close.trees_kept.is_some();
                    let gains = (drop && !t.close.drop_evidence)
                        || (allow_untracked && !t.close.allow_untracked);
                    if gains || retries {
                        t.close.drop_evidence |= drop;
                        t.close.allow_untracked |= allow_untracked;
                        if retries {
                            t.close.trees_kept = None;
                        }
                        r.save_ticket(&mut t, now_ms)?;
                    }
                    return Ok(t);
                }
                TicketState::Active | TicketState::Parked { .. } => {}
            }
            r.preflight_trees(&t, allow_untracked)?;
            // On the intent, so a restart mid-close still drops them, and
            // still copies untracked files aside.
            t.close.drop_evidence = drop;
            t.close.allow_untracked = allow_untracked;
            let mut ps = r.load_project(&t.project)?;
            r.write_close_intent(&mut t, &mut ps, reason.unwrap_or("closed by hand"), now_ms)?;
            if finish {
                r.finish_closing(&mut t, &mut ps, now_ms).with_context(|| {
                    format!("ticket {ticket} is closing; the runner finishes it on a later pass")
                })?;
            }
            Ok(t)
        })
    }

    /// Remove the evidence directories of every closed ticket kept past
    /// its `evidence_keep_days`. Each ticket is read and saved on its
    /// own, so one that does not read is skipped and the rest are still
    /// swept. `step_all` calls it at most once a day.
    pub fn sweep_evidence(&mut self, now_ms: u64) {
        let files = match self.data.ticket_files() {
            Ok(files) => files,
            Err(e) => {
                log::warn!("evidence sweep: {e:#}");
                return;
            }
        };
        for path in files {
            let swept = self.transaction(|r| {
                let mut t = read_ticket(&path)?;
                // A ticket with nothing left to sweep is not read for its
                // policy or saved, so an old closed ticket keeps its
                // `updated_ms` and its place in the listing.
                let unswept = t
                    .attempts
                    .iter()
                    .filter_map(|a| a.evidence.as_ref())
                    .any(|e| e.swept.is_none());
                if !matches!(t.state, TicketState::Closed { .. }) || !unswept {
                    return Ok(());
                }
                let mut changed = fix_closed_ms(&mut t);
                let keep_days = match r.pipeline_of(&t) {
                    Ok(p) => p.policy.evidence_keep_days,
                    Err(e) => {
                        log::warn!(
                            "ticket {}: pipeline copy unreadable, evidence kept the default days: {e:#}",
                            t.id
                        );
                        crate::pipeline::Policy::default().evidence_keep_days
                    }
                };
                let closed_ms = t.close.closed_ms.unwrap_or(t.updated_ms);
                let due = closed_ms.saturating_add(u64::from(keep_days) * DAY_MS) <= now_ms;
                if due {
                    let why = format!("kept {keep_days} days after close");
                    changed |= drop_evidence(&mut t, &why, now_ms);
                }
                if changed {
                    r.save_ticket(&mut t, now_ms)?;
                }
                Ok(())
            });
            if let Err(e) = swept {
                log::warn!("evidence sweep: {}: {e:#}", path.display());
            }
        }
    }

    /// The removal of a closed ticket's kept trees, tried again; the
    /// state and reason stay. A refusal is kept again and reported, with
    /// every copy of untracked files, since another tree's may have been
    /// made before the one that refused.
    fn retry_removal(&mut self, t: &mut Ticket, now_ms: u64) -> Result<()> {
        let Some(_close) = self.data.claim_close(&t.id)? else {
            bail!(
                "ticket {}: its trees are being removed by another dispatch",
                t.id
            );
        };
        self.remove_trees(t, now_ms)?;
        if let Some(why) = &t.close.trees_kept {
            let copied: String = t
                .close
                .untracked_kept
                .iter()
                .map(|dir| format!("; untracked files copied to {}", dir.display()))
                .filter(|line| !why.contains(line.as_str()))
                .collect();
            bail!("ticket {}: trees kept: {why}{copied}", t.id);
        }
        Ok(())
    }

    /// Parking is a sequence, not a flag: the intent is written first,
    /// with every open decision on the ticket withdrawn in the same
    /// write (see `withdraw_open_decisions`), the session's waiting mark
    /// is cleared and read back, open attempts are cancelled (a review
    /// run paused so its tick cannot start a round), every process on
    /// the ticket's list is killed, and the ticket reads as parked only
    /// once Switchboard reports them all gone. `finish_parking` runs the
    /// rest on later passes if anything is still alive now.
    pub(crate) fn park(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.park_by(t, ps, reason, None, now_ms)
    }

    /// `park`, with who asked for it: `None` for the owner and for
    /// Dispatch itself, as `parking_intent` takes it.
    pub(crate) fn park_by(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        reason: &str,
        by: Option<String>,
        now_ms: u64,
    ) -> Result<()> {
        log::warn!("ticket {} parking: {reason}", t.id);
        Self::parking_intent(t, reason, by);
        self.save_ticket(t, now_ms)?;
        self.finish_parking(t, ps, now_ms)
    }

    /// A park's first write, in memory: `Parking` with every open
    /// decision withdrawn. Shared by a park the runner decides and one
    /// asked for by `dispatch park`, so the two leave the same record.
    /// `by` is who asked: `None` for the owner and for Dispatch itself.
    fn parking_intent(t: &mut Ticket, reason: &str, by: Option<String>) {
        t.state = TicketState::Parking {
            reason: reason.into(),
        };
        t.state_by = by;
        t.park_command = None;
        t.park_held = false;
        t.slot_wait = None;
        Self::withdraw_open_decisions(t, false);
    }

    /// The rest of the sequence, from the saved intent: any decision
    /// still open withdrawn, the session's waiting mark cleared and
    /// answered, every open attempt cancelled (its run paused and read
    /// back as paused), everything on the process list killed and read
    /// back as gone, and only then `Parked`. Run again on every pass
    /// until it gets there, so a restart at any point resumes it whole.
    fn finish_parking(&mut self, t: &mut Ticket, ps: &mut ProjectState, now_ms: u64) -> Result<()> {
        let TicketState::Parking { reason } = t.state.clone() else {
            return Ok(());
        };
        // A held restart already stopped everything; it waits only on its
        // park command, and keeps its holds as a held restart does.
        if t.park_held {
            if self.after_done(t, AfterKind::Park, now_ms)? {
                log::warn!("ticket {} parked: {reason}", t.id);
                t.state = TicketState::Parked { reason };
                t.park_held = false;
                self.save_ticket(t, now_ms)?;
            }
            return Ok(());
        }
        // A launch Switchboard is still working on would bring up a
        // session after its attempt was cancelled, owned by nothing: it
        // is resolved first, and parking waits while one is in flight.
        // Only creations: nothing else can start what parking must stop.
        let creations = t.unsettled_creations();
        if !creations.is_empty() {
            for i in creations {
                self.recover_one(t, ps, i, now_ms)?;
            }
            self.save_ticket(t, now_ms)?;
        }
        if !t.unsettled_creations().is_empty() {
            log::info!("ticket {} parking: a launch is still in flight", t.id);
            return Ok(());
        }
        // A parking ticket asks nothing but `stuck`, which the stop of a
        // service asks while parking. `park` withdraws its questions with
        // the intent, so this only finds work on a `Parking` record whose
        // decisions are still open.
        if Self::withdraw_open_decisions(t, true) {
            self.save_ticket(t, now_ms)?;
        }
        // Every marked session stops reading as waiting, and parking is
        // not done until Switchboard has said so for each.
        let unmarked = self.clear_marks(t, ps, now_ms)?;
        // A deploy is never killed halfway: parking waits for it to exit,
        // one a runner restart lost included.
        if !self.commands_settled(t, now_ms)? {
            return Ok(());
        }
        let open: Vec<Attempt> = t.attempts.iter().filter(|a| a.is_open()).cloned().collect();
        let mut settled = true;
        for a in open {
            settled &= self.cancel_attempt(t, ps, &a, &reason, now_ms)?;
        }
        settled &= self.retire_processes(t, ps, &t.processes.clone(), now_ms)?;
        settled &= self.stop_services(t, ps, now_ms)?;
        if settled && unmarked {
            // The park command runs once everything is stopped and before
            // the ticket reads `parked`, so no resume can race it. A
            // restart passing through runs none.
            if t.restart.is_none() && !self.after_done(t, AfterKind::Park, now_ms)? {
                return Ok(());
            }
            // Nothing runs any more, so a secret the ticket holds is
            // deleted with the park, a restart riding on it or not: the
            // stack it was for is stopped.
            let p = self.pipeline_of(t).ok();
            let lost = p.as_ref().map(|p| secret_holds(t, p)).unwrap_or_default();
            self.forget_secrets(t, p.as_ref(), now_ms)?;
            // Everything is read back as gone: a restart that rode on the
            // park applies now, instead of the park ending. It keeps the
            // ticket's holds, except one a deleted secret was made under:
            // retaking that sends the ticket back through its range, so
            // the stage that writes the secret runs again before anything
            // reads it.
            if t.restart.is_some() {
                t.holds.retain(|h| !lost.contains(&h.resource));
                return self.apply_restart(t, now_ms);
            }
            log::warn!("ticket {} parked: {reason}", t.id);
            t.state = TicketState::Parked { reason };
            // A parked ticket holds nothing; its services are stopped.
            t.holds.clear();
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// Whether every gate-only command (a deploy) whose exit is unknown
    /// has ended: false while one may still run. An open one's exit is
    /// written as it is read, since the real child is gone after that
    /// read. One lost to a runner restart, open or already failed with
    /// "it may have run", is waited for by its recorded group, never
    /// signalled.
    fn commands_settled(&mut self, t: &mut Ticket, now_ms: u64) -> Result<bool> {
        let unknown: Vec<Attempt> = t
            .attempts
            .iter()
            .filter(|a| {
                a.kind == AttemptKind::GateOnly
                    && a.gate
                        .as_ref()
                        .is_some_and(|g| g.exit.is_none() && (a.is_open() || g.group.is_some()))
            })
            .cloned()
            .collect();
        let mut settled = true;
        for a in unknown {
            if a.is_open() {
                match self.git.poll_check(&gate_key(t, &a)) {
                    None => {
                        log::info!("ticket {}: {} is still running", t.id, a.stage);
                        settled = false;
                        continue;
                    }
                    Some(Ok(code)) => {
                        if let Some(g) = gate_mut(t, &a) {
                            g.exit = Some(code);
                        }
                        self.save_ticket(t, now_ms)?;
                        continue;
                    }
                    // No child of this runner's under the key: a runner
                    // restart lost it, so it is looked for by its group.
                    Some(Err(_)) => {}
                }
            }
            settled &= self.lost_command_settled(t, &a, now_ms)?;
        }
        Ok(settled)
    }

    /// A gate-only command lost to a runner restart, looked for by its
    /// recorded group without a signal: true once the group is gone or
    /// the owner answered `released`. While it runs, the stop limit
    /// counts from when a runner first found it, across restarts, and
    /// past it `stuck` is asked. Every write is saved before this
    /// returns, since a rerun's wait has no later save in its pass.
    fn lost_command_settled(&mut self, t: &mut Ticket, a: &Attempt, now_ms: u64) -> Result<bool> {
        let Some(group) = a
            .gate
            .as_ref()
            .filter(|g| g.exit.is_none())
            .and_then(|g| g.group.clone())
        else {
            return Ok(true);
        };
        let what = format!("ticket {} {}/{}", t.id, a.stage, a.context);
        // Read here, not by `act_on_answers`, which leaves a `stuck`
        // answer to the wait it is about.
        let key = command_stuck_key(a);
        if let Some((d, answer)) = stuck_answer(t, &a.stage, &key) {
            if let DecisionState::Answered { acted, .. } = &mut t.decisions[d].state {
                *acted = true;
            }
            if answer == "released" {
                log::warn!(
                    "{what}: the command lost to a runner restart (group {}) released by hand",
                    group.pgid
                );
                clear_lost_group(t, a);
                self.save_ticket(t, now_ms)?;
                return Ok(true);
            }
            // `wait`: the limit runs again from now.
            if let Some(g) = gate_mut(t, a) {
                g.lost_since_ms = Some(now_ms);
            }
            self.save_ticket(t, now_ms)?;
            return Ok(false);
        }
        if !self.git.group_running(&gate_key(t, a), &group) {
            log::info!(
                "{what}: the command lost to a runner restart has exited (group {})",
                group.pgid
            );
            clear_lost_group(t, a);
            // A `stuck` asked while it ran has nothing left to be about.
            withdraw_stuck(t, &a.stage, &key);
            self.save_ticket(t, now_ms)?;
            return Ok(true);
        }
        let since = a.gate.as_ref().and_then(|g| g.lost_since_ms);
        let Some(since) = since else {
            log::info!(
                "{what}: the command lost to a runner restart is still running (group {}); waiting for it to exit",
                group.pgid
            );
            if let Some(g) = gate_mut(t, a) {
                g.lost_since_ms = Some(now_ms);
            }
            self.save_ticket(t, now_ms)?;
            return Ok(false);
        };
        if now_ms.saturating_sub(since) >= STOP_LIMIT_MS && !stuck_pending(t, &a.stage, &key) {
            let question = format!(
                "{} ({}): the command lost to a runner restart is still running (group {}) after {}s. Let it finish, or stop it by hand, then answer released; answer wait to give it longer. The hold on what the stage needs stays until then.",
                a.stage,
                a.context,
                group.pgid,
                STOP_LIMIT_MS / 1000
            );
            push_stuck(t, &a.stage, key, question, now_ms);
            self.save_ticket(t, now_ms)?;
        }
        Ok(false)
    }

    /// An attempt Dispatch stops on purpose: its run paused and confirmed
    /// paused, its processes killed, its checks killed and read back as
    /// gone, and only then its state written as cancelled, so a record
    /// never says cancelled about something still going. True once it
    /// is. No decision follows.
    fn cancel_attempt(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        reason: &str,
        now_ms: u64,
    ) -> Result<bool> {
        if let Some(run) = a.run.clone() {
            self.send(
                t,
                ps,
                Some((a.stage.clone(), a.n)),
                "pause",
                Body::WorkflowPause { run: run.clone() },
                now_ms,
            )?;
            let paused = match self.ask(Body::Workflow { run })? {
                Reply::Workflow { run } => matches!(
                    run.state,
                    RunState::Paused { .. } | RunState::Finalized | RunState::HandedOff
                ),
                // Gone is stopped too; any other failure (the app too
                // busy to answer) says nothing about the run.
                Reply::Failed { reason } if reason == NO_SUCH_RUN => true,
                Reply::Failed { reason } => {
                    log::warn!(
                        "ticket {}: workflow query failed: {reason}; asking again",
                        t.id
                    );
                    false
                }
                other => bail!("workflow query answered {other:?}"),
            };
            if !paused {
                return Ok(false);
            }
        }
        let mine = self.processes_of(a)?;
        if !self.retire_processes(t, ps, &mine, now_ms)? {
            return Ok(false);
        }
        // Before `kill_review_commands`: these are the calls that send
        // the TERMs and start the clocks, and a repeated kill of the same
        // key below sends nothing. Both in one pass, so an orphaned
        // reviewer gets its TERM and its clock while the checks are
        // still being waited on.
        let gate = self.stop_gate(t, a, now_ms)?;
        let reviewers = self.stop_review_commands(t, a, now_ms)?;
        let reason = match gate.and(reviewers) {
            GateStop::Gone => reason.to_owned(),
            GateStop::Waiting => return Ok(false),
            GateStop::OverLimit(s) => format!("{reason}; {s}"),
        };
        self.kill_review_commands(t, a);
        self.list_at_end(t, &a.stage, a.n);
        if let Some(attempt) = find_attempt_mut(t, &a.stage, a.n) {
            attempt.state = AttemptState::Cancelled { reason };
            attempt.ended_ms = Some(now_ms);
        }
        // A rebaser stopped here may have rewritten the branch before
        // it went; the next pass reads the lane again, as one that
        // finished on its own is, so its conflict reaches a bring-up.
        if a.stage == REFRESH {
            t.refreshed_stage = None;
        }
        self.save_ticket(t, now_ms)?;
        Ok(true)
    }

    /// Ends a closing ticket's open attempts; true while one's checks
    /// are still running. Its checks are stopped first, as a park does,
    /// so the record never says cancelled about checks still running;
    /// then its command reviewers. An attempt whose checks are done is
    /// cancelled now, so a reason past the limit is not lost to a pass
    /// that waits on another attempt's. A deploy, one a runner restart
    /// lost included, is waited for first and never killed, so its tree
    /// is not removed under it.
    fn cancel_open_attempts(&mut self, t: &mut Ticket, reason: &str, now_ms: u64) -> Result<bool> {
        if !self.commands_settled(t, now_ms)? {
            log::info!("ticket {} closing: a command is still running", t.id);
            return Ok(true);
        }
        let open: Vec<Attempt> = t.attempts.iter().filter(|a| a.is_open()).cloned().collect();
        let mut waiting = false;
        let mut cancelled = false;
        for a in &open {
            let gate = self.stop_gate(t, a, now_ms)?;
            let reviewers = self.stop_review_commands(t, a, now_ms)?;
            let cancelled_reason = match gate.and(reviewers) {
                GateStop::Gone => format!("the ticket closed: {reason}"),
                GateStop::Waiting => {
                    waiting = true;
                    continue;
                }
                GateStop::OverLimit(s) => format!("the ticket closed: {reason}; {s}"),
            };
            self.kill_review_commands(t, a);
            // Before the close can drop the directory.
            self.list_at_end(t, &a.stage, a.n);
            if let Some(attempt) = find_attempt_mut(t, &a.stage, a.n) {
                attempt.state = AttemptState::Cancelled {
                    reason: cancelled_reason,
                };
                attempt.ended_ms = Some(now_ms);
                cancelled = true;
            }
        }
        if cancelled {
            self.save_ticket(t, now_ms)?;
        }
        Ok(waiting)
    }

    /// The attempt's running checks killed with their process group and
    /// read back: a stage gate's, or a code review's latest round's.
    /// Checks a previous runner left running are found by the gate's
    /// recorded group and killed the same way. Past `STOP_LIMIT_MS` from
    /// the first kill the group gets SIGKILL and the stop goes on without
    /// reading it back. A gate-only command (a deploy) is never signalled
    /// and reads as gone: callers wait for it with `commands_settled`
    /// first.
    pub(crate) fn stop_gate(
        &mut self,
        t: &mut Ticket,
        a: &Attempt,
        now_ms: u64,
    ) -> Result<GateStop> {
        if a.kind == AttemptKind::GateOnly {
            return Ok(GateStop::Gone);
        }
        let Some(gate) = a.gate.as_ref().filter(|g| g.exit.is_none()) else {
            return Ok(GateStop::Gone);
        };
        let key = match a.rounds.last() {
            Some(round) => checks_key(t, &(a.stage.clone(), a.n), round.n),
            None => gate_key(t, a),
        };
        let (group, head) = (gate.group.clone(), gate.head.clone());
        self.stop_child(t, a, &key, group.as_ref(), &head, Owner::Checks, now_ms)
    }

    /// Every command reviewer of the attempt that may still run stopped
    /// as `stop_gate` stops checks, by its recorded group when a
    /// previous runner left it running. Each gets its TERM and its clock
    /// in the same pass; waiting while any one still runs.
    pub(crate) fn stop_review_commands(
        &mut self,
        t: &mut Ticket,
        a: &Attempt,
        now_ms: u64,
    ) -> Result<GateStop> {
        let key = (a.stage.clone(), a.n);
        let mut waiting = false;
        let mut over = Vec::new();
        for round in &a.rounds {
            for r in &round.reviewers {
                if r.kind != "command" || !r.launched || r.result.is_some() {
                    continue;
                }
                let check_key = reviewer_key(t, &key, round.n, &r.name);
                let owner = Owner::Reviewer {
                    round: round.n,
                    name: &r.name,
                };
                match self.stop_child(
                    t,
                    a,
                    &check_key,
                    r.group.as_ref(),
                    &round.head,
                    owner,
                    now_ms,
                )? {
                    GateStop::Gone => {}
                    GateStop::Waiting => waiting = true,
                    GateStop::OverLimit(s) => over.push(s),
                }
            }
        }
        Ok(if waiting {
            GateStop::Waiting
        } else if over.is_empty() {
            GateStop::Gone
        } else {
            GateStop::OverLimit(over.join("; "))
        })
    }

    /// One check or command reviewer stopped by `key` and read back:
    /// killed if this runner started it, adopted by its recorded group
    /// if a previous runner did, and given SIGKILL past `STOP_LIMIT_MS`
    /// from the first kill.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stop_child(
        &mut self,
        t: &mut Ticket,
        a: &Attempt,
        key: &str,
        group: Option<&CheckGroup>,
        head: &str,
        owner: Owner<'_>,
        now_ms: u64,
    ) -> Result<GateStop> {
        let started = if let Some(&started) = self.stopping.get(key) {
            started
        } else {
            let adopted = match group {
                Some(group) => self.adopt_orphan(t, a, key, group, head, owner, now_ms)?,
                None => None,
            };
            let started = adopted.unwrap_or_else(|| {
                self.git.kill_check(key);
                now_ms
            });
            self.stopping.insert(key.to_owned(), started);
            started
        };
        if self.git.check_gone(key) {
            self.stopping.remove(key);
            return Ok(GateStop::Gone);
        }
        if now_ms.saturating_sub(started) >= STOP_LIMIT_MS {
            self.git.escalate_check(key);
            self.stopping.remove(key);
            log::warn!(
                "ticket {}: {} still running {}s after the kill; sent SIGKILL",
                t.id,
                owner.what(key),
                STOP_LIMIT_MS / 1000
            );
            let clause = match owner {
                Owner::Checks => format!(
                    "its checks ({key}) were still running after {}s",
                    STOP_LIMIT_MS / 1000
                ),
                Owner::Reviewer { name, .. } => format!(
                    "its reviewer {name} ({key}) was still running after {}s",
                    STOP_LIMIT_MS / 1000
                ),
            };
            return Ok(GateStop::OverLimit(clause));
        }
        Ok(GateStop::Waiting)
    }

    /// A check's or command reviewer's recorded group looked up after a
    /// restart: cleared from the record if nothing of ours is left under
    /// it, or killed and recorded as an orphan if it still runs. The time
    /// of the group's first kill when it was killed, so the limit counts
    /// from it across restarts. A leaderless group is killed again only
    /// while that first kill is younger than the limit, which vouches for
    /// it; otherwise it reads as gone and its members are left. A group
    /// under a reused id gets its own entry and the full limit.
    #[allow(clippy::too_many_arguments)]
    fn adopt_orphan(
        &mut self,
        t: &mut Ticket,
        a: &Attempt,
        key: &str,
        group: &CheckGroup,
        head: &str,
        owner: Owner<'_>,
        now_ms: u64,
    ) -> Result<Option<u64>> {
        let first = find_attempt(t, &a.stage, a.n).and_then(|attempt| {
            attempt
                .orphans_killed
                .iter()
                .find(|o| o.pgid == group.pgid && o.leader_started == group.leader_started)
                .map(|o| o.at_ms)
        });
        let vouched = first.is_some_and(|at| now_ms.saturating_sub(at) < STOP_LIMIT_MS);
        match self.git.adopt_check(key, group, vouched) {
            Adopted::Known => Ok(None),
            Adopted::Gone => {
                match owner {
                    Owner::Checks => {
                        if let Some(attempt) = find_attempt_mut(t, &a.stage, a.n)
                            && let Some(run) = &mut attempt.gate
                        {
                            run.group = None;
                        }
                    }
                    Owner::Reviewer { round, name } => {
                        let key = (a.stage.clone(), a.n);
                        if let Some(r) = find_reviewer_mut(t, &key, round, name) {
                            r.group = None;
                        }
                    }
                }
                self.save_ticket(t, now_ms)?;
                Ok(None)
            }
            Adopted::Killed => {
                log::info!(
                    "ticket {}: {} left running by a previous runner (group {}); waiting for it to stop",
                    t.id,
                    owner.what(key),
                    group.pgid
                );
                let Some(attempt) = find_attempt_mut(t, &a.stage, a.n) else {
                    return Ok(Some(now_ms));
                };
                if first.is_none() {
                    attempt.orphans_killed.push(OrphanKill {
                        pgid: group.pgid,
                        leader_started: group.leader_started.clone(),
                        head: head.to_owned(),
                        at_ms: now_ms,
                        reviewer: owner.reviewer().map(str::to_owned),
                    });
                }
                self.save_ticket(t, now_ms)?;
                Ok(Some(first.unwrap_or(now_ms)))
            }
        }
    }

    /// The sessions an attempt owns: its own, or its run's reviewer and
    /// planner clone.
    fn processes_of(&mut self, a: &Attempt) -> Result<Vec<String>> {
        let mut ids: Vec<String> = a.session.iter().cloned().collect();
        for round in &a.rounds {
            ids.extend(round.reviewers.iter().filter_map(|r| r.session.clone()));
            ids.extend(round.implementer.clone());
        }
        if let Some(run) = a.run.clone()
            && let Reply::Workflow { run } = self.ask(Body::Workflow { run })?
        {
            ids.push(run.reviewer);
            ids.extend(run.planner);
        }
        Ok(ids)
    }

    /// Kill every session named that still runs, then read each back.
    /// True when none is running any more.
    pub(crate) fn retire_processes(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        ids: &[String],
        now_ms: u64,
    ) -> Result<bool> {
        let mut all_gone = true;
        for id in ids {
            // Every session's transcript is noted before its liveness
            // is judged, so one that exited long ago still gets its ref.
            let running = match self.ask(Body::Session {
                session: id.clone(),
            })? {
                Reply::Session { session } => {
                    note_transcript(t, id, &session, now_ms);
                    session.liveness == wire::Liveness::Running
                }
                _ => false,
            };
            if !running {
                continue;
            }
            self.send(
                t,
                ps,
                None,
                "kill",
                Body::SessionKill {
                    session: id.clone(),
                },
                now_ms,
            )?;
            if matches!(
                self.ask(Body::Session { session: id.clone() })?,
                Reply::Session { session } if session.liveness == wire::Liveness::Running
            ) {
                all_gone = false;
            }
        }
        Ok(all_gone)
    }

    /// An open attempt with nothing to watch and no launch request on
    /// the books: Dispatch stopped between writing the attempt and
    /// writing the request, so nothing was ever asked of Switchboard.
    fn fail_stranded(&mut self, t: &mut Ticket, ps: &mut ProjectState, now_ms: u64) -> Result<()> {
        let stranded: Vec<(String, u32)> = t
            .attempts
            .iter()
            // A gate-only attempt launches nothing, so it has nothing
            // to be stranded without.
            .filter(|a| {
                a.is_open() && !matches!(a.kind, AttemptKind::GateOnly | AttemptKind::Review)
            })
            .filter(|a| a.session.is_none() && a.run.is_none())
            .filter(|a| !launch_unreplied(t, &(a.stage.clone(), a.n)))
            .map(|a| (a.stage.clone(), a.n))
            .collect();
        for (stage, n) in stranded {
            self.fail_attempt(t, ps, &stage, n, "its launch was never recorded", now_ms)?;
        }
        Ok(())
    }

    // --- decisions

    /// A pending decision, made once per stage, name and attempt.
    pub(crate) fn ensure_decision(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        ask: Ask<'_>,
        now_ms: u64,
    ) -> Result<()> {
        if pending_decision(t, ask.stage, ask.name, ask.attempt.as_ref()) {
            return Ok(());
        }
        let d = new_decision(t, ask, now_ms);
        log::info!(
            "ticket {} decision {} ({}): {}",
            t.id,
            d.id,
            d.name,
            d.question
        );
        // What the session is told, taken before the push moves `d`.
        let Decision {
            id,
            name,
            question,
            options,
            ..
        } = &d;
        let notes = format!(
            "Dispatch ticket {} needs a decision ({id}): {question}\nAnswer with: dispatch decide {} {id} <{}>",
            t.id,
            t.id,
            options.join("|")
        );
        let waiting = format!("decision {id}: {name}");
        t.decisions.push(d);
        self.save_ticket(t, now_ms)?;
        // The ticket's current session shows it, so the badge and the
        // rail count it.
        if let Some(session) = t.current_session().cloned() {
            self.send(
                t,
                ps,
                None,
                "notes",
                Body::SessionNotes {
                    session: session.clone(),
                    text: notes,
                },
                now_ms,
            )?;
            self.send(
                t,
                ps,
                None,
                "waiting",
                Body::SessionWaiting {
                    session,
                    on: true,
                    reason: waiting,
                },
                now_ms,
            )?;
        }
        Ok(())
    }

    /// The same attempt, its checks again: the agent's work stands and
    /// the gate starts over on the next poll, no agent launched.
    fn check_again(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        if let Some(a) =
            attempt.and_then(|(s, n)| t.attempts.iter_mut().find(|a| &a.stage == s && a.n == *n))
        {
            a.state = AttemptState::Running;
            a.gate = None;
            a.ended_ms = None;
            log::info!("ticket {} {}/{} checks again", t.id, a.stage, a.context);
        }
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// A fix commit that went outside the reviewed files, kept: the
    /// attempt runs again from its last round, which reads as fixed at
    /// the commit, so the checks run at it next. The files stay on the
    /// round as the record of what was accepted.
    fn accept_fix(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        if let Some(a) =
            attempt.and_then(|(s, n)| t.attempts.iter_mut().find(|a| &a.stage == s && a.n == *n))
            && let Some(r) = a.rounds.last_mut().filter(|r| r.failed_at_scope())
        {
            r.state = RoundState::Fixed;
            r.ended_ms = None;
            a.state = AttemptState::Running;
            a.gate = None;
            a.ended_ms = None;
            log::info!(
                "ticket {} {}/{} fix outside the reviewed files accepted; checks next",
                t.id,
                a.stage,
                a.context
            );
        }
        if let Some(key) = attempt {
            self.keep_accepted_pictures(t, key);
        }
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// Clear the waiting marks decisions put on sessions, once none is
    /// pending: every session still marked in the ledger, which need not
    /// be the ticket's current one (another lane may have launched since).
    /// A replay still unanswered holds the rest back; `step` calls this
    /// again on every pass while `marks_unsettled`.
    pub(crate) fn unmark(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        now_ms: u64,
    ) -> Result<()> {
        if t.pending_decisions().is_empty() {
            self.clear_marks(t, ps, now_ms)?;
        }
        Ok(())
    }

    /// Clear one named session's waiting mark.
    fn unmark_session(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        session: String,
        now_ms: u64,
    ) -> Result<()> {
        self.send(
            t,
            ps,
            None,
            "waiting",
            Body::SessionWaiting {
                session,
                on: false,
                reason: String::new(),
            },
            now_ms,
        )?;
        Ok(())
    }

    /// Every decision on the ticket that is still open withdrawn in
    /// memory; the caller's next save writes it. True if there was one.
    /// Open means pending, answered and not yet acted on, or an answer
    /// acted on whose replacement has not launched: a `rerun` whose
    /// attempt is still the latest in its context, so `may_rerun` would
    /// launch on it, or a human gate's send-back, whose note is still on
    /// `t.rework` (`start_agent` takes it off only with the attempt that
    /// carries it), so `sent_back` would launch on it. Kept, either
    /// would launch on the resume and keep its context from being asked
    /// afresh. A withdrawn note is not lost: the sent-back attempt's
    /// cancellation reason quotes it, the resume's `rerun` question
    /// quotes that reason, and a `rerun` answer to it puts the note back
    /// (`rerun_note`).
    ///
    /// With `keep_stuck`, a `stuck` question, pending or answered and not
    /// yet acted on, is left: parking itself waits on it, and reads its
    /// answer. The intent to park passes false, so a `stuck` asked while
    /// the ticket was active is withdrawn with the rest and asked afresh.
    fn withdraw_open_decisions(t: &mut Ticket, keep_stuck: bool) -> bool {
        let unlaunched: Vec<bool> = t
            .decisions
            .iter()
            .map(|d| authorises_unlaunched_rerun(t, d))
            .collect();
        let mut withdrawn = false;
        for (d, unlaunched) in t.decisions.iter_mut().zip(unlaunched) {
            if keep_stuck && d.name == STUCK {
                continue;
            }
            if d.pending() || d.unacted_answer().is_some() || unlaunched {
                d.state = DecisionState::Cancelled;
                withdrawn = true;
            }
        }
        if !t.rework.is_empty() {
            t.rework.clear();
            withdrawn = true;
        }
        withdrawn
    }

    /// Resolve every `session.waiting` whose reply never came, in ledger
    /// order and under its own operation id (or settle it unsent when a
    /// later request for its session replaced it), and only then send
    /// `on: false` to each session whose last waiting request turned its
    /// mark on. True once every waiting request on the ledger that can be
    /// sent again is resolved and no session's last one is `on: true`,
    /// or there never was one.
    ///
    /// Only waiting requests are recovered here: recovering a lost
    /// creation can fail an attempt and ask a new question, which a
    /// parking ticket must not do. The rest wait for `step`'s recovery
    /// or startup's.
    ///
    /// One recorded without its body cannot be sent again or say which
    /// session it marked, so it is left alone rather than waited on.
    fn clear_marks(&mut self, t: &mut Ticket, ps: &mut ProjectState, now_ms: u64) -> Result<bool> {
        let unanswered = unanswered_waiting(t);
        let replayed = !unanswered.is_empty();
        let mut resolved = true;
        for i in unanswered {
            // Sent again, or settled unsent when a later request for
            // its session replaced it (`superseded`).
            self.recover_one(t, ps, i, now_ms)?;
            // Later requests wait for this one, so an older `on: true`
            // cannot land after the unmark.
            if t.ledger[i].unresolved() {
                resolved = false;
                break;
            }
        }
        if replayed {
            self.save_ticket(t, now_ms)?;
        }
        if !resolved {
            return Ok(false);
        }
        // The session a mark was put on is the one unmarked, even if a
        // later attempt has a session of its own.
        for session in still_marked(t) {
            self.unmark_session(t, ps, session, now_ms)?;
        }
        Ok(still_marked(t).is_empty())
    }

    /// Every answer not yet acted on.
    // One match over the answers, an arm each.
    #[allow(clippy::too_many_lines)]
    fn act_on_answers(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        now_ms: u64,
    ) -> Result<()> {
        // A `stuck` answer is read by the stop it is about.
        let answered: Vec<Answered> = t
            .decisions
            .iter()
            .enumerate()
            .filter(|(_, d)| d.name != STUCK)
            .filter_map(|(i, d)| {
                d.unacted_answer()
                    .map(|a| (i, d.name.clone(), a.to_owned(), d.attempt.clone()))
            })
            .collect();
        for (i, name, answer, attempt) in answered {
            let held = held_attempt(t, p, attempt.as_ref());
            // The acted mark is set in memory here and reaches disk with
            // the action's own first write (the parking state, the ledger
            // entry, the lane record), never before it: an answer is
            // either still unacted or its intent is durable. The
            // exceptions are `marked_by_its_action`.
            if !marked_by_its_action(&name, &answer, held)
                && let DecisionState::Answered { acted, .. } = &mut t.decisions[i].state
            {
                *acted = true;
            }
            match (name.as_str(), answer.as_str()) {
                ("lanes", lanes) => {
                    self.choose_lanes(t, ps, p, &lane_names(lanes), now_ms)?;
                    // The investigator the question marked is no longer
                    // the current session once the lanes launch.
                    self.unmark(t, ps, now_ms)?;
                }
                ("finalize", "finalize") | ("paused", "continue") => {
                    if let Some(run) = attempt
                        .as_ref()
                        .and_then(|(s, n)| find_attempt(t, s, *n))
                        .and_then(|a| a.run.clone())
                    {
                        let body = if answer == "finalize" {
                            Body::WorkflowFinalize { run }
                        } else {
                            Body::WorkflowContinue { run }
                        };
                        self.send(t, ps, attempt.clone(), &answer, body, now_ms)?;
                    }
                    self.unmark(t, ps, now_ms)?;
                }
                ("finalize", "revise") => {
                    self.revise(t, ps, p, i, attempt.as_ref(), now_ms)?;
                    self.unmark(t, ps, now_ms)?;
                }
                ("rerun", "check") => {
                    self.check_again(t, ps, attempt.as_ref(), now_ms)?;
                }
                ("rerun", "keep") => self.keep_history(t, ps, p, attempt.as_ref(), now_ms)?,
                ("rerun", "accept") => self.accept_fix(t, ps, attempt.as_ref(), now_ms)?,
                ("pr", "recheck") => recheck_pr(t, attempt.as_ref()),
                (REFRESH, "recheck") => t.refreshed_stage = None,
                (crate::base::BASE, "recheck") => base_recheck(t, attempt.as_ref()),
                (crate::base::BASE, "move") => base_move(t, p),
                (crate::base::BASE, "keep") => self.base_keep(t, p),
                (_, "recheck") if watches_merge(p, attempt.as_ref()) => {
                    self.merge_recheck(t, ps, p, &name, attempt.as_ref(), now_ms)?;
                }
                ("review-code" | "review-cap" | RESOLUTION, "fix" | "accept" | "more") => {
                    let note = answered_note(&t.decisions[i]);
                    let note = note.as_deref();
                    self.review_answer(t, ps, &name, &answer, note, attempt.as_ref(), now_ms)?;
                }
                ("message", "accept" | "rewrite") => {
                    self.message_answer(t, ps, &answer, attempt.as_ref(), now_ms)?;
                }
                (_, "proceed") if held => {
                    self.proceed_held(t, ps, p, attempt.as_ref(), now_ms)?;
                }
                (_, "proceed" | "done") => {
                    self.pass_human_gate(t, ps, p, attempt.as_ref(), now_ms)?;
                }
                (name, "rerun") if name != "rerun" => {
                    let note = answered_note(&t.decisions[i]);
                    if held {
                        self.rerun_held(t, ps, i, name, attempt.as_ref(), note, now_ms)?;
                    } else {
                        self.send_back(t, ps, p, name, attempt.as_ref(), note, now_ms)?;
                    }
                }
                // The held stage's poll relaunches, where the tree is
                // known, and marks the answer acted with the launch.
                (_, RELAUNCH) if held => continue,
                ("rerun", "rerun") => {
                    let note = rerun_note(t, p, i);
                    if !self.retire_replaced(t, ps, i, attempt.as_ref(), note, now_ms)? {
                        continue;
                    }
                }
                // The cut reads this answer from the record, later on
                // this same pass, and marks it acted once it is used.
                ("branch", "reuse" | "fresh") => continue,
                (SERVICE, "retry") => self.retry_services(t, ps, p, now_ms)?,
                (_, "park") => self.park_by_answer(t, ps, i, now_ms)?,
                (name, other) => {
                    self.park(
                        t,
                        ps,
                        &format!("decision {name}: answer {other:?} is not one Dispatch knows"),
                        now_ms,
                    )?;
                }
            }
            // Arms that wrote nothing still need the mark on disk.
            self.save_ticket(t, now_ms)?;
            if !t.active() {
                break;
            }
        }
        Ok(())
    }

    /// Decision `i`'s `park` answer acted on: the acted mark is set in
    /// memory and reaches disk with the parking state. `act_on_answers`
    /// has set it already; the mark here is for `ask_again_unslotted`,
    /// which acts on a `park` answer outside that loop.
    fn park_by_answer(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        i: usize,
        now_ms: u64,
    ) -> Result<()> {
        if let DecisionState::Answered { acted, .. } = &mut t.decisions[i].state {
            *acted = true;
        }
        let name = t.decisions[i].name.clone();
        self.park(t, ps, &format!("parked by hand at decision {name}"), now_ms)
    }

    /// A rerun's replaced attempt is retired first, so an old and a new
    /// attempt never run together; still alive, the answer stays
    /// unacted for the next pass (false). A gate-only command lost to a
    /// runner restart counts as alive while its group runs. Gone, the
    /// answer is acted, and a `note` for the replacement's prompt goes
    /// onto `t.rework` in the same write, so the launch `may_rerun`
    /// allows carries it.
    fn retire_replaced(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        decision: usize,
        attempt: Option<&(String, u32)>,
        note: Option<(String, String)>,
        now_ms: u64,
    ) -> Result<bool> {
        if let Some(a) = attempt.and_then(|(s, n)| find_attempt(t, s, *n)).cloned() {
            let mine = self.processes_of(&a)?;
            if !self.retire_processes(t, ps, &mine, now_ms)? {
                return Ok(false);
            }
            if a.kind == AttemptKind::GateOnly && !self.lost_command_settled(t, &a, now_ms)? {
                return Ok(false);
            }
        }
        if let DecisionState::Answered { acted, .. } = &mut t.decisions[decision].state {
            *acted = true;
        }
        if let Some((key, note)) = note {
            t.rework.insert(key, note);
        }
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)?;
        Ok(true)
    }

    // --- lanes

    /// Cut the ticket's tree, then every lane inside it: the tree is a
    /// worktree of Dispatch's clone of the project repository; a lane
    /// with a repository of its own is a worktree of Dispatch's clone of
    /// that, at the lane's path in the tree; any other lane is a path in
    /// the tree. Setups wait for the first agent in the lane.
    ///
    /// Every clone is fetched and surveyed before anything is cut. A
    /// branch of the ticket's name left by an earlier, closed ticket is
    /// deleted when it has nothing beyond its start, and asked about
    /// (`reuse | fresh | park`) when it has commits, with the cut held
    /// until the question is answered.
    fn cut_trees(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        now_ms: u64,
    ) -> Result<()> {
        let Some(ToCut { tree, lanes, todo }) = self.to_cut(t, p)? else {
            return Ok(());
        };
        // Every clone is made before anything is fetched: were the clones
        // made in `survey`, every context before the one cloning would be
        // fetched each pass, under the lock, for the whole clone.
        if !self.clone_uncut(t, ps, &todo, now_ms)? {
            return Ok(());
        }
        let Some(moved) = self.survey(t, ps, &todo, now_ms)? else {
            return Ok(());
        };
        let Some(existing) = self.branch_answer(t, ps, &todo, &moved, now_ms)? else {
            return Ok(());
        };

        let mut todo = todo.into_iter().zip(existing);
        if t.tree.is_none() {
            let (u, existing) = todo.next().expect("the tree is first when uncut");
            if !self.cut(t, ps, &u, existing, now_ms)? {
                return Ok(());
            }
            t.tree = Some(u.dir);
            self.save_ticket(t, now_ms)?;
        }
        for LaneCut { index, pr, branch } in lanes {
            let lane = &p.lanes[index];
            let dir = tree.join(&lane.path);
            if lane.repo.is_some() {
                let (u, existing) = todo
                    .next()
                    .expect("`uncut` lists every lane with a repository");
                if !self.cut(t, ps, &u, existing, now_ms)? {
                    return Ok(());
                }
            } else if !dir.is_dir() {
                return self.park(
                    t,
                    ps,
                    &format!("lane {}: {} is not in the tree", lane.name, dir.display()),
                    now_ms,
                );
            }
            let base_sha = self.lane_base_sha(t, p, lane, pr.as_ref(), &branch);
            t.lanes.push(LaneRecord {
                name: lane.name.clone(),
                worktree: dir,
                branch,
                project: None,
                chosen: p.lanes.len() == 1 || pr.is_some(),
                setup_done: false,
                base_sha,
                refreshed: None,
                pushed: None,
                conflict: None,
                removed: false,
            });
            self.save_ticket(t, now_ms)?;
        }
        // The `branch` answer is spent once every context is cut. A cut
        // that parked first left it unacted, and the parking withdrew
        // it, so a resume asks again rather than repeat what failed.
        if let Some(d) = latest_branch_decision(t)
            && let DecisionState::Answered { acted, .. } = &mut d.state
            && !*acted
        {
            *acted = true;
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// The ticket's tree, its lanes to cut and the contexts `cut_trees`
    /// has yet to make; `None` when its project has no repository or a
    /// pending `branch` question holds the cut whole, so a waiting
    /// ticket does not fetch every clone on every pass.
    fn to_cut(&self, t: &Ticket, p: &Pipeline) -> Result<Option<ToCut>> {
        let Some(url) = p.project.repo.clone() else {
            return Ok(None);
        };
        if t.decisions
            .iter()
            .any(|d| d.pending() && d.stage == CUT && d.name == "branch")
        {
            return Ok(None);
        }
        let tree = t
            .tree
            .clone()
            .unwrap_or_else(|| self.worktree_root(p).join(&t.id));
        let lanes = lanes_to_cut(t, p)?;
        let todo = self.uncut(t, p, &url, &tree, &lanes)?;
        Ok(Some(ToCut { tree, lanes, todo }))
    }

    /// Each context's clone asked for in order, one at a time: true once
    /// all are complete. A clone still running ends the call, and is
    /// asked about again next pass; a clone that failed parks the
    /// ticket (false, the ticket no longer active).
    fn clone_uncut(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        todo: &[Uncut],
        now_ms: u64,
    ) -> Result<bool> {
        for u in todo {
            let job = self.data.clone_job_dir(&u.clone);
            match self.git.ensure_clone(&u.url, &u.clone, &job) {
                Ok(CloneState::Ready) => {}
                Ok(CloneState::Waiting) => return Ok(false),
                Err(e) => {
                    self.park(
                        t,
                        ps,
                        &format!("{}: could not clone {}: {e:#}", u.what, u.url),
                        now_ms,
                    )?;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// A ticket with trees still to cut that cannot take a step keeps
    /// its clones moving: one whose job directory is there is taken up,
    /// the next context's clone started, a failure parked. Nothing is
    /// fetched, surveyed or cut; the cut keeps today's limits.
    fn poll_clones(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        now_ms: u64,
    ) -> Result<()> {
        if !trees_uncut(t, p) {
            return Ok(());
        }
        let Some(ToCut { todo, .. }) = self.to_cut(t, p)? else {
            return Ok(());
        };
        if todo
            .iter()
            .any(|u| self.data.clone_job_dir(&u.clone).exists())
        {
            self.clone_uncut(t, ps, &todo, now_ms)?;
        }
        Ok(())
    }

    /// What each of `cut_contexts` needs to be made, in its order.
    fn uncut(
        &self,
        t: &Ticket,
        p: &Pipeline,
        url: &str,
        tree: &Path,
        lanes: &[LaneCut],
    ) -> Result<Vec<Uncut>> {
        cut_contexts(&self.data, t, p, lanes)
            .into_iter()
            .map(|CutContext { what, clone, lane }| {
                let Some((l, url)) = lane else {
                    let pr = tree_pr(t, p).cloned();
                    let base = t.bases.get(crate::base::ROOT).cloned();
                    return Ok(Uncut {
                        what,
                        url: url.to_owned(),
                        clone,
                        remote: p.project.remote.clone(),
                        dir: tree.to_path_buf(),
                        branch: tree_branch(t, p, pr.as_ref())?,
                        start: crate::base::tree_start(t, p),
                        extra: pr.as_ref().and_then(|pr| extra_remote(p, None, pr)),
                        pr,
                        commit_pin: base.as_ref().is_some_and(|b| !b.follows()),
                        base: base.filter(crate::ticket::TicketBase::follows),
                    });
                };
                let lane = &p.lanes[l.index];
                let base = crate::base::recorded(t, lane).cloned();
                Ok(Uncut {
                    what,
                    url: url.to_owned(),
                    clone,
                    start: crate::base::lane_start(t, p, lane),
                    remote: p.lane_remote(lane).to_owned(),
                    dir: tree.join(&lane.path),
                    branch: l.branch.clone(),
                    extra: l.pr.as_ref().and_then(|pr| extra_remote(p, Some(lane), pr)),
                    pr: l.pr.clone(),
                    // A lane under a pull request is cut at the request's
                    // branch, so its `base` is not what it is cut from.
                    commit_pin: l.pr.is_none()
                        && base
                            .as_ref()
                            .map_or(p.lane_pin(lane).is_some(), |b| !b.follows()),
                    base: base.filter(crate::ticket::TicketBase::follows),
                })
            })
            .collect()
    }

    /// Every context's clone fetched, then looked at for a branch of
    /// its name an earlier ticket left: one with nothing beyond its start
    /// is deleted, and one with commits is returned with how many (its
    /// index in `todo`). `None` when the ticket was parked instead.
    fn survey(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        todo: &[Uncut],
        now_ms: u64,
    ) -> Result<Option<Vec<(usize, u64)>>> {
        let mut moved: Vec<(usize, u64)> = Vec::new();
        for (i, u) in todo.iter().enumerate() {
            if !self.prepare(t, ps, u, now_ms)? {
                return Ok(None);
            }
            // A directory already at a context's place is adopted by
            // `cut`, and a pull request's branch is reset by `-B`, so
            // neither is surveyed.
            if u.pr.is_some() || u.dir.exists() {
                continue;
            }
            match self.clear_kept(&t.id, u) {
                Ok(Some(n)) => moved.push((i, n)),
                Ok(None) => {}
                Err(e) => {
                    self.park(
                        t,
                        ps,
                        &format!(
                            "{}: could not clear the kept branch {} in {}: {e:#}",
                            u.what,
                            u.branch,
                            u.clone.display()
                        ),
                        now_ms,
                    )?;
                    return Ok(None);
                }
            }
        }
        Ok(Some(moved))
    }

    /// A context's branch left by an earlier ticket: deleted when it has
    /// nothing beyond its start (`None`, as when there is none), else
    /// how many commits it has.
    fn clear_kept(&mut self, ticket: &str, u: &Uncut) -> Result<Option<u64>> {
        if !self.git.branch_exists(&u.clone, &u.branch)? {
            return Ok(None);
        }
        let n = self.git.branch_ahead(&u.clone, &u.branch, &u.start)?;
        if n > 0 {
            return Ok(Some(n));
        }
        self.git.delete_branch(&u.clone, &u.branch)?;
        log::info!(
            "ticket {ticket} {}: deleted the kept branch {} with nothing beyond {}",
            u.what,
            u.branch,
            u.start
        );
        Ok(None)
    }

    /// What the cut does with each context's branch, by the answer to
    /// the latest `branch` decision: one answer covers every context
    /// with commits (`moved`), and the rest are cut as usual. With no
    /// answer to go by (none yet, a `park`, or one a parking withdrew),
    /// the question is asked and `None` holds the cut, as it does when
    /// the ticket was parked instead.
    fn branch_answer(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        todo: &[Uncut],
        moved: &[(usize, u64)],
        now_ms: u64,
    ) -> Result<Option<Vec<Option<Existing>>>> {
        let mut existing: Vec<Option<Existing>> = vec![None; todo.len()];
        if moved.is_empty() {
            return Ok(Some(existing));
        }
        let answer = latest_branch_decision(t)
            .and_then(|d| d.unacted_answer().map(|a| (a.to_owned(), d.made_ms)));
        match answer {
            Some((a, _)) if a == "reuse" => {
                for &(i, _) in moved {
                    existing[i] = Some(Existing::Reuse);
                }
            }
            Some((a, asked_ms)) if a == "fresh" => {
                let Some(to) = self.free_name(t, ps, todo, moved, asked_ms, now_ms)? else {
                    return Ok(None);
                };
                for &(i, _) in moved {
                    existing[i] = Some(Existing::Fresh(to.clone()));
                }
            }
            _ => {
                let Some(fresh_to) = self.free_name(t, ps, todo, moved, now_ms, now_ms)? else {
                    return Ok(None);
                };
                let named: Vec<(&str, &Path, u64)> = moved
                    .iter()
                    .map(|&(i, n)| (todo[i].what.as_str(), todo[i].clone.as_path(), n))
                    .collect();
                let question = branch_question(&todo[moved[0].0].branch, &named, &fresh_to);
                self.ensure_decision(
                    t,
                    ps,
                    Ask {
                        stage: CUT,
                        name: "branch",
                        kind: DecisionKind::Permission,
                        question,
                        options: &["reuse", "fresh", "park"],
                        recommendation: None,
                        attempt: None,
                    },
                    now_ms,
                )?;
                return Ok(None);
            }
        }
        Ok(Some(existing))
    }

    /// The first of `<branch>.closed-<yyyymmdd>`, `…-2`, `…-3`, … that
    /// no clone in `moved` has, the date that of `ms`: each kept branch
    /// with commits is renamed there to make way for a fresh one, under
    /// the one name the question gave. The suffix covers a second close
    /// on the same day. `None` when a clone's branches could not be read
    /// and the ticket was parked instead.
    fn free_name(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        todo: &[Uncut],
        moved: &[(usize, u64)],
        ms: u64,
        now_ms: u64,
    ) -> Result<Option<String>> {
        let stem = format!("{}.closed-{}", todo[moved[0].0].branch, yyyymmdd(ms));
        let mut name = stem.clone();
        let mut n = 1;
        loop {
            let mut taken = false;
            for &(i, _) in moved {
                let clone = &todo[i].clone;
                match self.git.branch_exists(clone, &name) {
                    Ok(exists) => taken |= exists,
                    Err(e) => {
                        self.park(
                            t,
                            ps,
                            &format!(
                                "{}: could not read the branches in {}: {e:#}",
                                todo[i].what,
                                clone.display()
                            ),
                            now_ms,
                        )?;
                        return Ok(None);
                    }
                }
            }
            if !taken {
                return Ok(Some(name));
            }
            n += 1;
            name = format!("{stem}-{n}");
        }
    }

    /// The commit a lane is cut from, resolved at the cut: what a code
    /// review diffs against however far the remote moves later. Only a
    /// refresh that brings the lane onto a newer base moves it. A branch
    /// reused with commits of its own is based where it forked from
    /// `start`, so a review does not show upstream work as reverted.
    fn lane_base_sha(
        &self,
        t: &Ticket,
        p: &Pipeline,
        lane: &Lane,
        pr: Option<&PullRequestSource>,
        branch: &str,
    ) -> Option<String> {
        // A pull request's base is the branch it targets on its own
        // remote, where its branch forked from it: what its reviewers
        // see is what the pull request shows.
        if let Some(pr) = pr {
            let clone = self.lane_clone(p, lane);
            return self
                .git
                .merge_base(&clone, &format!("{}/{}", pr.remote, pr.base), pr.local())
                .ok();
        }
        let (clone, _, start) = self.ticket_base_ref(t, p, lane);
        if self
            .git
            .branch_ahead(&clone, branch, &start)
            .is_ok_and(|n| n > 0)
        {
            return self.git.merge_base(&clone, &start, branch).ok();
        }
        self.git.rev_parse(&clone, &start).ok()
    }

    /// The pull requests' branches brought up to what the remote has,
    /// before the user is asked about them. A branch that no longer
    /// fast-forwards (a force push) parks the ticket, since what was
    /// looked at is gone. Every lane is fetched, so a sync a resume or a
    /// rerun asked for is done.
    fn refresh_pull_requests(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &str,
        now_ms: u64,
    ) -> Result<()> {
        for i in 0..t.source.pull_requests.len() {
            if self.advance_pull_request(t, ps, p, i, stage, now_ms)? == Advance::Parked {
                return Ok(());
            }
        }
        if t.pr_sync_due {
            t.pr_sync_due = false;
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// A pull-request ticket's branches brought up to their pull
    /// requests before a stage starts, once after a resume, a `rerun`
    /// answer or a restart (`Ticket::pr_sync_due`). A human gate does it
    /// as it opens; an external gate reads the provider by number and a
    /// merge watch may have lost its branch, so it only drops the flag.
    /// A lane with an attempt open is left for a later pass: a command
    /// gate fails, and a review round parks, when the tree moves under
    /// it.
    fn sync_pull_requests(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<()> {
        if !t.pr_sync_due {
            return Ok(());
        }
        match &stage.gate {
            // The gate's own opening refreshes, but only when it has no
            // attempt open; one that is open has been through it.
            Some(Gate::Human { .. }) if stage.kind() == StageKind::GateOnly => {
                if t.attempts_of(&stage.name).any(Attempt::is_open) {
                    t.pr_sync_due = false;
                    return self.save_ticket(t, now_ms);
                }
                return Ok(());
            }
            Some(Gate::External { check, .. }) if check == "pr-checks" || check == "pr-merged" => {
                t.pr_sync_due = false;
                return self.save_ticket(t, now_ms);
            }
            _ => {}
        }
        let mut waiting = false;
        for i in 0..t.source.pull_requests.len() {
            let lane = &t.source.pull_requests[i].lane;
            // An attempt in the root or the joined context spans every
            // lane.
            let busy = t.attempts.iter().any(|a| {
                a.is_open() && (a.context == *lane || !t.lanes.iter().any(|l| l.name == a.context))
            });
            if busy {
                waiting = true;
                continue;
            }
            if self.advance_pull_request(t, ps, p, i, &stage.name, now_ms)? == Advance::Parked {
                return Ok(());
            }
        }
        if !waiting {
            t.pr_sync_due = false;
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// One pull request's lane fetched and, when the remote has new
    /// commits on top of it, fast-forwarded to them, the move recorded
    /// before `stage` starts. What the fetch found is kept as `seen`.
    /// A rewritten branch, or new commits over a tree that is not
    /// clean, parks the ticket with both heads named; a rewrite already
    /// seen by the fetch before it is one the owner resumed past, so
    /// the lane stays where it is.
    fn advance_pull_request(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        i: usize,
        stage: &str,
        now_ms: u64,
    ) -> Result<Advance> {
        let pr = t.source.pull_requests[i].clone();
        let Some(lane) = p.lane(&pr.lane) else {
            return Ok(Advance::Same);
        };
        let Some(record) = t.lanes.iter().find(|l| l.name == pr.lane) else {
            return Ok(Advance::Same);
        };
        let clone = self.lane_clone(p, lane);
        let extra = extra_remote(p, Some(lane), &pr);
        let worktree = record.worktree.clone();
        if let Err(e) = self.fetch_pull_request(&clone, &pr, extra) {
            let why = format!(
                "lane {}: could not fetch {} in {}: {e:#}",
                pr.lane,
                pr.remote,
                clone.display()
            );
            return self.park_lane(t, ps, &why, now_ms);
        }
        let target = format!("{}/{}", pr.remote, pr.local());
        let to = match self.git.rev_parse(&worktree, &target) {
            Ok(to) => to,
            Err(e) => {
                let why = format!(
                    "lane {}: PR #{} branch {} is not on {} any more: {e:#}",
                    pr.lane, pr.number, pr.branch, pr.remote
                );
                return self.park_lane(t, ps, &why, now_ms);
            }
        };
        let from = self.git.head(&worktree)?;
        let prior = t.source.pull_requests[i].seen.replace(HeadReading {
            head: to.clone(),
            at_ms: now_ms,
        });
        // `merge-base` is the older of two commits on one line of
        // history: `from` when the remote is ahead, `to` when the lane
        // is (a commit made here, not yet pushed). Unrelated histories
        // have none, a rewrite neither.
        let base = if from == to {
            None
        } else {
            self.git.merge_base(&worktree, &from, &to).ok()
        };
        if from == to || base.as_deref() == Some(to.as_str()) {
            self.save_ticket(t, now_ms)?;
            return Ok(Advance::Same);
        }
        if base.as_deref() != Some(from.as_str()) {
            if prior.is_some_and(|seen| seen.head == to) {
                self.save_ticket(t, now_ms)?;
                return Ok(Advance::Same);
            }
            let why = format!(
                "lane {}: PR #{} branch {} was rewritten (a force push?): the ticket is at {from}, the remote is at {to}",
                pr.lane, pr.number, pr.branch
            );
            return self.park_lane(t, ps, &why, now_ms);
        }
        if !self.tree_clean(t, p, &worktree, Some(&pr.lane))? {
            let why = format!(
                "lane {}: PR #{} has new commits ({from} to {to}) but the tree at {} is not clean, so the branch was not moved",
                pr.lane,
                pr.number,
                worktree.display()
            );
            return self.park_lane(t, ps, &why, now_ms);
        }
        let argv = ["git", "merge", "--ff-only", &target].map(str::to_owned);
        if let Err(e) = self.git.run(&worktree, &argv, &[]) {
            let why = format!(
                "lane {}: PR #{} has new commits ({from} to {to}) but `git merge --ff-only {target}` failed in {}: {e:#}",
                pr.lane,
                pr.number,
                worktree.display()
            );
            return self.park_lane(t, ps, &why, now_ms);
        }
        if self.git.head(&worktree).ok().as_deref() != Some(to.as_str()) {
            let why = format!(
                "lane {}: PR #{} has new commits ({from} to {to}) but the branch at {} did not land on {to} after the merge",
                pr.lane,
                pr.number,
                worktree.display()
            );
            return self.park_lane(t, ps, &why, now_ms);
        }
        t.source.pull_requests[i].moves.push(HeadMove {
            stage: stage.to_owned(),
            from: from.clone(),
            to: to.clone(),
            at_ms: now_ms,
        });
        log::info!(
            "ticket {} lane {}: PR #{} moved {from} to {to} before {stage}",
            t.id,
            pr.lane,
            pr.number
        );
        self.save_ticket(t, now_ms)?;
        Ok(Advance::Moved)
    }

    /// `park` for a lane's sync, which answers `Parked`; `seen` is
    /// saved by the park, so a resume past a rewrite finds it.
    fn park_lane(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        why: &str,
        now_ms: u64,
    ) -> Result<Advance> {
        self.park(t, ps, why, now_ms).map(|()| Advance::Parked)
    }

    /// What the clone needs of a pull request: its remote pointed at
    /// the mirror when it is one, fetched, and on GitHub the pull ref
    /// itself.
    fn fetch_pull_request(
        &mut self,
        clone: &Path,
        pr: &PullRequestSource,
        extra: Option<(String, String)>,
    ) -> Result<()> {
        if let Some((name, url)) = extra {
            self.git.ensure_remote(clone, &name, &url)?;
        }
        self.git.fetch(clone, &pr.remote)?;
        if pr.provider == "github" {
            self.git.fetch_pull(clone, &pr.remote, pr.number)?;
        }
        Ok(())
    }

    /// A context's clone, already made by `clone_uncut`, fetched (with a
    /// pull request, its branch fetched), so a cut starts from what the
    /// remote has now. False when the ticket was parked instead.
    fn prepare(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        u: &Uncut,
        now_ms: u64,
    ) -> Result<bool> {
        let Uncut {
            what,
            clone,
            remote,
            pr,
            extra,
            start,
            commit_pin,
            base,
            ..
        } = u;
        let fetched = match pr {
            Some(pr) => self.fetch_pull_request(clone, pr, extra.clone()),
            None => self.git.fetch(clone, remote),
        };
        let remote = pr.as_ref().map_or(remote, |pr| &pr.remote);
        if let Err(e) = fetched {
            self.park(
                t,
                ps,
                &format!(
                    "{what}: could not fetch {remote} in {}: {e:#}",
                    clone.display()
                ),
                now_ms,
            )?;
            return Ok(false);
        }
        // A pinned commit comes with the plain fetch when a branch of
        // the remote holds it; one the clone still cannot read is not
        // guessed at.
        if *commit_pin && self.git.rev_parse(clone, start).is_err() {
            self.park(
                t,
                ps,
                &format!(
                    "{what}: base {start} is not a branch of {remote} and not a commit in {}",
                    clone.display()
                ),
                now_ms,
            )?;
            return Ok(false);
        }
        if let Some(base) = base
            && let Some(why) = self.base_unfit(u, base)
        {
            self.park(t, ps, &format!("{what}: {why}"), now_ms)?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Why a context cannot be cut at the branch or pull request `take
    /// --base` named, read after the fetch: the branch is not on the
    /// remote, or a pull request's head is not that branch's (a fork's
    /// pull request, or one that moved since); `None` when it can.
    fn base_unfit(&self, u: &Uncut, base: &crate::ticket::TicketBase) -> Option<String> {
        let Ok(at) = self.git.rev_parse(&u.clone, &u.start) else {
            return Some(format!(
                "base {} is not a branch of {} in {}; push it, then resume",
                base.name,
                u.remote,
                u.clone.display()
            ));
        };
        let number = base.pr?;
        let (provider, repo) = provider_repo(&u.url)?;
        match self.prs_for(provider).by_number(&repo, number) {
            Ok(pr) if same_commit(&pr.head, &at) => None,
            Ok(pr) => Some(format!(
                "base PR #{number} is at {} but {} is at {}: its branch is not on the lane's own remote (a fork's pull request) or moved since the fetch; take it on a branch of {} instead",
                crate::events::short(&pr.head),
                u.start,
                crate::events::short(&at),
                u.remote
            )),
            Err(e) => Some(format!("base PR #{number} could not be read: {e:#}")),
        }
    }

    /// One worktree, its clone already prepared: cut from `start` on
    /// its branch at its directory, or adopted when git says it is
    /// already that. With a pull request, the worktree is that pull
    /// request's branch as its remote has it. With `existing`, a branch
    /// an earlier ticket left with commits is checked out as it is, or
    /// renamed out of the way first. False when the ticket was parked
    /// instead.
    fn cut(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        u: &Uncut,
        existing: Option<Existing>,
        now_ms: u64,
    ) -> Result<bool> {
        let Uncut {
            what,
            clone,
            remote,
            dir,
            branch,
            start,
            pr,
            ..
        } = u;
        let remote = pr.as_ref().map_or(remote, |pr| &pr.remote);
        // A directory already there is adopted only if git says it is
        // this repository's worktree on this branch (cut before a stop
        // that came ahead of the record); anything else in the way is
        // not guessed at.
        if dir.exists() {
            if !self.git.is_worktree_of(clone, dir, branch)? {
                self.park(
                    t,
                    ps,
                    &format!(
                        "{what}: {} exists but is not a worktree of {} on {branch}",
                        dir.display(),
                        clone.display()
                    ),
                    now_ms,
                )?;
                return Ok(false);
            }
            log::info!("ticket {} {what}: adopting {}", t.id, dir.display());
            return Ok(true);
        }
        let added = if pr.is_some() {
            self.git.worktree_track(clone, dir, branch, remote)
        } else {
            match existing {
                None => self.git.worktree_add(clone, dir, branch, start),
                Some(Existing::Reuse) => self.git.worktree_checkout(clone, dir, branch),
                Some(Existing::Fresh(to)) => self
                    .git
                    .rename_branch(clone, branch, &to)
                    .and_then(|()| self.git.worktree_add(clone, dir, branch, start)),
            }
        };
        if let Err(e) = added {
            self.park(
                t,
                ps,
                &format!("{what}: could not cut {}: {e:#}", dir.display()),
                now_ms,
            )?;
            return Ok(false);
        }
        if let Some(pr) = pr
            && let Ok(at) = self.git.head(dir)
        {
            let taken = t
                .source
                .pull_requests
                .iter()
                .find(|s| s.lane == pr.lane && s.number == pr.number)
                .map(|s| s.ticket_head().to_owned());
            // A branch force-pushed since the take is not a move the
            // ticket can be said to have fast-forwarded over.
            let descends = taken.is_some_and(|taken| {
                self.git
                    .merge_base(dir, &taken, &at)
                    .is_ok_and(|base| base == taken)
            });
            cut_at(t, pr, &at, descends, now_ms);
        }
        Ok(true)
    }

    /// The lanes decision's answer: those lanes are the ones the stages
    /// run in.
    fn choose_lanes(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        names: &[String],
        now_ms: u64,
    ) -> Result<()> {
        for name in names {
            if p.lane(name).is_none() {
                return self.park(
                    t,
                    ps,
                    &format!("lanes decision named an unknown lane {name:?}"),
                    now_ms,
                );
            }
        }
        // A lane with a repository of its own sits on its branch while
        // chosen and detached at its base while not, so it can still be
        // served for testing as the default branch has it. A repo-less
        // lane is a path in the ticket's one tree and is left alone.
        // The trees move before the choice is recorded, so a refusal
        // leaves the lanes as they were and the answer is acted on again
        // after the park is resumed.
        for i in 0..t.lanes.len() {
            let l = &t.lanes[i];
            if !is_repo_lane(p, l) {
                continue;
            }
            let moved = match (names.contains(&l.name), self.is_detached(l)) {
                (true, Ok(true)) => self.attach_lane(t, i),
                (false, Ok(false)) => self.detach_lane(t, p, i),
                (_, Err(why)) => Err(why),
                _ => Ok(()),
            };
            if let Err(why) = moved {
                Self::leave_lanes_answer_unacted(t);
                return self.park(t, ps, &why, now_ms);
            }
        }
        for l in &mut t.lanes {
            l.chosen = names.contains(&l.name);
        }
        self.save_ticket(t, now_ms)
    }

    /// Marks the `lanes` answer unacted so a resume retries the choice.
    fn leave_lanes_answer_unacted(t: &mut Ticket) {
        for d in &mut t.decisions {
            if let DecisionState::Answered { acted, .. } = &mut d.state
                && d.name == "lanes"
            {
                *acted = false;
            }
        }
    }

    /// Every lane with a repository of its own that is off its branch
    /// put back on it, as a restart across the `lanes` gate needs before
    /// the lanes are chosen again. `Err` is the first lane git refused,
    /// with git's message.
    pub(crate) fn attach_lanes(&mut self, t: &Ticket, p: &Pipeline) -> Result<(), String> {
        for (i, l) in t.lanes.iter().enumerate() {
            if is_repo_lane(p, l) && self.is_detached(l)? {
                self.attach_lane(t, i)?;
            }
        }
        Ok(())
    }

    /// Whether the lane's tree is off its branch.
    fn is_detached(&self, l: &LaneRecord) -> Result<bool, String> {
        self.git
            .branch_head(&l.worktree, &l.branch)
            .map(|head| head.is_none())
            .map_err(|e| format!("lane {}: could not read its tree: {e:#}", l.name))
    }

    /// Lane `i`'s tree checked out on its branch again.
    fn attach_lane(&mut self, t: &Ticket, i: usize) -> Result<(), String> {
        let l = &t.lanes[i];
        self.git
            .checkout_branch(&l.worktree, &l.branch)
            .map_err(|e| {
                format!(
                    "lane {}: could not check out {} in {}: {e:#}",
                    l.name,
                    l.branch,
                    l.worktree.display()
                )
            })?;
        log::info!("ticket {} lane {}: back on {}", t.id, l.name, l.branch);
        Ok(())
    }

    /// Lane `i`'s tree detached at its base as the remote has it now (a
    /// failed fetch leaves the last one), or at its pinned commit. Its
    /// branch stays, so the record's `branch` names a ref either way.
    fn detach_lane(&mut self, t: &Ticket, p: &Pipeline, i: usize) -> Result<(), String> {
        let l = &t.lanes[i];
        let Some(lane) = p.lane(&l.name) else {
            return Ok(());
        };
        let (clone, remote, mut start) = self.ticket_base_ref(t, p, lane);
        if let Err(e) = self.git.fetch(&clone, &remote) {
            log::warn!(
                "ticket {} lane {}: could not fetch {remote}, detaching at the last fetch: {e:#}",
                t.id,
                l.name
            );
        }
        // A recorded base pruned since the cut is detached at the commit
        // the lane was cut from.
        if crate::base::recorded(t, lane).is_some()
            && self.git.rev_parse(&clone, &start).is_err()
            && let Some(sha) = &l.base_sha
        {
            start.clone_from(sha);
        }
        let at = |step: &str, e: anyhow::Error| {
            format!(
                "lane {}: could not detach {} at {start} ({step}): {e:#}",
                l.name,
                l.worktree.display()
            )
        };
        let sha = self
            .git
            .rev_parse(&clone, &start)
            .map_err(|e| at("reading the commit", e))?;
        self.git
            .worktree_detached(&clone, &l.worktree, &sha)
            .map_err(|e| at("checking it out", e))?;
        log::info!(
            "ticket {} lane {}: not chosen; detached at {start} ({sha})",
            t.id,
            l.name
        );
        Ok(())
    }

    /// A lane's setup, once, before its first agent; the ticket is
    /// parked if it fails. A stage's own lanes are set up earlier, by
    /// `ensure_stage_setup`; this is the backstop for the paths that
    /// reach an agent outside a stage tick (a review agent and an
    /// agent spawn), where no stage setup has run.
    pub(crate) fn ensure_setup(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        cwd: &Path,
        now_ms: u64,
    ) -> Result<bool> {
        match self.run_setup(t, p, cwd, now_ms)? {
            Some(reason) => {
                self.park(t, ps, &reason, now_ms)?;
                Ok(false)
            }
            None => Ok(true),
        }
    }

    /// Whether the stage's lane setup should run on this tick: setup
    /// finishes before the stage serves or runs in a lane. Not while an
    /// agent of the stage is running, which is watched and never
    /// interrupted by a setup in its worktree. Nor while every context
    /// that has not finished waits on an answer and nothing is served:
    /// the answer's own path runs the setup (`check` fails its checks on
    /// a setup failure rather than parking).
    fn setup_due(t: &Ticket, stage: &Stage, contexts: &Contexts) -> bool {
        let running = contexts
            .iter()
            .any(|(ctx, _, _)| latest_attempt(t, &stage.name, ctx).is_some_and(Attempt::is_open));
        let starting = !stage.services.is_empty()
            || contexts
                .iter()
                .any(|(ctx, _, _)| latest_attempt(t, &stage.name, ctx).is_none());
        !running && starting
    }

    /// The setup of each lane the stage needs, before any of its
    /// services or agents starts; the ticket is parked if one fails, so
    /// no `before` or `serve` runs in a lane whose setup has not
    /// finished. The lanes: each lane the stage serves (`served_lane`,
    /// chosen or with a tree of its own), each lane
    /// a context runs in, and for a context with no lane (`root`,
    /// `joined`) every chosen lane, or every cut lane before the lanes
    /// decision has chosen any.
    pub(crate) fn ensure_stage_setup(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        contexts: &Contexts,
        now_ms: u64,
    ) -> Result<bool> {
        // Pipeline validation refuses a serve cycle at load, so the
        // fallback is never taken; it names the same lanes unordered.
        let serve_lanes = p
            .serve_order(stage)
            .unwrap_or_else(|_| stage.services.clone());
        let any_chosen = t.lanes.iter().any(|l| l.chosen);
        let rootless = contexts.iter().any(|(_, _, lane)| lane.is_none());
        let wanted: Vec<String> = t
            .lanes
            .iter()
            .filter(|l| !l.removed)
            .filter(|l| {
                // A lane not chosen is served too when it has a tree of
                // its own (`served_lane`), and is set up there first.
                let serves = serve_lanes.contains(&l.name)
                    && crate::services::served_lane(t, p, &l.name).is_some();
                // A `<lane>@base` context runs in the base tree, not the
                // lane's worktree, so it sets nothing up there.
                let runs_in = contexts.iter().any(|(_, cwd, lane)| {
                    lane.as_deref() == Some(l.name.as_str()) && *cwd == l.worktree
                });
                let under_root = rootless && (l.chosen || !any_chosen);
                serves || runs_in || under_root
            })
            .map(|l| l.name.clone())
            .collect();
        if wanted.is_empty() {
            return Ok(true);
        }
        match self.run_setup_where(t, p, now_ms, |l| wanted.contains(&l.name))? {
            Some(reason) => {
                self.park(t, ps, &reason, now_ms)?;
                Ok(false)
            }
            None => Ok(true),
        }
    }

    /// The setup of each lane at `cwd` not yet run (or changed by a
    /// restart); `run_setup_where` filtered to that worktree.
    pub(crate) fn run_setup(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        cwd: &Path,
        now_ms: u64,
    ) -> Result<Option<String>> {
        self.run_setup_where(t, p, now_ms, |l| l.worktree == cwd)
    }

    /// The setup of each lane `keep` accepts and not yet run (or changed
    /// by a restart), each in its own worktree under its own confine,
    /// marked done and saved as it passes. The first failure stops the
    /// rest and is returned as the reason, with that lane's setup still
    /// pending; the caller decides what it costs.
    pub(crate) fn run_setup_where(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        now_ms: u64,
        keep: impl Fn(&LaneRecord) -> bool,
    ) -> Result<Option<String>> {
        let pending: Vec<(usize, Vec<String>, String)> = t
            .lanes
            .iter()
            .enumerate()
            .filter(|(_, l)| keep(l) && !l.setup_done)
            .filter_map(|(i, l)| {
                p.lane(&l.name)
                    .filter(|lane| !lane.setup.is_empty())
                    .map(|lane| (i, lane.setup.clone(), l.branch.clone()))
            })
            .collect();
        for (i, setup, branch) in pending {
            let name = t.lanes[i].name.clone();
            let cwd = t.lanes[i].worktree.clone();
            let env = env_for(t, Some(&name), Some(&branch));
            let ran = match confine_for(t, p, Some(&name), &[], None) {
                Some(confine) => {
                    self.git
                        .run_confined(&cwd, &setup, &env, &confine)
                        .map(|header| {
                            log::info!("ticket {} lane {name}: setup done; {header}", t.id);
                        })
                }
                None => self.git.run(&cwd, &setup, &env),
            };
            if let Err(e) = ran {
                let reason = format!("lane {name}: setup failed: {e:#}");
                log::info!("ticket {}: {reason}", t.id);
                return Ok(Some(reason));
            }
            t.lanes[i].setup_done = true;
            self.save_ticket(t, now_ms)?;
        }
        Ok(None)
    }

    // --- gate-only stages

    fn gate_only(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<()> {
        match &stage.gate {
            Some(Gate::Human { decision, .. }) if decision == "lanes" => {
                // Every lane's tree was cut before the first stage; this
                // gate chooses which lanes the issue's work runs in, so a
                // one-lane pipeline passes without a question and label
                // hints answer it when the dial says auto.
                let answered = t.decisions.iter().any(|d| {
                    d.name == "lanes"
                        && d.stage == stage.name
                        && matches!(d.state, DecisionState::Answered { .. })
                });
                if p.lanes.len() == 1 || !p.cuts_worktrees() || answered {
                    self.finish_gate_only(t, stage, now_ms)?;
                    return Ok(());
                }
                let hinted = lane_hints(p, &t.source.labels);
                if p.dial("lanes") == "auto" && !hinted.is_empty() {
                    self.choose_lanes(t, ps, p, &hinted, now_ms)?;
                    if t.active() {
                        self.finish_gate_only(t, stage, now_ms)?;
                    }
                    return Ok(());
                }
                let all: Vec<&str> = p.lanes.iter().map(|l| l.name.as_str()).collect();
                let notes = lane_input(t, p, None, "notes").map(|(_, n)| n.display().to_string());
                let question = format!(
                    "Which lanes does {} need? Lanes: {}.{}",
                    t.source.reference(),
                    all.join(", "),
                    notes.map_or(String::new(), |n| format!(" The investigator's notes: {n}"))
                );
                let options: Vec<&str> = all.clone();
                self.ensure_decision(
                    t,
                    ps,
                    Ask {
                        stage: &stage.name,
                        name: "lanes",
                        kind: DecisionKind::Permission,
                        question,
                        options: &options,
                        recommendation: (!hinted.is_empty()).then(|| hinted.join(",")),
                        attempt: None,
                    },
                    now_ms,
                )
            }
            Some(Gate::External { check, .. }) if check == "pr-checks" => {
                self.pr_checks_stage(t, ps, p, stage, now_ms)
            }
            Some(Gate::External {
                check, decision, ..
            }) if check == "pr-merged" => {
                let decision = decision.clone().unwrap_or_else(|| DEFAULT_MERGE.to_owned());
                self.pr_merged_stage(t, ps, p, stage, &decision, now_ms)
            }
            Some(Gate::Human {
                decision,
                confirm,
                question,
            }) => self.human_gate(
                t,
                ps,
                p,
                stage,
                decision,
                *confirm,
                question.as_deref(),
                now_ms,
            ),
            Some(Gate::Command { .. }) => self.command_gate_stage(t, ps, p, stage, now_ms),
            Some(gate) => {
                let kind = match gate {
                    Gate::Command { .. } => "command gate",
                    Gate::External { check, .. } => check.as_str(),
                    Gate::Human { decision, .. } => decision.as_str(),
                };
                self.park(
                    t,
                    ps,
                    &format!("stage {} ({kind}) is not built in this slice", stage.name),
                    now_ms,
                )
            }
            None => self.park(t, ps, &format!("stage {} has no gate", stage.name), now_ms),
        }
    }

    /// A `pr-checks` stage: one gate-only attempt per context that
    /// finds the lane's pull request and waits for its checks to be
    /// green at the head the tree is at. Anything but green or pending
    /// is a question, never a failure: the work is fine, the world
    /// around it is what needs a look.
    fn pr_checks_stage(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<()> {
        let Some(contexts) = self.contexts_or_park(t, ps, p, stage, now_ms)? else {
            return Ok(());
        };
        let mut all_complete = true;
        for (ctx, cwd, lane) in contexts {
            if self.poll_rebaser(t, ps, p, stage, &ctx, &cwd, lane.as_deref(), now_ms)? {
                all_complete = false;
                continue;
            }
            let Some(attempt) = self.open_gate_attempt(t, stage, &ctx, now_ms)? else {
                continue;
            };
            all_complete = false;
            let poll = PrPoll {
                stage,
                attempt: &attempt,
                cwd: &cwd,
                lane: lane.as_deref(),
            };
            self.poll_pr_checks(t, ps, p, &poll, now_ms)?;
            if !t.active() {
                return Ok(());
            }
        }
        if all_complete {
            self.advance(t, now_ms)?;
        }
        Ok(())
    }

    /// A gate-only stage with a command gate (a deploy): one attempt per
    /// context that runs the command as a child of the runner on the
    /// context's clean tree, as an agent stage's checks run, its exit
    /// bound to the head it ran at. A failure is a `rerun` question; a
    /// failed or cancelled attempt is never run again unasked, since
    /// whatever it does may have been done.
    fn command_gate_stage(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<()> {
        let Some(contexts) = self.contexts_or_park(t, ps, p, stage, now_ms)? else {
            return Ok(());
        };
        let mut all_complete = true;
        for (ctx, cwd, lane) in contexts {
            let last = latest_attempt(t, &stage.name, &ctx).cloned();
            match last {
                Some(a) if a.state == AttemptState::Complete => {}
                Some(a) if a.is_open() => {
                    all_complete = false;
                    if a.gate.is_some() {
                        self.poll_gate(t, ps, p, &a, stage, &cwd, lane.as_deref(), now_ms)?;
                    } else {
                        // The base tree moves only right before a start,
                        // never while a gate in it is polled.
                        let base = stage.fallback_lane().filter(|l| ctx == base_context(l));
                        let refresh = match base {
                            Some(l) => self.refresh_base_tree(t, ps, p, l)?,
                            None => BaseRefresh::Ready,
                        };
                        match refresh {
                            BaseRefresh::Ready => {
                                self.start_gate(
                                    t,
                                    ps,
                                    p,
                                    &a,
                                    stage,
                                    &cwd,
                                    lane.as_deref(),
                                    now_ms,
                                )?;
                            }
                            BaseRefresh::Wait => {}
                            BaseRefresh::Fail(reason) => {
                                self.fail_gate(t, ps, &a, &reason, now_ms)?;
                            }
                        }
                    }
                }
                Some(a) => {
                    all_complete = false;
                    if !held_in(t, &stage.name, &ctx) && may_rerun(t, &a) {
                        self.open_command_attempt(t, stage, &ctx, now_ms)?;
                    } else if asks_again(t, &a, false) {
                        self.ask_rerun(t, ps, &a, now_ms)?;
                    }
                }
                None => {
                    all_complete = false;
                    self.open_command_attempt(t, stage, &ctx, now_ms)?;
                }
            }
            if !t.active() {
                return Ok(());
            }
        }
        if all_complete {
            self.advance(t, now_ms)?;
        }
        Ok(())
    }

    /// A fresh gate-only attempt, written before its command starts on
    /// the next pass.
    fn open_command_attempt(
        &mut self,
        t: &mut Ticket,
        stage: &Stage,
        ctx: &str,
        now_ms: u64,
    ) -> Result<()> {
        let n = next_n(t, &stage.name);
        let artifacts = if stage.writes.is_empty() {
            BTreeMap::new()
        } else {
            artifact_paths(stage, &self.attempt_dir(t, &stage.name, n, ctx)?)
        };
        let mut a = new_attempt(
            &stage.name,
            n,
            ctx,
            AttemptKind::GateOnly,
            AttemptState::Running,
            artifacts,
            now_ms,
        );
        a.secret = stage.secret_writes().map(str::to_owned).collect();
        if stage.evidence_dir().is_some() {
            a.evidence = make_evidence(stage, &self.attempt_dir(t, &stage.name, n, ctx)?)?;
        }
        log::info!("ticket {} {}/{ctx} attempt {}", t.id, stage.name, a.n);
        t.attempts.push(a);
        self.save_ticket(t, now_ms)
    }

    /// The start of a PR-reading poll: where to look and the tree's
    /// head. `None` while the attempt's poll interval runs (at most one
    /// reading per `PR_POLL_MS` unless a recheck answer cleared the
    /// clock, or a slot is free for the fixer or rebaser the last reading
    /// asked for), or once the ticket is parked because the stage names a
    /// remote no provider serves.
    fn pr_poll_target(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        poll: &PrPoll<'_>,
        provider: Option<&str>,
        now_ms: u64,
    ) -> Result<Option<(PrTarget, String)>> {
        let PrPoll {
            stage,
            attempt: a,
            cwd,
            lane,
        } = *poll;
        let remedy_due = self.slot.room
            && matches!(&t.slot_wait, Some(SlotWait::Remedy { stage, contexts })
                if *stage == t.stage && contexts.contains(&a.context));
        if !remedy_due
            && a.pr
                .as_ref()
                .is_some_and(|pr| pr.checked_ms != 0 && now_ms < pr.checked_ms + PR_POLL_MS)
        {
            return Ok(None);
        }
        self.slot.read.insert(a.context.clone());
        // A project named by `root` has no remote in the pipeline; the
        // tree's own origin is what its PRs are against.
        let origin = self.git.remote_url(cwd)?;
        let target = match pr_target(t, p, stage, lane, provider, origin) {
            Ok(target) => target,
            Err(why) => {
                self.park(t, ps, &why, now_ms)?;
                return Ok(None);
            }
        };
        let head = self.git.head(cwd)?;
        Ok(Some((target, head)))
    }

    /// No pull request for the branch: the attempt's record of one
    /// cleared, and the question to ask.
    fn no_pr(
        &mut self,
        t: &mut Ticket,
        a: &Attempt,
        target: &PrTarget,
        now_ms: u64,
    ) -> Result<String> {
        // A record that names checks seen at its head is kept, so a
        // reading that misses the PR for a moment does not forget them.
        let record = record_of(t, &a.stage, a.n);
        match &mut record.pr {
            Some(pr) if !pr.checks_read.is_empty() => {
                pr.checks = "error: no pull request for the branch".into();
                pr.checked_ms = now_ms;
                // This lookup worked: an earlier failure's hour is over.
                pr.error_since_ms = None;
            }
            _ => record.pr = None,
        }
        self.save_ticket(t, now_ms)?;
        Ok(format!(
            "no pull request for branch {} in {}; open one, then answer recheck",
            target.branch, target.repo
        ))
    }

    /// The end of a PR-reading poll that met a problem: the `pr`
    /// question, answered by a recheck or a park.
    fn ask_pr(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        question: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &a.stage,
                name: "pr",
                kind: DecisionKind::Permission,
                question: format!("{} ({}): {question}", a.stage, a.context),
                options: &["recheck", "park"],
                recommendation: None,
                attempt: Some((a.stage.clone(), a.n)),
            },
            now_ms,
        )
    }

    /// One reading of the PR for an open `pr-checks` attempt.
    // One match over the reading, whose arms share the attempt's record.
    #[allow(clippy::too_many_lines)]
    fn poll_pr_checks(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        poll: &PrPoll<'_>,
        now_ms: u64,
    ) -> Result<()> {
        let PrPoll {
            stage,
            attempt: a,
            cwd,
            lane,
        } = *poll;
        let Some(Gate::External {
            provider, checks, ..
        }) = &stage.gate
        else {
            return Ok(());
        };
        let none_expected = checks.as_deref() == Some("none");
        let Some((target, head)) =
            self.pr_poll_target(t, ps, p, poll, provider.as_deref(), now_ms)?
        else {
            return Ok(());
        };
        let pushed_ms = pushed_at(t, lane, &head);
        let pushed = match pushed_ms {
            None => Pushed::No,
            Some(at) if now_ms < at.saturating_add(PR_PUSH_LAG_MS) => Pushed::Lagging,
            Some(_) => Pushed::Overdue,
        };
        let reading = self.read_pr(&target, none_expected);
        if let Ok(Some((pr, _))) = &reading {
            note_reported(t, &a.context, pr, now_ms);
        }
        if let Ok(Some((pr, _))) = &reading
            && self.base_read_back(t, ps, p, a, lane, pr, &target.provider, now_ms)?
        {
            return Ok(());
        }
        let question = match reading {
            Err(e) => match self.record_pr_error(t, a, &target, &head, &e, now_ms)? {
                None => return Ok(()),
                Some(question) => question,
            },
            Ok(None) => self.no_pr(t, a, &target, now_ms)?,
            Ok(Some((pr, _)))
                if pr.state == "open"
                    && pr.mergeable.as_deref() == Some("conflicting")
                    && (matches!(pushed, Pushed::No) || same_commit(&pr.head, &head)) =>
            {
                record_of(t, &a.stage, a.n).pr = Some(PullRequestRecord {
                    number: pr.number,
                    url: pr.url.clone(),
                    checks: "conflicting".into(),
                    checks_read: carried_reads(a, &pr.head),
                    ..target.record(&pr.head, now_ms)
                });
                self.save_ticket(t, now_ms)?;
                let a = record_of(t, &a.stage, a.n).clone();
                return self.remedy(t, ps, p, &a, cwd, lane, &pr, &Remedy::Rebase, now_ms);
            }
            Ok(Some((pr, reading))) => {
                let (checks, read) = held_reading(t, a, &target, &pr.head, reading);
                let young = head_young(t, a, pushed_ms, now_ms);
                let (summary, verdict) =
                    judge_pr(&pr, checks.as_ref(), &head, none_expected, young, pushed);
                let attempt = record_of(t, &a.stage, a.n);
                attempt.pr = Some(PullRequestRecord {
                    number: pr.number,
                    url: pr.url.clone(),
                    checks: summary.clone(),
                    checks_read: read.clone(),
                    ..target.record(&pr.head, now_ms)
                });
                // Red checks at the tree's head are the fixer's, when
                // the policy names one, but a job the provider cancelled
                // or timed out is a rerun there, not a change to make.
                if let (Err(_), Some(Checks::Failed(names))) = (&verdict, &checks)
                    && same_commit(&pr.head, &head)
                {
                    self.save_ticket(t, now_ms)?;
                    let a = record_of(t, &a.stage, a.n).clone();
                    let fix = fixable(&read, names);
                    if fix.is_empty() {
                        let question = failed_question(pr.number, names, &read);
                        return self.ask_pr(t, ps, &a, &question, now_ms);
                    }
                    let remedy = Remedy::Fix(fix, rerun_cure(names, &read));
                    return self.remedy(t, ps, p, &a, cwd, lane, &pr, &remedy, now_ms);
                }
                match verdict {
                    Ok(true) => {
                        attempt.head = Some(head.clone());
                        attempt.state = AttemptState::Complete;
                        attempt.ended_ms = Some(now_ms);
                        log::info!(
                            "ticket {} {}/{} PR #{} {summary} at {head}",
                            t.id,
                            a.stage,
                            a.context,
                            pr.number
                        );
                        return self.save_ticket(t, now_ms);
                    }
                    Ok(false) => return self.save_ticket(t, now_ms),
                    Err(why) => {
                        self.save_ticket(t, now_ms)?;
                        why
                    }
                }
            }
        };
        self.ask_pr(t, ps, a, &question, now_ms)
    }

    /// The PR for a branch and, when it is open and checks are
    /// expected, what its checks say.
    #[allow(clippy::type_complexity)]
    fn read_pr(
        &self,
        target: &PrTarget,
        none_expected: bool,
    ) -> Result<Option<(crate::github::PullRequest, Option<CheckReading>)>> {
        let Some(pr) = self.find_pr(target)? else {
            return Ok(None);
        };
        let prs = self.prs_for(&target.provider);
        if pr.state != "open" || none_expected {
            return Ok(Some((pr, None)));
        }
        let checks = prs.checks(&target.repo, pr.number, &pr.head);
        self.health.borrow_mut().gh_call(&checks);
        Ok(Some((pr, Some(checks?))))
    }

    /// The target's pull request, by number when the ticket's source
    /// gave one, else by branch; `None` when the branch has none.
    fn find_pr(&self, target: &PrTarget) -> Result<Option<crate::github::PullRequest>> {
        let prs = self.prs_for(&target.provider);
        let found = match target.number {
            Some(n) => prs.by_number(&target.repo, n).map(Some),
            None => prs.find(&target.repo, &target.branch),
        };
        self.health.borrow_mut().gh_call(&found);
        found
    }

    /// The provider a target names.
    pub(crate) fn prs_for(&self, provider: &str) -> &dyn PullRequests {
        if provider == "bitbucket" {
            self.bitbucket.as_ref()
        } else {
            self.prs.as_ref()
        }
    }

    /// A human gate-only stage other than `lanes`: one attempt per
    /// context that launches nothing and one decision each, with what
    /// the user needs to judge the work in the question. `proceed`
    /// completes it, `rerun` with a note sends the context back to the
    /// nearest earlier agent stage, `park` stops. A `confirm` gate is
    /// "you did this": its answer is `done`, and one inside its agent
    /// stage's hold run also takes `rerun` (see [`confirm_rerun`]).
    /// The gate's own `question`, if it has one, follows the default
    /// after a blank line, rendered like a prompt for the context, so
    /// it is asked about what the default shows.
    #[allow(clippy::too_many_arguments)]
    fn human_gate(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        decision: &str,
        confirm: bool,
        own_question: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let Some(contexts) = self.contexts_or_park(t, ps, p, stage, now_ms)? else {
            return Ok(());
        };
        // Someone else's branches are read as they are now, once per
        // opening of the gate.
        if t.source.is_pull_request() && !t.attempts_of(&stage.name).any(Attempt::is_open) {
            self.refresh_pull_requests(t, ps, p, &stage.name, now_ms)?;
            if !t.active() {
                return Ok(());
            }
        }
        // The one value the options and the send-back hint both read:
        // whether `rerun` is offered, and if so whether a review follows it.
        let back = if confirm && !confirm_rerun(p, t.stage) {
            SendBack::NoRerun
        } else {
            send_back_at(p, t.stage, false)
        };
        let mut all_complete = true;
        for (ctx, cwd, lane) in contexts {
            let Some(attempt) = self.open_gate_attempt(t, stage, &ctx, now_ms)? else {
                continue;
            };
            all_complete = false;
            let key = (attempt.stage.clone(), attempt.n);
            // The question is built only for a decision that is not
            // already waiting, so a gate that waits for days does not
            // read git or log on every pass.
            if pending_decision(t, &stage.name, decision, Some(&key)) {
                continue;
            }
            let question = self.gate_question(
                t,
                p,
                stage,
                &attempt,
                &cwd,
                lane.as_deref(),
                own_question,
                &back,
            );
            let (kind, options): (DecisionKind, &[&str]) = match (confirm, &back) {
                (true, SendBack::NoRerun) => (DecisionKind::Confirmation, &["done", "park"]),
                (true, _) => (DecisionKind::Confirmation, &["done", "rerun", "park"]),
                (false, _) => (DecisionKind::Permission, &["proceed", "rerun", "park"]),
            };
            self.ensure_decision(
                t,
                ps,
                Ask {
                    stage: &stage.name,
                    name: decision,
                    kind,
                    question,
                    options,
                    recommendation: None,
                    attempt: Some(key),
                },
                now_ms,
            )?;
            if !t.active() {
                return Ok(());
            }
        }
        if all_complete {
            self.advance(t, now_ms)?;
        }
        Ok(())
    }

    /// A rebaser at work in the context is what is watched; true while
    /// one is open.
    #[allow(clippy::too_many_arguments)]
    fn poll_rebaser(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        ctx: &str,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<bool> {
        let open = t
            .attempts
            .iter()
            .filter(|a| a.stage == stage.name && a.context == ctx && a.kind == AttemptKind::Agent)
            .max_by_key(|a| a.n)
            .filter(|a| a.is_open())
            .cloned();
        let Some(a) = open else {
            return Ok(false);
        };
        let trust = p.policy.trust_folders;
        self.poll_agent(t, ps, p, &a, stage, cwd, lane, trust, now_ms)?;
        Ok(true)
    }

    /// The open gate-only attempt of a stage in a context: the one
    /// there is, or a new one; `None` when the context is complete.
    fn open_gate_attempt(
        &mut self,
        t: &mut Ticket,
        stage: &Stage,
        ctx: &str,
        now_ms: u64,
    ) -> Result<Option<Attempt>> {
        let last = t
            .attempts
            .iter()
            .filter(|a| {
                a.stage == stage.name && a.context == ctx && a.kind == AttemptKind::GateOnly
            })
            .max_by_key(|a| a.n)
            .cloned();
        Ok(match last {
            Some(a) if a.state == AttemptState::Complete => None,
            Some(a) if a.is_open() => Some(a),
            _ => {
                let n = next_n(t, &stage.name);
                let mut a = new_attempt(
                    &stage.name,
                    n,
                    ctx,
                    AttemptKind::GateOnly,
                    AttemptState::Running,
                    BTreeMap::new(),
                    now_ms,
                );
                if stage.evidence_dir().is_some() {
                    a.evidence = make_evidence(stage, &self.attempt_dir(t, &stage.name, n, ctx)?)?;
                }
                t.attempts.push(a.clone());
                self.save_ticket(t, now_ms)?;
                Some(a)
            }
        })
    }

    /// What a human gate shows: the branch and its head, what it adds
    /// over its base, the tree to open, the latest notes, what is
    /// deployed, and from the newest code review the owner's notes not
    /// done and the points its fixer skipped, with what `back` says of
    /// sending one back. A gate's own question is appended by the caller.
    /// A git read that fails leaves its line out and is logged, so the
    /// owner is still asked.
    #[allow(clippy::too_many_arguments)]
    fn human_question(
        &self,
        t: &Ticket,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        cwd: &Path,
        lane: Option<&str>,
        back: &SendBack,
    ) -> String {
        let mut q = format!("{} ({}):", stage.name, a.context);
        let lane_record = lane.and_then(|l| t.lanes.iter().find(|x| x.name == l));
        if let Some(l) = lane_record
            && p.cuts_worktrees()
        {
            let pr = t.source.pull_requests.iter().find(|pr| pr.lane == l.name);
            let base = match pr {
                Some(pr) if !pr.base.is_empty() => format!("{}/{}", pr.remote, pr.base),
                _ => p.lane(&l.name).map_or_else(
                    || p.project.base.clone(),
                    |lane| crate::base::lane_start(t, p, lane),
                ),
            };
            // A recorded base is named as such, and its commits are not
            // the ticket's: the summary counts from where the lane sits.
            let recorded = p
                .lane(&l.name)
                .and_then(|lane| crate::base::recorded(t, lane));
            let (shown, from) = match (recorded, &l.base_sha) {
                (Some(rec), Some(sha)) => {
                    let pr = rec.pr.map(|n| format!(" (PR #{n})")).unwrap_or_default();
                    (format!("{base}{pr}"), sha.clone())
                }
                (Some(rec), None) => (rec.label(), base.clone()),
                (None, _) => (base.clone(), base.clone()),
            };
            let at = |what: &str| format!("ticket {} lane {}: {what}", t.id, l.name);
            if let Some(head) = left_out(self.git.head(cwd), &at("the branch")) {
                let short: String = head.chars().take(8).collect();
                let _ = write!(q, " branch {} at {short} over {shown}.", l.branch);
                let diff = at(&format!("the diff over {from}"));
                if let Some(summary) = left_out(self.git.summary(cwd, &from), &diff)
                    && !summary.trim().is_empty()
                {
                    q.push_str("\n\n");
                    q.push_str(&short_summary(summary.trim(), STAT_ROWS));
                }
            }
        }
        let _ = write!(q, "\n\nTree: {}", cwd.display());
        for (line, notes) in notes_files(t, p, lane) {
            q.push_str(&line);
            let first = notes_first_line(t, notes);
            if let Some(first) = &first {
                let _ = write!(q, "\n  {first}");
            }
            // What the writer of these notes kept beside them.
            let kept = t
                .attempts
                .iter()
                .find(|x| x.artifacts.values().any(|v| v == notes))
                .and_then(|x| x.evidence.as_ref())
                .map_or(0, |e| e.files.len());
            if kept > 0 {
                let lead = if first.is_some() { "  · " } else { "\n  " };
                let _ = write!(q, "{lead}evidence: {kept} files");
            }
        }
        q.push_str(&deployed_and_served(t, p));
        if let Some((review, summary)) = newest_review(t, p, lane) {
            q.push_str(&crate::review::owner_notes_listing(summary));
            let skips = crate::review::skips_of(t, review, u32::MAX);
            q.push_str(&crate::review::gate_skipped_listing(&skips, back));
        }
        q
    }

    /// A human gate's question: what `human_question` shows, for a gate
    /// that keeps evidence what `try_blocks` adds, then the gate's own
    /// question rendered. One naming a decision this runner
    /// did not set is left out rather than asked with the field as
    /// written; there is no attempt to fail before the decision exists.
    #[allow(clippy::too_many_arguments)]
    fn gate_question(
        &self,
        t: &Ticket,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        cwd: &Path,
        lane: Option<&str>,
        own_question: Option<&str>,
        back: &SendBack,
    ) -> String {
        let mut question = self.human_question(t, p, stage, a, cwd, lane, back);
        question.push_str(&self.try_blocks(t, p, a, cwd, lane));
        if let Some(q) = own_question {
            match vars_for(t, p, lane).render_checked(q) {
                Ok(q) => {
                    question.push_str("\n\n");
                    question.push_str(&q);
                }
                Err(e) => log::error!("{} {}: question: {e:#}", t.id, stage.name),
            }
        }
        question
    }

    /// The gate's attempt completes, bound to the tree's head.
    fn pass_human_gate(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        let Some((stage, n)) = attempt else {
            return Ok(());
        };
        let Some(a) = find_attempt(t, stage, *n).cloned() else {
            return Ok(());
        };
        let head = match tree_of(t, p, &a.context) {
            Some(cwd) => Some(self.git.head(&cwd)?),
            None => None,
        };
        self.list_at_end(t, &a.stage, a.n);
        let record = record_of(t, &a.stage, a.n);
        record.head = head;
        record.state = AttemptState::Complete;
        record.ended_ms = Some(now_ms);
        log::info!("ticket {} {}/{} passed by hand", t.id, a.stage, a.context);
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// A context sent back from a human gate: the gate's attempt is
    /// cancelled, the nearest earlier agent stage's result for that
    /// context is cancelled too, the note is kept for that stage's
    /// next prompt, and the ticket stands at that stage again. The
    /// stages between that stage and the gate are superseded in those
    /// contexts and the gate's, so each runs again on the new head
    /// before the gate asks again. Other contexts' results are
    /// untouched.
    #[allow(clippy::too_many_arguments)]
    fn send_back(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        from: &str,
        attempt: Option<&(String, u32)>,
        note: Option<String>,
        now_ms: u64,
    ) -> Result<()> {
        let Some((stage, n)) = attempt else {
            return Ok(());
        };
        let Some(gate) = find_attempt(t, stage, *n).cloned() else {
            return Ok(());
        };
        let Some(back_to) = back_to(p, t.stage) else {
            return self.park(
                t,
                ps,
                &format!("{from}: nothing before {} can be run again", gate.stage),
                now_ms,
            );
        };
        let target = p.stages[back_to].name.clone();
        let note = note.unwrap_or_else(|| format!("sent back from {from} without a note"));
        let reason = format!("{SENT_BACK_FROM}{from}: {note}");
        self.list_at_end(t, &gate.stage, gate.n);
        let record = record_of(t, &gate.stage, gate.n);
        record.state = AttemptState::Cancelled {
            reason: reason.clone(),
        };
        record.ended_ms = Some(now_ms);
        // A gate in another context than the stage it returns to (a
        // root confirmation after a joined tester) sends back every
        // context that stage completed, or nothing would run again.
        let contexts: Vec<String> = if t.attempts_of(&target).any(|a| a.context == gate.context) {
            vec![gate.context.clone()]
        } else {
            t.attempts_of(&target)
                .filter(|a| a.state == AttemptState::Complete)
                .map(|a| a.context.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        let mut again = contexts.clone();
        again.push(gate.context.clone());
        for ctx in contexts {
            let mut note = note.clone();
            let last = t
                .attempts
                .iter()
                .filter(|a| {
                    a.stage == target && a.context == ctx && a.state == AttemptState::Complete
                })
                .max_by_key(|a| a.n)
                .map(|a| (a.n, previous_notes(t, a)));
            if let Some((n, previous)) = last {
                // The next agent may want what the last one found.
                if let Some(previous) = previous {
                    note.push_str(&previous);
                }
                let done = record_of(t, &target, n);
                done.state = AttemptState::Cancelled {
                    reason: reason.clone(),
                };
                done.ended_ms = Some(now_ms);
            }
            t.rework.insert(rework_key(&target, &ctx), note);
        }
        let between: Vec<String> = p
            .stages
            .get(back_to + 1..t.stage)
            .unwrap_or_default()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        let superseding = format!("{SUPERSEDED_BY}rerun from {from}");
        crate::restart::cancel_completed(t, &between, Some(&again), None, |_| superseding.clone());
        // The stage runs its agent again, and so does each stage after
        // it, so their services start afresh with a new `before`;
        // `ensure_services` stops each marked one first. A hold that
        // spans the gate keeps them in range, so nothing else would stop
        // them.
        for svc in &mut t.services {
            if (svc.stage == target || between.contains(&svc.stage))
                && matches!(
                    svc.state,
                    ServiceState::Before | ServiceState::Starting | ServiceState::Ready
                )
            {
                svc.stopping_ms = Some(now_ms);
            }
        }
        t.stage = back_to;
        log::info!(
            "ticket {} {}/{} sent back to {target}",
            t.id,
            gate.stage,
            gate.context
        );
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// A `pr-merged` stage: one gate-only attempt per context that
    /// makes the merge decision, a confirmation the provider resolves.
    /// The PR is read once a minute; merged completes the attempt and
    /// answers the decision as Dispatch. Nothing here merges.
    fn pr_merged_stage(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        decision: &str,
        now_ms: u64,
    ) -> Result<()> {
        let Some(contexts) = self.contexts_or_park(t, ps, p, stage, now_ms)? else {
            return Ok(());
        };
        let at = t.stage;
        let mut all_complete = true;
        for (ctx, cwd, lane) in contexts {
            if self.poll_rebaser(t, ps, p, stage, &ctx, &cwd, lane.as_deref(), now_ms)? {
                all_complete = false;
                continue;
            }
            let Some(attempt) = self.open_gate_attempt(t, stage, &ctx, now_ms)? else {
                continue;
            };
            all_complete = false;
            let poll = PrPoll {
                stage,
                attempt: &attempt,
                cwd: &cwd,
                lane: lane.as_deref(),
            };
            self.poll_pr_merged(t, ps, p, &poll, decision, now_ms)?;
            // A send-back moves every context at once.
            if !t.active() || t.stage != at {
                return Ok(());
            }
        }
        if all_complete {
            self.advance(t, now_ms)?;
        }
        Ok(())
    }

    /// One reading of the PR for an open `pr-merged` attempt, whose
    /// question while the PR is open is `decision`.
    fn poll_pr_merged(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        poll: &PrPoll<'_>,
        decision: &str,
        now_ms: u64,
    ) -> Result<()> {
        let PrPoll {
            stage,
            attempt: a,
            lane,
            ..
        } = *poll;
        let provider = match &stage.gate {
            Some(Gate::External { provider, .. }) => provider.as_deref(),
            _ => None,
        };
        let Some((target, head)) = self.pr_poll_target(t, ps, p, poll, provider, now_ms)? else {
            return Ok(());
        };
        let found = self
            .prs_for(&target.provider)
            .find(&target.repo, &target.branch);
        self.health.borrow_mut().gh_call(&found);
        let question = match found {
            Err(e) => match self.record_pr_error(t, a, &target, &head, &e, now_ms)? {
                None => return Ok(()),
                Some(question) => question,
            },
            Ok(None) => self.no_pr(t, a, &target, now_ms)?,
            Ok(Some(mut pr)) => {
                if pr.state == "merged" && pr.merge_commit.is_none() {
                    pr.merge_commit = self.merge_commit_by_number(&target, pr.number);
                }
                note_reported(t, &a.context, &pr, now_ms);
                if pr.state != "merged"
                    && self.base_read_back(t, ps, p, a, lane, &pr, &target.provider, now_ms)?
                {
                    // A merge question already asked names the old branch.
                    if cancel_pending(t, a, decision) {
                        self.save_ticket(t, now_ms)?;
                        self.unmark(t, ps, now_ms)?;
                    }
                    return Ok(());
                }
                // A failing read of the checks before the merge question
                // counts its hour across these rewrites; a failing
                // lookup of the PR (`error: ...`) counts its own.
                let error_since_ms =
                    a.pr.as_ref()
                        .filter(|old| old.checks == "open" && same_commit(&old.head, &pr.head))
                        .and_then(|old| old.error_since_ms);
                record_of(t, &a.stage, a.n).pr = Some(PullRequestRecord {
                    number: pr.number,
                    url: pr.url.clone(),
                    checks: pr.state.clone(),
                    merge_commit: pr.merge_commit.clone(),
                    checks_read: carried_reads(a, &pr.head),
                    error_since_ms,
                    ..target.record(&pr.head, now_ms)
                });
                self.save_ticket(t, now_ms)?;
                match pr.state.as_str() {
                    "merged" => return self.merged(t, ps, a, decision, &pr, now_ms),
                    "closed" => format!("PR #{} is closed without being merged", pr.number),
                    _ => return self.merge_open(t, ps, p, poll, decision, &pr, &head, now_ms),
                }
            }
        };
        self.ask_pr(t, ps, a, &question, now_ms)
    }

    /// An open PR at the merge watch. A base that moved into a conflict,
    /// by the local probe or the provider's word, sends the ticket back
    /// through the `pr-checks` stage before it, whose stage-start refresh
    /// brings the branch up and pushes it and whose reading of the checks
    /// follows. Otherwise the merge decision waits, naming a conflict it
    /// could not send back and why. A pipeline with no `pr-checks` stage
    /// before the watch gets the rebaser here instead.
    #[allow(clippy::too_many_arguments)]
    fn merge_open(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        poll: &PrPoll<'_>,
        decision: &str,
        pr: &crate::github::PullRequest,
        head: &str,
        now_ms: u64,
    ) -> Result<()> {
        let PrPoll {
            attempt: a,
            cwd,
            lane,
            ..
        } = *poll;
        let flagged = pr.mergeable.as_deref() == Some("conflicting");
        let a = record_of(t, &a.stage, a.n).clone();
        if let Some(lane) = lane
            && self.watch_base(t, ps, p, &a, decision, lane, now_ms)?
        {
            return Ok(());
        }
        let Some(k) = checks_before(p, t.stage) else {
            if flagged {
                return self.remedy(t, ps, p, &a, cwd, lane, pr, &Remedy::Rebase, now_ms);
            }
            return self.ask_merge(t, ps, p, &a, decision, None, now_ms);
        };
        let (files, probed) = match lane.map(|lane| self.probe_base(t, p, k, lane, cwd, head)) {
            None => (Vec::new(), true),
            Some(Ok(files)) => (files, true),
            Some(Err(err)) => {
                log::info!(
                    "ticket {} lane {}: the base could not be probed for a conflict: {err:#}",
                    t.id,
                    a.context
                );
                (Vec::new(), false)
            }
        };
        // A reading that cannot tell (a probe that failed, a provider
        // that has not decided) leaves the question as it was asked, so
        // a flaky fetch does not ask it again under a new id. The
        // provider's `conflicting` is sure whatever the probe did.
        let unsure = !flagged && (!probed || (files.is_empty() && pr.mergeable.is_none()));
        // A PR moved off the head its checks passed at is sure whatever
        // the provider says about merging it, and a provider often has
        // not decided right after a push.
        let moved = matches!(merge_checks(t, p, &a), MergeChecks::Moved(_));
        if unsure && !moved && pending_for(t, &a, decision) {
            return Ok(());
        }
        let why = if !files.is_empty() {
            format!("the base moved and conflicts{}", in_files(&files))
        } else if flagged {
            "the provider reports it conflicting".to_owned()
        } else {
            return self.ask_merge(t, ps, p, &a, decision, None, now_ms);
        };
        // The refresh at `k` fetches the same base, so a trip back while
        // the probe fails would only fail there.
        let refusal = if !probed {
            "the lane's base could not be fetched or probed (see the log)".to_owned()
        } else if let Some(left) = trip_left_head(t, &a, head) {
            format!(
                "the last trip back through {} left the branch at {}",
                p.stages[k].name,
                short_head(&left)
            )
        } else {
            match self.back_to_checks(t, ps, p, k, &why, now_ms)? {
                Ok(()) => return Ok(()),
                Err(reason) => reason,
            }
        };
        let conflict = format!(
            "{why}, and it was not sent back through {}: {refusal}. Fix it there, then answer recheck.",
            p.stages[k].name
        );
        self.ask_merge(t, ps, p, &a, decision, Some(&conflict), now_ms)
    }

    /// The ticket's pull request read back against lane's recorded base:
    /// true when the attempt must not go on this poll. A pull request
    /// into another branch is asked about (`recheck`, `park`), unless the
    /// verdict on the base says it merged there and the provider moved
    /// the pull request, which is recorded as the base's move and brought
    /// up by the next refresh. A lane with no recorded branch is never
    /// read here, so nothing is looked up.
    #[allow(clippy::too_many_arguments)]
    fn base_read_back(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        lane: Option<&str>,
        pr: &crate::github::PullRequest,
        provider: &str,
        now_ms: u64,
    ) -> Result<bool> {
        let Some(def) = lane.and_then(|l| p.lane(l)).cloned() else {
            return Ok(false);
        };
        let Some(base) = crate::base::recorded(t, &def)
            .filter(|rec| rec.follows())
            .cloned()
        else {
            return Ok(false);
        };
        if pr.base == base.name || pr.base.is_empty() {
            return Ok(false);
        }
        let key = (a.stage.clone(), a.n);
        if pending_decision(t, &a.stage, crate::base::BASE, Some(&key)) {
            return Ok(true);
        }
        let Some(i) = t.lanes.iter().position(|l| l.name == def.name) else {
            return Ok(false);
        };
        let (clone, remote, _) = self.ticket_base_ref(t, p, &def);
        self.git.fetch(&clone, &remote)?;
        if p.policy.refresh
            && let Verdict::Retarget { into } = self.read_base(t, p, i, &def, &clone)
            && into == pr.base
        {
            self.record_retarget(t, &def, &into, now_ms)?;
            // The stage's refresh brings the branch up and pushes it; at
            // the merge watch, the watch sends the ticket back for it.
            t.refreshed_stage = None;
            self.save_ticket(t, now_ms)?;
            return Ok(true);
        }
        let context = format!("{} ({})", a.stage, a.context);
        let gone = || {
            let theirs = format!("{remote}/{}", pr.base);
            self.git.rev_parse(&clone, &theirs).is_err()
        };
        let question = if pr.state == "closed" && gone() {
            crate::base::closed_on_deleted_question(
                &context,
                pr.number,
                &pr.base,
                &base.name,
                &t.lanes[i].branch,
                &remote,
            )
        } else {
            crate::base::wrong_base_question(&context, pr.number, &pr.base, &base.name, provider)
        };
        log::info!(
            "ticket {} {context}: PR #{} goes into {}, not the base {}",
            t.id,
            pr.number,
            pr.base,
            base.name
        );
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &a.stage,
                name: crate::base::BASE,
                kind: DecisionKind::Permission,
                question,
                options: &["recheck", "park"],
                recommendation: None,
                attempt: Some(key),
            },
            now_ms,
        )?;
        Ok(true)
    }

    /// The merge watch's reading of a lane's recorded base, each poll,
    /// since no refresh runs there: true when the poll ends here. A
    /// question about the base cancels the merge question, and none is
    /// asked while one is pending. A move agreed and not yet brought up
    /// (`leaving`) sends the ticket back through the `pr-checks` stage
    /// before the watch, whose refresh brings the branch up; when it
    /// cannot go back, the merge question says why and that the branch
    /// still holds the old base's commits. A branch already up (rebased
    /// by hand) is recorded where it is. A lane with no recorded branch,
    /// or in a pipeline that does not refresh, is not read: no fetch, no
    /// lookup, no question.
    #[allow(clippy::too_many_arguments)]
    fn watch_base(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        decision: &str,
        lane: &str,
        now_ms: u64,
    ) -> Result<bool> {
        let Some(def) = p.lane(lane).cloned() else {
            return Ok(false);
        };
        if !p.policy.refresh || !crate::base::recorded(t, &def).is_some_and(TicketBase::follows) {
            return Ok(false);
        }
        let Some(i) = t.lanes.iter().position(|l| l.name == lane) else {
            return Ok(false);
        };
        if t.decisions
            .iter()
            .any(|d| d.pending() && d.name == crate::base::BASE)
        {
            if cancel_pending(t, a, decision) {
                self.save_ticket(t, now_ms)?;
            }
            return Ok(true);
        }
        let (clone, remote, _) = self.ticket_base_ref(t, p, &def);
        if let Err(e) = self.git.fetch(&clone, &remote) {
            log::info!(
                "ticket {} lane {lane}: {remote} could not be fetched to read the base: {e:#}",
                t.id
            );
            return Ok(false);
        }
        match self.read_base(t, p, i, &def, &clone) {
            Verdict::Follow => {}
            Verdict::Retarget { into } => self.record_retarget(t, &def, &into, now_ms)?,
            Verdict::Ask(asked) => {
                if cancel_pending(t, a, decision) {
                    self.save_ticket(t, now_ms)?;
                    self.unmark(t, ps, now_ms)?;
                }
                self.ask_base(t, ps, p, &a.stage, i, &def, &asked, now_ms)?;
                return Ok(true);
            }
        }
        let Some(left) = crate::base::recorded(t, &def).and_then(|b| b.leaving.clone()) else {
            return Ok(false);
        };
        let start = self.ticket_base_ref(t, p, &def).2;
        let worktree = t.lanes[i].worktree.clone();
        if let Ok(onto_sha) = self.git.rev_parse(&clone, &start)
            && self
                .up_on(&worktree, &onto_sha, Some(&left))
                .unwrap_or(false)
        {
            log::info!(
                "ticket {} lane {lane}: already on {start} ({onto_sha}); the base's move is recorded",
                t.id
            );
            t.lanes[i].base_sha = Some(onto_sha);
            left_base(t, &def);
            self.save_ticket(t, now_ms)?;
            return Ok(false);
        }
        let name = crate::base::recorded(t, &def).map_or_else(String::new, |b| b.name.clone());
        let why = format!("the base moved to {name}");
        let refusal = match checks_before(p, t.stage) {
            // Sent back to a stage that brings nothing up, the ticket
            // would come here again unchanged, and again.
            Some(checks) if !refresh_runs_at(p, checks) => {
                format!("no refresh runs at {}", p.stages[checks].name)
            }
            Some(checks) => match self.back_to_checks(t, ps, p, checks, &why, now_ms)? {
                Ok(()) => return Ok(true),
                Err(reason) => format!(
                    "it was not sent back through {}: {reason}",
                    p.stages[checks].name
                ),
            },
            None => "the pipeline has no pr-checks stage before this one to bring it up".to_owned(),
        };
        let conflict = format!(
            "{why} and the branch still holds the old base's commits; {refusal}. Rebase it by hand with git rebase --onto {start} {left} and push it, then answer recheck."
        );
        self.ask_merge(t, ps, p, a, decision, Some(&conflict), now_ms)?;
        Ok(true)
    }

    /// The files a merge of the lane's tree at `head` with its base as the
    /// remote has it now conflicts in, read only where the refresh at
    /// stage `k` would bring the lane up and only once the base has moved
    /// off where the lane was last brought up.
    fn probe_base(
        &mut self,
        t: &Ticket,
        p: &Pipeline,
        k: usize,
        lane: &str,
        cwd: &Path,
        head: &str,
    ) -> Result<Vec<String>> {
        if !p.policy.refresh
            || !p.cuts_worktrees()
            || !t.source.pull_requests.is_empty()
            || !refresh_runs_at(p, k)
        {
            return Ok(Vec::new());
        }
        let (Some(spec), Some(record)) = (
            p.lane(lane).cloned(),
            t.lanes.iter().find(|l| l.name == lane),
        ) else {
            return Ok(Vec::new());
        };
        let (clone, remote, onto) = self.ticket_base_ref(t, p, &spec);
        self.git.fetch(&clone, &remote)?;
        let onto_sha = self.git.rev_parse(&clone, &onto)?;
        if record.base_sha.as_deref() == Some(onto_sha.as_str()) {
            return Ok(Vec::new());
        }
        self.git.conflicting_files(cwd, head, &onto_sha)
    }

    /// The merge decision for the attempt, naming `conflict` when there
    /// is one, asked again when the pending one says something else (a
    /// conflict found or gone), since a pending decision is never
    /// rewritten. A lane whose merge waits on another (`merge_after`) is
    /// held instead, its question cancelled, until the hold releases;
    /// the release is recorded with the question it asks.
    #[allow(clippy::too_many_arguments)]
    fn ask_merge(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        decision: &str,
        conflict: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let after = match self.merge_hold(t, p, a, now_ms) {
            Hold::Free => None,
            Hold::Held(wait) => {
                let cancelled = cancel_pending(t, a, decision);
                let record = record_of(t, &a.stage, a.n);
                let changed = record.waits.as_ref() != Some(&wait);
                record.waits = Some(wait);
                if changed || cancelled {
                    self.save_ticket(t, now_ms)?;
                }
                if cancelled {
                    self.unmark(t, ps, now_ms)?;
                }
                return Ok(());
            }
            Hold::Release(wait) => {
                let released = wait.released.clone();
                let record = record_of(t, &a.stage, a.n);
                if record.waits.as_ref() != Some(&wait) {
                    record.waits = Some(wait);
                    // The release is kept even if the question's own
                    // write below fails, so it is never read again.
                    self.save_ticket(t, now_ms)?;
                }
                released
            }
            Hold::Released(released) => Some(released),
        };
        // The head the checks passed at is compared first, so a push
        // after the pass replaces even a question already asked.
        let checks = merge_checks(t, p, a);
        // A question about the checks of a head the PR has left is moot.
        let mut stale = matches!(checks, MergeChecks::Moved(_)) && cancel_pending(t, a, "pr");
        let (conflict, read) = match (conflict, checks) {
            (Some(conflict), _) => (Some(conflict.to_owned()), false),
            (None, MergeChecks::Moved(clause)) => (Some(clause), false),
            (None, MergeChecks::Read) => (None, true),
            (None, MergeChecks::Skip) => (None, false),
        };
        let mut question = merge_question(a, conflict.as_deref(), after.as_ref());
        question.push_str(&merges_into(t, p, &a.context));
        let key = Some((a.stage.clone(), a.n));
        for d in t.decisions.iter_mut().filter(|d| {
            d.pending()
                && d.stage == a.stage
                && d.name == decision
                && d.attempt == key
                && d.question != question
        }) {
            d.state = DecisionState::Cancelled;
            stale = true;
        }
        if stale {
            self.save_ticket(t, now_ms)?;
        }
        // Read once more before asking: the pass at `pr-checks` may have
        // been read inside a rerun's window. Once asked, not again.
        if read && !pending_for(t, a, decision) && !self.checks_before_merge(t, ps, a, now_ms)? {
            // The cancelled question may have been the last one waiting.
            if stale {
                self.unmark(t, ps, now_ms)?;
            }
            return Ok(());
        }
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &a.stage,
                name: decision,
                kind: DecisionKind::Confirmation,
                question,
                options: &["recheck", "park"],
                recommendation: None,
                attempt: key,
            },
            now_ms,
        )
    }

    /// The checks read at the merge watch attempt `a`'s PR head, which is
    /// the head its `pr-checks` stage passed at, before the merge
    /// question: whether to ask it. Checks seen earlier at the head and
    /// absent now hold it, with no young-head window. Red or no checks
    /// is the `pr` question and no fixer; a lookup that fails is retried
    /// quietly for `PR_ERROR_GRACE_MS`. The record keeps `open` and gains
    /// what was read.
    fn checks_before_merge(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        now_ms: u64,
    ) -> Result<bool> {
        let Some(pr) = a.pr.clone() else {
            return Ok(true);
        };
        let reading = self
            .prs_for(&pr.provider)
            .checks(&pr.repo, pr.number, &pr.head);
        self.health.borrow_mut().gh_call(&reading);
        let reading = match reading {
            Ok(reading) => reading,
            Err(e) => {
                log::warn!("ticket {} {}/{}: {e:#}", t.id, a.stage, a.context);
                // Not `record_pr_error`: it blanks the URL, and every
                // later reading would log the PR as new.
                let record = record_of(t, &a.stage, a.n);
                let mut since = now_ms;
                if let Some(r) = &mut record.pr {
                    since = r.error_since_ms.unwrap_or(now_ms);
                    r.error_since_ms = Some(since);
                }
                self.save_ticket(t, now_ms)?;
                if now_ms.saturating_sub(since) >= PR_ERROR_GRACE_MS {
                    let question = format!(
                        "the checks of PR #{} could not be read for an hour: {e:#}",
                        pr.number
                    );
                    self.ask_pr(t, ps, a, &question, now_ms)?;
                }
                return Ok(false);
            }
        };
        let seen = seen_at(t, &a.context, &pr.provider, &pr.repo, &pr.head);
        let CheckReading { checks, read } = hold_missing(&seen, reading);
        if let Some(r) = &mut record_of(t, &a.stage, a.n).pr {
            r.checks_read.clone_from(&read);
            r.error_since_ms = None;
        }
        let question = match &checks {
            Checks::Passed => {
                cancel_pending(t, a, "pr");
                self.save_ticket(t, now_ms)?;
                return Ok(true);
            }
            Checks::Pending => {
                self.save_ticket(t, now_ms)?;
                return Ok(false);
            }
            Checks::None => format!(
                "PR #{} reports no checks at {}, the head its checks passed at; see why on the provider, then answer recheck",
                pr.number,
                short_head(&pr.head)
            ),
            Checks::Failed(names) => failed_question(pr.number, names, &read),
        };
        self.save_ticket(t, now_ms)?;
        self.ask_pr(t, ps, a, &question, now_ms)?;
        Ok(false)
    }

    /// Whether the merge question of attempt `a` waits on the lanes its
    /// lane names in `merge_after`, worked out again from the record
    /// and, for a merged lane whose base pipeline is waited on, the
    /// provider. A release already recorded is final for the attempt and
    /// reads nothing.
    fn merge_hold(&self, t: &Ticket, p: &Pipeline, a: &Attempt, now_ms: u64) -> Hold {
        if let Some(released) = a.waits.as_ref().and_then(|w| w.released.clone()) {
            return Hold::Released(released);
        }
        let Some(lane) = p.lane(&a.context) else {
            return Hold::Free;
        };
        let chosen: Vec<&str> = t
            .lanes
            .iter()
            .filter(|l| l.chosen)
            .map(|l| l.name.as_str())
            .collect();
        let deps = lane.merge_after_among(&chosen);
        if deps.is_empty() {
            return Hold::Free;
        }
        if let Some(carried) = carried_release(t, p, a) {
            return carried;
        }
        let deploy = lane.deploy_wait();
        let mut plain = Vec::new();
        let mut but = Vec::new();
        let mut first = None;
        for dep in deps {
            let ended = match self.dependency(t, a, dep, deploy, now_ms) {
                Dep::Holds(wait) => {
                    let since = a
                        .waits
                        .as_ref()
                        .filter(|w| w.lane == wait.lane && w.until == wait.until)
                        .map_or(now_ms, |w| w.since_ms);
                    return Hold::Held(MergeWait {
                        since_ms: since,
                        ..wait
                    });
                }
                Dep::Ends(wait, clause, is_plain) => {
                    if is_plain {
                        plain.push(clause);
                    } else {
                        but.push(clause);
                    }
                    wait
                }
            };
            first.get_or_insert(ended);
        }
        let released = if but.is_empty() {
            Released {
                clause: plain.join("; "),
                plain: true,
            }
        } else {
            Released {
                clause: but.join(", and "),
                plain: false,
            }
        };
        let wait = first.expect("a lane was waited on");
        Hold::Release(MergeWait {
            released: Some(released),
            since_ms: now_ms,
            ..wait
        })
    }

    /// Where the merge of the dependent attempt `a` stands against lane
    /// `dep`: still held, or done with the clause its question names.
    fn dependency(
        &self,
        t: &Ticket,
        a: &Attempt,
        dep: &str,
        deploy: DeployWait<'_>,
        now_ms: u64,
    ) -> Dep {
        let wait = |until, commit: Option<&String>, run: Option<String>| MergeWait {
            lane: dep.to_owned(),
            until,
            step: match until {
                WaitUntil::Deploy => match deploy {
                    DeployWait::Step(step) => Some(step.to_owned()),
                    DeployWait::Merge | DeployWait::Run => None,
                },
                WaitUntil::Merge => None,
            },
            commit: commit.cloned(),
            run,
            since_ms: now_ms,
            released: None,
        };
        let latest = t
            .attempts
            .iter()
            .filter(|x| x.stage == a.stage && x.context == dep && x.kind == AttemptKind::GateOnly)
            .max_by_key(|x| x.n);
        let Some(latest) = latest else {
            return Dep::Holds(wait(WaitUntil::Merge, None, None));
        };
        if let Some(unmerged) = unmerged(dep, latest, wait(WaitUntil::Merge, None, None)) {
            return unmerged;
        }
        let pr = latest.pr.as_ref();
        let commit = pr.and_then(|pr| pr.merge_commit.as_ref());
        let merged_as = match commit {
            Some(c) => format!("{dep} merged as {}", short_head(c)),
            None => format!("{dep} merged"),
        };
        let step = match deploy {
            DeployWait::Merge => {
                return Dep::Ends(wait(WaitUntil::Merge, commit, None), merged_as, true);
            }
            DeployWait::Run => None,
            DeployWait::Step(step) => Some(step),
        };
        // Bitbucket's run reads were never run against a pipeline (spike
        // 16), so a wait there never ends in "merge it there".
        let (commit, pr) = match (commit, pr) {
            (Some(commit), Some(pr)) if pr.provider != "bitbucket" => (commit, pr),
            (Some(commit), Some(_)) => {
                let clause = format!(
                    "{dep}'s base pipeline is on Bitbucket, where Dispatch does not read it; check it there"
                );
                return Dep::Ends(wait(WaitUntil::Deploy, Some(commit), None), clause, false);
            }
            _ => {
                let clause = format!(
                    "{dep}'s merge commit was not reported, so its base pipeline was not read"
                );
                return Dep::Ends(wait(WaitUntil::Deploy, None, None), clause, false);
            }
        };
        let read = self
            .prs_for(&pr.provider)
            .commit_run(&pr.repo, commit, step);
        self.health.borrow_mut().gh_call(&read);
        let ended = latest.ended_ms.unwrap_or(now_ms);
        let within = |ms: u64| now_ms < ended.saturating_add(ms);
        let pipeline = match step {
            Some(step) => format!("{dep}'s base pipeline step {step:?}"),
            None => format!("{dep}'s base pipeline"),
        };
        let holds = |run: String| Dep::Holds(wait(WaitUntil::Deploy, Some(commit), Some(run)));
        let ends = |clause: String, plain: bool| {
            Dep::Ends(wait(WaitUntil::Deploy, Some(commit), None), clause, plain)
        };
        match read {
            Ok(Checks::Passed) => ends(format!("{merged_as} and {pipeline} passed"), true),
            Ok(Checks::Failed(names)) => match step {
                Some(_) => ends(format!("{pipeline} failed"), false),
                None => ends(format!("{pipeline} failed at {}", names.join(", ")), false),
            },
            Ok(Checks::Pending) if within(BASE_RUN_WAIT_MS) => holds("pending".to_owned()),
            Ok(Checks::Pending) => ends(
                format!(
                    "{pipeline} has not finished after {} minutes",
                    BASE_RUN_WAIT_MS / 60_000
                ),
                false,
            ),
            Ok(Checks::None) if within(PR_YOUNG_HEAD_MS) => holds("none".to_owned()),
            Ok(Checks::None) => ends(
                format!("{pipeline} reported nothing on {}", short_head(commit)),
                false,
            ),
            Err(e) if within(BASE_RUN_WAIT_MS) => holds(format!("error: {e:#}")),
            Err(e) => ends(format!("{pipeline} could not be read: {e:#}"), false),
        }
    }

    /// The commit a merged pull request merged as, read by number when
    /// the reading that saw it merged did not say; `None` when it cannot
    /// be read.
    fn merge_commit_by_number(&self, target: &PrTarget, number: u64) -> Option<String> {
        let read = self
            .prs_for(&target.provider)
            .by_number(&target.repo, number);
        self.health.borrow_mut().gh_call(&read);
        match read {
            Ok(pr) => pr.merge_commit,
            Err(e) => {
                log::info!("PR #{number}: its merge commit could not be read: {e:#}");
                None
            }
        }
    }

    /// Every context of the ticket whose PR has not merged sent back from
    /// the merge watch it stands at to the `pr-checks` stage `k`, not yet
    /// refreshed there, so that stage brings the branches up and reads
    /// the checks again. The completed attempts of those contexts at the
    /// stages from `k` to the watch are cancelled, so a gate between
    /// judges the new head. Refused, with the reason, while a tree the
    /// refresh would bring up, or a lane-less context's own tree, is not
    /// clean (the refresh would leave it and a rebaser would be started
    /// into it), while a lane's PR was pushed past the head its checks
    /// passed at and its tree is not there (the refresh would overwrite
    /// the push), while a
    /// stage between is not gate-only (it would run again, and spend),
    /// or while a rebaser is at work at the watch.
    fn back_to_checks(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        k: usize,
        why: &str,
        now_ms: u64,
    ) -> Result<Result<(), String>> {
        let at = t.stage;
        let Some(stage) = p.stages.get(at).cloned() else {
            return Ok(Err("the ticket is past its last stage".to_owned()));
        };
        if let Some(between) = p
            .stages
            .get(k + 1..at)
            .unwrap_or_default()
            .iter()
            .find(|s| s.kind() != StageKind::GateOnly)
        {
            return Ok(Err(format!(
                "{} lies between and would run again",
                between.name
            )));
        }
        // The refresh at `k` brings up every chosen lane that has not
        // merged, and a context without a lane works in its own tree.
        let mut trees: Vec<(Option<String>, PathBuf)> = t
            .lanes
            .iter()
            .filter(|l| l.chosen && !merged_in(t, p, &l.name))
            .map(|l| (Some(l.name.clone()), l.worktree.clone()))
            .collect();
        let base = self.base_tree(ps, p);
        for (_, cwd, lane) in Self::contexts(t, p, &stage, &base) {
            if lane.is_none() && !trees.iter().any(|(_, tree)| *tree == cwd) {
                trees.push((None, cwd));
            }
        }
        let refused = self.tree_refusals(t, p, &stage, &trees)?;
        if !refused.is_empty() {
            return Ok(Err(refused.join("; ")));
        }
        if let Some(busy) = t
            .attempts
            .iter()
            .find(|a| a.stage == stage.name && a.is_open() && a.kind != AttemptKind::GateOnly)
        {
            return Ok(Err(format!("a rebaser is at work in {}", busy.context)));
        }
        let reason = format!("{SENT_BACK_FROM}{}: {why}", stage.name);
        let cancelled = AttemptState::Cancelled {
            reason: reason.clone(),
        };
        for a in t
            .attempts
            .iter_mut()
            .filter(|a| a.stage == stage.name && a.is_open())
        {
            a.state = cancelled.clone();
            a.ended_ms = Some(now_ms);
        }
        for s in &p.stages[k..at] {
            for (ctx, _, _) in Self::contexts(t, p, s, &base) {
                if merged_in(t, p, &ctx) {
                    continue;
                }
                if let Some(done) = t
                    .attempts
                    .iter_mut()
                    .filter(|a| {
                        a.stage == s.name && a.context == ctx && a.kind == AttemptKind::GateOnly
                    })
                    .max_by_key(|a| a.n)
                    .filter(|a| a.state == AttemptState::Complete)
                {
                    done.state = cancelled.clone();
                    done.ended_ms = Some(now_ms);
                }
            }
        }
        for d in t
            .decisions
            .iter_mut()
            .filter(|d| d.pending() && d.stage == stage.name)
        {
            d.state = DecisionState::Cancelled;
        }
        t.stage = k;
        t.refreshed_stage = None;
        log::info!(
            "ticket {} {}: sent back to {}: {why}",
            t.id,
            stage.name,
            p.stages[k].name
        );
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)?;
        Ok(Ok(()))
    }

    /// Why each of `trees` stops a trip back from the watch `stage`: its
    /// lane's PR was pushed past it, or it is not clean.
    fn tree_refusals(
        &mut self,
        t: &Ticket,
        p: &Pipeline,
        stage: &Stage,
        trees: &[(Option<String>, PathBuf)],
    ) -> Result<Vec<String>> {
        let mut refused = Vec::new();
        for (lane, tree) in trees {
            // The refresh pushes with a lease on the head the records
            // last saw, which after a hand push is that push's own.
            if let Some(lane) = lane
                && let Some(a) = t
                    .attempts
                    .iter()
                    .rfind(|a| a.stage == stage.name && a.context == *lane && a.is_open())
                && matches!(merge_checks(t, p, a), MergeChecks::Moved(_))
                && let Some(pr) = &a.pr
                && !same_commit(&self.git.head(tree)?, &pr.head)
            {
                refused.push(format!(
                    "the PR of lane {lane} is at {} and its tree at {} is not",
                    short_head(&pr.head),
                    tree.display()
                ));
            }
            if !self.tree_clean(t, p, tree, lane.as_deref())? {
                refused.push(match lane {
                    Some(lane) => {
                        format!("the tree of lane {lane} at {} is not clean", tree.display())
                    }
                    None => format!("the tree at {} is not clean", tree.display()),
                });
            }
        }
        Ok(refused)
    }

    /// A `recheck` answered on the merge decision: the owner says the
    /// branch is put right, so the ticket goes back through the
    /// `pr-checks` stage before the watch whatever the last trip back
    /// left, unless a tree is not clean or a pull request cannot be
    /// read, in which case the decision is asked again saying so. A pull
    /// request merged since the last reading is read again on the next
    /// pass instead, so a merged branch is not rebased and pushed; so is
    /// a watch with no such stage.
    fn merge_recheck(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        decision: &str,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        let Some((stage, number)) = attempt else {
            return Ok(());
        };
        // A merge asked with a "but" (a pipeline failed, not finished or
        // not read) is worked out again; a plain one stands.
        if let Some(a) = find_attempt_mut(t, stage, *number)
            && let Some(wait) = &mut a.waits
            && wait.released.as_ref().is_some_and(|r| !r.plain)
        {
            wait.released = None;
            self.save_ticket(t, now_ms)?;
        }
        let back = p
            .stages
            .iter()
            .position(|s| &s.name == stage)
            .filter(|&at| at == t.stage)
            .and_then(|at| checks_before(p, at));
        let Some(back) = back else {
            recheck_pr(t, attempt);
            return Ok(());
        };
        let watch = p.stages[t.stage].clone();
        let reason = match self.merged_unread(t, ps, p, &watch)? {
            Ok(true) => {
                for a in t
                    .attempts
                    .iter_mut()
                    .filter(|a| &a.stage == stage && a.is_open())
                {
                    if let Some(pr) = &mut a.pr {
                        pr.checked_ms = 0;
                    }
                }
                return Ok(());
            }
            Ok(false) => {
                // After a hand push past the pass, a refresh of a tree
                // still at the old head would push it with a lease on
                // the new one and overwrite the push: the same question
                // stands until the tree is brought up.
                if let Some(a) = find_attempt(t, stage, *number).cloned()
                    && matches!(merge_checks(t, p, &a), MergeChecks::Moved(_))
                    && !self.tree_at_pr(t, ps, p, &watch, &a)?
                {
                    return self.ask_merge(t, ps, p, &a, decision, None, now_ms);
                }
                match self.back_to_checks(t, ps, p, back, "recheck answered", now_ms)? {
                    Ok(()) => return Ok(()),
                    Err(reason) => reason,
                }
            }
            Err(reason) => reason,
        };
        let Some(a) = find_attempt(t, stage, *number).cloned() else {
            return Ok(());
        };
        let held = format!(
            "recheck was answered, but it was not sent back through {}: {reason}. Fix it there, then answer recheck.",
            p.stages[back].name
        );
        self.ask_merge(t, ps, p, &a, decision, Some(&held), now_ms)
    }

    /// Whether the tree of attempt `a`'s context at the watch `stage` is
    /// at the head its PR was last read at.
    fn tree_at_pr(
        &self,
        t: &Ticket,
        ps: &ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
    ) -> Result<bool> {
        let Some(pr) = &a.pr else {
            return Ok(false);
        };
        let Some((_, cwd, _)) = Self::contexts(t, p, stage, &self.base_tree(ps, p))
            .into_iter()
            .find(|(ctx, _, _)| *ctx == a.context)
        else {
            return Ok(false);
        };
        Ok(same_commit(&self.git.head(&cwd)?, &pr.head))
    }

    /// Whether a pull request the merge watch `stage` still waits on
    /// has merged since it was last read, each read again now. A
    /// target or a reading that fails is the reason it cannot be told.
    fn merged_unread(
        &mut self,
        t: &Ticket,
        ps: &ProjectState,
        p: &Pipeline,
        stage: &Stage,
    ) -> Result<Result<bool, String>> {
        let provider = match &stage.gate {
            Some(Gate::External { provider, .. }) => provider.as_deref(),
            _ => None,
        };
        for (ctx, cwd, lane) in Self::contexts(t, p, stage, &self.base_tree(ps, p)) {
            if merged_in(t, p, &ctx) {
                continue;
            }
            let origin = self.git.remote_url(&cwd)?;
            let target = match pr_target(t, p, stage, lane.as_deref(), provider, origin) {
                Ok(target) => target,
                Err(why) => return Ok(Err(why)),
            };
            match self.find_pr(&target) {
                Ok(Some(pr)) if pr.state == "merged" => return Ok(Ok(true)),
                Ok(_) => {}
                Err(e) => {
                    return Ok(Err(format!(
                        "the pull request for {} could not be read: {e:#}",
                        target.branch
                    )));
                }
            }
        }
        Ok(Ok(false))
    }

    /// The provider reports the merge: the attempt completes at the
    /// merged head and the merge decision reads as answered by Dispatch.
    fn merged(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        decision: &str,
        pr: &crate::github::PullRequest,
        now_ms: u64,
    ) -> Result<()> {
        let record = record_of(t, &a.stage, a.n);
        record.head = Some(pr.head.clone());
        record.state = AttemptState::Complete;
        record.ended_ms = Some(now_ms);
        // A question about its checks is moot once it merged by hand.
        cancel_pending(t, a, "pr");
        let key = (a.stage.clone(), a.n);
        for d in t
            .decisions
            .iter_mut()
            .filter(|d| d.pending() && d.name == decision && d.attempt.as_ref() == Some(&key))
        {
            d.state = DecisionState::Answered {
                answer: "merged".into(),
                note: None,
                by: BY_DISPATCH.into(),
                at_ms: now_ms,
                acted: true,
            };
        }
        log::info!(
            "ticket {} {}/{} PR #{} merged",
            t.id,
            a.stage,
            a.context,
            pr.number
        );
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// A provider that could not be read: noted on the attempt and
    /// retried quietly, until it has failed for `PR_ERROR_GRACE_MS`;
    /// then the question to ask.
    fn record_pr_error(
        &mut self,
        t: &mut Ticket,
        a: &Attempt,
        target: &PrTarget,
        head: &str,
        e: &anyhow::Error,
        now_ms: u64,
    ) -> Result<Option<String>> {
        log::warn!("ticket {} {}/{}: {e:#}", t.id, a.stage, a.context);
        let since =
            a.pr.as_ref()
                .and_then(|pr| pr.error_since_ms)
                .unwrap_or(now_ms);
        record_of(t, &a.stage, a.n).pr = Some(PullRequestRecord {
            number: 0,
            url: String::new(),
            checks: format!("error: {e:#}"),
            error_since_ms: Some(since),
            checks_read: carried_reads(a, head),
            ..target.record(head, now_ms)
        });
        self.save_ticket(t, now_ms)?;
        if now_ms.saturating_sub(since) < PR_ERROR_GRACE_MS {
            return Ok(None);
        }
        Ok(Some(format!(
            "the pull request for {} in {} could not be read for an hour: {e:#}",
            target.branch, target.repo
        )))
    }

    fn finish_gate_only(&mut self, t: &mut Ticket, stage: &Stage, now_ms: u64) -> Result<()> {
        let n = u32::try_from(t.attempts_of(&stage.name).count()).unwrap_or(u32::MAX) + 1;
        t.attempts.push(new_attempt(
            &stage.name,
            n,
            "root",
            AttemptKind::GateOnly,
            AttemptState::Complete,
            BTreeMap::new(),
            now_ms,
        ));
        self.advance(t, now_ms)
    }

    pub(crate) fn advance(&mut self, t: &mut Ticket, now_ms: u64) -> Result<()> {
        t.stage += 1;
        self.record_entry(t, now_ms);
        self.save_ticket(t, now_ms)
    }

    // --- contexts and projects

    /// The stage's contexts, or `None` once the ticket is parked because
    /// the stage needs lanes it has not cut.
    pub(crate) fn contexts_or_park(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<Option<Contexts>> {
        let contexts = Self::contexts(t, p, stage, &self.base_tree(ps, p));
        if contexts.is_empty() {
            self.park(
                t,
                ps,
                &format!("stage {} needs lanes the ticket has not cut", stage.name),
                now_ms,
            )?;
            return Ok(None);
        }
        Ok(Some(contexts))
    }

    /// The contexts a stage runs in: `(name, cwd, lane)`. Empty when the
    /// stage needs lanes the ticket has not cut. A named lane runs only
    /// when it is chosen; every lane's tree is cut, so one not chosen
    /// would otherwise run a stage the ticket's work never touched.
    /// Unless the stage falls back to that lane's base: then it runs as
    /// `<lane>@base` in the lane's place in `base`, the project's base
    /// tree.
    pub(crate) fn contexts(t: &Ticket, p: &Pipeline, stage: &Stage, base: &Path) -> Contexts {
        let Some(tree) = primary_tree(t, p) else {
            return Vec::new();
        };
        if let Some(name) = stage.fallback_lane()
            && !t.lanes.iter().any(|l| l.name == name && l.chosen)
            && let Some(lane) = p.lane(name)
        {
            let cwd = base.join(&lane.path);
            return vec![(base_context(name), cwd, Some(name.to_owned()))];
        }
        match &stage.context {
            Context::Root => vec![("root".to_owned(), tree, None)],
            Context::Joined => vec![("joined".to_owned(), tree, None)],
            Context::Each => t
                .lanes
                .iter()
                .filter(|l| l.chosen)
                .map(|l| (l.name.clone(), l.worktree.clone(), Some(l.name.clone())))
                .collect(),
            Context::Lane(name) => t
                .lanes
                .iter()
                .filter(|l| &l.name == name && l.chosen)
                .map(|l| (l.name.clone(), l.worktree.clone(), Some(l.name.clone())))
                .collect(),
            Context::Lanes(names) => t
                .lanes
                .iter()
                .filter(|l| names.contains(&l.name) && l.chosen)
                .map(|l| (l.name.clone(), l.worktree.clone(), Some(l.name.clone())))
                .collect(),
        }
    }

    /// Whether a stage runs nowhere: it names one lane or a list of
    /// lanes, and the ticket chose none of them (or did not cut them).
    /// `contexts` is empty for it too, but a skipped stage advances
    /// where an `each` stage with no lane parks. A named lane's stage
    /// with `without_lane` never skips: it runs the lane's base.
    #[must_use]
    pub(crate) fn skipped(t: &Ticket, stage: &Stage) -> bool {
        if stage.fallback_lane().is_some() {
            return false;
        }
        let chosen = |name: &String| t.lanes.iter().any(|l| &l.name == name && l.chosen);
        match &stage.context {
            Context::Lane(lane) => !chosen(lane),
            Context::Lanes(lanes) => !lanes.iter().any(chosen),
            _ => false,
        }
    }

    /// The project's base tree brought to `lane`'s base and set up, right
    /// before a deploy of that base starts in it: the project's clone and
    /// the lane's (when it has a repository) detached at what their
    /// remotes have now, and the lane's `setup` run, every time, since
    /// the base moves between uses. Waits while another ticket's deploy
    /// runs there; fails when the tree has changes, which are never
    /// reset.
    pub(crate) fn refresh_base_tree(
        &mut self,
        t: &Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        name: &str,
    ) -> Result<BaseRefresh> {
        let Some(lane) = p.lane(name).cloned() else {
            return Ok(BaseRefresh::Fail(format!(
                "lane {name} is not in the pipeline"
            )));
        };
        // A resource of `count` above one, or a second pipeline of the
        // project, could otherwise move the tree under a running deploy.
        if let Some(other) = self.base_deploy_running(&t.project, Some(&t.id))? {
            if self.base_waits.get(&t.id) != Some(&other) {
                log::info!(
                    "ticket {} lane {name}: the base tree is in use by ticket {other}; waiting",
                    t.id
                );
                self.base_waits.insert(t.id.clone(), other);
            }
            return Ok(BaseRefresh::Wait);
        }
        self.base_waits.remove(&t.id);
        let tree = self.base_tree(ps, p);
        let cwd = tree.join(&lane.path);
        if let Some(why) = self.base_tree_changes(p, &tree)? {
            return Ok(BaseRefresh::Fail(why));
        }
        let clone = self.data.repo_dir(&p.project.name);
        let onto = format!("{}/{}", p.project.remote, p.project.base);
        if let Err(e) = self.detach_at(&clone, &p.project.remote, &onto, &tree) {
            return Ok(BaseRefresh::Fail(format!(
                "the base tree at {} could not be brought to {onto}: {e:#}",
                tree.display()
            )));
        }
        if ps.base_tree.is_none() {
            ps.base_tree = Some(tree.clone());
            self.save_project(ps)?;
        }
        if lane.repo.is_some() {
            let (lane_clone, remote, onto) = self.lane_base_ref(p, &lane);
            if let Err(e) = self.detach_at(&lane_clone, &remote, &onto, &cwd) {
                return Ok(BaseRefresh::Fail(format!(
                    "lane {name}: the base tree at {} could not be brought to {onto}: {e:#}",
                    cwd.display()
                )));
            }
        } else if !cwd.is_dir() {
            return Ok(BaseRefresh::Fail(format!(
                "lane {name}: {} is not in the base tree",
                cwd.display()
            )));
        }
        if !lane.setup.is_empty() {
            let env = env_for(t, Some(name), Some(p.lane_base(&lane)));
            let ran = match confine_for(t, p, Some(name), &[&tree], None) {
                Some(confine) => self.git.run_confined(&cwd, &lane.setup, &env, &confine),
                None => self
                    .git
                    .run(&cwd, &lane.setup, &env)
                    .map(|()| "unconfined".to_owned()),
            };
            match ran {
                Ok(header) => {
                    log::info!("ticket {} lane {name}: base setup done; {header}", t.id);
                }
                Err(e) => {
                    return Ok(BaseRefresh::Fail(format!(
                        "lane {name}: base setup failed: {e:#}"
                    )));
                }
            }
        }
        Ok(BaseRefresh::Ready)
    }

    /// Whether `cwd` is clean. In the root or joined context (`lane`
    /// is `None`) each lane of `t` with a repository of its own that is
    /// nested in `cwd` is read on its own terms: the ticket's tree holds
    /// every lane, chosen or not, and a clean one is untracked content
    /// there. A lane's own context keeps the plain check, since a lane
    /// at `.` shares its path with the ticket's tree and another lane's
    /// work is not its business. A lane without a repository is a
    /// directory of the tree and stays in its status.
    pub(crate) fn tree_clean(
        &self,
        t: &Ticket,
        p: &Pipeline,
        cwd: &Path,
        lane: Option<&str>,
    ) -> Result<bool> {
        is_clean_beside(&*self.git, cwd, &nested_lanes(&t.lanes, p, cwd, lane))
    }

    /// What has changed in the base tree, said as a failure's reason;
    /// `None` when it is clean or not made yet. The lanes nested in it
    /// are read on their own terms, as a close's preflight does.
    fn base_tree_changes(&self, p: &Pipeline, tree: &Path) -> Result<Option<String>> {
        if !tree.exists() {
            return Ok(None);
        }
        let nested: Vec<PathBuf> = p
            .lanes
            .iter()
            .filter(|l| l.repo.is_some())
            .map(|l| tree.join(&l.path))
            .collect();
        // `checkout --detach` would carry changes that do not conflict
        // along, so the tree would not be the base.
        let mut changed = crate::git::tree_changes(&*self.git, tree, &nested)?;
        for dir in nested.iter().filter(|d| d.is_dir()) {
            if !self.git.is_clean(dir)? {
                changed.push(dir.clone());
            }
        }
        if changed.is_empty() {
            return Ok(None);
        }
        let shown: Vec<String> = changed
            .iter()
            .take(3)
            .map(|c| c.display().to_string())
            .collect();
        let more = if changed.len() > 3 { ", …" } else { "" };
        Ok(Some(format!(
            "the base tree at {} has changes: {}{more}",
            tree.display(),
            shown.join(", ")
        )))
    }

    /// `dir` made or moved to a detached worktree of `clone` at what
    /// `remote` has for `rev` now.
    fn detach_at(&mut self, clone: &Path, remote: &str, rev: &str, dir: &Path) -> Result<()> {
        self.git.fetch(clone, remote)?;
        let sha = self.git.rev_parse(clone, rev)?;
        self.git.worktree_detached(clone, dir, &sha)
    }

    /// The Switchboard workspace the pipeline names, found or made once.
    fn ensure_space(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        now_ms: u64,
    ) -> Result<String> {
        if let Some(space) = self.known_space(ps, p)? {
            return Ok(space);
        }
        let reply = self.send(
            t,
            ps,
            None,
            "space",
            Body::SpaceNew {
                name: p.project.space.clone(),
            },
            now_ms,
        )?;
        ps.space
            .clone()
            .ok_or_else(|| anyhow!("space.new: {reply:?}"))
    }

    /// The Switchboard workspace the pipeline names, when the record
    /// has it or Switchboard lists it (saved then); `None` when it has
    /// yet to be made.
    pub(crate) fn known_space(
        &mut self,
        ps: &mut ProjectState,
        p: &Pipeline,
    ) -> Result<Option<String>> {
        if let Some(space) = &ps.space {
            return Ok(Some(space.clone()));
        }
        if let Reply::Spaces { spaces } = self.ask(Body::Spaces)?
            // The global space is listed as a view; it holds no projects.
            && let Some(s) = spaces
                .iter()
                .find(|s| !s.view && s.name == p.project.space)
        {
            ps.space = Some(s.id.clone());
            self.save_project(ps)?;
            return Ok(Some(s.id.clone()));
        }
        Ok(None)
    }

    /// The ticket's one Switchboard project, `#<n> <title>`, rooted at
    /// the ticket's tree; sessions in other lanes carry their own cwd.
    pub(crate) fn ensure_project(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        now_ms: u64,
    ) -> Result<String> {
        if let Some(id) = t.root_project.clone() {
            return Ok(id);
        }
        let root = primary_tree(t, p).ok_or_else(|| anyhow!("the ticket has no tree yet"))?;
        let space = self.ensure_space(t, ps, p, now_ms)?;
        let name = format!("{} {}", t.source.reference(), t.source.title);
        let reply = self.send(
            t,
            ps,
            None,
            "root-project",
            Body::ProjectAdd { space, name, root },
            now_ms,
        )?;
        t.root_project
            .clone()
            .ok_or_else(|| anyhow!("project.add: {reply:?}"))
    }

    // --- agent stages

    fn agent_stage(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<()> {
        // A command gate runs after the agent, in its context; a human
        // gate holds the agent's session open for the owner until they
        // answer it; an external gate parks.
        if let Some(Gate::External { check, .. }) = &stage.gate {
            return self.park(
                t,
                ps,
                &format!("stage {} ({check}) is not built in this slice", stage.name),
                now_ms,
            );
        }
        let Some(contexts) = self.contexts_or_park(t, ps, p, stage, now_ms)? else {
            return Ok(());
        };
        // Each served lane is set up before its service is, chosen or
        // not; a failure parks the ticket, as an agent's setup does.
        if Self::setup_due(t, stage, &contexts)
            && !self.ensure_stage_setup(t, ps, p, stage, &contexts, now_ms)?
        {
            return Ok(());
        }
        // The stage's services come up before any of its agents starts;
        // an agent already running is watched either way.
        let served = stage.services.is_empty() || self.ensure_services(t, ps, p, stage, now_ms)?;
        if !t.active() {
            return Ok(());
        }
        let mut all_complete = true;
        for (ctx, cwd, lane) in contexts {
            let last = latest_attempt(t, &stage.name, &ctx).cloned();
            match last {
                Some(a) if a.state == AttemptState::Complete => {}
                Some(a) if a.is_open() => {
                    all_complete = false;
                    let trust = p.policy.trust_folders;
                    if stage.held() {
                        let held = HeldCtx {
                            p,
                            stage,
                            cwd: Some(&cwd),
                            lane: lane.as_deref(),
                        };
                        self.poll_held(t, ps, &a, &held, trust, now_ms)?;
                    } else {
                        self.poll_agent(t, ps, p, &a, stage, &cwd, lane.as_deref(), trust, now_ms)?;
                    }
                }
                Some(a) => {
                    // Failed: a rerun waits on its decision, asked again
                    // if none is open (after a park). Sent back from a
                    // later human gate: the note is the answer.
                    all_complete = false;
                    let held = !served || held_in(t, &stage.name, &ctx);
                    let sent_back = sent_back(t, stage, &ctx);
                    if !held && (may_rerun(t, &a) || sent_back) {
                        self.start_agent(
                            t,
                            ps,
                            p,
                            stage,
                            &ctx,
                            &cwd,
                            lane.as_deref(),
                            next_n(t, &stage.name),
                            now_ms,
                        )?;
                    } else if served && asks_again(t, &a, sent_back) {
                        // Asked once its services are up, so the answer
                        // is about a run that could start.
                        self.ask_rerun(t, ps, &a, now_ms)?;
                    }
                }
                None => {
                    all_complete = false;
                    if served && !held_in(t, &stage.name, &ctx) {
                        let n = next_n(t, &stage.name);
                        self.start_agent(t, ps, p, stage, &ctx, &cwd, lane.as_deref(), n, now_ms)?;
                    }
                }
            }
            if !t.active() {
                return Ok(());
            }
        }
        if all_complete {
            self.advance(t, now_ms)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_agent(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        ctx: &str,
        cwd: &Path,
        lane: Option<&str>,
        n: u32,
        now_ms: u64,
    ) -> Result<()> {
        let operator = stage.operator.clone().unwrap_or_default();
        if !p.operators.contains_key(&operator) {
            return self.park(
                t,
                ps,
                &format!("stage {} names no operator", stage.name),
                now_ms,
            );
        }
        let commit_note = match self.count_commits(t, p, stage, cwd, lane, now_ms)? {
            CommitCount::Within(note) => note,
            CommitCount::Refused(reason) => {
                t.attempts.push(new_attempt(
                    &stage.name,
                    n,
                    ctx,
                    AttemptKind::Agent,
                    AttemptState::Starting,
                    BTreeMap::new(),
                    now_ms,
                ));
                return self.fail_attempt(t, ps, &stage.name, n, &reason, now_ms);
            }
        };
        let dir = self.attempt_dir(t, &stage.name, n, ctx)?;
        let artifacts = artifact_paths(stage, &dir);
        let evidence = make_evidence(stage, &dir)?;
        // A prompt naming a decision this runner did not set fails the
        // attempt, with a rerun offered, rather than reach the agent with
        // the field as written.
        let (mut prompt, env) =
            match stage_prompt(t, p, stage, &operator, lane, &artifacts, evidence.as_ref()) {
                Ok(rendered) => rendered,
                Err(e) => return self.fail_unrendered(t, ps, (&stage.name, ctx), n, &e, now_ms),
            };
        if let Some(moved) = lane
            .and_then(|l| t.lanes.iter().find(|x| x.name == l))
            .and_then(|l| l.refreshed.as_ref())
        {
            let _ = write!(
                prompt,
                "\n\nSince the plan was written the base moved from {} to {}, and the branch was brought up to it; read git log {}..{} for what changed.",
                moved.from, moved.to, moved.from, moved.to
            );
        }
        if let Some(note) = commit_note {
            prompt.push_str(&note);
        }
        if let Some(note) = held_note(stage, &artifacts) {
            prompt.push_str(&held_paragraph(note));
        }
        // The note is taken off only with the attempt that carries it:
        // a launch that stops short (a setup still running) keeps it.
        let key = rework_key(&stage.name, ctx);
        let note = t.rework.get(&key).map(String::as_str);
        if let Some(opening) = keep_paragraph(t, p, stage, ctx, note) {
            prompt.insert_str(0, &opening);
        } else if let Some(note) = note {
            prompt.push_str("\n\nThe user looked at the previous attempt and sent it back: ");
            prompt.push_str(note);
        }
        let rework = t.rework.contains_key(&key).then_some(key);
        let env_sets = env_sets(p.operators.get(&operator), Some(stage));
        let spec = AgentSpec {
            vars: arg_vars(t, p, &stage.name, lane, &artifacts, evidence.as_ref()),
            operator,
            prompt,
            artifacts,
            clone_of: None,
            pr: None,
            rework,
            env,
            env_sets,
            evidence,
            role: if stage.held() {
                wire::DispatchRole::Attended
            } else {
                wire::DispatchRole::Unattended
            },
        };
        self.launch_agent(t, ps, p, &stage.name, ctx, cwd, n, spec, now_ms)
    }

    /// The branch's commits against `stage`'s limit, read in the lane
    /// at the head the stage starts at, after any refresh: a commit made
    /// after the code review, by anyone, is counted. A git count, never
    /// what the forge reports. A stage whose agent already launched in
    /// this context passed the count then; what the branch holds now
    /// includes that agent's own commits, so a rerun is not counted.
    fn count_commits(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        stage: &Stage,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<CommitCount> {
        let Some(limit) = p.commit_limit(stage) else {
            return Ok(CommitCount::Within(None));
        };
        let ctx = lane.unwrap_or("root");
        if t.attempts_of(&stage.name)
            .any(|a| a.context == ctx && a.agent.is_some())
        {
            return Ok(CommitCount::Within(None));
        }
        let base = self.base_of(t, p, cwd, lane, now_ms)?;
        let commits = match self
            .git
            .head(cwd)
            .and_then(|head| self.git.commits(cwd, &base, &head))
        {
            Ok(c) => c,
            Err(e) => {
                return Ok(CommitCount::Refused(format!(
                    "the commits since {base} could not be read: {e:#}"
                )));
            }
        };
        let listed = || {
            commits
                .iter()
                .map(|c| format!("{} {}", crate::events::short(&c.sha), c.subject()))
                .collect::<Vec<_>>()
        };
        if commits.len() > limit {
            return Ok(CommitCount::Refused(format!(
                "the branch holds {} commits since {}, and the pipeline allows {limit} at {}: {}; amend or fold them by hand in {} and answer rerun, which counts again",
                commits.len(),
                crate::events::short(&base),
                stage.name,
                listed().join("; "),
                cwd.display()
            )));
        }
        if limit == 1 || commits.len() < 2 {
            return Ok(CommitCount::Within(None));
        }
        let kept: Vec<&str> = commits[..commits.len() - 1]
            .iter()
            .map(crate::history::Commit::subject)
            .collect();
        Ok(CommitCount::Within(Some(format!(
            "\n\nThe branch carries {} commits by the pipeline's declaration: the earlier ones are kept as their own ({}). Name them in the body under a Commits line.",
            commits.len(),
            kept.join("; ")
        ))))
    }

    /// The attempt's own directory under the ticket's, made.
    pub(crate) fn attempt_dir(
        &self,
        t: &Ticket,
        stage: &str,
        n: u32,
        ctx: &str,
    ) -> Result<PathBuf> {
        let dir = self
            .data
            .ticket_dir(&t.id)
            .join(stage)
            .join(n.to_string())
            .join(ctx);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// One agent attempt started: the record and its request written
    /// together. A `clone_of` makes the session from that session's
    /// transcript instead of fresh, so it knows what it is continuing.
    #[allow(clippy::too_many_arguments)]
    fn launch_agent(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &str,
        ctx: &str,
        cwd: &Path,
        n: u32,
        spec: AgentSpec,
        now_ms: u64,
    ) -> Result<()> {
        let operator = &p.operators[&spec.operator];
        let project = match self.ensure_project(t, ps, p, now_ms) {
            Ok(id) => id,
            // Switchboard refusing the project parks the ticket; the
            // socket failing says nothing about the ticket, so the
            // pass ends and the next one asks again.
            Err(e) if e.is::<SocketDown>() => return Err(e),
            Err(e) => return self.park(t, ps, &format!("stage {stage}: {e:#}"), now_ms),
        };
        if !self.ensure_setup(t, ps, p, cwd, now_ms)? {
            return Ok(());
        }
        let dir = self.attempt_dir(t, stage, n, ctx)?;
        let mut attempt = new_attempt(
            stage,
            n,
            ctx,
            AttemptKind::Agent,
            AttemptState::Starting,
            spec.artifacts,
            now_ms,
        );
        attempt.project = Some(project.clone());
        attempt.pr = spec.pr;
        attempt.evidence = spec.evidence;
        attempt.agent = Some(operator.kind.word().to_owned());
        // Not saved here: `send` writes the attempt and its request in
        // one go, so no record ever shows the one without the other.
        t.attempts.push(attempt);
        // Failed before the note is taken off, so a rerun still has it.
        let mut prompt = spec.prompt;
        if let Err(reason) = self.with_env_sentence(&mut prompt, &spec.env_sets) {
            return self.fail_attempt(t, ps, stage, n, &reason, now_ms);
        }
        // A clone launches with its source's flags and takes none here.
        let args = if spec.clone_of.is_some() {
            Vec::new()
        } else {
            match operator_args(&spec.operator, operator, &spec.vars) {
                Ok(args) => args,
                Err(reason) => return self.fail_attempt(t, ps, stage, n, &reason, now_ms),
            }
        };
        if let Some(key) = &spec.rework {
            t.rework.remove(key);
        }
        let notes = session_notes(t, stage, n, "");
        let body = if let Some(source) = spec.clone_of {
            Body::SessionClone {
                source,
                name: spec.operator,
                prompt,
                notes,
                env_sets: spec.env_sets,
                dispatch_role: Some(spec.role),
                proof: None,
            }
        } else {
            let mut name = spec.operator;
            if spec.role == wire::DispatchRole::Attended
                && let Some(s) = p.stages.iter().find(|s| s.name == stage)
            {
                name = held_name(t, p, s, ctx);
            }
            let text = SessionText {
                name,
                args,
                prompt,
                notes,
                env: spec.env,
                env_sets: spec.env_sets,
                role: spec.role,
            };
            fresh_session(operator, project, cwd, &dir, text)
        };
        let reply = self.send(t, ps, Some((stage.to_owned(), n)), "session", body, now_ms)?;
        if let Reply::Failed { reason } = reply {
            self.fail_attempt(
                t,
                ps,
                stage,
                n,
                &format!("could not start: {reason}"),
                now_ms,
            )?;
        }
        Ok(())
    }

    /// `prompt` with the sentence on running commands through
    /// `switchboard-env` when the session is granted `sets`; `Err` when
    /// it is and there is no `switchboard-env` to name.
    pub(crate) fn with_env_sentence(
        &self,
        prompt: &mut String,
        sets: &[String],
    ) -> std::result::Result<(), String> {
        if sets.is_empty() {
            return Ok(());
        }
        let Some(bin) = &self.env_bin else {
            return Err("switchboard-env not found beside dispatch".into());
        };
        prompt.push_str("\n\n");
        prompt.push_str(&env_sentence(bin));
        Ok(())
    }

    /// What a command gate of `stage` runs under: nothing for a stage
    /// without `env`; otherwise `switchboard-env exec --` in front of its
    /// argv, and the runner's record id and token in its environment, so
    /// it resolves the runner's grants without relying on what it
    /// inherits. `Err` is why the gate cannot run.
    pub(crate) fn gate_env(
        &self,
        stage: &Stage,
        env: &mut Vec<(String, String)>,
    ) -> std::result::Result<Vec<String>, String> {
        if stage.env.is_empty() {
            return Ok(Vec::new());
        }
        let Some(creds) = &self.credentials else {
            return Err(format!(
                "stage {} needs credentials (env), but this runner has no Switchboard record: start it from the Dispatch overview",
                stage.name
            ));
        };
        let Some(bin) = &self.env_bin else {
            return Err("switchboard-env not found beside dispatch".into());
        };
        env.push((wire::RECORD_ID_ENV.to_owned(), creds.record.clone()));
        env.push((wire::RECORD_TOKEN_ENV.to_owned(), creds.token.clone()));
        Ok(vec![
            bin.display().to_string(),
            "exec".to_owned(),
            "--".to_owned(),
        ])
    }

    /// A PR the provider says cannot go in as it stands (it conflicts
    /// with its base, or its checks are red): the policy's operator for
    /// that runs in the lane, cloned from the lane's last finished agent
    /// so it knows the change, once per head and at most the policy's
    /// cap; otherwise, or without such an operator, it is a question.
    /// With every slot taken nothing starts: the ticket is marked
    /// waiting, and the pull request is read again as soon as one is
    /// free.
    #[allow(clippy::too_many_arguments)]
    fn remedy(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        cwd: &Path,
        lane: Option<&str>,
        pr: &crate::github::PullRequest,
        remedy: &Remedy,
        now_ms: u64,
    ) -> Result<()> {
        // A failed agent's rerun question is answered first.
        if t.decisions
            .iter()
            .any(|d| d.pending() && d.stage == a.stage && d.name == "rerun")
        {
            return Ok(());
        }
        if let Some(why) = remedy_reason(t, p, a, pr, remedy) {
            return self.ensure_decision(
                t,
                ps,
                Ask {
                    stage: &a.stage,
                    name: "pr",
                    kind: DecisionKind::Permission,
                    question: format!(
                        "{} ({}): PR #{} {}; {why}",
                        a.stage,
                        a.context,
                        pr.number,
                        remedy.problem()
                    ),
                    options: &["recheck", "park"],
                    recommendation: None,
                    attempt: Some((a.stage.clone(), a.n)),
                },
                now_ms,
            );
        }
        if self.waits_for_slot(t, p) {
            self.slot.remedies.insert(a.context.clone());
            return Ok(());
        }
        self.start_remedy(t, ps, p, a, cwd, lane, pr, remedy, now_ms)
    }

    /// The remedy's operator started in the lane, cloned from the lane's
    /// last finished agent, with the PR's head on its record.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn start_remedy(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        cwd: &Path,
        lane: Option<&str>,
        pr: &crate::github::PullRequest,
        remedy: &Remedy,
        now_ms: u64,
    ) -> Result<()> {
        let operator = remedy.operator(p).unwrap_or_default();
        let n = next_n(t, &a.stage);
        let dir = self.attempt_dir(t, &a.stage, n, &a.context)?;
        let notes = dir.join("notes.md");
        let lane_record = lane.and_then(|l| t.lanes.iter().find(|x| x.name == l));
        let base = lane_record.and_then(|l| p.lane(&l.name)).map_or_else(
            || p.project.base.clone(),
            |l| crate::base::lane_start(t, p, l),
        );
        let rebase = rebase_clause(t, p, lane, &base);
        let artifacts = BTreeMap::from([("notes".to_owned(), notes.clone())]);
        let vars = arg_vars(t, p, &a.stage, lane, &artifacts, None);
        // Only a rebase reads the owner's `recheck` notes; a fixer's
        // work is the failing checks.
        let mut prompt = match remedy {
            Remedy::Rebase => rebase_notes(t, p, lane, Rebaser::PullRequest),
            Remedy::Fix(..) => String::new(),
        };
        match guidance_prelude(&p.operators[&operator].guidance, &vars) {
            Ok(guidance) => prompt.push_str(&guidance),
            Err(err) => {
                return self.fail_unrendered(t, ps, (&a.stage, &a.context), n, &err, now_ms);
            }
        }
        let plan = plan_clause(t, p, lane);
        let branch = lane_record.map_or("", |l| l.branch.as_str());
        let _ = write!(
            prompt,
            "PR #{} ({}) for branch {branch} ",
            pr.number, pr.url
        );
        match remedy {
            Remedy::Rebase => {
                let _ = write!(
                    prompt,
                    "conflicts with {base}. In {}: fetch, rebase the branch onto {base}{rebase}, resolve every conflict keeping the change's intent{plan}, run the checks, then push with --force-with-lease.",
                    cwd.display()
                );
            }
            Remedy::Fix(names, _) => {
                let _ = write!(
                    prompt,
                    "has failing checks: {}. In {}: read why they failed (gh pr checks {} and gh run view --log-failed for the failed run), fix the cause on the branch keeping the change's intent{plan}, run the checks here, commit, then push. Fix the change, not the checks, unless the check itself is what this change adds.",
                    names.join(", "),
                    cwd.display(),
                    pr.number
                );
            }
        }
        let _ = write!(
            prompt,
            " Write what you did and why to {}.",
            notes.display()
        );
        let evidence = remedy_evidence(p, &operator, &dir, &notes, &mut prompt)?;
        let clone_of = lane_clone_of(t, &a.context);
        let mut record = PullRequestRecord {
            provider: String::new(),
            repo: String::new(),
            number: pr.number,
            url: pr.url.clone(),
            head: pr.head.clone(),
            checks: remedy.tag(),
            checked_ms: now_ms,
            error_since_ms: None,
            merge_commit: None,
            checks_read: Vec::new(),
        };
        if let Some(seen) = &a.pr {
            record.provider.clone_from(&seen.provider);
            record.repo.clone_from(&seen.repo);
        }
        log::info!(
            "ticket {} {}/{} PR #{} {}; {operator} starting{}",
            t.id,
            a.stage,
            a.context,
            pr.number,
            remedy.problem(),
            clone_of
                .as_deref()
                .map(|s| format!(" from {s}"))
                .unwrap_or_default()
        );
        let env_sets = env_sets(
            p.operators.get(&operator),
            p.stages.iter().find(|s| s.name == a.stage),
        );
        let spec = AgentSpec {
            vars,
            operator,
            prompt,
            artifacts,
            clone_of,
            pr: Some(record),
            rework: None,
            env: BTreeMap::new(),
            env_sets,
            evidence,
            role: wire::DispatchRole::Unattended,
        };
        let (stage_name, ctx) = (a.stage.clone(), a.context.clone());
        self.launch_agent(t, ps, p, &stage_name, &ctx, cwd, n, spec, now_ms)
    }

    /// What Switchboard says about the attempt's session, and what that
    /// makes of the attempt.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn poll_agent(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        stage: &Stage,
        cwd: &Path,
        lane: Option<&str>,
        trust: bool,
        now_ms: u64,
    ) -> Result<()> {
        let Some(session) = a.session.clone() else {
            // Sent but no reply adopted yet: recovery's to resolve.
            return Ok(());
        };
        // The agent is done and the gate is running or about to: the
        // session is no longer what is watched.
        if a.gate.is_some() {
            return self.poll_gate(t, ps, p, a, stage, cwd, lane, now_ms);
        }
        record_of(t, &a.stage, a.n).held.remove(&session);
        let Some(view) = self.watched_view(t, ps, a, &session, now_ms)? else {
            return Ok(());
        };
        if view.trust_question && trust {
            return self.answer_trust(t, ps, a, session, now_ms);
        }
        let idx = t
            .attempts
            .iter()
            .position(|x| x.stage == a.stage && x.n == a.n)
            .expect("the attempt exists");
        let attempt = &mut t.attempts[idx];
        if !observe_stop(attempt, &view) {
            return match view.liveness {
                wire::Liveness::Running => self.save_ticket(t, now_ms),
                wire::Liveness::Exited { code } => {
                    let reason = format!("exited {code:?} before finishing");
                    self.fail_attempt(t, ps, &a.stage, a.n, &reason, now_ms)
                }
                wire::Liveness::Missing => {
                    let reason = "pane gone with no stop recorded";
                    self.fail_attempt(t, ps, &a.stage, a.n, reason, now_ms)
                }
            };
        }
        // A Stop with the card still `working` ended a turn, not the
        // work: background agents or a tool are still at it, and the
        // artifact may land in a later turn.
        if busy(&view) {
            attempt.polls_since_stop = 0;
            return self.save_ticket(t, now_ms);
        }
        let running = view.liveness == wire::Liveness::Running;
        let missing = missing_artifacts(attempt);
        if !missing.is_empty() {
            let (holds, polls) = (&mut attempt.held, &mut attempt.polls_since_stop);
            if hold_if_held(holds, &session, &view, now_ms, polls) {
                return self.save_ticket(t, now_ms);
            }
            attempt.polls_since_stop = idle_polls(&view, attempt.polls_since_stop);
            if !running || attempt.polls_since_stop >= STOP_IDLE_POLLS {
                return self.fail_attempt(
                    t,
                    ps,
                    &a.stage,
                    a.n,
                    &format!(
                        "stopped without writing {}{}",
                        missing.join(", "),
                        still_listed(&view)
                    ),
                    now_ms,
                );
            }
            return self.save_ticket(t, now_ms);
        }
        if !settle(attempt)? {
            return self.save_ticket(t, now_ms);
        }
        // Listed again on every finish, so a nudged agent that stops a
        // second time is listed as it left the directory then.
        list_finished(attempt, p);
        // A `check` answer finishes the same stop again. Pictures nobody
        // touched since still show what they were recorded at.
        let retaken = retaken(attempt);
        let gated = matches!(stage.gate, Some(Gate::Command { .. }));
        // Before the kill: a dirty tree may yet be committed by the
        // agent in the same session, once told. `t.lanes` is a field
        // apart from the attempt borrowed above, so it can be read
        // while that borrow lives; `tree_clean(t, ..)` could not.
        if gated && !is_clean_beside(&*self.git, cwd, &nested_lanes(&t.lanes, p, cwd, lane))? {
            return self.dirty_after_agent(t, ps, a, stage, idx, session, running, cwd, now_ms);
        }
        if retaken {
            self.record_pictured(t, p, &(a.stage.clone(), a.n), None, cwd, lane);
        }
        if gated {
            log::info!(
                "ticket {} {}/{} agent stopped; checks next",
                t.id,
                a.stage,
                a.context
            );
        } else {
            let attempt = &mut t.attempts[idx];
            attempt.state = AttemptState::Complete;
            attempt.ended_ms = Some(now_ms);
            let role = attempt.pr.as_ref().and_then(remedy_role);
            // The head is for the log line only, so a failed read must
            // not fail the poll.
            let head = role.and_then(|_| self.git.head(cwd).ok());
            log::info!(
                "{}",
                completion_line(&t.id, &a.stage, &a.context, role, head.as_deref())
            );
        }
        self.save_ticket(t, now_ms)?;
        if running {
            self.send(
                t,
                ps,
                Some((a.stage.clone(), a.n)),
                "kill",
                Body::SessionKill { session },
                now_ms,
            )?;
        }
        if gated {
            self.start_gate(t, ps, p, a, stage, cwd, lane, now_ms)?;
        }
        Ok(())
    }

    /// A held stage's open attempt: its session is the owner's to work
    /// in, so no Stop, idle grace or missing note ends it. Its gate is
    /// asked once the session has stopped, or has sat idle past
    /// `HELD_IDLE_POLLS` after a turn it was seen to start; a session
    /// gone is a `relaunch` question, never a failure; an owner's
    /// `relaunch` answer is acted on here, where the tree is known.
    fn poll_held(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        ctx: &HeldCtx,
        trust: bool,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        // Sent but no reply adopted yet: recovery's to resolve.
        let Some(session) = a.session.clone() else {
            return Ok(());
        };
        if launch_unreplied(t, &key) {
            return Ok(());
        }
        if unacted_for(t, &key).any(|answer| answer == RELAUNCH) {
            return self.relaunch_held(t, ps, a, ctx, now_ms);
        }
        // A question waiting stands whatever the session does, gone
        // included: the gate offers `relaunch` itself, so a second
        // question on the attempt would only go stale. So does an answer
        // given but not yet acted on (a `rerun` whose session is not yet
        // confirmed stopped).
        if has_pending_for(t, &key) || unacted_for(t, &key).next().is_some() {
            return self.save_ticket(t, now_ms);
        }
        let view = match self.session_view(&session)? {
            Ok(view) => {
                note_transcript(t, &session, &view, now_ms);
                Some(view)
            }
            Err(reason) if reason == NO_SUCH_SESSION => None,
            Err(reason) => {
                log::warn!(
                    "ticket {} {}/{}: session query failed: {reason}; asking again",
                    t.id,
                    a.stage,
                    a.context
                );
                return self.save_ticket(t, now_ms);
            }
        };
        if let Some(view) = &view
            && view.trust_question
            && trust
        {
            return self.answer_trust(t, ps, a, session, now_ms);
        }
        let attempt = record_of(t, &a.stage, a.n);
        if attempt.state == AttemptState::Starting {
            attempt.state = AttemptState::Running;
        }
        if let Some(stop) = view.as_ref().and_then(|v| v.last_stop_at_ms) {
            attempt.stop_at_ms = Some(stop);
        }
        let Some(view) = view.filter(|v| v.liveness == wire::Liveness::Running) else {
            let question = format!(
                "{} ({}): its session is gone (pane closed, exited, or the machine restarted). relaunch starts a fresh session on the same branch and note; nothing is relaunched until you say. park stops the ticket.",
                ctx.stage.name, a.context
            );
            return self.ask_relaunch(t, ps, ctx.stage, key, question, now_ms);
        };
        let attempt = record_of(t, &a.stage, a.n);
        // The same grace as an agent's stop, kept in one place so it is
        // told once.
        if attempt.stop_at_ms.is_some() || attempt.polls_since_stop > HELD_IDLE_POLLS {
            let attempt = attempt.clone();
            return self.ask_held(t, ps, &attempt, ctx, None, now_ms);
        }
        // Idle polls count only once the session was seen at work, so a
        // fresh pane's starting or idle card before its first turn asks
        // nothing.
        let at_work = view.card == wire::CARD_WORKING || view.trust_question;
        attempt.polls_since_stop = held_polls_after(
            attempt.polls_since_stop,
            at_work,
            view.card == wire::CARD_IDLE,
        );
        self.save_ticket(t, now_ms)
    }

    /// The `relaunch` question on a held attempt: save, then ask. The
    /// options are `relaunch` and `park`.
    fn ask_relaunch(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        stage: &Stage,
        key: (String, u32),
        question: String,
        now_ms: u64,
    ) -> Result<()> {
        self.save_ticket(t, now_ms)?;
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &stage.name,
                name: RELAUNCH,
                kind: DecisionKind::Permission,
                question,
                options: &[RELAUNCH, "park"],
                recommendation: None,
                attempt: Some(key),
            },
            now_ms,
        )
    }

    /// A held stage's gate asked: the default look at the branch (when
    /// its tree is known) and the gate's own question, the running note
    /// named, and what each answer does. `refusal` is why an earlier
    /// `proceed` was refused, put first.
    fn ask_held(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        ctx: &HeldCtx,
        refusal: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let stage = ctx.stage;
        let Some(Gate::Human {
            decision, question, ..
        }) = &stage.gate
        else {
            return Ok(());
        };
        let mut q = String::new();
        if let Some(why) = refusal {
            let _ = write!(q, "proceed was refused: {why}\n\n");
        }
        if let Some(cwd) = ctx.cwd {
            let back = send_back_at(ctx.p, t.stage, true);
            let own = question.as_deref();
            q.push_str(&self.gate_question(t, ctx.p, stage, a, cwd, ctx.lane, own, &back));
        }
        if let Some(note) = held_note(stage, &a.artifacts) {
            let _ = write!(q, "\n\nRunning note: {}", note.display());
        }
        q.push_str("\n\nproceed checks that the running note exists and the tree is clean, records the head, closes the session and moves on; relaunch replaces the session with a fresh one on the same note; rerun with a note starts the stage again; park stops the ticket.");
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &stage.name,
                name: decision,
                kind: DecisionKind::Permission,
                question: q,
                options: &["proceed", RELAUNCH, "rerun", "park"],
                recommendation: None,
                attempt: Some((a.stage.clone(), a.n)),
            },
            now_ms,
        )
    }

    /// The owner's `proceed` on a held stage: refused, and asked again
    /// with the reason, while the running note is missing or the tree is
    /// not clean; otherwise the attempt completes at the tree's head,
    /// every other question on it is withdrawn and its session, if still
    /// there, is closed. A session gone does not stop it: the note and
    /// the tree are on disk. Nothing is typed into the session.
    fn proceed_held(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        let Some(a) = attempt
            .and_then(|(s, n)| find_attempt(t, s, *n))
            .filter(|a| a.is_open())
            .cloned()
        else {
            return Ok(());
        };
        let Some(stage) = p.stages.iter().find(|s| s.name == a.stage) else {
            return Ok(());
        };
        let context = Self::contexts(t, p, stage, &self.base_tree(ps, p))
            .into_iter()
            .find(|(ctx, ..)| *ctx == a.context);
        let Some((_, cwd, lane)) = context else {
            let why = format!("there is no tree for {}", a.context);
            log::warn!("ticket {} {}: proceed refused: {why}", t.id, a.stage);
            let ctx = HeldCtx {
                p,
                stage,
                cwd: None,
                lane: None,
            };
            return self.ask_held(t, ps, &a, &ctx, Some(&why), now_ms);
        };
        let missing = missing_artifacts(&a);
        let why = if missing.is_empty() {
            (!self.tree_clean(t, p, &cwd, lane.as_deref())?).then(|| format!(
                "the tree {} is not clean; have the session commit its work or revert what is not part of it, then answer proceed again. Dispatch commits nothing for you.",
                cwd.display()
            ))
        } else {
            let paths: Vec<String> = missing
                .iter()
                .filter_map(|n| a.artifacts.get(n))
                .map(|p| p.display().to_string())
                .collect();
            Some(format!(
                "the running note {} does not exist; ask the session to write it",
                paths.join(", ")
            ))
        };
        if let Some(why) = why {
            log::info!(
                "ticket {} {}/{} proceed refused: {why}",
                t.id,
                a.stage,
                a.context
            );
            let ctx = HeldCtx {
                p,
                stage,
                cwd: Some(&cwd),
                lane: lane.as_deref(),
            };
            return self.ask_held(t, ps, &a, &ctx, Some(&why), now_ms);
        }
        let head = self.git.head(&cwd)?;
        let key = (a.stage.clone(), a.n);
        cancel_pending_for(t, &key);
        let record = record_of(t, &a.stage, a.n);
        record.head = Some(head.clone());
        record.state = AttemptState::Complete;
        record.ended_ms = Some(now_ms);
        list_finished(record, p);
        self.record_pictured(t, p, &(a.stage.clone(), a.n), None, &cwd, lane.as_deref());
        log::info!(
            "ticket {} {}/{} proceeded by hand at {}",
            t.id,
            a.stage,
            a.context,
            short_head(&head)
        );
        // The completed record goes to disk in the same write as the
        // kill request, so no record says finished about a pane nothing
        // will close.
        if let Some(session) = a.session.clone()
            && !self.kill_if_running(t, ps, key, session, now_ms)?
        {
            log::warn!(
                "ticket {} {}/{}: the session was not closed",
                t.id,
                a.stage,
                a.context
            );
        }
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// `session` closed when the app still has it running, under the
    /// attempt `key`'s ledger. False when the app refused the kill.
    fn kill_if_running(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        key: (String, u32),
        session: String,
        now_ms: u64,
    ) -> Result<bool> {
        let running = matches!(
            self.session_view(&session)?,
            Ok(view) if view.liveness == wire::Liveness::Running
        );
        if !running {
            return Ok(true);
        }
        let reply = self.send(
            t,
            ps,
            Some(key),
            "kill",
            Body::SessionKill { session },
            now_ms,
        )?;
        Ok(!matches!(reply, Reply::Failed { .. }))
    }

    /// The owner's `rerun` on a held stage: the stage itself runs again,
    /// a new attempt with a new note and the owner's note in its prompt.
    /// The session is stopped first; until that is confirmed the answer
    /// stays unacted, for the next pass.
    #[allow(clippy::too_many_arguments)]
    fn rerun_held(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        i: usize,
        from: &str,
        attempt: Option<&(String, u32)>,
        note: Option<String>,
        now_ms: u64,
    ) -> Result<()> {
        let Some(a) = attempt.and_then(|(s, n)| find_attempt(t, s, *n)).cloned() else {
            return Ok(());
        };
        let mut note = note.unwrap_or_else(|| format!("sent back at {from} without a note"));
        let reason = format!("{SENT_BACK_FROM}{from}: {note}");
        if a.is_open() && !self.cancel_attempt(t, ps, &a, &reason, now_ms)? {
            return Ok(());
        }
        cancel_pending_for(t, &(a.stage.clone(), a.n));
        if let Some(previous) = previous_notes(t, &a) {
            note.push_str(&previous);
        }
        t.rework.insert(rework_key(&a.stage, &a.context), note);
        if let DecisionState::Answered { acted, .. } = &mut t.decisions[i].state {
            *acted = true;
        }
        log::info!(
            "ticket {} {}/{} sent back to itself from {from}",
            t.id,
            a.stage,
            a.context
        );
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// The owner's `relaunch` on a held stage: the launch built first,
    /// then the session, if still there, closed, every other question on
    /// the attempt withdrawn, and a fresh session started on the same
    /// attempt, told to read the running note first. The answer is marked
    /// acted in the same write as the launch request, so a restart before
    /// it relaunches once and one after it relaunches nothing. A pane that
    /// will not close leaves the answer for the next pass; a launch that
    /// cannot be built, or that Switchboard refuses, leaves the old
    /// session on the attempt and asks `relaunch` again.
    fn relaunch_held(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        ctx: &HeldCtx,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let body = match self.relaunch_body(t, ps, a, ctx, now_ms)? {
            Ok(body) => body,
            Err(reason) => {
                log::error!(
                    "ticket {} {}/{}: relaunch: {reason}",
                    t.id,
                    a.stage,
                    a.context
                );
                mark_acted(t, &key, RELAUNCH);
                cancel_pending_for(t, &key);
                let question = format!(
                    "{} ({}): relaunch could not start a session: {reason}. Answer relaunch to try again, or park.",
                    ctx.stage.name, a.context
                );
                return self.ask_relaunch(t, ps, ctx.stage, key, question, now_ms);
            }
        };
        if let Some(session) = a.session.clone()
            && !self.kill_if_running(t, ps, key.clone(), session, now_ms)?
        {
            log::warn!(
                "ticket {} {}/{}: relaunch waits: the old session did not close",
                t.id,
                a.stage,
                a.context
            );
            return Ok(());
        }
        cancel_pending_for(t, &key);
        self.unmark(t, ps, now_ms)?;
        let record = record_of(t, &a.stage, a.n);
        record.stop_at_ms = None;
        record.polls_since_stop = 0;
        mark_acted(t, &key, RELAUNCH);
        if let Reply::Failed { reason } = self.send(t, ps, Some(key), "session", body, now_ms)? {
            log::warn!(
                "ticket {} {}/{}: relaunch refused: {reason}",
                t.id,
                a.stage,
                a.context
            );
        }
        Ok(())
    }

    /// The `session.new` a held stage's relaunch sends: the stage prompt
    /// rendered for the attempt's own artifacts, so the note is the same
    /// file, and told to read the note first. `Err` with why when it
    /// cannot be built.
    fn relaunch_body(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        ctx: &HeldCtx,
        now_ms: u64,
    ) -> Result<std::result::Result<Body, String>> {
        let (stage, p) = (ctx.stage, ctx.p);
        let Some(cwd) = ctx.cwd else {
            return Ok(Err(format!("there is no tree for {}", a.context)));
        };
        let operator_name = stage.operator.clone().unwrap_or_default();
        let Some(operator) = p.operators.get(&operator_name) else {
            return Ok(Err(format!("stage {} names no operator", stage.name)));
        };
        let (mut prompt, env) = match stage_prompt(
            t,
            p,
            stage,
            &operator_name,
            ctx.lane,
            &a.artifacts,
            a.evidence.as_ref(),
        ) {
            Ok(rendered) => rendered,
            Err(e) => return Ok(Err(format!("{e:#}"))),
        };
        if let Some(note) = held_note(stage, &a.artifacts) {
            prompt.push_str(&held_paragraph(note));
            let _ = write!(
                prompt,
                "\n\nThis is a fresh session continuing an earlier one on this stage, which was closed. Read {} first, then carry on and keep it current.",
                note.display()
            );
        }
        let env_sets = env_sets(Some(operator), Some(stage));
        if let Err(reason) = self.with_env_sentence(&mut prompt, &env_sets) {
            return Ok(Err(reason));
        }
        let vars = arg_vars(
            t,
            p,
            &stage.name,
            ctx.lane,
            &a.artifacts,
            a.evidence.as_ref(),
        );
        let args = match operator_args(&operator_name, operator, &vars) {
            Ok(args) => args,
            Err(reason) => return Ok(Err(reason)),
        };
        let project = match self.ensure_project(t, ps, p, now_ms) {
            Ok(id) => id,
            Err(e) if e.is::<SocketDown>() => return Err(e),
            Err(e) => return Ok(Err(format!("{e:#}"))),
        };
        let dir = self.attempt_dir(t, &a.stage, a.n, &a.context)?;
        log::info!("ticket {} {}/{} relaunched", t.id, a.stage, a.context);
        let text = SessionText {
            name: held_name(t, p, stage, &a.context),
            args,
            prompt,
            notes: session_notes(t, &a.stage, a.n, ", relaunched"),
            env,
            env_sets,
            // Only a held stage relaunches.
            role: wire::DispatchRole::Attended,
        };
        Ok(Ok(fresh_session(operator, project, cwd, &dir, text)))
    }

    /// A gated agent stopped (or never answered its nudge) with its
    /// tree not clean: a nudge into its session while the stage's
    /// `on_dirty` has one left for a stop, else the session ends and
    /// the attempt fails at its checks, which asks.
    #[allow(clippy::too_many_arguments)]
    fn dirty_after_agent(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        stage: &Stage,
        idx: usize,
        session: String,
        running: bool,
        cwd: &Path,
        now_ms: u64,
    ) -> Result<()> {
        let on_dirty = self.pipeline_of(t)?.on_dirty(stage);
        let attempt = &t.attempts[idx];
        let step = dirty_step(
            on_dirty,
            &attempt.nudges,
            attempt.stop_at_ms,
            attempt.polls_since_stop,
            running,
            now_ms,
        );
        let tree = format!("the tree at {} is not clean after the agent", cwd.display());
        let suffix = match step {
            DirtyStep::Nudge { at_ms, k, of } => {
                let attempt = &mut t.attempts[idx];
                attempt.nudges.push(at_ms);
                attempt.polls_since_stop = 0;
                let key = (a.stage.clone(), a.n);
                match self.send_nudge(t, ps, key, &a.context, session.clone(), (k, of), now_ms)? {
                    None => return Ok(()),
                    Some(failed) => failed,
                }
            }
            DirtyStep::Fail(suffix) => suffix,
        };
        let reason = format!("{tree}{suffix}");
        self.save_ticket(t, now_ms)?;
        if running {
            self.send(
                t,
                ps,
                Some((a.stage.clone(), a.n)),
                "kill",
                Body::SessionKill { session },
                now_ms,
            )?;
        }
        self.fail_checks(t, ps, &a.stage, a.n, &reason, now_ms)
    }

    /// Types `NUDGE_TEXT` into `session`, nudge `k` of `of`; the caller
    /// has recorded it first. When Switchboard refused it, `Some` of the
    /// clause the dirty-tree failure ends with.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_nudge(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        key: (String, u32),
        context: &str,
        session: String,
        (k, of): (usize, u32),
        now_ms: u64,
    ) -> Result<Option<String>> {
        log::info!(
            "ticket {} {}/{context} tree not clean after the stop; nudge {k} of {of}",
            t.id,
            key.0
        );
        let body = Body::SessionSend {
            session,
            text: NUDGE_TEXT.into(),
        };
        match self.send(t, ps, Some(key), NUDGE, body, now_ms)? {
            Reply::Failed { reason } => Ok(Some(format!(
                "{}; the nudge failed: {reason}",
                dirty_suffix(k - 1)
            ))),
            _ => Ok(None),
        }
    }

    /// The session view an open attempt is judged by. `None` when the
    /// pass is over for it: the record is gone (Switchboard's word, not
    /// a guess) and the attempt failed, or the query failed for another
    /// reason (the app busy starting, a bad moment on the socket), which
    /// says nothing about the session, so it is asked again next pass.
    fn watched_view(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        session: &str,
        now_ms: u64,
    ) -> Result<Option<wire::SessionView>> {
        match self.session_view(session)? {
            Ok(view) => {
                note_transcript(t, session, &view, now_ms);
                Ok(Some(view))
            }
            Err(reason) if reason == NO_SUCH_SESSION => {
                self.fail_attempt(
                    t,
                    ps,
                    &a.stage,
                    a.n,
                    &format!("session gone: {reason}"),
                    now_ms,
                )?;
                Ok(None)
            }
            Err(reason) => {
                log::warn!(
                    "ticket {} {}/{}: session query failed: {reason}; asking again",
                    t.id,
                    a.stage,
                    a.context
                );
                self.save_ticket(t, now_ms)?;
                Ok(None)
            }
        }
    }

    /// Claude's folder trust question, asked before any hook in the
    /// first session of a clone nobody has trusted: answered for an
    /// agent stage's attempt when the policy says so, else left to the
    /// user.
    fn answer_trust(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        session: String,
        now_ms: u64,
    ) -> Result<()> {
        log::info!(
            "ticket {} {}/{} answers the folder trust question",
            t.id,
            a.stage,
            a.context
        );
        self.send(
            t,
            ps,
            Some((a.stage.clone(), a.n)),
            "trust",
            Body::SessionTrust { session },
            now_ms,
        )?;
        self.save_ticket(t, now_ms)
    }

    /// A session as Switchboard sees it, or why it has none.
    pub(crate) fn session_view(
        &mut self,
        session: &str,
    ) -> Result<Result<wire::SessionView, String>> {
        let reply = self.ask(Body::Session {
            session: session.to_owned(),
        })?;
        match reply {
            Reply::Session { session } => Ok(Ok(session)),
            Reply::Failed { reason } => Ok(Err(reason)),
            other => bail!("session query answered {other:?}"),
        }
    }

    /// The stage's command gate, once the agent has stopped: the tree
    /// must be clean, its head is recorded, and the command starts as a
    /// child of this runner in the context's tree with the ticket's
    /// values in its environment and its output in the attempt's
    /// `checks.log`. A dirty tree is a failed attempt, never a run.
    #[allow(clippy::too_many_arguments)]
    fn start_gate(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        stage: &Stage,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let Some(gate) = p.command_gate(stage) else {
            return Ok(());
        };
        let Some(argv) = lane_gate_command(gate, lane).cloned() else {
            let reason = format!("no checks command for context {}", a.context);
            return self.fail_attempt(t, ps, &a.stage, a.n, &reason, now_ms);
        };
        // A setup a restart changed runs before the checks a `check`
        // answer starts, which launch no agent to run it first. Failing
        // fails the checks rather than parking, so `check` is offered
        // again once the setup is fixed.
        if let Some(reason) = self.run_setup(t, p, cwd, now_ms)? {
            return self.fail_gate(t, ps, a, &reason, now_ms);
        }
        if !self.tree_clean(t, p, cwd, lane)? {
            let reason = if a.kind == AttemptKind::GateOnly {
                format!("the tree at {} is not clean", cwd.display())
            } else {
                format!("the tree at {} is not clean after the agent", cwd.display())
            };
            return self.fail_gate(t, ps, a, &reason, now_ms);
        }
        let head = self.git.head(cwd)?;
        let dir = self.attempt_dir(t, &a.stage, a.n, &a.context)?;
        let log = dir.join("checks.log");
        // A deploy of a lane's base is for that lane at its base branch,
        // not for the ticket's unchosen lane on the ticket's branch.
        let base_lane = stage
            .fallback_lane()
            .filter(|l| a.context == base_context(l))
            .and_then(|l| p.lane(l));
        let base_tree = base_lane.map(|_| self.base_tree(ps, p));
        let lane_record = lane.and_then(|l| t.lanes.iter().find(|x| x.name == l));
        let (env_lane, env_branch) = match base_lane {
            Some(l) => (Some(l.name.as_str()), Some(p.lane_base(l))),
            None => (
                lane_record.map(|l| l.name.as_str()),
                lane_record.map(|l| l.branch.as_str()),
            ),
        };
        let mut env = checks_env(t, env_lane, env_branch, a, cwd, &head);
        if a.kind == AttemptKind::GateOnly
            && let Err(e) = prepare_writes(a, &dir, &mut env)
        {
            let reason = format!("the command's artifacts could not be prepared: {e:#}");
            return self.fail_attempt(t, ps, &a.stage, a.n, &reason, now_ms);
        }
        let outer = match self.gate_env(stage, &mut env) {
            Ok(outer) => outer,
            Err(reason) => return self.fail_gate(t, ps, a, &reason, now_ms),
        };
        let key = gate_key(t, a);
        let mut extra: Vec<&Path> = vec![&dir];
        extra.extend(base_tree.as_deref());
        let started = match confine_for(t, p, lane, &extra, gate_network(p, stage)) {
            Some(confine) => self
                .git
                .start_check_confined(&key, cwd, &argv, &env, &log, &confine, &outer),
            None => self.git.start_check(&key, cwd, &argv, &env, &log, &outer),
        };
        if let Err(e) = started {
            let reason = format!("the checks could not start: {e:#}");
            return self.fail_attempt(t, ps, &a.stage, a.n, &reason, now_ms);
        }
        log::info!(
            "ticket {} {}/{} checks started at {head}",
            t.id,
            a.stage,
            a.context
        );
        if let Some(attempt) = find_attempt_mut(t, &a.stage, a.n) {
            attempt.gate = Some(GateRun {
                head,
                argv,
                log: log.clone(),
                started_ms: now_ms,
                exit: None,
                group: self.git.check_group(&key),
                lost_since_ms: None,
                env: !outer.is_empty(),
            });
            attempt.artifacts.insert("checks".into(), log);
        }
        self.save_ticket(t, now_ms)
    }

    /// The gate's child: still running, exited, or gone with a runner
    /// that restarted (then started again on the same clean head, since
    /// a check is worth nothing until its result is bound). An exit is
    /// bound to the head only if the tree is still clean at it.
    #[allow(clippy::too_many_arguments)]
    fn poll_gate(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        stage: &Stage,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let Some(gate) = a.gate.clone() else {
            return Ok(());
        };
        let key = gate_key(t, a);
        let code = match self.git.poll_check(&key) {
            None => return Ok(()),
            Some(Ok(code)) => code,
            // A gate-only command may deploy: lost with the runner, it
            // may have run, so it is a question, never a second run.
            Some(Err(e)) if a.kind == AttemptKind::GateOnly => {
                log::warn!(
                    "ticket {} {}/{} command lost ({e:#})",
                    t.id,
                    a.stage,
                    a.context
                );
                let reason = "the runner restarted while it ran; it may have run";
                return self.fail_attempt(t, ps, &a.stage, a.n, reason, now_ms);
            }
            Some(Err(e)) => {
                // What a previous runner left running is stopped before
                // the checks start again in the same tree.
                if let GateStop::Waiting = self.stop_gate(t, a, now_ms)? {
                    return Ok(());
                }
                log::warn!(
                    "ticket {} {}/{} checks lost ({e:#}); starting again",
                    t.id,
                    a.stage,
                    a.context
                );
                if let Some(attempt) = find_attempt_mut(t, &a.stage, a.n) {
                    attempt.gate = None;
                }
                return self.start_gate(t, ps, p, a, stage, cwd, lane, now_ms);
            }
        };
        let clean = self.tree_clean(t, p, cwd, lane)?;
        let head = self.git.head(cwd)?;
        if let Some(attempt) = find_attempt_mut(t, &a.stage, a.n)
            && let Some(g) = &mut attempt.gate
        {
            g.exit = Some(code);
        }
        if !clean || head != gate.head {
            let reason = format!(
                "the tree at {} changed while the checks ran (head {} then {head})",
                cwd.display(),
                gate.head
            );
            return self.fail_gate(t, ps, a, &reason, now_ms);
        }
        if code != 0 {
            let reason = checks_reason(code, &gate.log);
            return self.fail_gate(t, ps, a, &reason, now_ms);
        }
        if a.kind == AttemptKind::GateOnly
            && let Some(reason) = seal_writes(a)
        {
            return self.fail_gate(t, ps, a, &reason, now_ms);
        }
        if let Some(attempt) = find_attempt_mut(t, &a.stage, a.n) {
            attempt.head = Some(head);
            attempt.state = AttemptState::Complete;
            attempt.ended_ms = Some(now_ms);
            if a.kind == AttemptKind::GateOnly {
                list_finished(attempt, p);
            }
        }
        log::info!(
            "ticket {} {}/{} checks passed at {}",
            t.id,
            a.stage,
            a.context,
            gate.head
        );
        self.save_ticket(t, now_ms)
    }

    /// A command gate's failure: an agent stage's checks can run again
    /// on the same attempt (`check`); a gate-only command has no agent
    /// whose work would stand, so its options are `rerun` and `park`.
    fn fail_gate(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        if a.kind == AttemptKind::GateOnly {
            self.fail_attempt(t, ps, &a.stage, a.n, reason, now_ms)
        } else {
            self.fail_checks(t, ps, &a.stage, a.n, reason, now_ms)
        }
    }

    /// An agent attempt that never started because its prompt names a
    /// decision with no value: recorded and failed, so the ticket offers
    /// a rerun and a park rather than erroring on every pass.
    fn fail_unrendered(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        (stage, ctx): (&str, &str),
        n: u32,
        why: &anyhow::Error,
        now_ms: u64,
    ) -> Result<()> {
        t.attempts.push(new_attempt(
            stage,
            n,
            ctx,
            AttemptKind::Agent,
            AttemptState::Starting,
            BTreeMap::new(),
            now_ms,
        ));
        self.fail_attempt(t, ps, stage, n, &format!("{why:#}"), now_ms)
    }

    pub(crate) fn fail_attempt(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        stage: &str,
        n: u32,
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.fail_attempt_with(t, ps, stage, n, reason, &["rerun", "park"], now_ms)
    }

    /// A failure at the stage's checks: the work may be fine and the
    /// environment not, so the checks can be run again on the same
    /// attempt without another agent.
    pub(crate) fn fail_checks(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        stage: &str,
        n: u32,
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.fail_attempt_with(t, ps, stage, n, reason, &["rerun", "check", "park"], now_ms)
    }

    /// A failure of a code review's rewrite of its commits, with the
    /// branch still at the head its checks passed at: the work stands,
    /// so the stage can complete there with the history as it is.
    pub(crate) fn fail_rewrite(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        stage: &str,
        n: u32,
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.fail_attempt_with(t, ps, stage, n, reason, &["rerun", "keep", "park"], now_ms)
    }

    /// A pull request's fix commit touched files outside the reviewed
    /// diff and the fix note's scope: the round fails with every file
    /// named, and the owner may keep the commit (`accept`) as well as
    /// rerun or park. Nothing is reset.
    pub(crate) fn fail_scope(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        key: &(String, u32),
        round_n: u32,
        files: &[String],
        now_ms: u64,
    ) -> Result<()> {
        let reason = format!(
            "round {round_n}: the fix commit touched {} file(s) {}: {}",
            files.len(),
            crate::ticket::ReviewRound::SCOPE_REASON,
            files.join(", ")
        );
        if let Some(r) = find_attempt_mut(t, &key.0, key.1)
            .and_then(|a| a.rounds.iter_mut().find(|r| r.n == round_n))
        {
            r.state = RoundState::Failed {
                reason: reason.clone(),
            };
            r.ended_ms = Some(now_ms);
        }
        self.fail_attempt_with(
            t,
            ps,
            &key.0,
            key.1,
            &reason,
            &["rerun", "accept", "park"],
            now_ms,
        )
    }

    /// The attempt fails and the user is asked what next, unless the
    /// stage has failed in this context as often as the policy's
    /// `max_reruns` allows: then the ticket parks, so a broken stage
    /// cannot spend agent runs on its own.
    #[allow(clippy::too_many_arguments)]
    fn fail_attempt_with(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        stage: &str,
        n: u32,
        reason: &str,
        options: &[&str],
        now_ms: u64,
    ) -> Result<()> {
        self.list_at_end(t, stage, n);
        let Some(attempt) = find_attempt_mut(t, stage, n) else {
            return Ok(());
        };
        attempt.state = AttemptState::Failed {
            reason: reason.into(),
        };
        attempt.ended_ms = Some(now_ms);
        // Kept on the attempt, not only on the question: a park past
        // `max_reruns` asks nothing, and a resume asks afresh.
        attempt.failed_at_checks = options.contains(&"check");
        attempt.failed_at_rewrite = options.contains(&"keep");
        let ctx = attempt.context.clone();
        log::warn!("ticket {} {stage}/{ctx} attempt {n} failed: {reason}", t.id);
        self.save_ticket(t, now_ms)?;
        // Recovery fails a closing or parking ticket's lost launches
        // too. The close or the park is what happens next: a rerun
        // decision would ask about a ticket the user is stopping, and
        // parking would save a state over the intent already saved.
        if matches!(
            t.state,
            TicketState::Closing { .. } | TicketState::Parking { .. }
        ) {
            return Ok(());
        }
        // Failures under a copy a restart replaced say nothing about
        // the new one. Counted by when they ended, not started: a `check`
        // after a restart carries the earlier attempt into the new copy.
        let since = t.restarts.last().map_or(0, |r| r.at_ms);
        let failed = t
            .attempts
            .iter()
            .filter(|a| {
                a.stage == stage
                    && a.context == ctx
                    && a.ended_ms.unwrap_or(a.started_ms) >= since
                    && matches!(a.state, AttemptState::Failed { .. })
            })
            .count();
        let max_reruns = self.pipeline_of(t).map_or(3, |p| p.policy.max_reruns);
        let choices =
            find_attempt(t, stage, n).map_or_else(String::new, |a| rewrite_choices(a, options));
        if failed > max_reruns as usize {
            return self.park(
                t,
                ps,
                &format!(
                    "{stage} ({ctx}) failed {failed} times, more than the policy's max_reruns of {max_reruns}; last: {reason}"
                ),
                now_ms,
            );
        }
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage,
                name: "rerun",
                kind: DecisionKind::Permission,
                question: format!(
                    "{stage} ({ctx}) attempt {n} failed: {reason}. Run it again?{}{}{choices}{}",
                    self.mid_rebase_note(t, stage, &ctx),
                    rerun_carries(t, stage, n),
                    crate::review::rerun_skips(t, stage, n)
                ),
                options,
                recommendation: None,
                attempt: Some((stage.to_owned(), n)),
            },
            now_ms,
        )
    }

    /// What a rerun question about a rebaser adds when it left its lane
    /// mid-rebase: a rerun cannot start over a stopped rebase.
    fn mid_rebase_note(&self, t: &Ticket, stage: &str, ctx: &str) -> String {
        if stage != REFRESH {
            return String::new();
        }
        let Some(lane) = t.lanes.iter().find(|l| l.name == ctx) else {
            return String::new();
        };
        if !matches!(self.git.rebase_in_progress(&lane.worktree), Ok(true)) {
            return String::new();
        }
        format!(
            " The worktree {} is mid-rebase{}; finish or abort it by hand, then answer rerun.",
            lane.worktree.display(),
            self.at_head(&lane.worktree)
        )
    }

    /// " at <sha>" for a mid-rebase tree's `HEAD`, or nothing when it
    /// cannot be read, so a question never names an empty commit.
    fn at_head(&self, dir: &Path) -> String {
        self.git
            .head(dir)
            .map(|h| format!(" at {h}"))
            .unwrap_or_default()
    }

    /// A failed or cancelled attempt with no rerun question open about
    /// it (after a park) is asked about again, under a new id, with the
    /// options its failure was first offered. Nothing launches until the
    /// answer, and no rerun is spent.
    pub(crate) fn ask_rerun(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        now_ms: u64,
    ) -> Result<()> {
        let Some((question, options)) = rerun_ask(t, a) else {
            return Ok(());
        };
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &a.stage,
                name: "rerun",
                kind: DecisionKind::Permission,
                question,
                options,
                recommendation: None,
                attempt: Some((a.stage.clone(), a.n)),
            },
            now_ms,
        )
    }

    /// The stage's re-asks alone, for a ticket that may not start
    /// anything this pass: unanswered requests are recovered as `step`
    /// recovers them, a `park` answer is acted on, then the same
    /// question `asks_again` lets a stage ask, for each context's
    /// latest attempt. The other answers wait for `step`, since they
    /// may launch. Returns how many questions are now pending that were
    /// not before.
    fn ask_again_unslotted(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        now_ms: u64,
    ) -> Result<usize> {
        let before = t.pending_decisions().len();
        self.recover_unanswered(t, ps, now_ms)?;
        if let Some(i) = t
            .decisions
            .iter()
            .position(|d| d.unacted_answer() == Some("park"))
        {
            self.park_by_answer(t, ps, i, now_ms)?;
            return Ok(0);
        }
        // A gate-only command stage (a deploy) asks about a failed run
        // as an agent stage does; other gate-only stages ask nothing
        // here.
        if let Some(stage) = p.stages.get(t.stage)
            && (stage.kind() != StageKind::GateOnly
                || matches!(stage.gate, Some(Gate::Command { .. })))
        {
            for (ctx, _, _) in Self::contexts(t, p, stage, &self.base_tree(ps, p)) {
                let Some(a) = latest_attempt(t, &stage.name, &ctx).cloned() else {
                    continue;
                };
                if asks_again(t, &a, sent_back(t, stage, &ctx)) {
                    self.ask_rerun(t, ps, &a, now_ms)?;
                }
            }
        }
        Ok(t.pending_decisions().len().saturating_sub(before))
    }

    // --- workflow stages

    fn workflow_stage(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<()> {
        let Some(contexts) = self.contexts_or_park(t, ps, p, stage, now_ms)? else {
            return Ok(());
        };
        let mut all_complete = true;
        for (ctx, _cwd, lane) in contexts {
            let last = latest_attempt(t, &stage.name, &ctx).cloned();
            match last {
                Some(a) if a.state == AttemptState::Complete => {}
                Some(a) if a.is_open() => {
                    all_complete = false;
                    self.poll_workflow(t, ps, p, stage, &a, now_ms)?;
                }
                Some(a) => {
                    all_complete = false;
                    let held = held_in(t, &stage.name, &ctx);
                    if !held && may_rerun(t, &a) {
                        self.start_workflow(
                            t,
                            ps,
                            p,
                            stage,
                            &ctx,
                            lane.as_deref(),
                            next_n(t, &stage.name),
                            now_ms,
                        )?;
                    } else if asks_again(t, &a, sent_back(t, stage, &ctx)) {
                        self.ask_rerun(t, ps, &a, now_ms)?;
                    }
                }
                None => {
                    all_complete = false;
                    if !held_in(t, &stage.name, &ctx) {
                        let n = next_n(t, &stage.name);
                        self.start_workflow(t, ps, p, stage, &ctx, lane.as_deref(), n, now_ms)?;
                    }
                }
            }
            if !t.active() {
                return Ok(());
            }
        }
        if all_complete {
            self.advance(t, now_ms)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_workflow(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        ctx: &str,
        lane: Option<&str>,
        n: u32,
        now_ms: u64,
    ) -> Result<()> {
        let reviewer_name = stage.review.clone().unwrap_or_default();
        let operator = p.operators.get(&reviewer_name);
        let Some((operator, review)) = operator.and_then(|o| Some((o, o.review.clone()?))) else {
            return self.park(
                t,
                ps,
                &format!("stage {} names no reviewer", stage.name),
                now_ms,
            );
        };
        let Some(subject) = stage.subject.clone() else {
            return self.park(
                t,
                ps,
                &format!("stage {} names no subject", stage.name),
                now_ms,
            );
        };
        let source = match review_source(t, &stage.name, ctx, &subject, &crate::ticket::DiskFiles) {
            Ok(found) => found,
            Err(why) => return self.park(t, ps, &format!("stage {}: {why}", stage.name), now_ms),
        };
        let planner = self.clonable_planner(t, &stage.name, source.planner.as_deref())?;
        let Some(source_session) = planner.or_else(|| source.session.clone()) else {
            let why = format!("{subject} was not written by a session");
            return self.park(t, ps, &format!("stage {}: {why}", stage.name), now_ms);
        };
        // Rendered before anything is written, so a template or an arg
        // that cannot be filled holds the ticket at no cost.
        let vars = arg_vars(t, p, &stage.name, lane, &BTreeMap::new(), None);
        let texts = plan_reviewer_texts(&reviewer_name, operator, review.clone(), &vars);
        let (definition, mut reviewer_args) = match texts {
            Ok(texts) => texts,
            Err(why) => return self.park(t, ps, &format!("stage {}: {why}", stage.name), now_ms),
        };
        let owner_notes =
            plan_review_notes(t, p, &vars, lane, &stage.name, &review, &reviewer_name);
        let dir = self.attempt_dir(t, &stage.name, n, ctx)?;
        let copy = dir.join(format!("{subject}.md"));
        std::fs::copy(&source.path, &copy)
            .with_context(|| format!("copy {} to {}", source.path.display(), copy.display()))?;
        let owner_file = write_owner_round(&source, &copy)?;
        // The reviewer's feedback lives beside the copy, in Dispatch's
        // directory. A reviewer that can be told to write there runs in
        // the ticket's tree, with the code and the trust the earlier
        // agents already granted; one that can only write in its cwd
        // runs in the attempt directory and is told where the tree is.
        let reviewer_cwd = match primary_tree(t, p) {
            Some(tree) if review.reviewer.reviews_in_tree() => {
                reviewer_args.extend(review.reviewer.write_flags(&dir));
                tree
            }
            _ => dir.clone(),
        };
        t.attempts.push(review_attempt(
            &stage.name,
            n,
            ctx,
            (&subject, &copy),
            (&source, &definition.no_feedback),
            now_ms,
        ));
        let name = definition.name.clone();
        self.send(
            t,
            ps,
            Some((stage.name.clone(), n)),
            "definition",
            Body::DefinitionInstall { definition },
            now_ms,
        )?;
        let reply = self.send(
            t,
            ps,
            Some((stage.name.clone(), n)),
            "run",
            Body::WorkflowStart {
                source: source_session,
                plan: copy,
                definition: name,
                reviewer_cwd: Some(reviewer_cwd),
                reviewer_args,
                owner_round: source.owner.as_ref().map(|o| o.text.clone()),
                dispatch_role: Some(wire::DispatchRole::Unattended),
                owner_notes,
            },
            now_ms,
        )?;
        let lost = reply.is_no_answer();
        if let Reply::Failed { reason } = reply {
            // A refusal opened no round, so its file goes; a lost reply
            // may have, so it stays.
            if source.owner.is_some()
                && !lost
                && let Err(e) = std::fs::remove_file(&owner_file)
            {
                log::warn!("{}: {e}", owner_file.display());
            }
            self.fail_attempt(
                t,
                ps,
                &stage.name,
                n,
                &format!("could not start the review: {reason}"),
                now_ms,
            )?;
        }
        Ok(())
    }

    /// A rerun of a revised copy continues the failed run's planner,
    /// which has already read the owner's objection, when its
    /// conversation can still be cloned: the app has it as a Claude
    /// Code session whose transcript reads. `None` leaves the plan
    /// stage's session to plan.
    fn clonable_planner(
        &mut self,
        t: &Ticket,
        stage: &str,
        planner: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(id) = planner else {
            return Ok(None);
        };
        Ok(match self.session_view(id)? {
            Ok(view)
                if view.kind == wire::SessionKind::Claude
                    && view.transcript.as_deref().is_some_and(Path::is_file) =>
            {
                Some(id.to_owned())
            }
            other => {
                log::info!(
                    "ticket {} {stage}: the failed review's planner {id} cannot be cloned ({other:?}); the plan stage's session plans",
                    t.id
                );
                None
            }
        })
    }

    /// A pending finalize decision for a run that is working again is
    /// cancelled, and the session no longer reads as waiting on it.
    fn withdraw_finalize(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        a: &Attempt,
        now_ms: u64,
    ) -> Result<()> {
        if !cancel_pending(t, a, "finalize") {
            return Ok(());
        }
        log::info!(
            "ticket {} {}/{} review is working again; finalize withdrawn",
            t.id,
            a.stage,
            a.context
        );
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// A `revise` answer to `finalize`: the owner's note becomes the
    /// next round's feedback file beside the reviewed copy, and
    /// `workflow.object` opens that round, for the planner to answer and
    /// the reviewer to re-read. A run no longer finished is left alone;
    /// the next poll asks `finalize` again if it finishes. A refusal
    /// pops the revision (in `apply_reply`) and the file goes with it,
    /// so the next poll asks afresh. A lost reply keeps both: the round
    /// may have started, and recovery asks about the send. The port's
    /// `NO_ANSWER` is a lost reply too, since the app still has the
    /// request. A revision of a round whose earlier send never opened it
    /// is replaced, so each round has one, naming who answered last.
    fn revise(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        decision: usize,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        let DecisionState::Answered { note, by, .. } = &t.decisions[decision].state else {
            return Ok(());
        };
        let (text, by) = (note.clone().unwrap_or_default(), by.clone());
        let Some((stage, number)) = attempt.cloned() else {
            return Ok(());
        };
        let Some(review) = find_attempt(t, &stage, number) else {
            return Ok(());
        };
        let subject = p
            .stages
            .iter()
            .find(|s| s.name == stage)
            .and_then(|s| s.subject.as_ref())
            .and_then(|name| review.artifacts.get(name))
            .cloned();
        let (Some(run), Some(subject)) = (review.run.clone(), subject) else {
            log::warn!(
                "ticket {} {stage}/{number}: revise has no review run or reviewed copy",
                t.id
            );
            return Ok(());
        };
        let view = match self.ask(Body::Workflow { run: run.clone() })? {
            Reply::Workflow { run } => run,
            other => {
                log::warn!(
                    "ticket {} {stage}/{number}: revise: the run could not be read ({other:?})",
                    t.id
                );
                return Ok(());
            }
        };
        if !matches!(view.state, RunState::Converged | RunState::AtCap) {
            log::warn!(
                "ticket {} {stage}/{number}: revise: the review is no longer finished",
                t.id
            );
            return Ok(());
        }
        let round = view.round + 1;
        let file = crate::report::round_file(&subject, round);
        let body = format!("{}\n\n{}\n", crate::OWNER_ROUND_HEADING, text.trim_end());
        crate::store::atomic_write(&file, body.as_bytes())?;
        if let Some(review) = find_attempt_mut(t, &stage, number) {
            review.revisions.retain(|r| r.round != round);
            review.revisions.push(crate::ticket::Revision {
                round,
                by,
                at_ms: now_ms,
            });
        }
        let reply = self.send(
            t,
            ps,
            Some((stage.clone(), number)),
            REVISE,
            Body::WorkflowObject { run, round, text },
            now_ms,
        )?;
        if let Reply::Failed { reason } = &reply
            && !reply.is_no_answer()
        {
            log::warn!(
                "ticket {} {stage}/{number}: Switchboard refused round {round}: {reason}",
                t.id
            );
            if let Err(e) = std::fs::remove_file(&file) {
                log::warn!("{}: {e}", file.display());
            }
        }
        Ok(())
    }

    /// The reviewer has nothing further, or the rounds ran out: the
    /// finalize decision, or finalized outright when the dial says so.
    #[allow(clippy::too_many_arguments)]
    fn review_done(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        view: &wire::RunView,
        now_ms: u64,
    ) -> Result<()> {
        let subject = stage.subject.clone().unwrap_or_default();
        let how = if view.state == RunState::Converged {
            format!("converged after {} round(s)", view.round)
        } else {
            format!("hit its cap of {} rounds", view.cap)
        };
        let report = a
            .artifacts
            .get(&subject)
            .filter(|_| carried_owner_notes(t, a))
            .map(|copy| crate::review::plan_notes_report(copy))
            .unwrap_or_default();
        if p.dial("finalize") == "auto" {
            // The report quotes the reviewer, so the line names only
            // where to read it.
            if !report.is_empty() {
                log::warn!(
                    "ticket {} {}/{}: finalized unasked though the last review round reports owner's notes not done or not checked, or no report; see the rounds beside {}",
                    t.id,
                    a.stage,
                    a.n,
                    a.artifacts
                        .get(&subject)
                        .map(|c| c.display().to_string())
                        .unwrap_or_default()
                );
            }
            self.send(
                t,
                ps,
                Some((a.stage.clone(), a.n)),
                "finalize",
                Body::WorkflowFinalize {
                    run: view.id.clone(),
                },
                now_ms,
            )?;
            return Ok(());
        }
        let copy = a
            .artifacts
            .get(&subject)
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &stage.name,
                name: "finalize",
                kind: DecisionKind::Permission,
                question: format!(
                    "The review of {subject} {how}. The reviewed copy is {copy}. \
                     Finalize it, or revise with --note?{report}"
                ),
                options: &["finalize", "revise", "park"],
                recommendation: Some("finalize".into()),
                attempt: Some((a.stage.clone(), a.n)),
            },
            now_ms,
        )
    }

    /// The run, not the ticket, names a plan review's sessions: each is
    /// recorded on attempt `idx` once, with the kind its view reports,
    /// so a report finds it offline. One ask per session for the
    /// ticket's life: a session whose record is gone is recorded with
    /// no kind, and one whose ask failed otherwise is asked again.
    fn note_run_sessions(
        &mut self,
        t: &mut Ticket,
        idx: usize,
        view: &wire::RunView,
        now_ms: u64,
    ) -> Result<()> {
        let roles = std::iter::once(("reviewer", view.reviewer.clone()))
            .chain(view.planner.clone().map(|id| ("planner", id)));
        for (role, id) in roles {
            if t.attempts[idx].run_sessions.contains_key(role) {
                continue;
            }
            let agent = match self.session_view(&id)? {
                Ok(session) => {
                    note_transcript(t, &id, &session, now_ms);
                    kind_word(session.kind).to_owned()
                }
                Err(reason) if reason == NO_SUCH_SESSION => String::new(),
                Err(reason) => {
                    log::warn!("session {id}: query failed: {reason}");
                    continue;
                }
            };
            t.attempts[idx]
                .run_sessions
                .insert(role.to_owned(), RunSession { session: id, agent });
        }
        Ok(())
    }

    /// Why the app has no run `run` for attempt `a`, from its
    /// operations log: the query path holds no state of its own, so the
    /// log of the operation that started the run is the only witness
    /// left. The sessions recorded for the run are named because failing
    /// the attempt leaves them as they were; whether their panes still
    /// exist is not asked.
    fn run_gone_reason(&mut self, t: &Ticket, a: &Attempt, run: &str) -> String {
        let start = t.ledger.iter().find(|o| {
            o.intent == "run"
                && o.attempt
                    .as_ref()
                    .is_some_and(|(stage, n)| *stage == a.stage && *n == a.n)
        });
        let gone = match start {
            Some(op) => match self.ask(Body::Find {
                operation: op.op.clone(),
            }) {
                Ok(reply) => run_gone(&reply),
                Err(e) => RunGone::Unknown(format!("{e:#}")),
            },
            None => RunGone::Unknown("no start operation in this ticket's ledger".into()),
        };
        let reason = match gone {
            RunGone::Dropped => format!(
                "review run gone: the app logged starting run {run} and no longer has it \
                 (the run or its project was removed, or the workspace was loaded from an \
                 older file)"
            ),
            RunGone::NeverHeard => format!(
                "review run gone: the app that answered has no record of starting run {run} \
                 (a different Switchboard instance or data directory answered)"
            ),
            RunGone::Unknown(detail) => format!(
                "review run gone: no such run; the app's operations log could not say why \
                 ({detail})"
            ),
        };
        let panes: Vec<String> = ["reviewer", "planner"]
            .iter()
            .filter_map(|role| {
                a.run_sessions
                    .get(*role)
                    .map(|s| format!("{role} {}", s.session))
            })
            .collect();
        if panes.is_empty() {
            return reason;
        }
        format!(
            "{reason}; sessions recorded for this run: {}",
            panes.join(", ")
        )
    }

    fn poll_workflow(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        now_ms: u64,
    ) -> Result<()> {
        let Some(run) = a.run.clone() else {
            return Ok(());
        };
        let view = match self.ask(Body::Workflow { run: run.clone() })? {
            Reply::Workflow { run } => run,
            Reply::Failed { reason } if reason == NO_SUCH_RUN => {
                let reason = self.run_gone_reason(t, a, &run);
                return self.fail_attempt(t, ps, &a.stage, a.n, &reason, now_ms);
            }
            // The app could not answer (busy, timed out on its own
            // thread): nothing is known about the run, so ask again.
            Reply::Failed { reason } => {
                log::warn!(
                    "ticket {} {}/{}: workflow query failed: {reason}; asking again",
                    t.id,
                    a.stage,
                    a.context
                );
                return self.save_ticket(t, now_ms);
            }
            other => bail!("workflow query answered {other:?}"),
        };
        let idx = t
            .attempts
            .iter()
            .position(|x| x.stage == a.stage && x.n == a.n)
            .expect("the attempt exists");
        // The card for the ticket is the planner's while the review runs.
        let face = view
            .planner
            .clone()
            .unwrap_or_else(|| view.reviewer.clone());
        t.attempts[idx].session = Some(face);
        if t.attempts[idx].state == AttemptState::Starting {
            t.attempts[idx].state = AttemptState::Running;
        }
        // The planner clone is made after the start reply, so it joins
        // the process list here, the first time it is seen.
        for id in view.planner.iter().chain(std::iter::once(&view.reviewer)) {
            if !t.processes.contains(id) {
                t.processes.push(id.clone());
            }
        }
        self.note_run_sessions(t, idx, &view, now_ms)?;
        self.save_ticket(t, now_ms)?;
        let subject = stage.subject.clone().unwrap_or_default();
        match view.state {
            RunState::Starting | RunState::AwaitingFeedback | RunState::AwaitingResponse => {
                // Back in a round after converging (the user's own
                // feedback round): the finalize question no longer
                // describes the run, and is asked again when it stops.
                self.withdraw_finalize(t, ps, a, now_ms)
            }
            RunState::Converged | RunState::AtCap => {
                self.review_done(t, ps, p, stage, a, &view, now_ms)
            }
            // The reviewer or planner stopped or exited without its
            // round file: the attempt failed like any agent's, and a
            // rerun starts a fresh review.
            RunState::Paused {
                reason,
                failed: true,
            } => {
                // A `paused` question left from a pause the user
                // continued in the app would send `continue` to a run
                // Dispatch no longer polls; `rerun` replaces it.
                cancel_pending(t, a, "paused");
                self.fail_attempt(t, ps, &a.stage, a.n, &format!("review: {reason}"), now_ms)
            }
            RunState::Paused {
                reason,
                failed: false,
            } => self.ensure_decision(
                t,
                ps,
                Ask {
                    stage: &stage.name,
                    name: "paused",
                    kind: DecisionKind::Permission,
                    question: format!("The review of {subject} paused: {reason}. Continue it?"),
                    options: &["continue", "park"],
                    recommendation: None,
                    attempt: Some((a.stage.clone(), a.n)),
                },
                now_ms,
            ),
            RunState::Finalized | RunState::HandedOff => {
                t.attempts[idx].state = AttemptState::Complete;
                t.attempts[idx].ended_ms = Some(now_ms);
                log::info!("ticket {} {}/{} finalized", t.id, a.stage, a.context);
                self.save_ticket(t, now_ms)?;
                for session in [Some(view.reviewer.clone()), view.planner.clone()]
                    .into_iter()
                    .flatten()
                {
                    self.send(
                        t,
                        ps,
                        Some((a.stage.clone(), a.n)),
                        "kill",
                        Body::SessionKill { session },
                        now_ms,
                    )?;
                }
                Ok(())
            }
        }
    }

    // --- across a project

    /// Every active ticket of `project`, in queue order, as far as the
    /// slots allow, then the queue view, each in a transaction of its
    /// own.
    ///
    /// The writer lock is held per ticket step, not for the pass: a
    /// step may fetch, read a provider or launch an agent, and an
    /// answer from the terminal or the window must not wait behind
    /// every ticket's slow work. Each step re-reads its ticket and the
    /// project under the lock, so what landed between steps is seen.
    pub fn step_project(&mut self, project: &str, now_ms: u64) -> Result<()> {
        // Read and pruned under the lock: a `take` or a reorder landing
        // between the read and the write would otherwise be lost.
        let mut tickets = self.transaction(|r| {
            let mut ps = r.load_project(project)?;
            let mut tickets: Vec<Ticket> = Vec::new();
            for id in ps.queue.iter().chain(&ps.closing) {
                if tickets.iter().any(|t| &t.id == id) {
                    continue;
                }
                match r.load_ticket(id) {
                    Ok(t) => tickets.push(t),
                    Err(e) => log::warn!("ticket {id}: {e}"),
                }
            }
            // A close finished but not yet saved to the project leaves
            // the id behind; a closed ticket is in neither list.
            let before = ps.clone();
            for t in &tickets {
                if matches!(t.state, TicketState::Closed { .. }) {
                    ps.queue.retain(|id| id != &t.id);
                    ps.closing.retain(|id| id != &t.id);
                }
            }
            requeue_strays(&mut ps, &tickets);
            if ps != before {
                r.save_project(&ps)?;
            }
            Ok(tickets)
        })?;
        // A ticket that parks or closes while it waits for the base tree
        // never ends that wait in `refresh_base_tree`.
        for t in &tickets {
            if !matches!(t.state, TicketState::Active) {
                self.base_waits.remove(&t.id);
            }
        }
        tickets.retain(|t| !matches!(t.state, TicketState::Closed { .. }));
        let mut running = 0u32;
        let mut pending = 0u32;
        for t in &tickets {
            // The pipeline copy can only take a ticket off the count, so
            // it is read only for one that would be on it.
            if ticket_costs_slot(t, None) && ticket_costs_slot(t, self.pipeline_of(t).ok().as_ref())
            {
                running += 1;
            }
            pending += u32::try_from(t.waiting_on_you().len()).unwrap_or(u32::MAX);
        }
        // Slots and the decision limit are operational knobs, not part
        // of what a ticket was promised, so they are read from the
        // project's live pipeline file: raising `slots` takes effect on
        // the next pass, for every ticket. A ticket's frozen copy
        // stands in only when the live file is unreadable.
        let live_policy = std::fs::read_to_string(self.data.pipeline(project))
            .ok()
            .and_then(|text| Pipeline::parse(&text).ok())
            .map(|p| p.policy);
        let free_gb = self.free_gb();
        for stale in &tickets {
            let id = stale.id.clone();
            let stepped = self.transaction(|r| {
                let mut ps = r.load_project(project)?;
                let mut t = match r.load_ticket(&id) {
                    Ok(t) => t,
                    Err(e) => {
                        log::warn!("ticket {id}: {e}");
                        return Ok(None);
                    }
                };
                let before = ps.clone();
                // A call made without the ticket in hand (a query, a
                // provider read) is put down to this one.
                r.health.borrow_mut().current = Some(id.clone());
                let result = r.step_one(
                    &mut t,
                    &mut ps,
                    live_policy.as_ref(),
                    (running, pending, free_gb),
                    now_ms,
                );
                r.health.borrow_mut().current = None;
                // A write is an fsync; most steps leave the project alone.
                if ps != before {
                    r.save_project(&ps)?;
                }
                result
            })?;
            if let Some(stepped) = stepped {
                if stepped.took_slot {
                    running += 1;
                }
                pending = pending.saturating_add(stepped.asked);
            }
        }
        // Whatever moved, the set follows: a sync is sent only when what
        // it would show differs from what it last showed.
        self.transaction(|r| {
            let mut ps = r.load_project(project)?;
            let refreshed: Vec<Ticket> = ps
                .queue
                .iter()
                .filter_map(|id| r.load_ticket(id).ok())
                .collect();
            if let Err(e) = crate::view::sync_queue(r, &mut ps, project, &refreshed, now_ms) {
                log::warn!("queue view: {e}");
            }
            r.save_project(&ps)
        })?;
        Ok(())
    }

    /// One ticket's step under the lock: what it changed in the
    /// project's counts, or `None` when the ticket was finishing a park
    /// or a close, inactive, or its pipeline copy unreadable.
    fn step_one(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        live_policy: Option<&crate::pipeline::Policy>,
        (running, pending, free_gb): (u32, u32, Option<u32>),
        now_ms: u64,
    ) -> Result<Option<Stepped>> {
        if matches!(t.state, TicketState::Parking { .. }) {
            if let Err(e) = self.finish_parking(t, ps, now_ms) {
                log_step_error(&t.id, &e);
            }
            return Ok(None);
        }
        if matches!(t.state, TicketState::Closing { .. }) {
            if let Err(e) = self.finish_closing(t, ps, now_ms) {
                log::error!("ticket {}: {e:#}", t.id);
            }
            return Ok(None);
        }
        if !t.active() {
            return Ok(None);
        }
        let p = match self.pipeline_of(t) {
            Ok(p) => p,
            Err(e) => {
                self.park(t, ps, &format!("pipeline copy unreadable: {e}"), now_ms)?;
                return Ok(None);
            }
        };
        let outside = outside_limit(t, &p);
        let stranded = self.stranded(t, &p)?;
        // A ticket enters a stage at the end of a step and cannot leave
        // it before the next pass, so this sees every marked stage.
        if (outside || stranded) && !t.slot_given_up {
            t.slot_given_up = true;
            self.save_ticket(t, now_ms)?;
        }
        let had_slot = ticket_costs_slot(t, Some(&p));
        let has_open = t.attempts.iter().any(Attempt::is_open);
        // Watching what runs is free, and so is a gate-only stage (a
        // lanes choice, a PR read) or closing a ticket past its last
        // stage: they launch nothing. Starting an agent takes a slot and
        // is refused while too much waits on the user. Taking a resource
        // takes a slot too, gate-only or not; a ticket that already
        // holds one has its slot and starts the stage's agent in it,
        // unless it has given that slot up: then it owes one. At such a stage no slot is needed, and the
        // other limits stand.
        let stage = p.stages.get(t.stage);
        let gate_only = stage.is_none_or(|s| s.kind() == StageKind::GateOnly);
        let takes_hold = stage.is_some_and(|s| {
            !Self::skipped(t, s)
                && s.needs
                    .iter()
                    .any(|n| !t.holds.iter().any(|h| &h.resource == n))
        });
        let policy = live_policy.unwrap_or(&p.policy);
        let room = running < policy.slots;
        let owes = t.slot_given_up && !outside && !t.holds.is_empty() && needs_slot(t, &p);
        let free_entry = has_open || (gate_only && !takes_hold && !owes);
        // The disk is read last, and only for a ticket it could hold: a
        // hold is logged when it begins.
        let within = (!free_entry || t.slot_given_up)
            && pending < policy.waiting_on_me
            && !self.disk_hold(policy, free_gb);
        let may_start = free_entry || ((outside || room || had_slot) && within);
        // Given a slot, what it holds counts again. An open attempt that
        // counts has its slot already.
        if t.slot_given_up
            && !outside
            && !stranded
            && ((room && within && needs_slot(t, &p)) || t.attempts.iter().any(costs_slot))
        {
            t.slot_given_up = false;
            self.save_ticket(t, now_ms)?;
        }
        self.slot = SlotPass {
            room,
            stage: t.stage,
            ..SlotPass::default()
        };
        if !may_start {
            // A clone running off the pass is taken up, and the next one
            // started, without a slot: nothing else would poll it.
            if let Err(e) = self.poll_clones(t, ps, &p, now_ms) {
                log_step_error(&t.id, &e);
            }
            if !t.active() {
                return Ok(Some(Stepped {
                    took_slot: false,
                    asked: 0,
                }));
            }
            // Letting go of what the ticket has left behind starts
            // nothing, so it does not wait for a slot either.
            if let Err(e) = self.let_go_queued(t, ps, &p, now_ms) {
                log_step_error(&t.id, &e);
            }
            // Asking launches nothing, so a resumed ticket's
            // questions do not wait for a slot.
            let asked = match self.ask_again_unslotted(t, ps, &p, now_ms) {
                Ok(asked) => u32::try_from(asked).unwrap_or(u32::MAX),
                Err(e) => {
                    log_step_error(&t.id, &e);
                    0
                }
            };
            let queued = !outside
                && !room
                && !ticket_costs_slot(t, Some(&p))
                && t.pending_decisions().is_empty();
            self.settle_slot_wait(t, queued, now_ms)?;
            return Ok(Some(Stepped {
                took_slot: false,
                asked,
            }));
        }
        match self.step(t, ps, &p, now_ms) {
            Ok(()) => self.health.borrow_mut().stepped(&t.id),
            Err(e) => log_step_error(&t.id, &e),
        }
        self.settle_slot_wait(t, false, now_ms)?;
        let took_slot = !had_slot && ticket_costs_slot(t, Some(&p));
        Ok(Some(Stepped {
            took_slot,
            asked: 0,
        }))
    }

    /// Whether a ticket with nothing running holds a resource while it
    /// waits for one whose holder owes a slot. Keeping its own, each
    /// would wait for the other. The other tickets are read only for one
    /// that holds something.
    fn stranded(&self, t: &Ticket, p: &Pipeline) -> Result<bool> {
        Ok(!outside_limit(t, p)
            && !t.holds.is_empty()
            && needs_slot(t, p)
            && !t.attempts.iter().any(costs_slot)
            && crate::services::waits_on_slotless(t, p, &self.tickets()?))
    }

    /// Nothing may start for this ticket until a slot is free. Asked
    /// where something is about to be launched, before anything of the
    /// launch is written, so the next pass tries again.
    fn waits_for_slot(&self, t: &Ticket, p: &Pipeline) -> bool {
        !self.slot.room && !outside_limit(t, p) && !ticket_costs_slot(t, Some(p))
    }

    /// The ticket's wait mark brought to what this pass found, and saved
    /// only when it changed. `queued`: the ticket could not be stepped
    /// for want of a slot. A held-back fixer or rebaser stays marked
    /// until its own context's pull request is read again, so one lane's
    /// reading does not drop another's wait.
    fn settle_slot_wait(&mut self, t: &mut Ticket, queued: bool, now_ms: u64) -> Result<()> {
        let pass = std::mem::take(&mut self.slot);
        let mut contexts = match &t.slot_wait {
            Some(SlotWait::Remedy { stage, contexts }) if *stage == t.stage => contexts.clone(),
            _ => BTreeSet::new(),
        };
        contexts.retain(|c| !pass.read.contains(c));
        if pass.stage == t.stage {
            contexts.extend(pass.remedies);
        }
        let mark = if !t.active() {
            None
        } else if queued {
            Some(SlotWait::Start)
        } else if !contexts.is_empty() {
            Some(SlotWait::Remedy {
                stage: t.stage,
                contexts,
            })
        } else {
            pass.start.then_some(SlotWait::Start)
        };
        if t.slot_wait != mark {
            t.slot_wait = mark;
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// Every project with a state file.
    pub fn projects(&self) -> Result<Vec<String>> {
        let dir = self.data.root.join("projects");
        let mut names = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                // A project whose primary file is gone still exists
                // through its backup, and a pass restores the primary.
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let stem = name
                    .strip_suffix(".json.bak")
                    .or_else(|| name.strip_suffix(".json"));
                if let Some(stem) = stem
                    && !names.iter().any(|n| n == stem)
                {
                    names.push(stem.to_owned());
                }
            }
        }
        names.sort();
        Ok(names)
    }

    /// One pass over every project.
    pub fn step_all(&mut self, now_ms: u64) -> Result<()> {
        self.stepping = true;
        if self
            .last_evidence_sweep_ms
            .is_none_or(|last| now_ms >= last.saturating_add(DAY_MS))
        {
            self.last_evidence_sweep_ms = Some(now_ms);
            self.sweep_evidence(now_ms);
        }
        for project in self.projects()? {
            if let Err(e) = self.supervisor_intent(&project, now_ms) {
                log::error!("project {project}: supervisor: {e:#}");
            }
            if let Err(e) = self.subscribe_active(&project, now_ms) {
                log::error!("project {project}: following tickets: {e:#}");
            }
            if let Err(e) = self.deliver_subscriptions(&project, now_ms) {
                log::error!("project {project}: subscriptions: {e:#}");
            }
            if let Err(e) = self.step_project(&project, now_ms) {
                log::error!("project {project}: {e}");
            }
        }
        Ok(())
    }

    /// Write an answer on a decision that waits on the user; the runner
    /// acts on it. A closing ticket's pending decisions wait on no one
    /// (`Ticket::waiting_on_you`), so an answer to one is refused rather
    /// than left on a closed ticket for nothing to act on.
    pub fn decide(
        &self,
        ticket: &str,
        decision: &str,
        answer: &str,
        note: Option<&str>,
        now_ms: u64,
    ) -> Result<Decision> {
        let path = self.data.ticket_file(ticket);
        self.data.with_lock(|| {
            let mut t = read_ticket(&path)?;
            if !t.waiting_on_you().iter().any(|d| d.id == decision) {
                if matches!(t.state, TicketState::Closing { .. }) {
                    bail!("ticket {ticket} is closing; its pending decisions are being cancelled");
                }
                bail!("ticket {ticket} has no pending decision {decision}");
            }
            let by = self.actor.as_deref().unwrap_or(BY_HAND);
            let d = t
                .decisions
                .iter_mut()
                .find(|d| d.id == decision)
                .with_context(|| format!("ticket {ticket} has no pending decision {decision}"))?;
            if !d.options.iter().any(|o| o == answer) && d.name != "lanes" {
                bail!("decision {decision} takes one of: {}", d.options.join(", "));
            }
            // Refused before anything is written, so the decision still
            // waits.
            if crate::needs_note(&d.name, answer) && note.is_none_or(|n| n.trim().is_empty()) {
                return Err(
                    UsageError(format!("{answer} takes --note <text> or --file <path>")).into(),
                );
            }
            // A supervisor answers only what the live table lets it; a
            // refusal is saved on the decision, which still waits.
            if bound_by_table(by)
                && !crate::supervisor::decides(&self.data, &t.project).contains(&d.name)
            {
                let name = d.name.clone();
                d.refusals.push(crate::ticket::Refusal {
                    by: by.to_owned(),
                    answer: answer.to_owned(),
                    at_ms: now_ms,
                });
                write_ticket_stamped(&self.data, &mut t, now_ms)?;
                if by != BY_SUPERVISOR {
                    bail!(
                        "{by} may not answer `{name}`: the project's supervisor table does not \
                         list it; the owner does, {}",
                        crate::supervisor::OWNER_ROUTES
                    );
                }
                bail!(
                    "the supervisor may not answer `{name}`; the owner does, {}; a command \
                     typed in the supervisor's pane is the supervisor's",
                    crate::supervisor::OWNER_ROUTES
                );
            }
            // A note no agent would read is refused, not dropped; the
            // decision still waits. An unreadable pipeline refuses
            // nothing: the answer is the owner's way out of it.
            if note.is_some_and(|n| !n.trim().is_empty()) {
                match self.pipeline_of(&t) {
                    Ok(p) => {
                        let d = t.decisions.iter().find(|d| d.id == decision);
                        if let Some(d) = d
                            && let NoteRoute::Refused(why) =
                                p.note_route(&d.stage, &d.name, answer, &d.options)
                        {
                            return Err(UsageError(why).into());
                        }
                    }
                    Err(e) => log::warn!("ticket {ticket}: note route unread: {e:#}"),
                }
            }
            if let Some(d) = t.decisions.iter().find(|d| d.id == decision)
                && let Some((context, asked)) =
                    crate::review::asked_head(&t, &d.name, answer, d.attempt.as_ref())
            {
                self.refuse_moved_head(&t, decision, answer, &context, &asked)?;
            }
            let d = t
                .decisions
                .iter_mut()
                .find(|d| d.id == decision)
                .with_context(|| format!("ticket {ticket} has no pending decision {decision}"))?;
            d.state = DecisionState::Answered {
                answer: answer.into(),
                note: note.map(str::to_owned),
                by: by.into(),
                at_ms: now_ms,
                acted: false,
            };
            let d = d.clone();
            // A rerun starts its stage again, so a pull request's
            // branches are brought up to their remote first.
            if answer == "rerun" && t.source.is_pull_request() {
                t.pr_sync_due = true;
            }
            write_ticket_stamped(&self.data, &mut t, now_ms)?;
            Ok(d)
        })
    }

    /// An answer bound to a head (`review::asked_head`) refused when the
    /// context's tree has moved since the question, so the decision still
    /// waits instead of the runner parking on it later. Nothing is
    /// written. A head that cannot be read refuses nothing: the runner
    /// compares again when it acts on the answer.
    fn refuse_moved_head(
        &self,
        t: &Ticket,
        decision: &str,
        answer: &str,
        context: &str,
        asked: &str,
    ) -> Result<()> {
        let head = self
            .pipeline_of(t)
            .and_then(|p| tree_of(t, &p, context).context("the context has no tree"))
            .and_then(|cwd| self.git.head(&cwd));
        let head = match head {
            Ok(h) => h,
            Err(e) => {
                log::warn!(
                    "ticket {}: decision {decision}: head of {context} unread: {e:#}",
                    t.id
                );
                return Ok(());
            }
        };
        if head == asked {
            return Ok(());
        }
        let ticket = &t.id;
        let lead = format!(
            "decision {decision} was asked at head {asked} but {context} is at {head}: \
             `{answer}` is not taken and the decision still waits."
        );
        if answer == "keep" {
            bail!(
                "{lead} `keep` cannot be taken at the new head; `dispatch decide {ticket} \
                 {decision} rerun` starts again from the branch as it is (a paid run)."
            );
        }
        bail!(
            "{lead} Nothing asks it again in place. To have the new head reviewed, run \
             `dispatch decide {ticket} {decision} park` (it stops every lane), once \
             `dispatch status` reads parked run `dispatch resume {ticket}`, then answer the \
             new `rerun` question with `rerun` (a new review, paid). `resume` also reruns what the \
             park stopped mid-run, in other lanes too (paid); `dispatch resume {ticket} \
             --no-rerun` (CLI only) asks about those instead."
        );
    }
}

impl Runner {
    /// The note of `dispatch decide --file <path>`: the file's text,
    /// unless it is one of the ticket's secret artifacts, which Dispatch
    /// never reads, or longer than `NOTE_FILE_MAX`. Both are a
    /// `UsageError`.
    pub fn note_from_file(&self, ticket: &str, path: &Path) -> Result<String> {
        let t = read_ticket(&self.data.ticket_file(ticket))?;
        let file = path
            .canonicalize()
            .with_context(|| format!("read {}", path.display()))?;
        if let Some(name) = t.secret_at(&file) {
            return Err(UsageError(format!("{name} is secret; Dispatch never reads it")).into());
        }
        let len = std::fs::metadata(&file)
            .with_context(|| format!("read {}", file.display()))?
            .len();
        if len > NOTE_FILE_MAX {
            return Err(UsageError(format!(
                "{} is {len} bytes; a note file holds at most {NOTE_FILE_MAX}",
                path.display()
            ))
            .into());
        }
        std::fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))
    }

    /// `dispatch park`: the parking intent written by command, with every
    /// open decision withdrawn in the same write, as a `park` answer's
    /// first write does. The runner's next pass cancels the open
    /// attempts and kills the processes (`finish_parking`), since the
    /// checks are its children. A closing or closed ticket is a
    /// `UsageError`; one already parking or parked is refused.
    pub fn request_park(&self, ticket: &str, reason: Option<&str>, now_ms: u64) -> Result<Ticket> {
        let reason = reason.unwrap_or("parked by hand");
        let path = self.data.ticket_file(ticket);
        self.data.with_lock(|| {
            let mut t = read_ticket(&path)?;
            match &t.state {
                TicketState::Active => {}
                TicketState::Closing { .. } => {
                    return Err(UsageError(format!("ticket {ticket} is closing")).into());
                }
                TicketState::Closed { .. } => {
                    return Err(UsageError(format!("ticket {ticket} is closed")).into());
                }
                TicketState::Parking { reason } => {
                    bail!("ticket {ticket} is already parking: {reason}")
                }
                TicketState::Parked { reason } => {
                    bail!("ticket {ticket} is already parked: {reason}")
                }
            }
            log::warn!("ticket {ticket} parking: {reason}");
            Self::parking_intent(&mut t, reason, self.actor.clone());
            write_ticket_stamped(&self.data, &mut t, now_ms)?;
            Ok(t)
        })
    }

    /// A parked ticket back to active, with the attempts its park
    /// cancelled mid-run authorised to run again (`reruns_on_resume`):
    /// the resume is the answer to each one's `rerun` question, written
    /// answered by `resume`. The runner asks about the rest, and takes
    /// the ticket from its current stage on its next pass.
    pub fn resume(&self, ticket: &str, now_ms: u64) -> Result<Resumed> {
        self.resume_with(ticket, true, now_ms)
    }

    /// A parked ticket back to active with nothing authorised: the
    /// runner asks about every failed or cancelled attempt.
    pub fn resume_asking(&self, ticket: &str, now_ms: u64) -> Result<Resumed> {
        self.resume_with(ticket, false, now_ms)
    }

    /// Nothing else is a resume: the answers and `Active` are one write.
    fn resume_with(&self, ticket: &str, rerun: bool, now_ms: u64) -> Result<Resumed> {
        let path = self.data.ticket_file(ticket);
        self.data.with_lock(|| {
            let mut t = read_ticket(&path)?;
            let TicketState::Parked { reason } = t.state.clone() else {
                bail!("ticket {ticket} is not parked");
            };
            // A resume would forget a branch reset half done.
            if let Some(intent) = &t.restart {
                let (at, command) = match &intent.stage {
                    Some(stage) => (stage.as_str(), format!("dispatch restart {ticket} {stage}")),
                    None => ("its stage", format!("dispatch restart {ticket}")),
                };
                bail!(
                    "ticket {ticket}: a restart at {at} is part done; run `{command}` again to finish it, or close the ticket"
                );
            }
            let mut no_reruns = None;
            let candidates = if rerun {
                match self.park_reruns(&t, &reason) {
                    Ok(reruns) => reruns,
                    Err(e) => {
                        log::warn!("ticket {ticket}: nothing reruns on the resume: {e:#}");
                        no_reruns = Some(format!("{e:#}"));
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            let mut reruns = Vec::new();
            for a in candidates {
                let Some((question, options)) = rerun_ask(&t, &a) else {
                    continue;
                };
                let mut d = new_decision(
                    &t,
                    Ask {
                        stage: &a.stage,
                        name: "rerun",
                        kind: DecisionKind::Permission,
                        question,
                        options,
                        recommendation: None,
                        attempt: Some((a.stage.clone(), a.n)),
                    },
                    now_ms,
                );
                d.state = DecisionState::Answered {
                    answer: "rerun".into(),
                    note: None,
                    by: BY_RESUME.into(),
                    at_ms: now_ms,
                    acted: false,
                };
                t.decisions.push(d);
                reruns.push(a);
            }
            if reruns.is_empty() {
                log::info!("ticket {ticket} resumed (was parked: {reason})");
            } else {
                let names: Vec<String> = reruns.iter().map(attempt_label).collect();
                log::info!(
                    "ticket {ticket} resumed (was parked: {reason}), rerunning {}",
                    names.join(", ")
                );
            }
            t.state = TicketState::Active;
            t.state_by.clone_from(&self.actor);
            // Whatever starts next starts on what the pull requests
            // have now.
            if t.source.is_pull_request() {
                t.pr_sync_due = true;
            }
            write_ticket_stamped(&self.data, &mut t, now_ms)?;
            Ok(Resumed {
                ticket: t,
                reruns,
                no_reruns,
            })
        })
    }

    /// What the park that left `t` parked cancelled and a resume reruns:
    /// the attempts the event log ends after that park's `parking` event
    /// keep an earlier park with the same reason out. An error says why
    /// nothing can rerun.
    fn park_reruns(&self, t: &Ticket, reason: &str) -> Result<Vec<Attempt>> {
        let p = self.pipeline_of(t)?;
        let ended =
            crate::events::ended_since_parking(&crate::events::log_path(&self.data), &t.id)?
                .context("the event log has no parking for it")?;
        Ok(reruns_on_resume(t, &p, reason, &ended))
    }
}

/// What a resume wrote.
pub struct Resumed {
    /// The ticket, active again.
    pub ticket: Ticket,
    /// The attempts it authorised to run again, as answers to their
    /// `rerun` questions.
    pub reruns: Vec<Attempt>,
    /// Why a resume that reruns found nothing to: the pipeline or the
    /// park's time could not be read.
    pub no_reruns: Option<String>,
}

/// An attempt as a person reads it: `stage (context) attempt n`.
#[must_use]
pub fn attempt_label(a: &Attempt) -> String {
    format!("{} ({}) attempt {}", a.stage, a.context, a.n)
}

impl Runner {
    /// What each running agent of the ticket's latest open attempt shows:
    /// `(label, text)`, the last `lines` of its pane with the project's
    /// secret values already replaced by Switchboard. A session that is
    /// no longer running is left out; an app too old to answer is an
    /// error that says to update it.
    pub fn screens(&mut self, t: &Ticket, lines: u32) -> Result<Vec<(String, String)>> {
        let Some(a) = t.attempts.iter().rev().find(|a| a.is_open()) else {
            return Ok(Vec::new());
        };
        let mut sessions: Vec<(String, String)> = Vec::new();
        match a.kind {
            AttemptKind::Agent => sessions.extend(
                a.session
                    .iter()
                    .map(|s| (format!("{}/{} agent", a.stage, a.context), s.clone())),
            ),
            AttemptKind::Review => {
                if let Some(round) = a.rounds.last() {
                    if let Some(implementer) = &round.implementer {
                        sessions.push((
                            format!("{}/{} r{} implementer", a.stage, a.context, round.n),
                            implementer.clone(),
                        ));
                    } else {
                        for r in round.reviewers.iter().filter(|r| r.result.is_none()) {
                            if let Some(session) = &r.session {
                                sessions.push((
                                    format!("{}/{} r{} {}", a.stage, a.context, round.n, r.name),
                                    session.clone(),
                                ));
                            }
                        }
                    }
                }
            }
            AttemptKind::Workflow => {
                if let Some(run) = a.run.clone()
                    && let Reply::Workflow { run } = self.ask(Body::Workflow { run })?
                {
                    let label = format!("{}/{}", a.stage, a.context);
                    sessions.extend(run.planner.map(|s| (format!("{label} planner"), s)));
                    sessions.push((format!("{label} reviewer"), run.reviewer));
                }
            }
            AttemptKind::GateOnly => {}
        }
        let mut out = Vec::new();
        for (label, session) in sessions {
            match self.ask(Body::SessionScreen {
                session,
                lines: Some(lines),
            })? {
                Reply::Screen { text } => out.push((label, text)),
                Reply::Failed { reason }
                    if reason == "not running" || reason == NO_SUCH_SESSION => {}
                Reply::Failed { reason }
                    if reason.starts_with("bad request") && reason.contains("session.screen") =>
                {
                    bail!("this Switchboard has no session.screen; update the app")
                }
                Reply::Failed { reason } => bail!("session.screen failed: {reason}"),
                other => bail!("session.screen answered {other:?}"),
            }
        }
        Ok(out)
    }
}

/// Switchboard's reply to a session query for a record it does not
/// have; the one failure that means the session is gone.
pub(crate) const NO_SUCH_SESSION: &str = "no such session";
/// Switchboard's reply to a `workflow` query for a run it does not have;
/// the one failure that means the run is gone.
pub(crate) const NO_SUCH_RUN: &str = "no such run";

/// What the app's operations log says of a run it answers `no such run`
/// for.
#[derive(Debug, PartialEq, Eq)]
enum RunGone {
    /// The start is logged: the app kept the run, then lost it.
    Dropped,
    /// Nothing is logged: the app that answered never started it.
    NeverHeard,
    /// The log could not say, and why.
    Unknown(String),
}

/// Classify `find`'s reply for the operation that started a run. Only
/// the `Run` record decides: every logged id that is gone is reported
/// removed, and a `workflow.start` line also lists the reviewer and
/// planner, so a removed session says nothing about the run.
fn run_gone(reply: &Reply) -> RunGone {
    match reply {
        Reply::Found { records } => {
            match records.iter().find(|f| f.kind == wire::RecordKind::Run) {
                Some(f) if f.removed => RunGone::Dropped,
                Some(_) => RunGone::Unknown("the log lists the run as present".into()),
                None if records.is_empty() => RunGone::NeverHeard,
                None => RunGone::Dropped,
            }
        }
        Reply::Failed { reason } => RunGone::Unknown(reason.clone()),
        other => RunGone::Unknown(format!("find answered {other:?}")),
    }
}

/// A running pane whose card says the agent is at work: after a Stop,
/// a turn ended but the work did not (background agents, a tool).
pub(crate) fn busy(view: &wire::SessionView) -> bool {
    view.liveness == wire::Liveness::Running && view.card == wire::CARD_WORKING
}

/// A running pane whose last Stop listed background work or a wakeup
/// the app still holds it for: the turn ended, the work did not. Checked
/// only with an artifact missing, so a present one completes as ever.
fn held(view: &wire::SessionView, now_ms: u64) -> bool {
    view.liveness == wire::Liveness::Running
        && view.held_until_ms.is_some_and(|until| now_ms < until)
}

/// For a poll with an artifact missing: when the view is `held`, record
/// the hold under `session` in `holds` and restart the idle count. Each
/// poller removes the session's entry before it reads the view, so an
/// entry stands only while every poll writes it back here.
pub(crate) fn hold_if_held(
    holds: &mut BTreeMap<String, Held>,
    session: &str,
    view: &wire::SessionView,
    now_ms: u64,
    polls: &mut u32,
) -> bool {
    if !held(view, now_ms) {
        return false;
    }
    *polls = 0;
    holds.insert(
        session.to_owned(),
        Held {
            pending: view.pending.clone(),
            wakeup_at_ms: view.wakeup_at_ms,
            until_ms: view.held_until_ms.unwrap_or_default(),
        },
    );
    true
}

/// The end of a "stopped without writing" reason when the last Stop
/// still listed work: ` (still listed: shell)`, else nothing.
pub(crate) fn still_listed(view: &wire::SessionView) -> String {
    if view.pending.is_empty() {
        String::new()
    } else {
        format!(" (still listed: {})", view.pending.join(", "))
    }
}

/// The idle count after one more poll with an artifact missing: only a
/// card at the prompt counts towards giving up, any other starts again.
pub(crate) fn idle_polls(view: &wire::SessionView, polls: u32) -> u32 {
    if view.card == wire::CARD_IDLE {
        polls + 1
    } else {
        0
    }
}

/// Whether the agent has stopped since its last nudge: with none, any
/// stop counts; after one, only a stop later than it.
pub(crate) fn stopped_since(stop_at_ms: Option<u64>, last_nudge: Option<u64>) -> bool {
    match (stop_at_ms, last_nudge) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(stop), Some(nudge)) => stop > nudge,
    }
}

/// What a session view says about an attempt's agent, taken into the
/// record (running once seen, its last stop), and whether it counts as
/// stopped.
fn observe_stop(attempt: &mut Attempt, view: &wire::SessionView) -> bool {
    if attempt.state == AttemptState::Starting {
        attempt.state = AttemptState::Running;
    }
    if let Some(stop) = view.last_stop_at_ms {
        attempt.stop_at_ms = Some(stop);
    }
    stopped_after_nudges(
        view,
        attempt.stop_at_ms,
        &attempt.nudges,
        &mut attempt.polls_since_stop,
    )
}

/// Whether an agent counts as stopped: a stop since its last nudge, a
/// clean exit, a nudged session that has ended, or a nudge gone
/// unanswered past the idle grace, which would otherwise be waited on
/// forever. With a nudge out and the session running, this poll is
/// counted towards that grace.
pub(crate) fn stopped_after_nudges(
    view: &wire::SessionView,
    stop_at_ms: Option<u64>,
    nudges: &[u64],
    polls_since_stop: &mut u32,
) -> bool {
    if stopped_since(stop_at_ms, nudges.last().copied())
        || matches!(view.liveness, wire::Liveness::Exited { code: Some(0) })
    {
        return true;
    }
    if nudges.is_empty() {
        return false;
    }
    // A nudge goes out only after a stop, so a session that ended since
    // still stopped once: its tree is judged as that stop left it.
    if view.liveness != wire::Liveness::Running {
        return true;
    }
    *polls_since_stop = idle_polls(view, *polls_since_stop);
    unanswered(stop_at_ms, nudges, *polls_since_stop)
}

/// Whether the last nudge went unanswered: no stop came after it within
/// the idle grace. Read from the record alone, so a restart keeps it.
pub(crate) fn unanswered(stop_at_ms: Option<u64>, nudges: &[u64], polls_since_stop: u32) -> bool {
    !nudges.is_empty()
        && !stopped_since(stop_at_ms, nudges.last().copied())
        && polls_since_stop >= STOP_IDLE_POLLS
}

/// What a stop with the tree not clean comes to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DirtyStep {
    /// Record a nudge stamped `at_ms` and send it, `k` of `of`.
    Nudge { at_ms: u64, k: usize, of: u32 },
    /// The failure, with the clause its reason ends with.
    Fail(String),
}

/// The nudge or the failure for an agent that stopped (or never
/// answered its nudge, or ended) with its tree not clean, read from its
/// record and `on_dirty`. A nudge is stamped after the stop it answers,
/// so that stop never counts as the reply to it, however late in the
/// pass Switchboard reported it.
pub(crate) fn dirty_step(
    on_dirty: OnDirty,
    nudges: &[u64],
    stop_at_ms: Option<u64>,
    polls_since_stop: u32,
    running: bool,
    now_ms: u64,
) -> DirtyStep {
    let sent = nudges.len();
    let unanswered = unanswered(stop_at_ms, nudges, polls_since_stop);
    let mut suffix = dirty_suffix(sent);
    match on_dirty {
        OnDirty::Nudge(of) if running && sent < of as usize && !unanswered => {
            let at_ms = stop_at_ms.map_or(now_ms, |stop| now_ms.max(stop + 1));
            return DirtyStep::Nudge {
                at_ms,
                k: sent + 1,
                of,
            };
        }
        _ if unanswered => suffix.push_str("; no stop came after the last nudge"),
        _ if !running && sent > 0 && !stopped_since(stop_at_ms, nudges.last().copied()) => {
            suffix.push_str("; the session ended with no stop after the last nudge");
        }
        OnDirty::Nudge(_) if !running && sent == 0 => {
            suffix.push_str("; the session had ended, so it was not nudged");
        }
        _ => {}
    }
    DirtyStep::Fail(suffix)
}

/// The clause a dirty-tree failure ends with: how many nudges came
/// before it.
pub(crate) fn dirty_suffix(sent: usize) -> String {
    match sent {
        0 => String::new(),
        1 => ", after 1 nudge".into(),
        n => format!(", after {n} nudges"),
    }
}

/// An open attempt with an agent or a review run in it. A gate-only
/// attempt launches nothing.
pub(crate) fn costs_slot(a: &Attempt) -> bool {
    a.is_open() && a.kind != AttemptKind::GateOnly
}

/// Whether a ticket counts against the policy's `slots`: active, not at
/// a stage outside the limit, with a running attempt or a resource held
/// in a slot it was given. `p` is the ticket's pipeline copy; one that
/// cannot be read marks no stage.
#[must_use]
pub fn ticket_costs_slot(t: &Ticket, p: Option<&Pipeline>) -> bool {
    t.active()
        && !p.is_some_and(|p| outside_limit(t, p))
        && (t.attempts.iter().any(costs_slot) || (!t.holds.is_empty() && !t.slot_given_up))
}

/// Whether the ticket stands at a `counts = false` stage that runs for
/// it: whatever is open or held there, it takes no slot.
#[must_use]
pub fn outside_limit(t: &Ticket, p: &Pipeline) -> bool {
    p.stages
        .get(t.stage)
        .is_some_and(|s| !s.counts_slot() && !Runner::skipped(t, s))
}

/// Whether the ticket's current stage starts something or holds a
/// resource, so a ticket there needs a slot unless the stage is outside
/// the limit. A stage skipped for the ticket, or none, needs nothing.
fn needs_slot(t: &Ticket, p: &Pipeline) -> bool {
    p.stages.get(t.stage).is_some_and(|s| {
        !Runner::skipped(t, s) && (s.kind() != StageKind::GateOnly || !s.needs.is_empty())
    })
}

/// A lane a close removes on its own: one not removed yet with a
/// repository of its own, cut as a worktree of that repository's clone.
/// Any other lane is a path inside the ticket's tree and goes with it.
fn removes_lane(p: &Pipeline, lane: &LaneRecord) -> bool {
    !lane.removed && p.lane(&lane.name).is_some_and(|l| l.repo.is_some())
}

/// The worktrees of the lanes in `lanes` that have a repository of
/// their own and sit strictly inside `cwd`, for the root or joined
/// context; none for a lane's own (`lane` is `Some`). What `tree_clean`
/// reads on their own terms. It takes the lanes alone so a caller
/// holding one of the ticket's attempts mutably can still borrow them.
fn nested_lanes(
    lanes: &[LaneRecord],
    p: &Pipeline,
    cwd: &Path,
    lane: Option<&str>,
) -> Vec<PathBuf> {
    if lane.is_some() {
        return Vec::new();
    }
    lanes
        .iter()
        .filter(|l| removes_lane(p, l))
        .map(|l| l.worktree.clone())
        .filter(|w| w != cwd && w.starts_with(cwd))
        .collect()
}

/// The paths a close of `t` would remove, in the order `remove_trees`
/// removes them: lanes of their own repositories, then the ticket's
/// tree. Nothing for a pipeline that works in place.
#[must_use]
pub fn close_removes(t: &Ticket, p: &Pipeline) -> Vec<PathBuf> {
    let (lanes, tree) = close_trees(t, p);
    let mut paths: Vec<PathBuf> = lanes.iter().map(|&i| t.lanes[i].worktree.clone()).collect();
    paths.extend(tree.map(Path::to_path_buf));
    paths
}

/// The branches a close of `t` keeps, with the clone each is in: lanes
/// of their own repositories, then the ticket's tree, in the order
/// `close_removes` lists their trees. Nothing for a pipeline that works
/// in place or a ticket never cut.
#[must_use]
pub fn kept_branches(t: &Ticket, p: &Pipeline, data: &DataDir) -> Vec<(String, PathBuf)> {
    if !p.cuts_worktrees() || t.tree.is_none() {
        return Vec::new();
    }
    let mut kept: Vec<(String, PathBuf)> = t
        .lanes
        .iter()
        .filter(|l| p.lane(&l.name).is_some_and(|lane| lane.repo.is_some()))
        .map(|l| {
            (
                l.branch.clone(),
                data.lane_repo_dir(&p.project.name, &l.name),
            )
        })
        .collect();
    // A copy whose template no longer renders only leaves the tree's
    // branch unlisted; a take and a restart refuse one that does not.
    if let Ok(branch) = tree_branch(t, p, tree_pr(t, p)) {
        kept.push((branch, data.repo_dir(&p.project.name)));
    }
    kept
}

/// The pull request whose branch is the ticket's tree: one in a lane
/// without a repository of its own.
pub(crate) fn tree_pr<'a>(t: &'a Ticket, p: &Pipeline) -> Option<&'a PullRequestSource> {
    t.source
        .pull_requests
        .iter()
        .find(|pr| p.lane(&pr.lane).is_some_and(|l| l.repo.is_none()))
}

/// The branch of the ticket's tree: its pull request's (`tree_pr`),
/// else the one the pipeline's template names after the issue.
pub(crate) fn tree_branch(
    t: &Ticket,
    p: &Pipeline,
    pr: Option<&PullRequestSource>,
) -> Result<String> {
    match pr {
        Some(pr) => Ok(pr.local().to_owned()),
        None => crate::branch::tree(p, &t.source),
    }
}

/// A context the cut has yet to make, as far as its clone goes.
struct CutContext<'a> {
    /// `the tree` or `lane <name>`.
    what: String,
    /// The directory of the clone it is cut from.
    clone: PathBuf,
    /// For a lane, its cut and its repository's URL; `None` for the
    /// tree.
    lane: Option<(&'a LaneCut, &'a str)>,
}

/// The contexts still to make, in the order they are cloned and cut: the
/// tree if it is not cut, then each of `lanes` with a repository of its
/// own.
fn cut_contexts<'a>(
    data: &DataDir,
    t: &Ticket,
    p: &'a Pipeline,
    lanes: &'a [LaneCut],
) -> Vec<CutContext<'a>> {
    let tree = t.tree.is_none().then(|| CutContext {
        what: "the tree".to_owned(),
        clone: data.repo_dir(&p.project.name),
        lane: None,
    });
    let own = lanes.iter().filter_map(|l| {
        let lane = &p.lanes[l.index];
        Some(CutContext {
            what: format!("lane {}", lane.name),
            clone: data.lane_repo_dir(&p.project.name, &lane.name),
            lane: Some((l, lane.repo.as_deref()?)),
        })
    });
    tree.into_iter().chain(own).collect()
}

/// `cut_contexts` of `t`, each as its name and clone directory.
pub(crate) fn clone_contexts(
    data: &DataDir,
    t: &Ticket,
    p: &Pipeline,
) -> Result<Vec<(String, PathBuf)>> {
    let lanes = lanes_to_cut(t, p)?;
    Ok(cut_contexts(data, t, p, &lanes)
        .into_iter()
        .map(|c| (c.what, c.clone))
        .collect())
}

/// The lanes the cut has yet to record, in pipeline order. A ticket
/// from pull requests checks their branches out instead of cutting its
/// own, so only its lanes with a pull request are cut.
fn lanes_to_cut(t: &Ticket, p: &Pipeline) -> Result<Vec<LaneCut>> {
    let prs = &t.source.pull_requests;
    let tree = tree_branch(t, p, tree_pr(t, p))?;
    let mut cuts = Vec::new();
    for (index, lane) in p.lanes.iter().enumerate() {
        if t.lanes.iter().any(|l| l.name == lane.name) {
            continue;
        }
        let pr = prs.iter().find(|pr| pr.lane == lane.name);
        if !prs.is_empty() && pr.is_none() {
            continue;
        }
        let branch = match pr {
            Some(pr) => pr.local().to_owned(),
            None if lane.repo.is_some() => crate::branch::lane_branch(p, lane, &t.source)?,
            None => tree.clone(),
        };
        cuts.push(LaneCut {
            index,
            branch,
            pr: pr.cloned(),
        });
    }
    Ok(cuts)
}

/// The latest `branch` decision of the cut, the one whose answer counts.
fn latest_branch_decision(t: &mut Ticket) -> Option<&mut Decision> {
    t.decisions
        .iter_mut()
        .rev()
        .find(|d| d.stage == CUT && d.name == "branch")
}

/// The `branch` decision's question: which contexts (`what`, clone,
/// commits) hold a branch of the ticket's name with commits, and what
/// each answer does. Contexts whose branch had nothing are not named;
/// the cut deleted theirs before asking.
fn branch_question(branch: &str, moved: &[(&str, &Path, u64)], fresh_to: &str) -> String {
    let named: Vec<String> = moved
        .iter()
        .map(|(what, clone, n)| {
            let commits = if *n == 1 { "commit" } else { "commits" };
            format!("{what}, {n} {commits}, in {}", clone.display())
        })
        .collect();
    format!(
        "the branch {branch} has commits from an earlier ticket: {}. \
         reuse: cut on it at its head and go on from that work; \
         fresh: rename it to {fresh_to} and cut a new one; \
         park: park the ticket and leave the branch with commits as it is",
        named.join("; ")
    )
}

/// The lanes a close of `t` removes on their own, as indices into
/// `t.lanes`, and the ticket's tree if it is still there: the one copy
/// of the rule that the removal follows, the preflight checks and the
/// confirmation lists. Indices, because the removal needs each lane's
/// name and flag as well as its path.
fn close_trees<'a>(t: &'a Ticket, p: &Pipeline) -> (Vec<usize>, Option<&'a Path>) {
    if !p.cuts_worktrees() {
        return (Vec::new(), None);
    }
    let lanes = t
        .lanes
        .iter()
        .enumerate()
        .filter(|(_, l)| removes_lane(p, l))
        .map(|(i, _)| i)
        .collect();
    let tree = t.tree.as_deref().filter(|_| !t.close.tree_removed);
    (lanes, tree)
}

/// Only a `Closing` ticket belongs on the closing list. Any other goes
/// back to the queue, where the set and `dispatch queue` see it, rather
/// than being stepped from a list nothing shows.
fn requeue_strays(ps: &mut ProjectState, tickets: &[Ticket]) {
    for t in tickets {
        if ps.closing.contains(&t.id) && !matches!(t.state, TicketState::Closing { .. }) {
            log::warn!(
                "ticket {} is on the closing list but {}; back to the queue",
                t.id,
                t.state.label()
            );
            ps.closing.retain(|id| id != &t.id);
            if !ps.queue.contains(&t.id) {
                ps.queue.push(t.id.clone());
            }
        }
    }
}

/// The PR is read again on the next pass instead of after the poll
/// interval.
fn recheck_pr(t: &mut Ticket, attempt: Option<&(String, u32)>) {
    if let Some((stage, n)) = attempt
        && let Some(a) = find_attempt_mut(t, stage, *n)
        && let Some(pr) = &mut a.pr
    {
        pr.checked_ms = 0;
    }
}

/// Whether the stage is a `pr-merged` watch.
pub(crate) fn is_merge_watch(stage: &Stage) -> bool {
    matches!(&stage.gate, Some(Gate::External { check, .. }) if check == "pr-merged")
}

/// Whether the decision's attempt is of a `pr-merged` watch, whatever
/// the pipeline names its decision.
fn watches_merge(p: &Pipeline, attempt: Option<&(String, u32)>) -> bool {
    attempt.is_some_and(|(stage, _)| {
        p.stages
            .iter()
            .any(|s| &s.name == stage && is_merge_watch(s))
    })
}

/// Whether context `ctx`'s pull request merged: its last attempt at a
/// `pr-merged` watch completed. Nothing is left there to bring up,
/// push or check again.
fn merged_in(t: &Ticket, p: &Pipeline, ctx: &str) -> bool {
    p.stages.iter().filter(|s| is_merge_watch(s)).any(|s| {
        t.attempts
            .iter()
            .filter(|a| a.stage == s.name && a.context == ctx && a.kind == AttemptKind::GateOnly)
            .max_by_key(|a| a.n)
            .is_some_and(|a| a.state == AttemptState::Complete)
    })
}

/// Whether the merge decision for attempt `a` is pending.
fn pending_for(t: &Ticket, a: &Attempt, decision: &str) -> bool {
    let key = Some((a.stage.clone(), a.n));
    t.decisions
        .iter()
        .any(|d| d.pending() && d.stage == a.stage && d.name == decision && d.attempt == key)
}

/// What a merge question adds for a lane on a recorded base other than
/// its pipeline's: the branch its pull request merges into, so it is not
/// taken for the default branch. Empty for any other lane.
fn merges_into(t: &Ticket, p: &Pipeline, context: &str) -> String {
    let Some(lane) = p.lane(context) else {
        return String::new();
    };
    match crate::base::recorded(t, lane) {
        Some(b) if b.follows() && b.name != crate::base::pipeline_branch(p, Some(lane)) => format!(
            " It merges into {}, this ticket's base, not {}.",
            b.name,
            crate::base::pipeline_branch(p, Some(lane))
        ),
        _ => String::new(),
    }
}

/// The merge decision's question: the PR open at its head, `after`,
/// how a wait on another lane's merge ended, and `conflict`, a conflict
/// that was not sent back, when there are those.
fn merge_question(a: &Attempt, conflict: Option<&str>, after: Option<&Released>) -> String {
    let (number, url, head) =
        a.pr.as_ref()
            .map(|pr| (pr.number, pr.url.as_str(), pr.head.as_str()))
            .unwrap_or_default();
    let mut q = format!(
        "{} ({}): PR #{number} {url} is open at {}",
        a.stage,
        a.context,
        short_head(head)
    );
    match (after, conflict) {
        (None, None) => q.push_str("; merge it there."),
        (Some(after), None) if after.plain => {
            let _ = write!(q, "; {}; merge it there.", after.clause);
        }
        (Some(after), None) => {
            let _ = write!(
                q,
                ", but {}; merge only once the base has the change.",
                after.clause
            );
        }
        (None, Some(conflict)) => {
            let _ = write!(q, ", but {conflict}");
        }
        (Some(after), Some(conflict)) if after.plain => {
            let _ = write!(q, "; {}, but {conflict}", after.clause);
        }
        (Some(after), Some(conflict)) => {
            let _ = write!(q, ", but {}, and {conflict}", after.clause);
        }
    }
    q.push_str(" Dispatch resolves this when the provider reports the merge.");
    q
}

/// Where a lane's merge stands against one lane it waits on.
enum Dep {
    /// Still waiting, on the merge or its base pipeline.
    Holds(MergeWait),
    /// Done waiting: the wait as it ended, the clause the question names,
    /// and whether that clause is plain ("merge it there").
    Ends(MergeWait, String, bool),
}

/// Where a lane's merge stands against `dep`, whose latest merge watch
/// is `latest`, while `dep` has not merged: held on `wait`, or ended by
/// a closed pull request or a failed watch. `None` once it merged.
fn unmerged(dep: &str, latest: &Attempt, wait: MergeWait) -> Option<Dep> {
    if latest.is_open()
        && let Some(pr) = latest.pr.as_ref().filter(|pr| pr.checks == "closed")
    {
        let clause = format!("{dep}'s PR #{} was closed without merging", pr.number);
        return Some(Dep::Ends(wait, clause, false));
    }
    if let AttemptState::Failed { reason } = &latest.state {
        let clause = format!("{dep}'s merge watch failed: {reason}");
        return Some(Dep::Ends(wait, clause, false));
    }
    (latest.state != AttemptState::Complete).then_some(Dep::Holds(wait))
}

/// Whether a lane's merge question is held behind another lane's merge.
enum Hold {
    /// No merge order applies.
    Free,
    /// Held: the wait to record.
    Held(MergeWait),
    /// The hold ends now: the wait to record, its `released` set.
    Release(MergeWait),
    /// It ended before: the question as it was asked.
    Released(Released),
}

/// A plain release of an earlier attempt of `a`'s context at its stage
/// (one sent back since) that still stands: the lane it waited on still
/// merged, as the same commit. Nothing is read again for it.
fn carried_release(t: &Ticket, p: &Pipeline, a: &Attempt) -> Option<Hold> {
    let earlier = t
        .attempts
        .iter()
        .filter(|x| x.stage == a.stage && x.context == a.context && x.n < a.n)
        .filter_map(|x| x.waits.as_ref())
        .rfind(|w| w.released.as_ref().is_some_and(|r| r.plain))?;
    if !merged_in(t, p, &earlier.lane) {
        return None;
    }
    let commit = t
        .attempts
        .iter()
        .filter(|x| x.stage == a.stage && x.context == earlier.lane)
        .max_by_key(|x| x.n)
        .and_then(|x| x.pr.as_ref())
        .and_then(|pr| pr.merge_commit.clone());
    if commit != earlier.commit {
        return None;
    }
    Some(Hold::Release(earlier.clone()))
}

/// A head as a question shows it.
fn short_head(head: &str) -> String {
    head.chars().take(8).collect()
}

/// The head the last trip back from the merge watch left the branch at,
/// when the tree is still there: the context's attempt before `a` was
/// sent back from this stage and nothing has moved the branch since,
/// whatever moved it (a refresh, a rebaser, a hand rebase). A second
/// trip would change nothing.
fn trip_left_head(t: &Ticket, a: &Attempt, head: &str) -> Option<String> {
    let before = t
        .attempts
        .iter()
        .filter(|x| {
            x.stage == a.stage
                && x.context == a.context
                && x.kind == AttemptKind::GateOnly
                && x.n < a.n
        })
        .max_by_key(|x| x.n)?;
    let AttemptState::Cancelled { reason } = &before.state else {
        return None;
    };
    if !reason.starts_with(&format!("{SENT_BACK_FROM}{}: ", a.stage)) {
        return None;
    }
    let left = before.pr.as_ref()?.head.clone();
    same_commit(&left, head).then_some(left)
}

/// How a sent-back attempt's cancellation reason starts; the gate's
/// name and the note follow, as `send_back` writes them.
const SENT_BACK_FROM: &str = "sent back from ";

/// The note a `rerun` answer, on decision `decision`, gives its attempt's
/// replacement, under its `rework` key: the answer's own note, else the
/// one a send-back or a restart's `--note` gave the attempt, quoted by
/// its cancellation reason, which a park took off `t.rework` before any
/// attempt carried it; then where the replaced attempt's notes are. An
/// agent stage's prompt takes a note, and so does a code review's first
/// fix pass (where "start over" also drops the carried points).
fn rerun_note(t: &Ticket, p: &Pipeline, decision: usize) -> Option<(String, String)> {
    let d = &t.decisions[decision];
    let (stage, n) = d.attempt.as_ref()?;
    if !matches!(
        p.stages.iter().find(|s| &s.name == stage)?.kind(),
        StageKind::Agent | StageKind::Review
    ) {
        return None;
    }
    let replaced = find_attempt(t, stage, *n)?;
    let own = match &d.state {
        DecisionState::Answered { note, .. } => note.clone(),
        _ => None,
    };
    let mut note = own.or_else(|| match &replaced.state {
        AttemptState::Cancelled { reason } => reason
            .strip_prefix(SENT_BACK_FROM)
            .or_else(|| reason.strip_prefix(DISCARDED_BY))
            .and_then(|rest| rest.split_once(": "))
            .map(|(_, note)| note.to_owned()),
        _ => None,
    })?;
    if let Some(previous) = previous_notes(t, replaced) {
        note.push_str(&previous);
    }
    Some((rework_key(stage, &replaced.context), note))
}

/// What a note for the agent after `a` ends with: where `a`'s notes
/// are, when Dispatch may point an agent at them, so the next agent can
/// read what the last one found.
pub(crate) fn previous_notes(t: &Ticket, a: &Attempt) -> Option<String> {
    let path = a
        .artifacts
        .get("notes")
        .filter(|path| readable_notes(t, path).is_some())?;
    Some(format!(
        " (the previous attempt's notes are at {})",
        path.display()
    ))
}

/// Whether a refresh rebaser has run on the lane since it last moved.
fn rebased_since_moved(t: &Ticket, lane: &LaneRecord) -> bool {
    t.attempts.iter().any(|a| {
        a.stage == REFRESH
            && a.context == lane.name
            && lane
                .refreshed
                .as_ref()
                .is_none_or(|r| a.started_ms > r.at_ms)
    })
}

/// The notes of the latest finished refresh rebaser in `lane` that
/// served the move being recorded: one started after the lane's previous
/// bring-up, or any when there was none. A previous bring-up recorded
/// before its time was kept says nothing about which move an older
/// rebaser served, so nothing is attached after it.
fn rebaser_notes(t: &Ticket, lane: &str, previous: Option<&Refreshed>) -> Option<PathBuf> {
    let after = match previous {
        None => None,
        Some(r) if r.at_ms > 0 => Some(r.at_ms),
        Some(_) => return None,
    };
    t.attempts
        .iter()
        .filter(|a| a.stage == REFRESH && a.context == lane && !a.is_open())
        .filter(|a| after.is_none_or(|ms| a.started_ms > ms))
        .filter_map(|a| Some((a.n, a.artifacts.get("notes").filter(|p| p.is_file())?)))
        .max_by_key(|(n, _)| *n)
        .map(|(_, path)| path.clone())
}

/// Who rewrote `lane`'s branch for the bring-up `r`, read from the
/// attempts and answers recorded at or before it, so the event written
/// with it and a later `show` agree. A clean rebase or a move is git's.
/// After a conflict, only a rebaser started at or after the conflict
/// worked on it (any, for a conflict from before its time was kept); a
/// `recheck` answer to the `refresh` question or a `rerun` answer to the
/// lane's rebaser's `rerun` question newer than that rebaser adopted a
/// hand rebase, as does a bring-up with no such rebaser; else that
/// rebaser's state says, and one that failed or was cancelled cannot
/// tell its own work from a hand rebase made before a park.
pub(crate) fn brought_up_by(t: &Ticket, lane: &str, r: &Refreshed) -> wire_dispatch::BroughtUpBy {
    use wire_dispatch::BroughtUpBy;
    if !r.commits || (r.conflict.is_none() && r.notes.is_none()) {
        return BroughtUpBy::Git;
    }
    let since = r.conflict.as_ref().map_or(0, |c| c.at_ms);
    let rebaser = t
        .attempts
        .iter()
        .filter(|a| a.stage == REFRESH && a.context == lane)
        .filter(|a| (since..=r.at_ms).contains(&a.started_ms))
        .max_by_key(|a| (a.started_ms, a.n));
    let adopted = t
        .decisions
        .iter()
        .filter_map(|d| {
            let DecisionState::Answered { answer, at_ms, .. } = &d.state else {
                return None;
            };
            let counts = match d.name.as_str() {
                REFRESH => answer == "recheck",
                "rerun" => {
                    answer == "rerun"
                        && d.attempt.as_ref().is_some_and(|(stage, n)| {
                            stage == REFRESH
                                && find_attempt(t, REFRESH, *n).is_some_and(|a| a.context == lane)
                        })
                }
                _ => false,
            };
            (counts && *at_ms <= r.at_ms).then_some(*at_ms)
        })
        .max();
    match (adopted, rebaser) {
        (Some(h), Some(a)) if h > a.started_ms => BroughtUpBy::Hand,
        (_, Some(a)) if a.state == AttemptState::Complete => BroughtUpBy::Rebaser,
        (_, Some(_)) => BroughtUpBy::Stopped,
        (_, None) => BroughtUpBy::Hand,
    }
}

/// How many commits conflicted in the bring-up `r` as its event says
/// it: 0 for git's, else the recorded conflict's count (0 when they
/// could not be listed), `None` when none is on record.
pub(crate) fn conflict_count(r: &Refreshed, by: wire_dispatch::BroughtUpBy) -> Option<u32> {
    if by == wire_dispatch::BroughtUpBy::Git {
        return Some(0);
    }
    r.conflict
        .as_ref()
        .map(|c| u32::try_from(c.commits.len()).unwrap_or(u32::MAX))
}

/// The bring-up of `lane` whose conflict resolution is still to be
/// reviewed: a chosen lane, not removed, whose last bring-up resolved a
/// conflict after the pipeline's last code review stage, pushed or not.
/// Shared by the resolution loop and the resume, so a resume authorises
/// a rerun only where the loop would launch one.
pub(crate) fn resolution_due<'l>(p: &Pipeline, lane: &'l LaneRecord) -> Option<&'l Refreshed> {
    let last_review = p
        .stages
        .iter()
        .rposition(|s| s.kind() == StageKind::Review)
        .unwrap_or_default();
    if !lane.chosen || lane.removed {
        return None;
    }
    let moved = lane.refreshed.as_ref()?;
    // A conflict brought up at or before the last code review is read
    // there, by round 1's rebase check.
    if moved
        .conflict
        .as_ref()
        .is_none_or(|c| c.stage <= last_review)
    {
        return None;
    }
    // A bring-up that pushed is reviewed too: a pushed resolution is on
    // the PR, and its checks passing says nothing of whether it is right.
    Some(moved)
}

/// The attempts a resume authorises to run again, as the answer to their
/// `rerun` question: each the latest in its context, cancelled by the
/// park `park` names (a reason that only adds what its checks did past
/// the limit still counts) and in `ended`, the attempts the log ends
/// after that park's `parking` event, since an earlier park may have
/// given the same reason; of an agent, code review or workflow stage;
/// and with no question about it withdrawn or answered `park` by that
/// park. An attempt that was waiting on a question when the park came
/// is asked about again instead, since a rerun would throw away what it
/// had come to, and so is one an earlier park cancelled. A resolution
/// review is rerun only where the resolution loop would still launch
/// one; a rebaser never is, since the next pass reads its lane again and
/// starts one if it is still needed.
pub(crate) fn reruns_on_resume(
    t: &Ticket,
    p: &Pipeline,
    park: &str,
    ended: &BTreeSet<(String, u32)>,
) -> Vec<Attempt> {
    let past_the_limit = format!("{park}; ");
    t.attempts
        .iter()
        .filter(|a| {
            let AttemptState::Cancelled { reason } = &a.state else {
                return false;
            };
            if reason != park && !reason.starts_with(&past_the_limit) {
                return false;
            }
            if !ended.contains(&(a.stage.clone(), a.n)) {
                return false;
            }
            if latest_attempt(t, &a.stage, &a.context).map(|l| l.n) != Some(a.n) {
                return false;
            }
            let key = Some((a.stage.clone(), a.n));
            let was_asked = t.decisions.iter().any(|d| {
                d.attempt == key
                    && match &d.state {
                        DecisionState::Cancelled => true,
                        DecisionState::Answered { answer, .. } => answer == "park",
                        DecisionState::Pending => false,
                    }
            });
            if was_asked || rerun_in_flight(t, a) || may_rerun(t, a) {
                return false;
            }
            if a.stage == RESOLUTION {
                return resolution_reruns(t, p, a);
            }
            p.stages
                .iter()
                .find(|s| s.name == a.stage)
                .is_some_and(|s| {
                    matches!(
                        s.kind(),
                        StageKind::Agent | StageKind::Review | StageKind::Workflow
                    )
                })
        })
        .cloned()
        .collect()
}

/// Whether the resolution loop would launch a rerun of `a`: its lane's
/// resolution is still due and `a` is that bring-up's latest review.
fn resolution_reruns(t: &Ticket, p: &Pipeline, a: &Attempt) -> bool {
    if !t.source.pull_requests.is_empty() || resolution_stage(p).is_none() {
        return false;
    }
    t.lanes
        .iter()
        .find(|l| l.name == a.context)
        .and_then(|lane| resolution_due(p, lane))
        .and_then(|moved| resolution_of(t, &a.context, moved))
        .is_some_and(|r| r.n == a.n)
}

/// The latest resolution review in `lane` that belongs to the bring-up
/// `moved`: started at or after it.
pub(crate) fn resolution_of<'t>(
    t: &'t Ticket,
    lane: &str,
    moved: &Refreshed,
) -> Option<&'t Attempt> {
    t.attempts
        .iter()
        .filter(|a| a.stage == RESOLUTION && a.context == lane && a.started_ms >= moved.at_ms)
        .max_by_key(|a| a.n)
}

/// Drops every lane's recorded conflict as a stage goes ahead on the
/// branches as they stand (a tree left alone): whatever the stage runs
/// reads and moves the branch, so the head the conflict kept is no
/// longer the last one reviewed, and a later rebase records a conflict
/// of its own. True when one was dropped.
fn drop_stale_conflicts(t: &mut Ticket) -> bool {
    let mut dropped = false;
    for lane in &mut t.lanes {
        if lane.conflict.take().is_some() {
            log::info!(
                "ticket {} lane {}: the stage goes ahead without a bring-up; its conflict is dropped",
                t.id,
                lane.name
            );
            dropped = true;
        }
    }
    dropped
}

/// The shape a resolution review runs under: the pipeline's last code
/// review stage with one reviewer (the policy's `resolution_reviewer`,
/// else that stage's first that is not the style reviewer), one pass
/// and the default sentinel, so the sentinel every reader falls back to
/// for a stage the pipeline does not name is the one the reviewer is
/// told. Its implementer, checks and `commits` are the stage's. `None`
/// when the pipeline has no code review stage.
fn resolution_stage(p: &Pipeline) -> Option<Stage> {
    let review = p
        .stages
        .iter()
        .rev()
        .find(|s| s.kind() == StageKind::Review)?;
    let mut shape = review.clone();
    RESOLUTION.clone_into(&mut shape.name);
    let reviewer = p.policy.resolution_reviewer.clone().or_else(|| {
        review
            .reviewers
            .iter()
            .find(|r| *r != crate::review::STYLE_REVIEWER)
            .or_else(|| review.reviewers.first())
            .cloned()
    })?;
    shape.reviewers = vec![reviewer];
    shape.cap = Some(1);
    shape.style_rounds = Some(1);
    shape.review_prompt = None;
    shape.no_feedback = None;
    Some(shape)
}

/// Whether an answer is marked acted by the action that carries it out
/// rather than up front: a `rerun` answer to a `rerun` decision, once
/// the replaced attempt is confirmed gone, since `may_rerun` launches on
/// that mark; a `reuse` or `fresh` answer to `branch`, by the cut that
/// uses it; and a held stage's `relaunch` and `rerun`, by the launch and
/// the confirmed stop, which may wait a pass.
fn marked_by_its_action(name: &str, answer: &str, held: bool) -> bool {
    matches!(
        (name, answer),
        ("rerun", "rerun") | ("branch", "reuse" | "fresh")
    ) || (held && matches!(answer, RELAUNCH | "rerun"))
}

/// Whether a launch request for the attempt is on the ledger with no
/// reply yet: recovery's to resolve before the attempt is judged.
fn launch_unreplied(t: &Ticket, key: &(String, u32)) -> bool {
    t.ledger.iter().any(|o| {
        o.reply.is_none()
            && matches!(o.intent.as_str(), "session" | "run")
            && o.attempt.as_ref() == Some(key)
    })
}

/// The answers on the attempt's decisions not yet acted on.
fn unacted_for<'t>(t: &'t Ticket, key: &'t (String, u32)) -> impl Iterator<Item = &'t str> {
    t.decisions
        .iter()
        .filter(move |d| d.attempt.as_ref() == Some(key))
        .filter_map(Decision::unacted_answer)
}

/// Whether a decision about `attempt` is a held stage's: the attempt is
/// an agent attempt of a stage `held()` in the ticket's pipeline.
fn held_attempt(t: &Ticket, p: &Pipeline, attempt: Option<&(String, u32)>) -> bool {
    attempt
        .and_then(|(s, n)| find_attempt(t, s, *n))
        .is_some_and(|a| {
            a.kind == AttemptKind::Agent && p.stages.iter().any(|s| s.name == a.stage && s.held())
        })
}

/// Cancel the attempt's pending decisions called `name` in memory; the
/// caller's next save writes it. True if there was one.
fn cancel_pending(t: &mut Ticket, a: &Attempt, name: &str) -> bool {
    let key = (a.stage.clone(), a.n);
    let mut cancelled = false;
    for d in t
        .decisions
        .iter_mut()
        .filter(|d| d.pending() && d.name == name && d.attempt.as_ref() == Some(&key))
    {
        d.state = DecisionState::Cancelled;
        cancelled = true;
    }
    cancelled
}

/// The decision `ask` makes on `t`, pending, with the next id on the
/// ticket: one scheme for the runner's questions and a resume's answers.
fn new_decision(t: &Ticket, ask: Ask<'_>, now_ms: u64) -> Decision {
    Decision {
        id: format!("d{}", t.decisions.len() + 1),
        stage: ask.stage.into(),
        name: ask.name.into(),
        kind: ask.kind,
        question: ask.question,
        options: ask.options.iter().map(|o| (*o).to_owned()).collect(),
        recommendation: ask.recommendation,
        attempt: ask.attempt,
        state: DecisionState::Pending,
        made_ms: now_ms,
        refusals: Vec::new(),
    }
}

/// The `rerun` question about a failed or cancelled attempt and its
/// options, as `ask_rerun` asks it and a resume answers it. `None` for
/// an attempt that is neither.
fn rerun_ask(t: &Ticket, a: &Attempt) -> Option<(String, &'static [&'static str])> {
    let (what, options): (String, &'static [&'static str]) = match &a.state {
        AttemptState::Failed { reason } => {
            // A failure at the checks was offered `check` too, and one
            // at the rewrite `keep`. A ticket written before the attempt
            // kept that has only the earlier question about it to say
            // so.
            let earlier = t
                .decisions
                .iter()
                .rev()
                .find(|d| d.name == "rerun" && d.attempt == Some((a.stage.clone(), a.n)));
            let offered = |o: &str| earlier.is_some_and(|d| d.options.iter().any(|x| x == o));
            let options: &'static [&'static str] = if a.failed_at_checks || offered("check") {
                &["rerun", "check", "park"]
            } else if a.failed_at_rewrite || offered("keep") {
                &["rerun", "keep", "park"]
            } else if failed_at_scope(a) {
                &["rerun", "accept", "park"]
            } else {
                &["rerun", "park"]
            };
            (format!("failed: {reason}"), options)
        }
        // A restart flags the attempts whose checks may be run again
        // under its new copy.
        AttemptState::Cancelled { reason } if a.failed_at_checks => (
            format!("was cancelled: {reason}"),
            &["rerun", "check", "park"],
        ),
        AttemptState::Cancelled { reason } => {
            (format!("was cancelled: {reason}"), &["rerun", "park"])
        }
        AttemptState::Starting | AttemptState::Running | AttemptState::Complete => return None,
    };
    let question = format!(
        "{} ({}) attempt {} {what}. Run it again?{}{}{}",
        a.stage,
        a.context,
        a.n,
        rerun_carries(t, &a.stage, a.n),
        rewrite_choices(a, options),
        crate::review::rerun_skips(t, &a.stage, a.n)
    );
    Some((question, options))
}

/// What a rerun question adds about a review attempt: a code review's
/// next attempt carries its points unless the note says "start over";
/// a plan review's reviews the copy `review_source` would pick (one the
/// owner revised, else one its planner revised in an answered round),
/// else the plan stage's output, and says first when this attempt's
/// own copy is not carried because a round was cut short. A resolution
/// review carries nothing.
fn rerun_carries(t: &Ticket, stage: &str, n: u32) -> String {
    const RESOLUTION_AGAIN: &str =
        " A rerun reviews the same resolution again with a fresh reviewer.";
    const CODE_CARRIES: &str = " The next attempt carries this one's settled and open points; a note saying \"start over\" reviews the whole branch again.";
    const PLAN_AGAIN: &str =
        " A rerun reviews the plan stage's output again; a note goes to its first round.";
    let a = find_attempt(t, stage, n);
    if stage == RESOLUTION {
        RESOLUTION_AGAIN.into()
    } else if a.is_some_and(|a| a.kind == AttemptKind::Review) {
        CODE_CARRIES.into()
    } else if let Some(a) = a.filter(|a| a.kind == AttemptKind::Workflow) {
        let files = crate::ticket::DiskFiles;
        let Some((subject, copy)) = a.artifacts.iter().next() else {
            return PLAN_AGAIN.into();
        };
        let cut = crate::ticket::cut_round(a, &files)
            .filter(|_| t.revised_copy(a, &files).is_none())
            .map(|round| {
                format!(
                    " Round {round} of this attempt was cut short (the planner wrote no response), so its copy ({}) is not carried.",
                    copy.display()
                )
            })
            .unwrap_or_default();
        let carried = match t.carried_review(stage, &a.context, subject, &files) {
            Some((found, r)) if r.owner.is_some() && found.n == a.n => format!(
                " A rerun reviews this attempt's copy, the revised copy from attempt {} by the owner ({}), not the plan stage's original; a note goes to its first round.",
                r.from,
                r.copy.display()
            ),
            Some((found, r)) if r.owner.is_some() => format!(
                " A rerun reviews the copy from attempt {}, revised by the owner in attempt {} ({}), not the plan stage's original; a note goes to its first round.",
                found.n,
                r.from,
                r.copy.display()
            ),
            Some((_, r)) => format!(
                " A rerun reviews the copy from attempt {}, revised by the failed review ({}), not the plan stage's original; a note goes to its first round.",
                r.from,
                r.copy.display()
            ),
            None => PLAN_AGAIN.into(),
        };
        format!("{cut}{carried}")
    } else {
        String::new()
    }
}

/// The key a sent-back note is kept under.
pub(crate) fn rework_key(stage: &str, ctx: &str) -> String {
    format!("{stage}/{ctx}")
}

/// What each answer to a failed rewrite does, when the question offers
/// `keep`; nothing otherwise.
fn rewrite_choices(a: &Attempt, options: &[&str]) -> String {
    if options.contains(&"accept") && failed_at_scope(a) {
        return " The commit stays on the branch. `accept` keeps it and runs the checks at its head; `rerun` reviews the branch as it is, so reset the commit by hand first to undo it, and a note on the rerun is the next fix pass's scope; `park` stops. Dispatch resets nothing.".into();
    }
    match &a.rewrite {
        Some(r) if options.contains(&"keep") => format!(
            " `rerun` reviews the branch again and rewrites it the same way; `keep` completes the stage at {} with the history as it is, once the tree is clean; `park` stops.",
            r.before
        ),
        _ => String::new(),
    }
}

/// The note an answered decision was given, if any.
fn answered_note(d: &Decision) -> Option<String> {
    match &d.state {
        DecisionState::Answered { note, .. } => note.clone(),
        _ => None,
    }
}

/// Whether the attempt failed at its last round's file check: a fix
/// commit outside the reviewed diff.
fn failed_at_scope(a: &Attempt) -> bool {
    a.rounds
        .last()
        .is_some_and(crate::ticket::ReviewRound::failed_at_scope)
}

/// The tree a context runs in: the lane's worktree, or the ticket's.
pub(crate) fn tree_of(t: &Ticket, p: &Pipeline, ctx: &str) -> Option<PathBuf> {
    t.lanes
        .iter()
        .find(|l| l.name == ctx)
        .map(|l| l.worktree.clone())
        .or_else(|| primary_tree(t, p))
}

/// The session of the context's last finished agent, whose transcript
/// an operator sent to the lane continues from.
fn lane_clone_of(t: &Ticket, ctx: &str) -> Option<String> {
    t.attempts
        .iter()
        .filter(|x| {
            x.context == ctx
                && x.kind == AttemptKind::Agent
                && x.state == AttemptState::Complete
                && x.session.is_some()
        })
        .max_by_key(|x| x.started_ms)
        .and_then(|x| x.session.clone())
}

/// The argv a command gate runs in a lane: the lane's own from
/// `per_lane`, else the gate's `argv`. `None` for any other gate.
pub(crate) fn lane_gate_argv<'g>(gate: &'g Gate, lane: Option<&str>) -> Option<&'g Vec<String>> {
    let Gate::Command { argv, per_lane, .. } = gate else {
        return None;
    };
    lane.and_then(|l| per_lane.as_ref().and_then(|m| m.get(l)))
        .or(argv.as_ref())
}

/// The command a gate runs in a lane, or `None` when it has none:
/// `lane_gate_argv` with an empty argv counted as missing. The gate runners
/// (`start_gate`, `start_checks`), the code-review reuse check and
/// `dispatch check` ask this, so they agree on which lanes have one.
pub(crate) fn lane_gate_command<'g>(gate: &'g Gate, lane: Option<&str>) -> Option<&'g Vec<String>> {
    lane_gate_argv(gate, lane).filter(|v| !v.is_empty())
}

/// The latest attempt of stage `stage` in context `ctx`.
pub(crate) fn latest_attempt<'t>(t: &'t Ticket, stage: &str, ctx: &str) -> Option<&'t Attempt> {
    t.attempts
        .iter()
        .filter(|a| a.stage == stage && a.context == ctx)
        .max_by_key(|a| a.n)
}

/// The attempt `(stage, n)` names.
pub(crate) fn find_attempt<'t>(t: &'t Ticket, stage: &str, n: u32) -> Option<&'t Attempt> {
    t.attempts.iter().find(|a| a.stage == stage && a.n == n)
}

/// The attempt `(stage, n)` names, to change.
pub(crate) fn find_attempt_mut<'t>(
    t: &'t mut Ticket,
    stage: &str,
    n: u32,
) -> Option<&'t mut Attempt> {
    t.attempts.iter_mut().find(|a| a.stage == stage && a.n == n)
}

/// The record behind an attempt known to exist: a copy the runner is
/// polling, or one it just made.
pub(crate) fn record_of<'t>(t: &'t mut Ticket, stage: &str, n: u32) -> &'t mut Attempt {
    find_attempt_mut(t, stage, n).expect("the attempt exists")
}

/// An agent attempt to start: who, with what prompt, writing which
/// artifacts, and from whose transcript.
struct AgentSpec {
    operator: String,
    prompt: String,
    /// What the operator's `args` are filled from, by [`arg_vars`].
    vars: Vars,
    artifacts: BTreeMap<String, PathBuf>,
    clone_of: Option<String>,
    pr: Option<PullRequestRecord>,
    /// The sent-back note in the prompt, by its `rework` key, taken off
    /// in the same write as the attempt.
    rework: Option<String>,
    /// `DISPATCH_INPUT_*` variables for a fresh session: the path of
    /// each input its prompt names.
    env: BTreeMap<String, String>,
    /// The Switchboard environment sets the session is granted: its
    /// operator's, then its stage's.
    env_sets: Vec<String>,
    /// The stage's evidence directory, already made.
    evidence: Option<Evidence>,
    /// Whether the owner works in the session (a held stage) or it runs
    /// without them; Switchboard's Recent sessions sets hide the latter.
    role: wire::DispatchRole,
}

/// One context's poll of a PR-reading stage.
#[derive(Clone, Copy)]
struct PrPoll<'a> {
    stage: &'a Stage,
    attempt: &'a Attempt,
    cwd: &'a Path,
    lane: Option<&'a str>,
}

/// Where a `pr-checks` or `pr-merged` gate looks: the provider, its
/// name for the repository, and the branch.
struct PrTarget {
    provider: String,
    repo: String,
    branch: String,
    /// Known from the ticket's source; read by number rather than by
    /// branch, since the lane's branch may be a pull ref's.
    number: Option<u64>,
}

impl PrTarget {
    fn record(&self, head: &str, now_ms: u64) -> PullRequestRecord {
        PullRequestRecord {
            provider: self.provider.clone(),
            repo: self.repo.clone(),
            number: 0,
            url: String::new(),
            head: head.to_owned(),
            checks: String::new(),
            checked_ms: now_ms,
            error_since_ms: None,
            merge_commit: None,
            checks_read: Vec::new(),
        }
    }
}

/// The lane's remote as a provider knows it, or why the stage cannot
/// run (a reason to park: the pipeline names something not built).
fn pr_target(
    t: &Ticket,
    p: &Pipeline,
    stage: &Stage,
    lane: Option<&str>,
    provider: Option<&str>,
    origin: Option<String>,
) -> Result<PrTarget, String> {
    let lane_record = lane
        .and_then(|l| t.lanes.iter().find(|x| x.name == l))
        .or_else(|| t.lanes.first())
        .ok_or_else(|| format!("stage {} needs a lane with a branch", stage.name))?;
    if let Some(pr) = t
        .source
        .pull_requests
        .iter()
        .find(|pr| pr.lane == lane_record.name)
    {
        return Ok(PrTarget {
            provider: pr.provider.clone(),
            repo: pr.repo.clone(),
            branch: pr.branch.clone(),
            number: Some(pr.number),
        });
    }
    let Some(remote) = p
        .lane(&lane_record.name)
        .and_then(|l| l.repo.clone())
        .or_else(|| p.project.repo.clone())
        .or(origin)
    else {
        return Err(format!(
            "stage {} reads a pull request, and the tree has no remote; use a human gate",
            stage.name
        ));
    };
    let provider = provider.map_or_else(|| guess_provider(&remote).to_owned(), str::to_owned);
    let repo = match provider.as_str() {
        "github" => github_repo(&remote),
        "bitbucket" => bitbucket_repo(&remote),
        other => {
            return Err(format!(
                "stage {} reads pull requests from {other}, which is not built",
                stage.name
            ));
        }
    };
    let Some(repo) = repo else {
        return Err(format!(
            "stage {}: {remote:?} is not a {provider} repository",
            stage.name
        ));
    };
    Ok(PrTarget {
        provider,
        repo,
        branch: lane_record.branch.clone(),
        number: None,
    })
}

/// A pull request's lane as the cut checked it out, kept as what the
/// fetch found. A push between the take and the cut puts the lane past
/// the head taken; that is recorded as a move before the first stage,
/// so the ticket's head is where the lane is, not where it was taken.
/// With `descends` false (the branch was rewritten) only `seen` is kept.
fn cut_at(t: &mut Ticket, pr: &PullRequestSource, at: &str, descends: bool, now_ms: u64) {
    let stage = crate::events::stage_names(t)
        .get(t.stage)
        .cloned()
        .unwrap_or_default();
    let Some(source) = t
        .source
        .pull_requests
        .iter_mut()
        .find(|s| s.lane == pr.lane && s.number == pr.number)
    else {
        return;
    };
    source.seen = Some(HeadReading {
        head: at.to_owned(),
        at_ms: now_ms,
    });
    if descends && source.ticket_head() != at {
        source.moves.push(HeadMove {
            stage,
            from: source.ticket_head().to_owned(),
            to: at.to_owned(),
            at_ms: now_ms,
        });
    }
}

/// A provider's reading of a pull request, kept on the source it was
/// taken from as what the provider reports, but only while it calls the
/// pull request open: a merged or closed one is on the attempt already,
/// and on Bitbucket a force push can close it with no new head.
fn note_reported(t: &mut Ticket, lane: &str, pr: &crate::github::PullRequest, now_ms: u64) {
    if pr.state != "open" {
        return;
    }
    if let Some(source) = t
        .source
        .pull_requests
        .iter_mut()
        .find(|s| s.lane == lane && s.number == pr.number)
    {
        source.reported = Some(HeadReading {
            head: pr.head.clone(),
            at_ms: now_ms,
        });
    }
}

/// The remote a pull request is fetched from when it is not the
/// lane's own: its name and URL from the pipeline's `remotes`.
fn extra_remote(
    p: &Pipeline,
    lane: Option<&Lane>,
    pr: &PullRequestSource,
) -> Option<(String, String)> {
    let default = lane
        .filter(|l| l.repo.is_some())
        .map_or(p.project.remote.as_str(), |l| p.lane_remote(l));
    if pr.remote.is_empty() || pr.remote == default {
        return None;
    }
    p.remote_url(lane, &pr.remote)
        .map(|url| (pr.remote.clone(), url))
}

/// The control socket failed before or while a request was answered:
/// Switchboard is down or was restarted. Nothing about the ticket is
/// wrong, so a pass that meets this ends and the next one tries again.
#[derive(Debug)]
pub struct SocketDown(pub String);

impl From<std::io::Error> for SocketDown {
    fn from(e: std::io::Error) -> Self {
        // The kind tells a timeout (`WouldBlock`) from a reply that did
        // not parse (`InvalidData`) in the log line.
        Self(format!("{:?}: {e}", e.kind()))
    }
}

/// A ticket's pass that ended in an error, logged: the socket down is
/// one warning, since the next pass asks again; anything else is an
/// error. `{e:#}` prints the whole chain, not only the outer context.
fn log_step_error(ticket: &str, e: &anyhow::Error) {
    if e.is::<SocketDown>() {
        log::warn!("ticket {ticket}: {e:#}; asking again next pass");
    } else {
        log::error!("ticket {ticket}: {e:#}");
    }
}

impl std::fmt::Display for SocketDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SocketDown {}

/// What a provider says stops a PR, and what the policy does about it.
enum Remedy {
    /// The branch conflicts with its base: the `rebaser`.
    Rebase,
    /// These checks are red: the `fixer`. With them, the `rerun_cure`
    /// for the failed checks beside them that it does not take.
    Fix(Vec<String>, Option<String>),
}

impl Remedy {
    fn operator(&self, p: &Pipeline) -> Option<String> {
        match self {
            Self::Rebase => p.policy.rebaser.clone(),
            Self::Fix(..) => p.policy.fixer.clone(),
        }
    }

    fn cap(&self, p: &Pipeline) -> (&'static str, u32) {
        match self {
            Self::Rebase => ("max_rebases", p.policy.max_rebases),
            Self::Fix(..) => ("max_fixes", p.policy.max_fixes),
        }
    }

    /// What the record's `checks` says for an attempt of this kind.
    fn tag(&self) -> String {
        match self {
            Self::Rebase => "conflicting".to_owned(),
            Self::Fix(names, _) => format!("failed: {}", names.join(", ")),
        }
    }

    /// Whether an earlier attempt's record is of this kind.
    fn owns(&self, record: &PullRequestRecord) -> bool {
        match self {
            Self::Rebase => record.checks == "conflicting",
            Self::Fix(..) => record.checks.starts_with("failed:"),
        }
    }

    fn problem(&self) -> String {
        match self {
            Self::Rebase => "conflicts with its base".to_owned(),
            Self::Fix(names, cure) => {
                let mut problem = format!("checks failed: {}", names.join(", "));
                if let Some(cure) = cure {
                    let _ = write!(problem, "; {cure}");
                }
                problem
            }
        }
    }

    /// The hand cure. Beside a rerun cure "it" would read as the job
    /// just named, so the failed checks are named instead.
    fn by_hand(&self) -> String {
        match self {
            Self::Rebase => "rebase it onto its base by hand".to_owned(),
            Self::Fix(names, Some(_)) => format!("fix {} by hand", names.join(", ")),
            Self::Fix(_, None) => "fix it by hand".to_owned(),
        }
    }
}

/// The role of the remedy an attempt with this record was launched as,
/// read from the `checks` that `Remedy::tag` wrote; none for any other.
/// The log names the role, not the policy's operator, whose name could
/// be anything.
fn remedy_role(record: &PullRequestRecord) -> Option<&'static str> {
    if record.checks == "conflicting" {
        Some("rebaser")
    } else if record.checks.starts_with("failed:") {
        Some("fixer")
    } else {
        None
    }
}

/// An agent stage's completion line: a remedy's names its role and,
/// when it was read, the head it left, so it is never mistaken for the
/// stage's own completion.
fn completion_line(
    id: &str,
    stage: &str,
    ctx: &str,
    role: Option<&str>,
    head: Option<&str>,
) -> String {
    match (role, head) {
        (None, _) => format!("ticket {id} {stage}/{ctx} complete"),
        (Some(role), Some(head)) => format!("ticket {id} {stage}/{ctx} {role} complete at {head}"),
        (Some(role), None) => format!("ticket {id} {stage}/{ctx} {role} complete"),
    }
}

/// Why a stopped PR is a question rather than a run: no operator in
/// the policy for it, the last run changed nothing, or the cap is spent.
fn remedy_reason(
    t: &Ticket,
    p: &Pipeline,
    a: &Attempt,
    pr: &crate::github::PullRequest,
    remedy: &Remedy,
) -> Option<String> {
    // Only an agent that ran counts: one that could not start spends
    // nothing and proves nothing about the head.
    let earlier: Vec<&Attempt> = t
        .attempts
        .iter()
        .filter(|x| {
            x.stage == a.stage
                && x.context == a.context
                && x.kind == AttemptKind::Agent
                && x.session.is_some()
                && x.pr.as_ref().is_some_and(|r| remedy.owns(r))
        })
        .collect();
    let count = u32::try_from(earlier.len()).unwrap_or(u32::MAX);
    let last_head = earlier
        .iter()
        .filter(|x| x.state == AttemptState::Complete)
        .max_by_key(|x| x.n)
        .and_then(|x| x.pr.as_ref())
        .map(|r| r.head.clone());
    let (cap_name, cap) = remedy.cap(p);
    let by_hand = remedy.by_hand();
    if remedy.operator(p).is_none() {
        Some(format!("{by_hand}, then answer recheck"))
    } else if last_head
        .as_deref()
        .is_some_and(|h| same_commit(h, &pr.head))
    {
        Some(format!(
            "the {} ran and the PR is still at the same head; {by_hand}, then answer recheck",
            remedy.operator(p).unwrap_or_default()
        ))
    } else if count >= cap {
        Some(format!(
            "the policy's {cap_name} of {cap} is spent ({count} done); {by_hand}, then answer recheck"
        ))
    } else {
        None
    }
}

/// Whether a lane record is a lane with a repository of its own, whose
/// tree is its own worktree to move between its branch and a detached
/// head.
pub(crate) fn is_repo_lane(p: &Pipeline, l: &LaneRecord) -> bool {
    !l.removed && p.lane(&l.name).is_some_and(|d| d.repo.is_some())
}

/// A `lanes` answer's names, comma-separated.
fn lane_names(answer: &str) -> Vec<String> {
    answer
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Why a check failed, from its exit code. 127 is the shell saying a
/// command was not found: the lane's `setup` did not install it and
/// nothing on the runner's `PATH` stands in, so running the same checks
/// again cannot help and the question says so.
pub(crate) fn checks_reason(code: i32, log: &Path) -> String {
    let base = format!("checks exited {code}; output at {}", log.display());
    if code == 127 {
        format!(
            "{base}. Exit 127 means a command was not found: the lane's setup did not install it and the runner's PATH has no copy; fix the pipeline's setup or gate, then run `dispatch restart <ticket>` and answer `check`; checking again without a restart runs the old copy"
        )
    } else {
        base
    }
}

/// The provider a remote URL points at, by its host.
pub(crate) fn guess_provider(remote: &str) -> &'static str {
    if github_repo(remote).is_some() {
        "github"
    } else if bitbucket_repo(remote).is_some() {
        "bitbucket"
    } else {
        "unknown"
    }
}

/// The provider a remote URL is on and its repository there; `None` for
/// a remote whose pull requests Dispatch cannot read.
pub(crate) fn provider_repo(url: &str) -> Option<(&'static str, String)> {
    github_repo(url)
        .map(|repo| ("github", repo))
        .or_else(|| bitbucket_repo(url).map(|repo| ("bitbucket", repo)))
}

/// Whether `t` has a tree or a lane still to cut.
fn trees_uncut(t: &Ticket, p: &Pipeline) -> bool {
    p.cuts_worktrees() && (t.tree.is_none() || t.lanes.len() < lanes_wanted(t, p))
}

/// How many lanes a ticket cuts: every lane of the pipeline, or for a
/// ticket from pull requests only the lanes they are in.
fn lanes_wanted(t: &Ticket, p: &Pipeline) -> usize {
    if t.source.is_pull_request() {
        p.lanes
            .iter()
            .filter(|l| t.source.pull_requests.iter().any(|pr| pr.lane == l.name))
            .count()
    } else {
        p.lanes.len()
    }
}

/// Whether a stage reads the lane's pull request: its gate is the
/// `pr-checks` watch.
fn reads_pr(stage: &Stage) -> bool {
    matches!(&stage.gate, Some(Gate::External { check, .. }) if check == "pr-checks")
}

/// ` in a.rs, b.rs` for the files a conflict is in, or nothing when
/// they are not known.
fn in_files(files: &[String]) -> String {
    if files.is_empty() {
        String::new()
    } else {
        format!(" in {}", files.join(", "))
    }
}

/// How a rebase onto `onto` is spelled for a lane on a recorded base:
/// `git rebase --onto <onto> <base_sha>`, so the old base's commits are
/// left behind; empty for any other lane, which rebases plainly.
fn rebase_clause(t: &Ticket, p: &Pipeline, lane: Option<&str>, onto: &str) -> String {
    let Some(l) = lane.and_then(|l| t.lanes.iter().find(|x| x.name == l)) else {
        return String::new();
    };
    match (
        p.lane(&l.name).and_then(|d| crate::base::recorded(t, d)),
        &l.base_sha,
    ) {
        (Some(b), Some(sha)) if b.follows() => format!(
            " with git rebase --onto {onto} {sha}, which replays only the ticket's own commits"
        ),
        _ => String::new(),
    }
}

/// A `recheck` answer to the `base` question: the base is read again
/// by the next refresh or merge watch poll, and the pull request by the
/// next poll of the attempt it was asked about.
fn base_recheck(t: &mut Ticket, attempt: Option<&(String, u32)>) {
    for b in t.bases.values_mut() {
        b.offer = None;
    }
    t.refreshed_stage = None;
    recheck_pr(t, attempt);
}

/// The key the pending `base` question's `move` and `keep` are about:
/// `ask_base` leaves an offer on that one alone.
fn offered_key(t: &Ticket) -> Option<String> {
    t.bases
        .iter()
        .find(|(_, b)| b.offer.is_some())
        .map(|(k, _)| k.clone())
}

/// A `move` answer to the `base` question: the offered base moves
/// there, leaving the lane's base commit behind at the next bring-up,
/// which the cleared refresh mark runs.
fn base_move(t: &mut Ticket, p: &Pipeline) {
    t.refreshed_stage = None;
    let Some(key) = offered_key(t) else {
        return;
    };
    let leaving = t
        .lanes
        .iter()
        .filter(|l| !l.removed)
        .filter(|l| {
            p.lane(&l.name)
                .is_some_and(|d| crate::base::key_of(d) == key)
        })
        .find_map(|l| l.base_sha.clone());
    if let Some(b) = t.bases.get_mut(&key)
        && let Some(to) = b.offer.clone()
    {
        log::info!(
            "ticket {} {key}: the base moves from {} to {to}",
            t.id,
            b.label()
        );
        move_base(b, &to, leaving);
    }
}

/// A recorded base's agreed move is done once the lane's base commit
/// has moved off the one it agreed to leave: `leaving` is cleared. True
/// when it was.
fn left_base(t: &mut Ticket, lane: &Lane) -> bool {
    let sha = t
        .lanes
        .iter()
        .find(|l| l.name == lane.name)
        .and_then(|l| l.base_sha.clone());
    let Some(base) = t.bases.get_mut(crate::base::key_of(lane)) else {
        return false;
    };
    if base.leaving.is_some() && base.leaving != sha {
        base.leaving = None;
        return true;
    }
    false
}

/// A bring-up of a lane of the tree on a recorded `root` base, given to
/// every lane of the tree: they share its branch, and a lane left on the
/// old base would be asked about a move already agreed.
fn spread_bring_up(t: &mut Ticket, p: &Pipeline, lane: &Lane, up: &Refreshed, onto_sha: &str) {
    if lane.repo.is_some() {
        return;
    }
    for l in &mut t.lanes {
        if !l.removed && p.lane(&l.name).is_some_and(|x| x.repo.is_none()) {
            l.base_sha = Some(onto_sha.to_owned());
            l.refreshed = Some(up.clone());
        }
    }
}

/// A recorded base moved to `to` (a `move` answer, or a provider's
/// retarget), leaving the lane's base commit `leaving` behind at the next
/// bring-up. A base that changes branch is a plain branch from then on.
fn move_base(base: &mut TicketBase, to: &str, leaving: Option<String>) {
    if base.name != to {
        base.kind = BaseKind::Branch;
        base.pr = None;
        base.kept = None;
        to.clone_into(&mut base.name);
    }
    base.leaving = leaving;
    base.offer = None;
}

/// Whether the stage-start refresh brings lanes up at stage `k`. A
/// gate-only stage that reads no pull request launches nothing; a
/// stage past the first stage of its `needs` run, or one that serves
/// lanes, looks at what was inspected and deployed earlier in the run,
/// and moving the branch under it would not.
fn refresh_runs_at(p: &Pipeline, k: usize) -> bool {
    let Some(stage) = p.stages.get(k) else {
        return false;
    };
    (stage.kind() != StageKind::GateOnly || reads_pr(stage))
        && p.needs_range(k).is_none_or(|(first, _)| first >= k)
        && stage.services.is_empty()
}

/// The nearest stage before `stage` that reads a pull request's checks.
pub(crate) fn checks_before(p: &Pipeline, stage: usize) -> Option<usize> {
    p.stages.iter().take(stage).rposition(reads_pr)
}

/// The pipeline's first stage that reads a pull request (the
/// `pr-checks` or `pr-merged` watch), with the provider it names.
fn pr_stage(p: &Pipeline) -> Option<(&Stage, Option<&str>)> {
    p.stages.iter().find_map(|s| match &s.gate {
        Some(Gate::External {
            check, provider, ..
        }) if check == "pr-checks" || check == "pr-merged" => Some((s, provider.as_deref())),
        _ => None,
    })
}

/// Whether two hashes name one commit; a provider may report a short
/// one.
fn same_commit(a: &str, b: &str) -> bool {
    let n = a.len().min(b.len());
    n >= 7 && a[..n].eq_ignore_ascii_case(&b[..n])
}

/// When the tree's head last moved, as far as the records say: the gate
/// attempt's start (the stage before it pushed), the end of any attempt
/// in its context (a refresh rebaser, a remedy fixer or rebaser), or a
/// `recheck` answered about it (the user pushed, then said so).
fn head_moved_ms(t: &Ticket, a: &Attempt) -> u64 {
    let key = (a.stage.clone(), a.n);
    let ended = t
        .attempts
        .iter()
        .filter(|x| x.context == a.context)
        .filter_map(|x| x.ended_ms);
    let rechecked = t
        .decisions
        .iter()
        .filter(|d| d.attempt.as_ref() == Some(&key))
        .filter_map(|d| match &d.state {
            DecisionState::Answered { answer, at_ms, .. } if answer == "recheck" => Some(*at_ms),
            _ => None,
        });
    ended.chain(rechecked).fold(a.started_ms, u64::max)
}

/// Whether the tree's head moved too recently for a provider to have
/// registered checks on it: within `PR_YOUNG_HEAD_MS` of the later of
/// its last recorded move and Dispatch's own push of it, since a refresh
/// can push into an attempt that is already open.
fn head_young(t: &Ticket, a: &Attempt, pushed_ms: Option<u64>, now_ms: u64) -> bool {
    let moved = head_moved_ms(t, a).max(pushed_ms.unwrap_or(0));
    now_ms < moved.saturating_add(PR_YOUNG_HEAD_MS)
}

/// When Dispatch's own push left the tree's head on the lane's branch:
/// the lane's `pushed` time, when its head is the tree's. None for the
/// tree context, a lane never pushed, or a tree that moved since.
fn pushed_at(t: &Ticket, lane: Option<&str>, head: &str) -> Option<u64> {
    let pushed = t
        .lanes
        .iter()
        .find(|l| Some(l.name.as_str()) == lane)?
        .pushed
        .as_ref()?;
    same_commit(&pushed.head, head).then_some(pushed.at_ms)
}

/// What the records say about the tree's head on the remote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pushed {
    /// Dispatch did not push it, as far as the records say.
    No,
    /// Dispatch pushed it under `PR_PUSH_LAG_MS` ago.
    Lagging,
    /// Dispatch pushed it longer ago than that: the provider still lags,
    /// or the branch moved since.
    Overdue,
}

/// The head the lane's records last saw on its branch, the lease for a
/// push: the newest attempt in the lane's context, refreshes aside,
/// that recorded one (the full hash from local git over the
/// provider's), or the head a refresh pushed after that attempt ended.
/// Before a stage reads the PR this is usually an agent's local head,
/// not a reading of the PR. Never the remote-tracking ref: a fetch
/// moves that with anyone's push, and a lease on it would overwrite
/// exactly the commit the lease is there to keep.
fn pr_head_seen(t: &Ticket, lane: &LaneRecord) -> Option<String> {
    let recorded = t
        .attempts
        .iter()
        .rev()
        .filter(|a| a.context == lane.name && a.stage != REFRESH)
        .find_map(|a| {
            let head = a.head.clone().or_else(|| {
                let reported = a.pr.as_ref()?.head.clone();
                // A provider may report a short head (Bitbucket does);
                // a lease needs the full one, which an attempt's own
                // reading of the tree has when it is the same commit.
                let full = t
                    .attempts
                    .iter()
                    .filter(|x| x.context == lane.name && x.stage != REFRESH)
                    .filter_map(|x| x.head.as_ref())
                    .find(|h| h.len() > reported.len() && same_commit(h, &reported))
                    .cloned();
                Some(full.unwrap_or(reported))
            });
            head.map(|h| (h, a.ended_ms.unwrap_or(a.started_ms)))
        });
    match (recorded, &lane.pushed) {
        (Some((head, at_ms)), Some(pushed)) if at_ms > pushed.at_ms => Some(head),
        (_, Some(pushed)) => Some(pushed.head.clone()),
        (recorded, None) => recorded.map(|(head, _)| head),
    }
}

/// The attempt's record of what it read, when its head is `head`; a
/// new head starts with nothing.
fn carried_reads(a: &Attempt, head: &str) -> Vec<CheckRead> {
    a.pr.as_ref()
        .filter(|pr| same_commit(&pr.head, head))
        .map(|pr| pr.checks_read.clone())
        .unwrap_or_default()
}

/// A reading at `ready` with the checks seen earlier at `head` held
/// (`hold_missing`), as a verdict and the list to record; with no
/// reading (a PR not open, or no checks expected), the list carried.
fn held_reading(
    t: &Ticket,
    a: &Attempt,
    target: &PrTarget,
    head: &str,
    reading: Option<CheckReading>,
) -> (Option<Checks>, Vec<CheckRead>) {
    match reading {
        Some(reading) => {
            let seen = seen_at(t, &a.context, &target.provider, &target.repo, head);
            let CheckReading { checks, read } = hold_missing(&seen, reading);
            (Some(checks), read)
        }
        None => (None, carried_reads(a, head)),
    }
}

/// Every check (not a workflow run) this context's gate-only attempts
/// read at `head` on the same provider and repository: the names that
/// hold a pass while one is absent. An attempt cancelled other than by a
/// trip back does not count, nor does one started before the last
/// `dispatch restart`, so a restart is the one thing that forgets a
/// name. The PR number is not matched: a failed lookup records none.
/// Nothing is held on Bitbucket, where posting a status again may rename
/// it (a pipeline's name carries its build number), so an old name never
/// comes back.
fn seen_at(t: &Ticket, ctx: &str, provider: &str, repo: &str, head: &str) -> Vec<CheckRead> {
    if provider == "bitbucket" {
        return Vec::new();
    }
    let since = t.restarts.last().map(|r| r.at_ms);
    let mut seen: Vec<CheckRead> = Vec::new();
    for x in t
        .attempts
        .iter()
        .filter(|x| x.context == ctx && x.kind == AttemptKind::GateOnly)
    {
        if since.is_some_and(|at| x.started_ms < at) {
            continue;
        }
        if let AttemptState::Cancelled { reason } = &x.state
            && !reason.starts_with(SENT_BACK_FROM)
        {
            continue;
        }
        let Some(pr) = &x.pr else {
            continue;
        };
        if pr.provider != provider || pr.repo != repo || !same_commit(&pr.head, head) {
            continue;
        }
        for c in pr.checks_read.iter().filter(|c| !c.run) {
            if !seen.iter().any(|s| s.same_check(c)) {
                seen.push(c.clone());
            }
        }
    }
    seen
}

/// A reading with each check in `seen` that it lacks written back as
/// `missing`. Any such check holds a pass: a job being rerun is in no
/// reading for a moment, and everything else may read green then. A
/// red check stays red; a failure made only of workflow runs waits too,
/// since the rerun's run may still read as the old one.
fn hold_missing(seen: &[CheckRead], reading: CheckReading) -> CheckReading {
    let CheckReading {
        mut checks,
        mut read,
    } = reading;
    let missing: Vec<CheckRead> = seen
        .iter()
        .filter(|s| !read.iter().any(|r| r.same_check(s)))
        .map(|s| CheckRead {
            conclusion: "missing".into(),
            ..s.clone()
        })
        .collect();
    if missing.is_empty() {
        return CheckReading { checks, read };
    }
    let runs_only = match &checks {
        Checks::Failed(names) => names.iter().all(|n| run_only(&read, n)),
        _ => false,
    };
    if matches!(checks, Checks::Passed | Checks::None) || runs_only {
        checks = Checks::Pending;
    }
    read.extend(missing);
    CheckReading { checks, read }
}

/// Whether a failed name is a workflow run's alone, with no check of
/// that name in the reading.
fn run_only(read: &[CheckRead], name: &str) -> bool {
    read.iter().any(|r| r.run && r.name == name) && !read.iter().any(|r| !r.run && r.name == name)
}

/// Whether a check's conclusion is a failure of what it ran, not one
/// the provider stopped it with (`cancelled`, `timed_out`), which a
/// rerun there cures. Bitbucket's `stopped` is red all the same: its
/// verdict calls it a failure, and its fixer takes every failure.
fn red(conclusion: &str) -> bool {
    matches!(
        conclusion,
        "failure" | "error" | "action_required" | "startup_failure" | "failed" | "stopped"
    )
}

/// The failed names a fixer can act on: those with a red check other
/// than a cancelled or timed-out one (one such namesake is enough), or
/// with nothing read at all, as a provider that names nothing reports.
fn fixable(read: &[CheckRead], names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|n| {
            !read.iter().any(|r| r.name == **n)
                || read
                    .iter()
                    .any(|r| !r.run && r.name == **n && red(&r.conclusion))
        })
        .cloned()
        .collect()
}

/// The failed names the provider stopped (a check, or a run with no
/// check of its name, that was cancelled or timed out) with their cure,
/// a rerun there; `None` when it stopped none.
fn rerun_cure(names: &[String], read: &[CheckRead]) -> Option<String> {
    let of = |stop: &str| -> Vec<&str> {
        names
            .iter()
            .filter(|n| {
                read.iter()
                    .any(|r| r.name == **n && r.conclusion == stop && (!r.run || run_only(read, n)))
            })
            .map(String::as_str)
            .collect()
    };
    let cancelled = of("cancelled");
    let timed_out = of("timed_out");
    let mut clauses = Vec::new();
    if !cancelled.is_empty() {
        let verb = if cancelled.len() == 1 { "was" } else { "were" };
        clauses.push(format!("{} {verb} cancelled", cancelled.join(", ")));
    }
    if !timed_out.is_empty() {
        clauses.push(format!("{} timed out", timed_out.join(", ")));
    }
    let (jobs, them) = match cancelled.len() + timed_out.len() {
        0 => return None,
        1 => ("job", "it"),
        _ => ("jobs", "them"),
    };
    Some(format!(
        "{}, and a rerun of the {jobs} on the provider is the usual cure: rerun {them} there",
        clauses.join(" and ")
    ))
}

/// The question for red checks no fixer takes, naming the `rerun_cure`
/// and, apart from it, what a rerun will not clear.
fn failed_question(number: u64, names: &[String], read: &[CheckRead]) -> String {
    let mut q = format!("PR #{number} checks failed: {}", names.join(", "));
    let fix = fixable(read, names);
    match rerun_cure(names, read) {
        Some(cure) => {
            let _ = write!(q, "; {cure}");
            if !fix.is_empty() {
                let _ = write!(q, "; and fix {} by hand", fix.join(", "));
            }
        }
        None if fix.is_empty() => {
            q.push_str("; no check of it failed, so read the workflow run on the provider");
        }
        None => q.push_str("; fix it by hand"),
    }
    q.push_str(", then answer recheck");
    q
}

/// What the merge watch does about the checks before it asks the merge
/// question.
#[derive(Debug, PartialEq, Eq)]
enum MergeChecks {
    /// Nothing to read: no `pr-checks` stage before it, one that expects
    /// no checks, or no reading of the PR.
    Skip,
    /// The PR moved off the head the checks passed at: the clause that
    /// says so, in place of "merge it there".
    Moved(String),
    /// Read them at the head they passed at.
    Read,
}

/// Whether the merge watch's attempt `a` reads the checks of the
/// `pr-checks` stage before it, or says the PR moved off the head that
/// stage's latest completed attempt in the context passed at.
fn merge_checks(t: &Ticket, p: &Pipeline, a: &Attempt) -> MergeChecks {
    let Some(stage) = checks_before(p, t.stage).map(|k| &p.stages[k]) else {
        return MergeChecks::Skip;
    };
    if matches!(&stage.gate, Some(Gate::External { checks, .. }) if checks.as_deref() == Some("none"))
    {
        return MergeChecks::Skip;
    }
    let Some(pr) = &a.pr else {
        return MergeChecks::Skip;
    };
    let passed = t
        .attempts
        .iter()
        .filter(|x| {
            x.stage == stage.name
                && x.context == a.context
                && x.kind == AttemptKind::GateOnly
                && x.state == AttemptState::Complete
        })
        .max_by_key(|x| x.n)
        .and_then(|x| x.head.clone());
    match passed {
        Some(at) if !same_commit(&at, &pr.head) => MergeChecks::Moved(format!(
            "{} passed at {} and the PR is now at {}; bring the tree up to it, then answer recheck.",
            stage.name,
            short_head(&at),
            short_head(&pr.head)
        )),
        _ => MergeChecks::Read,
    }
}

/// What a reading of the PR means: its summary for the record, and
/// pass (`Ok(true)`), wait (`Ok(false)`) or a question. `young` is a
/// head that moved too recently for its checks to exist yet; `pushed`
/// says whether a provider reporting another head may just lag
/// Dispatch's own push.
fn judge_pr(
    pr: &crate::github::PullRequest,
    checks: Option<&Checks>,
    head: &str,
    none_expected: bool,
    young: bool,
    pushed: Pushed,
) -> (String, Result<bool, String>) {
    let summary = match (pr.state.as_str(), checks) {
        ("merged", _) => "merged".to_owned(),
        ("closed", _) => "closed".to_owned(),
        (_, None | Some(Checks::None)) => "none".to_owned(),
        (_, Some(Checks::Pending)) => "pending".to_owned(),
        // A job still to be created on a young head is not in any
        // reading yet, and a supervisor merges on `passed`.
        (_, Some(Checks::Passed)) if young => "pending".to_owned(),
        (_, Some(Checks::Passed)) => "passed".to_owned(),
        (_, Some(Checks::Failed(names))) => format!("failed: {}", names.join(", ")),
    };
    let short = |h: &str| h.chars().take(8).collect::<String>();
    let verdict = match summary.as_str() {
        "merged" => Ok(true),
        "closed" => Err(format!("PR #{} is closed without being merged", pr.number)),
        _ if !same_commit(&pr.head, head) => match pushed {
            Pushed::Lagging => Ok(false),
            Pushed::Overdue => Err(format!(
                "Dispatch pushed {} to the branch but PR #{} reports {}: the provider has not caught up, or the branch moved since; compare the remote with the tree, then answer recheck",
                short(head),
                pr.number,
                short(&pr.head)
            )),
            Pushed::No => Err(format!(
                "PR #{} is at {} but the tree is at {}; push the branch, then answer recheck",
                pr.number,
                short(&pr.head),
                short(head)
            )),
        },
        "none" if none_expected => Ok(true),
        "none" if young => Ok(false),
        "none" => Err(format!(
            "PR #{} has no checks configured; add a workflow, or set checks = \"none\" on the stage",
            pr.number
        )),
        "pending" => Ok(false),
        "passed" => Ok(true),
        failed => Err(format!("PR #{} checks {failed}", pr.number)),
    };
    (summary, verdict)
}

/// One variable for each input `text` names that `vars` resolves, set
/// to its path: `{inputs.<name>}` sets `DISPATCH_INPUT_<NAME>` and
/// `{inputs.<stage>.<name>}` sets `DISPATCH_INPUT_<STAGE>_<NAME>`, since
/// the two forms can mean different files. Validation keeps the keys
/// one-to-one, so no two fields share one.
fn input_env(vars: &Vars, text: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (stage, name) in crate::template::input_names(text) {
        let (field, key) = match &stage {
            Some(s) => (
                format!("inputs.{s}.{name}"),
                format!("DISPATCH_INPUT_{}_{}", env_key(s), env_key(&name)),
            ),
            None => (
                format!("inputs.{name}"),
                format!("DISPATCH_INPUT_{}", env_key(&name)),
            ),
        };
        if let Some(path) = vars.0.get(&field) {
            env.insert(key, path.clone());
        }
    }
    env
}

/// The resources a live secret was made under: what each stage with a
/// completed attempt still holding a secret file needs.
fn secret_holds(t: &Ticket, p: &Pipeline) -> Vec<String> {
    t.attempts
        .iter()
        .filter(|a| {
            a.state == AttemptState::Complete
                && a.secret.iter().any(|n| !a.forgotten.contains_key(n))
        })
        .filter_map(|a| p.stages.iter().find(|s| s.name == a.stage))
        .flat_map(|s| s.needs.iter().filter(|n| p.resource(n).is_some()).cloned())
        .collect()
}

/// A stage's prompt for an agent of `operator` writing `artifacts` and
/// `evidence`, rendered with the guidance before it, and the environment
/// its inputs give the session. `Err` when either names a decision this
/// runner did not set.
fn stage_prompt(
    t: &Ticket,
    p: &Pipeline,
    stage: &Stage,
    operator: &str,
    lane: Option<&str>,
    artifacts: &BTreeMap<String, PathBuf>,
    evidence: Option<&Evidence>,
) -> Result<(String, BTreeMap<String, String>)> {
    let vars = arg_vars(t, p, &stage.name, lane, artifacts, evidence);
    let guidance = &p.operators[operator].guidance;
    let template = stage.prompt.as_deref().unwrap_or_default();
    let mut env = input_env(&vars, &format!("{guidance}\n{template}"));
    // Kept on the session record, so a resumed session still has it.
    if let Some(ev) = evidence {
        env.insert(
            format!("DISPATCH_WRITES_{}", env_key(&ev.name)),
            ev.dir.display().to_string(),
        );
    }
    let prompt = owner_notes_prelude(t, p, stage, lane)
        + &guidance_prelude(guidance, &vars)?
        + &vars.render_checked(template)?;
    Ok((prompt, env))
}

/// The fields an attempt of stage `stage` fills, in its prompt and in its
/// operator's `args`: the ticket's, then the attempt's own files.
/// `stage` is the attempt's, which for the refresh rebaser is no stage of
/// the pipeline.
pub(crate) fn arg_vars(
    t: &Ticket,
    p: &Pipeline,
    stage: &str,
    lane: Option<&str>,
    artifacts: &BTreeMap<String, PathBuf>,
    evidence: Option<&Evidence>,
) -> Vars {
    let mut vars = vars_for(t, p, lane);
    vars.set("stage", stage);
    for (name, path) in artifacts {
        vars.set(name.clone(), path.display().to_string());
    }
    if let Some(ev) = evidence {
        vars.set(ev.name.clone(), ev.dir.display().to_string());
    }
    vars
}

/// `text` on one line: each control character and Unicode line or
/// paragraph separator as a space. An issue's title is anyone's text, and
/// this one reaches a command line and a session list.
fn one_line(text: &str) -> String {
    text.replace(
        |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'),
        " ",
    )
}

/// `operator`'s `args` filled from `vars`, one element out for each one
/// in. `Err` says why a launch must not go ahead: an arg names a decision
/// this runner did not set, or a value would turn an arg that is not a
/// flag into one.
pub(crate) fn operator_args(
    name: &str,
    operator: &crate::pipeline::Operator,
    vars: &Vars,
) -> std::result::Result<Vec<String>, String> {
    let vars = Vars(
        vars.0
            .iter()
            .map(|(key, value)| (key.clone(), one_line(value)))
            .collect(),
    );
    operator
        .args
        .iter()
        .map(|arg| {
            let filled = vars
                .render_checked(arg)
                .map_err(|e| format!("operator {name}: args: {e:#}"))?;
            if filled.starts_with('-') && !arg.starts_with('-') {
                return Err(format!(
                    "operator {name}: the arg {arg:?} starts with \"-\" once filled, so the agent would read it as a flag; write it in one word with its flag, as --flag={arg}, then reload the ticket's pipeline copy with dispatch restart"
                ));
            }
            Ok(filled)
        })
        .collect()
}

/// What a held session is called: the owner picks it out of a list, so it
/// names the project, the ticket and the stage, and the lane when the
/// stage can be held in several at once.
fn held_name(t: &Ticket, p: &Pipeline, stage: &Stage, ctx: &str) -> String {
    let mut name = format!("{} {} {}", p.project.name, t.source.reference(), stage.name);
    if stage.runs_per_lane() && p.lanes.len() > 1 {
        name.push(' ');
        name.push_str(ctx);
    }
    one_line(&name)
}

/// The running note of `stage`'s attempt when the stage is held, else
/// `None`: the one place that pairs the note's name with the stage being
/// held, so a stage that is not held never reads as having one.
fn held_note<'a>(stage: &Stage, artifacts: &'a BTreeMap<String, PathBuf>) -> Option<&'a Path> {
    if !stage.held() {
        return None;
    }
    stage
        .running_note()
        .and_then(|n| artifacts.get(n))
        .map(PathBuf::as_path)
}

/// What a held stage's attempt is launched with, in one place so a
/// launch and a relaunch cannot drift apart.
struct HeldCtx<'a> {
    p: &'a Pipeline,
    stage: &'a Stage,
    /// `None` only for a proceed refused because the context has no tree.
    cwd: Option<&'a Path>,
    lane: Option<&'a str>,
}

/// The parts of a fresh agent session that differ between one launch and
/// the next; `fresh_session` adds the rest.
struct SessionText {
    name: String,
    /// The operator's, filled by [`operator_args`].
    args: Vec<String>,
    prompt: String,
    notes: String,
    env: BTreeMap<String, String>,
    env_sets: Vec<String>,
    /// The caller's call: `fresh_session` serves held and unheld stages.
    role: wire::DispatchRole,
}

/// The `session.new` for an agent started fresh in `cwd`: the artifacts
/// live outside the agent's cwd, in Dispatch's own directory `dir`;
/// Claude Code writes there unasked only under an allow rule for the
/// path (an added directory still asks before creating a file).
fn fresh_session(
    operator: &crate::pipeline::Operator,
    project: String,
    cwd: &Path,
    dir: &Path,
    text: SessionText,
) -> Body {
    let mut args = text.args;
    args.extend(operator.kind.write_flags(dir));
    let launch = if args.is_empty() {
        wire::Launch::Shell
    } else {
        wire::Launch::Argv(args)
    };
    Body::SessionNew {
        project,
        name: text.name,
        session_kind: session_kind(operator.kind),
        cwd: cwd.to_path_buf(),
        launch,
        prompt: Some(text.prompt),
        notes: text.notes,
        env: text.env,
        env_sets: text.env_sets,
        replaces: None,
        dispatch_role: Some(text.role),
        proof: None,
    }
}

/// The notes line on a session an attempt starts, `suffix` after it.
fn session_notes(t: &Ticket, stage: &str, n: u32, suffix: &str) -> String {
    format!(
        "Dispatch ticket {} · {} {} · stage {stage} attempt {n}{suffix}",
        t.id,
        t.source.reference(),
        t.source.title,
    )
}

/// Whether the attempt has a decision waiting.
fn has_pending_for(t: &Ticket, key: &(String, u32)) -> bool {
    t.decisions
        .iter()
        .any(|d| d.pending() && d.attempt.as_ref() == Some(key))
}

/// Every pending decision on the attempt withdrawn in memory; the
/// caller's next save writes it.
fn cancel_pending_for(t: &mut Ticket, key: &(String, u32)) {
    for d in t
        .decisions
        .iter_mut()
        .filter(|d| d.pending() && d.attempt.as_ref() == Some(key))
    {
        d.state = DecisionState::Cancelled;
    }
}

/// The attempt's unacted answer called `answer` marked acted in memory.
fn mark_acted(t: &mut Ticket, key: &(String, u32), answer: &str) {
    for d in t
        .decisions
        .iter_mut()
        .filter(|d| d.attempt.as_ref() == Some(key) && d.unacted_answer() == Some(answer))
    {
        if let DecisionState::Answered { acted, .. } = &mut d.state {
            *acted = true;
        }
    }
}

/// What a held stage's agent is told after its stage prompt: the owner
/// talks to it over many turns, the note at `note` is what a later
/// session and stage read, and nothing is committed for it.
fn held_paragraph(note: &Path) -> String {
    format!(
        "\n\nThis stage is held open for the owner: they will talk to you in this session across many turns. Keep {} current through the whole build: what is being built, what is decided, what is left. Commit your work before the owner proceeds: Dispatch never commits for you, and a tree that is not clean refuses proceed.",
        note.display()
    )
}

/// Where each artifact a stage writes goes in its attempt directory.
fn artifact_paths(stage: &Stage, dir: &Path) -> BTreeMap<String, PathBuf> {
    stage
        .write_names()
        .map(|w| (w.to_owned(), dir.join(format!("{w}.md"))))
        .collect()
}

/// Every evidence directory of the ticket not yet swept removed, then
/// marked swept with `why`: removed first and recorded after, so a
/// failed removal is tried again rather than recorded as done. A
/// directory already gone counts as removed. True when any was marked.
fn drop_evidence(t: &mut Ticket, why: &str, now_ms: u64) -> bool {
    let mut marked = false;
    for a in &mut t.attempts {
        let Some(ev) = a.evidence.as_mut().filter(|e| e.swept.is_none()) else {
            continue;
        };
        match std::fs::remove_dir_all(&ev.dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                log::warn!(
                    "ticket {} {}/{}: evidence {} kept: {e}",
                    t.id,
                    a.stage,
                    a.context,
                    ev.dir.display()
                );
                continue;
            }
            _ => {}
        }
        marked = true;
        ev.swept = Some(Forgotten {
            at_ms: now_ms,
            why: why.to_owned(),
        });
    }
    marked
}

/// A closed ticket's close time, taken from `updated_ms` when it closed
/// before close times were kept. Fixed once, since a later save moves
/// `updated_ms`. True when it changed.
fn fix_closed_ms(t: &mut Ticket) -> bool {
    if t.close.closed_ms.is_some() {
        return false;
    }
    t.close.closed_ms = Some(t.updated_ms);
    true
}

/// `dir` made, closed to other users; one already there is left.
pub(crate) fn make_private(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            Err(e).with_context(|| format!("making {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// The stage's evidence directory made under the attempt directory,
/// closed to other users since a screenshot may show anything, and its
/// record with nothing listed yet. `None` when the stage keeps none.
pub(crate) fn make_evidence(stage: &Stage, attempt_dir: &Path) -> Result<Option<Evidence>> {
    let Some(name) = stage.evidence_dir() else {
        return Ok(None);
    };
    let dir = attempt_dir.join(name);
    make_private(&dir)?;
    Ok(Some(Evidence {
        name: name.to_owned(),
        dir,
        ..Evidence::default()
    }))
}

/// A gate-only command's artifacts made ready before it starts: each
/// path in its environment as `DISPATCH_WRITES_<NAME>`, any file left
/// from an earlier run removed so that one existing afterwards is this
/// run's, and the attempt directory closed to other users when one of
/// them is secret (the child writes the file under its own umask).
fn prepare_writes(a: &Attempt, dir: &Path, env: &mut Vec<(String, String)>) -> Result<()> {
    // New per attempt, so nothing in it is an earlier run's.
    if let Some(ev) = &a.evidence {
        env.push((
            format!("DISPATCH_WRITES_{}", env_key(&ev.name)),
            ev.dir.display().to_string(),
        ));
    }
    for (name, path) in a.artifacts.iter().filter(|(n, _)| *n != "checks") {
        env.push((
            format!("DISPATCH_WRITES_{}", env_key(name)),
            path.display().to_string(),
        ));
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {name}"));
            }
            _ => {}
        }
    }
    if !a.secret.is_empty() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .context("closing the attempt directory")?;
    }
    Ok(())
}

/// After a gate-only command exited 0: every artifact it was to write
/// is there, and each secret one is readable by this user alone. The
/// reason to fail it otherwise.
fn seal_writes(a: &Attempt) -> Option<String> {
    if let Some(name) = missing_artifacts(a).into_iter().find(|n| n != "checks") {
        return Some(format!(
            "exited 0 without writing {name} ({})",
            a.artifacts[&name].display()
        ));
    }
    for name in &a.secret {
        use std::os::unix::fs::PermissionsExt;
        let Some(path) = a.artifacts.get(name) else {
            continue;
        };
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            return Some(format!("could not make {name} private: {e}"));
        }
    }
    None
}

/// The artifacts an attempt was to write that are not files yet.
fn missing_artifacts(attempt: &Attempt) -> Vec<String> {
    attempt
        .artifacts
        .iter()
        .filter(|(_, path)| !path.is_file())
        .map(|(name, _)| name.clone())
        .collect()
}

/// The number of a stage's next attempt: one more than any attempt of
/// the stage in any context, so `(stage, n)` names one attempt even in
/// an `each` stage where lanes run side by side, which is how the
/// ledger, decisions and the runner's own lookups identify one.
pub(crate) fn next_n(t: &Ticket, stage: &str) -> u32 {
    t.attempts_of(stage).map(|a| a.n).max().unwrap_or(0) + 1
}

/// The key a check is polled under: one per attempt.
fn gate_key(t: &Ticket, a: &Attempt) -> String {
    format!("{}/{}/{}", t.id, a.stage, a.n)
}

/// What a lost command's `stuck` question carries as its "attempt": a
/// pseudo-key, so `held_in` finds no attempt and it holds nothing.
fn command_stuck_key(a: &Attempt) -> (String, u32) {
    (format!("command:{}", a.stage), a.n)
}

/// A lost command's group forgotten, and with it how long it was waited
/// for: gone, or released by hand. Its exit stays unknown.
fn clear_lost_group(t: &mut Ticket, a: &Attempt) {
    if let Some(g) = gate_mut(t, a) {
        g.group = None;
        g.lost_since_ms = None;
    }
}

/// The gate run on the record behind `a`, to change: `a` is a copy the
/// runner is polling, and a write to it would be lost.
fn gate_mut<'t>(t: &'t mut Ticket, a: &Attempt) -> Option<&'t mut GateRun> {
    find_attempt_mut(t, &a.stage, a.n).and_then(|x| x.gate.as_mut())
}

/// A session's kind as records spell it.
#[must_use]
pub fn kind_word(kind: wire::SessionKind) -> &'static str {
    match kind {
        wire::SessionKind::Claude => "claude",
        wire::SessionKind::Codex => "codex",
        wire::SessionKind::Shell => "shell",
        wire::SessionKind::Command => "command",
        wire::SessionKind::Service => "service",
    }
}

/// The transcript `view` names, added to the ticket's list for
/// `record` when the list does not hold it yet: a `/clear` adds a
/// second one rather than replacing the first. A ref seen first from an
/// app too old to name the file gets its path when one does. Only an
/// agent's session writes a transcript.
pub(crate) fn note_transcript(t: &mut Ticket, record: &str, view: &wire::SessionView, now_ms: u64) {
    let agent = match view.kind {
        wire::SessionKind::Claude | wire::SessionKind::Codex => kind_word(view.kind),
        _ => return,
    };
    let Some(provider_id) = view.resume_id.clone() else {
        return;
    };
    let refs = t.transcripts.entry(record.to_owned()).or_default();
    match refs.iter_mut().find(|r| r.provider_id == provider_id) {
        Some(r) => {
            if r.path.is_none() {
                r.path.clone_from(&view.transcript);
            }
        }
        None => refs.push(TranscriptRef {
            agent: agent.to_owned(),
            provider_id,
            path: view.transcript.clone(),
            seen_ms: now_ms,
        }),
    }
}

/// What the branch's commits say about starting a stage that has a
/// commit limit.
enum CommitCount {
    /// Within the limit; the note the prompt carries about the kept
    /// commits, if any.
    Within(Option<String>),
    /// Over it, or unreadable: the reason the attempt fails.
    Refused(String),
}

/// A fresh attempt record.
pub(crate) fn new_attempt(
    stage_name: &str,
    n: u32,
    ctx: &str,
    kind: AttemptKind,
    at: AttemptState,
    artifacts: BTreeMap<String, PathBuf>,
    now_ms: u64,
) -> Attempt {
    let done = at == AttemptState::Complete;
    Attempt {
        stage: stage_name.to_owned(),
        n,
        context: ctx.to_owned(),
        kind,
        state: at,
        project: None,
        session: None,
        run: None,
        artifacts,
        rounds: Vec::new(),
        extra_pass: false,
        failed_at_checks: false,
        failed_at_rewrite: false,
        carried_from: None,
        rework: None,
        rewrite: None,
        nudges: Vec::new(),
        orphans_killed: Vec::new(),
        secret: BTreeSet::new(),
        forgotten: BTreeMap::new(),
        revisions: Vec::new(),
        waits: None,
        held: BTreeMap::new(),
        evidence: None,
        run_sessions: BTreeMap::new(),
        no_feedback: None,
        agent: None,
        settle: BTreeMap::new(),
        stop_at_ms: None,
        polls_since_stop: 0,
        head: None,
        gate: None,
        pr: None,
        started_ms: now_ms,
        ended_ms: done.then_some(now_ms),
    }
}

/// One more look at every artifact: true once each has looked the same
/// for `SETTLE_POLLS` polls in a row.
fn settle(attempt: &mut Attempt) -> Result<bool> {
    let mut all = true;
    for (name, path) in &attempt.artifacts {
        let mut entry = attempt.settle.get(name).cloned();
        let settled = settle_file(path, &mut entry)?;
        attempt
            .settle
            .insert(name.clone(), entry.expect("settle_file fills it"));
        if !settled {
            all = false;
        }
    }
    // The evidence directory as one entry: its total size and newest
    // file, so a screenshot still being written holds completion.
    if let Some(ev) = &attempt.evidence {
        let files = walk_evidence(&ev.dir);
        let len = files.iter().map(|f| f.1).sum();
        let mtime_ms = files.iter().map(|f| f.2).max().unwrap_or(0);
        let mut entry = attempt.settle.get(&ev.name).cloned();
        if !settle_seen(mtime_ms, len, &mut entry) {
            all = false;
        }
        attempt
            .settle
            .insert(ev.name.clone(), entry.expect("settle_seen fills it"));
    }
    Ok(all)
}

/// Every regular file under an evidence directory, as (path under it,
/// bytes, mtime ms), sorted by path. The one reader of the directory:
/// it never follows a symlink at any depth, so a link to `$HOME` or an
/// ancestor is never entered, and it keeps regular files only, so a
/// link, FIFO, socket or device never reaches Open or Reveal. A
/// directory that cannot be read lists nothing.
pub(crate) fn walk_evidence(dir: &Path) -> Vec<(String, u64, u64)> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, u64, u64)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if meta.is_dir() {
                walk(&path, &rel, out);
            } else if meta.is_file() {
                let mtime = meta.modified().map_or(0, crate::epoch_ms);
                out.push((rel, meta.len(), mtime));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out);
    out.sort();
    out
}

/// The evidence directory's listing replaced from disk: a file over
/// `file_cap` bytes, and every file once the listed total would pass
/// `attempt_cap`, is kept on disk but goes to `over_cap`. Says nothing:
/// an open gate is listed on every pass, so the caller names those files
/// with `warn_over_cap` when that is news.
fn list_evidence(ev: &mut Evidence, file_cap: u64, attempt_cap: u64) {
    ev.files.clear();
    ev.over_cap.clear();
    let mut total = 0u64;
    let mut full = false;
    for (rel, bytes, modified_ms) in walk_evidence(&ev.dir) {
        full = full || total.saturating_add(bytes) > attempt_cap;
        if bytes > file_cap || full {
            ev.over_cap.push(rel);
            continue;
        }
        total += bytes;
        ev.files.push(EvidenceFile {
            rel,
            bytes,
            modified_ms,
        });
    }
}

/// The files of a listing kept on disk but not listed, logged.
pub(crate) fn warn_over_cap(ev: &Evidence) {
    for rel in &ev.over_cap {
        log::warn!(
            "evidence {}: {rel} is over a cap; kept, not listed",
            ev.dir.display()
        );
    }
}

/// `list_attempt_evidence` as an attempt finishes, naming the files over
/// a cap.
fn list_finished(attempt: &mut Attempt, p: &Pipeline) {
    list_attempt_evidence(attempt, p);
    if let Some(ev) = &attempt.evidence {
        warn_over_cap(ev);
    }
}

/// The policy's caps on one evidence file and on one attempt's, in
/// bytes.
pub(crate) fn evidence_caps(p: &Pipeline) -> (u64, u64) {
    const MB: u64 = 1024 * 1024;
    (
        p.policy.evidence_file_mb.saturating_mul(MB),
        p.policy.evidence_attempt_mb.saturating_mul(MB),
    )
}

/// The attempt's evidence directory listed under the caps of `p`, the
/// ticket's copy; nothing without one.
pub(crate) fn list_attempt_evidence(attempt: &mut Attempt, p: &Pipeline) {
    if let Some(ev) = &mut attempt.evidence {
        let (file_cap, attempt_cap) = evidence_caps(p);
        list_evidence(ev, file_cap, attempt_cap);
    }
}

/// The ticket closed: its evidence dropped first when the close asked
/// for it, and the time kept for the sweep.
fn mark_closed(t: &mut Ticket, reason: String, now_ms: u64) {
    if t.close.drop_evidence {
        drop_evidence(t, "dropped at close", now_ms);
    }
    t.close.closed_ms = Some(now_ms);
    t.state = TicketState::Closed { reason };
}

/// Whether a file has looked the same for `SETTLE_POLLS` polls.
pub(crate) fn settle_file(path: &Path, settle: &mut Option<Settle>) -> Result<bool> {
    let meta = std::fs::metadata(path)?;
    let mtime_ms = crate::epoch_ms(meta.modified()?);
    Ok(settle_seen(mtime_ms, meta.len(), settle))
}

/// One more look at a size and mtime: true once they have been the same
/// for `SETTLE_POLLS` looks in a row.
fn settle_seen(mtime_ms: u64, len: u64, settle: &mut Option<Settle>) -> bool {
    let entry = settle.get_or_insert(Settle {
        mtime_ms,
        len,
        polls: 0,
    });
    if entry.mtime_ms == mtime_ms && entry.len == len {
        entry.polls += 1;
    } else {
        *entry = Settle {
            mtime_ms,
            len,
            polls: 1,
        };
    }
    entry.polls >= SETTLE_POLLS
}

/// The owner's notes plan review stage `stage`'s reviewer `reviewer` is
/// given, from the unrendered templates of `review`, so the definition,
/// its name and its hash are what they were without the notes.
fn plan_review_notes(
    t: &Ticket,
    p: &Pipeline,
    vars: &Vars,
    lane: Option<&str>,
    stage: &str,
    review: &crate::pipeline::Review,
    reviewer: &str,
) -> Option<wire::OwnerNotes> {
    crate::review::plan_owner_notes(
        &crate::review::forward_notes(t, p, vars, lane, stage),
        &review.review_first,
        &review.review_round,
        reviewer,
    )
}

/// Whether attempt `a`'s run was started with the owner's notes: its
/// ledger's `run` request carried them, so what was sent is what is
/// judged, never a recomputation.
fn carried_owner_notes(t: &Ticket, a: &Attempt) -> bool {
    t.ledger.iter().any(|o| {
        o.intent == "run"
            && o.attempt
                .as_ref()
                .is_some_and(|(stage, n)| *stage == a.stage && *n == a.n)
            && matches!(
                &o.body,
                Some(Body::WorkflowStart {
                    owner_notes: Some(_),
                    ..
                })
            )
    })
}

/// What a plan review sends for its reviewer `operator`, called `name`:
/// the definition and the filled `args`, or why either cannot be filled.
fn plan_reviewer_texts(
    name: &str,
    operator: &crate::pipeline::Operator,
    review: crate::pipeline::Review,
    vars: &Vars,
) -> std::result::Result<(wire::Definition, Vec<String>), String> {
    let definition = definition_of(name, review, vars).map_err(|e| format!("{e:#}"))?;
    Ok((definition, operator_args(name, operator, vars)?))
}

/// The definition a reviewer operator installs, with Dispatch's
/// variables (`{worktree}`, `{branch}`, `{project.root}`, `{inputs.*}`)
/// rendered into its templates; Switchboard's own (`{plan}`,
/// `{feedback}`, ...) are left for it. The reviewer works in the attempt
/// directory, so the templates are where it learns which repository the
/// plan is about. It is named by a hash of the rendered text, so an
/// edited operator is a new name, a run in flight keeps its own, and
/// each worktree gets its own.
fn definition_of(
    reviewer_name: &str,
    review: crate::pipeline::Review,
    vars: &Vars,
) -> Result<wire::Definition> {
    // A template that names neither the tree nor the root gets told
    // where the repository is; the reviewer's cwd is the attempt
    // directory, and "CLAUDE.md" means nothing there.
    let tree = vars
        .0
        .get("worktree")
        .or_else(|| vars.0.get("project.root"))
        .cloned();
    let with_repo = |text: &str| -> Result<String> {
        let rendered = vars.render_checked(text)?;
        Ok(match &tree {
            Some(tree) if !text.contains("{worktree}") && !text.contains("{project.root}") => {
                format!(
                    "The repository this is about is at {tree}; paths like CLAUDE.md are relative to it. {rendered}"
                )
            }
            _ => rendered,
        })
    };
    let review = crate::pipeline::Review {
        reviewer: review.reviewer,
        review_first: with_repo(&review.review_first)?,
        review_round: with_repo(&review.review_round)?,
        respond: vars.render_checked(&review.respond)?,
        respond_to_user: vars.render_checked(&review.respond_to_user)?,
        handoff: vars.render_checked(&review.handoff)?,
        no_feedback: review.no_feedback,
        cap: review.cap,
    };
    let text = serde_json::to_string(&review).unwrap_or_default();
    Ok(wire::Definition {
        // Switchboard prunes by this prefix (`DISPATCH_WORKFLOW_PREFIX`).
        name: format!("Dispatch: {reviewer_name}@{}", Pipeline::fingerprint(&text)),
        reviewer: match review.reviewer {
            crate::pipeline::OperatorKind::Claude | crate::pipeline::OperatorKind::Command => {
                wire::AgentKind::Claude
            }
            crate::pipeline::OperatorKind::Codex => wire::AgentKind::Codex,
        },
        review_first: review.review_first,
        review_round: review.review_round,
        respond: review.respond,
        respond_to_user: review.respond_to_user,
        handoff: review.handoff,
        no_feedback: review.no_feedback,
        cap: review.cap,
    })
}

/// A plan review's new attempt on `copy` of `subject`: one that opens
/// with the owner's round records it as round 1's revision, one that
/// copied a revised copy names the attempt it came from, and each keeps
/// its definition's `no_feedback` line, which tells a converged round
/// from one cut short.
fn review_attempt(
    stage: &str,
    n: u32,
    ctx: &str,
    (subject, copy): (&str, &Path),
    (source, no_feedback): (&ReviewSource, &str),
    now_ms: u64,
) -> Attempt {
    let mut attempt = new_attempt(
        stage,
        n,
        ctx,
        AttemptKind::Workflow,
        AttemptState::Starting,
        BTreeMap::from([(subject.to_owned(), copy.to_path_buf())]),
        now_ms,
    );
    attempt.carried_from = source.from.map(|from| (stage.to_owned(), from));
    attempt.no_feedback = Some(no_feedback.to_owned());
    if let Some(owner) = &source.owner {
        attempt.revisions.push(crate::ticket::Revision {
            round: 1,
            by: owner.by.clone(),
            at_ms: now_ms,
        });
    }
    attempt
}

/// Where a plan review starts, as `review_source` finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewSource {
    /// The file the review copies.
    path: PathBuf,
    /// The session that wrote the newest complete one, whose
    /// conversation the planner clones unless `planner` can be.
    session: Option<String>,
    /// The failed attempt of this stage whose revised copy `path` is:
    /// the one copied, which may itself have carried the revise from an
    /// earlier one.
    from: Option<u32>,
    /// That attempt's planner session.
    planner: Option<String>,
    /// The owner's round the review opens with; `None` opens with the
    /// reviewer.
    owner: Option<OwnerRound>,
}

/// The owner's round a plan review opens with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnerRound {
    /// The revise's text, the rerun's note, or both.
    text: String,
    /// Who answered: the `revise`, else the `rerun`.
    by: String,
}

/// The text of `text` without surrounding blanks, when any is left.
fn non_blank(text: &str) -> Option<String> {
    Some(text.trim().to_owned()).filter(|s| !s.is_empty())
}

/// The note and the answerer of the newest `name` decision of attempt
/// `n` of `stage` answered `answer`.
fn answered(
    t: &Ticket,
    stage: &str,
    (name, answer): (&str, &str),
    n: u32,
) -> Option<(Option<String>, String)> {
    t.decisions.iter().rev().find_map(|d| match &d.state {
        DecisionState::Answered {
            answer: given,
            note,
            by,
            ..
        } if d.name == name
            && given == answer
            && d.attempt.as_ref() == Some(&(stage.to_owned(), n)) =>
        {
            Some((note.clone(), by.clone()))
        }
        _ => None,
    })
}

/// The owner's `revise` text in `owner`: its round file, else the note
/// the answer to attempt `from` carried when the file cannot be read.
fn revise_round(
    t: &Ticket,
    stage: &str,
    from: u32,
    owner: &crate::ticket::OwnerText,
) -> Option<OwnerRound> {
    let from_file = std::fs::read_to_string(&owner.text_file)
        .ok()
        .and_then(|body| {
            let body = body.trim_start();
            non_blank(
                body.strip_prefix(crate::OWNER_ROUND_HEADING)
                    .unwrap_or(body),
            )
        });
    let text = from_file.or_else(|| {
        let (note, _) = answered(t, stage, ("finalize", "revise"), from)?;
        non_blank(&note?)
    })?;
    Some(OwnerRound {
        text,
        by: owner.by.clone(),
    })
}

/// The note given with the `rerun` that replaced this context's last
/// attempt of `stage`.
fn rerun_round(t: &Ticket, stage: &str, ctx: &str) -> Option<OwnerRound> {
    let last = t
        .attempts
        .iter()
        .rev()
        .find(|a| a.stage == stage && a.context == ctx)?;
    if !matches!(
        last.state,
        AttemptState::Failed { .. } | AttemptState::Cancelled { .. }
    ) {
        return None;
    }
    let (note, by) = answered(t, stage, ("rerun", "rerun"), last.n)?;
    Some(OwnerRound {
        text: non_blank(&note?)?,
        by,
    })
}

/// The owner's round, written beside the copy before the send, as a
/// `revise` writes its round, so a reader finds it whatever the reply.
/// Returns the file's path.
fn write_owner_round(source: &ReviewSource, copy: &Path) -> Result<PathBuf> {
    let owner_file = crate::report::round_file(copy, 1);
    if let Some(owner) = &source.owner {
        let body = format!(
            "{}\n\n{}\n",
            crate::OWNER_ROUND_HEADING,
            owner.text.trim_end()
        );
        crate::store::atomic_write(&owner_file, body.as_bytes())?;
    }
    Ok(owner_file)
}

/// What a plan review in `ctx` reviews: the copy of a failed or
/// cancelled attempt of this stage in `ctx` that `Ticket::carried_review`
/// finds, else the latest complete attempt that wrote `subject`. A copy
/// the owner revised carries the owner's text as the first round; one
/// carried for its planner's answered rounds opens with the reviewer.
/// A note given with the `rerun` answer joins the first round, or is it.
fn review_source(
    t: &Ticket,
    stage: &str,
    ctx: &str,
    subject: &str,
    files: &dyn crate::ticket::ReviewFiles,
) -> Result<ReviewSource, String> {
    let newest = t
        .attempts
        .iter()
        .rev()
        .find(|a| a.state == AttemptState::Complete && a.artifacts.contains_key(subject));
    let revised = t.carried_review(stage, ctx, subject, files);
    let path = match (&revised, newest) {
        (Some((_, r)), _) => r.copy.clone(),
        (None, Some(a)) => a.artifacts[subject].clone(),
        (None, None) => return Err(format!("nothing wrote {subject}")),
    };
    let revise = revised.as_ref().and_then(|(_, r)| {
        r.owner
            .as_ref()
            .and_then(|owner| revise_round(t, stage, r.from, owner))
    });
    let owner = match (revise, rerun_round(t, stage, ctx)) {
        (Some(revise), Some(rerun)) => Some(OwnerRound {
            text: format!("{}\n\nNote with the rerun:\n{}", revise.text, rerun.text),
            by: revise.by,
        }),
        (revise, rerun) => revise.or(rerun),
    };
    Ok(ReviewSource {
        path,
        session: newest.and_then(|a| a.session.clone()),
        from: revised.as_ref().map(|(a, _)| a.n),
        planner: revised
            .as_ref()
            .and_then(|(a, _)| a.run_sessions.get("planner"))
            .map(|s| s.session.clone()),
        owner,
    })
}

/// The kind of session an operator runs in.
pub(crate) fn session_kind(kind: crate::pipeline::OperatorKind) -> wire::SessionKind {
    match kind {
        // A command never has a session; the pipeline refuses one as a
        // stage operator, so this arm is never a launch.
        crate::pipeline::OperatorKind::Claude | crate::pipeline::OperatorKind::Command => {
            wire::SessionKind::Claude
        }
        crate::pipeline::OperatorKind::Codex => wire::SessionKind::Codex,
    }
}

/// Where a project's base tree goes under `root`, the directory of the
/// tickets' trees, before one is recorded.
fn base_tree_under(root: &Path, project: &str) -> PathBuf {
    root.join(format!("base-{project}"))
}

/// The ticket's own tree: the tree it was cut into, else its first
/// lane's worktree, or the project's root for a project that works in
/// place. None before the cut.
pub(crate) fn primary_tree(t: &Ticket, p: &Pipeline) -> Option<PathBuf> {
    if p.cuts_worktrees() {
        t.tree
            .clone()
            .or_else(|| t.lanes.first().map(|l| l.worktree.clone()))
    } else {
        p.project.root.clone()
    }
}

/// Whether a pending decision holds this stage in this context: one
/// about the whole stage (no attempt), or one about an attempt of this
/// stage in this context. One about an attempt that no longer exists
/// holds nothing, since there is nothing of that context to protect.
pub(crate) fn held_in(t: &Ticket, stage: &str, ctx: &str) -> bool {
    t.decisions
        .iter()
        .filter(|d| d.pending() && d.stage == stage)
        .any(|d| match &d.attempt {
            None => true,
            Some((s, n)) => t
                .attempts
                .iter()
                .any(|a| &a.stage == s && a.n == *n && a.context == ctx),
        })
}

/// Whether a note sent this context of the stage back, so the note is
/// the answer to its failure. A workflow stage takes no note.
pub(crate) fn sent_back(t: &Ticket, stage: &Stage, ctx: &str) -> bool {
    stage.kind() != StageKind::Workflow && t.rework.contains_key(&rework_key(&stage.name, ctx))
}

/// Whether the latest attempt in its context, failed or cancelled, is
/// to be asked about again: nothing holds the context, no rerun is
/// authorised or in flight, and no note sent it back (the note is the
/// answer).
pub(crate) fn asks_again(t: &Ticket, a: &Attempt, sent_back: bool) -> bool {
    matches!(
        a.state,
        AttemptState::Failed { .. } | AttemptState::Cancelled { .. }
    ) && !sent_back
        && !held_in(t, &a.stage, &a.context)
        && !may_rerun(t, a)
        && !rerun_in_flight(t, a)
}

/// A rerun question about this attempt still open, or answered and
/// waiting for the replaced attempt to be retired.
fn rerun_in_flight(t: &Ticket, a: &Attempt) -> bool {
    t.decisions.iter().any(|d| {
        d.name == "rerun"
            && d.attempt.as_ref() == Some(&(a.stage.clone(), a.n))
            && (d.pending() || d.unacted_answer().is_some())
    })
}

/// The sessions whose last waiting request on the ledger turned the
/// mark on, in the order they were first marked.
fn still_marked(t: &Ticket) -> Vec<String> {
    let mut last: Vec<(String, bool)> = Vec::new();
    for o in &t.ledger {
        if let Some(Body::SessionWaiting { session, on, .. }) = &o.body {
            match last.iter_mut().find(|(s, _)| s == session) {
                Some(entry) => entry.1 = *on,
                None => last.push((session.clone(), *on)),
            }
        }
    }
    last.into_iter()
        .filter_map(|(session, on)| on.then_some(session))
        .collect()
}

/// Whether a mark may still be on in Switchboard: a session whose last
/// waiting request turned it on, or a waiting request with no reply yet.
fn marks_unsettled(t: &Ticket) -> bool {
    !still_marked(t).is_empty() || !unanswered_waiting(t).is_empty()
}

/// The ledger indices of waiting requests recovery still has to resolve
/// and can: unanswered, unsettled, and recorded with their body.
fn unanswered_waiting(t: &Ticket) -> Vec<usize> {
    t.ledger
        .iter()
        .enumerate()
        .filter(|(_, o)| o.kind == "session.waiting" && o.unresolved() && o.body.is_some())
        .map(|(i, _)| i)
        .collect()
}

/// Whether a failed attempt's rerun was authorised and its cleanup done:
/// the answer is marked acted only once the replaced attempt's
/// processes were confirmed gone, and that mark is on disk. A completed
/// attempt a keep restart or a gate's `rerun` superseded runs again
/// unasked: its stage judged work that is still there, built on.
pub(crate) fn may_rerun(t: &Ticket, failed: &Attempt) -> bool {
    superseded(failed)
        || t.decisions.iter().any(|d| {
            d.acted_rerun() && d.attempt.as_ref() == Some(&(failed.stage.clone(), failed.n))
        })
}

/// What opens the first prompt of `stage` in `ctx` after a keep restart
/// at it: the restart's note (with where the previous attempt's notes
/// are), that the branch already holds the earlier work, where the
/// superseded later stages left their notes or summary, and under a
/// commit limit how to commit so the review's fold keeps one commit.
/// `None` when the latest restart is not a keep at this stage, or an
/// attempt of it in this context started since.
fn keep_paragraph(
    t: &Ticket,
    p: &Pipeline,
    stage: &Stage,
    ctx: &str,
    note: Option<&str>,
) -> Option<String> {
    let r = t.restarts.last()?;
    if r.mode != Some(crate::ticket::RestartMode::Keep) || r.to != stage.name {
        return None;
    }
    if t.attempts_of(&stage.name)
        .any(|a| a.context == ctx && a.started_ms >= r.at_ms)
    {
        return None;
    }
    let mut text = String::new();
    // A keep restart without a note still leaves a rework note so the
    // agent is launched; only what follows it (where the previous
    // notes are) is worth telling the agent, and not as the user's.
    match note.map(|n| n.strip_prefix(crate::restart::KEEP_WITHOUT_NOTE).ok_or(n)) {
        Some(Err(note)) => {
            let _ = write!(
                text,
                "This stage was restarted to build on the work already done, with this note from the user: {note}"
            );
        }
        Some(Ok(rest)) => {
            let _ = write!(
                text,
                "This stage was restarted to build on the work already on the branch{rest}."
            );
        }
        None => {
            text.push_str("This stage was restarted to build on the work already on the branch.");
        }
    }
    text.push_str(
        "\n\nThe branch already holds the earlier attempt's work: the commits since the base. Build on them; do not start over.",
    );
    let lanes: Vec<&str> = t.lanes.iter().map(|l| l.name.as_str()).collect();
    let mut later = Vec::new();
    for (s, n) in r.discarded.iter().filter(|(s, _)| *s != stage.name) {
        let Some(a) = find_attempt(t, s, *n) else {
            continue;
        };
        if a.context != ctx && lanes.contains(&a.context.as_str()) {
            continue;
        }
        let found = ["summary", "notes"]
            .iter()
            .find_map(|k| a.artifacts.get(*k).and_then(|path| readable_notes(t, path)));
        if let Some(path) = found {
            later.push(format!("{s} at {}", path.display()));
        }
    }
    if !later.is_empty() {
        let _ = write!(
            text,
            "\n\nWhat the later stages found on that work: {}.",
            later.join("; ")
        );
    }
    if p.commit_limit(stage).is_some() {
        text.push_str(
            "\n\nAmend the last commit, or add a `fixup!` commit for it, rather than a plainly named new commit.",
        );
    }
    text.push_str("\n\n");
    Some(text)
}

/// Whether `a` was completed and then superseded by a keep restart or
/// a gate's `rerun`.
pub(crate) fn superseded(a: &Attempt) -> bool {
    matches!(&a.state, AttemptState::Cancelled { reason } if reason.starts_with(SUPERSEDED_BY))
}

/// Whether `d` is a `rerun` answer acted on whose attempt is still the
/// latest in its context: the replacement it authorised has not
/// launched, and `may_rerun` would launch it.
fn authorises_unlaunched_rerun(t: &Ticket, d: &Decision) -> bool {
    if !d.acted_rerun() {
        return false;
    }
    let Some((stage, n)) = &d.attempt else {
        return false;
    };
    let Some(context) = find_attempt(t, stage, *n).map(|a| &a.context) else {
        return false;
    };
    !t.attempts
        .iter()
        .any(|a| &a.stage == stage && &a.context == context && a.n > *n)
}

/// The lanes the issue's labels suggest, per the source's hints. A
/// manual ticket names its lanes itself, as `lane:<name>` labels from
/// `take --lane`.
fn lane_hints(p: &Pipeline, labels: &[String]) -> Vec<String> {
    match &p.source {
        crate::pipeline::Source::Github { lane_hints, .. } => labels
            .iter()
            .filter_map(|l| lane_hints.get(l).cloned())
            .collect(),
        crate::pipeline::Source::Manual => labels
            .iter()
            .filter_map(|l| l.strip_prefix(crate::ticket::MANUAL_LANE_LABEL))
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// `{lane.merge_after}`: the sentence telling an agent in `lane` that
/// its merge waits on others among `chosen`, the lanes the ticket
/// chose, or empty.
fn merge_after_text(p: &Pipeline, chosen: &[&str], lane: &str) -> String {
    let Some(spec) = p.lane(lane) else {
        return String::new();
    };
    let deps = spec.merge_after_among(chosen);
    if deps.is_empty() {
        return String::new();
    }
    let names = deps.join(" and ");
    let pipelines = deps
        .iter()
        .map(|d| format!("{d}'s"))
        .collect::<Vec<_>>()
        .join(" and ");
    let once = match spec.deploy_wait() {
        DeployWait::Merge => String::new(),
        DeployWait::Run => format!(", once {pipelines} base pipeline has finished"),
        DeployWait::Step(step) => format!(", once {pipelines} base pipeline has passed {step:?}"),
    };
    format!(
        "This lane merges after {names}{once}. Dispatch holds its merge question until then; \
         state the dependency in the first line of your notes."
    )
}

/// Whether two sources are the same ticket. Manual keys compare as the
/// branch names them, so `ABC/1` and `ABC-1` cannot both be open and
/// cut to one branch.
fn same_ticket(a: &SourceSnapshot, b: &SourceSnapshot) -> bool {
    match (a.manual_name(), b.manual_name()) {
        (Some(x), Some(y)) => crate::branch::manual_slug(x) == crate::branch::manual_slug(y),
        _ => a.identity == b.identity,
    }
}

/// `{issue.key}`: a manual ticket's key, or its id when taken without
/// one, and empty for any other source, as `{issue.url}` is without a
/// URL.
fn issue_key(t: &Ticket) -> String {
    t.source.manual_name().unwrap_or_default().to_owned()
}

/// The fields [`vars_for`] sets by a fixed name, whatever the pipeline;
/// some only where they apply, as `{lane}`. `Pipeline::arg_warnings`
/// reads it, and a test holds it to what `vars_for` sets.
pub(crate) const FIXED_FIELDS: &[&str] = &[
    "ticket",
    "stage",
    "project.name",
    "project.root",
    "issue.number",
    "issue.title",
    "issue.body",
    "issue.url",
    "issue.key",
    "issue.ref",
    "task.text",
    "task.context",
    "lanes",
    "lanes.all",
    "base.branch",
    "lane",
    "lane.merge_after",
    "branch",
    "worktree",
];

/// The fields of a ticket in a context, for a prompt or an operator's
/// `args`.
pub(crate) fn vars_for(t: &Ticket, p: &Pipeline, lane: Option<&str>) -> Vars {
    let mut vars = Vars::default();
    vars.set("ticket", t.id.clone())
        .set("issue.number", t.source.number.unwrap_or(0).to_string())
        .set("issue.title", t.source.title.clone())
        .set("issue.body", t.source.body.clone())
        .set("issue.url", t.source.url.clone().unwrap_or_default())
        .set("issue.key", issue_key(t))
        .set("issue.ref", t.source.reference())
        .set("project.name", p.project.name.clone())
        .set(
            "stage",
            p.stages
                .get(t.stage)
                .map_or(String::new(), |s| s.name.clone()),
        )
        .set("task.text", t.source.title.clone())
        .set("task.context", t.source.body.clone())
        .set(
            "project.root",
            primary_tree(t, p).map_or(String::new(), |d| d.display().to_string()),
        );
    // Pipeline order, whatever order the records were cut in. Before the
    // lanes decision no lane is chosen, and every lane is the honest
    // answer to "which lanes" for the stages that run before it.
    let all: Vec<&str> = p.lanes.iter().map(|l| l.name.as_str()).collect();
    let chosen: Vec<&str> = all
        .iter()
        .copied()
        .filter(|name| t.lanes.iter().any(|l| l.name == *name && l.chosen))
        .collect();
    let lanes = if chosen.is_empty() { &all } else { &chosen };
    vars.set("lanes", lanes.join(", "))
        .set("lanes.all", all.join(", "));
    // The branch a pull request goes into: set in every context, so a
    // prompt naming it never reaches an agent as written.
    vars.set("base.branch", crate::base::pr_branch(t, p, lane));
    // Set everywhere, so a prompt naming it never reaches an agent
    // as written where no order applies.
    vars.set(
        "lane.merge_after",
        lane.map_or(String::new(), |l| merge_after_text(p, &chosen, l)),
    );
    // The root context is the ticket's tree on the ticket's branch.
    if let Some(l) = lane.and_then(|name| t.lanes.iter().find(|x| x.name == name)) {
        vars.set("lane", l.name.clone())
            .set("branch", l.branch.clone())
            .set("worktree", l.worktree.display().to_string());
    } else if let Some(tree) = primary_tree(t, p) {
        vars.set("worktree", tree.display().to_string());
        if p.cuts_worktrees()
            && let Ok(branch) = tree_branch(t, p, tree_pr(t, p))
        {
            vars.set("branch", branch);
        }
    }
    let names: BTreeSet<&String> = t.attempts.iter().flat_map(|a| a.artifacts.keys()).collect();
    for name in names {
        if let Some((_, path)) = lane_input(t, p, lane, name) {
            vars.set(format!("inputs.{name}"), path.display().to_string());
        }
    }
    decision_vars(&mut vars, t, p, lane);
    // What an earlier stage left the tree at (a deploy's commit), or
    // that it was skipped. A per-lane stage with no attempt in this lane
    // leaves its fields unset rather than hand over another lane's.
    for s in p.stages.iter().take(t.stage) {
        let latest = t
            .attempts
            .iter()
            .filter(|a| a.stage == s.name && a.state == AttemptState::Complete)
            .filter(|a| visible(p, lane, a))
            .max_by_key(|a| a.n);
        // An artifact of a named stage, unless it was forgotten.
        for (name, path) in latest.iter().flat_map(|a| {
            a.artifacts
                .iter()
                .filter(|(name, _)| !a.forgotten.contains_key(*name))
        }) {
            vars.set(
                format!("inputs.{}.{name}", s.name),
                path.display().to_string(),
            );
        }
        let head = latest.and_then(|a| a.head.clone());
        let key = format!("inputs.{}.commit", s.name);
        if let Some(head) = head {
            vars.set(key, head);
        } else if Runner::skipped(t, s) {
            vars.set(key, format!("unknown ({} skipped)", s.name));
        }
    }
    if let Some(stage) = p.stages.get(t.stage) {
        for lane in &stage.services {
            let served = crate::services::served_lane(t, p, lane).is_some();
            if let Some(url) = crate::services::lane_url(t, p, &stage.name, lane) {
                vars.set(format!("services.{lane}"), url);
            } else if !served {
                vars.set(
                    format!("services.{lane}"),
                    format!("not served (no {lane} lane)"),
                );
            }
        }
    }
    vars
}

/// `{decisions.X}` and `{decisions.X.note}` for every decision a gate of
/// the pipeline or Dispatch asks: the newest answer a reader in `lane`
/// sees, and empty while there is none, so an unanswered decision never
/// reaches an agent as written.
fn decision_vars(vars: &mut Vars, t: &Ticket, p: &Pipeline, lane: Option<&str>) {
    let newest = newest_answers(t, p, lane);
    for name in decision_names_of(p) {
        let (answer, note) = newest
            .iter()
            .find(|a| a.name == name)
            .map_or((String::new(), String::new()), |a| {
                (a.answer.clone(), a.note.clone())
            });
        vars.set(format!("decisions.{name}"), answer)
            .set(format!("decisions.{name}.note"), note);
    }
}

/// Every decision a gate of the pipeline or Dispatch asks, by name.
pub(crate) fn decision_names_of(p: &Pipeline) -> BTreeSet<&str> {
    p.gate_decisions()
        .into_iter()
        .chain(DECISIONS.iter().copied())
        .collect()
}

/// A decision's newest answer, with its note: what `{decisions.X}`
/// renders, what an agent stage is given at its top, and what a code
/// reviewer holds the branch to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnsweredNote {
    pub name: String,
    pub answer: String,
    /// Empty when the answer carried none.
    pub note: String,
    /// The stage the decision was asked at.
    pub stage: String,
    /// The question as the owner was shown it.
    pub question: String,
}

/// The newest answer to each decision a reader in `lane` sees, in name
/// order. A decision about an attempt is seen where that attempt's
/// writes are; a later answer (a gate asked again after a `rerun`) takes
/// over from an earlier one, note and all.
pub(crate) fn newest_answers(t: &Ticket, p: &Pipeline, lane: Option<&str>) -> Vec<AnsweredNote> {
    decision_names_of(p)
        .into_iter()
        .filter_map(|name| {
            t.decisions
                .iter()
                .filter(|d| d.name == name && seen_by(t, p, lane, d))
                .filter_map(|d| match &d.state {
                    DecisionState::Answered {
                        answer,
                        note,
                        at_ms,
                        ..
                    } => Some((*at_ms, d, answer, note)),
                    _ => None,
                })
                .max_by_key(|(at_ms, ..)| *at_ms)
                .map(|(_, d, answer, note)| AnsweredNote {
                    name: name.to_owned(),
                    answer: answer.clone(),
                    note: note.clone().unwrap_or_default(),
                    stage: d.stage.clone(),
                    question: d.question.clone(),
                })
        })
        .collect()
}

/// Whether a reader in `lane` sees decision `d`: one about an attempt
/// is seen where that attempt's writes are, one about none everywhere.
fn seen_by(t: &Ticket, p: &Pipeline, lane: Option<&str>, d: &Decision) -> bool {
    d.attempt.as_ref().is_none_or(|(stage, n)| {
        t.attempts
            .iter()
            .find(|a| &a.stage == stage && a.n == *n)
            .is_none_or(|a| visible(p, lane, a))
    })
}

/// Which rebaser asks for the owner's `recheck` notes, since each
/// spends a note differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rebaser {
    /// The refresh's, started when a bring-up of the lane stops on a
    /// conflict.
    Refresh,
    /// The pull request's, started when a provider reads it as
    /// conflicting.
    PullRequest,
}

/// The notes the owner gave with a `recheck` that a rebaser in `lane`
/// reads, as the paragraph at the very top of its prompt, under the
/// same opening line as a forward note (spike
/// 20261204-0515-note-heading). For each decision name, the newest
/// decision of it this lane sees is taken in any state, so a question
/// asked again spends the note; it counts only when answered with a
/// note `NoteUse::Rebase` reads. The refresh's rebaser reads it until
/// the lane is brought up after the answer; the pull request's reads
/// it after a clean bring-up on the same trip, since that is when it
/// follows, but a `refresh` answer only while the ticket is still at
/// the stage it was asked at. A `refresh` question has no lane, so its
/// note carries the question, which names the lane it was about.
/// Empty when there is none.
pub(crate) fn rebase_notes(t: &Ticket, p: &Pipeline, lane: Option<&str>, by: Rebaser) -> String {
    let refreshed = lane
        .and_then(|l| t.lanes.iter().find(|x| x.name == l))
        .and_then(|l| l.refreshed.as_ref())
        .map(|r| r.at_ms);
    let here = p.stages.get(t.stage).map(|s| s.name.as_str());
    decision_names_of(p)
        .into_iter()
        .filter_map(|name| {
            t.decisions
                .iter()
                .rfind(|d| d.name == name && seen_by(t, p, lane, d))
        })
        .filter_map(|d| match &d.state {
            DecisionState::Answered {
                answer,
                note: Some(note),
                at_ms,
                ..
            } if crate::note_use(&d.name, answer) == crate::NoteUse::Rebase
                && !note.trim().is_empty() =>
            {
                Some((d, note.trim(), *at_ms))
            }
            _ => None,
        })
        .filter(|(d, _, at_ms)| match by {
            Rebaser::Refresh => refreshed.is_none_or(|r| r < *at_ms),
            Rebaser::PullRequest => d.name != REFRESH || here == Some(d.stage.as_str()),
        })
        .fold(String::new(), |mut out, (d, note, _)| {
            let _ = write!(out, "The owner said, when answering {}:\n\n", d.name);
            if d.name == REFRESH {
                let _ = write!(
                    out,
                    "The question it answered, which may be about another lane: {}\n\n",
                    d.question.trim()
                );
            }
            let _ = write!(out, "{note}\n\n");
            out
        })
}

/// The newest completed code review a reader in `lane` sees, with its
/// summary.
fn newest_review<'a>(
    t: &'a Ticket,
    p: &Pipeline,
    lane: Option<&str>,
) -> Option<(&'a Attempt, &'a Path)> {
    t.attempts
        .iter()
        .filter(|a| a.state == AttemptState::Complete && visible(p, lane, a))
        .filter(|a| {
            p.stages
                .iter()
                .any(|s| s.name == a.stage && s.kind() == StageKind::Review)
        })
        .filter_map(|a| a.artifacts.get("summary").map(|s| (a, s.as_path())))
        .max_by_key(|(a, _)| a.ended_ms)
}

/// The notes the owner gave with a forward answer whose default stage
/// is `stage`, as the paragraph at the top of its prompt. Each opens with
/// the line "The owner said, when answering X:", which must not be
/// reworded: spike 20261204-0515-note-heading showed an agent attends
/// to a note opened this way. Empty when there is none.
fn owner_notes_prelude(t: &Ticket, p: &Pipeline, stage: &Stage, lane: Option<&str>) -> String {
    // A root or joined reader does not see a gate asked about a per-lane
    // attempt, so each chosen lane's answers are read too, and headed
    // with the lane when the root does not see them.
    let mut answers: Vec<(Option<&str>, AnsweredNote)> = newest_answers(t, p, lane)
        .into_iter()
        .map(|a| (None, a))
        .collect();
    if lane.is_none() {
        for l in t.lanes.iter().filter(|l| l.chosen) {
            for a in newest_answers(t, p, Some(&l.name)) {
                if !answers.iter().any(|(_, x)| *x == a) {
                    answers.push((Some(l.name.as_str()), a));
                }
            }
        }
    }
    answers
        .into_iter()
        .filter(|(_, a)| !a.note.trim().is_empty())
        .filter(|(_, a)| crate::note_use(&a.name, &a.answer) == crate::NoteUse::Forward)
        .filter(|(_, a)| {
            p.default_note_stage(&a.stage, &a.name, &a.answer)
                .is_some_and(|s| s.name == stage.name)
        })
        .fold(String::new(), |mut out, (from, a)| {
            let lane = from.map(|l| format!(" ({l})")).unwrap_or_default();
            let _ = write!(
                out,
                "The owner said, when answering {}{lane}:\n\n{}\n\n",
                a.name,
                a.note.trim()
            );
            out
        })
}

/// Whether a reader in `lane` (none in the root) sees what attempt `a`
/// wrote: every attempt of a stage that runs in one context, and only
/// its own lane's of a stage that runs per lane. An attempt of no stage
/// of the pipeline (a refresh, a resolution) runs where it ran, so it is
/// seen from the root, the join, and its own lane.
pub(crate) fn visible(p: &Pipeline, lane: Option<&str>, a: &Attempt) -> bool {
    let own = Some(a.context.as_str()) == lane;
    match p.stages.iter().find(|s| s.name == a.stage) {
        Some(s) => !s.runs_per_lane() || own,
        None => a.context == "root" || a.context == "joined" || own,
    }
}

/// The newest completed `name` a reader in `lane` sees, with its stage:
/// the rule `vars_for` and Dispatch's own prompts share.
pub(crate) fn lane_input<'a>(
    t: &'a Ticket,
    p: &Pipeline,
    lane: Option<&str>,
    name: &str,
) -> Option<(&'a str, &'a PathBuf)> {
    t.input_where(name, |a| visible(p, lane, a))
}

/// The newest completed plan a reader in `lane` sees.
pub(crate) fn lane_plan<'a>(
    t: &'a Ticket,
    p: &Pipeline,
    lane: Option<&str>,
) -> Option<&'a PathBuf> {
    lane_input(t, p, lane, "plan").map(|(_, plan)| plan)
}

/// The plans a reader in `lane` sees: its lane's own, or for a reader
/// with none, every lane's (labelled) when the newest plan writer runs
/// per lane, else the newest one.
pub(crate) fn lane_plans<'a>(
    t: &'a Ticket,
    p: &Pipeline,
    lane: Option<&str>,
) -> Vec<(Option<&'a str>, &'a PathBuf)> {
    if lane.is_some() {
        return lane_plan(t, p, lane)
            .map(|plan| vec![(None, plan)])
            .unwrap_or_default();
    }
    lane_files(t, Some(p), "plan")
        .into_iter()
        .map(|(l, _, plan)| (l, plan))
        .collect()
}

/// `name` for a reader with no lane: one file per lane, labelled with
/// it, when its newest writer runs per lane, else the newest one. Each
/// lane's file is the newest in its own context from any stage that runs
/// per lane, so a fixer's notes in one lane leave the others' earlier
/// notes listed. Lanes with none are left out. A lane's refresh notes
/// never stand in for the whole ticket's, as under `visible`.
pub(crate) fn lane_files<'a>(
    t: &'a Ticket,
    p: Option<&Pipeline>,
    name: &str,
) -> Vec<(Option<&'a str>, &'a str, &'a PathBuf)> {
    lane_files_by(t, p, name, false)
        .into_iter()
        .map(|(lane, a, path)| (lane, a.stage.as_str(), path))
        .collect()
}

/// `lane_files` as the document stands, for display, with the attempt
/// that wrote each file: a lane's open review copy stands in for its
/// lane, as `Ticket::shown_where` says.
pub(crate) fn shown_lane_files<'a>(
    t: &'a Ticket,
    p: Option<&Pipeline>,
    name: &str,
) -> Vec<(Option<&'a str>, &'a Attempt, &'a PathBuf)> {
    lane_files_by(t, p, name, true)
}

fn lane_files_by<'a>(
    t: &'a Ticket,
    p: Option<&Pipeline>,
    name: &str,
    shown: bool,
) -> Vec<(Option<&'a str>, &'a Attempt, &'a PathBuf)> {
    // `&dyn Fn` because each call site passes a different closure; a
    // reference to a closure is itself a closure, so it goes straight
    // through to the picker. Keeping only complete attempts narrows
    // `shown_where` to exactly what `input_where` picks.
    let pick = |keep: &dyn Fn(&Attempt) -> bool| {
        t.shown_where(name, |a| {
            (shown || a.state == AttemptState::Complete) && keep(a)
        })
    };
    let Some(p) = p else {
        return pick(&|_| true)
            .map(|(a, path)| vec![(None, a, path)])
            .unwrap_or_default();
    };
    let stage_of = |a: &Attempt| p.stages.iter().find(|s| s.name == a.stage);
    let Some((a, path)) =
        pick(&|a| stage_of(a).is_some() || a.context == "root" || a.context == "joined")
    else {
        return Vec::new();
    };
    if !p
        .stages
        .iter()
        .find(|s| s.name == a.stage)
        .is_some_and(Stage::runs_per_lane)
    {
        return vec![(None, a, path)];
    }
    p.lanes
        .iter()
        .filter_map(|l| t.lanes.iter().find(|x| x.name == l.name))
        .filter_map(|l| {
            pick(&|a| a.context == l.name && stage_of(a).is_none_or(Stage::runs_per_lane))
                .map(|(a, path)| (Some(l.name.as_str()), a, path))
        })
        .collect()
}

/// The plan clause of a refresh rebaser's or a fixer's prompt: the plan
/// a reader in `lane` sees, or nothing.
pub(crate) fn plan_clause(t: &Ticket, p: &Pipeline, lane: Option<&str>) -> String {
    lane_plan(t, p, lane)
        .map(|plan| format!(" (the plan is at {})", plan.display()))
        .unwrap_or_default()
}

/// A human gate's notes lines, each with the file it names: in a lane,
/// the notes it sees; with none, every lane's notes when their newest
/// writer runs per lane.
fn notes_files<'a>(t: &'a Ticket, p: &Pipeline, lane: Option<&str>) -> Vec<(String, &'a PathBuf)> {
    if lane.is_some() {
        return lane_input(t, p, lane, "notes")
            .map(|(stage, notes)| vec![(format!("\nNotes ({stage}): {}", notes.display()), notes)])
            .unwrap_or_default();
    }
    lane_files(t, Some(p), "notes")
        .into_iter()
        .map(|(l, stage, notes)| match l {
            Some(l) => (
                format!("\nNotes ({stage}, {l}): {}", notes.display()),
                notes,
            ),
            None => (format!("\nNotes ({stage}): {}", notes.display()), notes),
        })
        .collect()
}

/// How many `--stat` file rows an inspect question carries.
const STAT_ROWS: usize = 6;

/// `summary` with its `--stat` cut to the first `rows` file rows, a
/// count of the rest and git's totals line; unchanged when it has no
/// totals line or no more than `rows` files. The ticket page's
/// Changes tab lists them all.
fn short_summary(summary: &str, rows: usize) -> String {
    let lines: Vec<&str> = summary.lines().collect();
    let Some((totals, before)) = lines.split_last() else {
        return summary.to_owned();
    };
    // Counting rows back from git's totals line, rather than matching
    // `" | "`, keeps a commit subject with a pipe in the log.
    let files = totals.trim_start().split_once(' ').and_then(|(n, rest)| {
        let changed = rest.starts_with("file changed") || rest.starts_with("files changed");
        n.parse::<usize>().ok().filter(|_| changed)
    });
    let Some(files) = files else {
        return summary.to_owned();
    };
    if files <= rows || before.len() < files {
        return summary.to_owned();
    }
    let (log, stat) = before.split_at(before.len() - files);
    let shown = &stat[..rows];
    let more = format!("\u{2026} and {} more files", files - rows);
    log.iter()
        .chain(shown)
        .copied()
        .chain([more.as_str(), totals])
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first line of a notes file a human gate shows, read from at
/// most `NOTES_PEEK` bytes; `None` for a secret artifact, which
/// Dispatch never reads, or a file that cannot be read.
fn notes_first_line(t: &Ticket, notes: &Path) -> Option<String> {
    use std::io::Read as _;
    let file = readable_notes(t, notes)?;
    let mut bytes = Vec::new();
    std::fs::File::open(&file)
        .ok()?
        .take(NOTES_PEEK)
        .read_to_end(&mut bytes)
        .ok()?;
    first_line(&bytes)
}

/// The file a notes path names, resolved, when Dispatch may read or
/// point an agent at it: `None` for a secret artifact or a path that
/// does not resolve.
pub(crate) fn readable_notes(t: &Ticket, notes: &Path) -> Option<PathBuf> {
    let file = notes.canonicalize().ok()?;
    t.secret_at(&file).is_none().then_some(file)
}

/// How much of a notes file is read for its first line.
const NOTES_PEEK: u64 = 4096;

/// The first line of `bytes` with text on it, as a terminal may show
/// it: every control character (an escape, a carriage return, a tab)
/// made a space so nothing in the file drives the terminal, trimmed,
/// and at most 200 characters. A multi-byte character cut by the read
/// costs one replacement character, never the line.
pub(crate) fn first_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let line = text.split('\n').find(|l| !l.trim().is_empty())?;
    let clean: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let short: String = clean.trim().chars().take(200).collect();
    let short = short.trim_end().to_owned();
    (!short.is_empty()).then_some(short)
}

/// The stage a `rerun` at the human gate `gate` goes back to: the
/// nearest agent stage before it.
fn back_to(p: &Pipeline, gate: usize) -> Option<usize> {
    p.stages
        .iter()
        .take(gate)
        .rposition(|s| s.kind() == StageKind::Agent)
}

/// What a human gate's question says about sending a skipped point back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SendBack {
    /// `rerun` goes to this agent stage, and a code review reads its
    /// work again before the gate.
    Reviewed(String),
    /// `rerun` is offered, but no code review follows where it goes.
    NoReview,
    /// The question does not offer `rerun`.
    NoRerun,
}

/// What a `rerun` offered at the human gate `gate` does for a skipped
/// point. A `held` gate reruns its own stage; any other goes to
/// `back_to`.
fn send_back_at(p: &Pipeline, gate: usize, held: bool) -> SendBack {
    let target = if held { Some(gate) } else { back_to(p, gate) };
    target
        .filter(|&to| {
            p.stages
                .get(to + 1..gate)
                .unwrap_or_default()
                .iter()
                .any(|s| s.kind() == StageKind::Review)
        })
        .map_or(SendBack::NoReview, |to| {
            SendBack::Reviewed(p.stages[to].name.clone())
        })
}

/// Whether a `confirm` gate at `stage` offers `rerun`: the agent stage
/// a send-back returns to stands in the same hold run as the gate for
/// some resource the gate needs. Going back then takes nothing again
/// and releases nothing; the stack the agent worked on is still held.
fn confirm_rerun(p: &Pipeline, stage: usize) -> bool {
    let Some(back_to) = back_to(p, stage) else {
        return false;
    };
    p.stages.get(stage).is_some_and(|s| {
        s.needs.iter().any(|r| {
            let run = p.hold_run_at(r, stage);
            run.is_some() && run == p.hold_run_at(r, back_to)
        })
    })
}

/// What a human gate after a deploy or with services up adds: the
/// commit each earlier gate-only command left (or that it was skipped),
/// and each lane being served. Nothing when there is neither.
fn deployed_and_served(t: &Ticket, p: &Pipeline) -> String {
    let mut lines: Vec<String> = Vec::new();
    for s in p.stages.iter().take(t.stage) {
        if !s.is_command_stage() {
            continue;
        }
        let contexts: std::collections::BTreeSet<&str> = t
            .attempts_of(&s.name)
            .filter(|a| a.state == AttemptState::Complete)
            .map(|a| a.context.as_str())
            .collect();
        for ctx in contexts {
            let head = latest_attempt(t, &s.name, ctx)
                .filter(|a| a.state == AttemptState::Complete)
                .and_then(|a| a.head.as_deref());
            if let Some(head) = head {
                let short: String = head.chars().take(8).collect();
                lines.push(format!("Deployed: {} at {short} ({ctx})", s.name));
            }
        }
        if Runner::skipped(t, s) {
            let named = match &s.context {
                Context::Lane(l) => l.clone(),
                Context::Lanes(ls) => ls.join(", "),
                _ => String::new(),
            };
            lines.push(format!("Deployed: {} skipped (no {named} lane)", s.name));
        }
    }
    lines.extend(
        t.services
            .iter()
            .filter(|x| x.state == ServiceState::Ready)
            .filter_map(|x| Some(format!("Served: {} {}", x.label(), x.url.as_deref()?))),
    );
    if lines.is_empty() {
        return String::new();
    }
    format!("\n{}", lines.join("\n"))
}

/// An operator's guidance, rendered like the stage prompt it opens (it
/// may name the branch, the worktree or an artifact), and the blank line
/// after it; nothing when the operator has none. Refused, as
/// `render_checked` refuses, when it names a decision with no value.
pub(crate) fn guidance_prelude(guidance: &str, vars: &Vars) -> Result<String> {
    let guidance = guidance.trim();
    if guidance.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("{}\n\n", vars.render_checked(guidance)?))
    }
}

/// What a pipeline command of the ticket may write when the pipeline
/// confines its commands: every tree of the ticket, the primary tree
/// (the project's root for one that works in place), `extra` (the
/// attempt or round directory), and the lane's own `writable` paths. A
/// command with no lane (a root-context stage or round) gets the
/// `writable` paths of every lane whose tree is in the set: the
/// ticket's lanes, and a lane at `.`, whose tree is the primary one
/// even before any lane is chosen. `network` is a gate's own override of the policy's.
/// `None` when the pipeline does not confine.
pub(crate) fn confine_for(
    t: &Ticket,
    p: &Pipeline,
    lane: Option<&str>,
    extra: &[&Path],
    network: Option<Network>,
) -> Option<Confine> {
    if !p.policy.confine {
        return None;
    }
    let mut writable: Vec<PathBuf> = Vec::new();
    let mut add = |path: PathBuf| {
        if !writable.contains(&path) {
            writable.push(path);
        }
    };
    for l in &t.lanes {
        add(l.worktree.clone());
    }
    if let Some(tree) = primary_tree(t, p) {
        add(tree);
    }
    for path in extra {
        add(path.to_path_buf());
    }
    let lanes: Vec<&Lane> = match lane {
        Some(l) => p.lane(l).into_iter().collect(),
        None => p
            .lanes
            .iter()
            .filter(|l| l.path == Path::new(".") || t.lanes.iter().any(|r| r.name == l.name))
            .collect(),
    };
    for path in lanes.iter().flat_map(|l| &l.writable) {
        add(path.clone());
    }
    Some(Confine {
        writable,
        network: network.unwrap_or(p.policy.network),
    })
}

/// A command gate's own `network`, read from the gate the stage runs:
/// for a gate given by `like`, the one it names.
pub(crate) fn gate_network(p: &Pipeline, stage: &Stage) -> Option<Network> {
    match p.command_gate(stage) {
        Some(Gate::Command { network, .. }) => *network,
        _ => None,
    }
}

/// What a stage's checks get in their environment: `env_for`'s, and
/// which attempt they check, where, and at which head.
pub(crate) fn checks_env(
    t: &Ticket,
    lane: Option<&str>,
    branch: Option<&str>,
    a: &Attempt,
    cwd: &Path,
    head: &str,
) -> Vec<(String, String)> {
    let mut env = env_for(t, lane, branch);
    env.push(("DISPATCH_STAGE".to_owned(), a.stage.clone()));
    env.push(("DISPATCH_CONTEXT".to_owned(), a.context.clone()));
    env.push(("DISPATCH_TREE".to_owned(), cwd.display().to_string()));
    env.push(("DISPATCH_HEAD".to_owned(), head.to_owned()));
    // The commit the context sits on, as reviewers get it: the lane's,
    // or for the tree that of a lane on the tree's branch.
    let base = match lane {
        Some(l) => t.lanes.iter().find(|x| x.name == l),
        None => t
            .lanes
            .iter()
            .find(|x| !x.removed && branch.is_some_and(|b| b == x.branch)),
    }
    .and_then(|l| l.base_sha.clone());
    if let Some(base) = base {
        env.push(("DISPATCH_BASE".to_owned(), base));
    }
    env
}

/// What a command run for a ticket gets in its environment.
pub(crate) fn env_for(
    t: &Ticket,
    lane: Option<&str>,
    branch: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = vec![("DISPATCH_TICKET".to_owned(), t.id.clone())];
    if let Some(l) = lane {
        env.push(("DISPATCH_LANE".to_owned(), l.to_owned()));
    }
    if let Some(b) = branch {
        env.push(("DISPATCH_BRANCH".to_owned(), b.to_owned()));
    }
    env
}

/// The records a reply made, applied to the ticket by what the request
/// was for. Recovery uses this too, with a reply rebuilt from `find`.
pub fn apply_reply(t: &mut Ticket, ps: &mut ProjectState, intent: &str, reply: &Reply) {
    let made = reply.made();
    let first = |kind: wire::RecordKind| made.iter().find(|m| m.kind == kind).map(|m| m.id.clone());
    match intent {
        "space" => {
            if let Some(id) = first(wire::RecordKind::Space) {
                ps.space = Some(id);
            }
        }
        "set" => {
            if let Some(id) = first(wire::RecordKind::Set) {
                ps.set = Some(id);
            }
        }
        "root-project" => {
            if let Some(id) = first(wire::RecordKind::Project) {
                t.root_project = Some(id);
            }
        }
        "session" | "run" => {
            let Some(op) = t.ledger.iter().rev().find(|o| o.intent == intent) else {
                return;
            };
            let Some((stage, n)) = op.attempt.clone() else {
                return;
            };
            let Some(attempt) = find_attempt_mut(t, &stage, n) else {
                return;
            };
            // Parking and closing wait for every launch to settle before
            // they end an attempt, so a reply finds it starting. Should
            // one find it ended anyway, what was made goes on the process
            // list that both of them kill, and the attempt stays ended.
            let starting = matches!(attempt.state, AttemptState::Starting);
            if intent == "session" {
                if let Some(id) = first(wire::RecordKind::Session) {
                    attempt.session = Some(id.clone());
                    if starting {
                        attempt.state = AttemptState::Running;
                    }
                    t.processes.push(id);
                }
            } else {
                if let Some(id) = first(wire::RecordKind::Run) {
                    attempt.run = Some(id);
                    if starting {
                        attempt.state = AttemptState::Running;
                    }
                }
                for m in made.iter().filter(|m| m.kind == wire::RecordKind::Session) {
                    t.processes.push(m.id.clone());
                }
            }
        }
        // A refused objection opened no round: the revision pushed
        // before the send goes, in the same write as the failure. The
        // port's `NO_ANSWER` is no refusal: the app may still open the
        // round, so the reply is written down as lost, for recovery to
        // ask about.
        REVISE => {
            if !matches!(reply, Reply::Failed { .. }) {
                return;
            }
            let Some(op) = t.ledger.iter_mut().rev().find(|o| o.intent == intent) else {
                return;
            };
            if reply.is_no_answer() {
                op.reply = None;
                op.error = Some(wire::NO_ANSWER.to_owned());
                return;
            }
            let Some((stage, n)) = op.attempt.clone() else {
                return;
            };
            if let Some(attempt) = find_attempt_mut(t, &stage, n) {
                attempt.revisions.pop();
            }
        }
        other => {
            // Older ledgers hold `lane-project:` requests; none is sent now.
            if let Some(lane) = other.strip_prefix("lane-project:")
                && let Some(id) = first(wire::RecordKind::Project)
                && let Some(l) = t.lanes.iter_mut().find(|l| l.name == lane)
            {
                l.project = Some(id);
            }
            if other.starts_with("reviewer:")
                || other.starts_with("implementer:")
                || other == "message"
            {
                crate::review::apply_review_reply(t, other, made);
            }
            if other.starts_with("service:") {
                crate::services::apply_service_reply(t, other, made);
            }
        }
    }
}

/// Whether a decision of this stage, name and attempt is waiting.
fn pending_decision(t: &Ticket, stage: &str, name: &str, attempt: Option<&(String, u32)>) -> bool {
    t.decisions
        .iter()
        .any(|d| d.pending() && d.stage == stage && d.name == name && d.attempt.as_ref() == attempt)
}

/// A read that failed becomes `None` and a warning naming what is left
/// out of the question.
pub(crate) fn left_out<T>(read: Result<T>, what: &str) -> Option<T> {
    read.map_err(|err| log::warn!("{what} is left out of the question: {err:#}"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every decision name Dispatch asks of its own accord, as a literal
    /// or a const at its ask site, is one a template may name.
    #[test]
    fn decisions_holds_every_name_an_ask_site_spells() {
        // The consts an ask site names; one not listed here fails below.
        let consts = [
            ("REFRESH", REFRESH),
            ("RESOLUTION", RESOLUTION),
            ("SERVICE", SERVICE),
            ("STUCK", STUCK),
            ("RELAUNCH", RELAUNCH),
        ];
        let mut seen = BTreeSet::new();
        for (file, text) in [
            ("scheduler.rs", include_str!("scheduler.rs")),
            ("review.rs", include_str!("review.rs")),
            ("recover.rs", include_str!("recover.rs")),
            ("services.rs", include_str!("services.rs")),
        ] {
            let code = text.split("#[cfg(test)]").next().unwrap();
            for rest in code.split("name: \"").skip(1) {
                let Some((name, after)) = rest.split_once('"') else {
                    continue;
                };
                if !after.starts_with(',') {
                    continue;
                }
                assert!(
                    DECISIONS.contains(&name),
                    "{file} asks `{name}`; add it to DECISIONS"
                );
            }
            // A site may name its decision through a const, which the
            // literal scan above cannot see; each const must be listed.
            // `services.rs` builds the `STUCK` ask as `STUCK.to_owned()`.
            for rest in code.split("name: ").skip(1) {
                let end = rest
                    .find(|c: char| !(c.is_ascii_uppercase() || c == '_'))
                    .unwrap_or(rest.len());
                let (ident, after) = rest.split_at(end);
                if ident.is_empty()
                    || !(after.starts_with(',') || after.starts_with(".to_owned(),"))
                {
                    continue;
                }
                let Some((_, name)) = consts.iter().find(|(i, _)| *i == ident) else {
                    panic!("{file} asks the const `{ident}`; add it to this test's table");
                };
                assert!(
                    DECISIONS.contains(name),
                    "{file} asks `{name}`; add it to DECISIONS"
                );
                seen.insert(ident);
            }
        }
        assert_eq!(seen.len(), consts.len(), "{seen:?}");
        assert_eq!(
            DECISIONS
                .iter()
                .filter(|d| **d == STUCK || **d == SERVICE)
                .count(),
            2
        );
    }

    /// Two log lines over `n` stat rows and git's totals line.
    fn stat(n: usize) -> String {
        let mut s = String::from("abc1234 First | with a pipe\ndef5678 Second");
        for i in 1..=n {
            let _ = write!(s, "\n src/f{i:02}.rs | 2 +-");
        }
        let _ = write!(
            s,
            "\n {n} files changed, 120 insertions(+), 92 deletions(-)"
        );
        s
    }

    #[test]
    fn a_long_stat_is_cut_to_six_rows() {
        let out = short_summary(&stat(13), STAT_ROWS);
        assert!(
            out.starts_with("abc1234 First | with a pipe\ndef5678 Second\n"),
            "{out}"
        );
        for i in 1..=6 {
            assert!(out.contains(&format!("src/f{i:02}.rs")), "{out}");
        }
        for i in 7..=13 {
            assert!(!out.contains(&format!("src/f{i:02}.rs")), "{out}");
        }
        assert!(
            out.ends_with(
                "\n\u{2026} and 7 more files\n 13 files changed, 120 insertions(+), 92 deletions(-)"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_short_stat_or_one_without_totals_is_unchanged() {
        for s in [
            stat(6),
            "abc1234 Escape leaves the field\n src/ui/set.rs | 4 +-".to_owned(),
            "abc1234 One\ndef5678 Two".to_owned(),
            String::new(),
        ] {
            assert_eq!(short_summary(&s, STAT_ROWS), s);
        }
    }

    #[test]
    fn a_remedys_completion_names_its_role_and_head() {
        let record = |checks: &str| PullRequestRecord {
            provider: "github".into(),
            repo: "o/r".into(),
            number: 7,
            url: String::new(),
            head: "h".into(),
            checks: checks.into(),
            checked_ms: 0,
            error_since_ms: None,
            merge_commit: None,
            checks_read: Vec::new(),
        };
        let conflicting = record("conflicting");
        let failed = record("failed: ci");
        assert_eq!(
            completion_line(
                "t",
                "merge",
                "repo",
                remedy_role(&conflicting),
                Some("rebased1")
            ),
            "ticket t merge/repo rebaser complete at rebased1"
        );
        assert_eq!(
            completion_line("t", "ready", "repo", remedy_role(&failed), Some("abc")),
            "ticket t ready/repo fixer complete at abc"
        );
        assert_eq!(
            completion_line("t", "merge", "repo", remedy_role(&failed), None),
            "ticket t merge/repo fixer complete"
        );
        assert_eq!(
            completion_line(
                "t",
                "merge",
                "repo",
                remedy_role(&record("merged")),
                Some("x")
            ),
            "ticket t merge/repo complete"
        );
        assert_eq!(
            completion_line("t", "merge", "repo", None, None),
            "ticket t merge/repo complete"
        );
        for checks in ["pending", "passed", "none", "merged"] {
            assert_eq!(remedy_role(&record(checks)), None, "{checks}");
        }
        for checks in [
            "conflicting",
            "failed: ci",
            "pending",
            "passed",
            "none",
            "merged",
        ] {
            let r = record(checks);
            assert_eq!(
                Remedy::Rebase.owns(&r),
                remedy_role(&r) == Some("rebaser"),
                "{checks}"
            );
            assert_eq!(
                Remedy::Fix(Vec::new(), None).owns(&r),
                remedy_role(&r) == Some("fixer"),
                "{checks}"
            );
        }
    }

    #[test]
    fn the_branch_question_names_only_the_moved_contexts() {
        let one = branch_question(
            "dispatch/42-x",
            &[("lane frontend", Path::new("/d/repos/O@frontend"), 1)],
            "dispatch/42-x.closed-19700101",
        );
        assert_eq!(
            one,
            "the branch dispatch/42-x has commits from an earlier ticket: \
             lane frontend, 1 commit, in /d/repos/O@frontend. \
             reuse: cut on it at its head and go on from that work; \
             fresh: rename it to dispatch/42-x.closed-19700101 and cut a new one; \
             park: park the ticket and leave the branch with commits as it is"
        );
        let two = branch_question(
            "dispatch/42-x",
            &[
                ("the tree", Path::new("/d/repos/O"), 2),
                ("lane backend", Path::new("/d/repos/O@backend"), 1),
            ],
            "dispatch/42-x.closed-19700101",
        );
        assert!(
            two.contains("the tree, 2 commits, in /d/repos/O; lane backend, 1 commit,"),
            "{two}"
        );
        assert!(two.ends_with("park: park the ticket and leave the branch with commits as it is"));
    }

    /// A root-context command has no lane of its own, so it gets the
    /// `writable` of every lane whose tree it has; a lane's command gets
    /// only its own.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_root_command_is_confined_with_every_lanes_writable() {
        let p = Pipeline::parse(
            r#"
version = 1

[project]
name = "P"
repo = "git@example.com:o/p.git"
space = "Dispatch · P"

[source]
kind = "github"
repo = "o/p"
label = "dispatch"

[[lanes]]
name = "api"
path = "."
writable = ["/cache/api"]

[[lanes]]
name = "web"
path = "web"
repo = "git@example.com:o/web.git"
writable = ["/cache/web"]

[operators.worker]
kind = "claude"

[[stages]]
name = "work"
operator = "worker"
context = "root"
writes = ["notes"]
prompt = "Write {notes}."

[policy]
confine = true
network = "deny"
"#,
        )
        .unwrap();
        let lane = |name: &str, worktree: &str| LaneRecord {
            name: name.into(),
            worktree: worktree.into(),
            branch: "dispatch/7-x".into(),
            project: None,
            chosen: true,
            setup_done: false,
            base_sha: None,
            refreshed: None,
            pushed: None,
            conflict: None,
            removed: false,
        };
        let t = Ticket {
            version: 0,
            id: "t1".into(),
            project: "P".into(),
            source: SourceSnapshot {
                kind: "github".into(),
                identity: "o/p#7".into(),
                pull_requests: Vec::new(),
                number: Some(7),
                title: "x".into(),
                body: String::new(),
                url: None,
                labels: vec![],
                taken_at_ms: 0,
                taken_by: None,
                key: None,
            },
            pipeline_fingerprint: String::new(),
            pipeline_file: PathBuf::new(),
            lanes: vec![lane("api", "/wt"), lane("web", "/wt/web")],
            tree: Some("/wt".into()),
            stage: 0,
            attempts: vec![],
            decisions: vec![],
            ledger: vec![],
            processes: vec![],
            root_project: None,
            rework: BTreeMap::new(),
            refreshed_stage: None,
            pr_sync_due: false,
            tree_refreshed: None,
            state: TicketState::Active,
            state_by: None,
            close: crate::ticket::CloseProgress::default(),
            restarts: Vec::new(),
            restart: None,
            park_command: None,
            park_held: false,
            entered: Vec::new(),
            holds: Vec::new(),
            services: Vec::new(),
            transcripts: BTreeMap::new(),
            bases: BTreeMap::new(),
            slot_given_up: false,
            slot_wait: None,
            created_ms: 0,
            updated_ms: 0,
        };
        let root = confine_for(&t, &p, None, &[Path::new("/a")], None).unwrap();
        assert_eq!(root.network, Network::Deny);
        assert_eq!(
            root.writable,
            ["/wt", "/wt/web", "/a", "/cache/api", "/cache/web"].map(PathBuf::from)
        );
        // Before the lanes are chosen, the lane at `.` is the root's.
        let unchosen = Ticket {
            lanes: Vec::new(),
            ..t.clone()
        };
        assert_eq!(
            confine_for(&unchosen, &p, None, &[], None)
                .unwrap()
                .writable,
            ["/wt", "/cache/api"].map(PathBuf::from)
        );
        let web = confine_for(&t, &p, Some("web"), &[], Some(Network::Allow)).unwrap();
        assert_eq!(web.network, Network::Allow);
        assert_eq!(
            web.writable,
            ["/wt", "/wt/web", "/cache/web"].map(PathBuf::from)
        );
    }

    /// A pipeline with one stage of each kind: `plan` (agent), `review`
    /// (workflow), `review-code` (code review, the last), `inspect`
    /// (gate-only).
    fn kinds_pipeline() -> Pipeline {
        Pipeline::parse(
            r#"
version = 1

[project]
name = "P"
repo = "git@example.com:o/p.git"
space = "Dispatch · P"

[source]
kind = "github"
repo = "o/p"
label = "dispatch"

[[lanes]]
name = "api"
path = "."

[operators.planner]
kind = "claude"

[operators.implementer]
kind = "claude"

[operators.style]
kind = "claude"

[operators.reviewer]
kind = "codex"
[operators.reviewer.review]
reviewer = "codex"
review_first = "Review {plan}; write to {feedback}; else {no_feedback}"
review_round = "Again {response} {plan} {feedback} {no_feedback}"
respond = "Feedback at {feedback}; edit {plan}; answer at {response}."
respond_to_user = "{text} {plan} {response}"
handoff = "The plan at {plan} is final."
no_feedback = "No further feedback."
cap = 4

[[stages]]
name = "plan"
operator = "planner"
context = "each"
writes = ["plan"]
prompt = "Plan to {plan}."

[[stages]]
name = "review"
review = "reviewer"
context = "each"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "review-code"
context = "each"
reviewers = ["style"]
implementer = "implementer"
gate = { kind = "command", argv = ["sh", "-c", "cargo test"] }

[[stages]]
name = "inspect"
context = "each"
gate = { kind = "human", decision = "inspect" }
"#,
        )
        .unwrap()
    }

    fn bare_ticket() -> Ticket {
        Ticket {
            version: 0,
            id: "t1".into(),
            project: "P".into(),
            source: SourceSnapshot {
                kind: "github".into(),
                identity: "o/p#7".into(),
                pull_requests: Vec::new(),
                number: Some(7),
                title: "x".into(),
                body: String::new(),
                url: None,
                labels: vec![],
                taken_at_ms: 0,
                taken_by: None,
                key: None,
            },
            pipeline_fingerprint: String::new(),
            pipeline_file: PathBuf::new(),
            lanes: vec![LaneRecord {
                name: "api".into(),
                worktree: "/wt".into(),
                branch: "dispatch/7-x".into(),
                project: None,
                chosen: true,
                setup_done: false,
                base_sha: None,
                refreshed: None,
                pushed: None,
                conflict: None,
                removed: false,
            }],
            tree: None,
            stage: 0,
            attempts: vec![],
            decisions: vec![],
            ledger: vec![],
            processes: vec![],
            root_project: None,
            rework: BTreeMap::new(),
            refreshed_stage: None,
            pr_sync_due: false,
            tree_refreshed: None,
            state: TicketState::Parked {
                reason: "parked".into(),
            },
            state_by: None,
            close: crate::ticket::CloseProgress::default(),
            restarts: Vec::new(),
            restart: None,
            park_command: None,
            park_held: false,
            entered: Vec::new(),
            holds: Vec::new(),
            services: Vec::new(),
            transcripts: BTreeMap::new(),
            bases: BTreeMap::new(),
            slot_given_up: false,
            slot_wait: None,
            created_ms: 0,
            updated_ms: 0,
        }
    }

    fn cancelled(stage: &str, n: u32, kind: AttemptKind, reason: &str, at: u64) -> Attempt {
        new_attempt(
            stage,
            n,
            "api",
            kind,
            AttemptState::Cancelled {
                reason: reason.into(),
            },
            BTreeMap::new(),
            at,
        )
    }

    /// What reruns when the log ends every attempt after the park.
    fn rerun_of(t: &Ticket, p: &Pipeline) -> Vec<(String, u32)> {
        let ended = t.attempts.iter().map(|a| (a.stage.clone(), a.n)).collect();
        reruns_on_resume(t, p, "parked", &ended)
            .into_iter()
            .map(|a| (a.stage, a.n))
            .collect()
    }

    #[test]
    fn a_resume_reruns_the_latest_attempts_its_park_cancelled_of_a_stage_that_runs() {
        let p = kinds_pipeline();
        let mut t = bare_ticket();
        t.attempts = vec![
            cancelled("plan", 1, AttemptKind::Agent, "parked", 1),
            cancelled("review", 1, AttemptKind::Workflow, "parked", 1),
            cancelled(
                "review-code",
                1,
                AttemptKind::Review,
                "parked; its checks (t1/review-code/1) were still running after 120s",
                1,
            ),
        ];
        assert_eq!(
            rerun_of(&t, &p),
            [
                ("plan".to_owned(), 1),
                ("review".to_owned(), 1),
                ("review-code".to_owned(), 1)
            ]
        );
        // Another park's reason, one that only starts the same, a
        // failure, a gate-only stage and a rebaser are left to ask.
        let mut other = t.clone();
        other.attempts = vec![
            cancelled("plan", 1, AttemptKind::Agent, "parked by hand", 1),
            cancelled("review", 1, AttemptKind::Workflow, "an earlier park", 1),
            new_attempt(
                "review-code",
                1,
                "api",
                AttemptKind::Review,
                AttemptState::Failed {
                    reason: "parked".into(),
                },
                BTreeMap::new(),
                1,
            ),
            cancelled("inspect", 1, AttemptKind::GateOnly, "parked", 1),
            cancelled(REFRESH, 1, AttemptKind::Agent, "parked", 1),
        ];
        assert!(
            rerun_of(&other, &p).is_empty(),
            "{:?}",
            rerun_of(&other, &p)
        );
        // Only the latest in its context: an earlier cancelled attempt
        // under a later failed one is not rerun.
        let mut earlier = t.clone();
        earlier.attempts = vec![
            cancelled("plan", 1, AttemptKind::Agent, "parked", 1),
            new_attempt(
                "plan",
                2,
                "api",
                AttemptKind::Agent,
                AttemptState::Failed {
                    reason: "gone".into(),
                },
                BTreeMap::new(),
                2,
            ),
        ];
        assert!(rerun_of(&earlier, &p).is_empty());
        // The same reason the log ends before this park's `parking`
        // event: an earlier park's, asked about too.
        assert!(reruns_on_resume(&t, &p, "parked", &BTreeSet::new()).is_empty());
    }

    #[test]
    fn an_attempt_parked_at_its_question_is_asked_about_again() {
        let p = kinds_pipeline();
        let mut t = bare_ticket();
        t.attempts = vec![
            cancelled("review", 1, AttemptKind::Workflow, "parked", 1),
            cancelled("plan", 1, AttemptKind::Agent, "parked", 1),
        ];
        let about = |name: &str, stage: &str, state: DecisionState| Decision {
            id: format!("d-{name}"),
            stage: stage.into(),
            name: name.into(),
            kind: DecisionKind::Permission,
            question: String::new(),
            options: vec![],
            recommendation: None,
            attempt: Some((stage.into(), 1)),
            state,
            made_ms: 1,
            refusals: Vec::new(),
        };
        t.decisions = vec![
            about("finalize", "review", DecisionState::Cancelled),
            about(
                "paused",
                "plan",
                DecisionState::Answered {
                    answer: "park".into(),
                    note: None,
                    by: BY_HAND.into(),
                    at_ms: 1,
                    acted: true,
                },
            ),
        ];
        assert!(rerun_of(&t, &p).is_empty(), "{:?}", rerun_of(&t, &p));
    }

    #[test]
    fn a_resolution_review_is_rerun_only_where_the_loop_still_launches_one() {
        let p = kinds_pipeline();
        let mut t = bare_ticket();
        let moved = Refreshed {
            from: "base0".into(),
            to: "base1".into(),
            commits: true,
            notes: None,
            at_ms: 100,
            // Past `review-code`, the last code review.
            conflict: Some(RefreshConflict {
                before: "head0".into(),
                from: "base0".into(),
                to: "base1".into(),
                commits: vec![],
                stage: 3,
                at_ms: 90,
            }),
            after: Some("head1".into()),
        };
        t.lanes[0].refreshed = Some(moved.clone());
        t.attempts = vec![cancelled(RESOLUTION, 1, AttemptKind::Review, "parked", 150)];
        assert_eq!(rerun_of(&t, &p), [(RESOLUTION.to_owned(), 1)]);
        // The bring-up was pushed since: the resolution is still read.
        let mut pushed = t.clone();
        pushed.lanes[0].pushed = Some(crate::ticket::PushedHead {
            head: "head1".into(),
            at_ms: 100,
        });
        assert_eq!(rerun_of(&pushed, &p), [(RESOLUTION.to_owned(), 1)]);
        // A newer bring-up: the review belongs to the one before it.
        let mut newer = t.clone();
        newer.lanes[0].refreshed = Some(Refreshed {
            at_ms: 200,
            ..moved.clone()
        });
        assert!(rerun_of(&newer, &p).is_empty());
        // A conflict a code review still reads is not the loop's.
        let mut read = t.clone();
        read.lanes[0]
            .refreshed
            .as_mut()
            .unwrap()
            .conflict
            .as_mut()
            .unwrap()
            .stage = 2;
        assert!(rerun_of(&read, &p).is_empty());
    }

    /// Keeps every request it is sent and answers each `launched`.
    #[derive(Clone, Default)]
    struct Recording(std::sync::Arc<std::sync::Mutex<Vec<Request>>>);
    impl crate::port::Port for Recording {
        fn call(&mut self, request: &Request) -> std::io::Result<Reply> {
            self.0.lock().unwrap().push(request.clone());
            Ok(Reply::Launched { made: Vec::new() })
        }
    }

    #[test]
    fn only_a_launch_naming_sets_carries_the_runners_proof() {
        let new = |sets: Vec<String>| Body::SessionNew {
            project: "p".into(),
            name: "n".into(),
            session_kind: wire::SessionKind::Claude,
            cwd: "/r".into(),
            launch: wire::Launch::Shell,
            prompt: None,
            notes: String::new(),
            env: std::collections::BTreeMap::new(),
            env_sets: sets,
            replaces: None,
            dispatch_role: None,
            proof: None,
        };
        let clone = |sets: Vec<String>| Body::SessionClone {
            source: "s".into(),
            name: "n".into(),
            prompt: "p".into(),
            notes: String::new(),
            env_sets: sets,
            dispatch_role: None,
            proof: None,
        };
        let proof_of = |body: &Body| match body {
            Body::SessionNew { proof, .. } | Body::SessionClone { proof, .. } => proof.clone(),
            _ => None,
        };
        for creds in [
            Some(RunnerCredentials {
                record: "runner".into(),
                token: "rt".into(),
            }),
            None,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let port = Recording::default();
            let mut r = Runner::new(
                DataDir::new(dir.path()),
                Box::new(port.clone()),
                Box::new(crate::git::FakeRepo::default()),
            );
            r.credentials.clone_from(&creds);
            let bodies = [
                new(vec!["dev".into()]),
                clone(vec!["dev".into()]),
                new(Vec::new()),
                clone(Vec::new()),
            ];
            for (i, body) in bodies.iter().enumerate() {
                let request = Request::new(format!("o{i}"), body.clone());
                r.call(None, &request).unwrap();
                // The caller's own request, which a ledger keeps, is untouched.
                assert_eq!(proof_of(&request.body), None);
            }
            let sent: Vec<_> = port
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|q| proof_of(&q.body))
                .collect();
            let want = creds.as_ref().map(|_| wire::LaunchProof {
                session: "runner".into(),
                token: "rt".into(),
            });
            assert_eq!(sent, [want.clone(), want, None, None], "{creds:?}");
        }
    }

    struct NoPort;
    impl crate::port::Port for NoPort {
        fn call(&mut self, _: &Request) -> std::io::Result<Reply> {
            Err(std::io::Error::other("no Switchboard in this test"))
        }
    }

    #[test]
    fn a_lost_queue_set_recovered_inside_a_step_is_charged_to_no_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Runner::new(
            DataDir::new(dir.path()),
            Box::new(NoPort),
            Box::new(crate::git::FakeRepo::default()),
        );
        let body = Body::SetNew {
            space: "s".into(),
            name: "Dispatch · P".into(),
        };
        let mut ps = ProjectState {
            name: "P".into(),
            view_op: Some(Operation::new("view-P-1".into(), &body, None, "set", 0)),
            ..ProjectState::default()
        };
        r.health.borrow_mut().current = Some("closing".into());
        assert!(r.transaction(|r| r.recover_view(&mut ps)).is_err());
        let health = r.health.borrow();
        assert_eq!(health.current.as_deref(), Some("closing"));
        assert_eq!(health.port.failures.len(), 1);
        assert_eq!(health.port.failures[0].ticket, None);
    }

    #[test]
    fn a_lock_not_taken_back_refuses_every_later_write_in_its_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let lock = data.root.join("lock");
        let mut r = Runner::new(
            data,
            Box::new(NoPort),
            Box::new(crate::git::FakeRepo::default()),
        );
        let ps = ProjectState {
            name: "P".into(),
            ..ProjectState::default()
        };
        let refused = r.transaction(|r| {
            // A directory where the lock file was: the take after the
            // slow work cannot open it.
            let lost = r.unlocked(|_| {
                std::fs::remove_file(&lock).unwrap();
                std::fs::create_dir(&lock).unwrap();
            });
            assert!(lost.is_err());
            std::fs::remove_dir(&lock).unwrap();
            // The lock could be taken now, but whatever the transaction
            // read before the gap is stale: the save is still refused.
            r.save_project(&ps)
        });
        assert!(format!("{:#}", refused.unwrap_err()).contains("writer lock was lost"),);
        assert!(!crate::store::record_exists(&r.data.project_file("P")));
        r.transaction(|r| r.save_project(&ps)).unwrap();
        assert!(crate::store::record_exists(&r.data.project_file("P")));
    }

    #[test]
    fn only_a_stop_after_the_last_nudge_counts() {
        assert!(!stopped_since(None, None));
        assert!(stopped_since(Some(5), None));
        assert!(!stopped_since(Some(5), Some(9)));
        assert!(!stopped_since(Some(9), Some(9)));
        assert!(stopped_since(Some(12), Some(9)));
    }

    #[test]
    fn the_dirty_reason_counts_its_nudges() {
        assert_eq!(dirty_suffix(0), "");
        assert_eq!(dirty_suffix(1), ", after 1 nudge");
        assert_eq!(dirty_suffix(2), ", after 2 nudges");
    }

    #[test]
    fn a_dirty_stop_is_a_nudge_while_one_is_left_then_the_reason() {
        let nudge = OnDirty::Nudge(2);
        let grace = STOP_IDLE_POLLS;
        assert_eq!(
            dirty_step(nudge, &[], Some(5), 0, true, 9),
            DirtyStep::Nudge {
                at_ms: 9,
                k: 1,
                of: 2
            }
        );
        // A stop Switchboard stamped after the pass began.
        assert_eq!(
            dirty_step(nudge, &[9], Some(20), 0, true, 15),
            DirtyStep::Nudge {
                at_ms: 21,
                k: 2,
                of: 2
            }
        );
        let fail = |s: &str| DirtyStep::Fail(s.into());
        assert_eq!(dirty_step(OnDirty::Ask, &[], Some(5), 0, true, 9), fail(""));
        assert_eq!(
            dirty_step(nudge, &[9, 21], Some(30), 0, true, 40),
            fail(", after 2 nudges")
        );
        assert_eq!(
            dirty_step(nudge, &[9], Some(5), grace, true, 40),
            fail(", after 1 nudge; no stop came after the last nudge")
        );
        assert_eq!(
            dirty_step(nudge, &[9], Some(5), 0, false, 40),
            fail(", after 1 nudge; the session ended with no stop after the last nudge")
        );
        assert_eq!(
            dirty_step(nudge, &[9], Some(12), 0, false, 40),
            fail(", after 1 nudge")
        );
        assert_eq!(
            dirty_step(nudge, &[], Some(5), 0, false, 9),
            fail("; the session had ended, so it was not nudged")
        );
    }

    #[test]
    fn a_nudge_goes_unanswered_at_the_idle_grace_with_no_stop_after_it() {
        let grace = STOP_IDLE_POLLS;
        assert!(!unanswered(None, &[], grace));
        assert!(!unanswered(Some(12), &[9], grace));
        assert!(!unanswered(Some(5), &[9], grace - 1));
        assert!(unanswered(Some(5), &[9], grace));
        assert!(unanswered(None, &[9], grace));
    }

    const PIPELINE: &str = r#"
version = 1

[project]
name = "Orchard"
repo = "git@example.com:example-org/orchard-workspace.git"
space = "Dispatch · Orchard"

[source]
kind = "manual"

[[lanes]]
name = "backend"
path = "orchard-backend"

[[lanes]]
name = "frontend"
path = "orchard-frontend"

[[stages]]
name = "deploy"
context = "lane:backend"
gate = { kind = "command", in = "lane:backend", argv = ["true"] }

[[stages]]
name = "both"
context = ["backend", "frontend"]
gate = { kind = "human", decision = "both" }

[[stages]]
name = "each"
context = "each"
gate = { kind = "human", decision = "each" }
"#;

    fn ticket(chosen: &[&str]) -> Ticket {
        let lane = |name: &str| LaneRecord {
            name: name.into(),
            worktree: PathBuf::from(format!("/wt/t/orchard-{name}")),
            branch: "dispatch/1-x".into(),
            project: None,
            chosen: chosen.contains(&name),
            setup_done: false,
            base_sha: None,
            refreshed: None,
            pushed: None,
            removed: false,
            conflict: None,
        };
        Ticket {
            version: 0,
            id: "t".into(),
            project: "Orchard".into(),
            source: SourceSnapshot {
                kind: "manual".into(),
                identity: "x".into(),
                number: Some(1),
                title: "x".into(),
                body: String::new(),
                url: None,
                labels: vec![],
                taken_at_ms: 0,
                pull_requests: vec![],
                taken_by: None,
                key: None,
            },
            pipeline_fingerprint: String::new(),
            pipeline_file: PathBuf::new(),
            lanes: vec![lane("backend"), lane("frontend")],
            tree: Some("/wt/t".into()),
            stage: 0,
            attempts: vec![],
            decisions: vec![],
            ledger: vec![],
            processes: vec![],
            root_project: None,
            rework: BTreeMap::new(),
            refreshed_stage: None,
            pr_sync_due: false,
            tree_refreshed: None,
            state: TicketState::Active,
            state_by: None,
            close: CloseProgress::default(),
            restarts: vec![],
            restart: None,
            park_command: None,
            park_held: false,
            entered: vec![],
            holds: vec![],
            services: vec![],
            transcripts: BTreeMap::new(),
            bases: BTreeMap::new(),
            slot_given_up: false,
            slot_wait: None,
            created_ms: 0,
            updated_ms: 0,
        }
    }

    /// A runner over a fresh data directory, with nothing behind it.
    fn bare_runner() -> (tempfile::TempDir, Runner) {
        let dir = tempfile::tempdir().unwrap();
        let r = Runner::new(
            DataDir::new(dir.path()),
            Box::new(NoPort),
            Box::new(crate::git::FakeRepo::default()),
        );
        (dir, r)
    }

    fn contexts_of(t: &Ticket, p: &Pipeline, stage: usize) -> Contexts {
        let (_dir, r) = bare_runner();
        let base = r.base_tree(&ProjectState::default(), p);
        Runner::contexts(t, p, &p.stages[stage], &base)
    }

    fn names(t: &Ticket, p: &Pipeline, stage: usize) -> Vec<String> {
        contexts_of(t, p, stage)
            .into_iter()
            .map(|(name, _, _)| name)
            .collect()
    }

    /// `PIPELINE` with its trees under `/w` and `deploy` falling back
    /// to the backend's base.
    fn fallback_pipeline() -> Pipeline {
        let text = PIPELINE
            .replace("[source]", "worktrees = \"/w\"\n\n[source]")
            .replace(
                "argv = [\"true\"] }",
                "argv = [\"true\"] }\nwithout_lane = \"base\"",
            );
        Pipeline::parse(&text).unwrap()
    }

    #[test]
    fn an_unchosen_lane_with_a_fallback_runs_in_the_base_tree() {
        let p = fallback_pipeline();
        let t = ticket(&["frontend"]);
        assert!(!Runner::skipped(&t, &p.stages[0]));
        assert_eq!(
            contexts_of(&t, &p, 0),
            [(
                "backend@base".to_owned(),
                PathBuf::from("/w/base-Orchard/orchard-backend"),
                Some("backend".to_owned())
            )]
        );
        // Chosen, the lane runs in its own tree as before.
        let t = ticket(&["backend"]);
        assert_eq!(names(&t, &p, 0), ["backend"]);
    }

    #[test]
    fn a_recorded_base_tree_wins_over_the_derived_one() {
        let p = fallback_pipeline();
        let t = ticket(&["frontend"]);
        let (_dir, r) = bare_runner();
        let ps = ProjectState {
            name: "Orchard".into(),
            base_tree: Some("/elsewhere".into()),
            ..ProjectState::default()
        };
        let got = Runner::contexts(&t, &p, &p.stages[0], &r.base_tree(&ps, &p));
        assert_eq!(got[0].1, PathBuf::from("/elsewhere/orchard-backend"));
    }

    #[test]
    fn a_lane_context_skips_unchosen_lanes_but_each_still_parks_with_none() {
        let p = Pipeline::parse(PIPELINE).unwrap();
        let t = ticket(&["frontend"]);
        assert!(names(&t, &p, 0).is_empty());
        assert!(
            Runner::skipped(&t, &p.stages[0]),
            "lane:backend, not chosen"
        );
        assert_eq!(names(&t, &p, 1), ["frontend"]);
        assert!(
            !Runner::skipped(&t, &p.stages[1]),
            "one of its lanes is chosen"
        );
        assert_eq!(names(&t, &p, 2), ["frontend"]);
        let t = ticket(&["backend", "frontend"]);
        assert_eq!(names(&t, &p, 0), ["backend"]);
        assert!(!Runner::skipped(&t, &p.stages[0]));
        // `each` with nothing chosen has no context and is not skipped:
        // `contexts_or_park` parks it, as before.
        let t = ticket(&[]);
        assert!(names(&t, &p, 2).is_empty());
        assert!(!Runner::skipped(&t, &p.stages[2]));
        assert!(Runner::skipped(&t, &p.stages[1]));
    }

    #[test]
    fn a_skipped_deploy_reads_as_skipped_with_nothing_served() {
        let p = Pipeline::parse(PIPELINE).unwrap();
        let mut t = ticket(&["frontend"]);
        t.stage = 1;
        assert_eq!(
            deployed_and_served(&t, &p),
            "\nDeployed: deploy skipped (no backend lane)"
        );
        t.stage = 0;
        assert_eq!(deployed_and_served(&t, &p), "", "nothing before it");
    }

    /// Two lanes, `A` and `B`: a root `investigate` and a per-lane
    /// `implement` both write `notes`, a per-lane gate-only `deploy`
    /// records a head, and a per-lane `read` names them.
    fn lanes_pipeline() -> Pipeline {
        crate::pipeline::two_lanes(
            r#"
[[stages]]
name = "investigate"
operator = "agent"
context = "root"
writes = ["notes"]
prompt = "Write {notes}."

[[stages]]
name = "implement"
operator = "agent"
context = "each"
writes = ["notes"]
prompt = "Write {notes}."

[[stages]]
name = "deploy"
context = "each"
gate = { kind = "command", argv = ["make", "deploy"], in = "lane" }

[[stages]]
name = "read"
operator = "agent"
context = "each"
prompt = "Read {inputs.notes} and {inputs.implement.notes} at {inputs.deploy.commit}."
"#,
        )
    }

    /// A ticket at the `read` stage holding `attempts`, each a stage,
    /// a context, and the path it wrote `notes` to.
    fn notes_ticket(attempts: &[(&str, &str, &str)]) -> Ticket {
        let mut t = crate::ticket::blank();
        t.stage = 3;
        for (i, (stage, ctx, path)) in attempts.iter().enumerate() {
            t.attempts.push(new_attempt(
                stage,
                u32::try_from(i).unwrap() + 1,
                ctx,
                AttemptKind::Agent,
                AttemptState::Complete,
                BTreeMap::from([("notes".to_owned(), PathBuf::from(path))]),
                0,
            ));
        }
        t
    }

    /// `lanes_pipeline()` with a root `outline` and a per-lane `plan`,
    /// both writing `plan`, ahead of its stages.
    fn plan_pipeline() -> Pipeline {
        crate::pipeline::two_lanes(
            r#"
[[stages]]
name = "outline"
operator = "agent"
context = "root"
writes = ["plan"]
prompt = "Write {plan}."

[[stages]]
name = "plan"
operator = "agent"
context = "each"
writes = ["plan"]
prompt = "Write {plan}."

[[stages]]
name = "investigate"
operator = "agent"
context = "root"
writes = ["notes"]
prompt = "Write {notes}."

[[stages]]
name = "implement"
operator = "agent"
context = "each"
writes = ["notes"]
prompt = "Write {notes}."
"#,
        )
    }

    /// A ticket holding `attempts` (a stage, a context, the path it
    /// wrote `name` to, oldest first) and lane records cut in `lanes`'s
    /// order.
    fn lanes_ticket(name: &str, attempts: &[(&str, &str, &str)], lanes: &[&str]) -> Ticket {
        let mut t = crate::ticket::blank();
        for (i, (stage, ctx, path)) in attempts.iter().enumerate() {
            t.attempts.push(new_attempt(
                stage,
                u32::try_from(i).unwrap() + 1,
                ctx,
                AttemptKind::Agent,
                AttemptState::Complete,
                BTreeMap::from([(name.to_owned(), PathBuf::from(path))]),
                0,
            ));
        }
        for lane in lanes {
            t.lanes.push(crate::ticket::chosen_lane(lane));
        }
        t
    }

    fn notes_line(t: &Ticket, p: &Pipeline, lane: Option<&str>) -> String {
        notes_files(t, p, lane)
            .into_iter()
            .map(|(line, _)| line)
            .collect()
    }

    fn listed(files: &[(Option<&str>, &str, &PathBuf)]) -> Vec<(Option<String>, String, String)> {
        files
            .iter()
            .map(|(l, s, p)| {
                (
                    l.map(str::to_owned),
                    (*s).to_owned(),
                    p.display().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn a_lanes_plan_clause_names_its_own_lanes_plan() {
        let p = plan_pipeline();
        let t = lanes_ticket(
            "plan",
            &[("plan", "A", "/plan-a.md"), ("plan", "B", "/plan-b.md")],
            &["A", "B"],
        );
        let a = plan_clause(&t, &p, Some("A"));
        assert!(a.contains("/plan-a.md") && !a.contains("/plan-b.md"), "{a}");
        // A joined reader sees neither lane's.
        assert_eq!(plan_clause(&t, &p, None), "");
        let t = lanes_ticket("plan", &[("outline", "root", "/plan.md")], &["A", "B"]);
        for lane in ["A", "B"] {
            assert_eq!(
                plan_clause(&t, &p, Some(lane)),
                " (the plan is at /plan.md)"
            );
        }
    }

    #[test]
    fn a_joined_reader_gets_every_lanes_plan() {
        let p = plan_pipeline();
        let plans = |t: &Ticket, lane: Option<&str>| -> Vec<(Option<String>, String)> {
            lane_plans(t, &p, lane)
                .into_iter()
                .map(|(l, path)| (l.map(str::to_owned), path.display().to_string()))
                .collect()
        };
        let lane = |l: &str, path: &str| (Some(l.to_owned()), path.to_owned());
        let t = lanes_ticket(
            "plan",
            &[("plan", "A", "/plan-a.md"), ("plan", "B", "/plan-b.md")],
            &["A", "B"],
        );
        assert_eq!(
            plans(&t, None),
            [lane("A", "/plan-a.md"), lane("B", "/plan-b.md")]
        );
        assert_eq!(plans(&t, Some("A")), [(None, "/plan-a.md".to_owned())]);
        let t = lanes_ticket("plan", &[("outline", "root", "/plan.md")], &["A", "B"]);
        assert_eq!(plans(&t, None), [(None, "/plan.md".to_owned())]);
        // Lane plans written after a root one stand in for it, as they
        // do on `show` and a root gate.
        let t = lanes_ticket(
            "plan",
            &[
                ("outline", "root", "/plan.md"),
                ("plan", "A", "/plan-a.md"),
                ("plan", "B", "/plan-b.md"),
            ],
            &["A", "B"],
        );
        assert_eq!(
            plans(&t, None),
            [lane("A", "/plan-a.md"), lane("B", "/plan-b.md")]
        );
    }

    #[test]
    fn a_lanes_gate_names_its_own_lanes_notes() {
        let p = plan_pipeline();
        let t = lanes_ticket(
            "notes",
            &[("implement", "A", "/a.md"), ("implement", "B", "/b.md")],
            &["A", "B"],
        );
        assert_eq!(notes_line(&t, &p, Some("A")), "\nNotes (implement): /a.md");
    }

    #[test]
    fn a_notes_first_line_skips_blanks_and_strips_control_characters() {
        assert_eq!(
            first_line(b"\n  \n\tResult: passed\nmore").as_deref(),
            Some("Result: passed")
        );
        assert_eq!(first_line(b""), None);
        assert_eq!(first_line(b" \n\t\r\n  "), None);
        assert_eq!(
            first_line(b"\x1b[31mResult:\rfail").as_deref(),
            Some("[31mResult: fail")
        );
        // A read cut inside a later line's `é` still gives the first.
        let mut cut = b"Result: nothing could be tested\n".to_vec();
        while cut.len() < 4095 {
            cut.push(b'x');
        }
        cut.extend_from_slice(&"é".as_bytes()[..1]);
        assert_eq!(cut.len(), 4096);
        assert_eq!(
            first_line(&cut).as_deref(),
            Some("Result: nothing could be tested")
        );
        let long = "é".repeat(300);
        assert_eq!(first_line(long.as_bytes()), Some("é".repeat(200)));
    }

    /// A pipeline with an agent stage, a confirm gate, and what stands
    /// between them, each stage given `needs` as written.
    fn confirm_pipeline(stages: &str) -> Pipeline {
        crate::pipeline::two_lanes(&format!(
            "[[resources]]\nname = \"stack\"\n\n[[resources]]\nname = \"other\"\n\n{stages}"
        ))
    }

    #[test]
    fn a_confirm_gate_offers_rerun_only_inside_its_agent_stages_hold_run() {
        let agent = |name: &str, needs: &str| {
            format!(
                "[[stages]]\nname = \"{name}\"\noperator = \"agent\"\ncontext = \"root\"\nneeds = [{needs}]\nwrites = [\"notes\"]\nprompt = \"Write {{notes}}.\"\n\n"
            )
        };
        let gate = |name: &str, needs: &str, confirm: bool| {
            format!(
                "[[stages]]\nname = \"{name}\"\nneeds = [{needs}]\ngate = {{ kind = \"human\", decision = \"{name}\", confirm = {confirm} }}\n\n"
            )
        };
        // `try` and `tried` in one run of the stack.
        let p = confirm_pipeline(&format!(
            "{}{}",
            agent("try", "\"stack\""),
            gate("tried", "\"stack\"", true)
        ));
        assert!(confirm_rerun(&p, 1));
        // A `published`-shaped gate needs nothing.
        let p = confirm_pipeline(&format!(
            "{}{}",
            agent("render", "\"stack\""),
            gate("published", "", true)
        ));
        assert!(!confirm_rerun(&p, 1));
        // A gate with no agent stage before it.
        let p = confirm_pipeline(&gate("tried", "\"stack\"", true));
        assert!(!confirm_rerun(&p, 0));
        // The agent stage is in an earlier run of the stack: a stage
        // between holds only something else.
        let p = confirm_pipeline(&format!(
            "{}{}{}",
            agent("try", "\"stack\""),
            gate("look", "\"other\"", false),
            gate("tried", "\"stack\"", true)
        ));
        assert!(!confirm_rerun(&p, 2));
    }

    #[test]
    fn a_rerun_sends_a_point_back_only_where_a_review_follows_its_agent() {
        let agent = |name: &str| {
            format!(
                "[[stages]]\nname = \"{name}\"\noperator = \"agent\"\ncontext = \"root\"\nwrites = [\"notes\"]\nprompt = \"Write {{notes}}.\"\n\n"
            )
        };
        let review = "[[stages]]\nname = \"review-code\"\ncontext = \"joined\"\nreviewers = [\"agent\"]\nimplementer = \"agent\"\ngate = { kind = \"command\", argv = [\"true\"] }\n\n";
        let gate =
            "[[stages]]\nname = \"tried\"\ngate = { kind = \"human\", decision = \"tried\" }\n\n";
        let p = confirm_pipeline(&format!("{}{review}{gate}", agent("build")));
        assert_eq!(
            send_back_at(&p, 2, false),
            SendBack::Reviewed("build".into())
        );
        // A held gate reruns its own stage, whatever stands before it.
        assert_eq!(send_back_at(&p, 2, true), SendBack::NoReview);
        // The nearest agent is the tester, after the review.
        let p = confirm_pipeline(&format!("{}{review}{}{gate}", agent("build"), agent("try")));
        assert_eq!(send_back_at(&p, 3, false), SendBack::NoReview);
        // No agent stage before the gate.
        let p = confirm_pipeline(&format!("{gate}{}", agent("build")));
        assert_eq!(send_back_at(&p, 0, false), SendBack::NoReview);
    }

    #[test]
    fn a_root_gate_lists_every_lanes_notes_after_a_per_lane_writer() {
        let p = plan_pipeline();
        let t = lanes_ticket(
            "notes",
            &[
                ("investigate", "root", "/inv.md"),
                ("implement", "A", "/a.md"),
                ("implement", "B", "/b.md"),
            ],
            &["A", "B"],
        );
        assert_eq!(
            notes_line(&t, &p, None),
            "\nNotes (implement, A): /a.md\nNotes (implement, B): /b.md"
        );
        let t = lanes_ticket("notes", &[("investigate", "root", "/inv.md")], &["A", "B"]);
        assert_eq!(notes_line(&t, &p, None), "\nNotes (investigate): /inv.md");
    }

    #[test]
    fn a_lanes_refresh_notes_stand_in_for_that_lane_only() {
        let p = plan_pipeline();
        let t = lanes_ticket(
            "notes",
            &[
                ("implement", "A", "/a.md"),
                ("implement", "B", "/b.md"),
                (REFRESH, "A", "/refresh-a.md"),
            ],
            &["A", "B"],
        );
        assert_eq!(
            listed(&lane_files(&t, Some(&p), "notes")),
            [
                (Some("A".into()), REFRESH.into(), "/refresh-a.md".into()),
                (Some("B".into()), "implement".into(), "/b.md".into()),
            ]
        );
    }

    #[test]
    fn lane_files_leave_out_a_forgotten_plan_and_keep_pipeline_order() {
        let p = plan_pipeline();
        let mut t = lanes_ticket(
            "plan",
            &[("plan", "A", "/plan-a.md"), ("plan", "B", "/plan-b.md")],
            &["B", "A"],
        );
        assert_eq!(
            listed(&lane_files(&t, Some(&p), "plan")),
            [
                (Some("A".into()), "plan".into(), "/plan-a.md".into()),
                (Some("B".into()), "plan".into(), "/plan-b.md".into()),
            ]
        );
        t.attempts[0].forgotten.insert(
            "plan".into(),
            crate::ticket::Forgotten {
                at_ms: 1,
                why: "closed".into(),
            },
        );
        assert_eq!(
            listed(&lane_files(&t, Some(&p), "plan")),
            [(Some("B".into()), "plan".into(), "/plan-b.md".into())]
        );
        // With no pipeline, the newest one, as before.
        assert_eq!(
            listed(&lane_files(&t, None, "plan")),
            [(None, "plan".into(), "/plan-b.md".into())]
        );
    }

    #[test]
    fn lane_files_keep_a_lanes_older_notes_when_another_lane_has_newer() {
        // A fixer's remedy in lane A records notes under a per-lane stage
        // lane B never ran.
        let p = plan_pipeline();
        let t = lanes_ticket(
            "notes",
            &[
                ("implement", "A", "/impl-a.md"),
                ("implement", "B", "/impl-b.md"),
                ("plan", "A", "/fix-a.md"),
            ],
            &["A", "B"],
        );
        assert_eq!(
            listed(&lane_files(&t, Some(&p), "notes")),
            [
                (Some("A".into()), "plan".into(), "/fix-a.md".into()),
                (Some("B".into()), "implement".into(), "/impl-b.md".into()),
            ]
        );
    }

    fn field(v: &Vars, key: &str) -> Option<String> {
        v.0.get(key).cloned()
    }

    /// A ticket typed in with `take --title`, with `key` or without.
    fn manual_ticket(key: Option<&str>) -> Ticket {
        let mut t = crate::ticket::blank();
        t.id = "9f8e7d6c".into();
        t.source.identity = key.unwrap_or("9f8e7d6c").into();
        t.source.key = key.map(str::to_owned);
        t.source.title = "Fix the thing".into();
        t.source.labels = vec!["lane:B".into()];
        t
    }

    #[test]
    fn a_manual_ticket_hints_the_lanes_it_was_taken_with() {
        let mut manual = lanes_pipeline();
        manual.source = crate::pipeline::Source::Manual;
        let labels = vec!["lane:B".to_owned(), "bug".to_owned(), "lane:A".to_owned()];
        assert_eq!(lane_hints(&manual, &labels), ["B", "A"]);
        // A GitHub pipeline reads only its own hints, never `lane:`.
        assert!(lane_hints(&lanes_pipeline(), &labels).is_empty());
    }

    #[test]
    fn issue_key_is_the_key_the_id_or_nothing() {
        let p = lanes_pipeline();
        let keyed = manual_ticket(Some("ABC-123"));
        assert_eq!(
            field(&vars_for(&keyed, &p, None), "issue.key").as_deref(),
            Some("ABC-123")
        );
        let keyless = manual_ticket(None);
        assert_eq!(
            field(&vars_for(&keyless, &p, None), "issue.key").as_deref(),
            Some("9f8e7d6c")
        );
        let mut issue = crate::ticket::blank();
        issue.source.kind = "github".into();
        issue.source.number = Some(42);
        assert_eq!(
            field(&vars_for(&issue, &p, None), "issue.key").as_deref(),
            Some("")
        );
    }

    #[test]
    fn stage_project_name_and_issue_ref_are_fields_for_every_source() {
        let p = lanes_pipeline();
        let mut issue = crate::ticket::blank();
        issue.source.kind = "github".into();
        issue.source.number = Some(42);
        for (mut t, reference) in [
            (issue, "#42"),
            (manual_ticket(Some("ABC-123")), "ABC-123"),
            (manual_ticket(None), "9f8e7d6c"),
        ] {
            t.stage = 1;
            assert_eq!(
                vars_for(&t, &p, None).render("{project.name} {issue.ref} {stage}"),
                format!("P {reference} implement")
            );
            // The attempt's stage, not the one the ticket is at.
            assert_eq!(
                arg_vars(&t, &p, REFRESH, None, &BTreeMap::new(), None).render("{stage}"),
                REFRESH
            );
        }
    }

    /// `dispatch check` warns of a field that is not in the list, so
    /// every field a launch sets must be in it.
    #[test]
    fn every_field_set_is_one_the_check_knows() {
        let mut p = lanes_pipeline();
        p.stages[3].services = vec!["B".into()];
        let mut t = notes_ticket(&[
            ("investigate", "root", "/root.md"),
            ("implement", "A", "/impl-a.md"),
        ]);
        t.lanes = vec![crate::ticket::chosen_lane("A")];
        let mut deploy = new_attempt(
            "deploy",
            1,
            "A",
            AttemptKind::GateOnly,
            AttemptState::Complete,
            BTreeMap::from([("checks".to_owned(), PathBuf::from("/checks.log"))]),
            0,
        );
        deploy.head = Some("abc".into());
        t.attempts.push(deploy);
        let known = p.known_fields();
        let artifacts = BTreeMap::from([("notes".to_owned(), PathBuf::from("/n.md"))]);
        let mut set = BTreeSet::new();
        for lane in [None, Some("A")] {
            set.extend(
                arg_vars(&t, &p, "read", lane, &artifacts, None)
                    .0
                    .into_keys(),
            );
        }
        for family in [
            "lane",
            "inputs.notes",
            "inputs.implement.notes",
            "inputs.deploy.checks",
            "inputs.deploy.commit",
            "services.B",
        ] {
            assert!(set.contains(family), "the ticket exercises {family}");
        }
        let unknown: Vec<&String> = set.difference(&known).collect();
        assert!(unknown.is_empty(), "{unknown:?}");
    }

    #[test]
    fn operator_args_fill_each_arg_in_place_and_refuse_a_made_up_flag() {
        let mut operator = lanes_pipeline().operators["agent"].clone();
        let mut vars = Vars::default();
        vars.set("issue.title", "one\ntwo\u{1b}[31m\u{2028}three")
            .set("dash", "--dangerously-skip-permissions");
        let mut filled = |args: &[&str]| {
            operator.args = args.iter().map(|a| (*a).to_owned()).collect();
            operator_args("agent", &operator, &vars)
        };
        assert_eq!(
            filled(&["--x", "{issue.title}", "a\nb {nope} {}", "--y={dash}"]).unwrap(),
            [
                "--x",
                "one two [31m three",
                "a\nb {nope} {}",
                "--y=--dangerously-skip-permissions"
            ]
        );
        let refused = filled(&["--model", "{dash}"]).unwrap_err();
        for part in [
            "operator agent",
            "\"{dash}\"",
            "--flag={dash}",
            "dispatch restart",
        ] {
            assert!(refused.contains(part), "{refused}");
        }
        let unset = filled(&["--x={decisions.nope}"]).unwrap_err();
        assert!(unset.contains("{decisions.nope} was not set"), "{unset}");
    }

    #[test]
    fn session_notes_name_a_manual_ticket_by_its_label_not_hash_zero() {
        let keyed = manual_ticket(Some("ABC-123"));
        assert_eq!(
            session_notes(&keyed, "plan", 1, ""),
            "Dispatch ticket 9f8e7d6c · ABC-123 Fix the thing · stage plan attempt 1"
        );
        let keyless = manual_ticket(None);
        assert_eq!(
            session_notes(&keyless, "plan", 2, ""),
            "Dispatch ticket 9f8e7d6c · 9f8e7d6c Fix the thing · stage plan attempt 2"
        );
        let mut issue = crate::ticket::blank();
        issue.source.kind = "github".into();
        issue.source.number = Some(42);
        issue.source.title = "Crash".into();
        assert!(session_notes(&issue, "plan", 1, "").contains(" · #42 Crash · "));
    }

    #[test]
    fn lane_merge_after_is_the_order_sentence_in_an_ordered_lane_and_empty_elsewhere() {
        let mut p = lanes_pipeline();
        p.lanes[1].merge_after = vec!["A".into()];
        p.lanes[1].merge_after_deploy = Some(crate::pipeline::MergeAfterDeploy::Done(true));
        let mut t = notes_ticket(&[]);
        t.lanes = vec![
            crate::ticket::chosen_lane("A"),
            crate::ticket::chosen_lane("B"),
        ];
        let b = vars_for(&t, &p, Some("B"));
        assert_eq!(
            b.render("{lane.merge_after}"),
            "This lane merges after A, once A's base pipeline has finished. Dispatch holds its merge question until then; state the dependency in the first line of your notes."
        );
        for vars in [vars_for(&t, &p, Some("A")), vars_for(&t, &p, None)] {
            assert_eq!(vars.render("[{lane.merge_after}]"), "[]");
        }
        // A lane waited on that the ticket did not choose holds nothing.
        t.lanes.retain(|l| l.name == "B");
        assert_eq!(
            vars_for(&t, &p, Some("B")).render("[{lane.merge_after}]"),
            "[]"
        );
    }

    #[test]
    fn a_merge_question_names_how_the_wait_ended() {
        let mut a = new_attempt(
            "merge",
            1,
            "docs",
            AttemptKind::GateOnly,
            AttemptState::Running,
            BTreeMap::new(),
            0,
        );
        a.pr = Some(PullRequestRecord {
            provider: "github".into(),
            repo: "o/r".into(),
            number: 7,
            url: "https://example.com/pr/7".into(),
            head: "abcdef0123".into(),
            checks: "open".into(),
            checked_ms: 0,
            error_since_ms: None,
            merge_commit: None,
            checks_read: Vec::new(),
        });
        let plain = Released {
            clause: "repo merged as feed1234 and repo's base pipeline passed".into(),
            plain: true,
        };
        assert_eq!(
            merge_question(&a, None, Some(&plain)),
            "merge (docs): PR #7 https://example.com/pr/7 is open at abcdef01; repo merged as feed1234 and repo's base pipeline passed; merge it there. Dispatch resolves this when the provider reports the merge."
        );
        let but = Released {
            clause: "repo's base pipeline failed at Deploy to dev".into(),
            plain: false,
        };
        let q = merge_question(&a, None, Some(&but));
        assert_eq!(
            q,
            "merge (docs): PR #7 https://example.com/pr/7 is open at abcdef01, but repo's base pipeline failed at Deploy to dev; merge only once the base has the change. Dispatch resolves this when the provider reports the merge."
        );
        assert!(!q.contains("merge it there"));
        assert!(merge_question(&a, None, None).contains("; merge it there."));
    }

    /// A root gate `lead` and a per-lane gate `look`, ahead of a reader.
    fn gates_pipeline() -> Pipeline {
        crate::pipeline::two_lanes(
            r#"
[[stages]]
name = "lead"
gate = { kind = "human", decision = "lead" }

[[stages]]
name = "look"
context = "each"
gate = { kind = "human", decision = "look" }

[[stages]]
name = "plan"
operator = "agent"
context = "each"
prompt = "Decided: {decisions.lead} ({decisions.lead.note}); {decisions.look.note}."
"#,
        )
    }

    /// A decision `name` of `stage`'s gate-only attempt `n` in `ctx`,
    /// answered at `at_ms` (never answered for `None`).
    fn decided(
        t: &mut Ticket,
        stage: &str,
        n: u32,
        ctx: &str,
        name: &str,
        answer: Option<(&str, Option<&str>, u64)>,
    ) {
        if !t.attempts.iter().any(|a| a.stage == stage && a.n == n) {
            t.attempts.push(new_attempt(
                stage,
                n,
                ctx,
                AttemptKind::GateOnly,
                AttemptState::Complete,
                BTreeMap::new(),
                0,
            ));
        }
        let mut d = new_decision(
            t,
            Ask {
                stage,
                name,
                kind: DecisionKind::Permission,
                question: "Go?".into(),
                options: &["proceed", "rerun", "park"],
                recommendation: None,
                attempt: Some((stage.to_owned(), n)),
            },
            0,
        );
        if let Some((answer, note, at_ms)) = answer {
            d.state = DecisionState::Answered {
                answer: answer.into(),
                note: note.map(str::to_owned),
                by: "owner".into(),
                at_ms,
                acted: true,
            };
        }
        t.decisions.push(d);
    }

    #[test]
    fn an_unanswered_or_unasked_decision_renders_empty() {
        let p = gates_pipeline();
        let mut t = crate::ticket::blank();
        t.stage = 2;
        decided(&mut t, "lead", 1, "root", "lead", None);
        let vars = vars_for(&t, &p, Some("A"));
        for key in [
            "decisions.lead",
            "decisions.lead.note",
            "decisions.look",
            "decisions.look.note",
        ] {
            assert_eq!(field(&vars, key).as_deref(), Some(""), "{key}");
        }
        // Dispatch's own decisions are set too.
        assert_eq!(field(&vars, "decisions.lanes.note").as_deref(), Some(""));
        let prompt = vars.render(p.stages[2].prompt.as_deref().unwrap());
        assert_eq!(prompt, "Decided:  (); .");
    }

    /// A gate, then an agent stage whose prompt holds `extra`, then a
    /// code review when `review`.
    fn noted_pipeline_with(extra: &str, review: bool) -> Pipeline {
        let review = if review {
            "\n[[stages]]\nname = \"review-code\"\nreviewers = [\"agent\"]\nimplementer = \"agent\"\ngate = { kind = \"command\", like = \"implement\" }\n"
        } else {
            ""
        };
        crate::pipeline::two_lanes(&format!(
            r#"
[[stages]]
name = "lead"
gate = {{ kind = "human", decision = "lead" }}

[[stages]]
name = "implement"
operator = "agent"
prompt = "Implement it. {extra}"
gate = {{ kind = "command", argv = ["true"], in = "lane" }}
{review}"#
        ))
    }

    /// `noted_pipeline_with` and a code review, so a forward note is
    /// accepted.
    fn noted_pipeline(extra: &str) -> Pipeline {
        noted_pipeline_with(extra, true)
    }

    fn implement_prompt(t: &Ticket, p: &Pipeline) -> String {
        stage_prompt(t, p, &p.stages[1], "agent", None, &BTreeMap::new(), None)
            .unwrap()
            .0
    }

    #[test]
    fn a_forward_note_opens_the_next_agent_s_prompt_until_a_newer_answer_replaces_it() {
        let p = noted_pipeline("");
        let mut t = crate::ticket::blank();
        decided(
            &mut t,
            "lead",
            1,
            "root",
            "finalize",
            Some(("finalize", Some("Add a done tap.\n"), 5)),
        );
        let prompt = implement_prompt(&t, &p);
        assert!(
            prompt.starts_with(
                "The owner said, when answering finalize:\n\nAdd a done tap.\n\nImplement it."
            ),
            "{prompt}"
        );
        // A relaunch renders it again from the decisions; a newer answer
        // with no note takes it away.
        assert_eq!(implement_prompt(&t, &p), prompt);
        decided(
            &mut t,
            "lead",
            2,
            "root",
            "finalize",
            Some(("finalize", None, 9)),
        );
        assert!(implement_prompt(&t, &p).starts_with("Implement it."));
        // A `park` or a send-back's note is not forwarded here.
        let mut t = crate::ticket::blank();
        decided(
            &mut t,
            "lead",
            1,
            "root",
            "lead",
            Some(("park", Some("why"), 5)),
        );
        assert!(implement_prompt(&t, &p).starts_with("Implement it."));
    }

    #[test]
    fn a_refused_forward_note_is_never_put_in_a_prompt() {
        // No code review and nothing naming the note: `decide` refuses
        // it, and a note already on the ticket is not delivered either.
        let p = noted_pipeline_with("", false);
        let mut t = crate::ticket::blank();
        decided(
            &mut t,
            "lead",
            1,
            "root",
            "finalize",
            Some(("finalize", Some("Add a done tap."), 5)),
        );
        assert!(implement_prompt(&t, &p).starts_with("Implement it."));
    }

    #[test]
    fn a_stage_that_names_the_note_gets_it_once_where_it_names_it() {
        let p = noted_pipeline("Owner: {decisions.finalize.note}");
        let mut t = crate::ticket::blank();
        decided(
            &mut t,
            "lead",
            1,
            "root",
            "finalize",
            Some(("finalize", Some("Add a done tap."), 5)),
        );
        let prompt = implement_prompt(&t, &p);
        assert_eq!(prompt, "Implement it. Owner: Add a done tap.");
    }

    /// A chosen lane's record, as a test ticket needs it.
    fn chosen_lane(name: &str) -> LaneRecord {
        LaneRecord {
            name: name.into(),
            worktree: PathBuf::from(format!("/wt/{name}")),
            branch: "dispatch/1-x".into(),
            project: None,
            chosen: true,
            setup_done: false,
            base_sha: None,
            refreshed: None,
            pushed: None,
            removed: false,
            conflict: None,
        }
    }

    #[test]
    fn a_per_lane_gate_s_note_opens_a_joined_stage_s_prompt_headed_with_its_lane() {
        let p = crate::pipeline::two_lanes(
            r#"
[[stages]]
name = "inspect"
context = "each"
gate = { kind = "human", decision = "inspect" }

[[stages]]
name = "try"
operator = "agent"
context = "joined"
prompt = "Try it."
"#,
        );
        let mut t = crate::ticket::blank();
        t.lanes = vec![chosen_lane("A"), chosen_lane("B")];
        decided(
            &mut t,
            "inspect",
            1,
            "A",
            "inspect",
            Some(("proceed", Some("Mind the cache."), 5)),
        );
        // The root alone does not see a decision about A's attempt.
        assert!(newest_answers(&t, &p, None).is_empty());
        let prompt = stage_prompt(&t, &p, &p.stages[1], "agent", None, &BTreeMap::new(), None)
            .unwrap()
            .0;
        assert_eq!(
            prompt,
            "The owner said, when answering inspect (A):\n\nMind the cache.\n\nTry it."
        );
    }

    /// Two lanes, a `refresh`-running agent stage, a checks stage and a
    /// merge watch, with a rebaser.
    fn rebased_pipeline() -> Pipeline {
        crate::pipeline::two_lanes(
            r#"
[policy]
rebaser = "agent"

[[stages]]
name = "implement"
operator = "agent"
context = "each"
prompt = "Implement it."

[[stages]]
name = "checks"
context = "each"
gate = { kind = "external", check = "pr-checks" }

[[stages]]
name = "watch"
context = "each"
gate = { kind = "external", check = "pr-merged" }
"#,
        )
    }

    /// A `refresh` question asked at stage `at` about no attempt, as
    /// `ask_refresh` asks it, answered `recheck` with `note` at `at_ms`.
    fn refresh_answered(t: &mut Ticket, at: &str, question: &str, note: &str, at_ms: u64) {
        let mut d = new_decision(
            t,
            Ask {
                stage: at,
                name: REFRESH,
                kind: DecisionKind::Permission,
                question: question.into(),
                options: &["recheck", "park"],
                recommendation: None,
                attempt: None,
            },
            0,
        );
        d.state = DecisionState::Answered {
            answer: "recheck".into(),
            note: Some(note.into()),
            by: "owner".into(),
            at_ms,
            acted: true,
        };
        t.decisions.push(d);
    }

    #[test]
    fn a_merge_recheck_note_reaches_a_rebaser_until_it_is_spent() {
        use Rebaser::{PullRequest, Refresh};
        let p = rebased_pipeline();
        let mut t = crate::ticket::blank();
        t.lanes = vec![chosen_lane("A"), chosen_lane("B")];
        t.stage = 1;
        decided(
            &mut t,
            "watch",
            1,
            "A",
            DEFAULT_MERGE,
            Some(("recheck", Some("Keep both toggles.\n"), 10)),
        );
        let want = "The owner said, when answering merge:\n\nKeep both toggles.\n\n";
        assert_eq!(rebase_notes(&t, &p, Some("A"), Refresh), want);
        assert_eq!(rebase_notes(&t, &p, Some("A"), PullRequest), want);
        // Another lane does not see A's merge question.
        assert_eq!(rebase_notes(&t, &p, Some("B"), Refresh), "");

        // A bring-up after the answer spends it for the refresh's
        // rebaser; the pull request's follows a clean one and still
        // reads it.
        t.lanes[0].refreshed = Some(Refreshed {
            from: "a".into(),
            to: "b".into(),
            commits: true,
            notes: None,
            at_ms: 20,
            conflict: None,
            after: None,
        });
        assert_eq!(rebase_notes(&t, &p, Some("A"), Refresh), "");
        assert_eq!(rebase_notes(&t, &p, Some("A"), PullRequest), want);
        // One from before the answer does not.
        t.lanes[0].refreshed.as_mut().unwrap().at_ms = 5;
        assert_eq!(rebase_notes(&t, &p, Some("A"), Refresh), want);

        // The question asked again spends it for both.
        decided(&mut t, "watch", 2, "A", DEFAULT_MERGE, None);
        assert_eq!(rebase_notes(&t, &p, Some("A"), Refresh), "");
        assert_eq!(rebase_notes(&t, &p, Some("A"), PullRequest), "");

        // A blank note, or a `park`, gives nothing.
        let mut t = crate::ticket::blank();
        t.lanes = vec![chosen_lane("A")];
        decided(
            &mut t,
            "watch",
            1,
            "A",
            DEFAULT_MERGE,
            Some(("recheck", Some("  \n"), 10)),
        );
        assert_eq!(rebase_notes(&t, &p, Some("A"), Refresh), "");
        decided(
            &mut t,
            "watch",
            2,
            "A",
            DEFAULT_MERGE,
            Some(("park", Some("why"), 11)),
        );
        assert_eq!(rebase_notes(&t, &p, Some("A"), PullRequest), "");
    }

    #[test]
    fn a_refresh_recheck_note_carries_its_question_and_is_spent_off_its_stage() {
        use Rebaser::{PullRequest, Refresh};
        let p = rebased_pipeline();
        let mut t = crate::ticket::blank();
        t.lanes = vec![chosen_lane("A"), chosen_lane("B")];
        t.stage = 1;
        refresh_answered(
            &mut t,
            "checks",
            "checks (B): the rebase stops on src/x.rs",
            "Take main's side in x.rs.",
            10,
        );
        let want = "The owner said, when answering refresh:\n\nThe question it answered, which may be about another lane: checks (B): the rebase stops on src/x.rs\n\nTake main's side in x.rs.\n\n";
        // Any lane's rebaser reads it: the question has no lane.
        assert_eq!(rebase_notes(&t, &p, Some("A"), Refresh), want);
        assert_eq!(rebase_notes(&t, &p, Some("B"), Refresh), want);
        assert_eq!(rebase_notes(&t, &p, Some("B"), PullRequest), want);
        // Past the stage it was asked at, the pull request's rebaser does
        // not read it; the refresh's still does until a bring-up.
        t.stage = 2;
        assert_eq!(rebase_notes(&t, &p, Some("B"), PullRequest), "");
        assert_eq!(rebase_notes(&t, &p, Some("B"), Refresh), want);
    }

    #[test]
    fn an_answer_and_its_note_render_as_typed() {
        let p = gates_pipeline();
        let mut t = crate::ticket::blank();
        decided(
            &mut t,
            "lead",
            1,
            "root",
            "lead",
            Some(("proceed", None, 5)),
        );
        let vars = vars_for(&t, &p, None);
        assert_eq!(field(&vars, "decisions.lead").as_deref(), Some("proceed"));
        assert_eq!(field(&vars, "decisions.lead.note").as_deref(), Some(""));
        let mut t = crate::ticket::blank();
        let note = "Keep {inputs.notes} and {decisions.lead} literal.";
        decided(
            &mut t,
            "lead",
            1,
            "root",
            "lead",
            Some(("proceed", Some(note), 5)),
        );
        let vars = vars_for(&t, &p, None);
        assert_eq!(
            vars.render("{decisions.lead.note}"),
            note,
            "a value is not scanned again"
        );
    }

    #[test]
    fn the_newest_answer_wins_and_a_cancelled_one_never_does() {
        let p = gates_pipeline();
        let mut t = crate::ticket::blank();
        decided(
            &mut t,
            "lead",
            1,
            "root",
            "lead",
            Some(("proceed", Some("old"), 5)),
        );
        decided(
            &mut t,
            "lead",
            2,
            "root",
            "lead",
            Some(("proceed", Some("new"), 9)),
        );
        decided(
            &mut t,
            "lead",
            3,
            "root",
            "lead",
            Some(("proceed", Some("gone"), 20)),
        );
        t.decisions.last_mut().unwrap().state = DecisionState::Cancelled;
        decided(&mut t, "lead", 4, "root", "lead", None);
        let vars = vars_for(&t, &p, None);
        assert_eq!(field(&vars, "decisions.lead.note").as_deref(), Some("new"));
        // On a tie the later record wins.
        decided(
            &mut t,
            "lead",
            5,
            "root",
            "lead",
            Some(("proceed", Some("tied"), 9)),
        );
        let vars = vars_for(&t, &p, None);
        assert_eq!(field(&vars, "decisions.lead.note").as_deref(), Some("tied"));
    }

    #[test]
    fn stuck_and_service_render_the_tickets_newest_answer() {
        let p = gates_pipeline();
        let mut t = crate::ticket::blank();
        decided(&mut t, "lead", 1, "root", SERVICE, Some(("wait", None, 5)));
        decided(
            &mut t,
            "lead",
            2,
            "root",
            SERVICE,
            Some(("retry", Some("up now"), 9)),
        );
        decided(
            &mut t,
            "lead",
            3,
            "root",
            STUCK,
            Some(("released", Some("killed it"), 7)),
        );
        let vars = vars_for(&t, &p, None);
        assert_eq!(
            vars.render("{decisions.service} ({decisions.service.note}); {decisions.stuck} ({decisions.stuck.note})"),
            "retry (up now); released (killed it)"
        );
    }

    #[test]
    fn a_lane_reads_its_own_lanes_answer_and_every_lane_the_roots() {
        let p = gates_pipeline();
        let mut t = crate::ticket::blank();
        decided(
            &mut t,
            "lead",
            1,
            "root",
            "lead",
            Some(("proceed", Some("all"), 1)),
        );
        decided(
            &mut t,
            "look",
            2,
            "A",
            "look",
            Some(("proceed", Some("for A"), 2)),
        );
        decided(
            &mut t,
            "look",
            3,
            "B",
            "look",
            Some(("proceed", Some("for B"), 3)),
        );
        for (lane, look) in [(Some("A"), "for A"), (Some("B"), "for B"), (None, "")] {
            let vars = vars_for(&t, &p, lane);
            assert_eq!(
                field(&vars, "decisions.lead.note").as_deref(),
                Some("all"),
                "{lane:?}"
            );
            assert_eq!(
                field(&vars, "decisions.look.note").as_deref(),
                Some(look),
                "{lane:?}"
            );
        }
    }

    #[test]
    fn input_vars_for_both_forms_name_their_own_files() {
        let p = lanes_pipeline();
        let t = notes_ticket(&[
            ("implement", "A", "/impl/a.md"),
            ("investigate", "root", "/inv.md"),
        ]);
        let vars = vars_for(&t, &p, Some("A"));
        let env = input_env(
            &vars,
            "{inputs.notes} {inputs.investigate.notes} {inputs.implement.notes}",
        );
        assert_eq!(
            env,
            BTreeMap::from([
                ("DISPATCH_INPUT_NOTES".to_owned(), "/inv.md".to_owned()),
                (
                    "DISPATCH_INPUT_INVESTIGATE_NOTES".to_owned(),
                    "/inv.md".to_owned()
                ),
                (
                    "DISPATCH_INPUT_IMPLEMENT_NOTES".to_owned(),
                    "/impl/a.md".to_owned()
                ),
            ])
        );
    }

    #[test]
    fn a_lane_reader_gets_its_own_lanes_file_through_both_forms() {
        let p = lanes_pipeline();
        let t = notes_ticket(&[("implement", "A", "/a.md"), ("implement", "B", "/b.md")]);
        for (lane, path) in [("A", "/a.md"), ("B", "/b.md")] {
            let vars = vars_for(&t, &p, Some(lane));
            assert_eq!(
                field(&vars, "inputs.notes").as_deref(),
                Some(path),
                "{lane}"
            );
            assert_eq!(
                field(&vars, "inputs.implement.notes").as_deref(),
                Some(path),
                "{lane}"
            );
        }
    }

    #[test]
    fn a_lane_reader_still_gets_a_one_context_writers_file() {
        let p = lanes_pipeline();
        let t = notes_ticket(&[
            ("investigate", "root", "/inv.md"),
            ("implement", "B", "/b.md"),
        ]);
        let vars = vars_for(&t, &p, Some("A"));
        assert_eq!(field(&vars, "inputs.notes").as_deref(), Some("/inv.md"));
        assert_eq!(
            field(&vars, "inputs.investigate.notes").as_deref(),
            Some("/inv.md")
        );
        assert_eq!(
            field(&vars, "inputs.implement.notes"),
            None,
            "B's is not A's"
        );
        let vars = vars_for(&t, &p, Some("B"));
        assert_eq!(field(&vars, "inputs.notes").as_deref(), Some("/b.md"));
    }

    #[test]
    fn a_lanes_refresh_notes_stay_in_that_lane() {
        let p = lanes_pipeline();
        let t = notes_ticket(&[
            ("investigate", "root", "/inv.md"),
            (REFRESH, "B", "/refresh-b.md"),
        ]);
        let vars = vars_for(&t, &p, Some("A"));
        assert_eq!(field(&vars, "inputs.notes").as_deref(), Some("/inv.md"));
        let vars = vars_for(&t, &p, Some("B"));
        assert_eq!(
            field(&vars, "inputs.notes").as_deref(),
            Some("/refresh-b.md")
        );
    }

    #[test]
    fn an_open_review_copy_reaches_no_prompt_until_the_review_completes() {
        let p = plan_pipeline();
        let mut t = lanes_ticket("plan", &[("outline", "root", "/outline.md")], &["A", "B"]);
        t.attempts.push(new_attempt(
            "review",
            1,
            "root",
            AttemptKind::Workflow,
            AttemptState::Running,
            BTreeMap::from([("plan".to_owned(), PathBuf::from("/review/1/plan.md"))]),
            0,
        ));
        let given = |t: &Ticket| {
            let plans: Vec<PathBuf> = lane_plans(t, &p, None)
                .into_iter()
                .map(|(_, plan)| plan.clone())
                .collect();
            (
                lane_plan(t, &p, Some("A")).cloned(),
                plans,
                field(&vars_for(t, &p, Some("A")), "inputs.plan"),
                plan_clause(t, &p, None),
            )
        };
        let at = |path: &str| {
            (
                Some(PathBuf::from(path)),
                vec![PathBuf::from(path)],
                Some(path.to_owned()),
                format!(" (the plan is at {path})"),
            )
        };
        // Waiting on `finalize`: the planner may still be editing the copy.
        assert_eq!(given(&t), at("/outline.md"));
        assert_eq!(
            shown_lane_files(&t, Some(&p), "plan")[0].2,
            &PathBuf::from("/review/1/plan.md")
        );
        // Finalized: the next stage's prompt follows the reviewed copy.
        t.attempts[1].state = AttemptState::Complete;
        assert_eq!(given(&t), at("/review/1/plan.md"));
    }

    #[test]
    fn a_per_lane_commit_follows_the_readers_lane() {
        let p = lanes_pipeline();
        let mut t = crate::ticket::blank();
        t.stage = 3;
        for (n, lane, head) in [(1, "A", "head-a"), (2, "B", "head-b")] {
            t.attempts.push(Attempt {
                head: Some(head.into()),
                ..new_attempt(
                    "deploy",
                    n,
                    lane,
                    AttemptKind::GateOnly,
                    AttemptState::Complete,
                    BTreeMap::new(),
                    0,
                )
            });
        }
        for (lane, head) in [("A", "head-a"), ("B", "head-b")] {
            let vars = vars_for(&t, &p, Some(lane));
            assert_eq!(field(&vars, "inputs.deploy.commit").as_deref(), Some(head));
        }
    }

    fn pushed_ticket(head: &str, at_ms: u64) -> Ticket {
        let mut t = bare_ticket();
        t.lanes[0].pushed = Some(crate::ticket::PushedHead {
            head: head.into(),
            at_ms,
        });
        t
    }

    #[test]
    fn pushed_at_vouches_only_for_the_trees_head_on_a_pushed_lane() {
        let full = "rebased1aaaabbbbccccddddeeeeffff00001111";
        let t = pushed_ticket(full, 5_000);
        assert_eq!(pushed_at(&t, Some("api"), full), Some(5_000));
        assert_eq!(pushed_at(&t, Some("api"), "rebased1"), Some(5_000));
        assert_eq!(pushed_at(&t, Some("api"), "moved0001"), None);
        assert_eq!(pushed_at(&t, None, full), None);
        assert_eq!(pushed_at(&bare_ticket(), Some("api"), full), None);
    }

    fn open_pr_at(head: &str) -> crate::github::PullRequest {
        crate::github::PullRequest {
            number: 7,
            url: String::new(),
            head: head.into(),
            state: "open".into(),
            mergeable: None,
            branch: String::new(),
            base: String::new(),
            title: String::new(),
            merge_commit: None,
        }
    }

    #[test]
    fn a_reading_of_another_head_waits_out_dispatchs_own_push() {
        let pr = open_pr_at("base0000");
        let judge =
            |pushed| judge_pr(&pr, Some(&Checks::Passed), "rebased1", false, false, pushed).1;
        assert_eq!(judge(Pushed::Lagging), Ok(false));
        assert_eq!(
            judge(Pushed::Overdue),
            Err("Dispatch pushed rebased1 to the branch but PR #7 reports base0000: the provider has not caught up, or the branch moved since; compare the remote with the tree, then answer recheck".into())
        );
        assert_eq!(
            judge(Pushed::No),
            Err("PR #7 is at base0000 but the tree is at rebased1; push the branch, then answer recheck".into())
        );
    }

    #[test]
    fn no_checks_just_after_a_push_waits() {
        let t = pushed_ticket("rebased1", 200_000);
        let a = new_attempt(
            "ready",
            1,
            "api",
            AttemptKind::GateOnly,
            AttemptState::Running,
            BTreeMap::new(),
            1_000,
        );
        let pushed_ms = pushed_at(&t, Some("api"), "rebased1");
        let now = 200_000 + PR_YOUNG_HEAD_MS / 2;
        assert!(!head_young(&t, &a, None, now), "old without the push");
        assert!(head_young(&t, &a, pushed_ms, now));
        assert!(!head_young(&t, &a, pushed_ms, 200_000 + PR_YOUNG_HEAD_MS));
        let pr = open_pr_at("rebased1");
        let (summary, verdict) = judge_pr(
            &pr,
            Some(&Checks::None),
            "rebased1",
            false,
            true,
            Pushed::No,
        );
        assert_eq!(summary, "none");
        assert_eq!(verdict, Ok(false));
    }

    fn found(kind: wire::RecordKind, id: &str, removed: bool) -> wire::Found {
        wire::Found {
            kind,
            id: id.into(),
            removed,
            session: None,
            run: None,
        }
    }

    /// A reviewer or planner gone from a start whose run is still there
    /// says nothing about the run.
    #[test]
    fn a_removed_session_beside_a_present_run_cannot_say() {
        let reply = Reply::Found {
            records: vec![
                found(wire::RecordKind::Run, "r", false),
                found(wire::RecordKind::Session, "rev", true),
                found(wire::RecordKind::Session, "plan", true),
            ],
        };
        assert_eq!(
            run_gone(&reply),
            RunGone::Unknown("the log lists the run as present".into())
        );
    }

    /// A logged start with its sessions but no `Run` record still names
    /// a run the app kept and lost.
    #[test]
    fn a_logged_start_without_its_run_record_was_dropped() {
        let reply = Reply::Found {
            records: vec![found(wire::RecordKind::Session, "rev", false)],
        };
        assert_eq!(run_gone(&reply), RunGone::Dropped);
    }
}
