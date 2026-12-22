//! Orchestration: owns [`AppCore`] and the adapters. Maps effects to
//! adapter calls and feeds results back as actions; polls the host and
//! the event log on a timer; keeps the UI's captions fresh. Rendering
//! lives in [`crate::ui`].

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use switchboard_control as wire;

use crate::adapters::control::{ControlSocket, Incoming};
use crate::adapters::hooks::WakeSocket;
use crate::adapters::remote::{
    self, RemoteIncoming, RemotePort, RemoteReply, RemoteRequest, SubscriberFrame, SubscriberQueue,
};
use crate::adapters::scrollback::scrollback_dir;
use crate::cadence::{self, Cadence, Step};
use crate::content::{
    self, ACTIVITY_BYTES_CAP, ContentJob, ContentKey, ContentVersion, ContentView, ContentWorker,
    ConversationCache, FILE_BYTES_CAP, FIND_HITS, FIND_HITS_CAP, FIND_QUERY_CAP, Observed,
    PAGE_TURNS_CAP, PAGE_TURNS_DEFAULT, PageFrom, Policy, PolicySpec, RUN_LINES_CAP,
    SCREEN_LINES_CAP, SCREEN_SLACK_LINES, Source, TURN_BYTES_CAP, TicketPart, WATCH_CAP,
    WATCH_IDLE, Watch, redact,
};
use crate::core::revision::Fingerprints;
use crate::core::schedules::Outcome as ScheduleOutcome;
use crate::core::{
    Activity, AgentKind, AppAction, AppCore, Clock, Composer, ControlAction, ControlOutcome,
    DISPATCH_POLL, Effect, ProjectId, RECORD_ID_ENV, RECORD_TOKEN_ENV, RecordId, RemoteKeyProblem,
    Resolved, ResumeHandle, SessionKind, SessionRecord, SetsResolved, SpaceId, View, WorkflowId,
    aws_view, file_refs, resolve_sets, shows_auto_mode_dialog, token_hash,
};
use crate::hostwork::{Capture, DIALOG_LINES, Done, HostWork, PaneWrite, Purpose, WriteKind};
use crate::ports::agent::AgentLauncher;
use crate::ports::artifacts::ArtifactFinder;
use crate::ports::control::{OpLine, Operations};
use crate::ports::controller::Controller;
use crate::ports::dispatch::{Body, BuildId, DispatchPort, Reply, Status};
use crate::ports::events::EventSource;
use crate::ports::host::{HostId, HostStatus, ProcessHost, SpawnSpec};
use crate::ports::opener::Opener;
use crate::ports::project_config::ProjectConfigReader;
use crate::ports::remote::{Advertisement, Advertiser, Listen, PairedDevice, RemoteStore, Scope};
use crate::ports::round_files::RoundFiles;
use crate::ports::secrets::{KEYCHAIN_SERVICE, SecretStore};
use crate::ports::store::{Store, StoreError};
use crate::ports::transcript::TranscriptReader;
use crate::ports::updates::CheckOutcome;
use crate::ui::{UiState, prompt_box};

/// The line Claude Code prints in its folder trust question, and how
/// far back in a pane to look for it.
const TRUST_PROMPT_MARK: &str = "trust this folder";
const TRUST_PROMPT_LINES: usize = 20;

/// How often definition files are checked for a change.
const CONFIG_INTERVAL: Duration = Duration::from_secs(5);
/// How often card captions and the session snapshot are refreshed.
const CAPTION_INTERVAL: Duration = Duration::from_secs(2);
/// How long a Codex id discovery keeps looking. Codex writes its rollout
/// file on the first prompt, not at launch, so this is generous; a
/// discovery also ends as soon as the pane is gone.
const DISCOVERY_TIMEOUT: Duration = Duration::from_hours(24);

pub struct Services {
    pub store: Box<dyn Store>,
    /// An `Arc`: the content worker reads panes through the same host.
    pub host: Arc<dyn ProcessHost>,
    pub events: Box<dyn EventSource>,
    pub agents: Box<dyn AgentLauncher>,
    pub opener: Box<dyn Opener>,
    pub transcripts: Arc<dyn TranscriptReader>,
    /// An `Arc`: the content worker resolves policies through it.
    pub secrets: Arc<dyn SecretStore>,
    pub project_config: Box<dyn ProjectConfigReader>,
    /// Standing agents' directories under the data directory.
    pub standing: Box<dyn crate::ports::standing::StandingFiles>,
    /// Standing agents' items files under the data directory.
    pub items: Box<dyn crate::ports::items::StandingItems>,
    /// Standing agents' offer files under the data directory.
    pub owed: Box<dyn crate::ports::owed::OwedOffers>,
    pub round_files: Box<dyn RoundFiles>,
    /// A branch's commits and files over its base, for the ticket page.
    /// An `Arc` rather than a `Box`: the page hands a clone to the thread
    /// that reads git while `Services` stays borrowed by the frame.
    pub changes: std::sync::Arc<dyn crate::ports::changes::BranchChanges>,
    /// A working copy against its base, for the files a session edited,
    /// read on the content worker.
    pub working: std::sync::Arc<dyn crate::ports::changes::WorkingChanges>,
    pub artifacts: Box<dyn ArtifactFinder>,
    /// The hand controller (a nunchuk over serial); a fake in tests.
    pub controller: Box<dyn Controller>,
    /// The control port's operations log.
    pub operations: Box<dyn Operations>,
    /// The remote port's identity and device files.
    pub remote: Box<dyn RemoteStore>,
    /// Bonjour, for the remote port while it is on the local network.
    pub advertiser: Box<dyn Advertiser>,
    /// Where the app's own updates come from. An `Arc`: the check and
    /// the download run on threads of their own.
    pub updates: Arc<dyn crate::ports::updates::UpdateSource>,
    /// Dispatch's port: tickets as views, decisions answered. The app
    /// takes it into a worker of its own when it starts, so it is
    /// `None` after `SwitchboardApp::with_services`; `None` before it
    /// means the app runs without Dispatch.
    pub dispatch: Option<Box<dyn DispatchPort>>,
    /// The hook helper's wake-up socket; `None` in tests.
    pub wake: Option<WakeSocket>,
    /// `paired-hosts.json`: the hosts this Mac paired with.
    pub paired_hosts: Box<dyn crate::ports::paired_hosts::HostStore>,
    /// The connections to paired hosts, for ticket waits on them.
    pub host_link: Box<dyn crate::ports::paired_hosts::HostLink>,
    /// Pictures of a ticket's evidence, for the tickets side pane.
    pub evidence: Box<dyn crate::ports::evidence::EvidenceReader>,
}

/// The environment sessions of `pid` get: global variables, the
/// project's `.env` files when it opted in, then its own variables;
/// secrets read from the store. Also what `.env.example` asks for.
#[must_use]
pub fn resolve_project_env(core: &AppCore, services: &Services, pid: ProjectId) -> Resolved {
    let lookup = |account: &str| services.secrets.get(account).ok().flatten();
    resolve_project_env_with(core, pid, &lookup)
}

/// The project's environment with no secret read from the store: every
/// name and its `secret` flag, and no secret value.
fn resolve_project_names(core: &AppCore, pid: ProjectId) -> Resolved {
    resolve_project_env_with(core, pid, &|_| None)
}

fn resolve_project_env_with(
    core: &AppCore,
    pid: ProjectId,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Resolved {
    let Some(project) = core.workspace(pid).map(|w| &w.project) else {
        return Resolved::default();
    };
    let mut dotenv = Vec::new();
    if project.env.load_dotenv {
        for file in project.env.files() {
            match std::fs::read_to_string(project.root.join(&file)) {
                Ok(text) => dotenv.push((file, crate::adapters::dotenv::parse(&text))),
                Err(e) => log::warn!("{file} in {}: {e}", project.root.display()),
            }
        }
    }
    let example = std::fs::read_to_string(project.root.join(".env.example"))
        .map(|t| crate::adapters::dotenv::names(&t))
        .unwrap_or_default();
    crate::core::env::resolve(
        &core.settings().env,
        pid,
        &project.env,
        &dotenv,
        &example,
        lookup,
    )
}

/// A Codex launch waiting for its rollout file.
struct Discovery {
    id: RecordId,
    kind: AgentKind,
    cwd: PathBuf,
    since: SystemTime,
    deadline: Instant,
}

/// Whether the root window is drawn: eframe skips `ui` while it is
/// occluded or minimized and calls only `logic`.
#[derive(Default)]
struct Shown {
    /// Whether `ui` ran since the last `logic`.
    ui_ran: bool,
    /// Whether the last `logic` saw the window visible.
    last_visible: bool,
}

pub struct SwitchboardApp {
    core: AppCore,
    services: Services,
    started: Instant,
    /// When the tick and polls last ran; `None` until `start`, so UI
    /// tests, which never call it, never poll or badge.
    cadence: Option<Cadence>,
    shown: Shown,
    /// When Dispatch was last asked for its status.
    last_dispatch: Option<Instant>,
    /// The Dispatch port on a thread of its own when it may block.
    dispatch_port: DispatchWorker,
    /// The waiting count last put on the Dock badge and sent to the
    /// controller.
    badge: Option<usize>,
    last_caption: Option<Instant>,
    discoveries: Vec<Discovery>,
    /// Definition file mtimes as last seen, per project, so the poll
    /// re-reads only a changed file.
    config_seen: HashMap<ProjectId, Option<SystemTime>>,
    /// What the last poll of each standing agent's directory saw, so
    /// only a change is dispatched.
    standing_seen: HashMap<RecordId, crate::ports::standing::StandingState>,
    last_config: Option<Instant>,
    /// Parsed transcripts with the version each was read at, for the
    /// views and a remote port alike.
    pub conversations: ConversationCache,
    /// Transient state owned by the UI (dialog drafts, embedded terminals).
    /// Nothing in here is persisted or read by the core.
    pub ui_state: UiState,
    /// When set, every dispatched action is also appended to `dispatched`.
    /// UI tests use this to assert what a click did.
    pub record_actions: bool,
    pub dispatched: Vec<AppAction>,
    /// The control port, once `listen` bound it.
    control: Option<ControlSocket>,
    /// The remote port's listener while it is bound, and how to wake
    /// the frame when a request arrives (kept so a change of address
    /// can rebind). `remote_bound` is what the listener was bound with.
    remote: Option<RemotePort>,
    remote_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    remote_bound: Option<Listen>,
    /// `SWITCHBOARD_REMOTE_PORT`: a port in place of the identity's, so
    /// two instances can run on one machine; `0` picks a free one.
    remote_port_override: Option<u16>,
    /// The home directory `project.add` from a device is held under;
    /// the user's own unless a test sets one.
    remote_home: Option<PathBuf>,
    /// The owner-channel message each device op made, by device and op.
    asks_by_op: HashMap<String, dispatch_control::AskView>,
    /// The keys of `asks_by_op`, oldest first, so the oldest goes when
    /// the map is full.
    ask_op_order: VecDeque<String>,
    /// The remote port's refusals since the last summary line. In a
    /// `RefCell` because `refuse` takes `&self` at every call site;
    /// the frame is one thread and `count_refusal` and
    /// `flush_refusals` are the only borrowers, each for one call.
    refusals: RefCell<RefusalSummary>,
    /// This run's epoch and the revision counter every remote reply
    /// carries; the counter moves once per pass whose read-model diff
    /// found a change.
    epoch: uuid::Uuid,
    revision: u64,
    /// The read models as the last diff pass saw them, and whether a
    /// dispatch since then makes another pass worth taking.
    fingerprints: Option<Fingerprints>,
    dirty: bool,
    /// A device's read of a ticket or owner-channel call, answered when
    /// Dispatch answers the call it became (the port's thread brings the
    /// reply on a later frame); one too old is dropped, the connection
    /// having given up by then.
    ticket_replies: Vec<TicketReply>,
    /// The ticket commands sent to Dispatch and not yet answered, oldest
    /// first, the Mac's own included.
    ticket_calls: Vec<TicketCall>,
    /// The device whose ticket command is being dispatched, taken by the
    /// effect that sends the call.
    ticket_claim: Option<(uuid::Uuid, mpsc::SyncSender<RemoteReply>)>,
    /// Each session's draft as last broadcast, so a device holding a
    /// draft hears when the editor under it moves.
    draft_marks: HashMap<RecordId, u64>,
    last_draft_pass: Option<Instant>,
    /// The devices subscribed to events, each with its connection's
    /// queue; a revocation drops the device's entry and so its socket.
    subscribers: Vec<Subscriber>,
    /// The content worker, started with the port, and what it reports.
    content: Option<ContentWorker>,
    observed: Option<mpsc::Receiver<Observed>>,
    /// The version last served per content key, and the keys devices
    /// watch or read lately, with who asked and when each was read.
    versions: std::collections::HashMap<ContentKey, ContentVersion>,
    watches: std::collections::HashMap<ContentKey, Watch>,
    watch_dirty: bool,
    last_watch_sweep: Option<Instant>,
    /// Counts the saves and secret changes, which may have moved a
    /// policy: part of every policy spec, so the worker resolves again.
    policy_epoch: u64,
    /// File diffs being read on threads of their own.
    diff_reads: DiffReads,
    /// Host polls and pane writes on their worker threads.
    host_work: HostWork,
    /// Moves whenever the frame changes the host itself. A list asked for
    /// under an older value may not show that change, and a pane it omits
    /// would read as gone, so it is dropped rather than applied.
    host_gen: u64,
    /// The helper commands' directory, put on every agent session's
    /// `PATH`; `None` when it could not be written. Set once at startup.
    pub helper_dir: Option<PathBuf>,
    /// Transcripts being read on threads of their own.
    conversation_reads: ConversationReads,
    /// What the update threads answer, each one an action for the
    /// next frame.
    update_results: UpdateResults,
    /// The staged bundle whose swap helper is waiting for this process
    /// to exit; the next frame closes the window.
    pending_update: Option<PathBuf>,
}

struct UpdateResults {
    tx: std::sync::mpsc::Sender<AppAction>,
    rx: std::sync::mpsc::Receiver<AppAction>,
}

impl Default for UpdateResults {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self { tx, rx }
    }
}

/// One WebSocket subscriber as the frame holds it.
struct Subscriber {
    id: u64,
    queue: SubscriberQueue,
    device: uuid::Uuid,
    /// Subscribed with `scope=all`: told about Dispatch's worker
    /// records too, which a plain subscriber never hears of.
    all: bool,
}

/// The records Dispatch made for its own use, as `scope=all` alone
/// lists them: a ticket's project with everything in it, and a worker
/// session in any project (`wire::is_dispatch_worker_op`).
#[derive(Default)]
struct WorkerRecords {
    projects: HashSet<String>,
    sessions: HashSet<String>,
}

impl WorkerRecords {
    /// Whether a frame about `resource` is for `scope=all` only.
    fn covers(&self, resource: &crate::core::revision::Resource) -> bool {
        use crate::core::revision::ResourceKind as K;
        match resource.kind {
            K::Project | K::Sessions => self.projects.contains(&resource.id),
            K::Session | K::Runs => self.sessions.contains(&resource.id),
            K::Space | K::Set | K::Projects | K::Spaces | K::Sets | K::Waiting | K::Tickets => {
                false
            }
        }
    }
}

/// Who a control request came from, decided by the channel it arrived
/// on and never by anything in it: a line on `control.sock` is a tool's,
/// even one from a pane holding its launch token, and a request the
/// remote port authenticated is the owner's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Tool,
    Owner,
}

/// How a remote request was answered: now, or later through the reply
/// channel it was handed, by the content worker or by Dispatch's
/// answer to a ticket command.
enum Served {
    Now(RemoteReply),
    Deferred,
}

/// Who started a ticket command.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallOrigin {
    Mac,
    Device(uuid::Uuid),
}

/// How many answer timeouts a call stays on the books for a reply that
/// never comes, so a stuck port cannot grow the list without end.
const TICKET_CALL_KEEP: u32 = 20;

/// A decide, resume, close or park sent to Dispatch and not yet
/// answered. It is recorded before the call is sent and leaves with the
/// call's own reply, a transport error included. After `ANSWER_TIMEOUT`
/// it stops refusing or taking other commands but stays, so its late
/// reply cannot be taken for a newer call's.
struct TicketCall {
    call: Body,
    origin: CallOrigin,
    /// The requests this call answers: the first one's and each repeat
    /// of it. Empty for a command started on the Mac.
    waiters: Vec<mpsc::SyncSender<RemoteReply>>,
    started: Instant,
}

impl TicketCall {
    /// Whether the call still takes repeats and refuses any other on its
    /// key. Once it does not, its reply is still its own, though nobody
    /// waits for it.
    fn in_flight(&self) -> bool {
        self.started.elapsed() < remote::ANSWER_TIMEOUT
    }
}

/// What a ticket command acts on, so two on one key conflict: a decide's
/// ticket and decision, or the ticket alone for a resume, close or park.
/// `None` for any other call.
fn ticket_call_key(call: &Body) -> Option<(&str, Option<&str>)> {
    match call {
        Body::Decide {
            ticket, decision, ..
        } => Some((ticket, Some(decision))),
        Body::Resume { ticket } | Body::Close { ticket, .. } | Body::Park { ticket, .. } => {
            Some((ticket, None))
        }
        _ => None,
    }
}

/// A read or an owner-channel call a device sent, waiting on Dispatch's
/// answer: the call it became, and where the answer goes.
struct TicketReply {
    call: Body,
    reply: mpsc::SyncSender<RemoteReply>,
    asked: Instant,
    /// The device's op for an owner-channel message, kept with the
    /// answer so a repeat after a lost reply asks nothing twice.
    op: Option<String>,
}

/// The remote port's refusals counted per cause (the refusal code, or
/// `rate_limited`) and logged as one line a minute per cause, so a
/// host on the network that keeps knocking writes a line a minute, not
/// one per knock. Times are the frame clock's monotonic ones.
#[derive(Debug, Default)]
struct RefusalSummary {
    counts: BTreeMap<String, u64>,
    since: Option<Duration>,
}

impl RefusalSummary {
    const EVERY: Duration = Duration::from_mins(1);

    fn count(&mut self, cause: &str, n: u64, now: Duration) {
        if n == 0 {
            return;
        }
        *self.counts.entry(cause.to_owned()).or_insert(0) += n;
        self.since.get_or_insert(now);
    }

    /// One line per cause once a minute has passed since the first
    /// count, and a fresh start; nothing before then.
    fn flush(&mut self, now: Duration) -> Vec<String> {
        if self
            .since
            .is_none_or(|since| now.saturating_sub(since) < Self::EVERY)
        {
            return Vec::new();
        }
        self.since = None;
        std::mem::take(&mut self.counts)
            .into_iter()
            .map(|(cause, n)| format!("remote: {n} refused {cause} in the last minute"))
            .collect()
    }
}

/// The threads reading file diffs: each sends one answer, as the
/// action that delivers it, and `out` counts the ones not yet drained.
struct DiffReads {
    tx: std::sync::mpsc::Sender<AppAction>,
    rx: std::sync::mpsc::Receiver<AppAction>,
    out: usize,
}

impl Default for DiffReads {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self { tx, rx, out: 0 }
    }
}

/// What a transcript read's thread answers. `modified` was taken before
/// the read, so a file that grew during it is read again on the next
/// refresh.
struct ConversationDone {
    id: RecordId,
    handle: ResumeHandle,
    modified: Option<SystemTime>,
    result: Result<crate::ports::transcript::Conversation, String>,
}

/// The threads reading transcripts: each sends one answer, and the
/// cache's `is_reading` says which are not yet drained.
struct ConversationReads {
    tx: std::sync::mpsc::Sender<ConversationDone>,
    rx: std::sync::mpsc::Receiver<ConversationDone>,
    /// A read answered since the last `logic`, which asks for one more
    /// frame: egui moves a stuck-to-end scroll offset only after the
    /// content is drawn and requests no repaint for it, so the new end
    /// would otherwise wait for the next poll. A flag, because
    /// `await_conversations` lands reads with no `Context` at hand.
    landed: bool,
}

impl Default for ConversationReads {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            tx,
            rx,
            landed: false,
        }
    }
}

/// Turn an adapter failure into the notice the user sees; the log keeps
/// the same line. `what` names the attempt, e.g. "kill s-1".
fn failed<E: std::fmt::Display, W: Into<String>>(
    result: Result<(), E>,
    what: impl FnOnce() -> W,
) -> Option<AppAction> {
    let e = result.err()?;
    let text = format!("{} failed: {e}", what().into());
    log::warn!("{text}");
    Some(AppAction::Failed(text))
}

/// Whether a session has a Prompt Box editor: only an agent's does.
fn has_prompt(record: &SessionRecord) -> bool {
    matches!(record.kind, SessionKind::Agent(_))
}

impl SwitchboardApp {
    /// Creates the app with the given adapters. Real ones are assembled in
    /// `main.rs`, which then calls [`Self::start`]; tests pass fakes and
    /// seed the core instead.
    #[must_use]
    pub fn with_services(mut services: Services) -> Self {
        // `take` moves the boxed port out and leaves `None`, so the
        // worker owns the only handle to it.
        let dispatch_port = DispatchWorker::new(services.dispatch.take());
        let host_work = HostWork::new(&services.host);
        Self {
            core: AppCore::new(),
            services,
            dispatch_port,
            started: Instant::now(),
            cadence: None,
            shown: Shown::default(),
            last_dispatch: None,
            badge: None,
            last_caption: None,
            discoveries: Vec::new(),
            config_seen: HashMap::new(),
            standing_seen: HashMap::new(),
            last_config: None,
            conversations: ConversationCache::default(),
            ui_state: UiState::default(),
            record_actions: false,
            dispatched: Vec::new(),
            control: None,
            remote: None,
            remote_wake: None,
            remote_bound: None,
            remote_port_override: None,
            remote_home: None,
            asks_by_op: HashMap::new(),
            ask_op_order: VecDeque::new(),
            refusals: RefCell::new(RefusalSummary::default()),
            epoch: uuid::Uuid::new_v4(),
            revision: 0,
            fingerprints: None,
            dirty: false,
            ticket_replies: Vec::new(),
            ticket_calls: Vec::new(),
            ticket_claim: None,
            draft_marks: HashMap::new(),
            last_draft_pass: None,
            subscribers: Vec::new(),
            content: None,
            observed: None,
            versions: std::collections::HashMap::new(),
            watches: std::collections::HashMap::new(),
            watch_dirty: false,
            last_watch_sweep: None,
            policy_epoch: 0,
            diff_reads: DiffReads::default(),
            host_work,
            host_gen: 0,
            helper_dir: None,
            conversation_reads: ConversationReads::default(),
            update_results: UpdateResults::default(),
            pending_update: None,
        }
    }

    /// Startup: probe the host, take the store lock, load records, then
    /// list the host so the core reconciles. Never launches an agent.
    pub fn start(&mut self) {
        if let Err(e) = self.services.host.probe() {
            log::warn!("host unavailable: {e}");
            self.dispatch(AppAction::HostUnavailable(Some(e)));
        }
        let loaded = match self.services.store.lock() {
            Ok(true) => self.services.store.load_all(),
            Ok(false) => Err(StoreError::Locked),
            Err(e) => Err(e),
        };
        self.dispatch(AppAction::StoreLoaded(loaded));
        self.ask_for_an_outlived_server();
        self.load_identity();
        self.dispatch(AppAction::DispatchConfigured {
            command: self.dispatch_port.command.clone(),
            data_dir: self.dispatch_port.data_dir.clone(),
            switchboard_data_dir: self.services.store.data_dir(),
        });
        self.cadence = Some(Cadence::started(Instant::now()));
        self.poll_events();
        // On this thread, before the first frame: `rearm_discoveries`
        // reads the running sessions the list reconciles.
        match self.services.host.list() {
            Ok(list) => self.host_listed(list, HashMap::new()),
            Err(e) => log::warn!("host list failed: {e}"),
        }
        self.rearm_discoveries();
    }

    /// Turn on the local network watch for the tmux server on `socket`:
    /// `start` then asks whether a server is already up. `main.rs` turns
    /// it on for macOS, where Local Network privacy exists; tests turn it
    /// on themselves.
    pub fn watch_local_network(&mut self, socket: &str) {
        self.core.watch_local_network(socket);
    }

    /// Before anything can spawn: a server that is already up was started
    /// by an earlier instance, so programs under it may have lost local
    /// network access. A failed query says nothing.
    fn ask_for_an_outlived_server(&mut self) {
        if !self.core.lan_watch() {
            return;
        }
        match self.services.host.server_pid() {
            Ok(Some(pid)) => {
                log::info!("tmux server {pid} was running before this start");
                self.dispatch(AppAction::HostServerOutlived(pid));
            }
            Ok(None) => {}
            Err(e) => log::warn!("tmux server pid: {e}"),
        }
    }

