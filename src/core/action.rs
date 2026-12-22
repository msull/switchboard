//! The state machine. `AppCore` holds the workspaces and derived state;
//! `dispatch` applies one action at an explicit time and returns effects.
//!
//! Contract for the implementation:
//! - Startup is a reconcile: `StoreLoaded` then `HostListed` produce card
//!   states, never launches, except `Effect::Spawn` for trusted
//!   `autostart` services.
//! - "Return" is idempotent: `ReturnToSession` emits `Attach` when the host
//!   status is `Running`, `PrepareResume` (then `Spawn`, then `Attach`)
//!   when it is `Missing`, and nothing when a resume is already in flight.
//! - Events older than `record.last_event_at` are ignored.
//! - `Liveness` from the host overrides event-derived activity.
//! - Every change to a workspace emits `Effect::Save` for it.
//!
//! This file holds the contract types, the dispatcher, and the read model.
//! The transitions live beside it: `reconcile` (store and host results),
//! `sessions` (launch, return, resume), and `events` (hook events).

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::control::{ControlAction, ControlOutcome};
use crate::core::env::SecretScope;
use crate::core::grid;
use crate::core::model::{
    Activity, AgentKind, CardState, Dismissal, DispatchRole, EnvVar, FileRoot, GridRect,
    HandoffMode, KindGroup, Launch, MonitorZoom, PinTarget, PinnedItem, Popout, Project,
    ProjectEnv, ProjectId, RecordId, ResumeHandle, SavedView, SessionKind, SessionRecord, SetId,
    SetRule, Settings, SideTab, Space, SpaceId, ThemeMode, TicketsSource, VOICE_KEY_ACCOUNT, Views,
    VoiceSettings, WindowFrame, WorkflowDefinition, WorkflowId, WorkingSet, Workspace,
};
use crate::core::remote::RemoteKeyProblem;
use crate::ports::agent::AgentLaunch;
use crate::ports::controller::{ControllerEvent, Direction};
use crate::ports::events::SessionEvent;
use crate::ports::evidence::{EvidenceRequest, FileBody};
use crate::ports::host::{HostId, HostStatus, Liveness, SpawnSpec};
use crate::ports::paired_hosts::{FoundHost, HostReport, HostWatch, PairRequest, PairedHost};
use crate::ports::project_config::ProjectConfig;
use crate::ports::remote::{Identity, PairedDevice, Scope};
use crate::ports::round_files::Probed;
use crate::ports::standing::PreparedStanding;
use crate::ports::store::{Loaded, StoreError};

/// The current time as the core sees it.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    pub mono: Duration,
    pub wall: SystemTime,
}

impl Clock {
    #[must_use]
    pub fn at(mono_ms: u64) -> Self {
        Self {
            mono: Duration::from_millis(mono_ms),
            wall: UNIX_EPOCH + Duration::from_secs(1_700_000_000 + mono_ms / 1000),
        }
    }
}

/// Down arrow then Enter: the trust question's "Yes" is the second
/// choice of its menu.
pub(crate) const TRUST_YES_KEYS: &[u8] = b"\x1b[B\r";

/// The Escape key, which interrupts an agent's turn.
pub(super) const ESCAPE: &[u8] = &[0x1b];

/// A live Codex terminal indication. Display only, never a hook or a
/// persisted part of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexStatus {
    Working,
    Permission,
    Question,
    Authentication,
    Idle,
}

impl CodexStatus {
    pub(super) fn reason(self) -> Option<&'static str> {
        match self {
            Self::Permission => Some("Codex needs approval"),
            Self::Question => Some("Codex has a question"),
            Self::Authentication => Some("Codex needs sign-in"),
            Self::Working | Self::Idle => None,
        }
    }

    pub(super) fn card(self) -> CardState {
        match self {
            Self::Working => CardState::Working,
            Self::Idle => CardState::Idle,
            Self::Permission | Self::Question | Self::Authentication => CardState::WaitingOnYou,
        }
    }
}

/// Which screen is showing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    /// Every session across every project.
    Switchboard,
    Board(ProjectId),
    Session(RecordId),
    /// A file of the project, previewed read-only.
    Document(ProjectId, PathBuf),
    /// One of the user's grids of cards from any project.
    WorkingSet(SetId),
    /// A workflow run: its rounds, plan versions, and controls.
    Workflow(WorkflowId),
    /// Dispatch: every ticket, what waits on the user, the console.
    Dispatch,
    /// One Dispatch ticket by its id: stages, attempts, decisions.
    Ticket(String),
}

