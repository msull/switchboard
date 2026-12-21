//! The durable data model. Everything here is serialized into the
//! workspace records, so changes need a `SCHEMA_VERSION` bump and a
//! migration in the store adapter.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Bump when the on-disk shape changes incompatibly.
pub const SCHEMA_VERSION: u32 = 24;

/// How the UI picks its colours: follow the system, or force one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemeMode {
    #[default]
    Auto,
    Light,
    Dark,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Light, Self::Dark];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// One environment variable of a layer. A plain variable keeps its value
/// here; a secret keeps only its name, the value lives in the secret
/// store under the layer's account name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
    pub secret: bool,
}

/// A named group of variables that `switchboard-env exec` puts in one
/// child's environment, for a session, project or runner it was granted
/// to. Secrets keep only their names here, as in [`EnvVar`]; their
/// values live under `set/<name>/<VAR>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvSet {
    pub name: String,
    pub vars: Vec<EnvVar>,
    /// How the child gets AWS credentials, when the set gives any.
    pub aws: Option<AwsMethod>,
}

/// How `switchboard-env exec` gets AWS credentials for a set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "lowercase")]
pub enum AwsMethod {
    /// `aws-vault exec <profile> -- <command>`.
    Vault { profile: String },
    /// `AWS_PROFILE=<profile>`, once its SSO session is checked.
    Sso { profile: String },
    /// The set's `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` secrets.
    Static,
}

/// A project's environment: its own variables and whether its `.env`
/// files are read (opt-in, since a repository ships them).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectEnv {
    pub vars: Vec<EnvVar>,
    pub load_dotenv: bool,
    /// Relative to the root; `.env` when empty.
    pub dotenv_files: Vec<String>,
}

impl ProjectEnv {
    /// The files to read when `load_dotenv` is on.
    #[must_use]
    pub fn files(&self) -> Vec<String> {
        if self.dotenv_files.is_empty() {
            vec![".env".into()]
        } else {
            self.dotenv_files.clone()
        }
    }
}

/// App-wide preferences: one `settings.json` per data directory, not per
/// project. Unknown fields are kept out and missing ones default, so the
/// file needs no schema version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)] // independent preferences
pub struct Settings {
    pub theme: ThemeMode,
    /// Show only the active project, for screen sharing. Superseded by
    /// spaces; kept so older files read and write unchanged.
    pub exclusive: bool,
    /// The space being worked in: the one the rail shows, and the one
    /// the next launch opens on.
    pub space: SpaceId,
    /// Command that opens a file in the editor (`code`, `zed`, `cursor`,
    /// `subl`); it gets the path as its one argument. Blank means the
    /// system text editor via `open -t`.
    pub editor: String,
    /// Variables every session gets, under the project's own.
    pub env: Vec<EnvVar>,
    /// The file side is shown next to sessions (boards always have it).
    pub files_open: bool,
    /// Which tab the side panel shows.
    pub side_tab: SideTab,
    /// The side panel sits on the left of the content, between the
    /// rail and the page, instead of on the right.
    pub side_left: bool,
    /// Where the main window was last seen, so the next launch opens it
    /// there; `None` until it has reported a position.
    pub main_window: Option<WindowFrame>,
    /// Zoom per display, by the display's name: a window is drawn at
    /// the zoom of the display its centre is on, so the dashboard on a
    /// big screen and the sessions on a laptop can each be read.
    pub monitor_zoom: Vec<MonitorZoom>,
    /// Where each project's file side starts: a directory under the
    /// project root shown as the tree's top, for projects whose side
    /// has been narrowed. Absent means the project root.
    pub file_roots: Vec<FileRoot>,
    /// Sessions shown in windows of their own, brought back where they
    /// were on the next launch. A session is drawn as a page in one
    /// place only: its window while it has one, else the main window.
    pub popouts: Vec<Popout>,
    /// The screen that was showing when the app last ran, so it reopens
    /// there. A project or session that no longer exists falls back to
    /// the switchboard.
    pub last_view: SavedView,
    /// Open the terminal window when an agent starts or resumes. Off,
    /// the agent runs in its pane and the window opens only on Open.
    pub open_terminal_on_launch: bool,
    /// Agent sessions get the Prompt Box editor (voice, AI tools, Save)
    /// as their message box instead of the plain one.
    pub prompt_box: bool,
    /// What the embedded Prompt Box needs beyond the key.
    pub voice: VoiceSettings,
    /// How many review rounds a plan review workflow runs before it
    /// stops and asks; a definition may override it.
    pub workflow_round_cap: u32,
    /// The user's own workflow definitions, by name. The built-in one
    /// (`WorkflowDefinition::default`) is always available under its
    /// own name and never stored.
    pub workflows: Vec<WorkflowDefinition>,
    /// The shell session `dispatch` commands are typed into from the
    /// Dispatch page, once made.
    pub dispatch_console: Option<RecordId>,
    /// The service session that runs `dispatch run`, once made from the
    /// Dispatch page's Start.
    pub dispatch_runner: Option<RecordId>,
    /// The Dispatch page in a window of its own, while it has one.
    pub dispatch_window: Option<PageWindow>,
    /// Named environment sets, granted to projects, sessions and the
    /// Dispatch runner and resolved only by `switchboard-env`.
    pub env_sets: Vec<EnvSet>,
    /// Look for a newer release on a schedule: once the app has
    /// settled, then once a day. Off, only "Check for updates" looks; a
    /// file written before this field existed reads as on.
    pub check_for_updates: bool,
    /// When the release host last answered, and the release it last
    /// described with the `ETag` that vouches for it.
    pub update_check: UpdateCheckRecord,
}

/// What the last answered update check left behind.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateCheckRecord {
    /// Unix seconds when the release host last answered (any status).
    pub checked_at: Option<u64>,
    /// The `ETag` of the last 200 that carried a release.
    pub etag: Option<String>,
    /// The release that 200 described, newer or not; what a 304 vouches for.
    pub release: Option<crate::ports::updates::Release>,
}

/// A page (not a session) in a window of its own.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PageWindow {
    /// Where the window was last seen; `None` until it has reported.
    #[serde(default)]
    pub frame: Option<WindowFrame>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            exclusive: false,
            space: SpaceId::DEFAULT,
            editor: String::new(),
            env: Vec::new(),
            files_open: false,
            side_tab: SideTab::default(),
            side_left: false,
            main_window: None,
            monitor_zoom: Vec::new(),
            file_roots: Vec::new(),
            popouts: Vec::new(),
            last_view: SavedView::default(),
            open_terminal_on_launch: false,
            prompt_box: true,
            voice: VoiceSettings::default(),
            workflow_round_cap: DEFAULT_ROUND_CAP,
            workflows: Vec::new(),
            dispatch_console: None,
            dispatch_runner: None,
            dispatch_window: None,
            env_sets: Vec::new(),
            check_for_updates: true,
            update_check: UpdateCheckRecord::default(),
        }
    }
}

impl Settings {
    /// The definition called `name`: the user's copy when they have one,
    /// the built-in when the name is its, otherwise none.
    #[must_use]
    pub fn workflow(&self, name: &str) -> Option<WorkflowDefinition> {
        self.workflows
            .iter()
            .find(|d| d.name == name)
            .cloned()
            .or_else(|| (name == BUILTIN_WORKFLOW).then(WorkflowDefinition::default))
    }
}

/// Rounds a review runs before stopping to ask, unless a definition
/// says otherwise.
pub const DEFAULT_ROUND_CAP: u32 = 4;