    /// A running Codex pane whose record has no resume handle yet (the
    /// app was restarted, or the id appeared late) keeps being looked for.
    fn rearm_discoveries(&mut self) {
        let pending: Vec<(RecordId, PathBuf, SystemTime)> = self
            .core
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|r| {
                matches!(r.kind, SessionKind::Agent(AgentKind::Codex)) && r.resume.is_none()
            })
            .filter(|r| self.core.is_running(r.id))
            .map(|r| (r.id, r.cwd.clone(), r.created))
            .collect();
        for (id, cwd, since) in pending {
            log::info!("re-arming Codex id discovery for {}", id.host_name());
            self.discoveries.push(Discovery {
                id,
                kind: AgentKind::Codex,
                cwd,
                since,
                deadline: Instant::now() + DISCOVERY_TIMEOUT,
            });
        }
    }

    #[must_use]
    pub fn core(&self) -> &AppCore {
        &self.core
    }

    /// See [`AppCore::seed`]; tests only.
    pub fn core_mut_for_seeding(&mut self) -> &mut AppCore {
        &mut self.core
    }

    #[must_use]
    pub fn services(&self) -> &Services {
        &self.services
    }

    fn clock(&self) -> Clock {
        Clock {
            mono: self.started.elapsed(),
            wall: SystemTime::now(),
        }
    }

    /// The single entry point for every user, worker, or timer action.
    pub fn dispatch(&mut self, action: AppAction) {
        if self.record_actions {
            self.dispatched.push(action.clone());
        }
        // Every route that sends a message reaches the end of it: forget
        // that any window drew the session, so each one that draws its
        // conversation next opens it afresh, at the end.
        if let AppAction::SendMessage { id, .. } = &action {
            self.ui_state
                .conversation_now
                .retain(|(_, shown)| shown != id);
        }
        let view_before = self.core.view();
        self.dispatch_inner(action);
        // Coming to a session is when its copy has to be right, not up
        // to one caption interval later.
        if let View::Session(id) = self.core.view()
            && view_before != View::Session(id)
        {
            self.refresh_conversation(id);
        }
        self.diff_pass();
        self.sweep_watches();
    }

    /// Tell the core how wide the working-set view is. Not recorded: it
    /// is a measurement of the window, not something the user asked for.
    pub(crate) fn set_view_columns(&mut self, columns: u32) {
        self.dispatch_inner(AppAction::ViewColumns(columns));
    }

    /// The resume handles of the records an `Events` action names, so a
    /// handle swapped by an event (`/clear`) drops the cached
    /// conversation the way a discard does.
    fn resume_handles(&self, action: &AppAction) -> Vec<(RecordId, Option<ResumeHandle>)> {
        let AppAction::Events(events) = action else {
            return Vec::new();
        };
        events
            .iter()
            .filter_map(|e| e.record_id)
            .filter_map(|id| self.core.session(id).map(|s| (id, s.resume.clone())))
            .collect()
    }

    /// Dispatch without recording: effect results are consequences, not
    /// what the UI asked for.
    fn dispatch_inner(&mut self, action: AppAction) {
        let now = self.clock();
        self.dirty = true;
        if let AppAction::RevokeDevice(device) = &action {
            // Dropping the queue is the close: the connection thread
            // sees the channel end and closes the socket.
            let gone: Vec<u64> = self
                .subscribers
                .iter()
                .filter(|s| s.device == *device)
                .map(|s| s.id)
                .collect();
            self.subscribers.retain(|s| s.device != *device);
            for id in gone {
                self.forget_subscriber(id);
            }
        }
        // A discard puts a cut copy behind a new handle; the cache is
        // dropped at once so the view never shows the old file first.
        if let AppAction::TranscriptDiscarded { id, .. } | AppAction::UndoDiscard(id) = &action {
            self.conversations.remove(*id);
            file_refs::keep_only(&mut self.ui_state.file_links, *id, None);
        }
        let handles_before = self.resume_handles(&action);
        let replied = match &action {
            AppAction::DispatchReplied { body, result }
                if !self.ticket_replies.is_empty() || !self.ticket_calls.is_empty() =>
            {
                Some((body.clone(), result.clone()))
            }
            _ => None,
        };
        let effects = self.core.dispatch(action, now);
        if let Some((body, result)) = &replied {
            self.answer_ticket_reply(body, result);
            self.answer_ticket_call(body, result);
        }
        for (id, before) in handles_before {
            if self.core.session(id).map(|s| s.resume.clone()) != Some(before) {
                self.conversations.remove(id);
                file_refs::keep_only(&mut self.ui_state.file_links, id, None);
            }
        }
        let prompt_box = self.core.settings().prompt_box;
        for (id, text) in self.core.take_primed() {
            if prompt_box {
                self.ui_state.primed.insert(id, text);
            } else {
                self.ui_state.input_drafts.insert(id, text);
            }
        }
        self.ui_state.requests.extend(self.core.take_ui_requests());
        for effect in effects {
            if let Some(result) = self.run_effect(effect) {
                self.dispatch_inner(result);
            }
        }
    }

    /// Settle a box's draft by how its message's write went. The box
    /// keeps its draft until the pane has the text, so a dead session or
    /// a failed write leaves it to resend.
    fn settle_message(&mut self, id: RecordId, text: String, from: Composer, sent: bool) {
        if from == Composer::Line {
            self.ui_state.sending.remove(&id);
        }
        match (from, sent) {
            // Only while the draft is still this message: the owner may
            // have typed on since it was sent.
            (Composer::Line, true) => {
                if self.ui_state.input_drafts.get(&id) == Some(&text) {
                    self.ui_state.input_drafts.remove(&id);
                }
            }
            (Composer::Line, false) | (Composer::Editor, true) => {}
            // The editor emptied itself when it queued the text, so a
            // failed write hands the text back for its next draw.
            (Composer::Editor, false) => {
                self.ui_state.primed.insert(id, text);
            }
        }
    }

    /// The persistence effects; only a workspace save reports back.
    fn run_store_effect(&self, effect: Effect) -> Option<AppAction> {
        let store = &self.services.store;
        match effect {
            Effect::SaveSettings(settings) => {
                failed(store.save_settings(&settings), || "save settings")
            }
            Effect::SaveViews(views) => failed(store.save_views(&views), || "save views"),
            Effect::Save(ws) => {
                let id = ws.project.id;
                let result = store.save(&ws);
                if let Err(e) = &result {
                    log::error!("save failed: {e}");
                }
                Some(AppAction::SaveFinished(id, result))
            }
            Effect::Delete(id) => failed(store.delete(id), || "delete project"),
            Effect::StoreSecret { account, value } => {
                failed(self.services.secrets.set(&account, &value), || {
                    format!("store secret {account}")
                })
            }
            Effect::DeleteSecret(account) => failed(self.services.secrets.delete(&account), || {
                format!("delete secret {account}")
            }),
            _ => unreachable!("not a store effect"),
        }
    }

    /// The effects answered by the agent launcher and the transcript
    /// reader, kept out of `run_effect` for length.
    fn run_agent_effect(&self, effect: Effect) -> AppAction {
        let s = &self.services;
        match effect {
            Effect::PrepareLaunch {
                id,
                kind,
                name,
                cwd,
            } => AppAction::LaunchPrepared {
                id,
                result: s.agents.prepare_launch(kind, id, &name, &cwd),
            },
            Effect::PrepareResume {
                id,
                handle,
                name,
                cwd,
            } => AppAction::LaunchPrepared {
                id,
                result: s.agents.prepare_resume(&handle, id, &name, &cwd),
            },
            Effect::CheckTranscript { id, handle } => AppAction::TranscriptChecked {
                id,
                exists: s.agents.transcript_exists(&handle),
            },
            Effect::CloneTranscript {
                source,
                handle,
                before,
                prompt,
            } => AppAction::TranscriptCloned {
                source,
                prompt,
                result: s.transcripts.clone_before(&handle, before),
            },
            Effect::CloneAllTranscript { run, handle } => AppAction::WorkflowCloned {
                run,
                result: s.transcripts.clone_all(&handle),
            },
            Effect::CloneTranscriptInto {
                target,
                handle,
                prompt,
            } => AppAction::TranscriptClonedInto {
                target,
                prompt,
                result: s.transcripts.clone_all(&handle),
            },
            Effect::DiscardTranscript {
                id,
                handle,
                before,
                prompt,
            } => AppAction::TranscriptDiscarded {
                id,
                before,
                prompt,
                result: s.transcripts.clone_before(&handle, before),
            },
            _ => unreachable!("not an agent effect"),
        }
    }

    /// Performs one effect; returns the action reporting its result, or
    /// `None` when the result arrives later (discovery) or has no report.
    // One arm per effect: the table is long because the contract is.
    #[allow(clippy::too_many_lines)]
    fn run_effect(&mut self, effect: Effect) -> Option<AppAction> {
        let s = &self.services;
        match effect {
            Effect::SaveSettings(_)
            | Effect::SaveViews(_)
            | Effect::Save(_)
            | Effect::Delete(_)
            | Effect::StoreSecret { .. }
            | Effect::DeleteSecret(_) => {
                // Any of these may have moved a session's secret set.
                self.policy_epoch += 1;
                self.watch_dirty = true;
                self.run_store_effect(effect)
            }
            Effect::SaveIdentity(_) | Effect::SaveDevices(_) | Effect::RemakeRemoteIdentity => {
                self.run_remote_effect(effect)
            }
            Effect::LoadPairedHosts
            | Effect::SavePairedHosts { .. }
            | Effect::LookUpHost(_)
            | Effect::PairHost(_)
            | Effect::ForgetHostToken(_)
            | Effect::ReadHostTicket { .. }
            | Effect::FollowHosts(_)
            | Effect::ListHostTickets(_)
            | Effect::ReadHostProjects { .. }
            | Effect::ReadHostFile { .. }
            | Effect::ReadEvidenceFile(_) => self.run_host_effect(effect),
            Effect::CheckForUpdate | Effect::DownloadUpdate(_) | Effect::InstallUpdate(_) => {
                self.run_update_effect(effect)
            }
            Effect::PrepareLaunch { .. }
            | Effect::PrepareResume { .. }
            | Effect::CheckTranscript { .. }
            | Effect::CloneTranscript { .. }
            | Effect::CloneAllTranscript { .. }
            | Effect::CloneTranscriptInto { .. }
            | Effect::DiscardTranscript { .. } => Some(self.run_agent_effect(effect)),
            Effect::ProbeRoundFile { .. }
            | Effect::SnapshotRound { .. }
            | Effect::RemoveRoundFiles { .. } => Some(self.run_round_files(effect)),
            Effect::Discover {
                id,
                kind,
                cwd,
                since,
            } => {
                self.discoveries.push(Discovery {
                    id,
                    kind,
                    cwd,
                    since,
                    deadline: Instant::now() + DISCOVERY_TIMEOUT,
                });
                None
            }
            Effect::Spawn { id, spec } => Some(self.spawn(id, spec)),
            Effect::HideHostEnv { ids } => {
                self.hide_host_env(&ids);
                None
            }
            Effect::Attach {
                id,
                host,
                title,
                cwd,
            } => {
                self.host_gen += 1;
                Some(AppAction::Attached {
                    id,
                    result: self.attach(&host, &title, &cwd),
                })
            }
            Effect::SendScheduled { .. }
            | Effect::SendDue { .. }
            | Effect::SendInput { .. }
            | Effect::SendMessage { .. }
            | Effect::SendAnswer { .. }
            | Effect::SendTyped { .. }
            | Effect::SendKeys { .. } => self.run_pane_write(effect),
            Effect::ReturnItemMessage { agent, text } => {
                // Ahead of anything typed into the box since.
                let draft = self.ui_state.item_messages.entry(agent).or_default();
                *draft = if draft.trim().is_empty() {
                    text
                } else {
                    format!("{text}\n\n{draft}")
                };
                None
            }
            Effect::ReadProjectConfig { project, root } => {
                self.config_seen
                    .insert(project, s.project_config.modified(&root));
                Some(AppAction::ProjectConfigRead {
                    project,
                    result: s.project_config.read(&root),
                })
            }
            Effect::WriteProjectConfig {
                project,
                root,
                text,
            } => Some(AppAction::ProjectConfigWritten {
                project,
                result: s.project_config.write_text(&root, &text),
            }),
            Effect::PrepareStanding {
                name,
                agent,
                instructions,
                launch_flags,
                remote_control,
            } => {
                let result = s.standing.prepare(&name, agent, instructions.as_deref());
                Some(AppAction::StandingPrepared {
                    name,
                    agent,
                    launch_flags,
                    remote_control,
                    result,
                })
            }
            Effect::WriteStandingInstructions {
                id,
                agent,
                dir,
                text,
            } => Some(AppAction::StandingInstructionsWritten {
                id,
                result: s.standing.write_instructions(&dir, agent, &text),
            }),
            Effect::RefreshStandingBase { id, agent, dir } => {
                Some(AppAction::StandingBaseRefreshed {
                    id,
                    result: s.standing.refresh_base(&dir, agent),
                })
            }
            Effect::LoadItems { agent } => Some(AppAction::ItemsLoaded {
                result: s.items.load(&agent),
                agent,
            }),
            Effect::SaveItems { agent, store, then } => Some(AppAction::ItemsSaved {
                result: s.items.save(&agent, &store),
                agent,
                store,
                then,
            }),
            Effect::OfferOwed { record, offer } => {
                s.owed.offer(record, offer.as_ref());
                None
            }
            Effect::TakeBackOwed { id } => Some(AppAction::OwedTakenBack {
                id,
                claimed: s.owed.take_back(id),
            }),
            Effect::DropOwedClaim { id } => {
                s.owed.drop_claim(id);
                None
            }
            Effect::ShutDownHost => {
                // A list asked for before the kill must not land after it.
                self.host_gen += 1;
                if !self.host_work.shut_down() {
                    log::warn!("a tmux server shutdown is already out");
                }
                None
            }
            Effect::Kill(host) => {
                self.host_gen += 1;
                failed(self.services.host.kill(&host), || {
                    format!("kill {}", host.0)
                })
            }
            Effect::Forget(_)
            | Effect::RemoveLog(_)
            | Effect::LogOperation { .. }
            | Effect::FindArtifacts { .. } => self.run_log_effect(effect),
            Effect::OpenPath(path) => failed(s.opener.open_default(&path), || {
                format!("open {}", path.display())
            }),
            Effect::DispatchCall(body) => {
                // Before the call: a port that does not block answers
                // inside it.
                self.record_ticket_call(&body);
                self.dispatch_port
                    .call(body)
                    .map(|(body, result)| AppAction::DispatchReplied {
                        body,
                        result: result.map_err(|e| e.to_string()),
                    })
            }
            Effect::ReadFileDiff { .. } => self.read_file_diff(effect),
            Effect::ReadEditedDiff { .. } => self.read_edited_diff(effect),
            // Windows are the UI's; `logic` raises the one asked for.
            Effect::FocusWindow(id) => {
                self.ui_state.focus_windows.push(id);
                None
            }
            Effect::OpenInEditor { editor, path } => {
                failed(s.opener.open_editor(&editor, &path), || {
                    format!("open {} in {editor}", path.display())
                })
            }
            Effect::Reveal(path) => failed(s.opener.reveal(&path), || {
                format!("reveal {}", path.display())
            }),
        }
    }

    /// The writes into a pane go to the write lane in the order they ran;
    /// `drain_host_work` reports each one's outcome.
    fn run_pane_write(&mut self, effect: Effect) -> Option<AppAction> {
        let mut write = match effect {
            Effect::SendInput { host, text } => PaneWrite {
                what: format!("send input to {}", host.0),
                host,
                kind: WriteKind::Line(text),
                guard: false,
            },
            Effect::SendScheduled {
                id,
                key,
                host,
                text,
                agent,
            } => PaneWrite {
                what: format!("send a scheduled message to {}", host.0),
                host,
                kind: WriteKind::Scheduled {
                    id,
                    key,
                    text,
                    agent,
                },
                guard: false,
            },
            Effect::SendDue {
                id,
                host,
                agent,
                text,
            } => PaneWrite {
                what: format!("send a due item to {}", host.0),
                host,
                kind: WriteKind::Due { id, text, agent },
                guard: false,
            },
            Effect::SendMessage {
                id,
                host,
                text,
                from,
            } => {
                if from == Composer::Line {
                    self.ui_state.sending.insert(id);
                }
                PaneWrite {
                    what: format!("send a message to {}", host.0),
                    host,
                    kind: WriteKind::Message { id, text, from },
                    guard: false,
                }
            }
            Effect::SendAnswer { host, text } => PaneWrite {
                what: format!("send an answer to {}", host.0),
                host,
                kind: WriteKind::Answer(text),
                guard: false,
            },
            Effect::SendTyped { host, text } => PaneWrite {
                what: format!("send answers and a message to {}", host.0),
                host,
                kind: WriteKind::Typed(text),
                guard: false,
            },
            Effect::SendKeys { host, bytes } => PaneWrite {
                what: format!("send keys to {}", host.0),
                host,
                kind: WriteKind::Keys(bytes),
                guard: false,
            },
            _ => unreachable!("not a pane write"),
        };
        // Text into a Claude Code pane is read for the auto mode setup
        // dialog first; keys (Interrupt, the trust answer, the embedded
        // terminal) never are.
        write.guard = !matches!(write.kind, WriteKind::Keys(_))
            && self
                .record_of_host(&write.host)
                .and_then(|id| self.core.session(id))
                .is_some_and(|s| s.kind == SessionKind::Agent(AgentKind::ClaudeCode));
        match self.host_work.write(write) {
            Ok(()) => None,
            // The lane is gone, so no `Done` will ever settle it.
            Err(write) => {
                if let WriteKind::Scheduled { id, key, .. } = write.kind {
                    self.dispatch_inner(AppAction::ScheduleResult(
                        id,
                        key,
                        ScheduleOutcome::Failed,
                    ));
                }
                if let WriteKind::Message { id, text, from } = write.kind {
                    self.settle_message(id, text, from, false);
                }
                failed(Err("the write lane has ended"), || write.what)
            }
        }
    }

    /// The effects on run logs and artifacts, kept out of `run_effect`
    /// for length.
    fn run_log_effect(&mut self, effect: Effect) -> Option<AppAction> {
        match effect {
            Effect::Forget(host) => {
                // The record's own log and every run's (`<host>-r<n>.vt`).
                let dir = scrollback_dir(&self.services.store.data_dir());
                let prefix = format!("{}-r", host.0);
                let mut paths = vec![self.scrollback_path(&host)];
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    paths.extend(entries.flatten().map(|e| e.path()).filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with(&prefix))
                    }));
                }
                for path in paths {
                    remove_quietly(&path);
                }
                None
            }
            Effect::RemoveLog(name) => {
                remove_quietly(&scrollback_dir(&self.services.store.data_dir()).join(name));
                None
            }
            Effect::LogOperation { op, kind, ids } => {
                let line = OpLine::Requested {
                    op,
                    kind,
                    ids,
                    at: SystemTime::now(),
                };
                failed(self.services.operations.append(&line), || "operations log")
            }
            Effect::FindArtifacts {
                id,
                n,
                cwd,
                patterns,
                since,
            } => Some(AppAction::ArtifactsFound {
                id,
                n,
                paths: self.services.artifacts.find(&cwd, &patterns, since),
            }),
            _ => unreachable!("not a log effect"),
        }
    }

    /// The effects answered by the round files adapter. Snapshots go
    /// under `<data dir>/workflows/<run>/round-<n>/`.
    fn run_round_files(&self, effect: Effect) -> AppAction {
        let s = &self.services;
        match effect {
            Effect::ProbeRoundFile { run, path } => AppAction::RoundFileProbed {
                run,
                found: s.round_files.probe(&path),
                path,
            },
            Effect::SnapshotRound {
                run,
                n,
                files,
                note,
            } => {
                let dir = crate::core::snapshot_dir(&s.store.data_dir(), run, n);
                AppAction::RoundSnapshotted {
                    run,
                    n,
                    result: s.round_files.snapshot(&files, &dir, note.as_deref()),
                }
            }
            Effect::RemoveRoundFiles { run, files } => AppAction::RoundFilesRemoved {
                run,
                result: s.round_files.remove(&files),
            },
            _ => unreachable!("not a round files effect"),
        }
    }

    /// Raise the terminal window for this session if one exists,
    /// otherwise open a new one attached to the host session.
    fn attach(&self, host: &HostId, title: &str, cwd: &std::path::Path) -> Result<(), String> {
        let s = &self.services;
        if s.opener.raise_terminal(title)? {
            Ok(())
        } else {
            s.opener
                .open_terminal(title, &s.host.attach_command(host), cwd)
        }
    }

    /// A pane that is gone still has its output on disk: the open
    /// session shows the tail of it, cards get a caption from it once.
    fn cold_scrollback(&mut self, id: RecordId, host: &HostId, on_screen: bool) {
        if !on_screen && self.ui_state.captions.contains_key(&id) {
            return;
        }
        let path = self.log_path(id, host);
        let Ok(text) = crate::adapters::scrollback::tail_text(&path, 200) else {
            return;
        };
        if let Some(last) = caption_of(&text) {
            self.ui_state.captions.insert(id, last);
        }
        if on_screen {
            self.ui_state.snapshots.insert(id, text);
        }
    }

    /// Ask the read lane for a list; `drain_host_work` applies it.
    fn poll_host(&mut self) {
        let ask_server = self.core.lan_outlived().is_some();
        // Every Codex pane can need the owner, including hidden sets.
        let dir = scrollback_dir(&self.services.store.data_dir());
        let logs = self
            .core
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| s.kind == SessionKind::Agent(AgentKind::Codex))
            .map(|s| {
                let path = s.runs.last().map_or_else(
                    || dir.join(format!("{}.vt", s.id.host_name())),
                    |run| dir.join(&run.log),
                );
                (s.id, path)
            })
            .collect();
        self.host_work.list(self.host_gen, ask_server, logs);
    }

    /// One host poll's answer, with what the Codex panes reported on it.
    /// Both kinds of poll enter here, so whatever follows a host list
    /// follows either.
    fn host_listed(
        &mut self,
        statuses: Vec<HostStatus>,
        codex: HashMap<RecordId, crate::core::CodexStatus>,
    ) {
        log::debug!("host lists {} pane(s)", statuses.len());
        self.dispatch(if codex.is_empty() {
            AppAction::HostListed(statuses)
        } else {
            AppAction::HostObserved { statuses, codex }
        });
        self.dispatch_inner(AppAction::CheckSchedules(
            chrono::Local::now().naive_local(),
        ));
    }

    /// What the host workers answered since the last pass, each result
    /// applied as the frame would have applied it. Whether there was any.
    fn drain_host_work(&mut self) -> bool {
        let mut any = false;
        while let Some(done) = self.host_work.try_done() {
            self.apply_host_done(done);
            any = true;
        }
        any
    }

    /// Wait for every outstanding host job and apply its result. For
    /// tests and `poll_now`, which have no frame loop to drain for them;
    /// `logic` must never call it, or a slow tmux stalls the frame again.
    pub fn settle_host(&mut self) {
        while let Some(done) = self.host_work.wait_done() {
            self.apply_host_done(done);
        }
    }

    fn apply_host_done(&mut self, done: Done) {
        match done {
            Done::Listed {
                generation,
                result,
                codex,
                server,
            } => {
                match result {
                    Ok(_) if generation != self.host_gen => {
                        log::debug!("dropping a host list older than the last host change");
                    }
                    Ok(list) => self.host_listed(list, codex),
                    Err(e) => log::warn!("host list failed: {e}"),
                }
                if let Some(answer) = server
                    && generation == self.host_gen
                {
                    self.dispatch(AppAction::HostServerChecked(answer));
                }
            }
            Done::Captured(panes) => {
                for (capture, text) in panes {
                    if let Ok(text) = text {
                        self.apply_capture(&capture, text);
                    }
                }
            }
            Done::Wrote { write, result } => self.drain_wrote(write, result),
            Done::Blocked { write } => self.drain_blocked(write),
            Done::ShutDown(result) => {
                // A list asked for while the old server was going says
                // nothing about the new one.
                self.host_gen += 1;
                if result.is_ok() {
                    // Their tmux clients were attached to the old server.
                    self.ui_state.terminals.clear();
                    self.ui_state.snapshots.clear();
                }
                self.dispatch(AppAction::HostShutDown { result });
            }
        }
    }

    /// Settle a finished pane write: its message's draft, then a notice if
    /// it failed.
    fn drain_wrote(&mut self, write: PaneWrite, result: Result<(), String>) {
        if let WriteKind::Scheduled { id, key, .. } = write.kind {
            let outcome = if result.is_ok() {
                ScheduleOutcome::Sent
            } else {
                ScheduleOutcome::Failed
            };
            self.dispatch_inner(AppAction::ScheduleResult(id, key, outcome));
        }
        if let WriteKind::Message { id, text, from } = write.kind {
            self.settle_message(id, text, from, result.is_ok());
        }
        if let Some(action) = failed(result, || write.what) {
            self.dispatch(action);
        }
    }

    /// A guarded write found the dialog and typed nothing: an owner's
    /// box keeps or gets back its text, and the core hears what was
    /// refused.
    fn drain_blocked(&mut self, write: PaneWrite) {
        let (text, queued) = match write.kind {
            WriteKind::Message { id, text, from } => {
                self.settle_message(id, text.clone(), from, false);
                (text, false)
            }
            WriteKind::Scheduled { id, key, .. } => {
                self.dispatch_inner(AppAction::ScheduleResult(id, key, ScheduleOutcome::Blocked));
                return;
            }
            WriteKind::Due { id, text, .. } => {
                self.dispatch(AppAction::OwedRefused { id, text });
                return;
            }
            WriteKind::Line(text) => (text, false),
            WriteKind::Answer(text) | WriteKind::Typed(text) => (text, true),
            WriteKind::Keys(_) => return,
        };
        if let Some(id) = self.record_of_host(&write.host) {
            self.dispatch(AppAction::SendBlocked { id, text, queued });
        }
    }

    /// The record whose pane is `host`.
    fn record_of_host(&self, host: &HostId) -> Option<RecordId> {
        self.core
            .all_sessions_sorted()
            .iter()
            .map(|s| s.id)
            .find(|id| id.host_name() == host.0)
    }

    fn apply_capture(&mut self, capture: &Capture, text: String) {
        let id = capture.id;
        match capture.purpose {
            Purpose::Trust => {
                let seen = text.contains(TRUST_PROMPT_MARK);
                if seen != self.core.at_trust_prompt(id) {
                    self.dispatch(AppAction::PromptSeen { id, seen });
                }
            }
            Purpose::Dialog => {
                let seen = shows_auto_mode_dialog(&text);
                if seen != self.core.at_auto_mode_dialog(id) {
                    self.dispatch(AppAction::PaneDialogSeen { id, seen });
                }
            }
            Purpose::Caption { snapshot } => {
                if let Some(last) = caption_of(&text) {
                    self.ui_state.captions.insert(id, last);
                }
                if snapshot {
                    self.ui_state.snapshots.insert(id, text);
                }
            }
        }
    }

    /// Re-read a project's definition file when its mtime moved. One
    /// `stat` per project, so it runs on the poll tick, not a thread.
    fn poll_configs(&mut self) {
        let roots: Vec<(ProjectId, PathBuf)> = self
            .core
            .workspaces()
            .iter()
            .map(|w| (w.project.id, w.project.root.clone()))
            .collect();
        for (project, root) in roots {
            let now = self.services.project_config.modified(&root);
            if self.config_seen.get(&project) != Some(&now) {
                self.config_seen.insert(project, now);
                self.dispatch(AppAction::ProjectConfigRead {
                    project,
                    result: self.services.project_config.read(&root),
                });
            }
        }
    }

    /// A standing agent's directory, read again on the poll tick: the
    /// instructions file's hash (a stat and one small read) and the
    /// hand-off's modified time. Only a change is dispatched.
    fn poll_standing(&mut self) {
        let records: Vec<(RecordId, AgentKind, PathBuf)> = self
            .core
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| s.standing.is_some())
            .filter_map(|s| match s.kind {
                SessionKind::Agent(agent) => Some((s.id, agent, s.cwd.clone())),
                _ => None,
            })
            .collect();
        self.standing_seen
            .retain(|id, _| records.iter().any(|(r, ..)| r == id));
        for (id, agent, dir) in records {
            let state = self.services.standing.inspect(&dir, agent);
            if self.standing_seen.get(&id) != Some(&state) {
                self.standing_seen.insert(id, state.clone());
                self.dispatch(AppAction::StandingSeen {
                    id,
                    hash: state.hash,
                    handoff_at: state.handoff_at,
                });
            }
        }
    }

    fn poll_events(&mut self) {
        let events = self.services.events.poll();
        if !events.is_empty() {
            self.dispatch(AppAction::Events(events));
            self.services.events.checkpoint();
        }
    }

    /// Pending Codex discoveries: cheap file scans, so run on the poll tick.
    fn poll_discoveries(&mut self) {
        let mut finished = Vec::new();
        for (i, d) in self.discoveries.iter().enumerate() {
            let alive = self.core.is_running(d.id);
            match self.services.agents.discover(d.kind, &d.cwd, d.since) {
                Ok(None) if alive && Instant::now() < d.deadline => {}
                Ok(None) => finished.push((i, Ok(None))),
                other => finished.push((i, other)),
            }
        }
        for (i, result) in finished.into_iter().rev() {
            let d = self.discoveries.remove(i);
            self.dispatch(AppAction::Discovered { id: d.id, result });
        }
    }

    /// The conversation shown in the session view, re-read only when the
    /// transcript file changed. The stat stays on the frame; the read
    /// runs on a thread of its own, since a long session's transcript
    /// takes longer than a frame to parse, and `drain_conversations`
    /// takes the answer.
    fn refresh_conversation(&mut self, id: RecordId) {
        let Some((handle, standing)) = self.core.session(id).and_then(|s| {
            matches!(s.kind, SessionKind::Agent(_))
                .then(|| s.resume.clone().map(|h| (h, s.standing.is_some())))
                .flatten()
        }) else {
            return;
        };
        let modified = self.services.transcripts.modified(&handle);
        if self.conversations.is_current(id, &handle, modified) {
            return;
        }
        if !self.conversations.begin_read(id) {
            return;
        }
        // An `Arc` clone is a second handle to the same reader, which the
        // thread owns while it runs.
        let reader = Arc::clone(&self.services.transcripts);
        let tx = self.conversation_reads.tx.clone();
        std::thread::spawn(move || {
            // A panic still answers, or the session would count as being
            // read for the life of the app and never be read again.
            // `AssertUnwindSafe` says the borrowed handle is fine to use
            // after a panic: the closure only reads it.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // A standing agent's silent wakes fold into the turn
                // before them.
                if standing {
                    reader.read_standing(&handle)
                } else {
                    reader.read(&handle)
                }
            }))
            .unwrap_or_else(|_| Err("the transcript read panicked".to_owned()));
            let _ = tx.send(ConversationDone {
                id,
                handle,
                modified,
                result,
            });
        });
    }

    /// Transcripts whose threads answered since the last frame.
    fn drain_conversations(&mut self) {
        let done: Vec<ConversationDone> = self.conversation_reads.rx.try_iter().collect();
        for answer in done {
            self.land_conversation(answer);
        }
    }

    /// Wait for the transcript reads still out, for callers with no frame
    /// loop to drain them. A landing can start another read, so this
    /// looks at the cache each time round.
    fn await_conversations(&mut self) {
        while self.conversations.any_reading() {
            match self
                .conversation_reads
                .rx
                .recv_timeout(Duration::from_secs(10))
            {
                Ok(answer) => self.land_conversation(answer),
                Err(e) => {
                    log::warn!("a transcript read did not answer: {e}");
                    return;
                }
            }
        }
    }

    /// Time each session's spell of reading, for the "Updating…" of its
    /// conversation. Runs at the end of `logic`, so a read that lands and
    /// is started again by the same pass is one spell and keeps its start.
    ///
    /// A hidden window runs `logic` without an egui pass, and the input
    /// time is then still that of the last pass: a spell stamped with it
    /// would look old the moment the window came back. Such a read is
    /// stamped on the first visible pass instead.
    fn time_reads(&mut self, ctx: &egui::Context, visible: bool) {
        let conversations = &self.conversations;
        let since = &mut self.ui_state.reading_since;
        since.retain(|id, _| conversations.is_reading(*id));
        if visible {
            let now = ctx.input(|i| i.time);
            for id in conversations.reading() {
                since.entry(id).or_insert(now);
            }
        }
    }

    /// One read's answer. The record's handle may have moved during the
    /// read (a `/clear`, a discard), and then the answer is of a file the
    /// session has left: it is dropped and the current one read.
    fn land_conversation(&mut self, done: ConversationDone) {
        let ConversationDone {
            id,
            handle,
            modified,
            result,
        } = done;
        self.conversations.finish_read(id);
        let current = self.core.session(id).and_then(|s| s.resume.as_ref());
        if current != Some(&handle) {
            self.refresh_conversation(id);
            return;
        }
        self.conversation_reads.landed = true;
        match result {
            Ok(conversation) => {
                file_refs::keep_only(&mut self.ui_state.file_links, id, Some(&conversation));
                self.conversations
                    .insert(id, handle, modified, conversation);
            }
            Err(e) => {
                file_refs::keep_only(&mut self.ui_state.file_links, id, None);
                self.conversations.fail(id, e);
            }
        }
    }

    /// Start a record's pane with its environment and a fresh launch
    /// token, whose hash is on disk before the pane exists: a surviving
    /// pane still resolves after a restart, and a dead pane's token
    /// stops working at the next spawn. The token and the secrets reach
    /// the pane's process and are not left on the host. An agent of any
    /// role finds the helper commands on its `PATH`; a shell, a command
    /// and a service keep the user's own.
    fn spawn(&mut self, id: RecordId, mut spec: SpawnSpec) -> AppAction {
        spec.scrollback = Some(self.log_path(id, &spec.id));
        let (env, secrets) = self.spawn_env(id, spec.env);
        spec.env = env;
        spec.hidden = std::iter::once(RECORD_TOKEN_ENV.to_owned())
            .chain(secrets)
            .collect();
        spec.path_prefix = self
            .core
            .session(id)
            .filter(|s| matches!(s.kind, SessionKind::Agent(_)))
            .and_then(|_| self.helper_dir.clone());
        // Two v4 uuids: 244 random bits without another crate.
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        self.dispatch_inner(AppAction::RecordTokenIssued {
            id,
            hash: token_hash(&token),
        });
        // Only the fresh token: never one a launcher or a respawn carried.
        spec.env.retain(|(k, _)| k != RECORD_TOKEN_ENV);
        spec.env.push((RECORD_TOKEN_ENV.to_owned(), token));
        self.host_gen += 1;
        let result = self.services.host.spawn(&spec).map_err(|e| e.to_string());
        if let Err(e) = &result {
            log::error!("spawn {} failed: {e}", spec.id.0);
        }
        AppAction::Spawned { id, result }
    }

    /// The project's environment, then the variables an outside
    /// launcher put on the record, then the launcher's own, so a later
    /// value wins. The record's come back on every spawn, so a resumed
    /// session keeps them. Beside the pairs, the names flagged secret,
    /// with or without a value: one the record or the launcher sets under
    /// a secret's name is hidden all the same.
    fn spawn_env(
        &self,
        id: RecordId,
        own: Vec<(String, String)>,
    ) -> (Vec<(String, String)>, Vec<String>) {
        let data_dir = (
            "SWITCHBOARD_DATA_DIR".to_owned(),
            self.services
                .store
                .data_dir()
                .to_string_lossy()
                .into_owned(),
        );
        let Some(record) = self.core.session(id) else {
            let mut env = vec![data_dir];
            env.extend(own);
            return (env, Vec::new());
        };
        let resolved = resolve_project_env(&self.core, &self.services, record.project);
        let missing = resolved.missing();
        if !missing.is_empty() {
            log::warn!("secrets without a stored value: {}", missing.join(", "));
        }
        // Every kind gets the data dir, so `switchboard-env` in a shell
        // asks the app that launched it; an agent's own says the same.
        let mut env = vec![data_dir];
        env.extend(resolved.pairs());
        log::debug!(
            "injecting {:?} into {}",
            env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            id.host_name()
        );
        env.extend(record.env.iter().cloned());
        env.extend(own);
        let secrets = resolved
            .vars
            .into_iter()
            .filter(|v| v.secret)
            .map(|v| v.name)
            .collect();
        (env, secrets)
    }

    /// Clean sessions an older build spawned, which left the token and
    /// the secrets in the host's session environment. Nothing records
    /// which names a pane was given, so the host removes every name it
    /// holds that is neither the record's own nor an ordinary variable
    /// of the project now: a secret renamed since the spawn goes too.
    /// Secret values are not read for this; names are enough.
    fn hide_host_env(&self, ids: &[RecordId]) {
        let mut projects: HashMap<ProjectId, Resolved> = HashMap::new();
        for &id in ids {
            let Some(record) = self.core.session(id) else {
                continue;
            };
            let resolved = projects
                .entry(record.project)
                .or_insert_with(|| resolve_project_names(&self.core, record.project));
            let secrets: Vec<&str> = resolved
                .vars
                .iter()
                .filter(|v| v.secret)
                .map(|v| v.name.as_str())
                .collect();
            let hidden: Vec<String> = std::iter::once(RECORD_TOKEN_ENV)
                .chain(secrets.iter().copied())
                .map(str::to_owned)
                .collect();
            let keep: Vec<String> = ["SWITCHBOARD_DATA_DIR", RECORD_ID_ENV]
                .into_iter()
                .chain(
                    resolved
                        .vars
                        .iter()
                        .filter(|v| !v.secret)
                        .map(|v| v.name.as_str()),
                )
                .chain(
                    record
                        .env
                        .iter()
                        .map(|(k, _)| k.as_str())
                        .filter(|k| !secrets.contains(k)),
                )
                .map(str::to_owned)
                .collect();
            let host = HostId(id.host_name());
            if let Err(e) = self.services.host.hide_env(&host, &hidden, &keep) {
                log::warn!(
                    "could not clean the session environment of {} ({}): {e}",
                    host.0,
                    hidden.join(", ")
                );
            }
        }
    }

    /// Where the host pipes a session's raw output.
    fn scrollback_path(&self, host: &HostId) -> PathBuf {
        scrollback_dir(&self.services.store.data_dir()).join(format!("{}.vt", host.0))
    }

    /// Where a record's output goes and is read from: its latest run's
    /// log when it has runs, else the one file named after the host.
    fn log_path(&self, id: RecordId, host: &HostId) -> PathBuf {
        match self.core.session(id).and_then(|s| s.runs.last()) {
            Some(run) => scrollback_dir(&self.services.store.data_dir()).join(&run.log),
            None => self.scrollback_path(host),
        }
    }

    /// Claude Code asks whether to trust a folder before any hook can
    /// run, so a pane that has reported nothing is read for that
    /// question and the core told when it appears or goes away.
    fn check_trust_prompts(&self, batch: &mut Vec<Capture>) {
        let candidates: Vec<RecordId> = self
            .core
            .all_sessions_sorted()
            .iter()
            .filter(|s| matches!(s.kind, SessionKind::Agent(AgentKind::ClaudeCode)))
            .filter(|s| s.activity == Activity::Unknown && self.core.is_running(s.id))
            .map(|s| s.id)
            .collect();
        batch.extend(candidates.into_iter().map(|id| Capture {
            id,
            host: HostId(id.host_name()),
            lines: Some(TRUST_PROMPT_LINES),
            purpose: Purpose::Trust,
        }));
    }

    /// Captions for cards on screen and the snapshot for the open session.
    /// Agent cards excerpt the transcript rather than the pane, so their
    /// conversations are kept fresh too (a stat each; a read on change).
    fn refresh_captions(&mut self, batch: &mut Vec<Capture>) {
        let view = self.core.view();
        if let View::Session(id) = view {
            self.refresh_conversation(id);
        }
        // A session in its own window, and those in that window's panes,
        // are on screen whatever the main window shows, and their pages
        // say they are loading until this reads.
        let popped: Vec<RecordId> = self
            .core
            .settings()
            .popouts
            .iter()
            .flat_map(|p| {
                std::iter::once(p.session).chain(self.core.session_pane_sessions(p.session))
            })
            .collect();
        for id in popped {
            self.refresh_conversation(id);
        }
        let mut ids: Vec<RecordId> = match view {
            View::Switchboard => self
                .core
                .all_sessions_sorted()
                .iter()
                .map(|s| s.id)
                .collect(),
            View::Board(p) => self.core.sessions_sorted(p).iter().map(|s| s.id).collect(),
            // The sessions the view's open panes show are on screen
            // too: a conversation refresh, no snapshot.
            View::Session(id) => std::iter::once(id)
                .chain(self.core.session_pane_sessions(id))
                .collect(),
            View::Document(..) | View::Workflow(_) | View::Dispatch | View::Ticket(_) => Vec::new(),
            View::WorkingSet(set) => self.core.working_set_sessions(set),
        };
        // The Run tab shows every command's and service's output, so
        // those get a snapshot too while it is on screen.
        let run_project = match view {
            View::Board(p) => Some(p),
            View::Session(id) if self.core.settings().files_open => {
                self.core.session(id).map(|s| s.project)
            }
            View::Session(_)
            | View::Switchboard
            | View::Document(..)
            | View::WorkingSet(_)
            | View::Workflow(_)
            | View::Dispatch
            | View::Ticket(_) => None,
        }
        .filter(|_| self.core.settings().side_tab == crate::core::SideTab::Run);
        let run_set: Vec<RecordId> = run_project
            .map(|p| self.core.run_entries(p).iter().map(|s| s.id).collect())
            .unwrap_or_default();
        // The run bar under a session header shows each entry's last
        // line on hover, so those need captions even with the side closed.
        let bar_set: Vec<RecordId> = match view {
            View::Session(id) => self
                .core
                .session(id)
                .map(|s| {
                    self.core
                        .run_entries(s.project)
                        .iter()
                        .map(|s| s.id)
                        .collect()
                })
                .unwrap_or_default(),
            View::Board(_)
            | View::Switchboard
            | View::Document(..)
            | View::WorkingSet(_)
            | View::Dispatch
            | View::Ticket(_)
            | View::Workflow(_) => Vec::new(),
        };
        for id in run_set.iter().chain(&bar_set) {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        // Working-set shell cards show the pane's tail, so they need the
        // snapshot too while the set is on screen.
        let set_ids: Vec<RecordId> = match view {
            View::WorkingSet(set) => self.core.working_set_sessions(set),
            _ => Vec::new(),
        };
        for id in ids {
            let on_screen = matches!(view, View::Session(sid) if sid == id);
            if !on_screen {
                self.refresh_conversation(id);
            }
            let wants_snapshot = on_screen || run_set.contains(&id) || set_ids.contains(&id);
            // A pane that exited still exists (`remain-on-exit`), but its
            // output on disk is complete, so read that like a gone pane.
            let running = self.core.is_running(id);
            let host = HostId(id.host_name());
            if !running {
                self.cold_scrollback(id, &host, wants_snapshot);
                continue;
            }
            let lines = if wants_snapshot { Some(60) } else { Some(3) };
            batch.push(Capture {
                id,
                host,
                lines,
                purpose: Purpose::Caption {
                    snapshot: wants_snapshot,
                },
            });
        }
    }

    /// The panes one caption cycle reads, as one batch for the read lane.
    /// A cycle that finds the last batch still out reads no panes, so a
    /// slow tmux cannot pile them up; the transcripts and logs that
    /// `refresh_captions` reads itself still refresh.
    fn poll_panes(&mut self) {
        let mut batch = Vec::new();
        self.refresh_captions(&mut batch);
        self.check_trust_prompts(&mut batch);
        batch.extend(self.core.dialog_watch().into_iter().map(|id| Capture {
            id,
            host: HostId(id.host_name()),
            lines: Some(DIALOG_LINES),
            purpose: Purpose::Dialog,
        }));
        if !batch.is_empty() {
            self.host_work.capture(batch);
        }
    }

    /// One full poll right now, ignoring the timers: events, host list,
    /// Codex discoveries, captions. For tests and the startup script,
    /// which drive the app without a frame loop.
    pub fn poll_now(&mut self) {
        self.cadence = Some(self.cadence.unwrap_or_default().host_polled(Instant::now()));
        self.last_caption = Some(Instant::now());
        // A job already out would be taken for this poll's; settling
        // around each step also gives the later steps the list's result,
        // as the callers of this expect.
        self.settle_host();
        self.poll_events();
        self.poll_host();
        self.settle_host();
        self.poll_discoveries();
        self.poll_configs();
        self.poll_standing();
        self.poll_panes();
        self.settle_host();
        self.await_conversations();
    }

    fn pump(&mut self, step: &Step) {
        self.serve_pending();
        if !self.shown.last_visible {
            crate::ui::prompt_box::service(&self.core, &mut self.ui_state.prompt_boxes);
        }
        self.send_editor_prompts();
        // Every `logic` call, not every poll: a button press should land
        // in the pass its wake-up requested.
        for event in self.services.controller.poll() {
            self.dispatch(AppAction::Controller(event));
        }
        // Before the early return so a hidden pass still collects the
        // Dispatch reply instead of leaving it for the next 5 s tick.
        self.drain_dispatch();
        if step.events {
            self.poll_events();
        }
        if step.host_poll {
            self.poll_host();
            self.poll_discoveries();
        }
        if !step.tick {
            return;
        }
        if self
            .last_caption
            .is_none_or(|t| t.elapsed() >= CAPTION_INTERVAL)
        {
            self.last_caption = Some(Instant::now());
            self.poll_panes();
        }
        if self
            .last_config
            .is_none_or(|t| t.elapsed() >= CONFIG_INTERVAL)
        {
            self.last_config = Some(Instant::now());
            self.poll_configs();
            self.poll_standing();
        }
        if self
            .last_dispatch
            .is_none_or(|t| t.elapsed() >= DISPATCH_POLL)
        {
            self.last_dispatch = Some(Instant::now());
            self.poll_dispatch();
        }
        self.diff_pass();
    }

    /// Ask Dispatch's port for its status. No runner is a quick error
    /// (no socket, or nobody listening), reported to the core as such.
    /// Whether the answer came back at once (from a port that does not
    /// block).
    fn poll_dispatch(&mut self) -> bool {
        let Some((_, result)) = self.dispatch_port.poll_status() else {
            return false;
        };
        self.deliver_status(result);
        true
    }

    /// Ask Dispatch for its status and wait up to `timeout` for the
    /// answer, for a script line that needs the tickets before the
    /// first frame (a frame never waits: it hands the poll to the port's
    /// thread and reads the answer on a later frame). Whether a status
    /// arrived.
    pub fn await_dispatch_status(&mut self, timeout: Duration) -> bool {
        self.last_dispatch = Some(Instant::now());
        if self.poll_dispatch() {
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            // Other calls' replies may finish first; each is delivered
            // as it would be on a frame.
            let left = deadline.saturating_duration_since(Instant::now());
            let done = self.dispatch_port.wait(left);
            let timed_out = done.is_empty();
            let answered = done.iter().any(|(body, _)| matches!(body, Body::Status));
            self.deliver_dispatch(done);
            if answered || timed_out {
                return answered;
            }
        }
    }

    /// Replies the port's thread finished since the last frame, each
    /// one an action.
    fn drain_dispatch(&mut self) {
        let done = self.dispatch_port.drain();
        self.deliver_dispatch(done);
    }

    /// Read one file's diff on a thread of its own; `drain_diffs` takes
    /// the answer.
    fn read_file_diff(&mut self, effect: Effect) -> Option<AppAction> {
        let Effect::ReadFileDiff {
            ticket,
            lane,
            path,
            old_path,
            range,
        } = effect
        else {
            unreachable!("not a diff read")
        };
        // An `Arc` clone is a second handle to the same reader, which the
        // thread owns while it runs.
        let reader = std::sync::Arc::clone(&self.services.changes);
        let tx = self.diff_reads.tx.clone();
        self.diff_reads.out += 1;
        std::thread::spawn(move || {
            // A panic still sends an answer, or the core would wait on
            // this read for the life of the app. `AssertUnwindSafe` says
            // the borrowed values are fine to use after a panic: the
            // closure only reads `range` and `path`, and the reader goes
            // with the thread.
            let read = std::panic::AssertUnwindSafe(|| {
                reader.diff(
                    &range.dir,
                    &range.base,
                    &range.head,
                    &path,
                    old_path.as_deref(),
                )
            });
            let result = std::panic::catch_unwind(read)
                .unwrap_or_else(|_| Err("the diff read panicked".to_owned()));
            let _ = tx.send(AppAction::FileDiffRead {
                ticket,
                lane,
                path,
                range,
                result,
            });
        });
        None
    }

    /// Read one edited file's diff on a thread of its own, against the
    /// base of the checkout the session works in; `drain_diffs` takes
    /// the answer.
    fn read_edited_diff(&mut self, effect: Effect) -> Option<AppAction> {
        let Effect::ReadEditedDiff {
            record,
            dir,
            since,
            path,
        } = effect
        else {
            unreachable!("not an edited diff read")
        };
        let working = std::sync::Arc::clone(&self.services.working);
        let tx = self.diff_reads.tx.clone();
        self.diff_reads.out += 1;
        std::thread::spawn(move || {
            // As `read_file_diff`: a panic still answers.
            let read = std::panic::AssertUnwindSafe(|| edited_diff(&*working, &dir, since, &path));
            let result = std::panic::catch_unwind(read)
                .unwrap_or_else(|_| Err("the diff read panicked".to_owned()));
            let _ = tx.send(AppAction::EditedDiffRead {
                record,
                path,
                result,
            });
        });
        None
    }

    /// The paired hosts' file and link, and the picture reader. The
    /// calls that read return at once; what they find comes back through
    /// `poll_host_link`.
    fn run_host_effect(&mut self, effect: Effect) -> Option<AppAction> {
        let s = &self.services;
        match effect {
            Effect::LoadPairedHosts => Some(AppAction::PairedHostsLoaded(s.paired_hosts.load())),
            Effect::SavePairedHosts { hosts, then } => Some(AppAction::PairedHostsSaved {
                result: s.paired_hosts.save(&hosts),
                hosts,
                then,
            }),
            Effect::LookUpHost(addresses) => {
                s.host_link.lookup(addresses);
                None
            }
            Effect::PairHost(request) => {
                s.host_link.pair(request);
                None
            }
            Effect::ForgetHostToken(token_id) => {
                let account = crate::ports::paired_hosts::token_account(token_id);
                failed(
                    s.secrets.delete(&account),
                    || "forget a paired host's token",
                )
            }
            Effect::ReadHostTicket { host, ticket } => {
                s.host_link.read(host, ticket);
                None
            }
            Effect::FollowHosts(watches) => {
                s.host_link.follow(watches);
                None
            }
            Effect::ListHostTickets(host) => {
                s.host_link.list(host);
                None
            }
            Effect::ReadHostProjects { host, projects } => {
                s.host_link.read_projects(host, projects);
                None
            }
            Effect::ReadHostFile { host, ticket, key } => {
                s.host_link.fetch(host, ticket, key);
                None
            }
            Effect::ReadEvidenceFile(request) => {
                s.evidence.read(request);
                None
            }
            _ => unreachable!("not a paired-host effect"),
        }
    }

    /// What the paired-host link and the picture reader found since the
    /// last frame, each one an action.
    pub fn poll_host_link(&mut self) {
        use crate::ports::paired_hosts::HostEvent;
        for event in self.services.host_link.poll() {
            self.dispatch(match event {
                HostEvent::Found(result) => AppAction::HostFound(result),
                HostEvent::Paired(result) => AppAction::HostPaired(result),
                HostEvent::Report { server_id, report } => {
                    AppAction::HostReported { server_id, report }
                }
                HostEvent::File {
                    server_id,
                    ticket,
                    key,
                    result,
                } => AppAction::PaneFileLanded {
                    host: Some(server_id),
                    ticket,
                    key,
                    result,
                },
            });
        }
        for read in self.services.evidence.poll() {
            self.dispatch(AppAction::PaneFileLanded {
                host: None,
                ticket: read.ticket,
                key: read.key,
                result: read.result,
            });
        }
    }

    /// The update's steps: the check and the download on threads of
    /// their own, answering through `update_results`; the install on
    /// the frame, since it only arranges the swap.
    fn run_update_effect(&mut self, effect: Effect) -> Option<AppAction> {
        let source = Arc::clone(&self.services.updates);
        let tx = self.update_results.tx.clone();
        match effect {
            Effect::CheckForUpdate => {
                // The core keeps the `ETag` only with the release it
                // vouches for, so a 304 always has something to compare.
                let etag = self.core.settings().update_check.etag.clone();
                std::thread::spawn(move || {
                    // A panic still answers, or the core would wait on
                    // this check for good.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        source.check(etag.as_deref())
                    }))
                    .unwrap_or_else(|_| CheckOutcome::NoAnswer("the update check panicked".into()));
                    match &outcome {
                        CheckOutcome::NoAnswer(reason) => {
                            log::warn!("update check: no answer: {reason}");
                        }
                        CheckOutcome::Http { status, detail } => {
                            log::warn!("update check: {status}: {detail}");
                        }
                        CheckOutcome::Answer { .. } | CheckOutcome::NotModified => {}
                    }
                    let _ = tx.send(AppAction::UpdateAnswered(outcome));
                });
                None
            }
            Effect::DownloadUpdate(release) => {
                std::thread::spawn(move || {
                    let _ = tx.send(AppAction::UpdateDownloaded(source.download(&release)));
                });
                None
            }
            Effect::InstallUpdate(staged) => match source.install(&staged) {
                Ok(()) => {
                    self.pending_update = Some(staged);
                    None
                }
                Err(reason) => Some(AppAction::UpdateInstallFailed(reason)),
            },
            _ => unreachable!("not an update effect"),
        }
    }

    /// File diffs whose threads answered since the last frame, each one
    /// an action.
    fn drain_diffs(&mut self) {
        let done: Vec<AppAction> = self.diff_reads.rx.try_iter().collect();
        for action in done {
            self.diff_reads.out = self.diff_reads.out.saturating_sub(1);
            self.dispatch(action);
        }
    }

    /// A status answer, after the `dispatch` on disk as it was read
    /// for it, so the core compares the runner's build with a current
    /// file.
    fn deliver_status(&mut self, result: io::Result<Reply>) {
        let on_disk = self.dispatch_port.build_on_disk();
        self.dispatch(AppAction::DispatchBuildOnDisk(on_disk));
        self.dispatch(AppAction::DispatchStatus(status_of(result)));
    }

    fn deliver_dispatch(&mut self, done: Vec<DispatchDone>) {
        for (body, result) in done {
            if matches!(body, Body::Status) {
                self.deliver_status(result);
            } else {
                self.dispatch(AppAction::DispatchReplied {
                    body,
                    result: result.map_err(|e| e.to_string()),
                });
            }
        }
    }
}