impl View {
    /// What to remember of this screen across a restart.
    #[must_use]
    pub fn saved(&self) -> SavedView {
        match self {
            // Tickets are Dispatch's; the next launch asks it again.
            View::Switchboard | View::Dispatch | View::Ticket(_) => SavedView::Switchboard,
            View::Board(id) | View::Document(id, _) => SavedView::Board(*id),
            View::Session(id) => SavedView::Session(*id),
            View::WorkingSet(id) => SavedView::Set(*id),
            View::Workflow(id) => SavedView::Workflow(*id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub is_error: bool,
    pub expires_at: Option<Duration>,
    /// The space the notice is about, when it names something in one:
    /// shown as it is in that space, and as a neutral line elsewhere so
    /// no name crosses the space boundary.
    pub space: Option<SpaceId>,
    /// The removed session this notice can put back (`UndoRemove`).
    pub undo: Option<RecordId>,
}

impl Notice {
    /// What a notice says outside its own space.
    pub const ELSEWHERE: &'static str = "Something in another workspace needs you";
}

/// Which of the owner's boxes sent a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Composer {
    /// The conversation view's message box or a card's quick-send line,
    /// whose draft is `UiState.input_drafts[id]`.
    Line,
    /// The session's Prompt Box editor, which empties itself when it
    /// sends.
    Editor,
}

/// Inputs from UI, workers, and the host poll.
#[derive(Debug, Clone, PartialEq)]
// The largest variant carries the loaded store, dispatched once at
// startup; boxing it would change the contract for no gain.
#[allow(clippy::large_enum_variant)]
pub enum AppAction {
    // --- startup / persistence
    StoreLoaded(Result<Loaded, StoreError>),
    SaveFinished(ProjectId, Result<(), StoreError>),
    /// The host is unusable (tmux missing); `None` clears.
    HostUnavailable(Option<String>),
    // --- navigation
    ShowSwitchboard,
    ShowBoard(ProjectId),
    ShowSession(RecordId),
    Back,
    DismissNotice,
    // --- projects
    AddProject {
        name: String,
        root: PathBuf,
    },
    /// `AddProject` into a named space, which must be a real one: what
    /// the add dialog sends while the global space is active.
    AddProjectTo {
        name: String,
        root: PathBuf,
        space: SpaceId,
    },
    RemoveProject(ProjectId),
    RenameProject(ProjectId, String),
    /// Move a session record into another project's workspace. The
    /// record, its pane and its place on any working set are unchanged;
    /// only which board lists it.
    MoveSession(RecordId, ProjectId),
    PinDocument(ProjectId, PathBuf),
    UnpinDocument(ProjectId, PathBuf),
    /// Preview a file (absolute path) of the project.
    ShowDocument(ProjectId, PathBuf),
    /// Open a file an agent named in its conversation in the full
    /// document view, at `line` when one was given. The path is
    /// absolute and was found on disk by the UI.
    ShowFileRef {
        record: RecordId,
        path: PathBuf,
        line: Option<u32>,
    },
    /// A file path link clicked on a card of working set `set`; `from`
    /// is the card the text was on (a session's or a standing agent's
    /// items). With an active document card on the set the file loads
    /// into it; without one it opens in the document view as the
    /// session view's link does. The path is absolute and was found on
    /// disk by the UI; a dotenv file is refused.
    OpenFileLink {
        set: SetId,
        from: PinTarget,
        path: PathBuf,
        line: Option<u32>,
    },
    ShowWorkingSet(SetId),
    /// Put a session or file on a working set, in the first free spot
    /// of a grid `columns` wide (what the window fits right now).
    AddToWorkingSet {
        set: SetId,
        target: PinTarget,
        columns: u32,
    },
    RemoveFromWorkingSet {
        set: SetId,
        target: PinTarget,
    },
    /// Move or resize a working-set card. A place that overlaps another
    /// card is refused and the card stays where it was.
    PlacePin {
        set: SetId,
        target: PinTarget,
        rect: GridRect,
    },
    /// A new working set, shown at once: empty, or a copy of `clone_of`
    /// (named after it), and holding `with` if given.
    NewWorkingSet {
        name: Option<String>,
        clone_of: Option<SetId>,
        with: Option<PinTarget>,
        columns: u32,
    },
    RenameWorkingSet {
        set: SetId,
        name: String,
    },
    /// Drop a working set; its cards were only references.
    DeleteWorkingSet(SetId),
    /// A new set in the active space whose cards `rule` chooses, shown
    /// at once. Named "Recent sessions" when `name` is `None`.
    NewRuleSet {
        name: Option<String>,
        rule: SetRule,
    },
    /// Change how far back a rule set looks, clamped to
    /// [`RULE_HOURS`]. A hand set changes nothing.
    SetRuleHours {
        set: SetId,
        hours: u32,
    },
    /// Show only the members of a rule set whose pane is running. A
    /// hand set changes nothing.
    SetRuleRunningOnly {
        set: SetId,
        on: bool,
    },
    /// The size of a rule set's cards in percent, clamped to
    /// [`RULE_SCALE`] and snapped to steps of 10. A hand set changes
    /// nothing.
    SetRuleCardScale {
        set: SetId,
        scale: u32,
    },
    /// List the sessions Dispatch marked unattended, and its runner, in
    /// a rule set, or hide them again. A hand set changes nothing.
    SetRuleShowUnattended {
        set: SetId,
        show: bool,
    },
    /// Show one group of session kinds in a rule set, or leave it out.
    /// A hand set changes nothing.
    SetRuleKindShown {
        set: SetId,
        kind: KindGroup,
        show: bool,
    },
    /// Take a session off a rule set until it is active again.
    DismissFromSet {
        set: SetId,
        record: RecordId,
    },
    /// Stop a session's pane and take it off a rule set, so the end the
    /// kill sends does not bring it back.
    KillAndDismiss {
        set: SetId,
        record: RecordId,
    },
    OpenDocument(PathBuf),
    OpenInEditor(PathBuf),
    RevealDocument(PathBuf),
    SetEditor(String),
    SetGlobalEnv(Vec<EnvVar>),
    SetProjectEnv(ProjectId, ProjectEnv),
    /// Put a secret value in the store; the value never reaches a record.
    StoreSecret {
        scope: SecretScope,
        name: String,
        value: String,
    },
    DeleteSecret {
        scope: SecretScope,
        name: String,
    },
    /// Open or close the window in which `switchboard-env`'s setup
    /// commands (`env.set.upsert`, `env.secret.store`, `env.grant`) are
    /// accepted. It lasts `ENV_SETUP_WINDOW` and is never saved.
    SetEnvSetup {
        open: bool,
    },
    /// The owner confirmed a restart of the tmux server: every session
    /// ends, the server is shut down off the frame, and the reconcile
    /// runs on `HostShutDown`. No agent is resumed.
    RestartHost,
    /// `Effect::ShutDownHost` finished: the old server has exited, or
    /// the reason it may not have.
    HostShutDown {
        result: Result<(), String>,
    },
    /// Open or close the window in which the control port's
    /// `host.restart` is accepted. It lasts `HOST_RESTART_WINDOW`, is
    /// used up by one restart, and is never saved.
    SetHostRestartUnlock {
        open: bool,
    },
    /// The app put a fresh launch token in the record's next spawn;
    /// `hash` is its SHA-256 in hex, what `env.resolve` checks.
    RecordTokenIssued {
        id: RecordId,
        hash: String,
    },
    // --- the remote port
    /// The host's identity and paired devices, loaded at start.
    /// `rotated` says the key had to be remade, so every pairing made
    /// before is gone and the owner is told.
    IdentityLoaded {
        identity: Identity,
        devices: Vec<PairedDevice>,
        rotated: bool,
    },
    /// The host's key is there but cannot be used, or could not be
    /// read: the identity and the pairings are kept as they are and the
    /// port does not listen. Dispatched after `IdentityLoaded`, which
    /// clears it.
    RemoteKeyUnusable(RemoteKeyProblem),
    /// Make a new key and certificate, which ends every pairing. The
    /// owner's click in the Remote devices dialog and nothing else, and
    /// only while the key is unusable.
    RemakeRemoteIdentity,
    SetServerName(String),
    /// Where the remote port binds; a change rebinds it.
    SetRemoteListen {
        lan: bool,
        port: u16,
    },
    /// Open the pairing window with the code the QR carries. It lasts
    /// `PAIRING_WINDOW`, is never saved, and grants `scope`.
    OpenPairing {
        code: String,
        scope: Scope,
        /// The device paired in this window is an orchestrating agent:
        /// it may message supervisors, and its decisions are marked as
        /// an agent's and held to the supervisor's table. The owner's
        /// choice, never the device's.
        agent: bool,
    },
    ClosePairing,
    /// A `/pair` whose code or key did not match, from no known
    /// source: it counts in the window's total and never closes it.
    /// The listener always knows the peer, so only a request built by
    /// hand reaches this.
    PairingFailed,
    /// A `/pair` from this address whose code or key did not match;
    /// the `PAIRING_ATTEMPTS`th locks the address out for the rest of
    /// the window, which stays open for everyone else.
    PairingFailedFrom(std::net::IpAddr),
    /// A `/pair` that matched: the device is kept and the code is spent.
    Paired(PairedDevice),
    /// An authenticated request from the device, for its last-seen time.
    DeviceSeen(uuid::Uuid),
    RevokeDevice(uuid::Uuid),
    SetDeviceScope {
        device: uuid::Uuid,
        scope: Scope,
    },
    // --- sessions
    NewSession {
        project: ProjectId,
        name: String,
        kind: SessionKind,
        cwd: PathBuf,
        launch: Launch,
        /// Glob patterns of the files a command produces (see
        /// `SessionRecord::outputs`).
        outputs: Vec<String>,
    },
    RenameSession(RecordId, String),
    /// Replace a command's declared output patterns.
    SetOutputs(RecordId, Vec<String>),
    /// The files a finished run produced (from `Effect::FindArtifacts`).
    ArtifactsFound {
        id: RecordId,
        n: u32,
        paths: Vec<PathBuf>,
    },
    SetSessionNotes(RecordId, String),
    /// The owner clears a session's own question without answering it;
    /// the session is not told.
    DismissAsk(RecordId),
    /// The owner answers the session's standing ask, taken at `at`: a
    /// confirm's `yes` or `no`, one of a choice's options, or a line of
    /// text. Sent into the pane as its next prompt once it is between
    /// turns; refused when the ask has changed since.
    AnswerAsk {
        id: RecordId,
        at: SystemTime,
        answer: String,
    },
    SetAutostart(RecordId, bool),
    MoveCard {
        id: RecordId,
        order: u32,
        group: Option<String>,
    },
    ReturnToSession(RecordId),
    SetTheme(ThemeMode),
    /// Exclusive mode shows only the active project (screen sharing).
    SetExclusive(bool),
    /// Show or hide the file side next to sessions.
    SetFilesOpen(bool),
    /// Whether an agent's terminal window opens as it starts or resumes.
    SetOpenTerminalOnLaunch(bool),
    /// Whether the update check runs on its own at launch and once a day.
    SetCheckForUpdates(bool),
    /// Whether agent sessions get the Prompt Box editor as their message box.
    SetPromptBox(bool),
    /// The embedded Prompt Box's trigger word, model, and captions.
    SetVoiceSettings(VoiceSettings),
    /// The `OpenAI` key for the embedded Prompt Box, into the Keychain
    /// under `VOICE_KEY_ACCOUNT`; blank deletes it.
    StoreVoiceKey(String),
    /// Which tab the side panel shows.
    SetSideTab(SideTab),
    /// The side panel on the left of the content (true) or the right.
    SetSideLeft(bool),
    /// Give the session a window of its own; the main window goes back
    /// to what it showed before if the session was its page.
    PopOut(RecordId),
    /// The session's window closed; its page is the main window's again.
    ClosePopout(RecordId),
    /// The session's window was moved or resized.
    PopoutMoved(RecordId, WindowFrame),
    /// The project's file side starts at this directory (relative to
    /// the root); `None` puts the project root back.
    SetFileRoot(ProjectId, Option<PathBuf>),
    /// Windows on the named display draw at this zoom, in percent.
    SetMonitorZoom(String, u32),
    /// The main window has held still at this frame.
    MainWindowMoved(WindowFrame),
    /// Put back a session removed within the undo window.
    UndoRemove(RecordId),
    /// The hand controller said something.
    Controller(ControllerEvent),
    /// The card the controller's stick starts from on this set; a click
    /// on a card sets it too.
    ActivateCard {
        set: SetId,
        target: PinTarget,
    },
    /// Move the selection one card that way on the working set shown
    /// (the keyboard's h, j, k, l).
    StepCard(Direction),
    /// How many grid units the working-set view fits across, so steps
    /// on a rule set follow the grid as drawn. A measurement, never
    /// saved.
    ViewColumns(u32),
    /// How wide, in points, the carousel under the strip is drawn, so a
    /// file link skips a pane too narrow to show. A measurement, never
    /// saved.
    CarouselWidth(f32),
    /// Draw the set as a grid or as a carousel.
    SetSetLayout {
        set: SetId,
        layout: crate::core::model::SetLayout,
    },
    /// Open or close a side pane of the carousel's shown card.
    TogglePane {
        set: SetId,
        slot: crate::core::model::PaneSlot,
    },
    /// What `card`'s pane `slot` shows; `Some` opens it, `None` empties
    /// it for the chooser. A session already drawn (the card's own, or
    /// the other open pane's) is refused.
    SetPaneContent {
        set: SetId,
        card: PinTarget,
        slot: crate::core::model::PaneSlot,
        content: Option<crate::core::model::PaneContent>,
    },
    /// A carousel bar let go: the pane's width in thousandths of the
    /// view's, kept in `carousel::BAR_PERMILLE`.
    SetCarouselBar {
        set: SetId,
        slot: crate::core::model::PaneSlot,
        permille: u32,
    },
    /// Show the next card, in strip order after the shown one and
    /// wrapping, that waits on the user.
    NextWaitingCard,
    /// Open or close a side pane of `record`'s own session view.
    ToggleSessionPane {
        record: RecordId,
        slot: crate::core::model::PaneSlot,
    },
    /// What pane `slot` of `record`'s session view shows; `Some` opens
    /// it, `None` empties it for the chooser. What is already drawn (the
    /// session itself, or the other open pane's) is refused.
    SetSessionPaneContent {
        record: RecordId,
        slot: crate::core::model::PaneSlot,
        content: Option<crate::core::model::PaneContent>,
    },
    /// A session view's bar let go: the pane's width in thousandths of
    /// the view's, one pair for every session view.
    SetSessionBar {
        slot: crate::core::model::PaneSlot,
        permille: u32,
    },
    /// How wide, in points, the session on screen draws its panes and
    /// itself, so a file link skips a pane too narrow to show. A
    /// measurement, never saved.
    SessionPanesWidth(f32),
    /// The same measurement from `record`'s own window, which is on
    /// screen whatever the main window shows. Dropped once the session
    /// has no window.
    PopoutPanesWidth {
        record: RecordId,
        width: f32,
    },
    /// A file path link clicked in the session view of `holder`; `from`
    /// is the session the text was in (the holder, or one shown in its
    /// pane). It goes into a side pane of the view at `line` when one
    /// can take it, else it opens in the document view as `ShowFileRef`
    /// does. A dotenv file is refused.
    OpenSessionFileLink {
        holder: RecordId,
        from: RecordId,
        path: PathBuf,
        line: Option<u32>,
    },
    /// Read the diff of `path` (absolute), a file the session `record`
    /// edited, against the base of the checkout at `dir` as of `since`
    /// (the conversation's start), unless a read is on its way.
    ReadEditedDiff {
        record: RecordId,
        dir: PathBuf,
        since: Option<SystemTime>,
        path: PathBuf,
    },
    /// An edited file's diff as read on the app's thread.
    EditedDiffRead {
        record: RecordId,
        path: PathBuf,
        result: Result<crate::ports::changes::FileDiff, String>,
    },
    /// Work in this space: the rail shows it, and the screen goes to
    /// its switchboard unless what was showing is in it.
    ShowSpace(SpaceId),
    /// A new space with this name, shown at once.
    NewSpace(String),
    RenameSpace(SpaceId, String),
    /// Drop an empty space; the last one, or one with anything in it,
    /// stays.
    DeleteSpace(SpaceId),
    MoveProjectToSpace(ProjectId, SpaceId),
    MoveSetToSpace(SetId, SpaceId),
    /// Replace `<root>/.switchboard/project.json` with `text`: the config
    /// editor's Save, the one write into a project directory.
    SaveProjectConfig {
        project: ProjectId,
        text: String,
    },
    /// The write for `SaveProjectConfig` finished; on success the file
    /// is read again.
    ProjectConfigWritten {
        project: ProjectId,
        result: Result<(), String>,
    },
    /// The project's `.switchboard/project.json` was read (or is absent,
    /// or unusable). Entries become records that cannot run until
    /// approved.
    ProjectConfigRead {
        project: ProjectId,
        result: Result<Option<ProjectConfig>, String>,
    },
    /// The user approved the record's current definition.
    ApproveDefinition(RecordId),
    RevokeApproval(RecordId),
    /// Type `text` into the session's terminal and press Enter, as if the
    /// user had typed it there.
    SendInput {
        id: RecordId,
        text: String,
    },
    /// The owner sent a message from one of the boxes. It is typed into
    /// the pane like `SendInput`, and the app settles the box's draft by
    /// the outcome of the write. Every other writer (control port,
    /// pipelines, console, scripts) keeps `SendInput`, so no other write
    /// touches a draft.
    SendMessage {
        id: RecordId,
        text: String,
        from: Composer,
    },
    /// The owner pressed a key in the session's embedded terminal: a
    /// draft may be in its input box, so `session.prompt` holds off for
    /// `TYPED_HOLD`. Transient; nothing is saved.
    InputTyped {
        id: RecordId,
    },
    /// Send Escape to the session's terminal, which stops an agent's
    /// current turn without leaving the conversation view.
    Interrupt(RecordId),
    KillSession(RecordId),
    /// Stop a shell, command, or service if it runs, then start it again;
    /// for a standing agent, a fresh session in its directory.
    RestartSession(RecordId),
    RemoveSession(RecordId),
    /// Fork an agent session at one of the user's prompts: a new record
    /// whose conversation is everything before turn `before`, with
    /// `prompt` (that turn's text) primed as its draft. Never launches.
    CloneSession {
        id: RecordId,
        before: usize,
        prompt: String,
    },
    /// Cut an agent session's conversation back to before turn `before`,
    /// in place: the record resumes through a copy up to there, with
    /// `prompt` primed, and keeps what it resumed through before so
    /// `UndoDiscard` can put it back. A running agent is stopped. Never
    /// launches.
    DiscardTo {
        id: RecordId,
        before: usize,
        prompt: String,
    },
    /// Put back what the last `DiscardTo` replaced. Offered until the
    /// next message goes into the session.
    UndoDiscard(RecordId),
    // --- workflows
    /// Begin a plan review: a fresh reviewer is launched with the first
    /// prompt, and `source` is cloned whole as the planner. `plan` is
    /// absolute.
    StartWorkflow {
        source: RecordId,
        plan: PathBuf,
        definition: String,
    },
    ShowWorkflow(WorkflowId),
    /// Stop waiting; nothing is launched until `ContinueWorkflow`.
    PauseWorkflow(WorkflowId),
    /// From `Paused`: wait again, relaunching the agent if its pane is
    /// gone. From `AtCap` or `Converged`: one more reviewer round.
    ContinueWorkflow(WorkflowId),
    RaiseWorkflowCap {
        run: WorkflowId,
        cap: u32,
    },
    /// The user has reviewed the plan.
    FinalizeWorkflow(WorkflowId),
    /// Delete the round files the run named (the user confirmed).
    CleanUpWorkflow(WorkflowId),
    /// Send the finished plan back to the source session.
    HandOffWorkflow {
        run: WorkflowId,
        mode: HandoffMode,
    },
    /// The user's own feedback as one more round for the planner.
    UserFeedback {
        run: WorkflowId,
        text: String,
    },
    /// The owner's objection to a converged or capped review, from the
    /// control port: round `round` (the next one) carries `text` to the
    /// planner, and the reviewer re-reads after it answers.
    ObjectWorkflow {
        run: WorkflowId,
        round: u32,
        text: String,
    },
    /// Forget the run; its sessions stay.
    RemoveWorkflow(WorkflowId),
    SetWorkflowRoundCap(u32),
    SetWorkflowDefinitions(Vec<WorkflowDefinition>),
    /// The planner clone's transcript was made (or not).
    WorkflowCloned {
        run: WorkflowId,
        result: Result<ResumeHandle, String>,
    },
    /// One probe of the file a run waits on.
    RoundFileProbed {
        run: WorkflowId,
        path: PathBuf,
        found: Option<Probed>,
    },
    RoundSnapshotted {
        run: WorkflowId,
        n: u32,
        result: Result<(), String>,
    },
    RoundFilesRemoved {
        run: WorkflowId,
        result: Result<(), String>,
    },
    // --- results from effects / workers
    /// An effect with no result of its own failed; the user is told.
    Failed(String),
    LaunchPrepared {
        id: RecordId,
        result: Result<AgentLaunch, String>,
    },
    Spawned {
        id: RecordId,
        result: Result<(), String>,
    },
    Attached {
        id: RecordId,
        result: Result<(), String>,
    },
    TranscriptChecked {
        id: RecordId,
        exists: bool,
    },
    /// The provider-side copy for `CloneSession` was made (or not).
    TranscriptCloned {
        source: RecordId,
        prompt: String,
        result: Result<ResumeHandle, String>,
    },
    /// The copy for a record made ahead of it (the control port's
    /// `session.clone`) exists (or not); the record launches from it.
    TranscriptClonedInto {
        target: RecordId,
        prompt: String,
        result: Result<ResumeHandle, String>,
    },
    /// The provider-side copy for `DiscardTo` was made (or not).
    TranscriptDiscarded {
        id: RecordId,
        before: usize,
        prompt: String,
        result: Result<ResumeHandle, String>,
    },
    Discovered {
        id: RecordId,
        result: Result<Option<ResumeHandle>, String>,
    },
    /// Result of one `ProcessHost::list` poll.
    HostListed(Vec<HostStatus>),
    /// Same poll, with live Codex indications for the listed panes.
    HostObserved {
        statuses: Vec<HostStatus>,
        codex: HashMap<RecordId, CodexStatus>,
    },
    Events(Vec<SessionEvent>),
    /// The shell read a Claude Code pane that has reported no hook yet:
    /// `seen` says whether it shows Claude's own folder trust prompt.
    PromptSeen {
        id: RecordId,
        seen: bool,
    },
    /// The shell read a Claude Code pane for its auto mode setup dialog
    /// (`core::shows_auto_mode_dialog`): `seen` says whether it shows.
    PaneDialogSeen {
        id: RecordId,
        seen: bool,
    },
    /// A write of `text` into the record's pane was refused because the
    /// pane showed the auto mode setup dialog when it was read just
    /// before; nothing was typed. `queued` says the write was a queued
    /// delivery (`Effect::SendAnswer` or `Effect::SendTyped`).
    SendBlocked {
        id: RecordId,
        text: String,
        queued: bool,
    },
    /// Answer Claude's folder trust question in the pane with yes.
    TrustFolder(RecordId),
    /// A standing agent: an agent of `agent` kind whose identity is the
    /// directory `<data dir>/standing/<name>/`, launched there with
    /// `launch_flags` as extra flags. `instructions` is the owner's text
    /// for its instructions file; `None` keeps a file already there.
    /// `remote_control` asks for Remote Control at each launch (Claude
    /// Code only).
    NewStanding {
        name: String,
        agent: AgentKind,
        instructions: Option<String>,
        launch_flags: Vec<String>,
        remote_control: bool,
    },
    /// The directory for `NewStanding` is ready (or could not be made).
    StandingPrepared {
        name: String,
        agent: AgentKind,
        launch_flags: Vec<String>,
        remote_control: bool,
        result: Result<PreparedStanding, String>,
    },
    /// Whether a standing Claude Code agent asks for Remote Control; it
    /// takes effect at the next launch.
    SetStandingRemoteControl {
        id: RecordId,
        on: bool,
    },
    /// A poll of a standing agent's directory: its instructions file's
    /// hash and `handoff.md`'s modified time.
    StandingSeen {
        id: RecordId,
        hash: Option<String>,
        handoff_at: Option<SystemTime>,
    },
    /// Replace the owner's part of a standing agent's instructions.
    SaveStandingInstructions {
        id: RecordId,
        text: String,
    },
    /// The write for `SaveStandingInstructions` finished; `Ok` is the
    /// file's new hash.
    StandingInstructionsWritten {
        id: RecordId,
        result: Result<String, String>,
    },
    /// Kill a standing agent and remove its record; its directory stays.
    RemoveStanding(RecordId),
    /// The base text of a standing agent's instructions file was brought
    /// up to date before a Restart: `Ok(Some(hash))` is the file's hash,
    /// `Ok(None)` a file that was left alone.
    StandingBaseRefreshed {
        id: RecordId,
        result: Result<Option<String>, String>,
    },
    /// A standing agent's items file was read: `Ok(None)` is no file yet,
    /// an empty store. `agent` is the lower-case name.
    ItemsLoaded {
        agent: String,
        result: Result<Option<crate::core::items::ItemStore>, String>,
    },
    /// `Effect::TakeBackOwed` ran. `claimed` when the hook helper already
    /// had the offer, or when that could not be told.
    OwedTakenBack {
        id: RecordId,
        claimed: bool,
    },
    /// The pane `Effect::SendDue` aimed `text` at showed no composer, so
    /// nothing was typed.
    OwedRefused {
        id: RecordId,
        text: String,
    },
    /// The write of `store` for `agent` finished; on `Ok` it becomes the
    /// store in memory and `then` runs, on `Err` memory stays as it was.
    ItemsSaved {
        agent: String,
        store: crate::core::items::ItemStore,
        result: Result<(), String>,
        then: crate::core::items::ItemsThen,
    },
    /// The owner answers the item `key` of `agent`'s board with `word`:
    /// an [`AppAction::ItemsSend`] of one answer. The card sends through
    /// `ItemsSend`; this stays because the contract is extended
    /// additively, and core tests use it.
    ItemAnswer {
        agent: String,
        key: String,
        word: String,
    },
    /// The owner sends the answers chosen on `agent`'s board, `(key,
    /// word)` in the card's order, the answers in their own words, `(key,
    /// text)`, and a message: the answers recorded together, then all of
    /// it typed as one prompt. The message is not stored.
    ItemsSend {
        agent: String,
        answers: Vec<(String, String)>,
        own: Vec<(String, String)>,
        message: Option<String>,
    },
    /// The owner opened the item `key` on `agent`'s card: an amend they
    /// had not seen is marked seen, saved like any items write.
    ItemSeen {
        agent: String,
        key: String,
    },
    /// An edit from the desktop schedules board.
    Schedule(RecordId, super::schedules::Change),
    /// Local calendar time after a successful host poll; items whose due
    /// time has passed are fired first.
    CheckSchedules(chrono::NaiveDateTime),
    /// The writer has finished the claimed occurrence.
    ScheduleResult(RecordId, uuid::Uuid, super::schedules::Outcome),
    Tick,
    /// One command from the control port, run quietly under its
    /// operation id; the outcome is taken with `take_control_outcome`.
    Control {
        op: String,
        action: ControlAction,
    },
    /// Where Dispatch is: its executable and data directory, and this
    /// app's own data directory, which the runner is told to reach the
    /// app through.
    DispatchConfigured {
        command: PathBuf,
        data_dir: PathBuf,
        switchboard_data_dir: PathBuf,
    },
    /// The runner's answer to a status poll; `None` is no runner.
    DispatchStatus(Option<crate::ports::dispatch::Status>),
    ShowDispatch,
    ShowTicket(String),
    /// Answer a pending decision through Dispatch's port.
    DispatchDecide {
        ticket: String,
        decision: String,
        answer: String,
        note: Option<String>,
    },
    /// A parked ticket back to active, through the port.
    DispatchResume(String),
    /// A call to Dispatch's port as built: what an agent's device asks
    /// for (a decision or close stamped with its `by`, a park, a brief,
    /// an owner-channel message), sent as it is.
    DispatchBody(dispatch_control::Body),
    /// A new supervisor session for the project, replacing the current
    /// one, through the port.
    DispatchSupervisorFresh(String),
    /// Close a ticket through the port: its worktrees removed, its
    /// branch and records kept.
    DispatchClose(String),
    /// Where Dispatch puts tickets' trees: set it (`path`), and with
    /// `migrate` have idle tickets' trees moved there.
    DispatchWorktrees {
        path: Option<PathBuf>,
        migrate: bool,
    },
    /// Read an artifact's text through the port, once.
    DispatchReadArtifact {
        ticket: String,
        path: PathBuf,
    },
    /// Read a ticket's events after the cached cursor, once per
    /// `updated_ms` the page sees: a ticket that has not changed is not
    /// asked again.
    DispatchReadEvents {
        ticket: String,
        updated_ms: u64,
    },
    /// Read one ticket in full (its paths, its lanes' clones), once per
    /// `updated_ms` the page sees.
    DispatchReadTicket {
        id: String,
        updated_ms: u64,
    },
    /// Read a ticket's tokens and agents' time, once per `updated_ms`
    /// the page sees, as `DispatchReadTicket`.
    DispatchReadUsage {
        ticket: String,
        updated_ms: u64,
    },
    /// Read one file's diff over the lane's base, unless it is held for
    /// this range or already on its way.
    ReadFileDiff {
        ticket: String,
        lane: String,
        path: String,
        old_path: Option<String>,
        range: crate::core::diff::DiffRange,
    },
    /// A file's diff as read on the app's thread.
    FileDiffRead {
        ticket: String,
        lane: String,
        path: String,
        range: crate::core::diff::DiffRange,
        result: Result<crate::ports::changes::FileDiff, String>,
    },
    /// Open a file in the full document view at `line`, under the
    /// project whose root holds it most closely, else the project whose
    /// record id is `project`, else the active one.
    ShowFileAt {
        path: PathBuf,
        line: u32,
        project: Option<String>,
    },
    /// What a `DispatchCall` came back with.
    DispatchReplied {
        body: crate::ports::dispatch::Body,
        result: Result<crate::ports::dispatch::Reply, String>,
    },
    /// Make the console session if there is none, and show it.
    OpenDispatchConsole,
    /// Type a `dispatch` command line into the console; a line starting
    /// with `!` goes to the shell as it is.
    DispatchConsole(String),
    /// Run `dispatch run` as the app's runner service, and keep it
    /// running across app starts until Stop.
    DispatchRunnerStart,
    /// Kill the runner service and stop relaunching it.
    DispatchRunnerStop,
    /// The `dispatch` on disk as the app read it just before a status
    /// poll's answer; `None` when it could not be read.
    DispatchBuildOnDisk(Option<crate::ports::dispatch::BuildId>),
    /// Restart the runner now, as offered while it runs an older build:
    /// refused only while it is not up or a gate's command may be mid
    /// apply. An open agent attempt is the clicker's cost to accept.
    DispatchRunnerRestart,
    /// The Dispatch page in a window of its own; the main window goes
    /// back to what was under it.
    PopOutDispatch,
    CloseDispatchWindow,
    DispatchWindowMoved(WindowFrame),

    /// Ask the release source for the newest release now; the tick
    /// does this on its own schedule.
    CheckForUpdate,
    /// Shorthand for an answer with no `ETag` and no failure kind: the
    /// newest release, nothing published, or why it could not say.
    /// `UpdateAnswered` is what the app dispatches.
    UpdateChecked(Result<Option<crate::ports::updates::Release>, String>),
    /// What the source answered, with the kind of failure kept: a host
    /// that answered waits out the period, one that did not is retried.
    UpdateAnswered(crate::ports::updates::CheckOutcome),
    /// Fetch and check the release on offer.
    DownloadUpdate,
    /// The staged bundle's path, or why the download failed.
    UpdateDownloaded(Result<PathBuf, String>),
    /// Put the staged bundle in place and relaunch.
    InstallUpdate,
    UpdateInstallFailed(String),

    /// The tmux server was already running when this instance started,
    /// with this pid: programs under it may have lost local network
    /// access. Ignored by a read-only instance.
    HostServerOutlived(u32),
    /// The server's pid as a host poll read it, `None` for no server:
    /// a different one ends the finding of `HostServerOutlived`.
    HostServerChecked(Option<u32>),
    /// A session's connect to `target` was refused with `EHOSTUNREACH`;
    /// `control` says whether `/usr/bin/nc` reached it.
    LanRefused {
        target: String,
        control: bool,
    },
    /// Hide the local network toast for this run.
    DismissLanNotice,
    /// `paired-hosts.json`, read at start. An error leaves the pairings
    /// unknown: nothing on another host is armed or ended until a start
    /// reads it.
    PairedHostsLoaded(Result<Vec<PairedHost>, String>),
    /// Look up the host at the addresses typed in Settings, comma
    /// separated, each given the default port when it has none.
    LookUpHost {
        addresses: String,
    },
    /// The lookup's answer.
    HostFound(Result<FoundHost, String>),
    /// Pair with the host last found, with the code its dialog shows.
    PairHost {
        code: String,
    },
    /// The pairing's answer: the record, its token already kept.
    HostPaired(Result<PairedHost, String>),
    /// Forget the pairing with this host and end the waits on it.
    RemoveHostPairing(uuid::Uuid),
    /// A save of `paired-hosts.json` came back.
    PairedHostsSaved {
        hosts: Vec<PairedHost>,
        result: Result<(), String>,
        then: crate::core::paired_hosts::HostsThen,
    },
    /// What the link found out about a paired host.
    HostReported {
        server_id: uuid::Uuid,
        report: HostReport,
    },
    /// Show this ticket in the tickets panes of `source` until told
    /// otherwise; `None` follows again. `on_screen` is the attempts, by
    /// stage and number, the pane drew of the ticket it shows: picking
    /// another one marks them looked at.
    PickPaneTicket {
        source: TicketsSource,
        ticket: Option<String>,
        on_screen: Vec<(String, u32)>,
    },
    /// Read a file of a ticket a tickets pane shows, unless its current
    /// content is held or on its way.
    PaneFileWanted {
        source: TicketsSource,
        ticket: String,
        key: String,
    },
    /// A file read for a tickets pane; `host` is the paired host it came
    /// from, `None` this Mac.
    PaneFileLanded {
        host: Option<uuid::Uuid>,
        ticket: String,
        key: String,
        result: Result<FileBody, String>,
    },
    /// The owner looked at an attempt's evidence: it is no longer new.
    PaneGroupSeen {
        source: TicketsSource,
        ticket: String,
        stage: String,
        n: u32,
    },
    /// Read a paired host's projects once, for the pane chooser.
    ListHostTickets {
        host: uuid::Uuid,
    },
}

/// Work the shell performs on the core's behalf.
// `SaveSettings(Settings)` is the largest variant, now that `Settings`
// holds a `Release`; it is saved on a click or an update check, never
// in a hot loop, and boxing it would change the contract for no gain.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Effect {
    /// Bring the session's own window to the front.
    FocusWindow(RecordId),
    Save(Workspace),
    SendScheduled {
        id: RecordId,
        host: HostId,
        key: uuid::Uuid,
        text: String,
        agent: AgentKind,
    },
    /// Type an unattended line, due items, into a Codex pane that shows
    /// its composer; one that does not reports `OwedRefused`.
    SendDue {
        id: RecordId,
        host: HostId,
        agent: AgentKind,
        text: String,
    },
    Delete(ProjectId),
    SaveSettings(Settings),
    SaveViews(Views),
    /// `identity.json` and `devices.json`, the remote port's files.
    SaveIdentity(Identity),
    SaveDevices(Vec<PairedDevice>),
    /// Replace the host's unusable key and certificate, then clear the
    /// paired devices. The new key is stored first; if that fails it
    /// reports `Failed` and nothing else changes. `identity.json` is
    /// written next; if that fails it reports `Failed` and every pairing
    /// is kept. `devices.json` is cleared last, and `IdentityLoaded`
    /// reports the new identity with no devices. If the clear fails,
    /// `IdentityLoaded` carries the devices the file still has, so the
    /// owner can revoke them, and `Failed` follows it.
    RemakeRemoteIdentity,
    /// Read `paired-hosts.json` (reports `PairedHostsLoaded`).
    LoadPairedHosts,
    /// Write `paired-hosts.json` (reports `PairedHostsSaved`).
    SavePairedHosts {
        hosts: Vec<PairedHost>,
        then: crate::core::paired_hosts::HostsThen,
    },
    /// Look up a host at these addresses (reports `HostFound`).
    LookUpHost(Vec<String>),
    /// Pair with a looked-up host (reports `HostPaired`).
    PairHost(PairRequest),
    /// Delete a pairing's Keychain item: its token and pin.
    ForgetHostToken(uuid::Uuid),
    /// Read one ticket on a paired host once (reports `HostReported`).
    ReadHostTicket {
        host: PairedHost,
        ticket: String,
    },
    /// Follow exactly these hosts and tickets.
    FollowHosts(Vec<HostWatch>),
    /// Read these projects of a paired host once, for a subscription
    /// (reports `HostReported`).
    ReadHostProjects {
        host: PairedHost,
        projects: Vec<String>,
    },
    /// Read a paired host's ticket listing once (reports `HostReported`).
    ListHostTickets(PairedHost),
    /// Read a file of a ticket on a paired host (reports
    /// `PaneFileLanded`).
    ReadHostFile {
        host: PairedHost,
        ticket: String,
        key: String,
    },
    /// Read a picture off this Mac's disk (reports `PaneFileLanded`).
    ReadEvidenceFile(EvidenceRequest),
    /// Compose a fresh launch for an agent record (worker; reports `LaunchPrepared`).
    PrepareLaunch {
        id: RecordId,
        kind: AgentKind,
        name: String,
        cwd: PathBuf,
    },
    PrepareResume {
        id: RecordId,
        handle: ResumeHandle,
        name: String,
        cwd: PathBuf,
    },
    CheckTranscript {
        id: RecordId,
        handle: ResumeHandle,
    },
    /// Copy the transcript behind `handle` up to (not including) the
    /// `before`th prompt under a fresh provider id (reports
    /// `TranscriptCloned`).
    CloneTranscript {
        source: RecordId,
        handle: ResumeHandle,
        before: usize,
        prompt: String,
    },
    /// The whole conversation copied under a fresh id, for a workflow's
    /// planner (reports `WorkflowCloned`).
    CloneAllTranscript {
        run: WorkflowId,
        handle: ResumeHandle,
    },
    /// The whole conversation behind `handle` copied under a fresh id
    /// for the record `target`, which already exists and waits for it
    /// (reports `TranscriptClonedInto`).
    CloneTranscriptInto {
        target: RecordId,
        handle: ResumeHandle,
        prompt: String,
    },
    /// Look for the file a run waits on (reports `RoundFileProbed`).
    ProbeRoundFile {
        run: WorkflowId,
        path: PathBuf,
    },
    /// Copy the round's files into the run's snapshot directory under
    /// the data dir (reports `RoundSnapshotted`).
    SnapshotRound {
        run: WorkflowId,
        n: u32,
        files: Vec<PathBuf>,
        note: Option<String>,
    },
    /// Delete the round files (reports `RoundFilesRemoved`).
    RemoveRoundFiles {
        run: WorkflowId,
        files: Vec<PathBuf>,
    },
    /// The same copy for `DiscardTo` (reports `TranscriptDiscarded`).
    DiscardTranscript {
        id: RecordId,
        handle: ResumeHandle,
        before: usize,
        prompt: String,
    },
    /// Match a finished run's declared outputs under its directory
    /// (reports `ArtifactsFound`).
    FindArtifacts {
        id: RecordId,
        n: u32,
        cwd: PathBuf,
        patterns: Vec<String>,
        since: SystemTime,
    },
    /// Delete a run's log (`scrollback/<name>`) that fell off the record.
    RemoveLog(String),
    /// Discover a Codex id created in `cwd` after `since`.
    Discover {
        id: RecordId,
        kind: AgentKind,
        cwd: PathBuf,
        since: SystemTime,
    },
    Spawn {
        id: RecordId,
        spec: SpawnSpec,
    },
    /// Take the launch token and secret values out of these records'
    /// host sessions, which an older build left there for any client of
    /// the host to read. Once per start, at the first host list.
    HideHostEnv {
        ids: Vec<RecordId>,
    },
    /// Open (or raise) the external terminal attached to the host session.
    Attach {
        id: RecordId,
        host: HostId,
        title: String,
        cwd: PathBuf,
    },
    Kill(HostId),
    /// Write `text` to the pane, then Enter.
    SendInput {
        host: HostId,
        text: String,
    },
    /// Write `text` to the pane, then Enter, and settle the `from` box's
    /// draft for `id`.
    SendMessage {
        id: RecordId,
        host: HostId,
        text: String,
        from: Composer,
    },
    /// Write the owner's answer to an ask to the pane, then Enter. It
    /// goes out by itself at a turn's end, not from a box, so like
    /// `SendInput` it settles no draft. Only `SendMessage` does.
    SendAnswer {
        host: HostId,
        text: String,
    },
    /// Text with line breaks typed into the pane as keys, not pasted,
    /// then Enter: one prompt the agent reads as the owner's own
    /// (`ProcessHost::send_typed`). The items card's send with an
    /// own-words answer or a message.
    SendTyped {
        host: HostId,
        text: String,
    },
    /// The owner's message from `agent`'s items card was not typed (the
    /// save failed, or the pane went before it was between turns): put it
    /// back in the card's box. `agent` is the lower-case name.
    ReturnItemMessage {
        agent: String,
        text: String,
    },
    /// Make a standing agent's offer file hold `offer`, or remove it:
    /// what the hook helper shows at its next tool call (`core::owed`).
    /// Runs ahead of every other effect; reports nothing.
    OfferOwed {
        record: RecordId,
        offer: Option<crate::ports::owed::OwedOffer>,
    },
    /// Remove a standing agent's offer so its lines can be typed (reports
    /// `OwedTakenBack`).
    TakeBackOwed {
        id: RecordId,
    },
    /// Remove a standing agent's claimed offer: its receipt was applied,
    /// or its helper died. Runs ahead of `OfferOwed`, which writes
    /// nothing over a claim; reports nothing.
    DropOwedClaim {
        id: RecordId,
    },
    /// Raw bytes to the pane, no Enter (Escape, control characters).
    SendKeys {
        host: HostId,
        bytes: Vec<u8>,
    },
    /// Write the config file's text (reports `ProjectConfigWritten`).
    WriteProjectConfig {
        project: ProjectId,
        root: PathBuf,
        text: String,
    },
    /// Make or find a standing agent's directory and its instructions
    /// file (reports `StandingPrepared`).
    PrepareStanding {
        name: String,
        agent: AgentKind,
        instructions: Option<String>,
        launch_flags: Vec<String>,
        remote_control: bool,
    },
    /// Replace the owner's part of a standing agent's instructions file
    /// in `dir` (reports `StandingInstructionsWritten`).
    WriteStandingInstructions {
        id: RecordId,
        agent: AgentKind,
        dir: PathBuf,
        text: String,
    },
    /// Rewrite the base text above the marker in a standing agent's
    /// instructions file in `dir`, keeping the owner's part (reports
    /// `StandingBaseRefreshed`).
    RefreshStandingBase {
        id: RecordId,
        agent: AgentKind,
        dir: PathBuf,
    },
    /// Read a standing agent's items file (reports `ItemsLoaded`).
    LoadItems {
        agent: String,
    },
    /// Write a standing agent's items file (reports `ItemsSaved`, which
    /// carries `store` and `then` back).
    SaveItems {
        agent: String,
        store: crate::core::items::ItemStore,
        then: crate::core::items::ItemsThen,
    },
    /// Read `<root>/.switchboard/project.json`; answered with
    /// `ProjectConfigRead`.
    ReadProjectConfig {
        project: ProjectId,
        root: PathBuf,
    },
    OpenPath(PathBuf),
    /// Drop what the host kept for a removed record (scrollback on disk).
    Forget(HostId),
    /// End every session and wait, off the frame, for the tmux server to
    /// exit (reports `AppAction::HostShutDown`).
    ShutDownHost,
    StoreSecret {
        account: String,
        value: String,
    },
    DeleteSecret(String),
    /// Open the file with the configured editor command.
    OpenInEditor {
        editor: String,
        path: PathBuf,
    },
    Reveal(PathBuf),
    /// Append to the operations log, before anything else of the same
    /// action runs: `op` made the records `ids` with command `kind`.
    LogOperation {
        op: String,
        kind: String,
        ids: Vec<String>,
    },
    /// One request to Dispatch's port; the reply returns as
    /// `AppAction::DispatchReplied`.
    DispatchCall(crate::ports::dispatch::Body),
    /// Read one edited file's diff on a thread, over
    /// `WorkingChanges`; the answer returns as
    /// `AppAction::EditedDiffRead`.
    ReadEditedDiff {
        record: RecordId,
        dir: PathBuf,
        since: Option<SystemTime>,
        path: PathBuf,
    },
    /// Read one file's diff on a thread; the answer returns as
    /// `AppAction::FileDiffRead`.
    ReadFileDiff {
        ticket: String,
        lane: String,
        path: String,
        old_path: Option<String>,
        range: crate::core::diff::DiffRange,
    },
    /// Ask the release source for the newest release, on a thread;
    /// the answer returns as `AppAction::UpdateAnswered`.
    CheckForUpdate,
    /// Fetch and check a release's bundle, on a thread; the answer
    /// returns as `AppAction::UpdateDownloaded`.
    DownloadUpdate(crate::ports::updates::Release),
    /// Arrange the swap of the running bundle for the staged one, then
    /// quit; a failure returns as `AppAction::UpdateInstallFailed`.
    InstallUpdate(PathBuf),
}

/// What a record is waiting on. A record with a flight is "in flight":
/// repeated returns do nothing until the flight lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FlightKind {
    /// Fresh launch: `PrepareLaunch` (agents) or `Spawn` (everything else).
    Launch,
    /// Transcript preflight before a resume.
    Preflight,
    /// `PrepareResume` then `Spawn`.
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Flight {
    pub id: RecordId,
    pub kind: FlightKind,
    /// Wall time the launch began; Codex discovery looks for rollout
    /// files created after it.
    pub started: SystemTime,
}

/// Effects gathered while one action is applied. Saves are coalesced:
/// one `Effect::Save` per touched workspace, emitted before the rest.
#[derive(Debug, Default)]
pub(super) struct Out {
    pub effects: Vec<Effect>,
    pub dirty: Vec<ProjectId>,
}

impl Out {
    pub fn push(&mut self, effect: Effect) {
        self.effects.push(effect);
    }
    pub fn touch(&mut self, project: ProjectId) {
        if !self.dirty.contains(&project) {
            self.dirty.push(project);
        }
    }
}

/// How long a success notice stays up.
const NOTICE_TTL: Duration = Duration::from_secs(4);
/// How long a removed session can be put back. Cards move as states
/// change, so a click meant for one can land on another; the record is
/// held here, untouched on disk, until the window closes.
pub(crate) const UNDO_WINDOW: Duration = Duration::from_secs(10);
/// How long environment setup stays unlocked once the owner opens it.
/// `ENV_SETUP_LOCKED` and the Unlock label in Settings both say this
/// length in words; change them with it.
pub const ENV_SETUP_WINDOW: Duration = Duration::from_mins(5);
/// How long a key typed into a session's embedded terminal holds off
/// `session.prompt`, unless a submitted prompt clears it first: a
/// draft the owner left longer than this is pasted over.
pub const TYPED_HOLD: Duration = Duration::from_mins(1);

/// Whether something stamped at `at` is still inside `TYPED_HOLD` at
/// `now`. A clock that went backwards reads as just stamped.
#[must_use]
pub(crate) fn within_typed_hold(now: SystemTime, at: SystemTime) -> bool {
    now.duration_since(at).map_or(true, |d| d < TYPED_HOLD)
}
/// How long the control port's `host.restart` stays allowed once the
/// owner opens it. `HOST_RESTART_LOCKED` says this length in words.
pub const HOST_RESTART_WINDOW: Duration = Duration::from_mins(5);
/// Why `host.restart` is refused outside the window.
pub const HOST_RESTART_LOCKED: &str = "restarting the tmux server is locked: choose Restart tmux server in Switchboard's Settings, under System & updates, and Allow from the control port, then send this again within five minutes";
/// Why a launch or a pane write is refused while the server restarts.
pub const HOST_RESTARTING: &str = "the tmux server is restarting";
/// Why a review that waited on an agent is paused by a restart.
pub const HOST_RESTART_PAUSE: &str = "the tmux server was restarted";
/// Why `switchboard-env`'s setup commands are refused outside the window.
pub const ENV_SETUP_LOCKED: &str = "environment setup is locked: choose Unlock environment setup in Switchboard's Settings, under Connections, then run this again within five minutes";

/// How long the pairing window stays open.
pub const PAIRING_WINDOW: Duration = Duration::from_mins(5);
/// How many wrong codes lock one address out of the window. Three
/// tries at a 40-bit code is no odds at all, and locking the address
/// rather than closing the window means one host on the network
/// cannot shut it for everyone.
pub const PAIRING_ATTEMPTS: u32 = 3;
/// How many source addresses one window tracks. Past it the oldest
/// unlocked one is forgotten; a locked one never is, so rotating
/// addresses cannot clear a lockout.
pub const PAIRING_SOURCES_MAX: usize = 32;
/// Failures from all sources together that close the window: every
/// tracked source locked, so a sender rotating addresses cannot guess
/// until the window ends.
#[allow(clippy::cast_possible_truncation)] // 32 fits
pub const PAIRING_FAILURES_MAX: u32 = PAIRING_ATTEMPTS * PAIRING_SOURCES_MAX as u32;

/// Failed `/pair` attempts from one source in the open window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingSource {
    pub ip: IpAddr,
    pub failures: u32,
}