/// Name of the definition that ships with the app.
pub const BUILTIN_WORKFLOW: &str = "Plan review";

/// Prefix of the reviewer definitions Dispatch installs
/// (`definition_of` in `dispatch/src/scheduler.rs` formats its names
/// with it).
/// Switchboard prunes such a definition once no unfinished run names
/// it, so the prefix is reserved: an owner's definition named this way
/// is pruned too.
pub const DISPATCH_WORKFLOW_PREFIX: &str = "Dispatch: ";

/// The first line a reviewer writes when it has nothing further to say.
/// A string compare, never a reading of prose.
pub const NO_FEEDBACK_LINE: &str = "No further feedback.";

/// What a workflow says to its agents and how far it goes. Prompts are
/// templates: `{plan}`, `{feedback}`, `{response}`, `{round}`, `{cap}`,
/// and `{no_feedback}` are filled per round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkflowDefinition {
    pub name: String,
    /// What the reviewer runs as; the planner is always a clone.
    pub reviewer: AgentKind,
    /// The reviewer's first prompt.
    pub review_first: String,
    /// The reviewer's prompt for every later round.
    pub review_round: String,
    /// The planner clone's prompt, every round.
    pub respond: String,
    /// The planner clone's prompt for a round of the user's own
    /// feedback; `{text}` is what they wrote.
    pub respond_to_user: String,
    /// What the original planning session is told at the end.
    pub handoff: String,
    /// The reviewer's "nothing further" first line.
    pub no_feedback: String,
    /// Overrides the setting when set.
    pub cap: Option<u32>,
}

impl Default for WorkflowDefinition {
    fn default() -> Self {
        Self {
            name: BUILTIN_WORKFLOW.into(),
            reviewer: AgentKind::Codex,
            review_first: "Review the plan at {plan}. Write all of your feedback into {feedback} \
                (it is not committed). If the plan needs no changes, write {feedback} with \
                exactly this first line and nothing else: {no_feedback}"
                .into(),
            review_round: "The plan's author responded to your feedback in {response} and updated \
                {plan} where they agreed. Read the response, re-review the plan, and write any \
                further feedback into {feedback}. If nothing further is needed, write {feedback} \
                with exactly this first line and nothing else: {no_feedback}"
                .into(),
            respond: "I've used an external reviewer on the plan at {plan}. Their feedback is in \
                {feedback}. Look at it and provide a response in markdown at {response}. Accept \
                valid items by updating the plan; reject the rest with your reasoning in the \
                response. Never mention the reviewer in the plan."
                .into(),
            respond_to_user: "I've reviewed the plan at {plan} myself. My feedback:\n\n{text}\n\n\
                Provide a response in markdown at {response}. Accept valid items by updating \
                the plan; reject the rest with your reasoning in the response."
                .into(),
            handoff:
                "I've revised the plan at {plan}. Enter plan mode and prepare to implement it."
                    .into(),
            no_feedback: NO_FEEDBACK_LINE.into(),
            cap: None,
        }
    }
}

impl WorkflowDefinition {
    /// Fill a template for one round.
    #[must_use]
    pub fn render(
        &self,
        template: &str,
        round: &Round,
        plan: &std::path::Path,
        cap: u32,
    ) -> String {
        template
            .replace("{plan}", &plan.display().to_string())
            .replace("{feedback}", &round.feedback.display().to_string())
            .replace("{response}", &round.response.display().to_string())
            .replace("{round}", &round.n.to_string())
            .replace("{cap}", &cap.to_string())
            .replace("{no_feedback}", &self.no_feedback)
    }
}

/// Switchboard's own id for a workflow run. Never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WorkflowId(pub Uuid);

impl WorkflowId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for WorkflowId {
    fn default() -> Self {
        Self::new()
    }
}

/// One plan review in progress or finished: which sessions it drives,
/// which file it is about, and every round so far. Lives in the
/// project's workspace file beside the sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRun {
    pub id: WorkflowId,
    pub project: ProjectId,
    /// Name of the definition used; its prompts are read each round, so
    /// an edit applies to the next one.
    pub definition: String,
    /// The planning session, never touched until the handoff.
    pub source: RecordId,
    pub plan: PathBuf,
    /// The clone of `source` that answers feedback; `None` until the
    /// provider-side copy exists.
    #[serde(default)]
    pub planner: Option<RecordId>,
    pub reviewer: RecordId,
    #[serde(default)]
    pub rounds: Vec<Round>,
    pub state: RunState,
    pub cap: u32,
    /// The round files have been deleted from the project.
    #[serde(default)]
    pub cleaned: bool,
    pub created: SystemTime,
    pub updated: SystemTime,
    /// The control-port operation that made this record, when one did.
    /// Stored so the process that asked can find it again after a lost
    /// reply; never shown as an id, only as a "Dispatch" mark.
    #[serde(default)]
    pub op: Option<String>,
    /// The mark the request that started the run carried, given to the
    /// planner too, which is made after the request has returned.
    #[serde(default)]
    pub dispatch_role: Option<DispatchRole>,
    /// The owner's notes the request that started the run carried,
    /// appended to every reviewer prompt; with them, a `not done` under
    /// the round file's owner's-notes heading holds the round open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_notes: Option<OwnerNotes>,
}

/// The owner's notes a plan review's reviewer is given, as Dispatch
/// built them: text appended after the rendered template, never
/// rendered itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerNotes {
    /// After the first-round prompt.
    pub first: String,
    /// After every later round's prompt.
    pub round: String,
}

impl WorkflowRun {
    /// The round in progress or last finished.
    #[must_use]
    pub fn current(&self) -> Option<&Round> {
        self.rounds.last()
    }
    /// Which record the run is waiting on, if any.
    #[must_use]
    pub fn awaiting(&self) -> Option<RecordId> {
        match self.state {
            RunState::AwaitingFeedback => Some(self.reviewer),
            RunState::AwaitingResponse => self.planner,
            _ => None,
        }
    }
    /// The file the run is waiting for, if any.
    #[must_use]
    pub fn awaited_file(&self) -> Option<&PathBuf> {
        let round = self.current()?;
        match self.state {
            RunState::AwaitingFeedback => Some(&round.feedback),
            RunState::AwaitingResponse => Some(&round.response),
            _ => None,
        }
    }
    /// Every round file the run named, for cleanup.
    #[must_use]
    pub fn round_files(&self) -> Vec<PathBuf> {
        self.rounds
            .iter()
            .flat_map(|r| [r.feedback.clone(), r.response.clone()])
            .collect()
    }
}

/// One exchange: feedback from the reviewer (or the user), the planner's
/// response, and what the reviewer decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Round {
    /// 1-based.
    pub n: u32,
    pub feedback: PathBuf,
    pub response: PathBuf,
    /// The reviewer's decision once the feedback file settled.
    #[serde(default)]
    pub verdict: Option<Verdict>,
    /// The user wrote this round's feedback themselves; it is sent in
    /// the prompt and kept here rather than in a file.
    #[serde(default)]
    pub user_feedback: Option<String>,
    /// The response file settled.
    #[serde(default)]
    pub responded: bool,
    /// The plan, feedback, and response were copied into the data
    /// directory at the end of the round.
    #[serde(default)]
    pub snapshot: bool,
    /// When the reviewer was last asked for this round's feedback.
    /// `None` on a round saved before the time was kept.
    #[serde(default)]
    pub feedback_asked: Option<SystemTime>,
    /// When the planner was last asked for this round's response.
    /// `None` on a round saved before the time was kept.
    #[serde(default)]
    pub response_asked: Option<SystemTime>,
    /// This round's text (in `user_feedback`) is the owner's objection,
    /// sent from outside the app over `workflow.object`. Once the
    /// planner answers it the reviewer reads the response, where a round
    /// from the notes box ends the review.
    #[serde(default)]
    pub objection: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    /// The feedback file has points to answer.
    Changes,
    /// The reviewer wrote the no-feedback line.
    Nothing,
}