impl eframe::App for SwitchboardApp {
    /// eframe 0.36 skips `ui` while the root window is occluded or
    /// minimized and calls only this, so anything that must keep ticking
    /// (the control port, hook wakes, polls, the tick's own re-arm, the
    /// window raises they ask for) lives here rather than in `ui`.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.host_work.wake(ctx);
        // `take` swaps in `false` and returns the old value, so the flag
        // means "since the previous `logic`".
        let visible = std::mem::take(&mut self.shown.ui_ran);
        self.shown.last_visible = visible;
        crate::screenshot::pass(&mut self.ui_state.screenshot, ctx, Instant::now(), visible);
        let step = self.cadence.map(|prev| {
            let woken = self
                .services
                .wake
                .as_ref()
                .is_some_and(WakeSocket::take_woken);
            let (next, step) = cadence::decide(prev, Instant::now(), visible, woken);
            self.cadence = Some(next);
            step
        });
        if step.is_none_or(|s| s.tick) {
            self.dispatch(AppAction::Tick);
        }
        self.flush_refusals();
        self.drain_diffs();
        let host_answered = self.drain_host_work();
        self.drain_conversations();
        self.poll_host_link();
        let answered: Vec<AppAction> = self.update_results.rx.try_iter().collect();
        for action in answered {
            self.dispatch(action);
        }
        if self.pending_update.is_some() {
            // The helper waits for this process to go, then swaps the
            // bundles and relaunches; a normal close saves the windows.
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.diff_reads.out > 0 {
            // The read threads have no context to wake the frame with.
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if let Some(step) = step {
            self.pump(&step);
            ctx.request_repaint_after(step.next_in);
            let waiting = self.core.waiting_count();
            // A hidden pass that neither ticks nor hears from the host has
            // no new waiting count; a list answered since the last pass
            // changes it, so it counts.
            if (step.tick || step.events || host_answered) && self.badge != Some(waiting) {
                crate::adapters::dock::set_waiting_badge(waiting);
                self.services.controller.set_waiting(waiting);
                self.badge = Some(waiting);
            }
        }
        if std::mem::take(&mut self.conversation_reads.landed) {
            ctx.request_repaint();
        }
        // After the pump, whose tick can start a read.
        self.time_reads(ctx, visible);
        if self.conversations.any_reading() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        crate::ui::popout::raise(
            ctx,
            &self.core.settings().popouts,
            std::mem::take(&mut self.ui_state.focus_windows),
        );
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.shown.ui_ran = true;
        if self.cadence.is_some() && !self.shown.last_visible {
            // The `logic` before this frame thought the window hidden and
            // may have skipped the polls; one more pass refreshes the
            // cards at once instead of on the next tick.
            ui.ctx().request_repaint();
        }
        crate::ui::draw(self, ui);
        // A click drawn just now can have started a read, after this
        // frame's `logic` looked.
        if self.conversations.any_reading() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
    }

    /// Quitting saves where the windows are, even ones that moved in the
    /// last moment and had not held still long enough to be saved yet.
    fn on_exit(&mut self) {
        if let Some((frame, _)) = self.ui_state.main_frame.take()
            && self.core.settings().main_window.as_ref() != Some(&frame)
        {
            self.dispatch(AppAction::MainWindowMoved(frame));
        }
        if let Some((frame, _)) = self.ui_state.dispatch_frame.take()
            && self
                .core
                .settings()
                .dispatch_window
                .as_ref()
                .is_some_and(|w| w.frame.as_ref() != Some(&frame))
        {
            self.dispatch(AppAction::DispatchWindowMoved(frame));
        }
        let popouts = std::mem::take(&mut self.ui_state.popout_frames);
        for (id, (frame, _)) in popouts {
            let saved = self
                .core
                .settings()
                .popouts
                .iter()
                .find(|p| p.session == id);
            if saved.is_some_and(|p| p.frame.as_ref() != Some(&frame)) {
                self.dispatch(AppAction::PopoutMoved(id, frame));
            }
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        crate::ui::zoom::before_main_pass(&self.ui_state, ctx, raw_input);
    }

    /// Fully transparent: the rail, side, and central panels paint their
    /// own opaque fills, and the caption overlay viewport needs a
    /// transparent backbuffer, which eframe enables from the root's. The
    /// main window's `NSWindow` is still opaque (`draw_frame` sends
    /// `Transparent(false)`), so this clear colour never shows through
    /// its title bar.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }
}

/// Delete a file that may already be gone.
fn remove_quietly(path: &std::path::Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("remove {}: {e}", path.display());
    }
}

// --- the control port

/// The record kind each id of a creation's log line names.
fn logged_kind(command: &str, position: usize) -> wire::RecordKind {
    match command {
        "project.add" => wire::RecordKind::Project,
        "space.new" => wire::RecordKind::Space,
        "set.new" => wire::RecordKind::Set,
        "workflow.start" if position == 0 => wire::RecordKind::Run,
        _ => wire::RecordKind::Session,
    }
}

fn parse_uuid(kind: &str, text: &str) -> Result<uuid::Uuid, String> {
    uuid::Uuid::parse_str(text).map_err(|_| format!("{kind} id {text:?} is not a uuid"))
}

/// The directory a device names for a session, absolute or relative
/// to the project's root: `None` unless it is the root or a directory
/// under it, with no step back out, so a device never opens a shell
/// elsewhere on the disk.
fn project_dir(root: &Path, text: &str) -> Option<PathBuf> {
    use std::path::Component;
    let given = Path::new(text);
    let dir = if given.is_absolute() {
        given.to_path_buf()
    } else {
        root.join(given)
    };
    let plain = dir.components().all(|c| {
        matches!(
            c,
            Component::Normal(_) | Component::RootDir | Component::Prefix(_)
        )
    });
    (plain && dir.starts_with(root) && dir.is_dir()).then_some(dir)
}

impl SwitchboardApp {
    /// Bind the control socket in the data directory. Refused for a
    /// read-only instance: the one holding the store lock owns the port.
    pub fn listen(&mut self, wake: impl Fn() + Send + Sync + 'static) -> io::Result<PathBuf> {
        let dir = self.services.store.data_dir();
        self.listen_at(&dir, wake)
    }