/// The pairing window while it is open: the code the QR carries, what
/// a pairing made through it grants, how many attempts failed in all
/// (`PAIRING_FAILURES_MAX` closes it), and the failures per source
/// address in first-seen order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingWindow {
    pub until: Duration,
    pub code: String,
    pub scope: Scope,
    /// The device paired here is an agent (`PairedDevice::agent`).
    pub agent: bool,
    pub failures: u32,
    pub sources: Vec<PairingSource>,
}

impl PairingWindow {
    /// Whether `ip` has used up its attempts in this window.
    #[must_use]
    pub fn is_locked(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.locked().any(|s| s.ip == ip)
    }

    /// The sources locked out of this window, for the dialog.
    pub fn locked(&self) -> impl Iterator<Item = &PairingSource> {
        self.sources
            .iter()
            .filter(|s| s.failures >= PAIRING_ATTEMPTS)
    }
}
/// How far back a rule set may look, in hours: an hour to a month.
pub const RULE_HOURS: std::ops::RangeInclusive<u32> = 1..=720;
/// The width, in grid units, a rule set is laid out at where no view
/// says how wide it is: the control port, and the core before the
/// first frame reports [`AppAction::ViewColumns`].
pub const RULE_COLUMNS: u32 = 24;
/// A rule set's card size in percent: small enough to fit more, never
/// so small a card's header and footer clip.
pub const RULE_SCALE: std::ops::RangeInclusive<u32> = 90..=200;

/// `hours` kept within [`RULE_HOURS`].
fn clamp_hours(hours: u32) -> u32 {
    hours.clamp(*RULE_HOURS.start(), *RULE_HOURS.end())
}

/// `scale` kept within [`RULE_SCALE`], to the nearest 10: the value a
/// rule set's scale is stored at, and the one its slider shows.
#[must_use]
pub fn clamp_scale(scale: u32) -> u32 {
    (scale.saturating_add(5) / 10 * 10).clamp(*RULE_SCALE.start(), *RULE_SCALE.end())
}

/// A session taken off its board, kept whole until its undo window
/// closes: the record, the project it came from, and its cards on the
/// working sets.
#[derive(Debug, Clone, PartialEq)]
struct Trashed {
    record: SessionRecord,
    project: ProjectId,
    pins: Vec<(SetId, PinnedItem)>,
    /// Its dismissals from rule sets, which leave views with the record
    /// and come back with it.
    dismissals: Vec<(SetId, Dismissal)>,
    until: Duration,
}
/// How a zoom notice starts, so the next one replaces it.
const ZOOM_NOTICE: &str = "Zoom ";

/// The state of a project's definition file as last read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigStatus {
    /// A file exists (usable or not).
    pub present: bool,
    /// Entries that were skipped, and why.
    pub warnings: Vec<String>,
    /// The file could not be used at all.
    pub error: Option<String>,
}

/// What a rule set's filters saw: how many sessions of each kind group
/// passed every other filter (so a kind's count is what the set shows
/// with that kind lit), and how many the Dispatch filter took out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuleTally {
    pub agents: usize,
    pub shells: usize,
    pub services: usize,
    pub commands: usize,
    pub unattended_hidden: usize,
}

impl RuleTally {
    /// How many of `group` passed the other filters.
    #[must_use]
    pub fn count(self, group: KindGroup) -> usize {
        match group {
            KindGroup::Agents => self.agents,
            KindGroup::Shells => self.shells,
            KindGroup::Services => self.services,
            KindGroup::Commands => self.commands,
        }
    }

    /// Whether any session got as far as the filters. In a set with no
    /// members, that means they took out every one that did.
    #[must_use]
    pub fn any_reached_filters(self) -> bool {
        self != RuleTally::default()
    }

    fn add(&mut self, group: KindGroup) {
        match group {
            KindGroup::Agents => self.agents += 1,
            KindGroup::Shells => self.shells += 1,
            KindGroup::Services => self.services += 1,
            KindGroup::Commands => self.commands += 1,
        }
    }
}