/// Where a run stands. The round in question is the last of `rounds`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunState {
    /// The reviewer was launched; the planner clone is being made.
    Starting,
    /// The reviewer is writing this round's feedback.
    AwaitingFeedback,
    /// The planner is writing this round's response.
    AwaitingResponse,
    /// The reviewer said nothing further.
    Converged,
    /// The cap was reached with feedback still coming.
    AtCap,
    /// Stopped by the user, or because the planner clone failed or is
    /// missing; the reason is shown. An agent that let the round down
    /// is `Failed`.
    Paused(String),
    /// The awaited agent let the round down: it exited or stopped
    /// without writing its file. The reason is shown.
    Failed(String),
    /// The user has reviewed the plan.
    Finalized,
    /// The plan went back to the source session.
    HandedOff,
}

impl RunState {
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Starting => "starting".into(),
            Self::AwaitingFeedback => "reviewing".into(),
            Self::AwaitingResponse => "responding".into(),
            Self::Converged => "converged".into(),
            Self::AtCap => "at cap".into(),
            Self::Paused(why) => format!("paused: {why}"),
            Self::Failed(why) => format!("failed: {why}"),
            Self::Finalized => "finalized".into(),
            Self::HandedOff => "handed off".into(),
        }
    }
    /// The run is waiting on an agent.
    #[must_use]
    pub fn waiting(&self) -> bool {
        matches!(self, Self::AwaitingFeedback | Self::AwaitingResponse)
    }
}

/// How the finished plan goes back to the source session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandoffMode {
    /// Send the handoff prompt as is.
    AsIs,
    /// Send `/compact` first, then the prompt.
    Compact,
    /// A fresh session in the same directory with the prompt.
    Fresh,
}

/// Settings for the embedded Prompt Box, kept here rather than in the
/// standalone app's file so the two never share state. The `OpenAI` key
/// is in the Keychain under [`VOICE_KEY_ACCOUNT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    /// The word that starts a voice command; blank means Prompt Box's own.
    pub trigger: String,
    /// The `OpenAI` model for AI rewrites; blank means Prompt Box's own.
    pub openai_model: String,
    /// Show the on-screen captions while listening.
    pub captions: bool,
    /// Display name of the screen for the caption bar and the preview
    /// panel; blank means the screen the window is on.
    pub overlay_screen: String,
    /// Open the whole-prompt preview whenever listening starts and
    /// close it when listening stops.
    pub auto_preview: bool,
    /// Where the preview panel was last left, in screen points, so it
    /// comes back there for every session and after a relaunch.
    pub preview_frame: Option<WindowFrame>,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            trigger: String::new(),
            openai_model: String::new(),
            captions: true,
            overlay_screen: String::new(),
            auto_preview: false,
            preview_frame: None,
        }
    }
}

/// Keychain account of the `OpenAI` key the embedded Prompt Box uses.
pub const VOICE_KEY_ACCOUNT: &str = "switchboard/openai-api-key";

/// A screen as remembered in `settings.json`: only what can be found
/// again after a restart. A document preview remembers its board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SavedView {
    #[default]
    Switchboard,
    Board(ProjectId),
    Session(RecordId),
    /// The first working set, from before sets had ids; kept so an
    /// older `settings.json` still reads.
    WorkingSet,
    Set(SetId),
    Workflow(WorkflowId),
}

/// The zoom of windows on one display, in percent (100 is native).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorZoom {
    /// The display's name as the system gives it; "main" where the
    /// system lists no displays.
    pub monitor: String,
    pub percent: u32,
}

/// A project's file side narrowed to a directory under its root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRoot {
    pub project: ProjectId,
    /// Relative to the project root.
    pub dir: PathBuf,
}

/// A session in a window of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Popout {
    pub session: RecordId,
    /// Where the window was last seen, in screen points; `None` until
    /// the window has reported a position.
    #[serde(default)]
    pub frame: Option<WindowFrame>,
}

/// A window's outer rectangle in whole native screen points, and the
/// display it was on, so the frame is used again only while that
/// display is attached ("" when unknown).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowFrame {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    #[serde(default)]
    pub monitor: String,
}

/// Schema of `views.json`, bumped like [`SCHEMA_VERSION`] when a type
/// below changes shape. v2 gave every set an id; a v1 file reads with
/// fresh ids. v3 added spaces and put every set in one; a v2 file
/// reads with everything in the default space. v5 added the global
/// space's fixed id to `WorkingSet.space`; a v4 file reads unchanged.
/// The bump keeps an older build, which would move a global set into a
/// real space and prune its cards, from rewriting such a file. v6 added
/// rules and dismissals; a v5 file reads as hand sets. v7 added a rule
/// set's running-only toggle and card scale; a v6 file reads with the
/// toggle off and the scale at 100. The bump keeps an older build from
/// dropping them on its next save. v8 added a rule set's filters
/// (`show_unattended` and `hidden`); a v7 set reads hiding Dispatch's
/// unattended sessions with every kind shown. v9 added a standing
/// agent's items card (`PinTarget::StandingItems`); a v8 file reads
/// unchanged. v10 added the active document card
/// (`PinTarget::ActiveDocument`) and the file it follows
/// (`WorkingSet.active_document`); a v9 file reads with no active
/// document. Each of those two bumps keeps an older build, which cannot
/// read the new card, from rewriting a file that holds one. v11 added a
/// set's carousel view (`layout`, `shown`, `panes` and the two bar
/// widths); a v10 file reads as a grid with the default bars, and the
/// bump keeps an older build from dropping them on its next save. v12
/// added a session view's own side panes (`session_panes` and the two
/// session bar widths) and the line a link named in a document pane
/// (`Pane.line`); a v11 file reads with no session panes and the
/// default bars, and the bump keeps an older build from dropping them
/// on its next save. v13 added a pane of Dispatch tickets
/// (`PaneContent::Tickets`); a v12 file reads unchanged, and the bump
/// keeps an older build, which cannot read such a pane, from rewriting
/// a file that holds one.
pub const VIEWS_SCHEMA_VERSION: u32 = 13;

/// Switchboard's own id for a space. Never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SpaceId(pub Uuid);

impl SpaceId {
    /// The space everything is in until the user makes another: records
    /// from before spaces existed read as its members without a step.
    pub const DEFAULT: Self = Self(Uuid::from_u128(1));

    /// Every space at once: a view, never a record in `Views.spaces`.
    /// A set in it may hold cards from any space; no project is ever in it.
    pub const GLOBAL: Self = Self(Uuid::from_u128(2));

    /// What the UI calls [`SpaceId::GLOBAL`]. A label only: no name
    /// resolves to the global space.
    pub const GLOBAL_NAME: &'static str = "Everywhere";

    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Whether this is [`SpaceId::GLOBAL`], the view of every space,
    /// never a record.
    #[must_use]
    pub fn is_global(self) -> bool {
        self == Self::GLOBAL
    }