    /// `listen` with the directory chosen; tests keep each socket apart.
    pub fn listen_at(
        &mut self,
        dir: &std::path::Path,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<PathBuf> {
        if self.core.read_only() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "another instance holds the data directory; not listening",
            ));
        }
        let socket = ControlSocket::bind(dir, wake)?;
        let path = socket.path().to_path_buf();
        self.control = Some(socket);
        Ok(path)
    }

    /// Answer every request that has arrived. Called from `logic`, which
    /// runs before every frame and while the window is hidden; a test
    /// calls it while its client waits. The remote port is drained at
    /// most `DRAIN_PER_PASS` requests per pass, in arrival order.
    pub fn serve_pending(&mut self) {
        self.diff_pass();
        self.draft_pass();
        let incoming: Vec<Incoming> = self
            .control
            .as_mut()
            .map(ControlSocket::poll)
            .unwrap_or_default();
        for Incoming { request, reply } in incoming {
            let answer = self.serve(&request);
            let _ = reply.send(answer);
        }
        let incoming: Vec<RemoteIncoming> = self
            .remote
            .as_mut()
            .map(|port| port.poll(remote::DRAIN_PER_PASS))
            .unwrap_or_default();
        for RemoteIncoming {
            request,
            reply,
            subscriber,
        } in incoming
        {
            if let Served::Now(answer) = self.serve_remote(&request, subscriber, &reply) {
                let _ = reply.try_send(answer);
            }
        }
        let frames: Vec<SubscriberFrame> = self
            .remote
            .as_mut()
            .map(RemotePort::poll_frames)
            .unwrap_or_default();
        for frame in frames {
            self.subscriber_frame(&frame);
        }
        let observed: Vec<Observed> = self
            .observed
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for observation in observed {
            self.observe(observation);
        }
        self.sweep_watches();
        self.ticket_replies
            .retain(|r| r.asked.elapsed() < remote::ANSWER_TIMEOUT);
        // A timed-out call stays, without its waiters, until its reply
        // comes: the port answers in order, so a reply is only ever the
        // oldest equal call's, and dropping the entry would hand it to
        // a newer one.
        for c in &mut self.ticket_calls {
            if !c.in_flight() {
                c.waiters.clear();
            }
        }
        self.ticket_calls
            .retain(|c| c.started.elapsed() < remote::ANSWER_TIMEOUT * TICKET_CALL_KEEP);
    }

    // --- content: the worker, the versions, the watch set

    /// The content worker's report on one read: a moved source or
    /// policy takes a new revision and emits `changed`; the reply, if
    /// one waits, is stamped with the key's revision, so two reads of
    /// unchanged content carry the same one. A key whose record is gone
    /// changes nothing; the reply still carries what was read.
    fn observe(&mut self, observation: Observed) {
        let Observed {
            key,
            policy,
            result,
            reply,
        } = observation;
        match result {
            // Ticket text has no record to version: the reply carries
            // the port's current revision, as every other JSON read does.
            Ok((_, body)) if matches!(key, ContentKey::TicketText(..)) => {
                if let Some(reply) = reply {
                    // Named per read: an event's `text` in the detail is
                    // a short string, a file's `text` is the file.
                    let longs: &[(&str, usize)] = match &key {
                        ContentKey::TicketText(_, TicketPart::Detail) => {
                            &[("notes", LONG_TEXT_CAP), ("body", LONG_TEXT_CAP)]
                        }
                        ContentKey::TicketText(_, TicketPart::File(_)) => &[("text", FILE_CAP)],
                        // A reply read from a past conversation is a
                        // turn's answer, cut as the conversation's own
                        // read cuts it.
                        ContentKey::TicketText(_, TicketPart::Ask(_)) => {
                            &[("reply", TURN_BYTES_CAP)]
                        }
                        _ => &[],
                    };
                    let label = format!("{} {}", key.kind(), key.id());
                    let body = self.checks_tail(&key, body);
                    let _ = reply.try_send(self.bounded_reply(&label, body, longs));
                }
            }
            Ok((source, body)) => {
                if self.content_present(&key) {
                    let moved = self
                        .versions
                        .get(&key)
                        .is_none_or(|v| v.source != source || v.policy != policy);
                    if moved {
                        self.revision += 1;
                        self.versions.insert(
                            key.clone(),
                            ContentVersion {
                                source,
                                policy,
                                revision: self.revision,
                            },
                        );
                        let text =
                            self.event_json("changed", Some((key.kind(), &key.id())), now_ms());
                        self.broadcast(&text, false);
                    }
                }
                if let Some(reply) = reply {
                    let revision = self
                        .versions
                        .get(&key)
                        .map_or(self.revision, |v| v.revision);
                    let out = self.envelope_at(revision, &body);
                    let out = if out.body.len() > BODY_CAP {
                        log::warn!(
                            "remote: {} {} is over the body cap",
                            key.kind(),
                            key.log_id()
                        );
                        RemoteReply::new(
                            500,
                            self.error_json("too_large", "the reply is over the body cap"),
                            true,
                        )
                    } else {
                        out
                    };
                    let _ = reply.try_send(out);
                }
            }
            Err(error) => {
                if let Some(reply) = reply {
                    let (status, code, reason) = error.refusal();
                    log::debug!("remote: {} {} refused: {code}", key.kind(), key.log_id());
                    self.count_refusal(code);
                    let _ = reply.try_send(RemoteReply::new(
                        status,
                        self.error_json(code, &reason),
                        true,
                    ));
                }
            }
        }
    }

    /// A checks log over [`FILE_CAP`], masked already, with its start
    /// dropped rather than its end: a failed check is at the end. Marked
    /// `truncated` and `cut: "start"`. Any other text is left for the
    /// cut that keeps its head.
    fn checks_tail(&self, key: &ContentKey, mut body: serde_json::Value) -> serde_json::Value {
        let ContentKey::TicketText(Some(ticket), TicketPart::File(file)) = key else {
            return body;
        };
        let checks = self
            .core
            .ticket_file(ticket, file, &[])
            .is_some_and(|(f, _)| f.kind == "checks");
        if checks && let Some(tail) = body["text"].as_str().and_then(|t| keep_end(t, FILE_CAP)) {
            body["text"] = serde_json::json!(tail);
            body["truncated"] = serde_json::json!(["text"]);
            body["cut"] = serde_json::json!("start");
        }
        body
    }

    /// Whether what a key reads is still on the host: its session, or
    /// for a file its project.
    fn content_present(&self, key: &ContentKey) -> bool {
        match key {
            ContentKey::File(project, _) => self.core.workspace(*project).is_some(),
            ContentKey::StandingItems(name) => self.core.standing_record_named(name).is_some(),
            _ => key
                .record()
                .is_some_and(|id| self.core.session(id).is_some()),
        }
    }

    /// A frame from a subscribed device: `watch` puts the key in the
    /// set and is answered `watching` once it is there; `unwatch` takes
    /// the device off it; the socket's end takes it off every key. A
    /// watch is never refused.
    fn subscriber_frame(&mut self, frame: &SubscriberFrame) {
        let Some(text) = &frame.text else {
            self.subscribers.retain(|s| s.id != frame.subscriber);
            self.forget_subscriber(frame.subscriber);
            return;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        let kind = value["resource"]["kind"].as_str().unwrap_or("");
        let id = value["resource"]["id"].as_str().unwrap_or("");
        let Some(key) = ContentKey::parse(kind, id) else {
            log::info!("remote: a frame named {kind:?}, which this host does not serve");
            return;
        };
        match value["type"].as_str() {
            Some("watch") => {
                self.watches
                    .entry(key.clone())
                    .or_insert_with(|| Watch {
                        last_read: None,
                        subscribers: std::collections::HashSet::new(),
                    })
                    .subscribers
                    .insert(frame.subscriber);
                self.watch_dirty = true;
                let text = self.event_json("watching", Some((key.kind(), &key.id())), now_ms());
                if let Some(s) = self.subscribers.iter().find(|s| s.id == frame.subscriber) {
                    let _ = s.queue.tx.try_send(text);
                }
            }
            Some("unwatch") => {
                if let Some(w) = self.watches.get_mut(&key) {
                    w.subscribers.remove(&frame.subscriber);
                    self.watch_dirty = true;
                }
            }
            _ => {}
        }
    }

    /// A subscriber is gone: its watches go with it.
    fn forget_subscriber(&mut self, id: u64) {
        for w in self.watches.values_mut() {
            if w.subscribers.remove(&id) {
                self.watch_dirty = true;
            }
        }
    }

    /// A content read of `key` keeps it in the set for a minute.
    fn touch_watch(&mut self, key: &ContentKey) {
        let now = Instant::now();
        if let Some(w) = self.watches.get_mut(key) {
            w.last_read = Some(now);
        } else {
            self.watches.insert(
                key.clone(),
                Watch {
                    last_read: Some(now),
                    subscribers: std::collections::HashSet::new(),
                },
            );
            self.watch_dirty = true;
        }
    }

    /// Keep the watch set within its bounds and hand the worker what
    /// to poll: a key with no subscriber and no read for a minute goes,
    /// past the cap the least recently read goes, and only a running
    /// pane is polled. Taken when the set or a policy moved, and every
    /// few seconds for the idle rule.
    fn sweep_watches(&mut self) {
        let due = self
            .last_watch_sweep
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
        if !self.watch_dirty && !due {
            return;
        }
        self.watch_dirty = false;
        self.last_watch_sweep = Some(Instant::now());
        let now = Instant::now();
        self.watches.retain(|_, w| {
            !w.subscribers.is_empty() || w.last_read.is_some_and(|t| now - t < WATCH_IDLE)
        });
        while self.watches.len() > WATCH_CAP {
            let Some(oldest) = self
                .watches
                .iter()
                .min_by_key(|(_, w)| w.last_read)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.watches.remove(&oldest);
        }
        let keys: Vec<ContentKey> = self.watches.keys().cloned().collect();
        let mut jobs = Vec::new();
        for key in keys {
            let view = match key {
                ContentKey::Screen(_) => ContentView::Screen {
                    lines: SCREEN_LINES_CAP,
                },
                ContentKey::Conversation(_) => ContentView::LastResponse,
                ContentKey::RunOutput(..) => ContentView::Tail {
                    lines: RUN_LINES_CAP,
                },
                ContentKey::File(..) | ContentKey::StandingItems(_) => ContentView::Whole,
                // Ticket text and a diff are read once per request,
                // never watched.
                ContentKey::TicketText(..) | ContentKey::Diff(..) | ContentKey::Find(_) => continue,
            };
            if let Ok(job) = self.content_job(&key, view, None) {
                jobs.push(job);
            }
        }
        if let Some(content) = &self.content {
            content.set_watch(jobs);
        }
    }

    /// The job that reads `key`: its source resolved from the record
    /// (a running pane, a Claude Code transcript, a run's log) or the
    /// project (a pinned file), and the spec of the policy to mask it
    /// with, which the worker resolves. The error is a refusal's code
    /// and reason.
    fn content_job(
        &mut self,
        key: &ContentKey,
        view: ContentView,
        reply: Option<mpsc::SyncSender<RemoteReply>>,
    ) -> Result<ContentJob, (u16, &'static str, String)> {
        if let ContentKey::StandingItems(name) = key {
            return self.standing_items_job(key, name, view, reply);
        }
        if let ContentKey::File(project, path) = key {
            let Some(workspace) = self.core.workspace(*project) else {
                return Err((404, "not_found", "no such project".into()));
            };
            return Ok(ContentJob {
                key: key.clone(),
                source: Source::File {
                    root: workspace.project.root.clone(),
                    relative: path.clone(),
                },
                view,
                policies: vec![self.policy_spec(*project, None)],
                reply,
            });
        }
        let Some(id) = key.record() else {
            return Err((404, "not_found", "no such session".into()));
        };
        let Some(record) = self.core.session(id) else {
            return Err((404, "not_found", "no such session".into()));
        };
        let source = match key {
            ContentKey::Screen(_) => {
                if !self.core.is_running(id) {
                    return Err((400, "failed", "not running".into()));
                }
                Source::Pane(HostId(id.host_name()))
            }
            ContentKey::Conversation(_) => {
                if !matches!(record.kind, SessionKind::Agent(_)) {
                    return Err((
                        400,
                        "no_conversation",
                        "only an agent session has a conversation".into(),
                    ));
                }
                match &record.resume {
                    Some(handle) => Source::Transcript {
                        handle: handle.clone(),
                        root: self
                            .core
                            .workspace(record.project)
                            .map(|w| w.project.root.clone())
                            .unwrap_or_default(),
                        cwd: record.cwd.clone(),
                        others: self
                            .core
                            .workspaces()
                            .iter()
                            .filter(|w| w.project.id != record.project)
                            .map(|w| (w.project.id, w.project.root.clone()))
                            .collect(),
                        standing: record.standing.is_some(),
                    },
                    _ => {
                        return Err((
                            400,
                            "no_conversation",
                            "the session has not started a conversation yet".into(),
                        ));
                    }
                }
            }
            ContentKey::RunOutput(_, n) => {
                let Some(run) = record.runs.iter().find(|r| r.n == *n) else {
                    return Err((
                        404,
                        "no_run",
                        "no such run: it was never made, or its log was pruned".into(),
                    ));
                };
                Source::Log(scrollback_dir(&self.services.store.data_dir()).join(&run.log))
            }
            ContentKey::Diff(_, base, relative) => Source::Diff {
                root: self
                    .core
                    .workspace(record.project)
                    .map(|w| w.project.root.clone())
                    .unwrap_or_default(),
                base: base.clone(),
                relative: relative.clone(),
            },
            // A file and items are handled above, and ticket text and
            // a search have no record.
            ContentKey::File(..)
            | ContentKey::TicketText(..)
            | ContentKey::Find(_)
            | ContentKey::StandingItems(_) => {
                unreachable!("no record")
            }
        };
        Ok(ContentJob {
            key: key.clone(),
            source,
            view,
            policies: vec![self.policy_spec(record.project, Some(record))],
            reply,
        })
    }

    /// The job that masks a standing agent's items: a snapshot of them
    /// with their version, masked with the secrets of the agent's project
    /// and of its record's sets, as a session's text is. A name with no
    /// record answers `not_found`, so does a remade agent's before its
    /// record exists.
    fn standing_items_job(
        &self,
        key: &ContentKey,
        name: &str,
        view: ContentView,
        reply: Option<mpsc::SyncSender<RemoteReply>>,
    ) -> Result<ContentJob, (u16, &'static str, String)> {
        let not_found = || (404, "not_found", "no such standing agent".to_owned());
        let id = self
            .core
            .standing_record_named(name)
            .ok_or_else(not_found)?;
        let record = self.core.session(id).ok_or_else(not_found)?;
        let items = self
            .core
            .item_views(name, SystemTime::now())
            .ok_or_else(not_found)?;
        // The version rides in the value, so a held revision cannot hide
        // a new item even when the text is the same.
        let value = serde_json::json!({
            "agent": name,
            "version": self.core.items_rev(name),
            "items": items,
        });
        Ok(ContentJob {
            key: key.clone(),
            source: Source::Json(value),
            view,
            policies: vec![self.policy_spec(record.project, Some(record))],
            reply,
        })
    }

    /// The policies ticket text is masked with: one per project and
    /// stored environment set, not only the sets granted now, so text a
    /// child printed under a grant stays masked once the grant is taken
    /// back or its session is gone. Each set resolves alone, because
    /// resolving several as one overlay lets a later set's variable
    /// replace an earlier one's of the same name and leave that value
    /// unmasked. No ticket names the project it runs in, so every
    /// project is masked, which over-masks rather than leaks. The set
    /// loses its AWS method, which masks nothing and would make two
    /// methods an error.
    fn ticket_policy_specs(&self) -> Vec<PolicySpec> {
        let mut projects: Vec<PolicySpec> = self
            .core
            .workspaces()
            .iter()
            .map(|w| self.policy_spec(w.project.id, None))
            .collect();
        if projects.is_empty() {
            projects.push(self.policy_spec(ProjectId(uuid::Uuid::nil()), None));
        }
        let mut specs = Vec::new();
        for mut spec in projects {
            let sets = std::mem::take(&mut spec.sets);
            spec.project_sets = Vec::new();
            // The project's own and the global variables, with no set,
            // so a store with no sets still has a policy to resolve.
            specs.push(spec.clone());
            for mut set in sets {
                set.aws = None;
                let mut one = spec.clone();
                one.project_sets = vec![set.name.clone()];
                one.sets = vec![set];
                specs.push(one);
            }
        }
        specs
    }

    /// Send ticket text to the worker to be masked before it is
    /// serialized; the answer goes to `reply` from `observe`. False
    /// when the worker is missing or behind.
    fn submit_ticket_text(
        &self,
        ticket: Option<&str>,
        part: TicketPart,
        value: serde_json::Value,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> bool {
        let Some(content) = &self.content else {
            return false;
        };
        content.submit(ContentJob {
            key: ContentKey::TicketText(ticket.map(str::to_owned), part),
            source: Source::Json(value),
            view: ContentView::Whole,
            policies: self.ticket_policy_specs(),
            reply: Some(reply.clone()),
        })
    }

    /// [`Self::submit_ticket_text`] for a route: deferred, or refused
    /// `busy`.
    fn serve_ticket_text(
        &self,
        request: &RemoteRequest,
        ticket: Option<&str>,
        part: TicketPart,
        value: serde_json::Value,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        if self.submit_ticket_text(ticket, part, value, reply) {
            Served::Deferred
        } else {
            Served::Now(self.refuse(
                request,
                503,
                "busy",
                "the content worker is behind; try again",
                true,
            ))
        }
    }

    /// What names a policy, from the core: the project's environment
    /// and the sets it and the session may use, with the epoch. The
    /// values are read on the worker.
    fn policy_spec(&self, project: ProjectId, record: Option<&SessionRecord>) -> PolicySpec {
        let workspace = self.core.workspace(project);
        PolicySpec {
            epoch: self.policy_epoch,
            project,
            root: workspace
                .map(|w| w.project.root.clone())
                .unwrap_or_default(),
            global: self.core.settings().env.clone(),
            project_env: workspace.map(|w| w.project.env.clone()).unwrap_or_default(),
            sets: self.core.settings().env_sets.clone(),
            project_sets: workspace
                .map(|w| w.project.env_sets.clone())
                .unwrap_or_default(),
            record_sets: record.map(|r| r.env_sets.clone()).unwrap_or_default(),
        }
    }

    /// A session's redaction policy on the frame, for the control
    /// socket's own screen read.
    fn resolve_policy(&self, id: RecordId) -> Result<Policy, String> {
        let Some(record) = self.core.session(id) else {
            return Err("no such session".into());
        };
        content::resolve_policy(
            &self.policy_spec(record.project, Some(record)),
            &*self.services.secrets,
        )
    }

    /// The content reads by path: the screen, the conversation page or
    /// the last response, and a run's output, each a key and a view
    /// for the worker.
    fn remote_content_route(
        &mut self,
        request: &RemoteRequest,
        segments: &[&str],
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        if let ["projects", project, "files", path @ ..] = segments {
            return self.remote_file_route(request, project, path, reply);
        }
        let id = match parse_uuid("session", segments[1]) {
            Ok(id) => RecordId(id),
            Err(reason) => return Served::Now(self.refuse(request, 400, "failed", &reason, true)),
        };
        let (key, view) = match segments {
            [_, _, "screen"] => (
                ContentKey::Screen(id),
                ContentView::Screen {
                    lines: Self::lines_param(request, 40, SCREEN_LINES_CAP),
                },
            ),
            [_, _, "last-response"] => (ContentKey::Conversation(id), ContentView::LastResponse),
            [_, _, "files"] => (ContentKey::Conversation(id), ContentView::Files),
            [_, _, "diff", base, path @ ..] => match Self::diff_params(base, path) {
                Ok((base, relative)) => (ContentKey::Diff(id, base, relative), ContentView::Diff),
                Err(reason) => {
                    return Served::Now(self.refuse(request, 400, "bad_request", reason, true));
                }
            },
            [_, _, "conversation", n] => match n.parse::<usize>() {
                Ok(n) if n >= 1 => (ContentKey::Conversation(id), ContentView::Turn { n }),
                _ => {
                    return Served::Now(self.refuse(
                        request,
                        400,
                        "bad_request",
                        "the turn is a number",
                        true,
                    ));
                }
            },
            [_, _, "conversation"] => {
                let from = match Self::page_from(request) {
                    Ok(from) => from,
                    Err(reason) => {
                        return Served::Now(self.refuse(request, 400, "bad_request", reason, true));
                    }
                };
                let limit = request
                    .param("limit")
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(PAGE_TURNS_DEFAULT)
                    .clamp(1, PAGE_TURNS_CAP);
                (
                    ContentKey::Conversation(id),
                    ContentView::Page { from, limit },
                )
            }
            [_, _, "runs", n, "output"] => {
                let Ok(n) = n.parse::<u32>() else {
                    return Served::Now(self.refuse(
                        request,
                        400,
                        "bad_request",
                        "the run is a number",
                        true,
                    ));
                };
                (
                    ContentKey::RunOutput(id, n),
                    ContentView::Tail {
                        lines: Self::lines_param(request, 200, RUN_LINES_CAP),
                    },
                )
            }
            _ => {
                return Served::Now(self.refuse(
                    request,
                    404,
                    "not_found",
                    "no such endpoint",
                    true,
                ));
            }
        };
        self.remote_content(request, &key, view, reply)
    }

    /// A diff's base, a commit as the files list named it, and its
    /// path, as [`decoded_relative_path`] reads it.
    fn diff_params(base: &str, path: &[&str]) -> Result<(String, PathBuf), &'static str> {
        if !(4..=64).contains(&base.len()) || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("base is a commit, as the files list names it");
        }
        Ok((base.to_owned(), decoded_relative_path(path)?))
    }

    /// Where a page is anchored, from `from` (a turn number or `last`)
    /// or `before` (a turn number), which do not go together.
    fn page_from(request: &RemoteRequest) -> Result<PageFrom, &'static str> {
        match (request.param("from"), request.param("before")) {
            (None, None) => Ok(PageFrom::Turn(1)),
            (Some("last"), None) => Ok(PageFrom::Last),
            (Some(n), None) => match n.parse::<usize>() {
                Ok(n) if n >= 1 => Ok(PageFrom::Turn(n)),
                _ => Err("from is a turn number or last"),
            },
            (None, Some(n)) => match n.parse::<usize>() {
                Ok(n) if n >= 1 => Ok(PageFrom::Before(n)),
                _ => Err("before is a turn number"),
            },
            (Some(_), Some(_)) => Err("from and before do not go together"),
        }
    }

    /// A pinned file by its project and its path under the root; the
    /// path is decoded and checked here ([`decoded_relative_path`])
    /// before the walk checks it again.
    fn remote_file_route(
        &mut self,
        request: &RemoteRequest,
        project: &str,
        path: &[&str],
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        let project = match parse_uuid("project", project) {
            Ok(id) => ProjectId(id),
            Err(reason) => {
                return Served::Now(self.refuse(request, 400, "failed", &reason, true));
            }
        };
        let relative = match decoded_relative_path(path) {
            Ok(relative) => relative,
            Err(reason) => {
                return Served::Now(self.refuse(request, 400, "bad_request", reason, true));
            }
        };
        self.remote_content(
            request,
            &ContentKey::File(project, relative),
            ContentView::Whole,
            reply,
        )
    }

    /// `files.find`: the files of every project whose path matches `q`,
    /// best first, each with its project, so a device can open a file
    /// it cannot otherwise name. Only paths the file route would serve
    /// are listed (under a project's root, not ignored). The walk runs
    /// on the content worker.
    fn remote_find(
        &mut self,
        request: &RemoteRequest,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        let query = request
            .param("q")
            .and_then(content::percent_decoded)
            .map(|q| q.trim().to_owned())
            .filter(|q| !q.is_empty() && q.chars().count() <= FIND_QUERY_CAP);
        let Some(query) = query else {
            return Served::Now(self.refuse(
                request,
                400,
                "bad_request",
                "q is the text to look for, percent-encoded, at most 200 characters",
                true,
            ));
        };
        let limit = request
            .param("limit")
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(FIND_HITS)
            .clamp(1, FIND_HITS_CAP);
        let roots = self
            .core
            .workspaces()
            .iter()
            .map(|w| content::FindRoot {
                project: w.project.id,
                root: w.project.root.clone(),
                shown: w.project.shown.clone(),
            })
            .collect();
        let job = ContentJob {
            key: ContentKey::Find(query.clone()),
            source: Source::Find {
                roots,
                query,
                limit,
            },
            view: ContentView::Find,
            // Paths are not masked, but every job names a policy.
            policies: vec![self.policy_spec(ProjectId(uuid::Uuid::nil()), None)],
            reply: Some(reply.clone()),
        };
        let submitted = self.content.as_ref().is_some_and(|c| c.submit(job));
        if !submitted {
            return Served::Now(self.refuse(
                request,
                503,
                "busy",
                "the content worker is behind; try again",
                true,
            ));
        }
        Served::Deferred
    }

    /// A device's content read: the frame checks the record and
    /// resolves the policy, the worker reads and masks, and the reply
    /// goes out on the connection's channel once the frame has stamped
    /// it.
    fn remote_content(
        &mut self,
        request: &RemoteRequest,
        key: &ContentKey,
        view: ContentView,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        let job = match self.content_job(key, view, Some(reply.clone())) {
            Ok(job) => job,
            Err((status, code, reason)) => {
                return Served::Now(self.refuse(request, status, code, &reason, true));
            }
        };
        let Some(content) = &self.content else {
            return Served::Now(self.refuse(request, 503, "busy", "no content worker", true));
        };
        if !content.submit(job) {
            return Served::Now(self.refuse(
                request,
                503,
                "busy",
                "the content worker is behind; try again",
                true,
            ));
        }
        self.touch_watch(key);
        Served::Deferred
    }

    /// The `lines` a read asks for, within `cap`.
    fn lines_param(request: &RemoteRequest, default: usize, cap: usize) -> usize {
        request
            .param("lines")
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(default)
            .clamp(1, cap)
    }

    /// Dispatch's tickets as the core lists them (§4.7), masked.
    fn remote_tickets(
        &self,
        request: &RemoteRequest,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        let mut listing = self.core.ticket_listing();
        listing.fit(TICKET_LIST_BUDGET);
        let value = serde_json::to_value(listing).unwrap_or_default();
        self.serve_ticket_text(request, None, TicketPart::List, value, reply)
    }

    /// One ticket with its body, attempts and lanes, masked.
    fn remote_ticket(
        &self,
        request: &RemoteRequest,
        ticket: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        let rounds = self.plan_rounds(ticket);
        let Some(detail) = self.core.ticket_detail(ticket, &rounds) else {
            return Served::Now(self.refuse(request, 404, "not_found", "no such ticket", true));
        };
        let value = serde_json::to_value(detail).unwrap_or_default();
        self.serve_ticket_text(request, Some(ticket), TicketPart::Detail, value, reply)
    }

    /// The plan review rounds of ticket `id` found on disk now, beside
    /// every review's copy: the runner records none of them, and listing
    /// on each read shows a round the moment its file is written, for
    /// every lane and every earlier review.
    fn plan_rounds(&self, id: &str) -> Vec<crate::core::tickets::PlanRound> {
        self.core
            .plan_review_subjects(id)
            .into_iter()
            .flat_map(|(stage, n, subject)| {
                let names = subject
                    .parent()
                    .map(|dir| self.services.round_files.names(dir))
                    .unwrap_or_default();
                crate::core::tickets::plan_rounds(&stage, n, &subject, &names)
            })
            .collect()
    }

    /// A decide, a resume or a close on a ticket under `control` scope, checked
    /// against the last status here (the decision pending, the answer
    /// among its options, a note where one is needed) and then the
    /// Mac's own action; Dispatch's answer reaches the device through
    /// `answer_ticket_call`. A decision already answered as asked is
    /// answered again from the record. While a command is under way, the
    /// same device's repeat of it waits for the same answer and sends
    /// nothing; anything else on its key is `in_flight`.
    fn remote_ticket_command(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        ticket: &str,
        verb: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        if device.scope != Scope::Control {
            return Served::Now(self.refuse(
                request,
                403,
                "scope",
                "this device reads only; raise its scope on the host",
                true,
            ));
        }
        let Some(t) = self.core.ticket(ticket).cloned() else {
            return Served::Now(self.refuse(request, 404, "not_found", "no such ticket", true));
        };
        if !self.core.dispatch_state().connected {
            return Served::Now(self.refuse(
                request,
                503,
                "dispatch_off",
                "Dispatch is not running on the host",
                true,
            ));
        }
        let mut call = match verb {
            "decide" => match self.ticket_decide_call(request, &t, reply) {
                Ok(call) => call,
                Err(served) => return served,
            },
            "close" => Body::Close {
                ticket: t.id.clone(),
                reason: None,
                by: None,
            },
            "park" => match self.ticket_park_call(request, &t) {
                Ok(call) => call,
                Err(served) => return served,
            },
            _ => Body::Resume {
                ticket: t.id.clone(),
            },
        };
        // An agent's decision, close or park carries its name, which
        // Dispatch stamps and holds to the supervisor's table; the name
        // is the device's as paired, never one the body gave.
        let agent_by = device.agent.then(|| agent_name(device));
        match &mut call {
            Body::Decide { by, .. } | Body::Close { by, .. } | Body::Park { by, .. } => {
                by.clone_from(&agent_by);
            }
            _ => {}
        }
        // Before the status is asked: a repeat of a command whose first
        // try already moved the ticket is still that command.
        if let Some(served) = self.join_ticket_call(request, device, &call, reply) {
            return served;
        }
        if let Some(refusal) = self.ticket_state_refusal(request, &t, &call) {
            return Served::Now(refusal);
        }
        let action = match &call {
            Body::Decide { .. } | Body::Close { .. } if agent_by.is_some() => {
                AppAction::DispatchBody(call.clone())
            }
            Body::Park { .. } => AppAction::DispatchBody(call.clone()),
            Body::Decide {
                ticket,
                decision,
                answer,
                note,
                ..
            } => AppAction::DispatchDecide {
                ticket: ticket.clone(),
                decision: decision.clone(),
                answer: answer.clone(),
                note: note.clone(),
            },
            Body::Close { .. } => AppAction::DispatchClose(t.id.clone()),
            _ => AppAction::DispatchResume(t.id.clone()),
        };
        // `record_ticket_call` takes this when the core's call is run.
        self.ticket_claim = Some((device.id, reply.clone()));
        self.dispatch_inner(action);
        // Still here when the core sent no call, so no answer will come.
        if self.ticket_claim.take().is_some() {
            return Served::Now(self.refuse(
                request,
                503,
                "dispatch_off",
                "Dispatch is not running on the host",
                true,
            ));
        }
        Served::Deferred
    }

    /// `call` against the commands under way: the same device's repeat of
    /// one joins those waiting on it, any other on its key is refused,
    /// and `None` means nothing is under way there.
    fn join_ticket_call(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        call: &Body,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Option<Served> {
        let key = ticket_call_key(call);
        let under_way = self
            .ticket_calls
            .iter_mut()
            .find(|c| c.in_flight() && ticket_call_key(&c.call) == key)?;
        if under_way.origin == CallOrigin::Device(device.id) && under_way.call == *call {
            under_way.waiters.push(reply.clone());
            return Some(Served::Deferred);
        }
        let message = if matches!(call, Body::Decide { .. }) {
            "another answer to this decision is under way; read the ticket again"
        } else {
            "another command on this ticket is under way; read the ticket again"
        };
        Some(Served::Now(self.refuse(
            request,
            409,
            "in_flight",
            message,
            true,
        )))
    }

    /// The refusal of a close, park or resume the ticket's last status
    /// does not allow. A decide is checked as its call is built.
    fn ticket_state_refusal(
        &self,
        request: &RemoteRequest,
        t: &crate::ports::dispatch::TicketView,
        call: &Body,
    ) -> Option<RemoteReply> {
        let (code, message) = match call {
            Body::Close { .. } if !t.closable => (
                "not_closable",
                format!("the ticket is {}; it cannot be closed now", t.state),
            ),
            Body::Park { .. } if t.state != "active" => (
                "not_active",
                format!("the ticket is {}; only an active ticket is parked", t.state),
            ),
            Body::Resume { .. } if t.state != "parked" => (
                "not_parked",
                format!("the ticket is {}, not parked", t.state),
            ),
            _ => return None,
        };
        Some(self.refuse(request, 409, code, &message, true))
    }

    /// Note a ticket command about to be sent, as the claiming device's
    /// or else the Mac's own. Any other call is not noted.
    fn record_ticket_call(&mut self, call: &Body) {
        if ticket_call_key(call).is_none() {
            return;
        }
        let (origin, waiters) = match self.ticket_claim.take() {
            Some((device, reply)) => (CallOrigin::Device(device), vec![reply]),
            None => (CallOrigin::Mac, Vec::new()),
        };
        self.ticket_calls.push(TicketCall {
            call: call.clone(),
            origin,
            waiters,
            started: Instant::now(),
        });
    }

    /// Dispatch's answer to a ticket command, sent to every request
    /// waiting on it. The port answers in the order it was called, so the
    /// oldest equal call is the one answered, whoever started it.
    fn answer_ticket_call(&mut self, body: &Body, result: &Result<Reply, String>) {
        let Some(at) = self.ticket_calls.iter().position(|c| c.call == *body) else {
            return;
        };
        let pending = self
            .ticket_calls
            .remove(at)
            .waiters
            .into_iter()
            .map(|reply| (reply, None))
            .collect();
        self.answer_waiting(body, result, pending);
    }

    // Test-only hooks, not part of the app's surface.

    /// How many device requests wait on a ticket command under way. For
    /// tests, which cannot otherwise see that a repeat was taken.
    #[doc(hidden)]
    #[must_use]
    pub fn ticket_calls_waiting(&self) -> usize {
        self.ticket_calls.iter().map(|c| c.waiters.len()).sum()
    }

    /// Make every ticket command under way as old as the answer timeout.
    /// For tests, which would otherwise wait it out.
    ///
    /// # Panics
    /// When the machine's clock has not run for that long yet.
    #[doc(hidden)]
    pub fn age_ticket_calls(&mut self) {
        for c in &mut self.ticket_calls {
            c.started = c
                .started
                .checked_sub(remote::ANSWER_TIMEOUT)
                .expect("the clock ran past the timeout");
        }
    }

    /// The refusal of a command to a device without `control` scope.
    fn control_only(&self, request: &RemoteRequest, device: &PairedDevice) -> Option<RemoteReply> {
        (device.scope != Scope::Control).then(|| {
            self.refuse(
                request,
                403,
                "scope",
                "this device reads only; raise its scope on the host",
                true,
            )
        })
    }

    /// The JSON body of a request and its `op`, trimmed, or the 400
    /// that says which was wrong.
    fn body_op(&self, request: &RemoteRequest) -> Result<(serde_json::Value, String), RemoteReply> {
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return Err(self.refuse(request, 400, "bad_request", "the body is not JSON", true));
        };
        let op = body
            .get("op")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        if op.is_empty() || op.len() > OP_CAP {
            return Err(self.refuse(
                request,
                400,
                "bad_request",
                "op is the operation id, 1 to 64 characters",
                true,
            ));
        }
        Ok((body, op))
    }

    /// The refusal of a call to Dispatch while no runner answers.
    fn dispatch_off(&self, request: &RemoteRequest) -> Option<RemoteReply> {
        (!self.core.dispatch_state().connected).then(|| {
            self.refuse(
                request,
                503,
                "dispatch_off",
                "Dispatch is not running on the host",
                true,
            )
        })
    }

    /// Send `call` to Dispatch for a device, its answer going to the
    /// device through `answer_ticket_reply`.
    fn ask_dispatch(
        &mut self,
        call: Body,
        reply: &mpsc::SyncSender<RemoteReply>,
        op: Option<String>,
    ) {
        // The same owner-channel message already waiting on Dispatch
        // (a retried or repeated op) shares its one answer; a second
        // body would be typed twice and answered once.
        let waiting = matches!(call, Body::SupervisorAsk { .. })
            && self
                .ticket_replies
                .iter()
                .any(|r| same_call(&r.call, &call));
        self.ticket_replies.push(TicketReply {
            call: call.clone(),
            reply: reply.clone(),
            asked: Instant::now(),
            op,
        });
        if !waiting {
            self.dispatch_inner(AppAction::DispatchBody(call));
        }
    }

    /// A project's brief from Dispatch, masked as ticket text is.
    /// `project` is Dispatch's name for it, as tickets carry.
    fn remote_brief(
        &mut self,
        request: &RemoteRequest,
        project: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        if let Some(off) = self.dispatch_off(request) {
            return Served::Now(off);
        }
        self.ask_dispatch(
            Body::Brief {
                project: project.to_owned(),
            },
            reply,
            None,
        );
        Served::Deferred
    }

    /// A ticket's report, as `dispatch report <ticket> --json` prints
    /// it, masked as ticket text is.
    fn remote_report(
        &mut self,
        request: &RemoteRequest,
        ticket: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        if self.core.ticket(ticket).is_none() {
            return Served::Now(self.refuse(request, 404, "not_found", "no such ticket", true));
        }
        if let Some(off) = self.dispatch_off(request) {
            return Served::Now(off);
        }
        self.ask_dispatch(
            Body::Report {
                ticket: ticket.to_owned(),
            },
            reply,
            None,
        );
        Served::Deferred
    }

    /// Queue an agent's message to a project's supervisor (the owner
    /// channel) and answer with the message queued.
    ///
    /// Only a `control` device the owner paired as an agent may, so a
    /// headset never types into a supervisor this way. The sender is the
    /// device's name as paired. Dispatch types the message once the pane
    /// is ready, and a repeat of the device's op is answered with the
    /// message it made.
    fn remote_ask(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        project: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        if let Some(refused) = self.control_only(request, device) {
            return Served::Now(refused);
        }
        if !device.agent {
            return Served::Now(self.refuse(
                request,
                403,
                "agent_only",
                "only a device paired as an agent messages a supervisor",
                true,
            ));
        }
        let (body, op) = match self.body_op(request) {
            Ok(parsed) => parsed,
            Err(refused) => return Served::Now(refused),
        };
        let field = |name: &str| body.get(name).and_then(|v| v.as_str()).map(str::trim);
        let text = field("text").unwrap_or_default();
        if text.is_empty() || text.len() > SEND_BYTES_CAP {
            return Served::Now(self.refuse(
                request,
                400,
                "bad_request",
                "text is the message, 1 byte to 16 KiB",
                true,
            ));
        }
        let key = format!("{}/{op}", device.id);
        if let Some(a) = self.asks_by_op.get(&key).cloned() {
            let value = ask_json(&a);
            return self.serve_ticket_text(
                request,
                Some(project),
                TicketPart::Ask(a.id.clone()),
                value,
                reply,
            );
        }
        if let Some(off) = self.dispatch_off(request) {
            return Served::Now(off);
        }
        self.ask_dispatch(
            Body::SupervisorAsk {
                project: project.to_owned(),
                text: text.to_owned(),
                by: agent_name(device),
                device: Some(device.id.to_string()),
            },
            reply,
            Some(key),
        );
        Served::Deferred
    }

    /// Keep the message an op made, bounded: the oldest goes once the
    /// map is full, which costs only a repeat's idempotency.
    fn remember_ask(&mut self, key: String, ask: dispatch_control::AskView) {
        if self.asks_by_op.insert(key.clone(), ask).is_none() {
            self.ask_op_order.push_back(key);
        }
        while self.ask_op_order.len() > ASK_OPS_KEPT {
            if let Some(old) = self.ask_op_order.pop_front() {
                self.asks_by_op.remove(&old);
            }
        }
    }

    /// Where an owner-channel message stands: `queued` (with why it
    /// waits), `typed`, `delivered` once its header is in the
    /// supervisor's transcript, `answered` with the supervisor's reply
    /// once the turn it was typed as has ended, or `dropped` or
    /// `withdrawn`. The reply is read from the conversation it was typed
    /// into and masked with its project's secrets, as every conversation
    /// read is. Only the device that sent it reads it: another device's
    /// id answers as an unknown one.
    fn remote_ask_status(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        project: &str,
        id: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        if content::ask_number(id).is_none() {
            return Served::Now(self.refuse(
                request,
                400,
                "bad_request",
                "the id is the message's, ask- and 12 hex digits",
                true,
            ));
        }
        if let Some(off) = self.dispatch_off(request) {
            return Served::Now(off);
        }
        self.ask_dispatch(
            Body::SupervisorAskStatus {
                project: project.to_owned(),
                id: id.to_owned(),
                device: Some(device.id.to_string()),
            },
            reply,
            None,
        );
        Served::Deferred
    }

    /// Take back an owner-channel message while it is still queued: as
    /// the ask itself, only a `control` device paired as an agent, and
    /// only the one that sent it. Refused `not_queued` once a delivery
    /// carries it; withdrawing it again answers with it as it stands.
    fn remote_ask_withdraw(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        project: &str,
        id: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        if let Some(refused) = self.control_only(request, device) {
            return Served::Now(refused);
        }
        if !device.agent {
            return Served::Now(self.refuse(
                request,
                403,
                "agent_only",
                "only a device paired as an agent messages a supervisor",
                true,
            ));
        }
        if content::ask_number(id).is_none() {
            return Served::Now(self.refuse(
                request,
                400,
                "bad_request",
                "the id is the message's, ask- and 12 hex digits",
                true,
            ));
        }
        if let Some(off) = self.dispatch_off(request) {
            return Served::Now(off);
        }
        self.ask_dispatch(
            Body::SupervisorAskWithdraw {
                project: project.to_owned(),
                id: id.to_owned(),
                device: device.id.to_string(),
            },
            reply,
            None,
        );
        Served::Deferred
    }

    /// A supervisor session's standing from the core: whether its pane
    /// runs and why a prompt now would be refused. A session the core
    /// does not know reads as not running.
    fn supervisor_standing(&self, session: &str) -> (bool, Option<String>) {
        uuid::Uuid::parse_str(session)
            .ok()
            .and_then(|id| self.core.session_view(RecordId(id), SystemTime::now()))
            .map_or((false, None), |v| {
                (v.liveness == wire::Liveness::Running, v.prompt_refusal)
            })
    }

    /// Dispatch's view of an owner-channel message with the supervisor's
    /// standing, and a queued one's reason, filled in from the core.
    fn with_standing(&self, mut a: dispatch_control::AskView) -> dispatch_control::AskView {
        let current = self
            .core
            .dispatch_state()
            .status
            .projects
            .iter()
            .find(|p| p.name == a.project)
            .and_then(|p| p.supervisor.as_ref())
            .and_then(|s| s.session.clone());
        let Some(session) = a.to.clone().or(current) else {
            return a;
        };
        let (running, refusal) = self.supervisor_standing(&session);
        a.supervisor = Some(dispatch_control::supervisor_state(
            running,
            refusal.as_deref(),
        ));
        if a.state == "queued" {
            a.reason = Some(dispatch_control::queued_reason(running, refusal.as_deref()));
        }
        a
    }

    /// A delivered message's standing from the conversation it was
    /// typed into; without a transcript to read it is `delivered` with
    /// no reply.
    fn answer_delivered_ask(
        &mut self,
        project: &str,
        ask: &dispatch_control::AskView,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) {
        let record = ask
            .session
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .map(RecordId);
        let job = record
            .zip(content::ask_number(&ask.id))
            .and_then(|(id, n)| {
                if let Some(job) = self.past_ask_job(project, id, ask, n, reply) {
                    return Some(job);
                }
                self.content_job(
                    &ContentKey::Conversation(id),
                    ContentView::AskReply { id: n },
                    Some(reply.clone()),
                )
                .ok()
            });
        if let Some(job) = job
            && self.content.as_ref().is_some_and(|c| c.submit(job))
        {
            return;
        }
        let value = ask_json(ask);
        if !self.submit_ticket_text(Some(project), TicketPart::Ask(ask.id.clone()), value, reply) {
            let _ = reply.try_send(RemoteReply::new(
                503,
                self.error_json("busy", "the content worker is behind; try again"),
                true,
            ));
        }
    }

    /// The read of a message typed into a conversation the supervisor
    /// has since left (a `/clear` moved the record on): its handle is
    /// the one the message went to, its file beside the current
    /// transcript, so no path Dispatch sent is opened. Keyed as ticket
    /// text, not under the record, so the read moves neither the
    /// record's cache nor its revision and emits no `changed`; masked
    /// with the record's policy. `None` while the record still holds
    /// that conversation, or when nothing names one.
    fn past_ask_job(
        &self,
        project: &str,
        id: RecordId,
        ask: &dispatch_control::AskView,
        n: u64,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Option<ContentJob> {
        let record = self.core.session(id)?;
        let resume = ask.resume.as_deref()?;
        let Some(ResumeHandle::ClaudeCode {
            session_id,
            transcript: Some(current),
        }) = &record.resume
        else {
            return None;
        };
        let past = uuid::Uuid::parse_str(resume).ok()?;
        if past == *session_id {
            return None;
        }
        let path = current.parent()?.join(format!("{past}.jsonl"));
        Some(ContentJob {
            key: ContentKey::TicketText(Some(project.to_owned()), TicketPart::Ask(ask.id.clone())),
            source: Source::PastTranscript {
                handle: ResumeHandle::ClaudeCode {
                    session_id: past,
                    transcript: Some(path),
                },
            },
            view: ContentView::AskReply { id: n },
            policies: vec![self.policy_spec(record.project, Some(record))],
            reply: Some(reply.clone()),
        })
    }

    /// A new run of a command session under `control` scope (§4.3):
    /// only a command record the owner made, or a project entry the
    /// owner approved in the Run tab, and only while it is not running.
    /// The run goes through `serve` under the device's op, so it is
    /// logged before it starts and never started twice for one op.
    fn remote_run(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        session: &str,
    ) -> RemoteReply {
        if let Some(refused) = self.control_only(request, device) {
            return refused;
        }
        let (_, op) = match self.body_op(request) {
            Ok(parsed) => parsed,
            Err(refused) => return refused,
        };
        let op = op.as_str();
        let record = parse_uuid("session", session)
            .ok()
            .and_then(|id| self.core.session(RecordId(id)))
            .cloned();
        let Some(record) = record else {
            return self.refuse(request, 404, "not_found", "no such session", true);
        };
        // A repeat of an op that ran is answered from the log below,
        // whatever the record is doing now.
        if self.replied(op).is_none() {
            if !matches!(record.kind, SessionKind::Command) {
                return self.refuse(
                    request,
                    409,
                    "not_a_command",
                    "only a command session is run; a service is started on the host",
                    true,
                );
            }
            if !record.runnable() {
                return self.refuse(
                    request,
                    409,
                    "not_approved",
                    "this entry from .switchboard/project.json is not approved; the owner approves it in the Run tab",
                    true,
                );
            }
            if self.core.is_running(record.id) {
                return self.refuse(request, 409, "running", "the command is running", true);
            }
        }
        let reply = self.serve_from(
            &wire::Request::new(
                op,
                wire::Body::SessionRun {
                    session: session.to_owned(),
                },
            ),
            Origin::Owner,
        );
        if let wire::Reply::Failed { reason } = &reply {
            if reason.starts_with("interrupted") {
                return self.refuse(request, 409, "interrupted", reason, true);
            }
            return self.remote_reply(request, &reply, STRING_CAP);
        }
        let run = self
            .core
            .session(record.id)
            .and_then(|r| r.runs.last())
            .map(|r| r.n);
        self.envelope(
            200,
            &serde_json::json!({ "session": session, "run": run }),
            true,
        )
    }

    /// The owner's answers to a standing agent's items under `control`
    /// scope, through `standing.answer`: recorded as tapped and typed
    /// into the pane when it is between turns, as the Mac card's Send
    /// does. A device paired as an agent is refused, so an agent never
    /// answers its own items as the owner. The send goes through
    /// `serve_from` under the device's op, so it is logged before it
    /// types and a repeat is answered from the log.
    fn remote_item_answer(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        name: &str,
    ) -> RemoteReply {
        if let Some(refused) = self.control_only(request, device) {
            return refused;
        }
        if device.agent {
            return self.refuse(
                request,
                403,
                "owner_only",
                "a device paired as an agent does not answer items",
                true,
            );
        }
        if !crate::core::standing::valid_standing_name(name) {
            return self.refuse(request, 404, "not_found", "no such standing agent", true);
        }
        let (body, op) = match self.body_op(request) {
            Ok(parsed) => parsed,
            Err(refused) => return refused,
        };
        let list = |field: &str, value_name: &str| -> Option<Vec<(String, String)>> {
            let Some(value) = body.get(field) else {
                return Some(Vec::new());
            };
            value
                .as_array()?
                .iter()
                .map(|pair| {
                    let text = |name: &str| pair.get(name)?.as_str().map(str::to_owned);
                    let (key, value) = (text("key")?, text(value_name)?);
                    (key.len() <= STRING_CAP && value.len() <= STRING_CAP).then_some((key, value))
                })
                .collect()
        };
        let (Some(answers), Some(own)) = (list("answers", "word"), list("own", "text")) else {
            return self.refuse(
                request,
                400,
                "bad_request",
                "answers is a list of {key, word} and own a list of {key, text}",
                true,
            );
        };
        let answers = answers
            .into_iter()
            .map(|(key, word)| wire::ItemPick { key, word })
            .collect();
        let own = own
            .into_iter()
            .map(|(key, text)| wire::ItemOwn { key, text })
            .collect();
        let reply = self.serve_from(
            &wire::Request::new(
                &op,
                wire::Body::StandingAnswer {
                    name: name.to_owned(),
                    answers,
                    own,
                },
            ),
            Origin::Owner,
        );
        if let wire::Reply::Failed { reason } = &reply
            && reason.starts_with("interrupted")
        {
            return self.refuse(request, 409, "interrupted", reason, true);
        }
        self.remote_reply(request, &reply, STRING_CAP)
    }

    /// A new project under `control` scope, through `project.add` with
    /// the device's op as the key. The root must be a directory strictly
    /// below a folder of the host user's home with no dot-component, so
    /// the one extra thing a root grants, `file.read` under it, never
    /// reaches the home directory itself or its dotfiles.
    fn remote_add_project(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
    ) -> RemoteReply {
        if let Some(refused) = self.control_only(request, device) {
            return refused;
        }
        let (body, op) = match self.body_op(request) {
            Ok(parsed) => parsed,
            Err(refused) => return refused,
        };
        let field = |name: &str| body.get(name).and_then(|v| v.as_str()).map(str::trim);
        let name = field("name").unwrap_or_default();
        if name.is_empty() || name.len() > NAME_CAP {
            return self.refuse(
                request,
                400,
                "bad_request",
                "name is the project's name, 1 to 128 bytes",
                true,
            );
        }
        let home = self
            .remote_home
            .clone()
            .or_else(|| directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()));
        let root = field("root")
            .zip(home)
            .and_then(|(root, home)| project_root_below_home(Path::new(root), &home));
        let Some(root) = root else {
            return self.refuse(
                request,
                400,
                "bad_root",
                "root is an existing directory inside a folder of the host's home, with no dot-folder on the way",
                true,
            );
        };
        let given = field("space").filter(|s| !s.is_empty()).map(str::to_owned);
        let chosen = given.or_else(|| {
            self.core
                .default_project_space()
                .map(|space| space.0.to_string())
        });
        let Some(space) = chosen else {
            return self.refuse(request, 400, "bad_request", "space is required", true);
        };
        let reply = self.serve_from(
            &wire::Request::new(
                op,
                wire::Body::ProjectAdd {
                    space,
                    name: name.to_owned(),
                    root,
                },
            ),
            Origin::Owner,
        );
        self.remote_reply(request, &reply, STRING_CAP)
    }

    /// The `park` call a request asks for, with the body's `reason` if it
    /// gave one, or the refusal of a reason too long.
    fn ticket_park_call(
        &self,
        request: &RemoteRequest,
        t: &crate::ports::dispatch::TicketView,
    ) -> Result<Body, Served> {
        let reason = serde_json::from_slice::<serde_json::Value>(&request.body)
            .ok()
            .and_then(|b| b.get("reason")?.as_str().map(str::trim).map(str::to_owned))
            .filter(|r| !r.is_empty());
        if reason.as_ref().is_some_and(|r| r.len() > STRING_CAP) {
            return Err(Served::Now(self.refuse(
                request,
                400,
                "bad_request",
                "the reason is too long",
                true,
            )));
        }
        Ok(Body::Park {
            ticket: t.id.clone(),
            reason,
            by: None,
        })
    }

    /// The `decide` call a request's body asks for, or the refusal.
    fn ticket_decide_call(
        &self,
        request: &RemoteRequest,
        t: &crate::ports::dispatch::TicketView,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Result<Body, Served> {
        let bad = |message: &str| {
            Err(Served::Now(self.refuse(
                request,
                400,
                "bad_request",
                message,
                true,
            )))
        };
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return bad("the body is not JSON");
        };
        let field = |name: &str| body.get(name).and_then(|v| v.as_str()).map(str::trim);
        let (Some(decision), Some(answer)) = (field("decision"), field("answer")) else {
            return bad("decision (its id) and answer are required");
        };
        if answer.is_empty() || answer.len() > STRING_CAP {
            return bad("answer is the option chosen, or the options joined by commas");
        }
        let note = field("note").filter(|n| !n.is_empty()).map(str::to_owned);
        if note.as_ref().is_some_and(|n| n.len() > LONG_TEXT_CAP) {
            return bad("the note is over 64 KiB");
        }
        let Some(d) = t.decisions.iter().find(|d| d.id == decision) else {
            return Err(Served::Now(self.refuse(
                request,
                404,
                "not_found",
                "no such decision on the ticket",
                true,
            )));
        };
        if d.state != "pending" {
            if d.answer.as_deref() == Some(answer) {
                let value = serde_json::json!({
                    "decision": crate::core::tickets::TicketDecision::from(d),
                });
                return Err(self.serve_ticket_text(
                    request,
                    Some(&t.id),
                    TicketPart::Detail,
                    value,
                    reply,
                ));
            }
            return Err(Served::Now(self.refuse(
                request,
                409,
                "answered",
                &format!("the decision is {}", d.state),
                true,
            )));
        }
        let chosen: Vec<&str> = if d.multiple {
            answer.split(',').map(str::trim).collect()
        } else {
            vec![answer]
        };
        if chosen.iter().any(|c| !d.options.iter().any(|o| o == c)) {
            return bad("the answer is not among the decision's options");
        }
        if note.is_none() && chosen.iter().any(|c| d.needs_note.iter().any(|n| n == c)) {
            return bad("this answer needs a note");
        }
        if let Some(why) = crate::core::tickets::note_refusal(d, &chosen, note.as_deref()) {
            return bad(&why);
        }
        Ok(Body::Decide {
            ticket: t.id.clone(),
            decision: d.id.clone(),
            answer: chosen.join(","),
            note,
            by: None,
        })
    }

    /// Dispatch's answer to a read or an owner-channel call a device
    /// asked for, sent on to it.
    fn answer_ticket_reply(&mut self, body: &Body, result: &Result<Reply, String>) {
        let same = |a: &Body| same_call(a, body);
        // Every device that asked for the same thing gets the one answer.
        let (pending, kept): (Vec<TicketReply>, Vec<TicketReply>) =
            std::mem::take(&mut self.ticket_replies)
                .into_iter()
                .partition(|r| same(&r.call));
        self.ticket_replies = kept;
        let pending = pending.into_iter().map(|r| (r.reply, r.op)).collect();
        self.answer_waiting(body, result, pending);
    }

    /// Answer each of `pending`, a request's sender and its owner-channel
    /// op if it has one, with Dispatch's `result` for `body`.
    fn answer_waiting(
        &mut self,
        body: &Body,
        result: &Result<Reply, String>,
        pending: Vec<(mpsc::SyncSender<RemoteReply>, Option<String>)>,
    ) {
        if pending.is_empty() {
            return;
        }
        // The supervisor's standing is the app's to say: filled in from
        // the core before the text is masked.
        let filled = self.with_standing_reply(result);
        let result = filled.as_ref().unwrap_or(result);
        if let (Body::SupervisorAskStatus { project, .. }, Ok(Reply::Ask(a))) = (body, result)
            && a.state == "delivered"
        {
            for (reply, _) in pending {
                self.answer_delivered_ask(project, a, &reply);
            }
            return;
        }
        if let (Body::SupervisorAsk { .. }, Ok(Reply::Ask(a))) = (body, result) {
            for op in pending.iter().filter_map(|(_, op)| op.as_ref()) {
                self.remember_ask(op.clone(), a.clone());
            }
        }
        // Ticket text goes to the worker to be masked, which answers
        // each device; anything else is answered here.
        let text = self.ticket_text_of(body, result);
        if let Some((ticket, part, value)) = text {
            for (reply, _) in pending {
                if !self.submit_ticket_text(ticket.as_deref(), part.clone(), value.clone(), &reply)
                {
                    let _ = reply.try_send(RemoteReply::new(
                        503,
                        self.error_json("busy", "the content worker is behind; try again"),
                        true,
                    ));
                }
            }
            return;
        }
        // Dispatch refuses a file over the bound before reading it; a
        // device hears that as the worker's own refusal would read.
        let answer = match (body, result) {
            (Body::Artifact { .. }, Ok(Reply::Failed { reason }))
                if let Some(len) = dispatch_control::too_large_len(reason) =>
            {
                let (status, code, reason) = content::ContentError::TooLarge(len).refusal();
                self.count_refusal(code);
                RemoteReply::new(status, self.error_json(code, &reason), true)
            }
            (Body::SupervisorAsk { .. }, Ok(Reply::Failed { reason }))
                if reason.starts_with(dispatch_control::NO_SUPERVISOR) =>
            {
                self.count_refusal("no_supervisor");
                RemoteReply::new(409, self.error_json("no_supervisor", reason), true)
            }
            (Body::SupervisorAsk { .. }, Ok(Reply::Failed { reason }))
                if reason.starts_with(dispatch_control::QUEUE_FULL) =>
            {
                self.count_refusal("queue_full");
                RemoteReply::new(409, self.error_json("queue_full", reason), true)
            }
            (Body::SupervisorAskWithdraw { .. }, Ok(Reply::Failed { reason }))
                if reason.starts_with(dispatch_control::NOT_QUEUED) =>
            {
                self.count_refusal("not_queued");
                RemoteReply::new(409, self.error_json("not_queued", reason), true)
            }
            (_, Ok(Reply::Failed { reason })) => {
                let (status, code) = if reason.starts_with("no such") {
                    (404, "not_found")
                } else {
                    (400, "failed")
                };
                RemoteReply::new(status, self.error_json(code, reason), true)
            }
            (_, Ok(_)) => RemoteReply::new(
                500,
                self.error_json("failed", "Dispatch answered with something else"),
                true,
            ),
            (_, Err(e)) => RemoteReply::new(
                503,
                self.error_json("dispatch_off", &format!("Dispatch did not answer: {e}")),
                true,
            ),
        };
        for (reply, _) in pending {
            let _ = reply.try_send(answer.clone());
        }
    }

    /// Dispatch's reply with the supervisor's standing filled in from
    /// the core: on a message, its `supervisor` and a queued one's
    /// `reason`; on a brief, after its supervisor line. `None` for a
    /// reply with no standing to fill.
    fn with_standing_reply(&self, result: &Result<Reply, String>) -> Option<Result<Reply, String>> {
        match result {
            Ok(Reply::Ask(a)) => Some(Ok(Reply::Ask(self.with_standing(a.clone())))),
            Ok(Reply::Brief(b)) => {
                let mut b = b.clone();
                if let Some(session) = b.supervisor_session.clone() {
                    let (running, refusal) = self.supervisor_standing(&session);
                    b.supervisor = dispatch_control::with_standing(
                        &b.supervisor,
                        &dispatch_control::supervisor_state(running, refusal.as_deref()),
                    );
                }
                Some(Ok(Reply::Brief(b)))
            }
            _ => None,
        }
    }

    /// The masked text a device gets for Dispatch's reply to `body`:
    /// the ticket slot of its key, the part, and the value; `None` for a
    /// reply answered as it is.
    fn ticket_text_of(
        &self,
        body: &Body,
        result: &Result<Reply, String>,
    ) -> Option<(Option<String>, TicketPart, serde_json::Value)> {
        match (body, result) {
            (Body::Brief { project }, Ok(Reply::Brief(b))) => Some((
                Some(project.clone()),
                TicketPart::Brief,
                serde_json::json!({ "brief": b }),
            )),
            (Body::Report { ticket }, Ok(Reply::Report(r))) => Some((
                Some(ticket.clone()),
                TicketPart::Report,
                serde_json::json!({ "report": r }),
            )),
            (
                Body::SupervisorAsk { project, .. }
                | Body::SupervisorAskStatus { project, .. }
                | Body::SupervisorAskWithdraw { project, .. },
                Ok(Reply::Ask(a)),
            ) => Some((
                Some(project.clone()),
                TicketPart::Ask(a.id.clone()),
                ask_json(a),
            )),
            (_, Ok(Reply::Decided(d))) => Some((
                body_ticket(body).map(str::to_owned),
                TicketPart::Detail,
                serde_json::json!({
                    "decision": crate::core::tickets::TicketDecision::from(d),
                }),
            )),
            (_, Ok(Reply::Ticket(t))) => Some((
                body_ticket(body).map(str::to_owned),
                TicketPart::Detail,
                serde_json::json!({ "ticket": self.core.ticket_summary(t) }),
            )),
            (Body::Artifact { path, .. }, Ok(Reply::Artifact { text })) => {
                let key = crate::core::tickets::file_key(path);
                Some((
                    body_ticket(body).map(str::to_owned),
                    TicketPart::File(key.clone()),
                    serde_json::json!({ "key": key, "text": text }),
                ))
            }
            // The core has taken the events in by now, or marked them
            // unavailable from this runner; either way the cache answers.
            (Body::Events { ticket, .. }, Ok(Reply::Events(_) | Reply::Failed { .. })) => Some((
                Some(ticket.clone()),
                TicketPart::Events,
                serde_json::to_value(self.fitted_events(ticket)).unwrap_or_default(),
            )),
            _ => None,
        }
    }

    /// A ticket's events within the list's budget, the oldest left out
    /// and counted when the log is longer.
    fn fitted_events(&self, ticket: &str) -> crate::core::tickets::TicketEvents {
        let mut events = self.core.ticket_events(ticket);
        events.fit(TICKET_LIST_BUDGET);
        events
    }

    /// A ticket's events, from the Mac's cache while the ticket has not
    /// changed since they were read, else read through Dispatch's port
    /// first; the reply waits for that read. Without a runner the cache
    /// answers as it stands, and empty-handed it is `dispatch_off`.
    fn remote_ticket_events(
        &mut self,
        request: &RemoteRequest,
        ticket: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        let Some(t) = self.core.ticket(ticket) else {
            return Served::Now(self.refuse(request, 404, "not_found", "no such ticket", true));
        };
        let updated_ms = t.updated_ms;
        let state = self.core.dispatch_state();
        let cached = state.events.get(ticket);
        let fresh = cached
            .is_some_and(|e| e.unavailable || (!e.in_flight && e.asked_at == Some(updated_ms)));
        if fresh || !state.connected {
            if cached.is_none() {
                return Served::Now(self.refuse(
                    request,
                    503,
                    "dispatch_off",
                    "Dispatch is not running on the host",
                    true,
                ));
            }
            let value = serde_json::to_value(self.fitted_events(ticket)).unwrap_or_default();
            return self.serve_ticket_text(request, Some(ticket), TicketPart::Events, value, reply);
        }
        self.ticket_replies.push(TicketReply {
            call: Body::Events {
                ticket: ticket.to_owned(),
                since: 0,
            },
            reply: reply.clone(),
            asked: Instant::now(),
            op: None,
        });
        self.dispatch_inner(AppAction::DispatchReadEvents {
            ticket: ticket.to_owned(),
            updated_ms,
        });
        Served::Deferred
    }

    /// One file of a ticket's attempt by its key (`TicketFile`): an
    /// image straight from the disk, text through the Mac's own read of
    /// Dispatch's port, from its cache while the ticket has not changed
    /// since. A dotenv file is refused here. Dispatch refuses a secret
    /// artifact and a file outside the ticket's directory, and that
    /// refusal is the device's answer.
    fn remote_ticket_file(
        &mut self,
        request: &RemoteRequest,
        ticket: &str,
        key: &str,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        let Some(t) = self.core.ticket(ticket) else {
            return Served::Now(self.refuse(request, 404, "not_found", "no such ticket", true));
        };
        let updated_ms = t.updated_ms;
        let rounds = self.plan_rounds(ticket);
        let Some((file, path)) = self.core.ticket_file(ticket, key, &rounds) else {
            return Served::Now(self.refuse(request, 404, "not_found", "no such file", true));
        };
        // By the path and not `file.name`, which is an artifact's label,
        // and by what it resolves to, since a read can go through a link.
        let dotenv = crate::core::file_refs::is_dotenv(&path)
            || std::fs::canonicalize(&path).is_ok_and(|p| crate::core::file_refs::is_dotenv(&p));
        if dotenv {
            let why = crate::adapters::files::FileError::Dotenv.to_string();
            return Served::Now(self.refuse(request, 400, "failed", &why, true));
        }
        if file.image {
            // No mask reads pixels; the attempt's `env` tells the
            // device it ran with grants, and the owner accepted that
            // when granting the set, as with a tool result.
            if request.param("large") == Some("1") {
                return self.remote_large_image(request, file, path, reply);
            }
            return Served::Now(self.remote_ticket_image(request, &file, &path));
        }
        if !file.inline {
            return Served::Now(self.refuse(
                request,
                415,
                "not_text",
                "not a text file; open it on the host",
                true,
            ));
        }
        if self.core.artifact_current(&path, Some(updated_ms)) {
            let text = self
                .core
                .dispatch_state()
                .artifacts
                .get(&path)
                .cloned()
                .unwrap_or_default();
            let value = serde_json::json!({ "key": file.key, "text": text });
            let part = TicketPart::File(file.key);
            return self.serve_ticket_text(request, Some(ticket), part, value, reply);
        }
        if !self.core.dispatch_state().connected {
            return Served::Now(self.refuse(
                request,
                503,
                "dispatch_off",
                "Dispatch is not running on the host",
                true,
            ));
        }
        self.ticket_replies.push(TicketReply {
            call: Body::Artifact {
                ticket: ticket.to_owned(),
                path: path.clone(),
            },
            reply: reply.clone(),
            asked: Instant::now(),
            op: None,
        });
        self.dispatch_inner(AppAction::DispatchReadArtifact {
            ticket: ticket.to_owned(),
            path,
        });
        Served::Deferred
    }

    /// An evidence image as base64 with its media type, read from the
    /// disk here: the file is one the runner recorded under the ticket,
    /// and the app opens the same path for the owner on the Mac. Only a
    /// regular file: one swapped for a link since it was listed could
    /// name anything this user can read. The base64 is a long field up
    /// to the body cap.
    fn remote_ticket_image(
        &self,
        request: &RemoteRequest,
        file: &crate::core::tickets::TicketFile,
        path: &Path,
    ) -> RemoteReply {
        match crate::adapters::evidence::read_regular(path, IMAGE_CAP) {
            Ok(bytes) => self.remote_json(
                request,
                image_body(&file.key, path, &bytes),
                &[("data", BODY_CAP)],
            ),
            Err(why) => {
                let (status, code, message) = image_refusal(why);
                self.refuse(request, status, code, message, true)
            }
        }
    }

    /// An evidence image up to the larger cap, for a reader that asked
    /// with `large=1` and takes a reply past the port's usual cap. The
    /// file is checked here, then read and encoded on a thread: tens of
    /// megabytes would hold the frame. The thread's envelope carries the
    /// epoch and revision of the request, and no mask applies to pixels.
    fn remote_large_image(
        &self,
        request: &RemoteRequest,
        file: crate::core::tickets::TicketFile,
        path: PathBuf,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        use crate::adapters::evidence::{Refused, read_regular};
        use crate::ports::evidence::LARGE_IMAGE_CAP;
        let checked = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && m.len() <= LARGE_IMAGE_CAP => Ok(()),
            Ok(m) if m.is_file() => Err(Refused::TooLarge),
            _ => Err(Refused::Gone),
        };
        if let Err(why) = checked {
            let (status, code, message) = image_refusal(why);
            return Served::Now(self.refuse(request, status, code, message, true));
        }
        let (epoch, revision) = (self.epoch, self.revision);
        let reply = reply.clone();
        std::thread::spawn(move || {
            let error = |status: u16, code: &str, message: &str| {
                RemoteReply::new(status, failure_json(epoch, revision, code, message), true)
            };
            let answer = match read_regular(&path, LARGE_IMAGE_CAP) {
                Ok(bytes) => {
                    let body = image_body(&file.key, &path, &bytes);
                    let text = body_json(epoch, revision, &body);
                    if text.len() > LARGE_BODY_CAP {
                        error(500, "too_large", "the reply is over the port's body cap")
                    } else {
                        RemoteReply::new(200, text, true)
                    }
                }
                Err(why) => {
                    let (status, code, message) = image_refusal(why);
                    error(status, code, message)
                }
            };
            // The connection may have given up on the answer.
            let _ = reply.try_send(answer);
        });
        Served::Deferred
    }

    /// A JSON body for a device: strings bounded, the fields in `longs`
    /// to their own caps, the envelope put round it, and a body over the
    /// cap refused rather than cut.
    fn remote_json(
        &self,
        request: &RemoteRequest,
        value: serde_json::Value,
        longs: &[(&str, usize)],
    ) -> RemoteReply {
        self.bounded_reply(
            &format!("{} {}", request.method, request.path),
            value,
            longs,
        )
    }

    /// The half of [`Self::remote_json`] after any mask: strings
    /// bounded, the envelope, and a body over the cap refused; `label`
    /// names the read in the log.
    fn bounded_reply(
        &self,
        label: &str,
        mut value: serde_json::Value,
        longs: &[(&str, usize)],
    ) -> RemoteReply {
        bound_strings(&mut value, longs);
        let out = self.envelope(200, &value, true);
        if out.body.len() > BODY_CAP {
            log::warn!("remote: {label} is {} bytes, over the cap", out.body.len());
            self.count_refusal("too_large");
            return RemoteReply::new(
                500,
                self.error_json("too_large", "the reply is over the port's body cap"),
                true,
            );
        }
        out
    }

    /// The sessions of every project whose id starts with `prefix`, by
    /// id, name and project, so a device resolves a short id in one
    /// read. Without `scope=all` a worker record is left out, as is
    /// everything in a ticket's project.
    fn remote_session_prefix(&self, request: &RemoteRequest) -> RemoteReply {
        let prefix = request.param("prefix").unwrap_or_default();
        if prefix.len() < wire::SESSION_PREFIX_MIN {
            let message = format!(
                "prefix must be at least {} characters",
                wire::SESSION_PREFIX_MIN
            );
            return self.refuse(request, 400, "bad_request", &message, true);
        }
        let hidden = if request.param("scope") == Some("all") {
            HashSet::new()
        } else {
            self.worker_records().sessions
        };
        let sessions: Vec<serde_json::Value> = self
            .core
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .filter_map(|s| {
                let id = s.id.0.to_string();
                (id.starts_with(prefix) && !hidden.contains(&id)).then(|| {
                    serde_json::json!({
                        "id": id,
                        "name": s.name,
                        "project": s.project.0.to_string(),
                    })
                })
            })
            .collect();
        self.remote_json(request, serde_json::json!({ "sessions": sessions }), &[])
    }

    fn remote_runs(&self, request: &RemoteRequest, session: &str) -> RemoteReply {
        let record = parse_uuid("session", session)
            .ok()
            .and_then(|id| self.core.session(RecordId(id)));
        let Some(record) = record else {
            return self.refuse(request, 404, "not_found", "no such session", true);
        };
        let runs: Vec<serde_json::Value> = record
            .runs
            .iter()
            .map(|r| {
                serde_json::json!({
                    "n": r.n,
                    "started_ms": epoch_millis(r.started),
                    "ended_ms": r.ended.map(epoch_millis),
                    "exit": r.exit,
                    "artifacts": r
                        .artifacts
                        .iter()
                        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        let body = serde_json::json!({ "runs": runs });
        self.envelope(200, &body, true)
    }

    /// How often the worker polls the watched keys; tests shorten it.
    pub fn set_watch_poll(&self, every: Duration) {
        if let Some(content) = &self.content {
            content.set_poll(every);
        }
    }

    /// The keys in the watch set now.
    #[must_use]
    pub fn watched_keys(&self) -> Vec<ContentKey> {
        self.watches.keys().cloned().collect()
    }

    /// The revision a content key was last served at.
    #[must_use]
    pub fn content_revision(&self, key: &ContentKey) -> Option<u64> {
        self.versions.get(key).map(|v| v.revision)
    }

    // --- the revision and its events

    /// Fingerprint every read model and compare with the last pass:
    /// one `changed` or `removed` per resource that moved, the
    /// revision bumped once if anything did. Taken only when a
    /// dispatch happened since the last pass, and only while the port
    /// is bound, since nothing else reads the revision.
    fn diff_pass(&mut self) {
        if !self.dirty || self.remote.is_none() {
            return;
        }
        self.dirty = false;
        let next = Fingerprints::of(&self.core, SystemTime::now());
        let Some(previous) = self.fingerprints.replace(next) else {
            return;
        };
        let changes = previous.changes(self.fingerprints.as_ref().unwrap_or(&previous));
        if changes.is_empty() {
            return;
        }
        self.revision += 1;
        let at_ms = epoch_millis(SystemTime::now());
        let workers = if self.subscribers.iter().all(|s| s.all) {
            WorkerRecords::default()
        } else {
            self.worker_records()
        };
        for change in changes {
            let kind = if change.removed { "removed" } else { "changed" };
            let text = self.event_json(
                kind,
                Some((change.resource.kind.word(), &change.resource.id)),
                at_ms,
            );
            self.broadcast(&text, workers.covers(&change.resource));
        }
    }

    /// One event frame as the subscribers get it.
    fn event_json(&self, kind: &str, resource: Option<(&str, &str)>, at_ms: u64) -> String {
        let server_id = self.core.identity().map(|i| i.server_id.to_string());
        let mut value = serde_json::json!({
            "server_id": server_id,
            "epoch": self.epoch,
            "revision": self.revision,
            "type": kind,
            "at_ms": at_ms,
        });
        if let Some((kind, id)) = resource {
            value["resource"] = serde_json::json!({ "kind": kind, "id": id });
        }
        value.to_string()
    }

    /// The worker records as they stand: the one lookup of worker ids,
    /// for the frames that stay with `scope=all` subscribers and for
    /// the pins the sets routes drop.
    fn worker_records(&self) -> WorkerRecords {
        let mut out = WorkerRecords::default();
        for p in self.core.project_views(None) {
            let Ok(id) = uuid::Uuid::parse_str(&p.id) else {
                continue;
            };
            let Some(w) = self.core.workspace(ProjectId(id)) else {
                continue;
            };
            let whole = p.op.as_deref().is_some_and(wire::is_dispatch_worker_op);
            if whole {
                out.projects.insert(p.id.clone());
            }
            for s in &w.sessions {
                if whole || s.op.as_deref().is_some_and(wire::is_dispatch_worker_op) {
                    out.sessions.insert(s.id.0.to_string());
                }
            }
        }
        out
    }

    /// Drops Dispatch's worker records from a listing, for a request
    /// without `scope=all`.
    fn hide_workers(reply: &mut wire::Reply) {
        let shown = |op: &Option<String>| !op.as_deref().is_some_and(wire::is_dispatch_worker_op);
        match reply {
            wire::Reply::Projects { projects } => projects.retain(|p| shown(&p.op)),
            wire::Reply::Sessions { sessions } | wire::Reply::Waiting { sessions } => {
                sessions.retain(|s| shown(&s.op));
            }
            _ => {}
        }
    }

    /// Drops the pins of Dispatch's worker records from a sets reply,
    /// for a request without `scope=all`. A pin names only an id, so it
    /// is looked up among the worker records. The set itself always
    /// stays, also when no pin is left.
    fn hide_worker_pins(&self, reply: &mut wire::Reply) {
        let wire::Reply::Sets { sets } = reply else {
            return;
        };
        let workers = self.worker_records();
        for set in sets {
            set.items.retain(|pin| match &pin.target {
                wire::PinTarget::Session { session } => !workers.sessions.contains(session),
                wire::PinTarget::File { project, .. } => !workers.projects.contains(project),
            });
        }
    }

    /// Hand one frame to every subscriber, or with `all_only` to the
    /// `scope=all` ones. A full queue is a subscriber that fell
    /// `SUBSCRIBER_QUEUE` events behind: it is dropped with its
    /// overflow flag set, never trimmed, so its connection sends
    /// `resync_required` and closes.
    fn broadcast(&mut self, text: &str, all_only: bool) {
        self.subscribers.retain(|s| {
            if all_only && !s.all {
                return true;
            }
            match s.queue.tx.try_send(text.to_owned()) {
                Ok(()) => true,
                Err(mpsc::TrySendError::Full(_)) => {
                    s.queue.overflow.store(true, Ordering::SeqCst);
                    log::warn!("remote: a subscriber fell behind and is dropped");
                    false
                }
                Err(mpsc::TrySendError::Disconnected(_)) => false,
            }
        });
    }

    /// Accept a device's subscription: `hello` with the revision as it
    /// stands goes into the queue first, so a snapshot the device takes
    /// after it can be reconciled against everything that follows.
    fn remote_subscribe(
        &mut self,
        request: &RemoteRequest,
        device: uuid::Uuid,
        subscriber: Option<SubscriberQueue>,
    ) -> RemoteReply {
        let Some(queue) = subscriber.filter(|_| request.upgrade.is_some()) else {
            return self.refuse(
                request,
                400,
                "upgrade_required",
                "events are a WebSocket; upgrade the connection",
                true,
            );
        };
        let hello = self.event_json("hello", None, epoch_millis(SystemTime::now()));
        if queue.tx.try_send(hello).is_err() {
            return self.refuse(
                request,
                503,
                "busy",
                "the subscription could not start",
                true,
            );
        }
        self.subscribers.push(Subscriber {
            id: queue.id,
            queue,
            device,
            all: request.param("scope") == Some("all"),
        });
        RemoteReply::new(remote::SUBSCRIBED, Vec::new(), true)
    }

    /// How many devices are subscribed to events.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    /// The revision every reply carries now.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    // --- the remote port

    /// The identity at start: loaded from `identity.json` with its key
    /// from the secret store, or made now. A certificate whose key is
    /// gone (a Keychain reset, an unsigned build) is remade over a new
    /// key, which invalidates every pairing, so `devices.json` is
    /// cleared and the owner is told. A key that is there but does not
    /// parse or match, and a secret store that errors, are not a missing
    /// key: everything is kept as it is and the port refuses to listen
    /// rather than throw the pairings away. The way out is the owner's
    /// (`remake_remote_identity`).
    fn load_identity(&mut self) {
        let loaded = match self.services.remote.load_identity() {
            Ok(loaded) => loaded,
            Err(e) => {
                log::error!("identity: {e}");
                self.dispatch_inner(AppAction::Failed(format!("read the host identity: {e}")));
                return;
            }
        };
        let mut devices = match self.services.remote.load_devices() {
            Ok(devices) => devices,
            Err(e) => {
                log::error!("paired devices: {e}");
                self.dispatch_inner(AppAction::Failed(format!("read the paired devices: {e}")));
                Vec::new()
            }
        };
        // The read can wait on a macOS password prompt before any window
        // exists, so say what is being read first.
        if let Some(identity) = &loaded {
            log::info!(
                "reading the remote port's key from the Keychain (service {KEYCHAIN_SERVICE}, account {}); \
                 if the log stops here, look for a password prompt on this Mac's screen",
                identity.key_account()
            );
        }
        let mut problem = None;
        let (identity, rotated) = match loaded {
            Some(identity) => match self.services.secrets.get(&identity.key_account()) {
                Ok(_) if self.core.read_only() => (identity, false),
                Ok(Some(key)) => {
                    problem = match remote::spki_sha256_of_key(&key) {
                        Ok(hash) if hash == identity.spki_sha256 => None,
                        Ok(_) => Some(RemoteKeyProblem::Mismatch),
                        Err(e) => Some(RemoteKeyProblem::Unparseable(e)),
                    };
                    (identity, false)
                }
                Ok(None) => {
                    log::warn!("the remote key is missing; making a new identity");
                    match self.make_identity(
                        Some(identity.server_id),
                        &identity.server_name,
                        identity.listen.clone(),
                    ) {
                        Some(fresh) => {
                            devices.clear();
                            if let Err(e) = self.services.remote.save_devices(&devices) {
                                log::error!("devices.json: {e}");
                            }
                            (fresh, true)
                        }
                        None => (identity, false),
                    }
                }
                Err(e) => {
                    problem = Some(RemoteKeyProblem::Unreadable(e));
                    (identity, false)
                }
            },
            None if self.core.read_only() => return,
            None => {
                let name = remote::default_server_name();
                match self.make_identity(None, &name, Listen::default()) {
                    Some(fresh) => {
                        if !devices.is_empty() {
                            devices.clear();
                            if let Err(e) = self.services.remote.save_devices(&devices) {
                                log::error!("devices.json: {e}");
                            }
                        }
                        (fresh, false)
                    }
                    None => return,
                }
            }
        };
        self.dispatch_inner(AppAction::IdentityLoaded {
            identity,
            devices,
            rotated,
        });
        // After `IdentityLoaded`, which clears it.
        if let Some(problem) = problem {
            log::error!("{}", problem.why());
            self.dispatch_inner(AppAction::RemoteKeyUnusable(problem));
        }
    }

    /// A new key and certificate in place of an unusable key, on the
    /// owner's click: the same server id, name and address. The devices
    /// are cleared only once the new identity is saved, so a refusal by
    /// either store leaves every pairing, and the button, as they were.
    fn remake_remote_identity(&mut self) -> Option<AppAction> {
        let old = self.core.identity()?.clone();
        let identity = self.make_identity(Some(old.server_id), &old.server_name, old.listen)?;
        // Cleared because every pairing pinned the old key. When the file
        // cannot be written the list stays as the file has it, so what the
        // owner sees is what a restart will load, and they can revoke.
        let cleared = self.services.remote.save_devices(&[]);
        let devices = if cleared.is_ok() {
            Vec::new()
        } else {
            self.core.devices().to_vec()
        };
        self.dispatch_inner(AppAction::IdentityLoaded {
            identity,
            devices,
            rotated: true,
        });
        if let Some(action) = failed(
            cleared,
            || "clear the paired devices (the old ones stay listed, so revoke them)",
        ) {
            self.dispatch_inner(action);
        }
        // Only an app with a remote port to wake binds one.
        if self.remote_wake.is_some() {
            return match self.bind_remote() {
                Ok(addr) => {
                    log::info!("remote port at {addr}");
                    None
                }
                Err(e) => {
                    let text = format!("bind the remote port failed: {e}");
                    log::warn!("{text}");
                    Some(AppAction::Failed(text))
                }
            };
        }
        None
    }

    /// A new certificate and key, the key stored first so a crash
    /// between the two leaves an unused key rather than a certificate
    /// without one. `None` when either store refused, with a notice.
    fn make_identity(
        &mut self,
        server_id: Option<uuid::Uuid>,
        name: &str,
        listen: Listen,
    ) -> Option<crate::ports::remote::Identity> {
        let made = remote::make_identity(server_id, name, listen).and_then(|(identity, key)| {
            self.services
                .secrets
                .set(&identity.key_account(), &key)
                .map_err(|e| format!("store the key: {e}"))?;
            self.services
                .remote
                .save_identity(&identity)
                .map_err(|e| format!("write identity.json: {e}"))?;
            Ok(identity)
        });
        match made {
            Ok(identity) => {
                log::info!("remote identity {} made", identity.server_id);
                Some(identity)
            }
            Err(e) => {
                log::error!("remote identity: {e}");
                self.dispatch_inner(AppAction::Failed(format!("make the host identity: {e}")));
                None
            }
        }
    }

    /// The identity and device files; a changed address rebinds the port.
    fn run_remote_effect(&mut self, effect: Effect) -> Option<AppAction> {
        match effect {
            Effect::SaveIdentity(identity) => {
                let saved = self.services.remote.save_identity(&identity);
                if self.remote_wake.is_some()
                    && self.remote_bound.as_ref() != Some(&identity.listen)
                {
                    match self.bind_remote() {
                        Ok(addr) => log::info!("remote port at {addr}"),
                        Err(e) => {
                            return failed(Err::<(), _>(e), || "bind the remote port");
                        }
                    }
                } else {
                    // A rename alone: the record carries the name.
                    self.advertise_remote();
                }
                failed(saved, || "save the host identity")
            }
            Effect::SaveDevices(devices) => {
                // Saved or not, the core holds these from here on.
                self.publish_devices();
                failed(
                    self.services.remote.save_devices(&devices),
                    || "save the paired devices",
                )
            }
            Effect::RemakeRemoteIdentity => self.remake_remote_identity(),
            _ => None,
        }
    }

    /// A port in place of the identity's (`SWITCHBOARD_REMOTE_PORT`);
    /// `0` picks a free one, which is what tests use.
    pub fn set_remote_port_override(&mut self, port: Option<u16>) {
        self.remote_port_override = port;
    }

    /// The home directory a device's new project must sit under; tests
    /// set a temporary one.
    pub fn set_remote_home(&mut self, home: Option<PathBuf>) {
        self.remote_home = home;
    }

    /// Bind the remote port as the identity says: loopback until the
    /// owner allows the local network. `wake` runs on a connection
    /// thread whenever a request is queued. Refused for a read-only
    /// instance and for one whose key is unavailable.
    pub fn listen_remote(
        &mut self,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<SocketAddr> {
        self.remote_wake = Some(Arc::new(wake));
        self.bind_remote()
    }

    fn bind_remote(&mut self) -> io::Result<SocketAddr> {
        self.remote = None;
        self.remote_bound = None;
        self.services.advertiser.withdraw();
        if self.core.read_only() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "another instance holds the data directory; not listening",
            ));
        }
        // Not left to rustls, which compares the key with the
        // certificate and never with the hash the devices pinned.
        if let Some(problem) = self.core.remote_key_problem() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                problem.why(),
            ));
        }
        let identity = self
            .core
            .identity()
            .cloned()
            .ok_or_else(|| io::Error::other("no host identity"))?;
        let key = self
            .services
            .secrets
            .get(&identity.key_account())
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("the remote key is missing"))?;
        let tls = remote::tls_config(&identity, &key).map_err(io::Error::other)?;
        let wake = self
            .remote_wake
            .clone()
            .ok_or_else(|| io::Error::other("no wake"))?;
        let ip = if identity.listen.lan {
            IpAddr::from([0, 0, 0, 0])
        } else {
            IpAddr::from([127, 0, 0, 1])
        };
        let port = self.remote_port_override.unwrap_or(identity.listen.port);
        let waker = Arc::clone(&wake);
        let bound = RemotePort::bind(SocketAddr::new(ip, port), tls, move || waker())?;
        if self.content.is_none() {
            let (tx, rx) = mpsc::channel();
            self.content = Some(ContentWorker::spawn(
                Arc::clone(&self.services.host),
                Arc::clone(&self.services.transcripts),
                Arc::clone(&self.services.secrets),
                Arc::clone(&self.services.working),
                tx,
                wake,
            ));
            self.observed = Some(rx);
        }
        let addr = bound.addr();
        self.remote = Some(bound);
        self.publish_devices();
        self.remote_bound = Some(identity.listen);
        self.advertise_remote();
        Ok(addr)
    }

    /// Tell the port's connection threads which tokens are live, so each
    /// paired device's requests count in a window of its own.
    fn publish_devices(&self) {
        let Some(port) = &self.remote else {
            return;
        };
        let devices = self.core.devices().iter();
        port.set_devices(
            self.remote_cookie(),
            devices.map(|d| (d.token_sha256.clone(), d.id)),
        );
    }

    /// The name of this host's cookie, once it has an identity.
    fn remote_cookie(&self) -> Option<String> {
        self.core
            .identity()
            .map(|i| remote_cookie_name(i.server_id))
    }

    /// Advertise the port over Bonjour while it is bound to the local
    /// network, under the identity's current name; withdrawn otherwise.
    /// A refusal from the responder is logged and leaves the port
    /// reachable by address.
    fn advertise_remote(&mut self) {
        let Some(identity) = self.core.identity() else {
            return;
        };
        let on_lan = self.remote_bound.as_ref().is_some_and(|l| l.lan);
        match self.remote_addr() {
            Some(addr) if on_lan => {
                let ad = Advertisement::new(identity.server_id, &identity.server_name, addr.port());
                if let Err(e) = self.services.advertiser.advertise(&ad) {
                    log::warn!("bonjour: {e}");
                }
            }
            _ => self.services.advertiser.withdraw(),
        }
    }

    /// Where the remote port is bound, while it is.
    #[must_use]
    pub fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote.as_ref().map(RemotePort::addr)
    }

    /// One HTTP request from a device, answered on the frame: `/info`
    /// and `/pair` to anyone, the allowlisted reads to a paired device,
    /// everything else refused before it is translated to the wire.
    // The route table alone is about the lint's hundred lines, one line
    // per short route. It reads best whole: splitting it to get under
    // would scatter the arms that decide what a device may reach.
    #[allow(clippy::too_many_lines)]
    fn serve_remote(
        &mut self,
        request: &RemoteRequest,
        subscriber: Option<SubscriberQueue>,
        reply: &mpsc::SyncSender<RemoteReply>,
    ) -> Served {
        let Some(rest) = request.path.strip_prefix("/api/v1/") else {
            return Served::Now(self.refuse(request, 404, "not_found", "no such endpoint", false));
        };
        let segments: Vec<&str> = rest.split('/').collect();
        match (request.method.as_str(), segments.as_slice()) {
            ("GET", ["info"]) => return Served::Now(self.remote_info()),
            ("POST", ["pair"]) => return Served::Now(self.remote_pair(request)),
            _ => {}
        }
        let device = match self.authenticate(request) {
            Ok(device) => device,
            Err(refused) => return Served::Now(refused),
        };
        if let ("GET", ["events"]) = (request.method.as_str(), segments.as_slice()) {
            return Served::Now(self.remote_subscribe(request, device.id, subscriber));
        }
        let notes_cap = if matches!(segments.as_slice(), ["sessions", _]) {
            LONG_TEXT_CAP
        } else {
            STRING_CAP
        };
        let body = match (request.method.as_str(), segments.as_slice()) {
            ("GET", ["projects"]) => wire::Body::Projects {
                space: request.param("space").map(str::to_owned),
            },
            ("GET", ["me"]) => return Served::Now(self.remote_me(&device)),
            ("GET", ["spaces"]) => wire::Body::Spaces,
            ("GET", ["spaces", space, "sets"]) => wire::Body::Sets {
                space: (*space).to_owned(),
            },
            ("GET", ["sets", set]) => return Served::Now(self.remote_set(request, set)),
            ("GET", ["projects", project, "sessions"]) => wire::Body::Sessions {
                project: (*project).to_owned(),
            },
            ("GET", ["sessions"]) => return Served::Now(self.remote_session_prefix(request)),
            ("GET", ["sessions", session]) => wire::Body::Session {
                session: (*session).to_owned(),
            },
            ("GET", ["waiting"]) => wire::Body::Waiting,
            ("GET", ["ops", op]) => wire::Body::OpStatus {
                operation: (*op).to_owned(),
            },
            ("GET", ["sessions", session, "runs"]) => {
                return Served::Now(self.remote_runs(request, session));
            }
            (
                "POST",
                [
                    "sessions",
                    session,
                    verb @ ("send" | "resume" | "trust" | "restart"),
                ],
            ) => {
                return Served::Now(self.remote_command(request, &device, session, verb));
            }
            ("POST", ["projects", project, "sessions"]) => {
                return Served::Now(self.remote_new_session(request, &device, project));
            }
            ("GET" | "POST", ["sessions", session, "draft"]) => {
                return Served::Now(self.remote_draft(request, &device, session));
            }
            ("POST", ["sessions", session, "dictation"]) => {
                return Served::Now(self.remote_dictation(request, &device, session));
            }
            ("POST", ["projects"]) => {
                return Served::Now(self.remote_add_project(request, &device));
            }
            ("POST", ["sessions", session, "run"]) => {
                return Served::Now(self.remote_run(request, &device, session));
            }
            ("GET", ["dispatch", "projects", project, "brief"]) => {
                return self.remote_brief(request, project, reply);
            }
            ("POST", ["dispatch", "projects", project, "supervisor", "ask"]) => {
                return self.remote_ask(request, &device, project, reply);
            }
            ("GET", ["dispatch", "projects", project, "supervisor", "ask", id]) => {
                return self.remote_ask_status(request, &device, project, id, reply);
            }
            (
                "POST",
                [
                    "dispatch",
                    "projects",
                    project,
                    "supervisor",
                    "ask",
                    id,
                    "withdraw",
                ],
            ) => {
                return self.remote_ask_withdraw(request, &device, project, id, reply);
            }
            ("GET", ["dispatch", "tickets"]) => return self.remote_tickets(request, reply),
            ("GET", ["dispatch", "tickets", ticket]) => {
                return self.remote_ticket(request, ticket, reply);
            }
            (
                "POST",
                [
                    "dispatch",
                    "tickets",
                    ticket,
                    verb @ ("decide" | "resume" | "close" | "park"),
                ],
            ) => {
                return self.remote_ticket_command(request, &device, ticket, verb, reply);
            }
            ("GET", ["dispatch", "tickets", ticket, "report"]) => {
                return self.remote_report(request, ticket, reply);
            }
            ("GET", ["dispatch", "tickets", ticket, "events"]) => {
                return self.remote_ticket_events(request, ticket, reply);
            }
            ("GET", ["dispatch", "tickets", ticket, "files", key]) => {
                return self.remote_ticket_file(request, ticket, key, reply);
            }
            ("GET", ["files", "find"]) => return self.remote_find(request, reply),
            ("POST", ["standing", name, "items", "answer"]) => {
                return Served::Now(self.remote_item_answer(request, &device, name));
            }
            ("GET", ["standing", name, "items"]) => {
                if !crate::core::standing::valid_standing_name(name) {
                    return Served::Now(self.refuse(
                        request,
                        404,
                        "not_found",
                        "no such standing agent",
                        true,
                    ));
                }
                let key = ContentKey::StandingItems(crate::core::items::agent_key(name));
                return self.remote_content(request, &key, ContentView::Whole, reply);
            }
            (
                "GET",
                [
                    "sessions",
                    _,
                    "screen" | "conversation" | "last-response" | "files",
                ]
                | ["sessions", _, "diff", _, _, ..]
                | ["sessions", _, "conversation", _]
                | ["sessions", _, "runs", _, "output"]
                | ["projects", _, "files", _, ..],
            ) => {
                return self.remote_content_route(request, &segments, reply);
            }
            _ => {
                return Served::Now(self.refuse(
                    request,
                    404,
                    "not_found",
                    "not available on this port",
                    true,
                ));
            }
        };
        let mut reply = self.answer(&body);
        if request.param("scope") != Some("all") {
            Self::hide_workers(&mut reply);
            self.hide_worker_pins(&mut reply);
        }
        Served::Now(self.remote_reply(request, &reply, notes_cap))
    }

    /// The paired device behind a request's bearer token, or else its
    /// cookie named for this host, seen now; or the refusal, which says
    /// nothing of the host. A cookie rides any request the browser
    /// makes to this address, so a cookie-only request that changes
    /// something (anything but a `GET`, or an upgrade) must also come
    /// from the page this port served: its `Origin` names the `Host` it
    /// was sent to. A native client sends a bearer and no `Origin`.
    fn authenticate(&mut self, request: &RemoteRequest) -> Result<PairedDevice, RemoteReply> {
        let cookie_name = self.remote_cookie();
        let Some(token) = request.token(cookie_name.as_deref()) else {
            return Err(self.refuse(
                request,
                401,
                "unauthorized",
                "pair this device first",
                false,
            ));
        };
        let Some(device) = self
            .core
            .device_by_token(&remote::token_sha256(token))
            .cloned()
        else {
            return Err(self.refuse(
                request,
                401,
                "unauthorized",
                "the token is not known; pair again",
                false,
            ));
        };
        if request.needs_origin() && !request.same_origin() {
            return Err(self.refuse(
                request,
                403,
                "origin",
                "a browser's request must come from this host's page",
                false,
            ));
        }
        self.dispatch_inner(AppAction::DeviceSeen(device.id));
        Ok(device)
    }

    /// A command under `control` scope. The body's `op` is the operation
    /// id the device made, which is the idempotency key: the command
    /// goes through `serve` as the control socket's do, so a send or a
    /// resume is logged before it runs and a repeat of the op is
    /// answered from the log without running again (§4.5).
    fn remote_command(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        session: &str,
        verb: &str,
    ) -> RemoteReply {
        if device.scope != Scope::Control {
            return self.refuse(
                request,
                403,
                "scope",
                "this device reads only; raise its scope on the host",
                true,
            );
        }
        let (body, op) = match self.body_op(request) {
            Ok(parsed) => parsed,
            Err(refused) => return refused,
        };
        let field = |name: &str| body.get(name).and_then(|v| v.as_str()).map(str::trim);
        let session = session.to_owned();
        let body = match verb {
            "send" => {
                let text = field("text").unwrap_or_default();
                if text.is_empty() || text.len() > SEND_BYTES_CAP {
                    return self.refuse(
                        request,
                        400,
                        "bad_request",
                        "text is the message, 1 byte to 16 KiB",
                        true,
                    );
                }
                wire::Body::SessionSend {
                    session,
                    text: text.to_owned(),
                }
            }
            "resume" => wire::Body::SessionResume { session },
            "restart" => {
                // A restart ends whatever session the agent is in, so a
                // device gets it only for a standing agent that is not
                // running: one that stopped and has nothing to resume.
                // A repeat of an op already answered is that answer
                // again, though its restart left the agent running.
                let repeat = self.replied(&op).is_some() || self.requested(&op);
                let id = parse_uuid("session", &session).ok().map(RecordId);
                let record = id.and_then(|id| self.core.session(id));
                let refusal = match record {
                    None => Some("no such session"),
                    Some(r) if r.standing.is_none() => Some("not a standing agent"),
                    Some(_) if id.is_some_and(|id| self.core.is_running(id)) => {
                        Some("the agent is running; a device restarts only one that is not")
                    }
                    Some(_) => None,
                };
                if let Some(reason) = refusal.filter(|_| !repeat) {
                    return self.refuse(request, 400, "failed", reason, true);
                }
                wire::Body::StandingRestart { session }
            }
            _ => wire::Body::SessionTrust { session },
        };
        let reply = self.serve_from(&wire::Request::new(op, body), Origin::Owner);
        if let wire::Reply::Failed { reason } = &reply
            && reason.starts_with("interrupted")
        {
            return self.refuse(request, 409, "interrupted", reason, true);
        }
        self.remote_reply(request, &reply, STRING_CAP)
    }

    /// A new session in a project under `control` scope, through
    /// `session.new` as the CLI and Dispatch make theirs, the body's
    /// `op` the key as for `remote_command`. A device opens an agent or
    /// a shell, named, in the project's root or a directory under it,
    /// never elsewhere on the disk; an agent's `prompt` becomes its
    /// first turn, so the session is already working when its window
    /// opens.
    fn remote_new_session(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        project: &str,
    ) -> RemoteReply {
        if device.scope != Scope::Control {
            return self.refuse(
                request,
                403,
                "scope",
                "this device reads only; raise its scope on the host",
                true,
            );
        }
        let (body, op) = match self.body_op(request) {
            Ok(parsed) => parsed,
            Err(refused) => return refused,
        };
        let field = |name: &str| body.get(name).and_then(|v| v.as_str()).map(str::trim);
        let root = parse_uuid("project", project)
            .ok()
            .and_then(|id| self.core.workspace(ProjectId(id)))
            .map(|w| w.project.root.clone());
        let Some(root) = root else {
            return self.refuse(request, 404, "not_found", "no such project", true);
        };
        let name = field("name").unwrap_or_default();
        if name.is_empty() || name.len() > NAME_CAP {
            return self.refuse(
                request,
                400,
                "bad_request",
                "name is the session's name, 1 to 128 bytes",
                true,
            );
        }
        let session_kind = match field("kind") {
            Some("claude") => wire::SessionKind::Claude,
            Some("codex") => wire::SessionKind::Codex,
            Some("shell") => wire::SessionKind::Shell,
            _ => {
                return self.refuse(
                    request,
                    400,
                    "bad_request",
                    "kind is claude, codex or shell",
                    true,
                );
            }
        };
        let cwd = match field("cwd").filter(|c| !c.is_empty()) {
            None => root,
            Some(text) => match project_dir(&root, text) {
                Some(dir) => dir,
                None => {
                    return self.refuse(
                        request,
                        400,
                        "bad_request",
                        "cwd is a directory of the project, by a path under its root",
                        true,
                    );
                }
            },
        };
        let prompt = field("prompt").filter(|p| !p.is_empty()).map(str::to_owned);
        if prompt.as_ref().is_some_and(|p| p.len() > SEND_BYTES_CAP) {
            return self.refuse(
                request,
                400,
                "bad_request",
                "prompt is the first message, up to 16 KiB",
                true,
            );
        }
        let body = wire::Body::SessionNew {
            project: project.to_owned(),
            name: name.to_owned(),
            session_kind,
            cwd,
            launch: wire::Launch::Shell,
            prompt,
            notes: String::new(),
            env: std::collections::BTreeMap::new(),
            env_sets: Vec::new(),
            replaces: None,
            // A device cannot mark a session as Dispatch's.
            dispatch_role: None,
            proof: None,
        };
        let reply = self.serve(&wire::Request::new(op, body));
        if let wire::Reply::Failed { reason } = &reply
            && reason.starts_with("interrupted")
        {
            return self.refuse(request, 409, "interrupted", reason, true);
        }
        self.remote_reply(request, &reply, STRING_CAP)
    }

    /// The session whose draft a device asks for: an agent session,
    /// since only those have a Prompt Box editor.
    fn draft_record(
        &self,
        request: &RemoteRequest,
        session: &str,
    ) -> Result<SessionRecord, RemoteReply> {
        let record = parse_uuid("session", session)
            .ok()
            .and_then(|id| self.core.session(RecordId(id)));
        let Some(record) = record else {
            return Err(self.refuse(request, 404, "not_found", "no such session", true));
        };
        if !has_prompt(record) {
            return Err(self.refuse(
                request,
                400,
                "no_draft",
                "only an agent session has a prompt",
                true,
            ));
        }
        Ok(record.clone())
    }

    /// The draft as the device reads it, from the session's editor,
    /// made now if the session has not been opened on the host.
    fn draft_reply(&mut self, record: &SessionRecord) -> RemoteReply {
        let editor =
            prompt_box::ensure_editor(&self.core, &self.services, &mut self.ui_state, record);
        let draft = serde_json::to_value(prompt_box::draft_view(editor)).unwrap_or_default();
        self.envelope(200, &serde_json::json!({ "draft": draft }), true)
    }

    /// An agent session's Prompt Box editor, made now if no frame has
    /// drawn it yet, for the script's dev lines; `None` for a session
    /// that is not an agent's or does not exist.
    pub(crate) fn prompt_editor(&mut self, id: RecordId) -> Option<&mut promptbox::Editor> {
        let record = self.core.session(id)?.clone();
        if !has_prompt(&record) {
            return None;
        }
        Some(prompt_box::ensure_editor(
            &self.core,
            &self.services,
            &mut self.ui_state,
            &record,
        ))
    }

    /// A session's prompt, its Prompt Box editor on the host (§4.5):
    /// read by any paired device, and under the control scope edited
    /// with the editor's own tools. `send` takes the draft's text to
    /// the pane through `serve` with the device's op as the key, as
    /// the plain send does, and clears the editor when it went.
    fn remote_draft(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        session: &str,
    ) -> RemoteReply {
        let record = match self.draft_record(request, session) {
            Ok(record) => record,
            Err(reply) => return reply,
        };
        if request.method == "GET" {
            return self.draft_reply(&record);
        }
        if device.scope != Scope::Control {
            return self.refuse(
                request,
                403,
                "scope",
                "this device reads only; raise its scope on the host",
                true,
            );
        }
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return self.refuse(request, 400, "bad_request", "the body is not JSON", true);
        };
        let field = |name: &str| body.get(name).and_then(|v| v.as_str());
        let action = field("action").unwrap_or_default();
        let text = field("text");
        if text.is_some_and(|t| t.len() > SEND_BYTES_CAP) {
            return self.refuse(request, 400, "bad_request", "text is at most 16 KiB", true);
        }
        if action == "send" {
            let op = field("op").map(str::trim).unwrap_or_default();
            if op.is_empty() || op.len() > OP_CAP {
                return self.refuse(
                    request,
                    400,
                    "bad_request",
                    "op is the operation id, 1 to 64 characters",
                    true,
                );
            }
            let editor =
                prompt_box::ensure_editor(&self.core, &self.services, &mut self.ui_state, &record);
            let text = prompt_box::draft_view(editor).text.trim().to_owned();
            if text.is_empty() {
                // A repeat of a send that went: the draft was cleared
                // by it, and the op's log line is the answer.
                let status = self.answer(&wire::Body::OpStatus {
                    operation: op.to_owned(),
                });
                if let wire::Reply::OpStatus {
                    status: wire::OpStatus::Done { reply },
                } = status
                {
                    return self.remote_reply(request, &reply, STRING_CAP);
                }
                return self.refuse(request, 400, "failed", "the draft is empty", true);
            }
            let reply = self.serve_from(
                &wire::Request::new(
                    op,
                    wire::Body::SessionSend {
                        session: session.to_owned(),
                        text,
                    },
                ),
                Origin::Owner,
            );
            match &reply {
                wire::Reply::Failed { reason } if reason.starts_with("interrupted") => {
                    return self.refuse(request, 409, "interrupted", reason, true);
                }
                wire::Reply::Failed { .. } => {
                    return self.remote_reply(request, &reply, STRING_CAP);
                }
                _ => {}
            }
            let editor =
                prompt_box::ensure_editor(&self.core, &self.services, &mut self.ui_state, &record);
            editor.dispatch(promptbox::core::AppAction::ClearPrompt);
            return self.draft_reply(&record);
        }
        let Some(action) = prompt_box::DraftAction::parse(action, text) else {
            return self.refuse(
                request,
                400,
                "bad_request",
                "action is replace (with text), undo, redo, clear, clean_up, delete_sentence, delete_paragraph or send (with op)",
                true,
            );
        };
        let editor =
            prompt_box::ensure_editor(&self.core, &self.services, &mut self.ui_state, &record);
        if let Err(reason) = action.apply(editor) {
            return self.refuse(request, 400, "failed", &reason, true);
        }
        self.draft_reply(&record)
    }

    /// A device's speech events into a session's editor (§4.5), as the
    /// host's own recognizer feeds it: the device recognizes, the
    /// editor keeps the document. The reply is the draft as it stands,
    /// so the device need not wait for the event.
    /// Takes what the editors queued to their panes. The editor has
    /// already cleared its draft, so a queued prompt must not wait on
    /// anything that may not come. The length, never the text, is logged.
    pub fn send_editor_prompts(&mut self) {
        let sent = std::mem::take(&mut *crate::sync::lock_recover(
            &self.ui_state.prompt_boxes.outbox,
            "outbox (take)",
        ));
        for (id, text) in sent {
            log::info!("editor send to {}: {} bytes", id.0, text.len());
            self.dispatch(AppAction::SendMessage {
                id,
                text,
                from: Composer::Editor,
            });
        }
    }

    fn remote_dictation(
        &mut self,
        request: &RemoteRequest,
        device: &PairedDevice,
        session: &str,
    ) -> RemoteReply {
        let record = match self.draft_record(request, session) {
            Ok(record) => record,
            Err(reply) => return reply,
        };
        if device.scope != Scope::Control {
            return self.refuse(
                request,
                403,
                "scope",
                "this device reads only; raise its scope on the host",
                true,
            );
        }
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return self.refuse(request, 400, "bad_request", "the body is not JSON", true);
        };
        let Some(recognizer) = body.get("session").and_then(serde_json::Value::as_u64) else {
            return self.refuse(
                request,
                400,
                "bad_request",
                "session is the device's recognizer session, a number",
                true,
            );
        };
        let events = body.get("events").cloned().unwrap_or_default();
        let Ok(events) = serde_json::from_value::<Vec<prompt_box::DictationEvent>>(events) else {
            return self.refuse(
                request,
                400,
                "bad_request",
                "events is a list of {sequence, kind, utterance, revision, text}",
                true,
            );
        };
        if events.len() > DICTATION_EVENTS_CAP
            || events.iter().any(|e| e.text.len() > SEND_BYTES_CAP)
        {
            return self.refuse(
                request,
                400,
                "bad_request",
                "at most 256 events of at most 16 KiB each",
                true,
            );
        }
        let queued = prompt_box::queued_sends(&self.ui_state.prompt_boxes);
        let editor =
            prompt_box::ensure_editor(&self.core, &self.services, &mut self.ui_state, &record);
        prompt_box::apply_dictation(editor, recognizer, &events);
        let mut draft = prompt_box::draft_view(editor);
        draft.sent = prompt_box::queued_sends(&self.ui_state.prompt_boxes) > queued;
        let draft = serde_json::to_value(draft).unwrap_or_default();
        self.envelope(200, &serde_json::json!({ "draft": draft }), true)
    }

    /// Every draft a device could hold, fingerprinted against the
    /// last pass: one `changed {draft}` per editor that moved, at most
    /// a few times a second while dictation revises it. Only while
    /// someone is subscribed, since nothing else reads the events.
    fn draft_pass(&mut self) {
        if self.remote.is_none() || self.subscribers.is_empty() {
            return;
        }
        if self
            .last_draft_pass
            .is_some_and(|t| t.elapsed() < DRAFT_PASS_EVERY)
        {
            return;
        }
        self.last_draft_pass = Some(Instant::now());
        let editors = &self.ui_state.prompt_boxes.editors;
        self.draft_marks.retain(|id, _| editors.contains_key(id));
        let mut moved = Vec::new();
        for (id, editor) in editors {
            let mark = prompt_box::draft_mark(editor);
            if self.draft_marks.get(id) != Some(&mark) {
                self.draft_marks.insert(*id, mark);
                moved.push(*id);
            }
        }
        if moved.is_empty() {
            return;
        }
        self.revision += 1;
        let at_ms = epoch_millis(SystemTime::now());
        for id in moved {
            let text = self.event_json("changed", Some(("draft", &id.0.to_string())), at_ms);
            self.broadcast(&text, false);
        }
    }

    /// Who this host is, to anyone: nothing in it is a secret and
    /// nothing in it is trusted until the key is pinned.
    fn remote_info(&self) -> RemoteReply {
        let Some(identity) = self.core.identity() else {
            return RemoteReply::new(
                503,
                self.error_json("no_identity", "the host has no identity yet"),
                false,
            );
        };
        let body = serde_json::json!({
            "server_id": identity.server_id,
            "server_name": identity.server_name,
            "protocol": REMOTE_PROTOCOL,
            "capabilities": ["read", "control", "draft", "scope", "tickets", "evidence", "create", "owner_channel", "standing_items", "ask_receipt", "standing_restart", "standing_answer", "session_prefix"],
            "spki_sha256": identity.spki_sha256,
            "version": self.core.version(),
            "limits": {
                "body_bytes": BODY_CAP,
                "string_bytes": STRING_CAP,
                "notes_bytes": LONG_TEXT_CAP,
                "screen_lines": SCREEN_LINES_CAP,
                "run_lines": RUN_LINES_CAP,
                "conversation_turns": PAGE_TURNS_CAP,
                "turn_bytes": TURN_BYTES_CAP,
                "activity_bytes": ACTIVITY_BYTES_CAP,
                "send_bytes": SEND_BYTES_CAP,
                "op_chars": OP_CAP,
                "file_bytes": FILE_BYTES_CAP,
            },
            "pairing_open": self.core.pairing_at(self.clock()).is_some(),
        });
        self.envelope(200, &body, false)
    }

    /// The pairing handshake: inside the window, with the host's own
    /// key hash (so a request relayed through a substituted
    /// certificate fails even with the code) and the code. A match
    /// makes a token the device keeps and the host stores only the hash
    /// of; a mismatch counts against the address it came from, and an
    /// address with three is refused for the rest of the window.
    fn remote_pair(&mut self, request: &RemoteRequest) -> RemoteReply {
        let now = self.clock();
        let Some(window) = self.core.pairing_at(now).cloned() else {
            return self.refuse(
                request,
                403,
                "pairing_closed",
                "pairing is not open on the host",
                false,
            );
        };
        if request.peer.is_some_and(|ip| window.is_locked(ip)) {
            return self.refuse(
                request,
                403,
                "pairing_locked",
                "too many wrong codes from this address; ask the owner to reopen pairing",
                false,
            );
        }
        let Some(identity) = self.core.identity().cloned() else {
            return self.refuse(
                request,
                503,
                "no_identity",
                "the host has no identity",
                false,
            );
        };
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return self.refuse(request, 400, "bad_request", "the body is not JSON", false);
        };
        let field = |name: &str| {
            body.get(name)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        // A sender with no key never saw the QR; it is refused without
        // spending an attempt, so an empty knock cannot lock anyone out.
        if field("spki_sha256").is_empty() {
            return self.refuse(request, 400, "bad_request", "the body has no key", false);
        }
        if field("spki_sha256") != identity.spki_sha256 {
            self.pairing_failed(request.peer);
            return self.refuse(
                request,
                403,
                "wrong_key",
                "this is not the host whose code was scanned",
                false,
            );
        }
        if field("code").to_ascii_uppercase() != window.code {
            self.pairing_failed(request.peer);
            return self.refuse(request, 403, "wrong_code", "the code does not match", false);
        }
        let name = field("device_name");
        let name = if name.is_empty() {
            "Device"
        } else {
            name.as_str()
        };
        // An optional narrower scope: an unknown word reads as `read`,
        // and no field keeps the window's.
        let asked = match field("scope").as_str() {
            "" => None,
            "control" => Some(Scope::Control),
            _ => Some(Scope::Read),
        };
        let token = remote::bearer_token();
        let device =
            self.core
                .new_device_asking(name, remote::token_sha256(&token), now.wall, asked);
        // A browser asks for its token as a cookie its script cannot
        // read; the body then leaves the token out, so the page never
        // holds it.
        let cookie = field("transport") == "cookie";
        let mut reply = serde_json::json!({
            "scope": device.scope,
            "server_id": identity.server_id,
            "device_id": device.id,
        });
        log::info!(
            "remote: paired {:?} with {} scope",
            device.name,
            device.scope.word()
        );
        self.dispatch_inner(AppAction::Paired(device));
        if cookie {
            let mut out = self.envelope(200, &reply, false);
            out.headers.push((
                "Set-Cookie",
                format!(
                    "{}={token}; Max-Age={COOKIE_MAX_AGE_SECS}; Path=/; Secure; HttpOnly; SameSite=Strict",
                    remote_cookie_name(identity.server_id)
                ),
            ));
            out
        } else {
            reply["token"] = serde_json::Value::String(token);
            self.envelope(200, &reply, false)
        }
    }

    /// The device asking, as the host knows it: what a browser cannot
    /// otherwise learn, since its credential is a cookie it cannot read.
    fn remote_me(&self, device: &PairedDevice) -> RemoteReply {
        let identity = self.core.identity();
        let body = serde_json::json!({
            "device_id": device.id,
            "name": device.name,
            "scope": device.scope,
            "agent": device.agent,
            "server_id": identity.map(|i| i.server_id),
            "server_name": identity.map(|i| i.server_name.as_str()),
        });
        self.envelope(200, &body, true)
    }

    /// One working set with its pins, found across every space; the
    /// worker pins only with `scope=all`, as in the listing.
    fn remote_set(&self, request: &RemoteRequest, set: &str) -> RemoteReply {
        let found = parse_uuid("set", set).ok().and_then(|id| {
            self.core
                .space_views()
                .iter()
                .filter_map(|space| uuid::Uuid::parse_str(&space.id).ok())
                .flat_map(|space| self.core.set_views(SpaceId(space)))
                .find(|view| view.id == id.to_string())
        });
        match found {
            Some(set) => {
                let mut reply = wire::Reply::Sets { sets: vec![set] };
                if request.param("scope") != Some("all") {
                    self.hide_worker_pins(&mut reply);
                }
                self.remote_reply(request, &reply, STRING_CAP)
            }
            None => self.refuse(request, 404, "not_found", "no such set", true),
        }
    }

    /// A wire reply as the HTTP body: the tag dropped, every string
    /// bounded with the cut ones named, the whole under the body cap.
    fn remote_reply(
        &self,
        request: &RemoteRequest,
        reply: &wire::Reply,
        notes_cap: usize,
    ) -> RemoteReply {
        if let wire::Reply::Failed { reason } = reply {
            let (status, code) = if reason.starts_with("no such") {
                (404, "not_found")
            } else {
                (400, "failed")
            };
            return self.refuse(request, status, code, reason, true);
        }
        let mut value = serde_json::to_value(reply).unwrap_or_default();
        if let serde_json::Value::Object(map) = &mut value {
            map.remove("reply");
        }
        self.remote_json(request, value, &[("notes", notes_cap)])
    }

    /// A content reply at the revision its key holds.
    fn envelope_at(&self, revision: u64, body: &serde_json::Value) -> RemoteReply {
        RemoteReply::new(200, body_json(self.epoch, revision, body), true)
    }

    fn envelope(&self, status: u16, body: &serde_json::Value, authenticated: bool) -> RemoteReply {
        let text = body_json(self.epoch, self.revision, body);
        RemoteReply::new(status, text, authenticated)
    }

    fn error_json(&self, code: &str, message: &str) -> Vec<u8> {
        failure_json(self.epoch, self.revision, code, message)
    }

    /// A refusal, logged by method, path and code only, at debug; the
    /// info line is the minute's count per code (`flush_refusals`).
    fn refuse(
        &self,
        request: &RemoteRequest,
        status: u16,
        code: &str,
        message: &str,
        authenticated: bool,
    ) -> RemoteReply {
        log::debug!(
            "remote: {} {} refused: {code}",
            request.method,
            request.path
        );
        self.count_refusal(code);
        RemoteReply::new(status, self.error_json(code, message), authenticated)
    }

    fn count_refusal(&self, code: &str) {
        let now = self.clock().mono;
        self.refusals.borrow_mut().count(code, 1, now);
    }

    /// Takes the listener's 429 count and, once a minute, logs the
    /// refusals per cause.
    fn flush_refusals(&self) {
        let now = self.clock().mono;
        let mut refusals = self.refusals.borrow_mut();
        if let Some(remote) = &self.remote {
            refusals.count("rate_limited", remote.take_rate_limited(), now);
        }
        for line in refusals.flush(now) {
            log::info!("{line}");
        }
    }

    /// Counts a failed `/pair` against its source. The core's notice
    /// is what tells the owner about a lockout; the info line is for
    /// the log, once per source per window. A request with no peer
    /// exists only when built by hand, so it counts without locking.
    fn pairing_failed(&mut self, peer: Option<IpAddr>) {
        let Some(ip) = peer else {
            self.dispatch_inner(AppAction::PairingFailed);
            return;
        };
        self.dispatch_inner(AppAction::PairingFailedFrom(ip));
        if self.core.pairing().is_some_and(|p| p.is_locked(ip)) {
            log::info!("remote: pairing locked out {ip}");
        }
    }

    /// One request from a tool on `control.sock`, one reply.
    fn serve(&mut self, request: &wire::Request) -> wire::Reply {
        self.serve_from(request, Origin::Tool)
    }

    /// One request, one reply. A query reads; a command runs through the
    /// core under its operation id, and its reply is logged so a repeat
    /// of the same id is answered from the log without running again.
    /// The owner's `session.send` becomes `OwnerSend`, which answers a
    /// standing ask; a tool's stays `SendInput`, which leaves it.
    fn serve_from(&mut self, request: &wire::Request, origin: Origin) -> wire::Reply {
        if !request.body.is_command() {
            return self.answer(&request.body);
        }
        // An answer on the board is the owner's tap; a socket client
        // could claim one, so it is refused before its op is looked up
        // or logged.
        if origin == Origin::Tool && matches!(request.body, wire::Body::StandingAnswer { .. }) {
            return wire::Reply::failed("standing.answer is taken only from a paired device");
        }
        let op = &request.op;
        if op.trim().is_empty() {
            return wire::Reply::failed("a command needs an op");
        }
        if let Some(reply) = self.replied(op) {
            return reply;
        }
        let action = match ControlAction::try_from(request.body.clone()) {
            Ok(ControlAction::SendInput { id, text }) if origin == Origin::Owner => {
                ControlAction::OwnerSend { id, text }
            }
            Ok(action) => action,
            Err(reason) => return wire::Reply::failed(reason),
        };
        if request.body.class() == wire::Class::NonReplayable {
            // A repeat could spend money or type twice, so the request
            // line goes down before anything runs: an op with a request
            // line and no reply was started and is never run again.
            if self.requested(op) {
                return wire::Reply::failed(
                    "interrupted: the host started this operation and its outcome is unknown",
                );
            }
            let line = OpLine::Requested {
                op: op.clone(),
                kind: request.body.kind(),
                ids: Vec::new(),
                at: SystemTime::now(),
            };
            if let Err(e) = self.services.operations.append(&line) {
                log::error!("operations log: {e}");
                return wire::Reply::failed(format!("the operations log refused the request: {e}"));
            }
        }
        self.dispatch(AppAction::Control {
            op: op.clone(),
            action,
        });
        let reply = match self.core.take_control_outcome(op) {
            None => wire::Reply::failed("the command produced no outcome"),
            Some(ControlOutcome {
                error: Some(reason),
                ..
            }) => wire::Reply::failed(reason),
            // A command that answers in words (an opened item's key)
            // made no record to report.
            Some(ControlOutcome {
                text: Some(text), ..
            }) => wire::Reply::Text { text },
            Some(ControlOutcome { made, .. }) => {
                let launched = made.iter().any(|m| {
                    m.kind == wire::RecordKind::Session
                        && uuid::Uuid::parse_str(&m.id)
                            .is_ok_and(|id| self.core.host_status(RecordId(id)).is_some())
                });
                if launched {
                    wire::Reply::Launched { made }
                } else {
                    wire::Reply::Persisted { made }
                }
            }
        };
        let line = OpLine::Replied {
            op: op.clone(),
            reply: serde_json::to_string(&reply).unwrap_or_default(),
            at: SystemTime::now(),
        };
        if let Err(e) = self.services.operations.append(&line) {
            log::error!("operations log: {e}");
        }
        reply
    }

    /// Whether the log holds a request line for `op`.
    fn requested(&self, op: &str) -> bool {
        self.services
            .operations
            .find(op)
            .iter()
            .any(|l| matches!(l, OpLine::Requested { .. }))
    }

    /// The reply already given to `op`, if the log has one.
    fn replied(&self, op: &str) -> Option<wire::Reply> {
        self.services
            .operations
            .find(op)
            .into_iter()
            .find_map(|line| match line {
                OpLine::Replied { reply, .. } => wire::Reply::parse(&reply).ok(),
                OpLine::Requested { .. } => None,
            })
    }

    #[allow(clippy::too_many_lines)] // one arm per query
    fn answer(&self, body: &wire::Body) -> wire::Reply {
        let now = SystemTime::now();
        let core = &self.core;
        match body {
            wire::Body::Projects { space } => {
                let space = match space {
                    Some(s) => match parse_uuid("space", s) {
                        Ok(id) => Some(SpaceId(id)),
                        Err(reason) => return wire::Reply::failed(reason),
                    },
                    None => None,
                };
                wire::Reply::Projects {
                    projects: core.project_views(space),
                }
            }
            wire::Body::Spaces => wire::Reply::Spaces {
                spaces: core.space_views(),
            },
            wire::Body::Sets { space } => match parse_uuid("space", space) {
                Ok(id) => wire::Reply::Sets {
                    sets: core.set_views(SpaceId(id)),
                },
                Err(reason) => wire::Reply::failed(reason),
            },
            wire::Body::Sessions { project } => match parse_uuid("project", project) {
                Ok(id) => match core.workspace(ProjectId(id)) {
                    Some(w) => wire::Reply::Sessions {
                        sessions: w
                            .sessions
                            .iter()
                            .filter_map(|s| core.session_view(s.id, now))
                            .collect(),
                    },
                    None => wire::Reply::failed("no such project"),
                },
                Err(reason) => wire::Reply::failed(reason),
            },
            wire::Body::Session { session } => match parse_uuid("session", session) {
                Ok(id) => match core.session_view(RecordId(id), now) {
                    Some(session) => wire::Reply::Session { session },
                    None => wire::Reply::failed("no such session"),
                },
                Err(reason) => wire::Reply::failed(reason),
            },
            wire::Body::Waiting => wire::Reply::Waiting {
                sessions: core.waiting_views(now),
            },
            wire::Body::Workflow { run } => match parse_uuid("run", run) {
                Ok(id) => match core.run_view(WorkflowId(id)) {
                    Some(run) => wire::Reply::Workflow { run },
                    None => wire::Reply::failed("no such run"),
                },
                Err(reason) => wire::Reply::failed(reason),
            },
            wire::Body::Workflows { project } => match parse_uuid("project", project) {
                Ok(id) => match core.workspace(ProjectId(id)) {
                    Some(w) => wire::Reply::Workflows {
                        runs: w
                            .workflows
                            .iter()
                            .filter_map(|r| core.run_view(r.id))
                            .collect(),
                    },
                    None => wire::Reply::failed("no such project"),
                },
                Err(reason) => wire::Reply::failed(reason),
            },
            wire::Body::Find { operation } => wire::Reply::Found {
                records: self.find_op(operation, now),
            },
            wire::Body::OpStatus { operation } => wire::Reply::OpStatus {
                status: self.op_status(operation),
            },
            wire::Body::SessionScreen { session, lines } => match parse_uuid("session", session) {
                Ok(id) => self.screen(RecordId(id), *lines),
                Err(reason) => wire::Reply::failed(reason),
            },
            wire::Body::EnvResolve { session, token } => match parse_uuid("session", session) {
                Ok(id) => self.env_resolve(RecordId(id), token),
                Err(reason) => wire::Reply::failed(reason),
            },
            wire::Body::EnvSets => wire::Reply::EnvSets {
                sets: core.env_set_views(),
            },
            wire::Body::EnvRunner => wire::Reply::EnvRunner {
                sets: core.runner_env_sets(),
            },
            wire::Body::SessionItems {
                session,
                token,
                filter,
            } => self.items_list(session, token, filter.as_deref(), now),
            wire::Body::SessionItemsRead {
                session,
                token,
                read,
            } => match self.items_read(session, token, read, now) {
                Ok(text) => wire::Reply::Text { text },
                Err(reason) => wire::Reply::failed(reason),
            },
            wire::Body::StandingItems { name } => self.standing_items_masked(name, now),
            _ => wire::Reply::failed("not a query"),
        }
    }

    /// A standing agent's items for `standing.items` on the control
    /// socket, masked on the frame as `session.screen` is: the reply is
    /// another program's input, where a secret must never appear.
    fn standing_items_masked(&self, name: &str, now: SystemTime) -> wire::Reply {
        let (Some(mut items), Some(id)) = (
            self.core.item_views(name, now),
            self.core.standing_record_named(name),
        ) else {
            return wire::Reply::failed("no such standing agent");
        };
        match self.mask_items(id, &mut items) {
            Ok(()) => wire::Reply::StandingItems { items },
            Err(reason) => wire::Reply::failed(reason),
        }
    }

    /// The secret values of `id`'s project's and record's sets masked in
    /// every item, or why the set could not be resolved, in which case
    /// nothing may be sent.
    fn mask_items(&self, id: RecordId, items: &mut [wire::ItemView]) -> Result<(), String> {
        let policy = self.resolve_policy(id).map_err(|reason| {
            format!("the secret set could not be resolved ({reason}); nothing is sent unredacted")
        })?;
        let mask = |s: &mut String| *s = redact(s, &policy.secrets);
        for item in items {
            mask_item(item, &mask);
        }
        Ok(())
    }

    /// The helper's own items, token checked and masked: what every
    /// `switchboard-item` read renders. An agent's text may quote a
    /// secret it read, and the reply lands in its tool result.
    fn agent_items_masked(
        &self,
        session: &str,
        token: &str,
        now: SystemTime,
    ) -> Result<(String, Vec<wire::ItemView>), String> {
        let id = RecordId(parse_uuid("session", session)?);
        let (agent, mut items) = self.core.agent_items(id, token, now)?;
        self.mask_items(id, &mut items)?;
        Ok((agent, items))
    }

    /// The token holder's subscriptions as a list ends with them, on a
    /// line of their own and masked like the items above them; empty
    /// without any.
    fn subscriptions_masked(&self, session: &str) -> Result<String, String> {
        let id = RecordId(parse_uuid("session", session)?);
        let Some(text) = self.core.subscriptions_text(id) else {
            return Ok(String::new());
        };
        let policy = self.resolve_policy(id).map_err(|reason| {
            format!("the secret set could not be resolved ({reason}); nothing is sent unredacted")
        })?;
        Ok(format!("\n{}", redact(&text, &policy.secrets)))
    }

    /// The helper's plain `list`; `filter` is `open`, `due`, `waits`
    /// (the ticket waits), or every item. All but `due` end with the
    /// subscriptions, where Codex, typed no decision line, reads them.
    fn items_list(
        &self,
        session: &str,
        token: &str,
        filter: Option<&str>,
        now: SystemTime,
    ) -> wire::Reply {
        use crate::core::items::{ListFilter, list_text};
        let listed = || -> Result<String, String> {
            let (_, items) = self.agent_items_masked(session, token, now)?;
            let mut text = match filter {
                Some("waits") => {
                    let id = RecordId(parse_uuid("session", session)?);
                    let (codex, down) = self.core.waits_context(id);
                    crate::core::ticket_waits::waits_text(&items, codex, &down)
                }
                Some("open") => list_text(&items, ListFilter::Open, None),
                Some("due") => return Ok(list_text(&items, ListFilter::Due, None)),
                _ => list_text(&items, ListFilter::All, None),
            };
            text.push_str(&self.subscriptions_masked(session)?);
            Ok(text)
        };
        match listed() {
            Ok(text) => wire::Reply::Text { text },
            Err(reason) => wire::Reply::failed(reason),
        }
    }

    /// `show`, the closed or searched `list`, and `export`, rendered from
    /// the masked items.
    fn items_read(
        &self,
        session: &str,
        token: &str,
        read: &wire::ItemRead,
        now: SystemTime,
    ) -> Result<String, String> {
        use crate::core::items::{
            ListFilter, export_json, export_text, list_text, normal_key, show_text,
        };
        let since = |text: &Option<String>| text.as_deref().map(local_day_start).transpose();
        match read {
            wire::ItemRead::Show { key } => {
                let (_, items) = self.agent_items_masked(session, token, now)?;
                let key = normal_key(key);
                items
                    .iter()
                    .find(|i| i.key == key)
                    .map(show_text)
                    .ok_or_else(|| format!("no item {key}"))
            }
            wire::ItemRead::List {
                closed,
                since: day,
                search,
            } => {
                let since = since(day)?;
                if since.is_some() && !closed {
                    return Err("--since goes with --closed".into());
                }
                let (_, items) = self.agent_items_masked(session, token, now)?;
                let filter = if *closed {
                    ListFilter::Closed { since }
                } else {
                    ListFilter::All
                };
                Ok(list_text(&items, filter, search.as_deref()))
            }
            wire::ItemRead::Export { since: day, json } => {
                let since = since(day)?;
                let (agent, items) = self.agent_items_masked(session, token, now)?;
                Ok(if *json {
                    export_json(&agent, &items, since)
                } else {
                    export_text(&agent, &items, since)
                })
            }
        }
    }

    /// The variables of a session's granted sets, for `switchboard-env`,
    /// answered only to the holder of the session's launch token. Never
    /// logged: queries reach no operations line, and the log lines here
    /// carry names only.
    fn env_resolve(&self, id: RecordId, token: &str) -> wire::Reply {
        let Some(record) = self.core.session(id) else {
            return wire::Reply::failed("no such session");
        };
        let Some(hash) = &record.token_hash else {
            return wire::Reply::failed("this session was launched before tokens; restart it");
        };
        if token.is_empty() || token_hash(token) != *hash {
            return wire::Reply::failed("token does not match");
        }
        match self.resolve_record_sets(record) {
            Ok(resolved) => {
                log::info!(
                    "env.resolve for {}: {} variables",
                    id.host_name(),
                    resolved.pairs.len()
                );
                wire::Reply::Env {
                    pairs: resolved.pairs,
                    aws: resolved.aws.as_ref().map(aws_view),
                    missing: resolved.missing,
                }
            }
            Err(reason) => wire::Reply::failed(reason),
        }
    }

    /// What the record's and its project's grants resolve to now: values
    /// are never cached, so a grant or a secret changed since launch is
    /// what the next `exec` gets.
    fn resolve_record_sets(&self, record: &SessionRecord) -> Result<SetsResolved, String> {
        let project = self
            .core
            .workspace(record.project)
            .map(|w| w.project.env_sets.as_slice())
            .unwrap_or_default();
        let lookup = |account: &str| self.services.secrets.get(account).ok().flatten();
        resolve_sets(
            &self.core.settings().env_sets,
            project,
            &record.env_sets,
            &lookup,
        )
    }

    /// The last lines of a running session's pane for `session.screen`,
    /// with the values of its project's secrets replaced by their names:
    /// the reply becomes another program's output, where a secret must
    /// never appear.
    fn screen(&self, id: RecordId, lines: Option<u32>) -> wire::Reply {
        if !self.core.is_running(id) {
            return wire::Reply::failed("not running");
        }
        let n = lines.unwrap_or(40).clamp(1, 200) as usize;
        // Lines above the ones returned, redacted with them, so a value
        // wrapped across the window's first line is still found whole.
        let text = match self
            .services
            .host
            .snapshot(&HostId(id.host_name()), Some(n + SCREEN_SLACK_LINES))
        {
            Ok(text) => text,
            Err(e) => return wire::Reply::failed(format!("snapshot: {e}")),
        };
        let policy = match self.resolve_policy(id) {
            Ok(policy) => policy,
            Err(reason) => {
                return wire::Reply::failed(format!(
                    "the secret set could not be resolved ({reason}); nothing is sent unredacted"
                ));
            }
        };
        let redacted = redact(&text, &policy.secrets);
        if redacted != text {
            log::debug!("session.screen for {}: secrets redacted", id.host_name());
        }
        let kept: Vec<&str> = redacted.trim_end().lines().collect();
        wire::Reply::Screen {
            text: kept[kept.len().saturating_sub(n)..].join("\n"),
        }
    }

    /// Every record `op` made: the ones still present with their state,
    /// and the ones the log names that are gone, marked removed. The log
    /// is read first, so a record removed in the window is still
    /// reported as made.
    fn find_op(&self, op: &str, now: SystemTime) -> Vec<wire::Found> {
        let mut found = self.core.records_with_op(op, now);
        for line in self.services.operations.find(op) {
            let OpLine::Requested { kind, ids, .. } = line else {
                continue;
            };
            for (n, id) in ids.iter().enumerate() {
                if !found.iter().any(|f| &f.id == id) {
                    found.push(wire::Found {
                        kind: logged_kind(&kind, n),
                        id: id.clone(),
                        removed: true,
                        session: None,
                        run: None,
                    });
                }
            }
        }
        found
    }

    /// Requests are answered in the same frame they run, so a request
    /// line with no reply line can only mean the app died between the
    /// two; so can a record still marked as launching.
    fn op_status(&self, op: &str) -> wire::OpStatus {
        let replied = self.replied(op);
        let requested = self
            .services
            .operations
            .find(op)
            .iter()
            .any(|l| matches!(l, OpLine::Requested { .. }));
        let interrupted = self.core.interrupted_ops().iter().any(|o| o == op);
        if interrupted {
            return wire::OpStatus::Interrupted;
        }
        match replied {
            Some(reply) => wire::OpStatus::Done {
                reply: Box::new(reply),
            },
            None if requested => wire::OpStatus::Interrupted,
            None => wire::OpStatus::Unknown,
        }
    }
}