/// Top-level state. Plain data and pure methods only.
///
/// Fields are `pub(super)` so the sibling transition modules can reach
/// them; nothing outside `core` sees them.
#[derive(Debug, Default)]
pub struct AppCore {
    pub(super) workspaces: Vec<Workspace>,
    pub(super) views: Views,
    pub(super) view_stack: Vec<View>,
    pub(super) notices: Vec<Notice>,
    /// Sessions removed within the last [`UNDO_WINDOW`].
    trash: Vec<Trashed>,
    pub(super) host_error: Option<String>,
    pub(super) read_only: bool,
    /// Latest host status per session, from the last poll.
    pub(super) host: Vec<HostStatus>,
    /// Records with a launch or resume in flight (idempotent return).
    pub(super) in_flight: Vec<Flight>,
    /// Text a new record's message box should start with, waiting for
    /// the shell to hand it to the UI (`take_primed`).
    pub(super) primed: Vec<(RecordId, String)>,
    /// What the last read of each project's definition file said.
    /// Transient: it is re-read at startup.
    pub(super) config_status: Vec<(ProjectId, ConfigStatus)>,
    /// Codex launches are serialized: at most one discovery pending.
    pub(super) codex_pending: Option<RecordId>,
    /// Codex records waiting for their turn to launch, in order.
    pub(super) codex_queue: Vec<RecordId>,
    /// The store has loaded, so the next host poll is the reconcile.
    pub(super) store_loaded: bool,
    pub(super) reconciled: bool,
    pub(super) settings: Settings,
    /// The space settings.json holds while the core works in the global
    /// space only because views came from a newer build: saves write
    /// this one, so that build reopens where it was left. Cleared once
    /// the user changes space.
    pub(super) saved_space: Option<SpaceId>,
    /// Quiet Codex panes, a fallback when no explicit status is available.
    pub(super) quiet: Vec<RecordId>,
    /// Observed on the same poll as liveness, only for live Codex panes.
    pub(super) codex_status: HashMap<RecordId, CodexStatus>,
    /// Claude Code panes sitting at a prompt of Claude's own before any
    /// hook has run (the folder trust question): the user's turn, though
    /// no event says so. Transient; the shell reports them from the
    /// pane's text and the first hook event clears them.
    pub(super) prompted: Vec<RecordId>,
    /// Asking sessions sent a prompt over `control.sock`: the next typed
    /// prompt event is that send arriving, not the owner answering, so
    /// it leaves the ask. Transient; a restart loses it.
    pub(super) relayed: Vec<RecordId>,
    /// Sessions whose `Working` came from a `SessionStart` outside a
    /// turn (a launch, `/clear`, `/resume`): Claude Code waits at its
    /// prompt with no turn open, and runs no `Stop` to say so (spike 17).
    /// The next hook event that sets an activity drops the mark.
    /// Transient; a restart loses it.
    pub(super) started: Vec<RecordId>,
    /// When each session's pane was last spawned by this process, by
    /// wall clock: the record's event stamps belong to the previous
    /// process until the new one reports. Transient; a restart loses
    /// it, and an adopted pane has none.
    pub(super) spawned_at: Vec<(RecordId, SystemTime)>,
    /// When the owner last typed into each session's embedded terminal,
    /// or a `session.prompt` typed into it, by wall clock, and whether
    /// it was the prompt: the input box may hold text until `TYPED_HOLD`
    /// passes or a prompt is submitted. Transient; a restart loses it.
    pub(super) typed: Vec<(RecordId, SystemTime, bool)>,
    /// Records a Switchboard wake was typed into, by wall clock, whose
    /// prompt has not been reported yet. The hook reports the line as
    /// injected, so its echo clears the marks `mark_injected_write` set; an
    /// entry older than `TYPED_HOLD` is ignored, so a line whose echo
    /// never came cannot take a later send's marks. Transient.
    pub(super) injected_writes: Vec<(RecordId, SystemTime)>,
    /// The latest hash seen of each standing agent's instructions file,
    /// set by the directory poll and by a save. Transient: the first poll
    /// after a start fills it again.
    pub(super) standing_hashes: Vec<(RecordId, String)>,
    /// `standing.new` operations waiting for their directory, by name:
    /// the record is made one action after the command. Transient.
    pub(super) standing_ops: Vec<(String, String)>,
    /// Standing agents whose launch prompt was typed with the answer to
    /// the trust question and has not been seen submitted. Transient.
    pub(super) brief_sent: Vec<RecordId>,
    /// Text to submit as the first prompt of a record's next launch,
    /// on its command line. Consumed by `launch_prepared`.
    pub(super) first_prompts: Vec<(RecordId, String)>,
    /// Where each Claude Code standing agent is in its turn, as its hook
    /// events say: whether a reply may be silent. Transient; after a
    /// restart a record has none until its next event.
    pub(super) turns: Vec<(RecordId, crate::core::standing::TurnState)>,
    /// How long each waiting run's file has looked the same.
    pub(super) probes: Vec<crate::core::workflow::Probe>,
    /// Waiting runs whose agent's pane has printed nothing for
    /// `STALL_AFTER`: noticed once, and shown as waiting
    /// on the user until the pane moves again. Transient.
    pub(super) stalled: Vec<WorkflowId>,
    /// The hand controller: held buttons and the selected card per set.
    /// Transient.
    pub(super) controller: super::controller::ControllerState,
    /// The control-port operation being applied, while one is: no view
    /// changes, and records made carry it. Transient.
    pub(super) quiet_op: Option<String>,
    /// Outcomes of control commands not yet taken by the app.
    pub(super) control_outcomes: Vec<ControlOutcome>,
    /// What Dispatch's port last said, and the console. Transient.
    pub(super) dispatch: super::dispatch::DispatchState,
    /// The members of each rule set, newest first, as of the last
    /// action. A cache of the rule, never saved: `dispatch` works it out
    /// again after every action, so whatever changed the answer (a new
    /// set, a dismissal, a move to another space, a load, the clock on a
    /// `Tick`) shows in the same frame.
    pub(super) rule_members: HashMap<SetId, Vec<RecordId>>,
    /// What each rule set's filters saw, worked out with `rule_members`
    /// and, like it, never saved.
    pub(super) rule_tallies: HashMap<SetId, RuleTally>,
    /// How many grid units the working-set view last said it fits
    /// across; `None` until the first frame. Transient.
    pub(super) view_columns: Option<u32>,
    /// Diffs of files sessions edited, for the carousel's edited-files
    /// pane. Never saved.
    pub(super) edited_diffs: super::carousel::EditedDiffs,
    /// The width each holder's panes were last drawn at; absent before
    /// they were. Transient.
    pub(super) pane_widths: HashMap<super::model::PaneHolder, f32>,
    /// How many file links each pane took since launch. Transient.
    pub(super) pane_link_requests: HashMap<(super::model::PaneHolder, super::model::PaneSlot), u64>,
    /// Until when, on the clock's `mono`, `switchboard-env`'s setup
    /// commands are accepted. Transient: a restart closes it.
    pub(super) env_setup_until: Option<Duration>,
    /// A restart of the tmux server is under way, and how the Dispatch
    /// runner stood at the click. Transient: an app that
    /// dies meanwhile starts into the ordinary reconcile.
    pub(super) host_restarting: Option<super::reconcile::RunnerAfterRestart>,
    /// Until when, on the clock's `mono`, the control port's
    /// `host.restart` is accepted. Transient, and used up by one restart.
    pub(super) host_restart_until: Option<Duration>,
    /// Who this installation is to a remote device; `None` until the
    /// app has loaded or made it.
    pub(super) identity: Option<Identity>,
    /// When, on the clock's `mono`, the key was remade at this launch,
    /// so the pairings made before are gone. `None` when it was kept.
    pub(super) identity_rotated_at: Option<Duration>,
    /// Why the host's key cannot be used, while it cannot. Transient:
    /// every start finds out again.
    pub(super) remote_key_problem: Option<RemoteKeyProblem>,
    /// The devices paired with this host, as `devices.json` holds them.
    pub(super) devices: Vec<PairedDevice>,
    /// The pairing window while it is open. Transient.
    pub(super) pairing: Option<PairingWindow>,
    /// The line the document view should scroll to: the file, the line,
    /// and the request it came from, so a repeat click scrolls again.
    /// Cleared by every other show, the same file's too, and by Back.
    /// Transient.
    pub(super) document_line: Option<(PathBuf, u32, u64)>,
    /// Requests to scroll to a line so far; numbers `document_line`.
    pub(super) line_requests: u64,
    /// The version the app claims, when a test sets one; the crate's
    /// otherwise.
    pub(super) version_override: Option<String>,
    /// Where an update of the app stands. Transient.
    pub(super) update: super::updates::UpdateState,
    /// The update check that is out, if any. Only a manual one's
    /// failure shows.
    pub(super) update_inflight: Option<super::updates::UpdateCheck>,
    /// When a scheduled check that got no answer is tried again.
    pub(super) update_retry_at: Option<SystemTime>,
    /// Each standing agent's items, by lower-case name, as last read or
    /// saved. An agent whose file could not be read has none, and no
    /// call writes over its file.
    pub(super) items: crate::core::items::ItemStores,
    /// How many times each agent's items were installed: the version
    /// the remote port serves them at. Transient.
    pub(super) items_revs: std::collections::BTreeMap<String, u64>,
    /// Messages awaiting a workspace save or pane write acknowledgement.
    pub(super) scheduled_writes: Vec<super::schedules::Delivery>,
    /// The owner's item answers and messages per agent record, the
    /// answers recorded, waiting for the pane to be between turns.
    /// Transient: a restart drops it, with any message in it, and the
    /// answers stay on the record.
    pub(super) held_items: Vec<(RecordId, crate::core::items::HeldSend)>,
    /// Records something was just typed into for the agent's next turn:
    /// an answered ask, a held items send, the launch brief or its owed
    /// lines. Nothing else is typed while one is here, so each
    /// prompt arrives alone. Cleared by the next event that moves the
    /// activity. Transient.
    pub(super) answer_typed: Vec<RecordId>,
    /// Claude Code panes last read showing the auto mode setup dialog,
    /// with when that was first seen or a write was last refused for
    /// it. Nothing is typed into them. Transient: the next read of the
    /// pane sets it again.
    pub(super) dialogs: Vec<(RecordId, SystemTime)>,
    /// The queued delivery last typed into each record, by its text:
    /// what to put back if the write is refused at a dialog
    /// (`send_blocked`). Transient.
    pub(super) in_hand: Vec<(RecordId, String, super::sessions::Unsent)>,
    /// What each Claude Code standing agent's offer file holds as far as
    /// is known; absent when it is not. Transient: the first action after
    /// a start writes or removes each anew.
    pub(super) offered: HashMap<RecordId, super::owed::Offered>,
    /// When, on the clock's `mono`, a claim on a record's offer was first
    /// seen with no receipt for it. Transient.
    pub(super) owed_claims: HashMap<RecordId, Duration>,
    /// What is known about local network access under the tmux server.
    /// Transient: every start asks again.
    pub(super) lan: Option<super::lan::LanFinding>,
    /// The tmux socket's name once the local network watch is on. Only
    /// its presence is read: while it is set the app asks whether the
    /// server outlived its app and warns before an update. Set once
    /// before start.
    pub(super) host_socket: Option<String>,
    /// While status polls do not answer: when they stopped, and whether
    /// the notice that the runner is not answering was raised in this
    /// outage. Transient.
    pub(super) runner_silence: Option<(Duration, bool)>,
    /// The agents whose ticket wait writes are failing and were said so;
    /// any save that lands for one removes it. Transient.
    pub(super) ticket_saves_failing: std::collections::BTreeSet<String>,
    /// The hosts this Mac paired with, and what each last said.
    pub(super) paired: crate::core::paired_hosts::PairedState,
    /// What the Dispatch tickets side panes hold. Transient.
    pub(super) ticket_panes: crate::core::ticket_pane::TicketPanes,
}