    /// Whether working in this space shows things of `space`: itself, or
    /// everything when this is the global space.
    #[must_use]
    pub fn contains(self, space: SpaceId) -> bool {
        self.is_global() || self == space
    }
}

impl Default for SpaceId {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// What the UI calls a workspace: the top level, owning projects and
/// working sets, each of which is in exactly one. The rail shows one
/// space at a time and nothing of the others, so a shared screen gives
/// away only the one being worked in, except in [`SpaceId::GLOBAL`],
/// which lifts that boundary on purpose and names every space.
/// (`Workspace` is the older name of a project's record, which this
/// does not replace.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Space {
    pub id: SpaceId,
    pub name: String,
    /// The control-port operation that made this record, when one did.
    /// Stored so the process that asked can find it again after a lost
    /// reply; never shown as an id, only as a "Dispatch" mark.
    #[serde(default)]
    pub op: Option<String>,
}

impl Space {
    /// The space records land in before any other exists.
    #[must_use]
    pub fn default_space() -> Self {
        Self {
            id: SpaceId::DEFAULT,
            name: "Default".into(),
            op: None,
        }
    }
}

/// Switchboard's own id for a working set. Never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SetId(pub Uuid);

impl SetId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SetId {
    fn default() -> Self {
        Self::new()
    }
}

/// The user-arranged views, one file for all of them: `views.json` in
/// the data directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Views {
    pub schema_version: u32,
    #[serde(default)]
    pub sets: Vec<WorkingSet>,
    /// In the user's order; never empty once loaded (the default space
    /// is put back if a file lists none).
    #[serde(default)]
    pub spaces: Vec<Space>,
    /// Each session view's side panes, one entry per session whose
    /// panes were ever touched, its `card` the session itself. Kept
    /// apart from every set's panes, so a session on a carousel and the
    /// same session opened alone keep two states.
    #[serde(default)]
    pub session_panes: Vec<CardPanes>,
    /// The left bar's place on every session view, as
    /// `WorkingSet::left_permille`.
    #[serde(default = "WorkingSet::default_bar_permille")]
    pub session_left_permille: u32,
    /// The right bar's place on every session view.
    #[serde(default = "WorkingSet::default_bar_permille")]
    pub session_right_permille: u32,
}

impl Default for Views {
    fn default() -> Self {
        Self {
            schema_version: VIEWS_SCHEMA_VERSION,
            sets: Vec::new(),
            spaces: vec![Space::default_space()],
            session_panes: Vec::new(),
            session_left_permille: WorkingSet::default_bar_permille(),
            session_right_permille: WorkingSet::default_bar_permille(),
        }
    }
}

impl Views {
    /// The side panes of the session view of `record`, if any were ever
    /// set.
    #[must_use]
    pub fn session_panes_of(&self, record: RecordId) -> Option<&CardPanes> {
        self.session_panes
            .iter()
            .find(|p| p.card == PinTarget::Session(record))
    }
}

/// Whose side panes: a working set's carousel (the shown card's) or a
/// session's own view. Never saved; the one name for it in the core and
/// the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneHolder {
    /// The carousel of a working set.
    Set(SetId),
    /// The view of one session.
    Session(RecordId),
}

/// A grid of the things the user is working on right now, across
/// projects. Items refer to records and files; the set owns nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingSet {
    #[serde(default)]
    pub id: SetId,
    pub name: String,
    #[serde(default)]
    pub items: Vec<PinnedItem>,
    /// The space the set belongs to.
    #[serde(default)]
    pub space: SpaceId,
    /// The control-port operation that made this record, when one did.
    /// Stored so the process that asked can find it again after a lost
    /// reply; never shown as an id, only as a "Dispatch" mark.
    #[serde(default)]
    pub op: Option<String>,
    /// The rule that chooses a set's cards; `None` is a hand-placed set.
    #[serde(default)]
    pub rule: Option<SetRule>,
    /// Sessions taken off a rule set by hand. Meaningless without a rule.
    #[serde(default)]
    pub dismissed: Vec<Dismissal>,
    /// Leave out members whose pane is not running. Meaningless without a rule.
    #[serde(default)]
    pub running_only: bool,
    /// The size of a rule set's cards in percent; 100 is `grid::SESSION_CARD`.
    /// The core keeps it in `RULE_SCALE`. Meaningless without a rule.
    #[serde(default = "WorkingSet::default_card_scale")]
    pub card_scale: u32,
    /// The file the set's active document card shows. Kept while the
    /// card is off the set, so putting it back shows the same file; only
    /// read while the set holds a `PinTarget::ActiveDocument` card.
    #[serde(default)]
    pub active_document: Option<ActiveDocument>,
    /// How the set is drawn: a grid of every card, or one card at a time.
    #[serde(default)]
    pub layout: SetLayout,
    /// The card the carousel shows; read only while the set still shows
    /// it, else the first card stands in.
    #[serde(default)]
    pub shown: Option<PinTarget>,
    /// Each card's side panes in the carousel. A list of pairs because a
    /// JSON object cannot be keyed by a `PinTarget`.
    #[serde(default)]
    pub panes: Vec<CardPanes>,
    /// The left bar's place: the left pane's width in thousandths of the
    /// view's width, so a resized window keeps the proportions. Integers
    /// keep the set `Eq`.
    #[serde(default = "WorkingSet::default_bar_permille")]
    pub left_permille: u32,
    /// The right pane's width, as `left_permille`.
    #[serde(default = "WorkingSet::default_bar_permille")]
    pub right_permille: u32,
}

/// How a working set is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetLayout {
    /// Every card where it was put.
    #[default]
    Grid,
    /// One card at full size, a strip naming every card, and a pane on
    /// either side.
    Carousel,
}

/// One side of the carousel's shown card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneSlot {
    /// The pane left of the card.
    Left,
    /// The pane right of the card.
    Right,
}

impl PaneSlot {
    /// The pane on the card's other side.
    #[must_use]
    pub fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

/// What a carousel side pane shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneContent {
    /// A file, absolute, under the project that holds it.
    Document(ActiveDocument),
    /// Another session of the set.
    Session(RecordId),
    /// The files the card's own session edited; follows the card.
    Edited,
    /// A standing agent's items, by name.
    Items(String),
    /// A Dispatch project's tickets with their evidence.
    Tickets(TicketsSource),
}

/// Whose tickets a pane shows. The ticket on screen, what is new and
/// everything read of them are never saved.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TicketsSource {
    /// The paired host's `server_id`; `None` is this Mac.
    #[serde(default)]
    pub host: Option<Uuid>,
    /// The Dispatch project's name on that host.
    pub project: String,
}

/// One side pane: whether it is open, and what it shows. Closed, the
/// content is kept for the next opening.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pane {
    /// Whether the pane is drawn (width allowing).
    #[serde(default)]
    pub open: bool,
    /// What it shows; `None` shows the chooser.
    #[serde(default)]
    pub content: Option<PaneContent>,
    /// The line a file link named, for a `Document`; `None` for every
    /// other content and for a document chosen from the chooser.
    #[serde(default)]
    pub line: Option<u32>,
}

/// The two side panes of one card in the carousel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardPanes {
    /// The card these panes belong to.
    pub card: PinTarget,
    /// The pane left of the card.
    #[serde(default)]
    pub left: Pane,
    /// The pane right of the card.
    #[serde(default)]
    pub right: Pane,
}

impl CardPanes {
    /// The pane in `slot`.
    #[must_use]
    pub fn slot(&self, slot: PaneSlot) -> &Pane {
        match slot {
            PaneSlot::Left => &self.left,
            PaneSlot::Right => &self.right,
        }
    }