fn now_ms() -> u64 {
    epoch_millis(SystemTime::now())
}

/// Milliseconds since the epoch, the wire's time; zero before it.
fn epoch_millis(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// A card's caption: the last line of a pane with something on it.
fn caption_of(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_owned())
}

/// A status reply as the core takes it: a status, or `None` for no
/// runner (an error, or an answer that is not a status).
fn status_of(result: io::Result<Reply>) -> Option<Status> {
    match result {
        Ok(Reply::Status(status)) => Some(status),
        Ok(Reply::Failed { reason }) => {
            log::warn!("dispatch status failed: {reason}");
            None
        }
        Ok(_) => {
            log::warn!("dispatch status answered with another reply");
            None
        }
        Err(e) => {
            log::debug!("dispatch status: {e}");
            None
        }
    }
}

type DispatchDone = (Body, io::Result<Reply>);

/// The Dispatch port, called from a thread of its own when it may
/// block: a runner holds its writer lock while a ticket's step fetches
/// or launches, and a frame must not wait for that. Calls are answered
/// in order through `drain`. Only the real adapter blocks; a port that
/// says it cannot (`may_block`) is called in place, so a test with a
/// fake sees its reply on the same frame.
struct DispatchWorker {
    command: PathBuf,
    data_dir: PathBuf,
    inline: Option<Box<dyn DispatchPort>>,
    jobs: Option<std::sync::mpsc::Sender<Body>>,
    done: Option<std::sync::mpsc::Receiver<DispatchDone>>,
    /// The thread's reads of the `dispatch` on disk, one sent before
    /// each status call, so it is in the channel before that answer.
    disk: Option<std::sync::mpsc::Receiver<Option<BuildId>>>,
    /// The last of those reads.
    on_disk: Option<BuildId>,
    /// A status poll is on the thread; the next waits for its answer
    /// rather than queueing behind a slow call twice.
    status_in_flight: bool,
}