impl AppCore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drafts queued for records the core just made (a cloned session's
    /// chosen prompt). The shell moves them into the UI's drafts; the
    /// core never reads them back.
    pub fn take_primed(&mut self) -> Vec<(RecordId, String)> {
        std::mem::take(&mut self.primed)
    }

    /// The single entry point: applies one action at `now` and returns
    /// the effects the shell must run. See the module docs for the
    /// contract; the transitions live in the sibling modules.
    // The router names every action once; splitting it would hide the
    // one place that shows where each goes.
    #[allow(clippy::too_many_lines)]
    pub fn dispatch(&mut self, action: AppAction, now: Clock) -> Vec<Effect> {
        let mut out = Out::default();
        match action {
            AppAction::StoreLoaded(result) => self.store_loaded(result, &mut out),
            AppAction::SaveFinished(project, result) => {
                self.release_schedules(project, result.is_ok(), now, &mut out);
                if let Err(e) = result {
                    self.error(format!("save failed: {e}"));
                }
            }
            AppAction::Schedule(id, change) => self.change_schedule(id, change, &mut out),
            AppAction::CheckSchedules(local) => {
                let fired = self.fire_due(now, &mut out);
                self.check_schedules(local, &fired, now, &mut out);
            }
            AppAction::ScheduleResult(id, key, result) => {
                self.schedule_result(id, key, result, &mut out);
            }
            AppAction::Failed(text) => self.error(text),
            AppAction::HostUnavailable(reason) => self.host_error = reason,
            // While the server restarts the old panes stay in the
            // snapshot, so the reconcile after it keeps their last output.
            AppAction::HostListed(_) | AppAction::HostObserved { .. }
                if self.host_restarting.is_some() => {}
            AppAction::HostListed(statuses) => {
                self.host_listed(statuses, HashMap::new(), now, &mut out);
            }
            AppAction::HostObserved { statuses, codex } => {
                self.host_listed(statuses, codex, now, &mut out);
            }
            AppAction::RestartHost => self.restart_host(now, &mut out),
            AppAction::HostShutDown { result } => self.host_shut_down(result, now, &mut out),
            AppAction::SetHostRestartUnlock { open } => {
                self.host_restart_until = open.then_some(now.mono + HOST_RESTART_WINDOW);
            }

            AppAction::ShowSwitchboard => self.show(View::Switchboard, now, &mut out),
            AppAction::ShowWorkingSet(_)
            | AppAction::AddToWorkingSet { .. }
            | AppAction::RemoveFromWorkingSet { .. }
            | AppAction::PlacePin { .. }
            | AppAction::NewWorkingSet { .. }
            | AppAction::RenameWorkingSet { .. }
            | AppAction::DeleteWorkingSet(_)
            | AppAction::NewRuleSet { .. }
            | AppAction::SetRuleHours { .. }
            | AppAction::SetRuleRunningOnly { .. }
            | AppAction::SetRuleCardScale { .. }
            | AppAction::SetRuleShowUnattended { .. }
            | AppAction::SetRuleKindShown { .. }
            | AppAction::DismissFromSet { .. }
            | AppAction::KillAndDismiss { .. } => self.working_set_action(action, now, &mut out),
            AppAction::ShowBoard(id) => self.show(View::Board(id), now, &mut out),
            AppAction::ShowSession(id) => self.show_session(id, now, &mut out),
            AppAction::RenameProject(..)
            | AppAction::MoveSession(..)
            | AppAction::PinDocument(..)
            | AppAction::UnpinDocument(..)
            | AppAction::ShowDocument(..)
            | AppAction::ShowFileRef { .. }
            | AppAction::OpenFileLink { .. }
            | AppAction::OpenSessionFileLink { .. }
            | AppAction::ShowFileAt { .. }
            | AppAction::OpenDocument(_)
            | AppAction::RevealDocument(_)
            | AppAction::OpenInEditor(_)
            | AppAction::SetEditor(_)
            | AppAction::SetGlobalEnv(_)
            | AppAction::SetProjectEnv(..)
            | AppAction::StoreSecret { .. }
            | AppAction::DeleteSecret { .. }
            | AppAction::SetTheme(_)
            | AppAction::SetExclusive(_)
            | AppAction::SetFilesOpen(_)
            | AppAction::SetOpenTerminalOnLaunch(_)
            | AppAction::SetCheckForUpdates(_)
            | AppAction::SetPromptBox(_)
            | AppAction::SetVoiceSettings(_)
            | AppAction::StoreVoiceKey(_)
            | AppAction::SetSideTab(_)
            | AppAction::SetSideLeft(_)
            | AppAction::PopOut(_)
            | AppAction::ClosePopout(_)
            | AppAction::PopoutMoved(..)
            | AppAction::SetFileRoot(..)
            | AppAction::SetMonitorZoom(..)
            | AppAction::MainWindowMoved(..) => self.files_and_settings(action, now, &mut out),
            AppAction::ShowSpace(_)
            | AppAction::NewSpace(_)
            | AppAction::RenameSpace(..)
            | AppAction::DeleteSpace(_)
            | AppAction::MoveProjectToSpace(..)
            | AppAction::MoveSetToSpace(..) => self.space_action(action, &mut out),
            AppAction::ProjectConfigRead { .. }
            | AppAction::SaveProjectConfig { .. }
            | AppAction::ProjectConfigWritten { .. }
            | AppAction::ApproveDefinition(_)
            | AppAction::RevokeApproval(_) => self.definition_action(action, now, &mut out),
            AppAction::Back => {
                self.view_stack.pop();
                self.document_line = None;
            }
            AppAction::DismissNotice => self.dismiss_notice(),
            AppAction::PromptSeen { id, seen } => self.prompt_seen(id, seen),
            AppAction::PaneDialogSeen { id, seen } => self.pane_dialog_seen(id, seen, now),
            AppAction::SendBlocked { id, text, queued } => {
                self.send_blocked(id, &text, queued, now, &mut out);
            }
            AppAction::TrustFolder(id) => self.trust_folder(id, &mut out),
            AppAction::NewStanding { .. }
            | AppAction::StandingPrepared { .. }
            | AppAction::SetStandingRemoteControl { .. }
            | AppAction::StandingSeen { .. }
            | AppAction::SaveStandingInstructions { .. }
            | AppAction::StandingInstructionsWritten { .. }
            | AppAction::StandingBaseRefreshed { .. }
            | AppAction::RemoveStanding(_) => self.standing_action(action, now, &mut out),
            AppAction::ItemsLoaded { .. }
            | AppAction::ItemsSaved { .. }
            | AppAction::ItemAnswer { .. }
            | AppAction::ItemsSend { .. }
            | AppAction::ItemSeen { .. } => self.items_action(action, now, &mut out),
            AppAction::OwedRefused { id, text } => self.owed_refused(id, &text, &mut out),
            AppAction::OwedTakenBack { id, claimed } => {
                self.owed_taken_back(id, claimed, now, &mut out);
            }
            AppAction::Tick => self.tick(now, &mut out),
            AppAction::SetEnvSetup { open } => {
                self.env_setup_until = open.then_some(now.mono + ENV_SETUP_WINDOW);
            }
            AppAction::IdentityLoaded { .. }
            | AppAction::RemoteKeyUnusable(_)
            | AppAction::RemakeRemoteIdentity
            | AppAction::SetServerName(_)
            | AppAction::SetRemoteListen { .. }
            | AppAction::OpenPairing { .. }
            | AppAction::ClosePairing
            | AppAction::PairingFailed
            | AppAction::PairingFailedFrom(_)
            | AppAction::Paired(_)
            | AppAction::DeviceSeen(_)
            | AppAction::RevokeDevice(_)
            | AppAction::SetDeviceScope { .. } => self.remote_action(action, now, &mut out),
            AppAction::RecordTokenIssued { id, hash } => {
                self.edit_session(id, &mut out, |s| s.token_hash = Some(hash));
            }
            AppAction::Controller(event) => self.controller_event(event, now, &mut out),
            AppAction::ActivateCard { set, target } => self.activate_card(set, target, &mut out),
            AppAction::StepCard(direction) => self.step_card(direction, &mut out),
            AppAction::SetSetLayout { .. }
            | AppAction::TogglePane { .. }
            | AppAction::SetPaneContent { .. }
            | AppAction::SetCarouselBar { .. }
            | AppAction::CarouselWidth(_)
            | AppAction::NextWaitingCard
            | AppAction::ToggleSessionPane { .. }
            | AppAction::SetSessionPaneContent { .. }
            | AppAction::SetSessionBar { .. }
            | AppAction::SessionPanesWidth(_)
            | AppAction::PopoutPanesWidth { .. }
            | AppAction::ReadEditedDiff { .. }
            | AppAction::EditedDiffRead { .. } => self.carousel_action(action, &mut out),
            AppAction::ViewColumns(columns) => self.view_columns = Some(columns),
            AppAction::CheckForUpdate
            | AppAction::UpdateChecked(_)
            | AppAction::UpdateAnswered(_)
            | AppAction::DownloadUpdate
            | AppAction::UpdateDownloaded(_)
            | AppAction::InstallUpdate
            | AppAction::UpdateInstallFailed(_) => self.update_action(action, now, &mut out),
            AppAction::HostServerOutlived(_)
            | AppAction::HostServerChecked(_)
            | AppAction::LanRefused { .. }
            | AppAction::DismissLanNotice => self.lan_action(action),
            AppAction::PairedHostsLoaded(_)
            | AppAction::LookUpHost { .. }
            | AppAction::HostFound(_)
            | AppAction::PairHost { .. }
            | AppAction::HostPaired(_)
            | AppAction::RemoveHostPairing(_)
            | AppAction::PairedHostsSaved { .. }
            | AppAction::HostReported { .. } => self.paired_action(action, now, &mut out),
            AppAction::PickPaneTicket { .. }
            | AppAction::PaneFileWanted { .. }
            | AppAction::PaneFileLanded { .. }
            | AppAction::PaneGroupSeen { .. }
            | AppAction::ListHostTickets { .. } => self.ticket_pane_action(action, &mut out),

            AppAction::StartWorkflow { .. }
            | AppAction::ShowWorkflow(_)
            | AppAction::PauseWorkflow(_)
            | AppAction::ContinueWorkflow(_)
            | AppAction::RaiseWorkflowCap { .. }
            | AppAction::FinalizeWorkflow(_)
            | AppAction::CleanUpWorkflow(_)
            | AppAction::HandOffWorkflow { .. }
            | AppAction::UserFeedback { .. }
            | AppAction::ObjectWorkflow { .. }
            | AppAction::RemoveWorkflow(_)
            | AppAction::SetWorkflowRoundCap(_)
            | AppAction::SetWorkflowDefinitions(_)
            | AppAction::WorkflowCloned { .. }
            | AppAction::RoundFileProbed { .. }
            | AppAction::RoundSnapshotted { .. }
            | AppAction::RoundFilesRemoved { .. } => self.workflow_action(action, now, &mut out),

            AppAction::AddProject { name, root } => {
                let space = self.add_project_space();
                self.add_project(name, root, space, now, &mut out);
            }
            AppAction::AddProjectTo { name, root, space } => {
                if self.space(space).is_some() {
                    self.add_project(name, root, space, now, &mut out);
                } else {
                    self.error("a project goes into a workspace of its own");
                }
            }
            AppAction::RemoveProject(id) => self.remove_project(id, now, &mut out),

            AppAction::NewSession { .. }
            | AppAction::SetOutputs(..)
            | AppAction::ArtifactsFound { .. }
            | AppAction::RenameSession(..)
            | AppAction::SetSessionNotes(..)
            | AppAction::DismissAsk(_)
            | AppAction::AnswerAsk { .. }
            | AppAction::SetAutostart(..)
            | AppAction::MoveCard { .. }
            | AppAction::ReturnToSession(_)
            | AppAction::SendInput { .. }
            | AppAction::SendMessage { .. }
            | AppAction::InputTyped { .. }
            | AppAction::Interrupt(_)
            | AppAction::KillSession(_)
            | AppAction::RemoveSession(_)
            | AppAction::UndoRemove(_)
            | AppAction::RestartSession(_)
            | AppAction::CloneSession { .. }
            | AppAction::TranscriptCloned { .. }
            | AppAction::TranscriptClonedInto { .. }
            | AppAction::DiscardTo { .. }
            | AppAction::UndoDiscard(_)
            | AppAction::TranscriptDiscarded { .. }
            | AppAction::LaunchPrepared { .. }
            | AppAction::Spawned { .. }
            | AppAction::Attached { .. }
            | AppAction::TranscriptChecked { .. }
            | AppAction::Discovered { .. } => self.session_action(action, now, &mut out),

            AppAction::Events(events) => self.apply_events(events, now, &mut out),
            AppAction::Control { op, action } => self.control(op, action, now, &mut out),
            AppAction::DispatchConfigured { .. }
            | AppAction::DispatchStatus(_)
            | AppAction::ShowDispatch
            | AppAction::ShowTicket(_)
            | AppAction::DispatchDecide { .. }
            | AppAction::DispatchReadArtifact { .. }
            | AppAction::DispatchReadEvents { .. }
            | AppAction::DispatchReadTicket { .. }
            | AppAction::DispatchReadUsage { .. }
            | AppAction::DispatchResume(_)
            | AppAction::DispatchBody(_)
            | AppAction::DispatchSupervisorFresh(_)
            | AppAction::DispatchClose(_)
            | AppAction::DispatchWorktrees { .. }
            | AppAction::DispatchReplied { .. }
            | AppAction::OpenDispatchConsole
            | AppAction::DispatchConsole(_)
            | AppAction::DispatchRunnerStart
            | AppAction::DispatchRunnerStop
            | AppAction::DispatchBuildOnDisk(_)
            | AppAction::DispatchRunnerRestart
            | AppAction::PopOutDispatch
            | AppAction::CloseDispatchWindow
            | AppAction::DispatchWindowMoved(_) => self.dispatch_action(action, now, &mut out),
            AppAction::ReadFileDiff { .. } | AppAction::FileDiffRead { .. } => {
                self.diff_action(action, &mut out);
            }
        }
        self.remember_view(&mut out);
        self.prune_working_set(&mut out);
        self.refresh_rule_members(now.wall);
        self.sync_owed_offers(&mut out);
        self.finish(out)
    }

    /// The session records' transitions, split out of `dispatch` for length.
    #[allow(clippy::too_many_lines)] // one arm per session action
    pub(super) fn session_action(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        match action {
            AppAction::NewSession {
                project,
                name,
                kind,
                cwd,
                launch,
                outputs,
            } => {
                self.new_session(project, name, kind, cwd, launch, outputs, now, out);
            }
            AppAction::SetOutputs(id, outputs) => {
                self.edit_session(id, out, |s| s.outputs = outputs);
            }
            AppAction::ArtifactsFound { id, n, paths } => self.edit_session(id, out, |s| {
                if let Some(run) = s.runs.iter_mut().find(|r| r.n == n) {
                    run.artifacts = paths;
                }
            }),
            AppAction::RenameSession(id, name) => {
                self.edit_session(id, out, |s| s.name = name);
            }
            AppAction::SetSessionNotes(id, notes) => {
                self.edit_session(id, out, |s| s.notes = notes);
            }
            AppAction::DismissAsk(id) => {
                self.edit_session(id, out, |s| s.asking = None);
            }
            AppAction::AnswerAsk { id, at, answer } => {
                self.answer_ask(id, at, &answer, now, out);
            }
            AppAction::SetAutostart(id, on) => {
                self.edit_session(id, out, |s| s.autostart = on);
            }
            AppAction::MoveCard { id, order, group } => self.edit_session(id, out, |s| {
                s.layout.order = order;
                s.layout.group = group;
            }),
            AppAction::ReturnToSession(id) => self.return_to_session(id, now, out),
            AppAction::SendInput { id, text } => {
                self.send_to_pane(id, out, |host| Effect::SendInput { host, text });
            }
            AppAction::SendMessage { id, text, from } => {
                // The editor emptied itself when it queued the text, so a
                // send that finds no pane hands the text back.
                if from == Composer::Editor
                    && (self.host_restarting()
                        || self.running_host(id).is_none()
                        || self.at_auto_mode_dialog(id))
                {
                    self.primed.push((id, text.clone()));
                }
                self.send_to_pane(id, out, |host| Effect::SendMessage {
                    id,
                    host,
                    text,
                    from,
                });
            }
            AppAction::InputTyped { id } => {
                if self.session(id).is_some() {
                    self.mark_typed(id, now.wall, false);
                }
            }
            AppAction::Interrupt(id) => self.aim_at_pane(id, out, |host| Effect::SendKeys {
                host,
                bytes: ESCAPE.to_vec(),
            }),
            AppAction::KillSession(id) => self.kill_pane(id, out),
            AppAction::RemoveSession(id) => self.trash_session(id, now),
            AppAction::UndoRemove(id) => self.undo_remove(id, out),
            AppAction::RestartSession(id) => self.restart_session(id, now, out),
            AppAction::CloneSession { id, before, prompt } => {
                self.clone_session(id, before, prompt, out);
            }
            AppAction::TranscriptCloned {
                source,
                prompt,
                result,
            } => self.transcript_cloned(source, prompt, result, now, out),
            AppAction::TranscriptClonedInto {
                target,
                prompt,
                result,
            } => self.transcript_cloned_into(target, prompt, result, now, out),
            AppAction::DiscardTo { id, before, prompt } => {
                self.discard_to(id, before, prompt, out);
            }
            AppAction::TranscriptDiscarded {
                id,
                before,
                prompt,
                result,
            } => self.transcript_discarded(id, before, prompt, result, now, out),
            AppAction::UndoDiscard(id) => self.undo_discard(id, now, out),
            AppAction::LaunchPrepared { id, result } => {
                self.launch_prepared(id, result, now, out);
            }
            AppAction::Spawned { id, result } => self.spawned(id, result, now, out),
            AppAction::Attached { id, result } => {
                if let Err(e) = result {
                    let name = self.session_name(id);
                    self.error(format!("could not attach to {name}: {e}"));
                }
            }
            AppAction::TranscriptChecked { id, exists } => {
                self.transcript_checked(id, exists, now, out);
            }
            AppAction::Discovered { id, result } => self.discovered(id, result, now, out),
            _ => unreachable!("not a session action"),
        }
    }

    /// The working sets' transitions, split out of `dispatch` for length.
    fn working_set_action(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        match action {
            AppAction::ShowWorkingSet(id) => {
                if self.working_set(id).is_some() {
                    self.show(View::WorkingSet(id), now, out);
                }
            }
            AppAction::AddToWorkingSet {
                set,
                target,
                columns,
            } => self.add_to_working_set(set, target, columns, out),
            AppAction::RemoveFromWorkingSet { set, target } => {
                self.update_set(out, set, |s| s.items.retain(|i| i.target != target));
            }
            AppAction::PlacePin { set, target, rect } => {
                let rect = grid::clamp(rect);
                self.update_set(out, set, |s| {
                    if s.rule.is_none()
                        && grid::fits(&s.items, &target, rect)
                        && let Some(item) = s.items.iter_mut().find(|i| i.target == target)
                    {
                        item.rect = rect;
                    }
                });
            }
            AppAction::NewWorkingSet {
                name,
                clone_of,
                with,
                columns,
            } => self.new_working_set(name, clone_of, with, columns, now, out),
            AppAction::RenameWorkingSet { set, name } => {
                let name = name.trim().to_owned();
                if !name.is_empty() {
                    self.update_set(out, set, |s| s.name = name);
                }
            }
            AppAction::DeleteWorkingSet(id) => {
                self.update_views(out, |v| v.sets.retain(|s| s.id != id));
                self.view_stack
                    .retain(|v| !matches!(v, View::WorkingSet(s) if *s == id));
            }
            AppAction::NewRuleSet { name, rule } => {
                self.new_rule_set(name, rule, now, out);
            }
            AppAction::SetRuleHours { set, hours } => {
                let hours = clamp_hours(hours);
                self.update_set(out, set, |s| {
                    if let Some(SetRule::Recent { hours: h, .. }) = &mut s.rule {
                        *h = hours;
                    }
                });
            }
            AppAction::SetRuleShowUnattended { set, show } => {
                self.update_set(out, set, |s| {
                    if let Some(SetRule::Recent {
                        show_unattended, ..
                    }) = &mut s.rule
                    {
                        *show_unattended = show;
                    }
                });
            }
            AppAction::SetRuleKindShown { set, kind, show } => {
                self.update_set(out, set, |s| {
                    if let Some(SetRule::Recent { hidden, .. }) = &mut s.rule {
                        hidden.set(kind, !show);
                    }
                });
            }
            AppAction::SetRuleRunningOnly { set, on } => {
                self.update_set(out, set, |s| {
                    if s.rule.is_some() {
                        s.running_only = on;
                    }
                });
            }
            AppAction::SetRuleCardScale { set, scale } => {
                let scale = clamp_scale(scale);
                self.update_set(out, set, |s| {
                    if s.rule.is_some() {
                        s.card_scale = scale;
                    }
                });
            }
            AppAction::DismissFromSet { set, record } => {
                self.dismiss_from_set(set, record, out);
            }
            AppAction::KillAndDismiss { set, record } => {
                // The dismissal is stamped before the end arrives;
                // `carry_dismissals` moves it up to the end when it does.
                self.dismiss_from_set(set, record, out);
                self.kill_pane(record, out);
            }
            _ => unreachable!("routed by `dispatch`"),
        }
    }

    /// Kill a session's pane, if it has one. Every kill of a session
    /// goes through here, so a step added to killing reaches them all.
    pub(super) fn kill_pane(&mut self, id: RecordId, out: &mut Out) {
        self.keep_last_output(id, out);
        if let Some(status) = self.host_status(id) {
            out.push(Effect::Kill(status.id.clone()));
        }
    }

    /// Raise `last_seen` to the pane's last output before the pane goes.
    /// A killed session or a dead server leaves no status behind, and
    /// without this a shell typed into a minute ago would fall back to
    /// its launch in `last_active` and leave every rule set at once.
    pub(super) fn keep_last_output(&mut self, id: RecordId, out: &mut Out) {
        let Some(output) = self.host_status(id).and_then(|h| h.last_activity) else {
            return;
        };
        if self.session(id).is_some_and(|s| s.last_seen < output) {
            self.edit_session(id, out, |s| s.last_seen = output);
        }
    }

    /// Change the views and save them if anything changed. A read-only
    /// instance changes nothing.
    pub(super) fn update_views(&mut self, out: &mut Out, change: impl FnOnce(&mut Views)) {
        let mut next = self.views.clone();
        change(&mut next);
        if next != self.views {
            self.views = next;
            if !self.read_only {
                out.push(Effect::SaveViews(self.views.clone()));
            }
        }
    }

    /// Change one working set by id; an unknown id changes nothing.
    pub(super) fn update_set(
        &mut self,
        out: &mut Out,
        id: SetId,
        change: impl FnOnce(&mut WorkingSet),
    ) {
        self.update_views(out, |v| {
            if let Some(set) = v.sets.iter_mut().find(|s| s.id == id) {
                change(set);
            }
        });
    }

    /// `target`'s card, placed on `set` in the first free spot, if it
    /// exists and is not there already. A rule set takes no pins: its
    /// cards are the rule's. An active document card goes only on a set
    /// the user made: a set the control port made is redrawn by its
    /// `set.sync`, which would not know the card.
    fn place_new(&self, set: &mut WorkingSet, target: PinTarget, columns: u32) {
        if set.rule.is_some()
            || (target == PinTarget::ActiveDocument && set.op.is_some())
            || !self.target_in(&target, set.space)
            || set.items.iter().any(|i| i.target == target)
        {
            return;
        }
        let kind = match &target {
            PinTarget::Session(id) => self.session(*id).map(|s| s.kind),
            PinTarget::File(..) | PinTarget::ActiveDocument => None,
            // Only a standing agent's own card offers its items.
            PinTarget::StandingItems(name) => {
                if self.standing_named(name).is_none() {
                    return;
                }
                None
            }
        };
        let (w, h) = grid::default_size(&target, kind);
        let rect = grid::first_free(&set.items, w, h, columns);
        set.items.push(PinnedItem { target, rect });
    }

    fn add_to_working_set(&mut self, id: SetId, target: PinTarget, columns: u32, out: &mut Out) {
        let Some(mut set) = self.working_set(id).cloned() else {
            return;
        };
        self.place_new(&mut set, target, columns);
        self.update_set(out, id, |s| *s = set);
    }

    fn new_working_set(
        &mut self,
        name: Option<String>,
        clone_of: Option<SetId>,
        with: Option<PinTarget>,
        columns: u32,
        now: Clock,
        out: &mut Out,
    ) {
        let source = clone_of.and_then(|id| self.working_set(id).cloned());
        let name = name
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .or_else(|| source.as_ref().map(|s| format!("{} copy", s.name)))
            .unwrap_or_else(|| match self.visible_working_sets().count() {
                0 => "Working Set".to_owned(),
                n => format!("Working Set {}", n + 1),
            });
        let mut set = WorkingSet::named(name);
        set.space = self.settings.space;
        if let Some(source) = source {
            set.items = source.items;
            set.rule = source.rule;
            set.dismissed = source.dismissed;
            set.running_only = source.running_only;
            set.card_scale = source.card_scale;
        }
        if let Some(target) = with {
            self.place_new(&mut set, target, columns);
        }
        let id = set.id;
        self.update_views(out, |v| v.sets.push(set));
        self.show(View::WorkingSet(id), now, out);
    }

    fn new_rule_set(&mut self, name: Option<String>, mut rule: SetRule, now: Clock, out: &mut Out) {
        let name = name
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                match self
                    .visible_working_sets()
                    .filter(|s| s.rule.is_some())
                    .count()
                {
                    0 => "Recent sessions".to_owned(),
                    n => format!("Recent sessions {}", n + 1),
                }
            });
        // Only the hours are clamped; the filters come as asked.
        let SetRule::Recent { hours, .. } = &mut rule;
        *hours = clamp_hours(*hours);
        let mut set = WorkingSet::named(name);
        set.space = self.settings.space;
        set.rule = Some(rule);
        let id = set.id;
        self.update_views(out, |v| v.sets.push(set));
        self.show(View::WorkingSet(id), now, out);
    }

    /// Stamp the session's activity as of now on the set, replacing any
    /// earlier dismissal of it, so it stays off until it does something.
    fn dismiss_from_set(&mut self, set: SetId, record: RecordId, out: &mut Out) {
        let Some(at) = self.last_active(record) else {
            return;
        };
        self.update_set(out, set, |s| {
            if s.rule.is_some() {
                s.dismissed.retain(|d| d.record != record);
                s.dismissed.push(Dismissal { record, at });
            }
        });
    }

    /// When `id` last did something, for rule sets: the latest of its
    /// hook events, its launch, and its pane's last output. A pane counts
    /// through what it prints, not by being alive, or an idle shell would
    /// never leave a set. A dead pane counts too: tmux keeps its last
    /// output time, and without it a service that printed a minute ago
    /// and then crashed would fall back to its launch and leave the set
    /// the moment it stops. A pane that is gone altogether (killed, or
    /// the server died) has no status, and its last output lives on in
    /// `last_seen`, where `keep_last_output` put it before the pane
    /// went. `None` for an unknown id.
    #[must_use]
    pub fn last_active(&self, id: RecordId) -> Option<SystemTime> {
        let s = self.session(id)?;
        let output = self.host_status(id).and_then(|h| h.last_activity);
        // `last_seen` already moves with every event and holds a vanished
        // pane's last output; the other two are named so the intent
        // reads here.
        [Some(s.last_seen), s.last_event_at, s.last_stop_at, output]
            .into_iter()
            .flatten()
            .max()
    }

    /// Work out every rule set's members again as of `now`.
    pub(super) fn refresh_rule_members(&mut self, now: SystemTime) {
        let mut members = HashMap::new();
        let mut tallies = HashMap::new();
        for set in &self.views.sets {
            let Some(rule) = set.rule else { continue };
            let (ids, tally) = self.members_at(set, rule, now);
            members.insert(set.id, ids);
            tallies.insert(set.id, tally);
        }
        self.rule_members = members;
        self.rule_tallies = tallies;
    }

    /// The sessions `rule` chooses for `set` at `now`, newest first,
    /// ties by id so the order holds from tick to tick, and what its
    /// filters saw on the way.
    fn members_at(
        &self,
        set: &WorkingSet,
        rule: SetRule,
        now: SystemTime,
    ) -> (Vec<RecordId>, RuleTally) {
        let SetRule::Recent {
            hours,
            show_unattended,
            hidden,
        } = rule;
        let since = now
            .checked_sub(Duration::from_secs(u64::from(hours) * 3600))
            .unwrap_or(UNIX_EPOCH);
        let mut tally = RuleTally::default();
        let mut members: Vec<(SystemTime, RecordId)> = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter_map(|s| Some((self.last_active(s.id)?, s)))
            .filter(|(at, s)| {
                *at > since
                    && !set
                        .dismissed
                        .iter()
                        .any(|d| d.record == s.id && *at <= d.at)
                    && self.target_in(&PinTarget::Session(s.id), set.space)
                    && (!set.running_only || self.is_running(s.id))
            })
            .filter(|(_, s)| {
                // The runner's record predates the mark; its stored id
                // names it without guessing.
                let unattended = s.dispatch_role == Some(DispatchRole::Unattended)
                    || self.settings.dispatch_runner == Some(s.id);
                if unattended && !show_unattended {
                    tally.unattended_hidden += 1;
                    return false;
                }
                let group = KindGroup::of(s.kind);
                tally.add(group);
                !hidden.hides(group)
            })
            .map(|(at, s)| (at, s.id))
            .collect();
        members.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        (members.into_iter().map(|(_, id)| id).collect(), tally)
    }

    /// What `set`'s filters saw as of the last action; all zero for a
    /// hand set.
    #[must_use]
    pub fn rule_tally(&self, set: SetId) -> RuleTally {
        self.rule_tallies.get(&set).copied().unwrap_or_default()
    }

    /// How many cards `set` shows: its pins, or its rule's members.
    #[must_use]
    pub fn set_card_count(&self, set: &WorkingSet) -> usize {
        match set.rule {
            Some(_) => self.rule_members(set.id).len(),
            None => set.items.len(),
        }
    }

    /// How many grid units wide the core lays a rule set out for the
    /// keys and the controller: the view's width once a frame has said
    /// it, [`RULE_COLUMNS`] before.
    #[must_use]
    pub fn view_columns(&self) -> u32 {
        self.view_columns.unwrap_or(RULE_COLUMNS)
    }

    /// A rule set's members as of the last action; empty for a hand set.
    #[must_use]
    pub fn rule_members(&self, set: SetId) -> &[RecordId] {
        self.rule_members.get(&set).map_or(&[], Vec::as_slice)
    }

    /// The cards of `set` as drawn: its pins for a hand set, its members
    /// laid out in order at the set's card scale for a rule set. `Cow`
    /// lends the hand set's own list and hands over a new one for a rule
    /// set.
    #[must_use]
    pub fn set_cards<'a>(&'a self, set: &'a WorkingSet, columns: u32) -> Cow<'a, [PinnedItem]> {
        if set.rule.is_none() {
            return Cow::Borrowed(&set.items);
        }
        let members = self.rule_members(set.id);
        let (w, h) = grid::rule_card(set.card_scale);
        let rects = grid::flow(members.len(), w, h, columns);
        Cow::Owned(
            members
                .iter()
                .zip(rects)
                .map(|(id, rect)| PinnedItem {
                    target: PinTarget::Session(*id),
                    rect,
                })
                .collect(),
        )
    }

    /// Drop working-set cards whose session or project is gone, after
    /// whatever action removed it (or the load that found it missing),
    /// and cards whose project is no longer in the set's space: a set
    /// shows only its own space.
    ///
    /// Dismissals go with their record, not its space: a session whose
    /// project moves out and back keeps its dismissal.
    fn prune_working_set(&mut self, out: &mut Out) {
        let stale = self.views.sets.iter().any(|s| {
            s.items.iter().any(|i| !self.target_in(&i.target, s.space))
                || s.dismissed.iter().any(|d| self.session(d.record).is_none())
                || s.panes.iter().any(|p| !self.keeps_panes(s, &p.card))
        }) || self
            .views
            .session_panes
            .iter()
            .any(|p| !self.keeps_session_panes(&p.card));
        if !stale {
            return;
        }
        let mut next = self.views.clone();
        for set in &mut next.sets {
            let space = set.space;
            set.items.retain(|i| self.target_in(&i.target, space));
            set.dismissed.retain(|d| self.session(d.record).is_some());
            let keep: Vec<bool> = set
                .panes
                .iter()
                .map(|p| self.keeps_panes(set, &p.card))
                .collect();
            let mut keep = keep.into_iter();
            set.panes.retain(|_| keep.next().unwrap_or(true));
        }
        next.session_panes
            .retain(|p| self.keeps_session_panes(&p.card));
        self.update_views(out, |v| *v = next);
    }

    /// Whether a session view's panes are kept: while its session is.
    fn keeps_session_panes(&self, card: &PinTarget) -> bool {
        matches!(card, PinTarget::Session(id) if self.session(*id).is_some())
    }

    /// Whether `set` keeps the carousel panes of `card`: not once its
    /// session is gone, nor on a hand set once the card is off it. A rule
    /// set keeps a member's panes while it is merely out of the window.
    fn keeps_panes(&self, set: &WorkingSet, card: &PinTarget) -> bool {
        if let PinTarget::Session(id) = card
            && self.session(*id).is_none()
        {
            return false;
        }
        set.rule.is_some() || set.items.iter().any(|i| i.target == *card)
    }

    /// Hand `old`'s pins to `new` in place, at the same rect, on every
    /// hand-placed set whose space `new` belongs to. A set that already
    /// pins `new` just loses `old`'s card. Rule sets and dismissals are
    /// left alone: a rule set holds no pins, and a dismissal belongs to
    /// its own record.
    pub(super) fn take_over_pins(&mut self, old: RecordId, new: RecordId, out: &mut Out) {
        let (old, new) = (PinTarget::Session(old), PinTarget::Session(new));
        let mut next = self.views.clone();
        for set in &mut next.sets {
            if set.rule.is_some() || !self.target_in(&new, set.space) {
                continue;
            }
            if set.items.iter().any(|i| i.target == new) {
                set.items.retain(|i| i.target != old);
            } else if let Some(item) = set.items.iter_mut().find(|i| i.target == old) {
                item.target = new.clone();
            }
        }
        self.update_views(out, |v| *v = next);
    }

    /// The target exists and its project is in `space`, or anywhere
    /// when `space` is the global one.
    pub(super) fn target_in(&self, target: &PinTarget, space: SpaceId) -> bool {
        let project = match target {
            PinTarget::Session(id) => self.session(*id).map(|s| s.project),
            PinTarget::File(pid, _) => Some(*pid),
            // A card whose agent is gone stays: a remade agent under the
            // name finds its items, so the card is not pruned with the
            // record.
            PinTarget::StandingItems(name) => {
                match self.standing_named(name).and_then(|id| self.session(id)) {
                    Some(record) => Some(record.project),
                    None => return true,
                }
            }
            // The card belongs to its set, not to a project: a followed
            // file whose project is gone shows a hint, and the card stays.
            PinTarget::ActiveDocument => return true,
        };
        project
            .and_then(|p| self.project_space(p))
            .is_some_and(|s| space.contains(s))
    }

    /// Keep `settings.last_view` equal to the screen showing, whatever
    /// action moved it (navigation, a project added or removed, a
    /// session deleted), so the next start reopens the same screen.
    fn remember_view(&mut self, out: &mut Out) {
        let saved = self.view().saved();
        self.update_settings(out, |s| s.last_view = saved);
    }

    /// Turns the gathered output into the effect list: the offer files,
    /// then one `Save` per dirty workspace, then the rest. A read-only
    /// instance never writes, so its persistence effects are dropped here.
    fn finish(&self, mut out: Out) -> Vec<Effect> {
        let mut effects = Vec::with_capacity(out.effects.len() + out.dirty.len());
        if self.read_only {
            out.effects.retain(|e| {
                !matches!(
                    e,
                    Effect::Delete(_)
                        | Effect::SaveItems { .. }
                        | Effect::OfferOwed { .. }
                        | Effect::TakeBackOwed { .. }
                        | Effect::DropOwedClaim { .. }
                )
            });
        }
        // The shell dispatches an effect's reply, and runs all that
        // follows from it, before the next effect here. An offer left to
        // its turn could be written after a nested action had typed its
        // lines. These two report nothing, so run first they always write
        // from the newest state; claims go before offers, which write
        // nothing over one.
        let (claims, rest): (Vec<Effect>, Vec<Effect>) = out
            .effects
            .into_iter()
            .partition(|e| matches!(e, Effect::DropOwedClaim { .. }));
        let (offers, rest): (Vec<Effect>, Vec<Effect>) = rest
            .into_iter()
            .partition(|e| matches!(e, Effect::OfferOwed { .. }));
        effects.extend(claims);
        effects.extend(offers);
        // The operations log comes before any save: a record found on disk
        // without its log line would read as never asked for.
        let (logs, rest): (Vec<Effect>, Vec<Effect>) = rest
            .into_iter()
            .partition(|e| matches!(e, Effect::LogOperation { .. }));
        effects.extend(logs);
        if !self.read_only {
            for id in out.dirty {
                if let Some(w) = self.workspace(id) {
                    effects.push(Effect::Save(w.clone()));
                }
            }
        }
        effects.extend(rest);
        effects
    }

    /// The views (sets and spaces) directly, bypassing dispatch. Tests
    /// only.
    #[cfg(test)]
    pub(crate) fn seed_views(&mut self, views: Views) {
        self.views = views;
    }

    /// Set a record's outside waiting reason directly. Tests only; the
    /// control port sets it through its own action.
    #[cfg(test)]
    pub(crate) fn seed_waiting_on(&mut self, id: RecordId, reason: Option<String>) {
        if let Some(s) = self.session_mut(id) {
            s.waiting_on = reason;
        }
    }

    /// Set a record's own ask directly. Tests only; a session sets it
    /// through `session.ask` with its token.
    pub fn seed_asking(&mut self, id: RecordId, ask: Option<super::Ask>) {
        if let Some(s) = self.session_mut(id) {
            s.asking = ask;
        }
    }

    /// Populate state directly, bypassing dispatch. For tests only; the
    /// app itself always goes through `dispatch`.
    pub fn seed(&mut self, workspaces: Vec<Workspace>, host: Vec<HostStatus>) {
        self.workspaces = workspaces;
        self.host = host;
        self.store_loaded = true;
        self.reconciled = true;
    }

    // --- notices and navigation

    pub(super) fn error(&mut self, text: impl Into<String>) {
        self.notices.push(Notice {
            text: text.into(),
            is_error: true,
            expires_at: None,
            space: None,
            undo: None,
        });
    }

    pub(super) fn info(&mut self, text: impl Into<String>, now: Clock) {
        self.notices.push(Notice {
            text: text.into(),
            is_error: false,
            expires_at: Some(now.mono + NOTICE_TTL),
            space: None,
            undo: None,
        });
    }

    /// An error naming something in a project: shown as it is in the
    /// project's space only.
    pub(super) fn error_in(&mut self, project: ProjectId, text: impl Into<String>) {
        let space = self.project_space(project);
        self.error(text);
        if let Some(n) = self.notices.last_mut() {
            n.space = space;
        }
    }

    /// An info notice naming something in a project.
    pub(super) fn info_in(&mut self, project: ProjectId, text: impl Into<String>, now: Clock) {
        let space = self.project_space(project);
        self.info(text, now);
        if let Some(n) = self.notices.last_mut() {
            n.space = space;
        }
    }

    /// An error naming a session, scoped to its project's space.
    pub(super) fn error_about(&mut self, id: RecordId, text: impl Into<String>) {
        match self.session(id).map(|s| s.project) {
            Some(p) => self.error_in(p, text),
            None => self.error(text),
        }
    }

    /// An info notice naming a session, scoped to its project's space.
    pub(super) fn info_about(&mut self, id: RecordId, text: impl Into<String>, now: Clock) {
        match self.session(id).map(|s| s.project) {
            Some(p) => self.info_in(p, text, now),
            None => self.info(text, now),
        }
    }

    fn dismiss_notice(&mut self) {
        if !self.notices.is_empty() {
            self.notices.remove(0);
        }
    }

    /// Once a second: notices age out, the controller's dwell runs,
    /// trashed records past their undo window are removed, and waiting
    /// workflows probe.
    fn tick(&mut self, now: Clock, out: &mut Out) {
        self.expire_notices(now);
        self.update_tick(now, out);
        if self.host_restart_until.is_some_and(|t| t <= now.mono) {
            self.host_restart_until = None;
        }
        if self.env_setup_until.is_some_and(|t| t <= now.mono) {
            self.env_setup_until = None;
        }
        if self.pairing.as_ref().is_some_and(|p| p.until <= now.mono) {
            self.pairing = None;
        }
        self.controller_tick(now, out);
        let expired: Vec<(RecordId, ProjectId)> = self
            .trash
            .iter()
            .filter(|t| t.until <= now.mono)
            .map(|t| (t.record.id, t.project))
            .collect();
        self.trash.retain(|t| t.until > now.mono);
        for (id, project) in expired {
            self.finish_removal(id, project, out);
        }
        self.workflow_tick(now, out);
        self.ticket_pane_tick();
        self.paired_tick(now, out);
    }

    fn expire_notices(&mut self, now: Clock) {
        self.notices
            .retain(|n| n.expires_at.is_none_or(|t| t > now.mono));
    }

    pub(super) fn show(&mut self, view: View, now: Clock, out: &mut Out) {
        // A control command changes nothing the user is looking at.
        if self.quiet_op.is_some() {
            return;
        }
        if let View::Board(id) | View::Document(id, _) = &view {
            let id = *id;
            self.edit_project(id, out, |p| p.last_active = now.wall);
        }
        // Showing something is an explicit step into its space.
        if !self.view_shown_in(self.settings.space, &view)
            && let Some(space) = self.view_space(&view)
        {
            self.update_settings(out, |s| s.space = space);
        }
        // Even the same file shown again comes up at the top; only
        // `show_file_ref` sets a line, after this.
        self.document_line = None;
        if self.view() != view {
            self.view_stack.push(view);
        }
    }

    /// Show the file an agent named, under the project whose root holds
    /// it most closely (so Pin works), else under the session's own.
    fn show_file_ref(
        &mut self,
        record: RecordId,
        path: PathBuf,
        line: Option<u32>,
        now: Clock,
        out: &mut Out,
    ) {
        let Some(own) = self.session(record).map(|s| s.project) else {
            return;
        };
        self.show_file_under(path, line, own, now, out);
    }

    /// A file link clicked on a card of `set`: into the set's active
    /// document card when it has one, else the document view as
    /// [`Self::show_file_ref`] opens it. The owner is the project whose
    /// root holds the file most closely, else the project of the card
    /// the link was on; with neither, nothing.
    fn open_file_link(
        &mut self,
        set: SetId,
        from: &PinTarget,
        path: PathBuf,
        line: Option<u32>,
        now: Clock,
        out: &mut Out,
    ) {
        if super::file_refs::is_dotenv(&path) {
            return;
        }
        let own = match from {
            PinTarget::Session(record) => self.session(*record).map(|s| s.project),
            PinTarget::StandingItems(name) => self
                .standing_record_named(name)
                .and_then(|id| self.session(id))
                .map(|s| s.project),
            PinTarget::File(..) | PinTarget::ActiveDocument => return,
        };
        let Some(project) = self.project_holding(&path).or(own) else {
            return;
        };
        let document = super::model::ActiveDocument {
            project,
            path: path.clone(),
        };
        if self.link_into_pane(super::model::PaneHolder::Set(set), document, line, out) {
            return;
        }
        let has_card = self.working_set(set).is_some_and(|s| {
            s.items
                .iter()
                .any(|i| i.target == PinTarget::ActiveDocument)
        });
        if has_card {
            // The card shows the file from its top: the line a link
            // names is kept only by the document view.
            self.update_set(out, set, |s| {
                s.active_document = Some(super::model::ActiveDocument { project, path });
            });
        } else {
            self.show_file_under(path, line, project, now, out);
        }
    }

    /// A file link in the session view of `holder`, from the text of
    /// session `from`: into a side pane of the view when one can take it,
    /// else the document view as [`Self::show_file_ref`] opens it. The
    /// owner is the project whose root holds the file most closely, else
    /// `from`'s.
    fn open_session_file_link(
        &mut self,
        holder: RecordId,
        from: RecordId,
        path: PathBuf,
        line: Option<u32>,
        now: Clock,
        out: &mut Out,
    ) {
        if super::file_refs::is_dotenv(&path) {
            return;
        }
        let own = self
            .session(from)
            .or_else(|| self.session(holder))
            .map(|s| s.project);
        let Some(project) = self.project_holding(&path).or(own) else {
            return;
        };
        let document = super::model::ActiveDocument {
            project,
            path: path.clone(),
        };
        if self.link_into_pane(
            super::model::PaneHolder::Session(holder),
            document,
            line,
            out,
        ) {
            return;
        }
        self.show_file_under(path, line, project, now, out);
    }

    /// The project whose root holds `path` most closely.
    fn project_holding(&self, path: &Path) -> Option<ProjectId> {
        self.workspaces
            .iter()
            .filter(|w| path.starts_with(&w.project.root))
            .max_by_key(|w| w.project.root.components().count())
            .map(|w| w.project.id)
    }

    /// Show a file at a line, as the ticket page's diff asks: under the
    /// project whose root holds it most closely, else the one whose
    /// record id is `project`, else the active one. With no project at
    /// all, nothing.
    fn show_file_at(
        &mut self,
        path: PathBuf,
        line: u32,
        project: Option<&str>,
        now: Clock,
        out: &mut Out,
    ) {
        // Dispatch names the ticket's project by its record id, the one
        // `project.add` answered with.
        let named = project
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .map(ProjectId)
            .filter(|pid| self.workspaces.iter().any(|w| w.project.id == *pid));
        let Some(fallback) = named.or_else(|| self.active_project()) else {
            return;
        };
        self.show_file_under(path, Some(line), fallback, now, out);
    }

    /// Show `path` in the full document view under the project whose
    /// root holds it most closely (so Pin works), else `fallback`.
    fn show_file_under(
        &mut self,
        path: PathBuf,
        line: Option<u32>,
        fallback: ProjectId,
        now: Clock,
        out: &mut Out,
    ) {
        if self.quiet_op.is_some() {
            return;
        }
        let pid = self.project_holding(&path).unwrap_or(fallback);
        self.show(View::Document(pid, path.clone()), now, out);
        self.line_requests += 1;
        self.document_line = line.map(|l| (path, l, self.line_requests));
    }

    /// The space a view is in; the switchboard is in every space.
    pub(super) fn view_space(&self, view: &View) -> Option<SpaceId> {
        match view {
            View::Switchboard | View::Dispatch | View::Ticket(_) => None,
            View::Board(pid) | View::Document(pid, _) => self.project_space(*pid),
            View::Session(id) => self
                .session(*id)
                .and_then(|s| self.project_space(s.project)),
            View::Workflow(id) => self
                .workflow(*id)
                .and_then(|r| self.project_space(r.project)),
            View::WorkingSet(id) => self.working_set(*id).map(|s| s.space),
        }
    }

    /// Whether `view` belongs on screen while `space` is active. A
    /// working set belongs to exactly one space, global's included; a
    /// page of a project (board, session, workflow) shows anywhere
    /// [`SpaceId::contains`] says its project's space is.
    pub(super) fn view_shown_in(&self, space: SpaceId, view: &View) -> bool {
        match (view, self.view_space(view)) {
            (_, None) => true,
            (View::WorkingSet(_), Some(s)) => s == space,
            (_, Some(s)) => space.contains(s),
        }
    }

    /// Work in a space that exists: the setting changes, and a page of
    /// another space gives way to the switchboard.
    fn enter_space(&mut self, id: SpaceId, out: &mut Out) {
        if self.settings.space != id {
            self.update_settings(out, |s| s.space = id);
        }
        let view = self.view();
        if !self.view_shown_in(id, &view) {
            self.view_stack.push(View::Switchboard);
        }
    }

    /// The spaces' transitions, split out of `dispatch` for length.
    fn space_action(&mut self, action: AppAction, out: &mut Out) {
        match action {
            AppAction::ShowSpace(id) => {
                if id.is_global() || self.space(id).is_some() {
                    self.enter_space(id, out);
                }
            }
            AppAction::NewSpace(name) => {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    return;
                }
                let space = Space {
                    id: SpaceId::new(),
                    name,
                    op: None,
                };
                let id = space.id;
                self.update_views(out, |v| v.spaces.push(space));
                self.enter_space(id, out);
            }
            AppAction::RenameSpace(id, name) => {
                // The global space is no record and has no name to change.
                // It is refused by name, so the rule does not rest on the
                // lookup below happening to miss.
                let name = name.trim().to_owned();
                if !name.is_empty() && !id.is_global() {
                    self.update_views(out, |v| {
                        if let Some(s) = v.spaces.iter_mut().find(|s| s.id == id) {
                            s.name = name;
                        }
                    });
                }
            }
            AppAction::DeleteSpace(id) => {
                if id.is_global() || !self.space_empty(id) || self.views.spaces.len() < 2 {
                    return;
                }
                self.update_views(out, |v| v.spaces.retain(|s| s.id != id));
                if self.settings.space == id {
                    let first = self.views.spaces[0].id;
                    self.update_settings(out, |s| s.space = first);
                }
            }
            AppAction::MoveProjectToSpace(pid, space) => {
                if self.space(space).is_some() {
                    self.edit_project(pid, out, |p| p.space = space);
                    // Its cards leave the sets of the space it left, and
                    // its board, if showing, gives way.
                    self.prune_working_set(out);
                    self.enter_space(self.settings.space, out);
                }
            }
            AppAction::MoveSetToSpace(set, space) => {
                if self.space(space).is_some() && self.set_movable(set) {
                    self.update_set(out, set, |s| s.space = space);
                    self.prune_working_set(out);
                    self.enter_space(self.settings.space, out);
                }
            }
            _ => unreachable!("routed by `dispatch`"),
        }
    }

    // --- projects

    pub(super) fn add_project(
        &mut self,
        name: String,
        root: PathBuf,
        space: SpaceId,
        now: Clock,
        out: &mut Out,
    ) -> ProjectId {
        let id = self.add_project_record(name, root, space, now, out);
        if self.quiet_op.is_none() {
            self.view_stack.push(View::Board(id));
        }
        id
    }

    /// The project's record and its first config read, without
    /// showing it.
    pub(super) fn add_project_record(
        &mut self,
        name: String,
        root: PathBuf,
        space: SpaceId,
        now: Clock,
        out: &mut Out,
    ) -> ProjectId {
        let id = ProjectId::new();
        self.workspaces.push(Workspace::new(Project {
            id,
            name,
            root,
            tags: Vec::new(),
            notes: String::new(),
            pinned: Vec::new(),
            env: ProjectEnv::default(),
            env_sets: Vec::new(),
            shown: Vec::new(),
            created: now.wall,
            last_active: now.wall,
            space,
            op: self.quiet_op.clone(),
        }));
        out.touch(id);
        out.push(super::definitions::read_config(
            id,
            self.workspaces
                .last()
                .map(|w| w.project.root.clone())
                .unwrap_or_default(),
        ));
        id
    }

    /// Drop a project and everything the core remembers about its
    /// sessions: views, flights, and its place in the Codex queue. A
    /// pending discovery for one of its records would otherwise block
    /// every later Codex launch until it expired.
    pub(super) fn remove_project(&mut self, id: ProjectId, now: Clock, out: &mut Out) {
        let Some(pos) = self.workspaces.iter().position(|w| w.project.id == id) else {
            return;
        };
        let workspace = self.workspaces.remove(pos);
        out.push(Effect::Delete(id));
        let gone = |r: RecordId| workspace.sessions.iter().any(|s| s.id == r);
        self.view_stack.retain(|v| match v {
            View::Board(p) | View::Document(p, _) => *p != id,
            View::Session(r) => !gone(*r),
            View::Workflow(w) => !workspace.workflows.iter().any(|r| r.id == *w),
            View::Switchboard | View::WorkingSet(_) | View::Dispatch | View::Ticket(_) => true,
        });
        self.in_flight.retain(|f| !gone(f.id));
        self.codex_queue.retain(|r| !gone(*r));
        self.quiet.retain(|r| !gone(*r));
        self.codex_status.retain(|r, _| !gone(*r));
        self.prompted.retain(|r| !gone(*r));
        self.relayed.retain(|r| !gone(*r));
        self.started.retain(|r| !gone(*r));
        self.answer_typed.retain(|r| !gone(*r));
        self.dialogs.retain(|(r, _)| !gone(*r));
        self.in_hand.retain(|(r, ..)| !gone(*r));
        self.spawned_at.retain(|(r, _)| !gone(*r));
        self.typed.retain(|(r, ..)| !gone(*r));
        self.injected_writes.retain(|(r, _)| !gone(*r));
        self.standing_hashes.retain(|(r, _)| !gone(*r));
        self.turns.retain(|(r, _)| !gone(*r));
        if self.codex_pending.is_some_and(gone) {
            self.codex_pending = None;
        }
        self.advance_codex_queue(now, out);
        self.update_settings(out, |s| s.file_roots.retain(|r| r.project != id));
    }

    /// Lift a record out of its workspace into another's; both are
    /// saved. Nothing happens when the target is missing or the same.
    pub(super) fn move_session(&mut self, id: RecordId, project: ProjectId, out: &mut Out) {
        let Some(from) = self
            .workspaces
            .iter()
            .position(|w| w.sessions.iter().any(|s| s.id == id))
        else {
            self.error("no such session");
            return;
        };
        let Some(to) = self.workspaces.iter().position(|w| w.project.id == project) else {
            self.error("no such project");
            return;
        };
        if from == to {
            return;
        }
        let source = self.workspaces[from].project.id;
        let pos = self.workspaces[from]
            .sessions
            .iter()
            .position(|s| s.id == id)
            .expect("found above");
        let mut record = self.workspaces[from].sessions.remove(pos);
        record.project = project;
        self.workspaces[to].sessions.push(record);
        out.touch(source);
        out.touch(project);
    }

    pub(super) fn edit_project(
        &mut self,
        id: ProjectId,
        out: &mut Out,
        edit: impl FnOnce(&mut Project),
    ) {
        if let Some(w) = self.workspaces.iter_mut().find(|w| w.project.id == id) {
            edit(&mut w.project);
            out.touch(id);
        }
    }

    /// Applies `edit` to a record and marks its workspace for saving.
    pub(super) fn edit_session(
        &mut self,
        id: RecordId,
        out: &mut Out,
        edit: impl FnOnce(&mut SessionRecord),
    ) {
        if let Some(s) = self.session_mut(id) {
            let project = s.project;
            edit(s);
            out.touch(project);
        }
    }

    /// Removing takes the record off its board at once but keeps it,
    /// and its record on disk, until the undo window closes; the toast
    /// offers to put it back.
    pub(super) fn trash_session(&mut self, id: RecordId, now: Clock) {
        let mut taken = None;
        for w in &mut self.workspaces {
            if let Some(pos) = w.sessions.iter().position(|s| s.id == id) {
                taken = Some((w.sessions.remove(pos), w.project.id));
            }
        }
        let Some((record, project)) = taken else {
            return;
        };
        let pins = self
            .views
            .sets
            .iter()
            .flat_map(|s| {
                s.items
                    .iter()
                    .filter(|i| i.target == PinTarget::Session(id))
                    .map(move |i| (s.id, i.clone()))
            })
            .collect();
        let dismissals = self
            .views
            .sets
            .iter()
            .flat_map(|s| {
                s.dismissed
                    .iter()
                    .filter(|d| d.record == id)
                    .map(move |d| (s.id, d.clone()))
            })
            .collect();
        self.view_stack
            .retain(|v| !matches!(v, View::Session(s) if *s == id));
        self.dialogs.retain(|(r, _)| *r != id);
        self.in_hand.retain(|(r, ..)| *r != id);
        self.info_in(project, format!("Removed {}", record.name), now);
        if let Some(n) = self.notices.last_mut() {
            n.expires_at = Some(now.mono + UNDO_WINDOW);
            n.undo = Some(id);
        }
        self.trash.push(Trashed {
            record,
            project,
            pins,
            dismissals,
            until: now.mono + UNDO_WINDOW,
        });
    }

    fn undo_remove(&mut self, id: RecordId, out: &mut Out) {
        let Some(pos) = self.trash.iter().position(|t| t.record.id == id) else {
            return;
        };
        let t = self.trash.remove(pos);
        let Some(w) = self
            .workspaces
            .iter_mut()
            .find(|w| w.project.id == t.project)
        else {
            return;
        };
        w.sessions.push(t.record);
        if !t.pins.is_empty() || !t.dismissals.is_empty() {
            self.update_views(out, |v| {
                for (set, item) in t.pins {
                    if let Some(s) = v.sets.iter_mut().find(|s| s.id == set)
                        && !s.items.iter().any(|i| i.target == item.target)
                    {
                        s.items.push(item);
                    }
                }
                for (set, dismissal) in t.dismissals {
                    if let Some(s) = v.sets.iter_mut().find(|s| s.id == set)
                        && !s.dismissed.iter().any(|d| d.record == dismissal.record)
                    {
                        s.dismissed.push(dismissal);
                    }
                }
            });
        }
        self.notices.retain(|n| n.undo != Some(id));
    }

    /// The records removed within their undo window.
    pub(super) fn trashed_sessions(&self) -> impl Iterator<Item = &SessionRecord> {
        self.trash.iter().map(|t| &t.record)
    }

    /// The undo window closed: the record is dropped for good.
    fn finish_removal(&mut self, id: RecordId, project: ProjectId, out: &mut Out) {
        // A running process is left alone (removing a record is not a
        // kill); only a gone pane's scrollback is dropped with the record.
        if self.host_status(id).is_none() {
            out.push(Effect::Forget(HostId(id.host_name())));
        }
        out.touch(project);
        self.in_flight.retain(|f| f.id != id);
        self.codex_queue.retain(|q| *q != id);
        if self.codex_pending == Some(id) {
            self.codex_pending = None;
        }
        self.view_stack
            .retain(|v| !matches!(v, View::Session(s) if *s == id));
        self.update_settings(out, |s| s.popouts.retain(|p| p.session != id));
    }

    /// A session with a window of its own is shown there, not here.
    pub(super) fn show_session(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        if self.popped_out(id) {
            out.push(Effect::FocusWindow(id));
        } else {
            self.show(View::Session(id), now, out);
        }
    }

    fn set_file_root(&mut self, pid: ProjectId, dir: Option<PathBuf>, out: &mut Out) {
        self.update_settings(out, |s| {
            s.file_roots.retain(|r| r.project != pid);
            let dir = dir.filter(|d| !d.as_os_str().is_empty() && *d != Path::new("."));
            if let Some(dir) = dir {
                s.file_roots.push(FileRoot { project: pid, dir });
            }
        });
    }

    fn popout_moved(&mut self, id: RecordId, frame: WindowFrame, out: &mut Out) {
        self.update_settings(out, |s| {
            if let Some(p) = s.popouts.iter_mut().find(|p| p.session == id) {
                p.frame = Some(frame);
            }
        });
    }

    /// The zoom of windows on the named display, in percent.
    #[must_use]
    pub fn monitor_zoom(&self, monitor: &str) -> u32 {
        self.settings
            .monitor_zoom
            .iter()
            .find(|z| z.monitor == monitor)
            .map_or(100, |z| z.percent)
    }

    /// Where the project's file side starts, relative to its root, when
    /// it has been narrowed.
    #[must_use]
    pub fn file_root(&self, pid: ProjectId) -> Option<&PathBuf> {
        self.settings
            .file_roots
            .iter()
            .find(|r| r.project == pid)
            .map(|r| &r.dir)
    }

    /// Whether the session has a window of its own.
    #[must_use]
    pub fn popped_out(&self, id: RecordId) -> bool {
        self.settings.popouts.iter().any(|p| p.session == id)
    }

    /// The session gets a window; if it was the main window's page,
    /// that goes back to what was before, so the page is in one place.
    pub(super) fn pop_out(&mut self, id: RecordId, out: &mut Out) {
        if self.session(id).is_none() {
            return;
        }
        if self.popped_out(id) {
            out.push(Effect::FocusWindow(id));
            return;
        }
        self.update_settings(out, |s| {
            s.popouts.push(Popout {
                session: id,
                frame: None,
            });
        });
        while self.view() == View::Session(id) {
            self.view_stack.pop();
        }
    }

    /// Windows of sessions that no longer exist are forgotten.
    pub(super) fn prune_popouts(&mut self, out: &mut Out) {
        let gone: Vec<RecordId> = self
            .settings
            .popouts
            .iter()
            .map(|p| p.session)
            .filter(|id| self.session(*id).is_none())
            .collect();
        if !gone.is_empty() {
            self.update_settings(out, |s| s.popouts.retain(|p| !gone.contains(&p.session)));
        }
    }

    pub(super) fn session_mut(&mut self, id: RecordId) -> Option<&mut SessionRecord> {
        self.workspaces
            .iter_mut()
            .flat_map(|w| &mut w.sessions)
            .find(|s| s.id == id)
    }

    /// The record's name for notices, falling back to the host name.
    pub(super) fn session_name(&self, id: RecordId) -> String {
        self.session(id)
            .map_or_else(|| id.host_name(), |s| s.name.clone())
    }

    /// Show `view` directly, bypassing dispatch. UI tests only.
    pub fn seed_view(&mut self, view: View) {
        self.view_stack.push(view);
    }

    /// Set the bottom-bar state directly, bypassing dispatch. UI tests only.
    pub fn seed_status(
        &mut self,
        notice: Option<Notice>,
        host_error: Option<String>,
        read_only: bool,
    ) {
        self.notices = notice.into_iter().collect();
        self.host_error = host_error;
        self.read_only = read_only;
    }

    // --- read model for the UI

    #[must_use]
    pub fn view(&self) -> View {
        self.view_stack.last().cloned().unwrap_or(View::Switchboard)
    }
    #[must_use]
    pub fn workspaces(&self) -> &[Workspace] {
        &self.workspaces
    }
    /// Workspaces most recently active first, for the switcher.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn workspaces_by_recency(&self) -> Vec<&Workspace> {
        let mut all: Vec<&Workspace> = self.workspaces.iter().collect();
        all.sort_by_key(|w| std::cmp::Reverse(w.project.last_active));
        all
    }
    #[must_use]
    pub fn workspace(&self, id: ProjectId) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.project.id == id)
    }
    /// The line the document view should scroll to, if any: the file,
    /// the line (from 1), and the request number, which changes on every
    /// request even for the same file and line.
    #[must_use]
    pub fn document_line(&self) -> Option<(&Path, u32, u64)> {
        self.document_line
            .as_ref()
            .map(|(p, l, n)| (p.as_path(), *l, *n))
    }
    #[must_use]
    pub fn session(&self, id: RecordId) -> Option<&SessionRecord> {
        self.workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| s.id == id)
    }
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }
    /// Until when environment setup is unlocked, while it is; `Tick`
    /// clears it once it has passed.
    #[must_use]
    pub fn env_setup_until(&self) -> Option<Duration> {
        self.env_setup_until
    }
    /// Until when the control port's `host.restart` is accepted.
    #[must_use]
    pub fn host_restart_until(&self) -> Option<Duration> {
        self.host_restart_until
    }
    /// Whether a restart of the tmux server is under way.
    #[must_use]
    pub fn host_restarting(&self) -> bool {
        self.host_restarting.is_some()
    }
    /// Every environment set for `env.sets`: plain values included,
    /// secret ones never.
    #[must_use]
    pub fn env_set_views(&self) -> Vec<switchboard_control::EnvSetView> {
        self.settings
            .env_sets
            .iter()
            .map(|set| switchboard_control::EnvSetView {
                name: set.name.clone(),
                vars: set
                    .vars
                    .iter()
                    .map(|v| switchboard_control::EnvVarView {
                        name: v.name.clone(),
                        value: if v.secret {
                            String::new()
                        } else {
                            v.value.clone()
                        },
                        secret: v.secret,
                    })
                    .collect(),
                aws: set.aws.as_ref().map(crate::core::control::aws_view),
            })
            .collect()
    }

    /// The set names granted to the Dispatch runner's record, for
    /// `env.runner`; `None` when there is no runner record. Names only.
    #[must_use]
    pub fn runner_env_sets(&self) -> Option<Vec<String>> {
        let id = self.settings.dispatch_runner?;
        self.session(id).map(|r| r.env_sets.clone())
    }

    /// The user-arranged views as loaded and changed since.
    #[must_use]
    pub fn views(&self) -> &Views {
        &self.views
    }
    /// Every working set, in the user's order.
    #[must_use]
    pub fn working_sets(&self) -> &[WorkingSet] {
        &self.views.sets
    }
    /// One working set: its cards and where they sit.
    #[must_use]
    pub fn working_set(&self, id: SetId) -> Option<&WorkingSet> {
        self.views.sets.iter().find(|s| s.id == id)
    }
    /// The sessions on a working set, for the card refreshes: a rule
    /// set's members, or a hand set's session cards.
    #[must_use]
    pub fn working_set_sessions(&self, id: SetId) -> Vec<RecordId> {
        if self.working_set(id).is_some_and(|s| s.rule.is_some()) {
            return self.rule_members(id).to_vec();
        }
        self.working_set(id)
            .map(|s| {
                s.items
                    .iter()
                    .filter_map(|i| match &i.target {
                        PinTarget::Session(id) => Some(*id),
                        PinTarget::File(..)
                        | PinTarget::StandingItems(_)
                        | PinTarget::ActiveDocument => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    /// The hand sets holding `target`; a rule set holds no pins.
    #[must_use]
    pub fn sets_holding(&self, target: &PinTarget) -> Vec<SetId> {
        self.views
            .sets
            .iter()
            .filter(|s| s.items.iter().any(|i| i.target == *target))
            .map(|s| s.id)
            .collect()
    }

    /// The project last shown (most recent `last_active`); the one
    /// exclusive mode keeps visible.
    #[must_use]
    pub fn active_project(&self) -> Option<ProjectId> {
        self.workspaces
            .iter()
            .map(|w| &w.project)
            .max_by_key(|p| p.last_active)
            .map(|p| p.id)
    }

    /// Whether the UI may show this project at all: it is in the space
    /// being worked in, or the global space is.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn project_visible(&self, id: ProjectId) -> bool {
        self.project_space(id)
            .is_some_and(|s| self.settings.space.contains(s))
    }

    /// Workspaces the UI may show, in stored order: the active space's,
    /// or every one in the global space.
    pub fn visible_workspaces(&self) -> impl Iterator<Item = &Workspace> {
        self.workspaces
            .iter()
            .filter(|w| self.settings.space.contains(w.project.space))
    }

    /// Whether the space menu offers the global space. With one space
    /// and no global set it is that space over again, so it is left out,
    /// unless it is where the user already is or the only way to reach
    /// a project whose space this build does not list.
    #[must_use]
    pub fn global_space_offered(&self) -> bool {
        self.settings.space.is_global()
            || self.views.spaces.len() > 1
            || self.views.sets.iter().any(|s| s.space.is_global())
            || self.views.schema_version > super::model::VIEWS_SCHEMA_VERSION
            || self
                .workspaces
                .iter()
                .any(|w| self.space(w.project.space).is_none())
    }

    /// The space `AddProject` puts a project in: the active one, or in
    /// the global space, which holds no project, the first listed. The
    /// add dialog preselects it.
    #[must_use]
    pub fn add_project_space(&self) -> SpaceId {
        match self.settings.space {
            SpaceId::GLOBAL => self.views.spaces.first().map_or(SpaceId::DEFAULT, |s| s.id),
            space => space,
        }
    }

    /// Whether the switcher searches every space: when asked to, or
    /// always in the global space, which already sees everything.
    #[must_use]
    pub fn switcher_covers_all(&self, all_spaces: bool) -> bool {
        all_spaces || self.settings.space.is_global()
    }

    /// Whether the switcher offers to search every space: only where it
    /// does not already, and there is another space to search.
    #[must_use]
    pub fn switcher_offers_all(&self) -> bool {
        !self.settings.space.is_global() && self.views.spaces.len() > 1
    }

    /// Visible projects in the rail's order, which Cmd+1..9 count: most
    /// recently active first, and in the global space grouped by space
    /// in the user's order of spaces, so the digits count the list as
    /// drawn.
    #[must_use]
    pub fn projects_in_rail_order(&self) -> Vec<&Project> {
        let mut projects: Vec<_> = self.visible_workspaces().map(|w| &w.project).collect();
        if self.settings.space.is_global() {
            // Spaces this build does not list (views from a newer one)
            // share one group after the listed ones.
            let rank = |space: SpaceId| {
                self.views
                    .spaces
                    .iter()
                    .position(|s| s.id == space)
                    .unwrap_or(usize::MAX)
            };
            projects.sort_by_key(|p| (rank(p.space), std::cmp::Reverse(p.last_active)));
        } else {
            projects.sort_by_key(|p| std::cmp::Reverse(p.last_active));
        }
        projects
    }

    /// [`Self::projects_in_rail_order`] cut where the space changes: in
    /// the global space one group per listed space, then one `None`
    /// group for every space this build does not list. Outside global
    /// it is a single group. The rail draws a kicker per group, and the
    /// digits count across the groups, so both read the one order.
    #[must_use]
    pub fn projects_in_rail_groups(&self) -> Vec<(Option<&Space>, Vec<&Project>)> {
        let mut groups: Vec<(Option<&Space>, Vec<&Project>)> = Vec::new();
        for project in self.projects_in_rail_order() {
            let space = self.space(project.space);
            match groups.last_mut() {
                Some((last, projects)) if last.map(|s| s.id) == space.map(|s| s.id) => {
                    projects.push(project);
                }
                _ => groups.push((space, vec![project])),
            }
        }
        groups
    }

    /// The working sets of the active space, in the user's order. The
    /// global space lists only its own sets, not every space's.
    pub fn visible_working_sets(&self) -> impl Iterator<Item = &WorkingSet> {
        self.views
            .sets
            .iter()
            .filter(|s| s.space == self.settings.space)
    }

    /// The working sets of the active space as the rail lists them: rule
    /// sets first, then hand sets, each group in record order.
    #[must_use]
    pub fn working_sets_in_rail_order(&self) -> Vec<&WorkingSet> {
        let mut sets: Vec<_> = self.visible_working_sets().collect();
        sets.sort_by_key(|s| s.rule.is_none());
        sets
    }

    // --- spaces

    /// Every space, in the user's order.
    #[must_use]
    pub fn spaces(&self) -> &[Space] {
        &self.views.spaces
    }
    #[must_use]
    pub fn space(&self, id: SpaceId) -> Option<&Space> {
        self.views.spaces.iter().find(|s| s.id == id)
    }
    /// The space being worked in.
    #[must_use]
    pub fn active_space(&self) -> SpaceId {
        self.settings.space
    }
    /// The space a new project lands in when its maker names none: the
    /// one being worked in, or the first real space while the view is
    /// the global one. `None` when only the global space exists.
    #[must_use]
    pub fn default_project_space(&self) -> Option<SpaceId> {
        let active = self.active_space();
        if active.is_global() {
            self.spaces()
                .iter()
                .map(|s| s.id)
                .find(|id| !id.is_global())
        } else {
            Some(active)
        }
    }
    #[must_use]
    pub fn project_space(&self, id: ProjectId) -> Option<SpaceId> {
        self.workspace(id).map(|w| w.project.space)
    }
    /// A space with no project and no working set in it.
    #[must_use]
    pub fn space_empty(&self, id: SpaceId) -> bool {
        !self.workspaces.iter().any(|w| w.project.space == id)
            && !self.views.sets.iter().any(|s| s.space == id)
    }
    /// Sessions waiting on the user in one space (every space, for the
    /// global one): the switcher's count per space, a number and nothing
    /// more. Dispatch's decisions keep their own count.
    #[must_use]
    pub fn waiting_count_in(&self, space: SpaceId) -> usize {
        self.workspaces
            .iter()
            .filter(|w| space.contains(w.project.space))
            .flat_map(|w| &w.sessions)
            .filter(|s| self.counts_as_waiting(s.id))
            .count()
    }

    pub(super) fn codex_reason(&self, id: RecordId) -> Option<&'static str> {
        self.codex_status.get(&id)?.reason()
    }

    /// Whether a session adds to the waiting counts. A session that
    /// waits only because Dispatch marked it (`waiting_on`, no waiting
    /// activity of its own) is Dispatch's decision, counted once from
    /// the status once one has arrived, not again here; an agent that
    /// is itself asking (a permission, a question) always counts.
    #[must_use]
    pub fn counts_as_waiting(&self, id: RecordId) -> bool {
        if self.card_state(id) != CardState::WaitingOnYou {
            return false;
        }
        let Some(record) = self.session(id) else {
            return false;
        };
        let only_dispatch = record.waiting_on.is_some()
            && record.asking.is_none()
            && record.activity != Activity::WaitingOnYou
            && self.codex_reason(id).is_none()
            && !self.prompted.contains(&id);
        !(only_dispatch && self.dispatch.seen)
    }

    /// Whether the pane sits at Claude's folder trust prompt, as last
    /// reported by the shell.
    #[must_use]
    pub fn at_trust_prompt(&self, id: RecordId) -> bool {
        self.prompted.contains(&id)
    }

    /// Whether the running Claude Code pane was last read showing its
    /// auto mode setup dialog, or a write into it was refused for one
    /// since. A pane that has ended shows nothing, and is not read again.
    #[must_use]
    pub fn at_auto_mode_dialog(&self, id: RecordId) -> bool {
        self.is_running(id) && self.dialog_seen_at(id).is_some()
    }

    /// The question's menu starts on "No, exit"; one step down is
    /// "Yes, I trust this folder", and Enter confirms. Only while the
    /// pane was last seen showing the question, so the keys land on
    /// nothing else; the mark is dropped at once and the next read of
    /// the pane restores it if the question is still there.
    pub(super) fn trust_folder(&mut self, id: RecordId, out: &mut Out) {
        if !self.prompted.contains(&id) {
            let name = self.session_name(id);
            self.error(format!("{name} is not at the trust question"));
            return;
        }
        self.prompted.retain(|r| *r != id);
        self.aim_at_pane(id, out, |host| Effect::SendKeys {
            host,
            bytes: TRUST_YES_KEYS.to_vec(),
        });
        // A standing agent's launch prompt waits for the question to be
        // answered, so the dialog cannot swallow it.
        if self.claude_brief_pending(id) {
            self.release_brief(id, true, out);
        }
    }

    fn prompt_seen(&mut self, id: RecordId, seen: bool) {
        let marked = self.prompted.contains(&id);
        if seen && !marked && self.session(id).is_some() {
            self.prompted.push(id);
        } else if !seen && marked {
            self.prompted.retain(|r| *r != id);
        }
    }

    /// The project config file: read, edited and saved, and its entries'
    /// approvals.
    fn definition_action(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        match action {
            AppAction::ProjectConfigRead { project, result } => {
                self.project_config_read(project, result, now, out);
            }
            AppAction::SaveProjectConfig { project, text } => {
                self.save_project_config(project, text, out);
            }
            AppAction::ProjectConfigWritten { project, result } => {
                self.project_config_written(project, result, now, out);
            }
            AppAction::ApproveDefinition(id) => self.approve_definition(id, out),
            AppAction::RevokeApproval(id) => self.revoke_approval(id, out),
            _ => unreachable!("not a definition action"),
        }
    }

    /// Project edits, the document hand-offs, and the preferences, split
    /// out of `dispatch` for length.
    fn files_and_settings(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        match action {
            AppAction::RenameProject(id, name) => {
                self.edit_project(id, out, |p| p.name = name);
            }
            AppAction::MoveSession(id, project) => self.move_session(id, project, out),
            AppAction::PinDocument(id, path) => self.edit_project(id, out, |p| {
                if !p.pinned.contains(&path) {
                    p.pinned.push(path);
                }
            }),
            AppAction::UnpinDocument(id, path) => {
                self.edit_project(id, out, |p| p.pinned.retain(|d| *d != path));
            }
            AppAction::ShowDocument(pid, path) => self.show(View::Document(pid, path), now, out),
            AppAction::ShowFileRef { record, path, line } => {
                self.show_file_ref(record, path, line, now, out);
            }
            AppAction::OpenFileLink {
                set,
                from,
                path,
                line,
            } => self.open_file_link(set, &from, path, line, now, out),
            AppAction::OpenSessionFileLink {
                holder,
                from,
                path,
                line,
            } => self.open_session_file_link(holder, from, path, line, now, out),
            AppAction::ShowFileAt {
                path,
                line,
                project,
            } => self.show_file_at(path, line, project.as_deref(), now, out),
            AppAction::OpenDocument(path) => out.push(Effect::OpenPath(path)),
            AppAction::RevealDocument(path) => out.push(Effect::Reveal(path)),
            AppAction::OpenInEditor(path) => out.push(Effect::OpenInEditor {
                editor: self.settings.editor.clone(),
                path,
            }),
            AppAction::SetEditor(editor) => {
                self.update_settings(out, |s| editor.trim().clone_into(&mut s.editor));
            }
            AppAction::SetGlobalEnv(env) => self.update_settings(out, |s| s.env = env),
            AppAction::SetProjectEnv(id, env) => self.edit_project(id, out, |p| p.env = env),
            AppAction::StoreSecret { scope, name, value } => out.push(Effect::StoreSecret {
                account: scope.account(&name),
                value,
            }),
            AppAction::DeleteSecret { scope, name } => {
                out.push(Effect::DeleteSecret(scope.account(&name)));
            }
            AppAction::SetTheme(theme) => self.update_settings(out, |s| s.theme = theme),
            AppAction::SetExclusive(on) => self.update_settings(out, |s| s.exclusive = on),
            AppAction::SetFilesOpen(on) => self.update_settings(out, |s| s.files_open = on),
            AppAction::SetOpenTerminalOnLaunch(on) => {
                self.update_settings(out, |s| s.open_terminal_on_launch = on);
            }
            AppAction::SetCheckForUpdates(on) => {
                self.update_settings(out, |s| s.check_for_updates = on);
            }
            AppAction::SetPromptBox(on) => self.update_settings(out, |s| s.prompt_box = on),
            AppAction::SetVoiceSettings(voice) => self.update_settings(out, |s| s.voice = voice),
            AppAction::StoreVoiceKey(value) => {
                let account = VOICE_KEY_ACCOUNT.to_owned();
                if value.trim().is_empty() {
                    out.push(Effect::DeleteSecret(account));
                } else {
                    out.push(Effect::StoreSecret {
                        account,
                        value: value.trim().to_owned(),
                    });
                }
            }
            AppAction::SetSideTab(tab) => self.update_settings(out, |s| s.side_tab = tab),
            AppAction::SetSideLeft(left) => self.update_settings(out, |s| s.side_left = left),
            AppAction::SetFileRoot(pid, dir) => self.set_file_root(pid, dir, out),
            AppAction::MainWindowMoved(main) => {
                self.update_settings(out, |s| s.main_window = Some(main));
            }
            AppAction::SetMonitorZoom(monitor, percent) => {
                // One zoom notice at a time: a run of key presses reads
                // as a changing number, not a queue of toasts.
                self.notices.retain(|n| !n.text.starts_with(ZOOM_NOTICE));
                self.info(format!("{ZOOM_NOTICE}{percent}% on {monitor}"), now);
                self.update_settings(out, |s| {
                    s.monitor_zoom.retain(|z| z.monitor != monitor);
                    if percent != 100 {
                        s.monitor_zoom.push(MonitorZoom { monitor, percent });
                    }
                });
            }
            AppAction::PopOut(id) => self.pop_out(id, out),
            AppAction::ClosePopout(id) => {
                self.update_settings(out, |s| s.popouts.retain(|p| p.session != id));
            }
            AppAction::PopoutMoved(id, frame) => self.popout_moved(id, frame, out),
            // Everything else is routed by `dispatch` itself.
            _ => unreachable!("dispatched by `dispatch` itself"),
        }
    }

    pub(super) fn update_settings(&mut self, out: &mut Out, change: impl FnOnce(&mut Settings)) {
        let mut next = self.settings.clone();
        change(&mut next);
        if next != self.settings {
            if next.space != self.settings.space {
                self.saved_space = None;
            }
            self.settings = next;
            if !self.read_only {
                let mut saved = self.settings.clone();
                if let Some(space) = self.saved_space {
                    saved.space = space;
                }
                out.push(Effect::SaveSettings(saved));
            }
        }
    }

    #[must_use]
    pub fn host_status(&self, id: RecordId) -> Option<&HostStatus> {
        let name = id.host_name();
        self.host.iter().find(|h| h.id.0 == name)
    }
    /// Type a message into the record's pane. A message that reaches the
    /// pane ends the chance to undo a discard; one that finds no pane
    /// does not.
    fn send_to_pane(&mut self, id: RecordId, out: &mut Out, effect: impl FnOnce(HostId) -> Effect) {
        if self.refused_at_dialog(id) {
            return;
        }
        if !self.host_restarting()
            && self.host_status(id).is_some()
            && self.session(id).is_some_and(|s| s.discard.is_some())
        {
            self.edit_session(id, out, |s| s.discard = None);
        }
        self.aim_at_pane(id, out, effect);
    }
    /// Emit an effect aimed at a record's running pane, or a notice when
    /// there is none.
    pub(super) fn aim_at_pane(
        &mut self,
        id: RecordId,
        out: &mut Out,
        effect: impl FnOnce(HostId) -> Effect,
    ) {
        if self.refused_while_restarting(id, "send to") {
            return;
        }
        if let Some(host) = self.running_host(id) {
            out.push(effect(host));
        } else {
            let name = self.session_name(id);
            self.error(format!("{name} is not running; return to it first"));
        }
    }
    /// Derived card state for a record: host liveness first, then activity.
    #[must_use]
    pub fn card_state(&self, id: RecordId) -> CardState {
        let Some(record) = self.session(id) else {
            return CardState::NotRunning;
        };
        match self.host_status(id).map(|h| &h.liveness) {
            Some(Liveness::Running { .. }) => match record.activity {
                Activity::WaitingOnYou => CardState::WaitingOnYou,
                // An outside process (Dispatch) says a decision waits here.
                _ if record.waiting_on.is_some() => CardState::WaitingOnYou,
                // The session asked the owner with `switchboard-ask`.
                _ if record.asking.is_some() => CardState::WaitingOnYou,
                // Claude's own trust question, before any hook can say so.
                _ if self.prompted.contains(&id) => CardState::WaitingOnYou,
                // An explicit live indication beats both silence heuristics.
                _ if self.codex_status.contains_key(&id) => self.codex_status[&id].card(),
                // A review's agent gone quiet mid-round is most likely
                // sitting at an approval prompt: the user's turn.
                _ if self.stalled_agents().any(|a| a == id) => CardState::WaitingOnYou,
                Activity::Working | Activity::Unknown if self.quiet.contains(&id) => {
                    CardState::Idle
                }
                Activity::Working => CardState::Working,
                Activity::Idle | Activity::Ended => CardState::Idle,
                // Nothing reported yet: a Claude Code pane is starting until
                // its first hook; an active Codex pane defaults to busy;
                // a shell sits at its prompt.
                Activity::Unknown => match record.kind {
                    SessionKind::Agent(AgentKind::ClaudeCode) => CardState::Starting,
                    SessionKind::Agent(AgentKind::Codex) => CardState::Working,
                    SessionKind::Command | SessionKind::Service | SessionKind::Shell => {
                        CardState::Idle
                    }
                },
            },
            Some(Liveness::Exited { code }) => CardState::Exited(*code),
            Some(Liveness::Missing) | None if record.not_resumable => CardState::NotResumable,
            Some(Liveness::Missing) | None => CardState::NotRunning,
        }
    }
    /// What the last read of a project's definition file found; `None`
    /// before the first read.
    #[must_use]
    pub fn config_status(&self, project: ProjectId) -> Option<&ConfigStatus> {
        self.config_status
            .iter()
            .find(|(p, _)| *p == project)
            .map(|(_, s)| s)
    }
    /// A project's commands and services: services first, then by the
    /// saved order. These are the Run tab's and run bar's entries.
    #[must_use]
    pub fn run_entries(&self, project: ProjectId) -> Vec<&SessionRecord> {
        let mut entries: Vec<&SessionRecord> = self
            .workspace(project)
            .map(|w| {
                w.sessions
                    .iter()
                    .filter(|s| matches!(s.kind, SessionKind::Command | SessionKind::Service))
                    .collect()
            })
            .unwrap_or_default();
        entries.sort_by_key(|s| (s.kind != SessionKind::Service, s.layout.order));
        entries
    }
    /// A project's agents and shells: the board's cards, waiting first.
    #[must_use]
    pub fn board_sessions(&self, project: ProjectId) -> Vec<&SessionRecord> {
        self.sessions_sorted(project)
            .into_iter()
            .filter(|s| matches!(s.kind, SessionKind::Agent(_) | SessionKind::Shell))
            .collect()
    }
    /// The card state as text, with the reason when the session waits:
    /// "waiting on you: permission for Bash", or what an idle agent's
    /// last Stop left in flight: "idle: 2 pending".
    #[must_use]
    pub fn state_text(&self, id: RecordId) -> String {
        let state = self.card_state(id);
        let label = state.label();
        let session = self.session(id);
        let reason = match state {
            CardState::WaitingOnYou => self
                .codex_reason(id)
                .map(str::to_owned)
                .or_else(|| session.and_then(|s| s.activity_reason.clone())),
            // An idle card's pane runs, so what its Stop listed is live.
            CardState::Idle => session
                .and_then(|s| s.pending_at_stop.as_ref())
                .filter(|p| !p.is_empty())
                .map(|p| format!("{} pending", p.tasks.len() + p.wakeups.len())),
            _ => None,
        };
        match reason {
            Some(reason) => format!("{label}: {reason}"),
            None => label,
        }
    }
    /// One project's cards: waiting first, then by the saved order.
    #[must_use]
    pub fn sessions_sorted(&self, project: ProjectId) -> Vec<&SessionRecord> {
        let mut sessions: Vec<&SessionRecord> = self
            .workspace(project)
            .map(|w| w.sessions.iter().collect())
            .unwrap_or_default();
        sessions.sort_by_key(|s| (self.card_state(s.id).rank(), s.layout.order));
        sessions
    }
    /// Every session for the switchboard view: waiting first, then by
    /// project recency, then state and saved order within a project.
    #[must_use]
    pub fn all_sessions_sorted(&self) -> Vec<&SessionRecord> {
        let mut all: Vec<(&Project, &SessionRecord)> = self
            .workspaces
            .iter()
            .flat_map(|w| w.sessions.iter().map(move |s| (&w.project, s)))
            .collect();
        all.sort_by_key(|(p, s)| {
            let rank = self.card_state(s.id).rank();
            (
                rank != CardState::WaitingOnYou.rank(),
                std::cmp::Reverse(p.last_active),
                rank,
                s.layout.order,
            )
        });
        all.into_iter().map(|(_, s)| s).collect()
    }
    /// The oldest pending notice; `notices` has them all.
    #[must_use]
    pub fn notice(&self) -> Option<&Notice> {
        self.notices.first()
    }
    /// Whether `set` exists and may move to another space. A global set
    /// may not: moved out, it would lose its cards from every other
    /// space. The set header offers the move only when this is true.
    #[must_use]
    pub fn set_movable(&self, set: SetId) -> bool {
        self.working_set(set).is_some_and(|s| !s.space.is_global())
    }
    /// The oldest notice as the active space may show it: one about a
    /// space it does not contain says only [`Notice::ELSEWHERE`], so no
    /// name crosses the space boundary. The global space contains every
    /// space and shows every notice as written.
    #[must_use]
    pub fn notice_shown(&self) -> Option<Notice> {
        let mut notice = self.notice()?.clone();
        if notice
            .space
            .is_some_and(|s| !self.settings.space.contains(s))
        {
            Notice::ELSEWHERE.clone_into(&mut notice.text);
        }
        Some(notice)
    }
    #[must_use]
    pub fn notices(&self) -> &[Notice] {
        &self.notices
    }
    #[must_use]
    pub fn host_error(&self) -> Option<&str> {
        self.host_error.as_deref()
    }
    #[must_use]
    pub fn read_only(&self) -> bool {
        self.read_only
    }
    /// A launch, preflight, or resume is under way (or queued) for this
    /// record, so a return does nothing until it lands.
    #[must_use]
    pub fn is_in_flight(&self, id: RecordId) -> bool {
        self.in_flight.iter().any(|f| f.id == id)
    }
    /// A Codex record waiting for an earlier Codex launch to be bound.
    #[must_use]
    pub fn queued_codex(&self, id: RecordId) -> bool {
        self.codex_queue.contains(&id)
    }
    /// Sessions waiting on the user in every space, and Dispatch's
    /// pending decisions: the Dock badge.
    #[must_use]
    pub fn waiting_count(&self) -> usize {
        self.waiting_count_in(SpaceId::GLOBAL) + self.pending_decisions().len()
    }
}