    /// The pane in `slot`, to change.
    pub fn slot_mut(&mut self, slot: PaneSlot) -> &mut Pane {
        match slot {
            PaneSlot::Left => &mut self.left,
            PaneSlot::Right => &mut self.right,
        }
    }
}

/// The file an active document card follows: the last one a link on
/// another card of its set named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveDocument {
    /// The project the file is shown under: the one whose root holds it
    /// most closely, else the project of the card the link was on.
    pub project: ProjectId,
    /// Absolute, as it was found on disk.
    pub path: PathBuf,
}

impl Default for WorkingSet {
    fn default() -> Self {
        Self {
            id: SetId::new(),
            name: "Working Set".into(),
            items: Vec::new(),
            space: SpaceId::DEFAULT,
            op: None,
            rule: None,
            dismissed: Vec::new(),
            running_only: false,
            card_scale: Self::default_card_scale(),
            active_document: None,
            layout: SetLayout::Grid,
            shown: None,
            panes: Vec::new(),
            left_permille: Self::default_bar_permille(),
            right_permille: Self::default_bar_permille(),
        }
    }
}

impl WorkingSet {
    /// A rule set's card size before the user changes it, in percent.
    #[must_use]
    pub fn default_card_scale() -> u32 {
        100
    }

    /// A carousel pane's width before the user drags its bar, in
    /// thousandths of the view's width.
    #[must_use]
    pub fn default_bar_permille() -> u32 {
        250
    }

    /// The side panes of `card`, if any were ever set.
    #[must_use]
    pub fn panes_of(&self, card: &PinTarget) -> Option<&CardPanes> {
        self.panes.iter().find(|p| p.card == *card)
    }

    /// An empty set called `name`.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            id: SetId::new(),
            name: name.into(),
            items: Vec::new(),
            space: SpaceId::DEFAULT,
            op: None,
            rule: None,
            dismissed: Vec::new(),
            running_only: false,
            card_scale: Self::default_card_scale(),
            active_document: None,
            layout: SetLayout::Grid,
            shown: None,
            panes: Vec::new(),
            left_permille: Self::default_bar_permille(),
            right_permille: Self::default_bar_permille(),
        }
    }
}

/// What chooses the cards of a rule set. On disk the variant name sits
/// in a `kind` field beside its own fields, so a second kind can be
/// added without changing the shape of the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SetRule {
    /// Every session active within the last `hours`.
    Recent {
        /// How far back the set looks, in hours; the core keeps it in
        /// `RULE_HOURS`.
        hours: u32,
        /// Also list the sessions Dispatch marked unattended, and its
        /// runner. Off, the default, hides them.
        #[serde(default)]
        show_unattended: bool,
        /// The kinds of session the set leaves out.
        #[serde(default)]
        hidden: HiddenKinds,
    },
}

impl SetRule {
    /// The rule a new set starts with: the last day.
    pub const DEFAULT: SetRule = SetRule::recent(24);

    /// A rule looking back `hours`, with the default filters.
    #[must_use]
    pub const fn recent(hours: u32) -> SetRule {
        SetRule::Recent {
            hours,
            show_unattended: false,
            hidden: HiddenKinds::NONE,
        }
    }
}

/// The groups of session kind a rule set can hide. Every agent,
/// standing agents included, is [`KindGroup::Agents`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KindGroup {
    Agents,
    Shells,
    Services,
    Commands,
}

impl KindGroup {
    /// Every group, in the order the pills are drawn.
    pub const ALL: [KindGroup; 4] = [
        KindGroup::Agents,
        KindGroup::Shells,
        KindGroup::Services,
        KindGroup::Commands,
    ];

    /// The group `kind` belongs to.
    #[must_use]
    pub fn of(kind: SessionKind) -> Self {
        match kind {
            SessionKind::Agent(_) => KindGroup::Agents,
            SessionKind::Shell => KindGroup::Shells,
            SessionKind::Service => KindGroup::Services,
            SessionKind::Command => KindGroup::Commands,
        }
    }
}

/// Which kinds a rule set leaves out. Nothing, by default; a key
/// missing from the file reads as shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)] // four independent toggles
pub struct HiddenKinds {
    pub agents: bool,
    pub shells: bool,
    pub services: bool,
    pub commands: bool,
}

impl HiddenKinds {
    /// Every kind shown.
    pub const NONE: HiddenKinds = HiddenKinds {
        agents: false,
        shells: false,
        services: false,
        commands: false,
    };

    /// Whether `group` is left out.
    #[must_use]
    pub fn hides(self, group: KindGroup) -> bool {
        match group {
            KindGroup::Agents => self.agents,
            KindGroup::Shells => self.shells,
            KindGroup::Services => self.services,
            KindGroup::Commands => self.commands,
        }
    }

    /// Leave `group` out, or show it again.
    pub fn set(&mut self, group: KindGroup, hidden: bool) {
        match group {
            KindGroup::Agents => self.agents = hidden,
            KindGroup::Shells => self.shells = hidden,
            KindGroup::Services => self.services = hidden,
            KindGroup::Commands => self.commands = hidden,
        }
    }
}

/// What Dispatch said a session it made is for. Set once when the
/// record is made and never cleared; `None` on a record is "not
/// Dispatch's".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchRole {
    /// Runs without the owner: stage agents, reviewers, fixers, lane
    /// services. Rule sets hide these by default.
    Unattended,
    /// Waits on the owner: a held stage or a supervisor.
    Attended,
}

/// A session taken off a rule set by hand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dismissal {
    /// The dismissed session's record id, never its host id or resume
    /// handle, so the dismissal outlives a kill and a resume.
    pub record: RecordId,
    /// The session's activity time when it was dismissed, not the
    /// clock: it stays off while its activity is at or before this.
    pub at: SystemTime,
}

/// One card of a working set and where it sits on the grid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedItem {
    pub target: PinTarget,
    pub rect: GridRect,
}

/// What a working-set card shows. A target appears in a set at most
/// once, so it is also the item's identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PinTarget {
    Session(RecordId),
    /// A file of a project, by its path relative to the root.
    File(ProjectId, PathBuf),
    /// A standing agent's items, by the agent's name: a name, not a
    /// record, so a remade agent's card finds its items again.
    StandingItems(String),
    /// The set's active document card: the file a link on another card
    /// of the set last named (`WorkingSet::active_document`). A unit, so
    /// a set holds one at most.
    ActiveDocument,
}

/// A rectangle in grid units: the working set's grid, not pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl GridRect {
    #[must_use]
    pub fn overlaps(self, other: GridRect) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }
}

/// The tabs of the side panel next to a board or session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SideTab {
    #[default]
    Files,
    /// Commands and services: definitions, approval, output.
    Run,
    /// The session's notes. Only beside a session; elsewhere the side
    /// shows Files instead.
    Notes,
}

impl SideTab {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Run => "Run",
            Self::Notes => "Notes",
        }
    }
}

/// Switchboard's own id for a project. Never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProjectId(pub Uuid);

/// Switchboard's own id for a session record. Distinct from the host id
/// (tmux session name derives from it) and the provider's resume id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RecordId(pub Uuid);

impl RecordId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
    /// The name of the host (tmux) session for this record.
    #[must_use]
    pub fn host_name(&self) -> String {
        format!("sb-{}", self.0.simple())
    }
}