impl DispatchWorker {
    fn new(port: Option<Box<dyn DispatchPort>>) -> Self {
        let Some(mut port) = port else {
            return Self {
                command: PathBuf::new(),
                data_dir: PathBuf::new(),
                inline: None,
                jobs: None,
                done: None,
                disk: None,
                on_disk: None,
                status_in_flight: false,
            };
        };
        let command = port.command();
        let data_dir = port.data_dir();
        if !port.may_block() {
            return Self {
                command,
                data_dir,
                inline: Some(port),
                jobs: None,
                done: None,
                disk: None,
                on_disk: None,
                status_in_flight: false,
            };
        }
        let (jobs, job_rx) = std::sync::mpsc::channel::<Body>();
        let (done_tx, done) = std::sync::mpsc::channel::<DispatchDone>();
        let (disk_tx, disk) = std::sync::mpsc::channel::<Option<BuildId>>();
        let spawned = std::thread::Builder::new()
            .name("dispatch-port".into())
            .spawn(move || {
                for body in job_rx {
                    // The port moved to this thread, so the file is read
                    // here too, and sent ahead of the answer it goes with.
                    if matches!(body, Body::Status) {
                        let _ = disk_tx.send(port.build_on_disk());
                    }
                    let result = port.call(&body);
                    if done_tx.send((body, result)).is_err() {
                        break;
                    }
                }
            });
        if let Err(e) = spawned {
            log::error!("dispatch port thread: {e}");
        }
        Self {
            command,
            data_dir,
            inline: None,
            jobs: Some(jobs),
            done: Some(done),
            disk: Some(disk),
            on_disk: None,
            status_in_flight: false,
        }
    }