impl Default for RecordId {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ProjectId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub root: PathBuf,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub notes: String,
    /// Pinned document cards, paths relative to `root`.
    #[serde(default)]
    pub pinned: Vec<PathBuf>,
    #[serde(default)]
    pub env: ProjectEnv,
    /// Environment sets every session of the project may resolve, by
    /// name. Beside `env`, not in it, because the env editor replaces
    /// the whole `ProjectEnv` on Save.
    #[serde(default)]
    pub env_sets: Vec<String>,
    /// Folders the file side shows despite the root's `.gitignore`, as
    /// `.switchboard/project.json` last declared them (`show`).
    #[serde(default)]
    pub shown: Vec<PathBuf>,
    /// The control-port operation that made this record, when one did.
    /// Stored so the process that asked can find it again after a lost
    /// reply; never shown as an id, only as a "Dispatch" mark.
    #[serde(default)]
    pub op: Option<String>,
    pub created: SystemTime,
    /// Most recent time this project was active; drives switcher order.
    pub last_active: SystemTime,
    /// The space the project belongs to.
    #[serde(default)]
    pub space: SpaceId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentKind {
    ClaudeCode,
    Codex,
}

impl AgentKind {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    /// The file the agent reads its instructions from in its launch
    /// directory: a standing agent's instructions are written there.
    #[must_use]
    pub fn instructions_file(self) -> &'static str {
        match self {
            Self::ClaudeCode => "CLAUDE.md",
            Self::Codex => "AGENTS.md",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionKind {
    Agent(AgentKind),
    Command,
    Service,
    Shell,
}

/// What to run. Agents get a composed argv, to which an `Argv` here adds
/// flags; user-authored commands stay as the string the user wrote plus
/// the shell that runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Launch {
    /// The user's login shell, interactive.
    Shell,
    Argv(Vec<String>),
    Command {
        command: String,
        shell: String,
    },
}

/// The provider's handle for resuming an agent conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResumeHandle {
    ClaudeCode {
        session_id: Uuid,
        /// Transcript path as last seen; existence is the resume preflight.
        transcript: Option<PathBuf>,
    },
    Codex {
        rollout_id: String,
        transcript: Option<PathBuf>,
    },
}

impl ResumeHandle {
    #[must_use]
    pub fn transcript(&self) -> Option<&PathBuf> {
        match self {
            Self::ClaudeCode { transcript, .. } | Self::Codex { transcript, .. } => {
                transcript.as_ref()
            }
        }
    }
    #[must_use]
    pub fn provider_id(&self) -> String {
        match self {
            Self::ClaudeCode { session_id, .. } => session_id.to_string(),
            Self::Codex { rollout_id, .. } => rollout_id.clone(),
        }
    }
}

/// The Claude Code session id of a handle, if it is one.
fn claude_id(handle: Option<&ResumeHandle>) -> Option<Uuid> {
    match handle {
        Some(ResumeHandle::ClaudeCode { session_id, .. }) => Some(*session_id),
        _ => None,
    }
}

/// Where a card sits on the board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardLayout {
    pub order: u32,
    #[serde(default)]
    pub group: Option<String>,
}

/// Coarse state derived from hook events, remembered between polls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Activity {
    #[default]
    Unknown,
    Working,
    WaitingOnYou,
    Idle,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: RecordId,
    pub project: ProjectId,
    pub name: String,
    pub kind: SessionKind,
    pub cwd: PathBuf,
    pub launch: Launch,
    #[serde(default)]
    pub env_profile: Option<String>,
    pub created: SystemTime,
    /// The newest thing known of the session: its launch, its latest
    /// hook event, or the last output of a pane that has since gone.
    pub last_seen: SystemTime,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub resume: Option<ResumeHandle>,
    /// Set for services only, by the user. `effective_autostart` is what
    /// the reconcile honors; a defined record's request lives in `source`.
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub layout: CardLayout,
    /// Last activity derived from events, and when it was applied. Events
    /// older than `last_event_at` are ignored (ordering rule).
    #[serde(default)]
    pub activity: Activity,
    /// Why the activity is what it is, in a few words the card can show:
    /// "question", "permission for Bash", "rate limit". Set with the
    /// activity and cleared with it, so it is never stale.
    #[serde(default)]
    pub activity_reason: Option<String>,
    #[serde(default)]
    pub last_event_at: Option<SystemTime>,
    /// Last exit code seen from the host.
    #[serde(default)]
    pub last_exit: Option<i32>,
    /// Marked when a resume was attempted and failed, or the transcript
    /// preflight failed.
    #[serde(default)]
    pub not_resumable: bool,
    #[serde(default)]
    pub scrollback: Option<PathBuf>,
    /// Set when the record comes from the project's definition file. The
    /// file owns name, command, and cwd; the record owns everything else.
    #[serde(default)]
    pub source: Option<Definition>,
    /// The definition hash the user approved. The record may run only
    /// while this equals `source.hash`; an edit to the file changes the
    /// hash and so drops the approval.
    #[serde(default)]
    pub approved_hash: Option<String>,
    /// What the last discard replaced, so it can be undone until the
    /// next message goes into the session.
    #[serde(default)]
    pub discard: Option<Discarded>,
    /// Every execution of a command or service, oldest first, the last
    /// `RUNS_KEPT` of them. Empty for agents and shells.
    #[serde(default)]
    pub runs: Vec<Run>,
    /// Glob patterns, relative to `cwd`, of the files a command
    /// produces; what a run's `artifacts` are matched against when it
    /// ends. A defined entry's come from the file (`output`).
    #[serde(default)]
    pub outputs: Vec<String>,
    /// The control-port operation that made this record, when one did.
    /// Stored so the process that asked can find it again after a lost
    /// reply; never shown as an id, only as a "Dispatch" mark.
    #[serde(default)]
    pub op: Option<String>,
    /// Why an outside process says this session waits on the user
    /// (Dispatch's pending decision, say). While set and the pane runs,
    /// the card reads as waiting, so the badge and the rail count it.
    #[serde(default)]
    pub waiting_on: Option<String>,
    /// What the session itself asked the owner with `switchboard-ask`,
    /// and when. Separate from `waiting_on`, which is Dispatch's, so
    /// neither clears the other. Cleared by a dismiss, the session's
    /// `--clear`, a new spawn, or the owner's next prompt typed while no
    /// turn is open; never by a task notification, a harness reminder or
    /// a `session.send` (`docs/design.md`, "Asking the owner").
    #[serde(default)]
    pub asking: Option<Ask>,
    /// A launch effect was emitted for this record and has not reported
    /// back. Saved before the launch runs, so a record found with it
    /// set after a restart was interrupted between the two.
    #[serde(default)]
    pub pending_launch: bool,
    /// When the agent last reported finishing a turn (the Stop hook).
    /// `last_event_at` moves on every event; this one only on a stop.
    #[serde(default)]
    pub last_stop_at: Option<SystemTime>,
    /// When a prompt last began one of the agent's turns (the
    /// `UserPromptSubmit` hook, typed; an injected notification does not
    /// count). A review ask with no prompt after it never reached the
    /// agent.
    #[serde(default)]
    pub last_prompt_at: Option<SystemTime>,
    /// What the agent's last Stop said was still in flight. Replaced on
    /// every Stop, cleared on `SessionStart`, `StopFailure` and
    /// `SessionEnd` and on a new spawn. `None` is "not reported" (an
    /// older Claude Code, or no Stop yet) and holds nothing.
    #[serde(default)]
    pub pending_at_stop: Option<StopPending>,
    /// Variables an outside launcher asked for, set on every spawn under
    /// the launcher's own; paths and names, never secret values.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Environment sets granted to this session, after its project's.
    #[serde(default)]
    pub env_sets: Vec<String>,
    /// SHA-256, in hex, of the token its latest spawn put in
    /// `SWITCHBOARD_RECORD_TOKEN`: what `env.resolve` checks. Replaced
    /// at every spawn, so a dead pane's token stops working.
    #[serde(default)]
    pub token_hash: Option<String>,
    /// Set for a standing agent: an agent whose identity is its
    /// directory under `<data dir>/standing/`, which holds its
    /// instructions and the notes it keeps, and which restarts into a
    /// fresh session rather than resuming.
    #[serde(default)]
    pub standing: Option<Standing>,
    /// The Claude Code session ids a launch, a discard or an Undo
    /// discard took this record off, oldest first, the last
    /// `REPLACED_KEPT` of them. A killed pane's process reports its end
    /// after the replacement was spawned, so its late events are
    /// recognized by id and ignored. Saved, because a late line written
    /// before a quit is applied after the relaunch.
    #[serde(default)]
    pub replaced: Vec<Uuid>,
    /// What Dispatch said this session is for, when Dispatch made it.
    /// Set at creation and kept through a kill, resume or move; rule
    /// sets read it, nothing else.
    #[serde(default)]
    pub dispatch_role: Option<DispatchRole>,
}

/// A standing agent's state. The memory is the files in its directory;
/// this is only what Switchboard needs to restart it and to say when its
/// instructions changed under it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Standing {
    /// Owner-created messages follow the record across fresh launches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<super::schedules::Schedule>,
    /// Hash of the instructions file as of the last launch; a different
    /// current hash is "stale".
    #[serde(default)]
    pub seed_hash: Option<String>,
    /// How many times it has been restarted into a fresh session.
    #[serde(default)]
    pub restart_count: u32,
    /// Modified time of `handoff.md` when last seen.
    #[serde(default)]
    pub handoff_at: Option<SystemTime>,
    /// The launch prompt is owed to the current session: set by each
    /// launch, cleared when the prompt is sent. Persisted, so a relaunch
    /// of the app between the spawn and the send does not lose it.
    #[serde(default)]
    pub brief_pending: bool,
    /// Silent replies (`core::standing::SILENT_REPLY` to a wake no person
    /// opened) since the last reply that was shown. `None` once a reply
    /// is shown, a person types, or the session starts over.
    #[serde(default)]
    pub silent: Option<SilentRun>,
    /// When the agent last finished a turn that was not silent: the time
    /// lists order and age the row by while a wake runs or after a
    /// silent one, so a no-news wake does not move it.
    #[serde(default)]
    pub replied_at: Option<SystemTime>,
    /// Each launch of a Claude Code agent asks for Remote Control under
    /// the agent's name. Only asks: an ineligible login starts the
    /// session without it, and nothing reports that.
    #[serde(default)]
    pub remote_control: bool,
    /// Whether the last prepared launch asked for Remote Control, so
    /// the card can tell a setting changed since the pane started.
    /// Persisted because the pane outlives the app.
    #[serde(default)]
    pub remote_control_launched: bool,
}

/// A run of silent replies: how many, and when the last one came.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SilentRun {
    /// Silent replies in the run.
    pub count: u32,
    /// When the latest one finished, if known.
    #[serde(default)]
    pub last: Option<SystemTime>,
}

/// How long background work may hold a stopped agent: a dev server or a
/// monitor may never finish, so the hold has to end somewhere.
pub const BACKGROUND_HOLD: Duration = Duration::from_mins(30);

/// The longest a one-shot wakeup may hold a stopped agent: an hour, the
/// longest `ScheduleWakeup` delay, plus the runtime's rounding up to a
/// whole minute and its slack. A fire time past it is a schedule whose
/// minute had already gone by at the `Stop` (rolled to the next day), a
/// `CronCreate` days out, or a DST gap; none of those should hold an
/// attempt open for a day.
pub const WAKEUP_HOLD: Duration = Duration::from_mins(65);

/// Background work and wakeups a Stop listed (`spikes/20-stop-pending`):
/// kinds and fire times only, never a task's description or command or
/// a cron's prompt, which are the owner's text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopPending {
    /// One per background task: `subagent general-purpose`, `shell`,
    /// `monitor`, `workflow`.
    pub tasks: Vec<String>,
    /// One per session cron (`ScheduleWakeup`, `CronCreate`, `/loop`).
    pub wakeups: Vec<Wakeup>,
}

/// One session cron a Stop listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wakeup {
    /// A one-shot cron's fire time; `None` for a recurring one or a
    /// schedule the adapter could not read.
    pub fire_at: Option<SystemTime>,
    /// True for a cron that fires on every match of its schedule, which
    /// has no single fire time to wait for.
    pub recurring: bool,
}

impl StopPending {
    /// True when the Stop listed nothing in flight.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.wakeups.is_empty()
    }

    /// Until when a Stop at `stop` that reported this is not the end of
    /// the work: a one-shot wakeup's fire time plus `STOP_GRACE`, never
    /// past `stop + WAKEUP_HOLD`, and `stop + BACKGROUND_HOLD` for tasks,
    /// a recurring cron or an unreadable one; the later of the two.
    /// `None` when nothing is pending.
    #[must_use]
    pub fn held_until(&self, stop: SystemTime) -> Option<SystemTime> {
        let capped = !self.tasks.is_empty()
            || self
                .wakeups
                .iter()
                .any(|w| w.recurring || w.fire_at.is_none());
        let cap = capped.then(|| stop + BACKGROUND_HOLD);
        let wakeup = self
            .wakeups
            .iter()
            .filter(|w| !w.recurring)
            .filter_map(|w| w.fire_at)
            .max()
            .map(|at| (at + crate::core::workflow::STOP_GRACE).min(stop + WAKEUP_HOLD));
        cap.max(wakeup)
    }

    /// One label per entry, for a card or a view: the task labels, then
    /// `wakeup` or `recurring wakeup` per cron.
    #[must_use]
    pub fn labels(&self) -> Vec<String> {
        let wakeups = self.wakeups.iter().map(|w| {
            if w.recurring {
                "recurring wakeup".to_string()
            } else {
                "wakeup".to_string()
            }
        });
        self.tasks.iter().cloned().chain(wakeups).collect()
    }

    /// The earliest one-shot wakeup's fire time.
    #[must_use]
    pub fn next_wakeup(&self) -> Option<SystemTime> {
        self.wakeups
            .iter()
            .filter(|w| !w.recurring)
            .filter_map(|w| w.fire_at)
            .min()
    }
}

/// A session's own question to the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    /// One line, trimmed and capped at `ASK_MAX_CHARS`.
    pub message: String,
    /// When the app took it. A prompt submitted before this does not
    /// answer it.
    pub at: SystemTime,
    /// How the owner answers. Absent in older files, which read as `Note`.
    #[serde(default)]
    pub kind: AskKind,
    /// The owner's answer, waiting for the turn to end; dropped once sent.
    #[serde(default)]
    pub answer: Option<String>,
}

impl Ask {
    /// A plain ask: shown and dismissed, never answered on the card.
    #[must_use]
    pub fn note(message: impl Into<String>, at: SystemTime) -> Self {
        Self {
            message: message.into(),
            at,
            kind: AskKind::Note,
            answer: None,
        }
    }
}