    /// The `dispatch` on disk as last read: now for a port called in
    /// place, else the thread's latest read.
    fn build_on_disk(&mut self) -> Option<BuildId> {
        if let Some(port) = &self.inline {
            return port.build_on_disk();
        }
        if let Some(disk) = &self.disk
            && let Some(last) = disk.try_iter().last()
        {
            self.on_disk = last;
        }
        self.on_disk.clone()
    }

    /// Send one call. In place, the reply comes back now; on the
    /// thread, it comes through `drain` and this is `None`.
    fn call(&mut self, body: Body) -> Option<DispatchDone> {
        if let Some(port) = &mut self.inline {
            let result = port.call(&body);
            return Some((body, result));
        }
        let why = match &self.jobs {
            Some(jobs) if jobs.send(body.clone()).is_ok() => return None,
            Some(_) => "the dispatch port thread is gone",
            None => "the app runs without a Dispatch port",
        };
        Some((body, Err(io::Error::other(why))))
    }

    /// Ask for the status, unless the last ask is still on the thread.
    fn poll_status(&mut self) -> Option<DispatchDone> {
        if self.jobs.is_some() {
            if self.status_in_flight {
                return None;
            }
            self.status_in_flight = true;
        }
        self.call(Body::Status)
    }

    fn drain(&mut self) -> Vec<DispatchDone> {
        let Some(done) = &self.done else {
            return Vec::new();
        };
        let finished: Vec<DispatchDone> = done.try_iter().collect();
        self.finished(finished)
    }

    /// The next reply the thread finishes, waiting up to `timeout` for
    /// it; nothing when it does not come in time.
    fn wait(&mut self, timeout: Duration) -> Vec<DispatchDone> {
        let Some(done) = &self.done else {
            return Vec::new();
        };
        let finished: Vec<DispatchDone> = done.recv_timeout(timeout).into_iter().collect();
        self.finished(finished)
    }

    fn finished(&mut self, finished: Vec<DispatchDone>) -> Vec<DispatchDone> {
        if finished
            .iter()
            .any(|(body, _)| matches!(body, Body::Status))
        {
            self.status_in_flight = false;
        }
        finished
    }
}

/// The remote port's protocol version, in `/info`.
const REMOTE_PROTOCOL: u32 = 1;
/// The remote port's caps: a reply's bytes, a string in a view, and a
/// session's notes when the session is read alone.
const BODY_CAP: usize = 1024 * 1024;
const STRING_CAP: usize = 4 * 1024;
/// The most of the ticket list's own bytes: under the body cap by the
/// envelope and by what a mask's markers may add.
const TICKET_LIST_BUDGET: usize = BODY_CAP * 3 / 4;
/// The most a `send` carries, and the longest operation id a device
/// may make.
const SEND_BYTES_CAP: usize = 16 * 1024;
const OP_CAP: usize = 64;
/// The longest name a device gives a session it opens.
const NAME_CAP: usize = 128;
/// The most speech events one dictation request carries.
const DICTATION_EVENTS_CAP: usize = 256;
/// How often the drafts are fingerprinted for `changed` events.
const DRAFT_PASS_EVERY: Duration = Duration::from_millis(150);
/// The most of a session's notes, or a ticket's notes and body, read
/// alone.
const LONG_TEXT_CAP: usize = 64 * 1024;
/// The most of a ticket's file a device reads as text: a plan or a
/// review's findings run long, and a device shows them whole.
const FILE_CAP: usize = 256 * 1024;
/// The most of an evidence image the port serves, as base64 inside the
/// body cap; a screenshot is well under it.
const IMAGE_CAP: u64 = 700 * 1024;
/// The most of the one reply that carries an image asked for with
/// `large=1`: `LARGE_IMAGE_CAP` as base64, and the envelope.
const LARGE_BODY_CAP: usize = 44 * 1024 * 1024;

/// A reply that carries `body`, as of `epoch` and `revision`.
fn body_json(epoch: uuid::Uuid, revision: u64, body: &serde_json::Value) -> Vec<u8> {
    serde_json::json!({ "epoch": epoch, "revision": revision, "body": body })
        .to_string()
        .into_bytes()
}

/// A reply that says why there is no body.
fn failure_json(epoch: uuid::Uuid, revision: u64, code: &str, message: &str) -> Vec<u8> {
    serde_json::json!({
        "epoch": epoch,
        "revision": revision,
        "error": { "code": code, "message": message },
    })
    .to_string()
    .into_bytes()
}

/// An image read's body: its bytes as base64 with their media type.
fn image_body(key: &str, path: &Path, bytes: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "key": key,
        "media": crate::core::tickets::image_media(path).unwrap_or("application/octet-stream"),
        "data": base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

/// How the port refuses an image it did not read.
fn image_refusal(why: crate::adapters::evidence::Refused) -> (u16, &'static str, &'static str) {
    match why {
        crate::adapters::evidence::Refused::Gone => (404, "not_found", "the file is gone"),
        crate::adapters::evidence::Refused::TooLarge => (
            413,
            "too_large",
            "the image is over what the port serves; open it on the host",
        ),
    }
}
/// How long a browser keeps its pairing cookie: 400 days, the most a
/// browser honours.
const COOKIE_MAX_AGE_SECS: u64 = 400 * 24 * 60 * 60;

/// The cookie a browser paired with this host keeps its token in.
/// Cookies ignore ports, so two hosts on one address share a jar; the
/// name carries the server id so neither overwrites the other's, and
/// the id survives a key rotation. `__Host-` has the browser refuse it
/// unless it is `Secure`, `Path=/` and bound to this host alone.
fn remote_cookie_name(server_id: uuid::Uuid) -> String {
    format!("__Host-sb-{server_id}")
}

/// Whether a device's call `a` is answered by Dispatch's reply to
/// `body`: the same thing asked of the same ticket or project. Ticket
/// commands are matched in `answer_ticket_call` instead.
fn same_call(a: &Body, body: &Body) -> bool {
    match (a, body) {
        (Body::Report { ticket }, Body::Report { ticket: t })
        | (Body::Events { ticket, .. }, Body::Events { ticket: t, .. }) => ticket == t,
        (Body::Artifact { path, .. }, Body::Artifact { path: p, .. }) => path == p,
        (Body::Brief { project }, Body::Brief { project: p }) => project == p,
        // Every field of an owner-channel call counts, the device's id
        // among them: one device's pending read must never be answered
        // with another's message.
        (Body::SupervisorAsk { .. }, Body::SupervisorAsk { .. })
        | (Body::SupervisorAskStatus { .. }, Body::SupervisorAskStatus { .. })
        | (Body::SupervisorAskWithdraw { .. }, Body::SupervisorAskWithdraw { .. }) => a == body,
        _ => false,
    }
}

/// How many owner-channel ops the app remembers the message of.
const ASK_OPS_KEPT: usize = 256;

/// Who an agent device acts as in Dispatch's records.
fn agent_name(device: &PairedDevice) -> String {
    format!("mcp:{}", device.name)
}

/// An owner-channel message on the wire before the supervisor has
/// answered: the message and where it stands, with no reply.
fn ask_json(a: &dispatch_control::AskView) -> serde_json::Value {
    serde_json::json!({
        "id": a.id,
        "state": a.state,
        "reply": serde_json::Value::Null,
        "ask": a,
    })
}

/// `root` canonicalised when it is a directory strictly below a direct
/// child of `home`, with no component that starts with a dot; a link
/// out of the home directory resolves outside it and is refused.
fn project_root_below_home(root: &Path, home: &Path) -> Option<PathBuf> {
    let home = home.canonicalize().ok()?;
    let root = root.canonicalize().ok()?;
    if !root.is_dir() {
        return None;
    }
    let below = root.strip_prefix(&home).ok()?;
    let parts: Vec<_> = below.components().collect();
    let clean = parts.len() >= 2
        && parts.iter().all(|c| match c {
            std::path::Component::Normal(name) => !name.to_string_lossy().starts_with('.'),
            _ => false,
        });
    clean.then_some(root)
}

/// The ticket a call to Dispatch is about.
fn body_ticket(body: &Body) -> Option<&str> {
    match body {
        Body::Decide { ticket, .. }
        | Body::Resume { ticket }
        | Body::Close { ticket, .. }
        | Body::Events { ticket, .. }
        | Body::Artifact { ticket, .. } => Some(ticket),
        _ => None,
    }
}

/// The last `cap` bytes of `text` or fewer, starting on a character
/// boundary; `None` when it is within the cap.
fn keep_end(text: &str, cap: usize) -> Option<String> {
    if text.len() <= cap {
        return None;
    }
    let mut start = text.len() - cap;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    Some(text[start..].to_owned())
}

/// Cut every string in `value` to its cap, a field named in `longs` to
/// the cap beside its name, at any depth, and the rest to `STRING_CAP`,
/// naming each cut field in a `truncated` list on its object, so no
/// field leaves unbounded and a client can tell a short value from a
/// cut one. The table is per read because one name means different
/// things in different replies: a file's `text` is the file, an event's
/// is a line.
fn bound_strings(value: &mut serde_json::Value, longs: &[(&str, usize)]) {
    match value {
        serde_json::Value::Object(map) => {
            let mut cut = Vec::new();
            for (name, field) in map.iter_mut() {
                match field {
                    serde_json::Value::String(s) => {
                        let cap = longs
                            .iter()
                            .find(|(long, _)| long == name)
                            .map_or(STRING_CAP, |&(_, cap)| cap);
                        if s.len() > cap {
                            let mut end = cap;
                            while !s.is_char_boundary(end) {
                                end -= 1;
                            }
                            s.truncate(end);
                            cut.push(name.clone());
                        }
                    }
                    other => bound_strings(other, longs),
                }
            }
            if !cut.is_empty() {
                map.insert("truncated".into(), serde_json::json!(cut));
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                bound_strings(item, longs);
            }
        }
        _ => {}
    }
}

/// Local midnight at the start of `day` (`YYYY-MM-DD`): the owner's
/// day, as the board counts it, so the core is handed a plain time.
fn local_day_start(day: &str) -> Result<SystemTime, String> {
    use chrono::{Local, TimeZone};
    let date = chrono::NaiveDate::parse_from_str(day.trim(), "%Y-%m-%d")
        .map_err(|_| format!("--since {day:?} is not a date such as 2026-12-07"))?;
    Local
        .from_local_datetime(&date.and_time(chrono::NaiveTime::MIN))
        .earliest()
        .map(SystemTime::from)
        .ok_or_else(|| format!("--since {day:?} has no local midnight"))
}

/// Every free-text field of an item put through `mask`: what the agent
/// wrote, which may quote a secret it read.
fn mask_item(item: &mut wire::ItemView, mask: &dyn Fn(&mut String)) {
    mask(&mut item.title);
    mask(&mut item.body);
    for option in &mut item.options {
        mask(&mut option.word);
        mask(&mut option.consequence);
    }
    if let Some(wait) = &mut item.waits_on {
        if let Some(event) = &mut wait.event {
            mask(event);
        }
        mask(&mut wait.next);
        if let Some(line) = &mut wait.due_fired {
            mask(line);
        }
        if let Some(ticket) = &mut wait.ticket {
            mask(&mut ticket.ticket);
            if let Some(host) = &mut ticket.host {
                mask(host);
            }
            if let Some(line) = &mut ticket.fired {
                mask(line);
            }
        }
    }
    if let Some(answer) = &mut item.answer {
        mask(&mut answer.words);
    }
    for entry in &mut item.history {
        mask(&mut entry.text);
    }
    for link in &mut item.links {
        mask(link);
    }
    mask(&mut item.detail);
}

/// A path under a project's root from the raw segments a request named
/// it by, each percent-decoded once and only then checked, so an escape
/// cannot carry a name past the checks. A decoded name is one component:
/// one that is empty, `.` or `..`, or holds a `/` or a NUL, is refused.
fn decoded_relative_path(segments: &[&str]) -> Result<PathBuf, &'static str> {
    const REFUSED: &str = "the path is relative to the project root, one name per segment, \
         each percent-encoded once, with no empty, `.` or `..` segment \
         and no `/` or NUL in a name";
    let mut relative = PathBuf::new();
    for segment in segments {
        let name = content::percent_decoded(segment).ok_or(REFUSED)?;
        if matches!(name.as_str(), "" | "." | "..") || name.contains(['/', '\0']) {
            return Err(REFUSED);
        }
        relative.push(name);
    }
    if relative.as_os_str().is_empty() {
        return Err(REFUSED);
    }
    Ok(relative)
}