/// What an ask takes for an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AskKind {
    /// A plain ask: shown, dismissed, never answered on the card.
    #[default]
    Note,
    /// Yes or No.
    Confirm,
    /// One of these, in order.
    Choice(Vec<String>),
    /// One line of the owner's own.
    Text,
}

/// The longest message an ask keeps, in characters, before the "…".
pub const ASK_MAX_CHARS: usize = 200;

/// How many options a choice ask may offer.
pub const ASK_CHOICES_MAX: usize = 6;

/// The longest option a choice ask keeps, in characters, before the "…".
pub const ASK_CHOICE_MAX_CHARS: usize = 60;

/// How many replaced Claude Code session ids a record keeps.
pub const REPLACED_KEPT: usize = 8;

/// How many runs a record keeps; the logs of older ones are deleted
/// with them.
pub const RUNS_KEPT: usize = 20;

/// One execution of a command or service: when it ran, how it ended,
/// where its output is, and the files it declared and produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// 1-based, counting up for the record's life.
    pub n: u32,
    pub started: SystemTime,
    /// Set by the host poll that sees the pane exit, or the reconcile
    /// that finds it gone.
    #[serde(default)]
    pub ended: Option<SystemTime>,
    /// The exit code, when the host reported one.
    #[serde(default)]
    pub exit: Option<i32>,
    /// The run's log file name under the data directory's `scrollback/`.
    pub log: String,
    /// Files matching the record's `outputs` that were modified during
    /// the run, absolute, found when the run ended.
    #[serde(default)]
    pub artifacts: Vec<PathBuf>,
}

impl Run {
    /// How long the run took, or has been running as of `now`.
    #[must_use]
    pub fn duration(&self, now: SystemTime) -> Option<std::time::Duration> {
        self.ended.unwrap_or(now).duration_since(self.started).ok()
    }
    /// Still running as far as the record knows.
    #[must_use]
    pub fn open(&self) -> bool {
        self.ended.is_none()
    }
}

/// A discard cut the conversation back to before one of the user's
/// prompts, in place: the record resumes through a copy and this keeps
/// what it resumed through before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discarded {
    /// The handle the session resumed through before the discard; the
    /// provider's file behind it is never touched.
    pub previous: ResumeHandle,
    /// The turn the conversation was cut before.
    pub before: usize,
    /// That turn's prompt, primed as the draft.
    pub prompt: String,
}

/// Where a defined record's definition stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// A user-created record: nothing to approve.
    NotApplicable,
    /// Listed from the file, never approved.
    Pending,
    Approved,
    /// Approved once, but the definition changed since.
    Changed,
    /// No longer in the file.
    Orphaned,
}

impl SessionRecord {
    /// Move the record to `next`, remembering the outgoing Claude Code
    /// session id in `replaced` unless `next` is that same id, and taking
    /// the incoming one off the list. A Codex handle never enters it.
    pub fn replace_resume(&mut self, next: Option<ResumeHandle>) {
        let outgoing = claude_id(self.resume.as_ref());
        let incoming = claude_id(next.as_ref());
        if let Some(old) = outgoing
            && incoming != Some(old)
            && !self.replaced.contains(&old)
        {
            self.replaced.push(old);
            if self.replaced.len() > REPLACED_KEPT {
                let excess = self.replaced.len() - REPLACED_KEPT;
                self.replaced.drain(..excess);
            }
        }
        if let Some(new) = incoming {
            self.replaced.retain(|id| *id != new);
        }
        self.resume = next;
    }

    /// The most recent run, if the record ever ran.
    #[must_use]
    pub fn last_run(&self) -> Option<&Run> {
        self.runs.last()
    }

    /// Until when the last Stop's pending work holds this agent
    /// (`StopPending::held_until`), or `None` when nothing does.
    #[must_use]
    pub fn held_until(&self) -> Option<SystemTime> {
        self.pending_at_stop
            .as_ref()
            .zip(self.last_stop_at)
            .and_then(|(pending, stop)| pending.held_until(stop))
    }
    #[must_use]
    pub fn approval(&self) -> Approval {
        match &self.source {
            None => Approval::NotApplicable,
            Some(d) if d.orphaned => Approval::Orphaned,
            Some(d) => match &self.approved_hash {
                None => Approval::Pending,
                Some(h) if *h == d.hash => Approval::Approved,
                Some(_) => Approval::Changed,
            },
        }
    }
    /// Whether a return resumes a conversation: an agent with a resume
    /// handle that has not been found missing. A return on any other
    /// record launches it fresh, with its first prompt again.
    #[must_use]
    pub fn resumable(&self) -> bool {
        matches!(self.kind, SessionKind::Agent(_)) && self.resume.is_some() && !self.not_resumable
    }
    /// Whether the record may be launched at all.
    #[must_use]
    pub fn runnable(&self) -> bool {
        matches!(
            self.approval(),
            Approval::NotApplicable | Approval::Approved
        )
    }
    /// Autostart as the reconcile sees it: the user's own flag for their
    /// records, the file's request for defined ones once approved.
    #[must_use]
    pub fn effective_autostart(&self) -> bool {
        match &self.source {
            None => self.autostart,
            Some(d) => d.autostart && self.runnable(),
        }
    }
}

/// What the definition file said about a record, as last read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definition {
    /// The entry's name in the file; the join key across reads.
    pub name: String,
    /// Content hash of the entry (`core::entry_hash`).
    pub hash: String,
    /// Variable names the entry asks for (never values).
    #[serde(default)]
    pub env: Vec<String>,
    /// The file asked for autostart; honored only once approved.
    #[serde(default)]
    pub autostart: bool,
    /// The entry is gone from the file; the record stays for its history.
    #[serde(default)]
    pub orphaned: bool,
}

/// One project with its sessions: one file in the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub schema_version: u32,
    pub project: Project,
    #[serde(default)]
    pub sessions: Vec<SessionRecord>,
    #[serde(default)]
    pub workflows: Vec<WorkflowRun>,
}

impl Workspace {
    #[must_use]
    pub fn new(project: Project) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            project,
            sessions: Vec::new(),
            workflows: Vec::new(),
        }
    }
}

/// What a session card shows. Derived, never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardState {
    /// Record exists, no host process. Click brings it back.
    NotRunning,
    /// Provider transcript is gone or a resume failed.
    NotResumable,
    /// A Claude Code pane is up but no hook has reported yet.
    Starting,
    Working,
    WaitingOnYou,
    /// Alive at a prompt, nothing pending.
    Idle,
    /// Process ended; pane kept.
    Exited(Option<i32>),
}

impl CardState {
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::NotRunning => "not running".into(),
            Self::NotResumable => "not resumable".into(),
            Self::Starting => "starting".into(),
            Self::Working => switchboard_control::CARD_WORKING.into(),
            Self::WaitingOnYou => "waiting on you".into(),
            Self::Idle => switchboard_control::CARD_IDLE.into(),
            Self::Exited(Some(c)) => format!("exited ({c})"),
            Self::Exited(None) => "exited".into(),
        }
    }
    /// Sort key: waiting first, then working, starting, idle, exited,
    /// not running.
    #[must_use]
    pub fn rank(&self) -> u8 {
        match self {
            Self::WaitingOnYou => 0,
            Self::Working => 1,
            Self::Starting => 2,
            Self::Idle => 3,
            Self::Exited(_) => 4,
            Self::NotRunning => 5,
            Self::NotResumable => 6,
        }
    }
}