/// One edited file's diff: the base of the repository holding `dir` as
/// of `since`, then `path` (absolute) against it, named relative to the
/// repository's top.
fn edited_diff(
    working: &dyn crate::ports::changes::WorkingChanges,
    dir: &std::path::Path,
    since: Option<SystemTime>,
    path: &std::path::Path,
) -> Result<crate::ports::changes::FileDiff, String> {
    let base = working.work_base(dir, since)?;
    // Both sides resolved, so a symlinked temp or home directory still
    // puts the file under the top.
    let canonical =
        |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let top = canonical(&base.top);
    let file = match path.parent() {
        Some(parent) => canonical(parent).join(path.file_name().unwrap_or_default()),
        None => path.to_path_buf(),
    };
    let relative = file
        .strip_prefix(&top)
        .map_err(|_| "the file is not in the session's repository".to_owned())?;
    working.work_diff(&base.top, &base.sha, &relative.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use super::{RefusalSummary, SwitchboardApp};
    use crate::adapters::fakes;
    use crate::content::redact;
    use crate::core::model::{
        EnvSet, EnvVar, Project, ProjectEnv, ProjectId, SessionKind, SpaceId, Workspace,
    };
    use crate::core::{AgentKind, AppAction, ControlAction, DispatchRole, Launch};
    use crate::core::{RECORD_TOKEN_ENV, token_hash};
    use crate::ports::host::SpawnSpec;

    /// A request's path segments are decoded once each and checked as
    /// decoded, so no escape names a directory, a parent or a NUL.
    #[test]
    fn path_segments_are_decoded_once_and_checked_as_decoded() {
        let read = |raw: &str| super::decoded_relative_path(&raw.split('/').collect::<Vec<_>>());
        for (raw, path) in [
            ("docs/plan.md", "docs/plan.md"),
            ("my%20notes.md", "my notes.md"),
            ("caf%C3%A9.md", "café.md"),
            ("50%25.md", "50%.md"),
            ("a%2Bb.md", "a+b.md"),
            ("a+b.md", "a+b.md"),
            ("%252e", "%2e"),
            ("%252e%252e/x.md", "%2e%2e/x.md"),
            ("a%3Fb%23c.md", "a?b#c.md"),
        ] {
            assert_eq!(read(raw), Ok(PathBuf::from(path)), "{raw}");
        }
        #[cfg(unix)]
        {
            let path = read("docs%5Ca.md").unwrap();
            assert_eq!(path.components().count(), 1, "{path:?}");
            assert_eq!(path, PathBuf::from("docs\\a.md"));
        }
        for raw in [
            "",
            "docs%2Fplan.md",
            "%2Fetc%2Fpasswd",
            "..%2Fx",
            "../plan.md",
            "%2e%2e/plan.md",
            ".%2e/plan.md",
            "docs/%2e%2e/plan.md",
            "%2E%2E",
            "%2e",
            "docs//plan.md",
            "docs/./plan.md",
            "plan.md/",
            "a%00b.md",
            "%zz",
            "cut%2",
            "%+f",
            "%ff",
        ] {
            assert!(read(raw).is_err(), "{raw}: {:?}", read(raw));
        }
        assert!(super::decoded_relative_path(&[]).is_err());
    }

    /// A ticket read alone keeps its notes and body to the long cap,
    /// while a `text` in the same reply, an event's, stays short.
    #[test]
    fn bound_strings_gives_the_long_cap_only_to_the_fields_named() {
        let long = "n".repeat(super::LONG_TEXT_CAP);
        let mut value = serde_json::json!({
            "notes": long.clone(),
            "body": long.clone(),
            "events": [{ "text": long.clone() }],
        });
        super::bound_strings(
            &mut value,
            &[
                ("notes", super::LONG_TEXT_CAP),
                ("body", super::LONG_TEXT_CAP),
            ],
        );
        assert_eq!(value["notes"], long.as_str());
        assert_eq!(value["body"], long.as_str());
        assert!(value["truncated"].is_null(), "{}", value["truncated"]);
        let event = &value["events"][0];
        assert_eq!(event["text"].as_str().unwrap().len(), super::STRING_CAP);
        assert_eq!(event["truncated"], serde_json::json!(["text"]));
    }

    /// With no table, as the ticket list is bounded, every string is
    /// cut to the short cap.
    #[test]
    fn bound_strings_with_no_table_cuts_every_string_short() {
        let mut value = serde_json::json!({ "body": "b".repeat(20 * 1024) });
        super::bound_strings(&mut value, &[]);
        assert_eq!(value["body"].as_str().unwrap().len(), super::STRING_CAP);
        assert_eq!(value["truncated"], serde_json::json!(["body"]));
    }

    /// Refusals are counted per cause and come out as one line each
    /// once a minute has passed since the first, then start again.
    #[test]
    fn refusals_are_summed_per_cause_and_logged_once_a_minute() {
        let at = Duration::from_secs;
        let mut summary = RefusalSummary::default();
        assert!(summary.flush(at(600)).is_empty(), "nothing counted");
        summary.count("wrong_code", 1, at(10));
        summary.count("rate_limited", 0, at(11));
        summary.count("wrong_code", 1, at(20));
        summary.count("rate_limited", 4, at(30));
        assert!(summary.flush(at(69)).is_empty(), "not a minute yet");
        assert_eq!(
            summary.flush(at(70)),
            vec![
                "remote: 4 refused rate_limited in the last minute",
                "remote: 2 refused wrong_code in the last minute",
            ]
        );
        assert!(summary.flush(at(200)).is_empty(), "reset after a flush");
        summary.count("unauthorized", 1, at(300));
        assert!(summary.flush(at(359)).is_empty(), "the minute starts again");
        assert_eq!(summary.flush(at(360)).len(), 1);
    }

    /// Two sets that name the same secret each keep their own value
    /// in the policy ticket text is masked with, not only the last.
    #[test]
    fn ticket_policies_mask_each_sets_value_of_a_shared_name() {
        let services = fakes::services();
        let secrets = services.secrets.clone();
        let mut app = SwitchboardApp::with_services(services);
        let set = |name: &str, secret: bool| EnvSet {
            name: name.into(),
            vars: vec![EnvVar {
                name: "API_KEY".into(),
                value: String::new(),
                secret,
            }],
            aws: None,
        };
        // `plain` shares the name with a secret and holds no value.
        let settings = crate::core::model::Settings {
            env_sets: vec![set("staging", true), set("prod", true), set("plain", false)],
            ..crate::core::model::Settings::default()
        };
        app.core_mut_for_seeding().dispatch(
            AppAction::StoreLoaded(Ok(crate::ports::store::Loaded {
                workspaces: Vec::new(),
                notices: Vec::new(),
                settings,
                views: crate::core::model::Views::default(),
            })),
            crate::core::Clock::at(0),
        );
        for (name, value) in [("staging", "s-1"), ("prod", "p-2")] {
            secrets
                .set(
                    &crate::core::SecretScope::Set(name.into()).account("API_KEY"),
                    value,
                )
                .unwrap();
        }
        let mut masked: Vec<String> = app
            .ticket_policy_specs()
            .iter()
            .flat_map(|spec| {
                crate::content::resolve_policy(spec, &*secrets)
                    .unwrap()
                    .secrets
            })
            .map(|(_, value)| value)
            .collect();
        masked.sort();
        masked.dedup();
        assert_eq!(masked, ["p-2", "s-1"]);
    }

    /// An app on `host` with one running shell session, whose pane the
    /// host lists.
    fn app_with_a_pane(
        host: &fakes::FakeHost,
    ) -> (SwitchboardApp, crate::core::RecordId, ProjectId) {
        let mut services = fakes::services();
        services.host = std::sync::Arc::new(host.clone());
        let mut app = SwitchboardApp::with_services(services);
        let project = Project {
            id: ProjectId::new(),
            name: "p".into(),
            root: PathBuf::from("/work/p"),
            tags: Vec::new(),
            notes: String::new(),
            pinned: Vec::new(),
            env: ProjectEnv::default(),
            env_sets: Vec::new(),
            shown: Vec::new(),
            created: SystemTime::UNIX_EPOCH,
            last_active: SystemTime::UNIX_EPOCH,
            space: SpaceId::DEFAULT,
            op: None,
        };
        let pid = project.id;
        app.core_mut_for_seeding()
            .seed(vec![Workspace::new(project)], Vec::new());
        app.dispatch(AppAction::Control {
            op: "op-1".into(),
            action: ControlAction::NewSession {
                project: pid,
                name: "tester".into(),
                kind: SessionKind::Shell,
                cwd: "/work/p".into(),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        });
        let id = app.core.workspace(pid).unwrap().sessions[0].id;
        host.state().statuses = vec![running(id)];
        app.poll_now();
        assert!(app.core.is_running(id));
        (app, id, pid)
    }

    fn running(id: crate::core::RecordId) -> crate::ports::host::HostStatus {
        crate::ports::host::HostStatus {
            id: crate::ports::host::HostId(id.host_name()),
            liveness: crate::ports::host::Liveness::Running {
                pid: 1,
                command: "sh".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }
    }

    fn codex_core(waiting_on: Option<String>) -> (crate::core::AppCore, crate::core::RecordId) {
        let (app, id, _) = app_with_a_pane(&fakes::FakeHost::default());
        let mut workspaces = app.core.workspaces().to_vec();
        let record = &mut workspaces[0].sessions[0];
        record.kind = SessionKind::Agent(crate::core::AgentKind::Codex);
        record.waiting_on = waiting_on;
        let mut core = crate::core::AppCore::new();
        core.seed(workspaces, vec![running(id)]);
        (core, id)
    }

    #[test]
    fn codex_status_drives_cards_counts_and_remote_views_without_hooks() {
        use crate::core::revision::Fingerprints;
        use crate::core::{Activity, AppCore, CardState, Clock, CodexStatus};
        use crate::ports::host::Liveness;
        let (mut core, id) = codex_core(None);
        let now = Clock::at(60_000);
        let mut pane = running(id);
        pane.last_activity = Some(Clock::at(0).wall);
        let observe = |core: &mut AppCore, state| {
            let effects = core.dispatch(
                AppAction::HostObserved {
                    statuses: vec![pane.clone()],
                    codex: [(id, state)].into(),
                },
                now,
            );
            assert!(effects.is_empty(), "{effects:?}");
            assert_eq!(core.session(id).unwrap().activity, Activity::Unknown);
        };
        observe(&mut core, CodexStatus::Working);
        assert_eq!(core.card_state(id), CardState::Working);
        let mut before = Fingerprints::of(&core, now.wall);
        for (state, reason) in [
            (CodexStatus::Permission, "Codex needs approval"),
            (CodexStatus::Question, "Codex has a question"),
        ] {
            observe(&mut core, state);
            assert_eq!(core.card_state(id), CardState::WaitingOnYou);
            assert!(core.state_text(id).ends_with(reason));
            assert_eq!(core.waiting_count(), 1);
            let waiting = core.waiting_views(now.wall);
            assert_eq!(waiting.len(), 1);
            assert!(waiting[0].waiting);
            assert_eq!(waiting[0].waiting_reason.as_deref(), Some(reason));
            let after = Fingerprints::of(&core, now.wall);
            assert!(!before.changes(&after).is_empty());
            before = after;
        }
        observe(&mut core, CodexStatus::Working);
        assert_eq!(core.waiting_count(), 0);
        assert!(core.waiting_views(now.wall).is_empty());
        assert_eq!(core.waiting_reason(id), None);
        core.dispatch(AppAction::HostListed(vec![pane]), now);
        assert_eq!(core.card_state(id), CardState::Idle);
        core.dispatch(
            AppAction::HostObserved {
                statuses: vec![running(id)],
                codex: [(id, CodexStatus::Idle)].into(),
            },
            now,
        );
        assert_eq!(core.card_state(id), CardState::Idle);
        let mut dead = running(id);
        dead.liveness = Liveness::Exited { code: Some(1) };
        core.dispatch(
            AppAction::HostObserved {
                statuses: vec![dead],
                codex: [(id, CodexStatus::Permission)].into(),
            },
            now,
        );
        assert_eq!(core.card_state(id), CardState::Exited(Some(1)));
        assert_eq!(core.waiting_reason(id), None);
        assert_eq!(core.waiting_count(), 0);
    }

    #[test]
    fn codex_status_counts_a_prompt_separately_from_a_dispatch_decision() {
        use crate::core::{CardState, Clock, CodexStatus};
        let (mut core, id) = codex_core(Some("lanes decision".into()));
        core.dispatch(
            AppAction::DispatchStatus(Some(crate::ports::dispatch::Status::default())),
            Clock::at(2),
        );
        for (state, count) in [
            (CodexStatus::Idle, 0),
            (CodexStatus::Question, 1),
            (CodexStatus::Working, 0),
        ] {
            core.dispatch(
                AppAction::HostObserved {
                    statuses: vec![running(id)],
                    codex: [(id, state)].into(),
                },
                Clock::at(3),
            );
            assert_eq!(core.card_state(id), CardState::WaitingOnYou);
            assert_eq!(core.waiting_count(), count);
        }
    }

    #[test]
    fn codex_status_reaches_the_app_before_rollout_discovery_and_never_writes() {
        use crate::core::{AgentKind, CardState};
        use crate::ports::host::PipeStart;
        use std::os::unix::fs::MetadataExt as _;

        let host = fakes::FakeHost::default();
        let (mut app, id, _) = app_with_a_pane(&host);
        let mut workspaces = app.core.workspaces().to_vec();
        workspaces[0].sessions[0].kind = SessionKind::Agent(AgentKind::Codex);
        let mut pane = running(id);
        pane.last_activity = Some(SystemTime::UNIX_EPOCH);
        app.core_mut_for_seeding()
            .seed(workspaces, vec![pane.clone()]);
        let path = app.scrollback_path(&pane.id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            b"\x1b]7501;state=blocked:app=codex:kind=question\x1b\\",
        )
        .unwrap();
        let meta = path.metadata().unwrap();
        host.state().pipes.insert(
            pane.id.clone(),
            PipeStart {
                pid: 1,
                device: meta.dev(),
                inode: meta.ino(),
                offset: 0,
            },
        );
        host.state().statuses = vec![pane];
        app.poll_host();
        app.settle_host();
        assert_eq!(app.core.card_state(id), CardState::WaitingOnYou);
        assert_eq!(app.core.waiting_count(), 1);
        assert!(app.core.session(id).unwrap().resume.is_none());
        host.state().pipes.clear();
        app.poll_host();
        app.settle_host();
        assert_eq!(app.core.card_state(id), CardState::Idle);
        assert_eq!(app.core.waiting_count(), 0);
        assert!(host.state().written.is_empty());
        assert!(host.state().typed.is_empty());
        assert!(host.state().keys.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_poll_that_carries_a_codex_status_still_checks_the_schedules() {
        use crate::core::schedules::{Change, Repeat, State, wake_prompt};
        use crate::core::{AgentKind, CardState};
        use crate::ports::host::PipeStart;
        use std::os::unix::fs::MetadataExt as _;

        let host = fakes::FakeHost::default();
        let (mut app, id, _) = app_with_a_pane(&host);
        let mut workspaces = app.core.workspaces().to_vec();
        let record = &mut workspaces[0].sessions[0];
        record.kind = SessionKind::Agent(AgentKind::Codex);
        record.standing = Some(crate::core::Standing::default());
        let mut pane = running(id);
        pane.last_activity = Some(SystemTime::UNIX_EPOCH);
        app.core_mut_for_seeding()
            .seed(workspaces, vec![pane.clone()]);
        let path = app.scrollback_path(&pane.id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"\x1b]7501;state=idle:app=codex\x1b\\").unwrap();
        let meta = path.metadata().unwrap();
        host.state().pipes.insert(
            pane.id.clone(),
            PipeStart {
                pid: 1,
                device: meta.dev(),
                inode: meta.ino(),
                offset: 0,
            },
        );
        host.state()
            .snapshots
            .insert(pane.id.clone(), "› Ask anything\n  model · cwd".into());
        host.state().statuses = vec![pane.clone()];
        app.dispatch(AppAction::Schedule(
            id,
            Change::Save {
                key: None,
                message: "Brief me".into(),
                due: chrono::Local::now().naive_local() - chrono::Duration::minutes(1),
                repeat: Repeat::Once,
            },
        ));
        // Only the poll leads to the send: nothing here dispatches the
        // check itself.
        for _ in 0..3 {
            app.poll_host();
            app.settle_host();
        }
        assert_eq!(app.core.card_state(id), CardState::Idle);
        assert_eq!(
            host.state().written,
            vec![(pane.id, wake_prompt("Brief me"))]
        );
        let standing = app.core.session(id).unwrap().standing.as_ref().unwrap();
        assert_eq!(standing.schedules[0].state, State::Sent);
        std::fs::remove_file(path).unwrap();
    }

    /// A store holding one project with an autostart service, which the
    /// first host list launches.
    fn store_with_an_autostart_service() -> fakes::MemoryStore {
        let host = fakes::FakeHost::default();
        let (mut app, _, pid) = app_with_a_pane(&host);
        app.dispatch(AppAction::Control {
            op: "op-svc".into(),
            action: ControlAction::NewSession {
                project: pid,
                name: "svc".into(),
                kind: SessionKind::Service,
                cwd: "/work/p".into(),
                launch: Launch::Command {
                    command: "sleep 100".into(),
                    shell: "/bin/sh".into(),
                },
                prompt: None,
                notes: String::new(),
                env: BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        });
        let svc = app.core.workspace(pid).unwrap().sessions[1].id;
        app.dispatch(AppAction::SetAutostart(svc, true));
        fakes::MemoryStore {
            initial: crate::ports::store::Loaded {
                workspaces: app.core.workspaces().to_vec(),
                ..crate::ports::store::Loaded::default()
            },
            lock_result: None,
        }
    }

    /// An app on `host` over `store`, started, recording what it did.
    fn started(host: &fakes::FakeHost, store: fakes::MemoryStore, watch: bool) -> SwitchboardApp {
        let mut services = fakes::services();
        services.host = std::sync::Arc::new(host.clone());
        services.store = Box::new(store);
        let mut app = SwitchboardApp::with_services(services);
        app.record_actions = true;
        if watch {
            app.watch_local_network("switchboard-test-444");
        }
        app.start();
        app
    }

    /// A server already up at start is reported before anything is
    /// spawned, since a spawn would start one if there were none.
    #[test]
    fn start_reports_an_outlived_server_before_any_spawn() {
        let host = fakes::FakeHost::default();
        host.state().server_pid = Some(4242);
        let app = started(&host, store_with_an_autostart_service(), true);
        let outlived = app
            .dispatched
            .iter()
            .position(|a| *a == AppAction::HostServerOutlived(4242))
            .expect("reported");
        // The first list is the reconcile, which launches the service.
        let reconcile = app
            .dispatched
            .iter()
            .position(|a| matches!(a, AppAction::HostListed(_)))
            .expect("listed");
        assert!(outlived < reconcile, "{:?}", app.dispatched);
        assert_eq!(host.state().spawned.len(), 1, "the service was launched");
        assert_eq!(app.core.lan_outlived(), Some(4242));
    }

    #[test]
    fn start_reports_nothing_without_the_watch_a_server_or_an_answer() {
        let host = fakes::FakeHost::default();
        host.state().server_pid = Some(4242);
        let app = started(&host, store_with_an_autostart_service(), false);
        assert_eq!(host.state().server_pid_asked, 0, "the watch is off");
        assert_eq!(app.core.lan_finding(), None);

        let host = fakes::FakeHost::default();
        let app = started(&host, store_with_an_autostart_service(), true);
        assert_eq!(host.state().server_pid_asked, 1);
        assert_eq!(app.core.lan_finding(), None, "no server");

        let host = fakes::FakeHost::default();
        host.state().fail_server_pid = Some("tmux broke".into());
        let app = started(&host, store_with_an_autostart_service(), true);
        assert_eq!(app.core.lan_finding(), None, "a failed query says nothing");
    }

    /// While a server is flagged, each poll reads its pid too, and a new
    /// server ends the finding.
    #[test]
    fn a_poll_reads_the_server_only_while_one_is_flagged() {
        let host = fakes::FakeHost::default();
        let mut app = started(&host, fakes::MemoryStore::default(), true);
        app.poll_host();
        app.settle_host();
        assert_eq!(host.state().server_pid_asked, 1, "only start asked");

        host.state().server_pid = Some(10);
        app.dispatch(AppAction::HostServerOutlived(10));
        app.poll_host();
        app.settle_host();
        assert_eq!(host.state().server_pid_asked, 2);
        assert_eq!(app.core.lan_outlived(), Some(10), "the same server");

        host.state().server_pid = Some(11);
        app.poll_host();
        app.settle_host();
        assert_eq!(app.core.lan_finding(), None, "a new server");
        app.poll_host();
        app.settle_host();
        assert_eq!(host.state().server_pid_asked, 3, "no longer asked");
    }

    /// A poll on a host that takes its time costs the frame nothing, and
    /// what it read still arrives.
    #[test]
    fn polls_on_a_slow_host_leave_the_frame_at_once() {
        let host = fakes::FakeHost::default();
        let (mut app, id, _) = app_with_a_pane(&host);
        host.state().snapshots.insert(
            crate::ports::host::HostId(id.host_name()),
            "the last line".into(),
        );
        host.state().delay = Duration::from_millis(300);
        let started = std::time::Instant::now();
        app.poll_host();
        app.poll_panes();
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "{:?}",
            started.elapsed()
        );
        app.settle_host();
        assert_eq!(app.ui_state.captions[&id], "the last line");
    }

    /// A restart does not wait in the write lane: with a slow write
    /// still out, the shutdown answers and the reconcile runs first, and
    /// the panes are gone from the board.
    #[test]
    fn a_restart_is_answered_before_a_slow_write_lands() {
        let host = fakes::FakeHost::default();
        let (mut app, id, _) = app_with_a_pane(&host);
        host.state().delay = Duration::from_millis(400);
        app.dispatch(AppAction::SendInput {
            id,
            text: "slow".into(),
        });
        app.dispatch(AppAction::RestartHost);
        assert!(app.core.host_restarting());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.core.host_restarting() {
            assert!(std::time::Instant::now() < deadline, "no shutdown answer");
            app.drain_host_work();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(host.state().written.is_empty(), "the write has not landed");
        assert_eq!(host.state().shutdowns, 1);
        assert!(!app.core.is_running(id));
        app.settle_host();
    }

    /// A slow poll is not queued behind itself.
    #[test]
    fn a_list_still_out_takes_the_place_of_the_next_poll() {
        let host = fakes::FakeHost::default();
        let (mut app, _, _) = app_with_a_pane(&host);
        host.state().delay = Duration::from_millis(50);
        app.record_actions = true;
        app.poll_host();
        app.poll_host();
        app.settle_host();
        let lists = app
            .dispatched
            .iter()
            .filter(|a| matches!(a, AppAction::HostListed(_)))
            .count();
        assert_eq!(lists, 1);
    }

    /// A list asked for before a spawn does not show the new pane, and
    /// applying it would mark that pane gone. It is dropped; the next
    /// poll lists the pane.
    #[test]
    fn a_list_from_before_a_spawn_is_dropped() {
        let host = fakes::FakeHost::default();
        let (mut app, id, pid) = app_with_a_pane(&host);
        app.dispatch(AppAction::Control {
            op: "op-2".into(),
            action: ControlAction::NewSession {
                project: pid,
                name: "second".into(),
                kind: SessionKind::Shell,
                cwd: "/work/p".into(),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        });
        let second = app
            .core
            .workspace(pid)
            .unwrap()
            .sessions
            .iter()
            .map(|s| s.id)
            .find(|s| *s != id)
            .unwrap();
        app.settle_host();
        app.record_actions = true;
        host.state().delay = Duration::from_millis(50);
        host.state().statuses = vec![running(id)];
        app.poll_host();
        let spec = crate::ports::host::SpawnSpec {
            id: crate::ports::host::HostId(second.host_name()),
            cwd: PathBuf::from("/work/p"),
            command: None,
            env: Vec::new(),
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        };
        app.spawn(second, spec);
        app.settle_host();
        assert!(
            !app.dispatched
                .iter()
                .any(|a| matches!(a, AppAction::HostListed(_))),
            "{:?}",
            app.dispatched
        );
        host.state().statuses = vec![running(id), running(second)];
        app.poll_host();
        app.settle_host();
        assert!(app.core.is_running(second));
    }

    /// Every spawn, a resume as much as the first, carries the
    /// variables on the record, under the launcher's own.
    #[test]
    fn a_spawn_carries_the_records_variables_under_the_launchers_own() {
        let mut app = SwitchboardApp::with_services(fakes::services());
        let project = Project {
            id: ProjectId::new(),
            name: "p".into(),
            root: PathBuf::from("/work/p"),
            tags: Vec::new(),
            notes: String::new(),
            pinned: Vec::new(),
            env: ProjectEnv::default(),
            shown: Vec::new(),
            created: SystemTime::UNIX_EPOCH,
            last_active: SystemTime::UNIX_EPOCH,
            space: SpaceId::DEFAULT,
            op: None,
            env_sets: Vec::new(),
        };
        let pid = project.id;
        app.core_mut_for_seeding()
            .seed(vec![Workspace::new(project)], Vec::new());
        app.dispatch(AppAction::Control {
            op: "op-1".into(),
            action: ControlAction::NewSession {
                project: pid,
                name: "tester".into(),
                kind: SessionKind::Shell,
                cwd: "/work/p".into(),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: BTreeMap::from([
                    ("DISPATCH_INPUT_PERSONAS".into(), "/d/personas.md".into()),
                    ("SHARED".into(), "record".into()),
                ]),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        });
        let id = app.core.workspace(pid).unwrap().sessions[0].id;
        let (env, _) = app.spawn_env(id, vec![("SHARED".into(), "launcher".into())]);
        let at = |key: &str, value: &str| {
            env.iter()
                .position(|(k, v)| k == key && v == value)
                .unwrap_or_else(|| panic!("{key}={value} in {env:?}"))
        };
        at("DISPATCH_INPUT_PERSONAS", "/d/personas.md");
        assert!(at("SHARED", "record") < at("SHARED", "launcher"), "{env:?}");
    }

    /// Each spawn carries a fresh token whose hash is what the record
    /// keeps, and the data dir whatever the kind; a second spawn replaces
    /// both, so the first pane's token stops resolving.
    #[test]
    fn a_spawn_carries_a_fresh_token_whose_hash_is_on_the_record() {
        let host = fakes::FakeHost::default();
        let mut services = fakes::services();
        services.host = std::sync::Arc::new(host.clone());
        let mut app = SwitchboardApp::with_services(services);
        let project = Project {
            id: ProjectId::new(),
            name: "p".into(),
            root: PathBuf::from("/work/p"),
            tags: Vec::new(),
            notes: String::new(),
            pinned: Vec::new(),
            env: ProjectEnv::default(),
            env_sets: Vec::new(),
            shown: Vec::new(),
            created: SystemTime::UNIX_EPOCH,
            last_active: SystemTime::UNIX_EPOCH,
            space: SpaceId::DEFAULT,
            op: None,
        };
        let pid = project.id;
        app.core_mut_for_seeding()
            .seed(vec![Workspace::new(project)], Vec::new());
        app.dispatch(AppAction::Control {
            op: "op-1".into(),
            action: ControlAction::NewSession {
                project: pid,
                name: "shell".into(),
                kind: SessionKind::Shell,
                cwd: "/work/p".into(),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        });
        let id = app.core.workspace(pid).unwrap().sessions[0].id;
        let token_of = |spec: &SpawnSpec| {
            spec.env
                .iter()
                .find(|(k, _)| k == RECORD_TOKEN_ENV)
                .map(|(_, v)| v.clone())
                .expect("a token")
        };
        let first = host.state().spawned.last().cloned().expect("a spawn");
        let token = token_of(&first);
        assert_eq!(token.len(), 64);
        assert!(
            first
                .env
                .iter()
                .any(|(k, v)| k == "SWITCHBOARD_DATA_DIR" && !v.is_empty()),
            "{:?}",
            first.env
        );
        let hash = app.core.session(id).unwrap().token_hash.clone();
        assert_eq!(hash, Some(token_hash(&token)));
        let action = app.spawn(id, first.clone());
        assert!(matches!(action, AppAction::Spawned { result: Ok(()), .. }));
        let second = token_of(host.state().spawned.last().unwrap());
        assert_ne!(second, token);
        let hash = app.core.session(id).unwrap().token_hash.clone();
        assert_eq!(hash, Some(token_hash(&second)));
    }

    /// Every agent session gets the helpers on its `PATH`, a restart as
    /// much as the first launch; the user's own sessions never do.
    #[test]
    fn only_agent_sessions_get_the_helper_directory() {
        let host = fakes::FakeHost::default();
        let mut services = fakes::services();
        services.host = std::sync::Arc::new(host.clone());
        let mut app = SwitchboardApp::with_services(services);
        let project = Project {
            id: ProjectId::new(),
            name: "p".into(),
            root: PathBuf::from("/work/p"),
            tags: Vec::new(),
            notes: String::new(),
            pinned: Vec::new(),
            env: ProjectEnv::default(),
            env_sets: Vec::new(),
            shown: Vec::new(),
            created: SystemTime::UNIX_EPOCH,
            last_active: SystemTime::UNIX_EPOCH,
            space: SpaceId::DEFAULT,
            op: None,
        };
        let pid = project.id;
        app.core_mut_for_seeding()
            .seed(vec![Workspace::new(project)], Vec::new());
        let dir = PathBuf::from("/data/bin/0123456789abcdef");
        app.helper_dir = Some(dir.clone());
        let command = || Launch::Command {
            command: "make".into(),
            shell: "/bin/sh".into(),
        };
        for (n, (kind, launch, role, prefix)) in [
            (
                SessionKind::Agent(AgentKind::ClaudeCode),
                Launch::Argv(Vec::new()),
                None,
                true,
            ),
            // A supervisor.
            (
                SessionKind::Agent(AgentKind::ClaudeCode),
                Launch::Argv(Vec::new()),
                Some(DispatchRole::Attended),
                true,
            ),
            (
                SessionKind::Agent(AgentKind::Codex),
                Launch::Argv(Vec::new()),
                None,
                true,
            ),
            (SessionKind::Shell, Launch::Shell, None, false),
            (SessionKind::Command, command(), None, false),
            (SessionKind::Service, command(), None, false),
        ]
        .into_iter()
        .enumerate()
        {
            app.dispatch(AppAction::Control {
                op: format!("op-{n}"),
                action: ControlAction::NewSession {
                    project: pid,
                    name: format!("s{n}"),
                    kind,
                    cwd: "/work/p".into(),
                    launch,
                    prompt: None,
                    notes: String::new(),
                    env: BTreeMap::new(),
                    env_sets: Vec::new(),
                    replaces: None,
                    dispatch_role: role,
                    proof: None,
                },
            });
            let spawned = host.state().spawned.clone();
            assert_eq!(spawned.len(), n + 1, "{kind:?} did not spawn");
            let want = prefix.then(|| dir.clone());
            assert_eq!(spawned[n].path_prefix, want, "{kind:?}");
        }
        // Without the directory an agent spawns as it always did.
        app.helper_dir = None;
        let id = app.core.workspace(pid).unwrap().sessions[0].id;
        let spec = host.state().spawned[0].clone();
        app.spawn(id, spec);
        assert_eq!(host.state().spawned.last().unwrap().path_prefix, None);
    }

    /// The token and every secret name are hidden from the host at a
    /// spawn, an ordinary variable is not; the startup cleanup removes
    /// the same and keeps the record's own and the ordinary ones.
    #[test]
    fn the_token_and_secrets_are_hidden_from_the_host() {
        let host = fakes::FakeHost::default();
        let mut services = fakes::services();
        services.host = std::sync::Arc::new(host.clone());
        let mut app = SwitchboardApp::with_services(services);
        let project = Project {
            id: ProjectId::new(),
            name: "p".into(),
            root: PathBuf::from("/work/p"),
            tags: Vec::new(),
            notes: String::new(),
            pinned: Vec::new(),
            env: ProjectEnv {
                vars: vec![
                    crate::core::EnvVar {
                        name: "API_KEY".into(),
                        value: String::new(),
                        secret: true,
                    },
                    crate::core::EnvVar {
                        name: "PLAIN".into(),
                        value: "p".into(),
                        secret: false,
                    },
                ],
                ..ProjectEnv::default()
            },
            env_sets: Vec::new(),
            shown: Vec::new(),
            created: SystemTime::UNIX_EPOCH,
            last_active: SystemTime::UNIX_EPOCH,
            space: SpaceId::DEFAULT,
            op: None,
        };
        let pid = project.id;
        app.core_mut_for_seeding()
            .seed(vec![Workspace::new(project)], Vec::new());
        app.dispatch(AppAction::Control {
            op: "op-1".into(),
            action: ControlAction::NewSession {
                project: pid,
                name: "shell".into(),
                kind: SessionKind::Shell,
                cwd: "/work/p".into(),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: BTreeMap::from([
                    ("FROM_LAUNCHER".into(), "l".into()),
                    ("API_KEY".into(), "set-by-the-record".into()),
                ]),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        });
        let id = app.core.workspace(pid).unwrap().sessions[0].id;
        let spec = host.state().spawned.last().cloned().expect("a spawn");
        assert_eq!(spec.hidden, [RECORD_TOKEN_ENV, "API_KEY"]);
        assert!(spec.env.iter().any(|(k, _)| k == "PLAIN"), "{:?}", spec.env);

        assert_eq!(
            app.run_effect(crate::core::Effect::HideHostEnv { ids: vec![id] }),
            None
        );
        let calls = host.state().hide_env_calls.clone();
        assert_eq!(calls.len(), 1);
        let (host_id, hidden, keep) = &calls[0];
        assert_eq!(host_id.0, id.host_name());
        assert_eq!(hidden, &[RECORD_TOKEN_ENV, "API_KEY"]);
        assert_eq!(
            keep,
            &[
                "SWITCHBOARD_DATA_DIR",
                crate::core::RECORD_ID_ENV,
                "PLAIN",
                "FROM_LAUNCHER"
            ]
        );
    }

    #[test]
    fn a_value_inside_another_is_replaced_whole_in_both() {
        let secrets = vec![
            ("SHORT".to_owned(), "abc123".to_owned()),
            ("LONG".to_owned(), "xx-abc123-yy".to_owned()),
        ];
        let text = "token xx-abc123-yy and abc123 and abc";
        assert_eq!(redact(text, &secrets), "token <LONG> and <SHORT> and abc");
        assert_eq!(redact("nothing here", &secrets), "nothing here");
    }

    #[test]
    fn a_value_wrapped_across_lines_is_replaced() {
        let secrets = vec![("API_TOKEN".to_owned(), "tok-0123456789".to_owned())];
        let text = "$ echo $API_TOKEN\nAPI_TOKEN=tok-012\n3456789\r\nnext tok-0123456789";
        assert_eq!(
            redact(text, &secrets),
            "$ echo $API_TOKEN\nAPI_TOKEN=<API_TOKEN>\r\nnext <API_TOKEN>"
        );
        let secrets = vec![("PASS".to_owned(), "correct horse battery staple".to_owned())];
        let text = "PASS=correct horse\nbattery staple and correct horse \nbattery staple";
        assert_eq!(redact(text, &secrets), "PASS=<PASS> and <PASS>");
        let secrets = vec![("PASS".to_owned(), "pass  word".to_owned())];
        let text = "a pass\nword b pass\n word c pass\n  word d pass\n   word";
        assert_eq!(
            redact(text, &secrets),
            "a <PASS> b <PASS> c <PASS> d pass\n   word"
        );
    }
}
