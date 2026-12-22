//! egui drawing. Reads state from the core, turns widget events into
//! actions, and nothing else. Logic that is not about pixels belongs in
//! the core.
//!
//! Every frame `draw` takes the UI's own transient state out of the app,
//! draws each widget against the core's read model while collecting the
//! actions those widgets produced, then puts the state back and dispatches
//! the actions. Collecting first keeps the borrow checker happy: drawing
//! needs `&AppCore` and `&mut UiState` at the same time, dispatching needs
//! `&mut SwitchboardApp`, and the two never overlap.

mod board;
mod card_links;
mod cards;
mod carousel;
pub mod config;
pub mod dialogs;
mod diff;
pub mod dispatch;
pub mod document;
pub mod env;
pub mod files;
pub mod hosts;
pub mod items;
pub mod lan;
pub mod markdown;
pub mod notes;
pub mod palette;
mod panes;
pub mod popout;
pub mod prompt_box;
mod rail;
pub mod remote;
mod run;
mod runbar;
pub mod runs;
mod schedules;
mod session;
mod switchboard;
mod switcher;
pub mod theme;
pub mod ticket;
mod ticket_pane;
pub mod updates;
pub mod whats_new;
pub mod workflow;
pub mod working_set;
pub mod zoom;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::SystemTime;

use egui::{Key, Modifiers, RichText, Ui};

use crate::app::{Services, SwitchboardApp};
use crate::content::ConversationCache;
use crate::core::{
    AppAction, AppCore, PinTarget, ProjectId, RecordId, SessionKind, SetId, SideTab, ThemeMode,
    UiRequest, View, WindowFrame, WorkflowId,
};

pub use dialogs::{AddProjectDraft, NewSessionDraft};
pub use session::EmbeddedTerminal;

/// Names one window: its surface and, for a session's own window, that
/// session. A terminal claim carries it because egui can run a window's
/// callback again within a frame, and that second pass must draw the
/// terminal too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowId {
    /// The window's surface.
    pub surface: Surface,
    /// The session the window belongs to, `None` for the main window.
    pub popout: Option<RecordId>,
}

/// The window a frame is drawing into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Surface {
    #[default]
    Main,
    /// The Dispatch page's own window.
    DispatchWindow,
}

/// What the conversation looked like when an edited file's diff was last
/// asked for: its end and its turn count.
type EditedRead = (Option<SystemTime>, usize);

/// State the UI owns between frames: dialog drafts, text being edited,
/// embedded terminals. Nothing here is persisted or read by the core.
// A bag of independent flags for unrelated views, not a state machine
// in disguise.
#[allow(clippy::struct_excessive_bools)]
pub struct UiState {
    /// What the Dispatch tickets side panes keep between frames.
    pub ticket_pane: ticket_pane::TicketPaneUi,
    /// Create real `egui_term` backends for shell sessions. Tests set
    /// this to `false` so nothing is spawned.
    pub embed_terminals: bool,
    /// `switchboard-item` as a standing agent types it, by name or by
    /// absolute path, when it is installed beside the app; the
    /// instructions preview shows the base text with it.
    /// Set once at startup.
    pub item_helper: Option<std::path::PathBuf>,
    /// The host's log file, when it opened; Settings offers to reveal
    /// it. Set once at startup.
    pub log_file: Option<std::path::PathBuf>,
    /// One-line captions per session (last output), filled by the app.
    pub captions: HashMap<RecordId, String>,
    /// Screen snapshots per session, filled by the app; shown read-only
    /// for agent sessions and for sessions that are not running.
    pub snapshots: HashMap<RecordId, String>,
    /// The egui input time, in seconds, at which each session's unbroken
    /// spell of transcript reading began. Kept by the app's `logic`; the
    /// conversation's "Updating…" waits on it.
    pub reading_since: HashMap<RecordId, f64>,
    /// Agent messages with the file paths they name made links, by
    /// record and message text; pruned when the conversation is re-read.
    pub file_links: crate::core::file_refs::Cache,
    /// Working-set card texts with the file paths they name made links,
    /// by card and text; kept apart from `file_links`, which is pruned
    /// against one conversation.
    pub card_links: card_links::Cache,
    /// Open every turn's activity list instead of just the summary line.
    pub expand_activity: bool,
    /// The last `expand_activity` value pushed into the collapsing
    /// headers; they follow the toggle only on the frame it changes, so
    /// individual sections can still be opened and closed by hand.
    pub expand_applied: Option<bool>,
    /// Show the raw pane as a panel under an agent's message box.
    pub terminal_open: bool,
    /// Variable names the project's environment defines, for the Run
    /// tab's "not defined" marks: project, when resolved, names.
    pub run_env: Option<(ProjectId, std::time::Instant, Vec<String>)>,
    /// The request number of the last `document_line` the document view
    /// scrolled to, so later frames leave the scroll to the user; taken
    /// when the line is gone, to bring the next view back to the top.
    pub document_scrolled: Option<u64>,
    /// Layout cache for the markdown in final responses.
    pub markdown: egui_commonmark::CommonMarkCache,
    pub add_project: Option<AddProjectDraft>,
    pub new_session: Option<NewSessionDraft>,
    schedules: Option<schedules::Board>,
    new_standing: Option<dialogs::StandingDraft>,
    /// Notes text being edited in the session view, with its record.
    pub notes_draft: Option<(RecordId, String)>,
    /// A session name being edited in the session header.
    pub rename_draft: Option<(RecordId, String)>,
    /// The Dispatch console's command line being typed.
    pub dispatch_console_draft: String,
    /// The detached Dispatch window has its own worktree dialog.
    pub dispatch_settings: bool,
    pub dispatch_tools: bool,
    pub worktree_draft: String,
    /// A note typed under a decision, by ticket and decision id, sent with the
    /// answer; a send-back from a human gate carries it to the agent.
    pub dispatch_note_drafts: HashMap<(String, String), String>,
    /// Whether a decision's question is shown past its first paragraph,
    /// by ticket and decision id (decision ids repeat across tickets),
    /// when the owner has toggled it; otherwise it follows the line count.
    pub dispatch_question_folds: std::collections::HashMap<String, bool>,
    /// The artifact the ticket page is showing.
    pub dispatch_artifact: Option<PathBuf>,
    /// The feedback box to focus, asked for until it holds the focus:
    /// the card's "Revise…" asks for the Plan tab's box, and egui takes
    /// a focus requested in the frame of a click outside the box away
    /// again.
    pub focus_feedback: Option<egui::Id>,
    /// The tab each ticket's page shows; the timeline when none.
    pub dispatch_ticket_tabs: HashMap<String, ticket::TicketTab>,
    /// Each ticket lane's branch changes, read on a thread, by ticket
    /// and lane.
    pub ticket_changes: HashMap<(String, String), ticket::ChangesScan>,
    /// The changed file whose diff is open, by ticket and lane.
    pub ticket_diff_open: HashMap<(String, String), String>,
    /// Folds of unchanged lines the owner expanded, as ticket, lane,
    /// path and the new-side number of the fold's first line.
    pub diff_unfolded: HashSet<(String, String, String, Option<u32>)>,
    /// The Dispatch project the page is narrowed to; every one when none.
    pub dispatch_project: Option<String>,
    /// How the ticket table is narrowed and ordered.
    pub dispatch_listing: crate::core::TicketListing,
    /// The default fold has been applied once to the Waiting on you
    /// section, when the first status arrived. Not before it: there is
    /// nothing to count until then, and egui would remember an empty
    /// section as open.
    pub dispatch_waiting_fold_set: bool,
    /// Options ticked so far on decisions that take several, by
    /// decision id; started from the recommendation.
    pub dispatch_choices: HashMap<String, Vec<String>>,
    /// Which window is being drawn: the Dispatch window has navigation
    /// of its own (`dispatch_window_ticket`), the main window the stack.
    pub surface: Surface,
    pub dispatch_window_ticket: Option<String>,
    /// The Dispatch window's frame as last seen and since when, and its
    /// opening geometry, like a pop-out's.
    pub dispatch_frame: Option<(WindowFrame, std::time::Instant)>,
    pub dispatch_opened: Option<Option<(egui::Pos2, egui::Vec2)>>,
    /// The file side per project: tree, finder, index.
    pub files: HashMap<ProjectId, files::FilesState>,
    /// The document on screen, loaded once per path and file time.
    pub preview: Option<document::Preview>,
    /// The editor command being edited in the Settings window.
    pub editor_draft: Option<String>,
    /// The quick-switcher, while open.
    pub palette: Option<palette::PaletteDraft>,
    /// The Environment dialog, while open.
    pub env_dialog: Option<env::EnvDraft>,
    /// The Remote devices dialog, while open.
    pub remote_dialog: Option<remote::RemoteDraft>,
    /// The Paired hosts dialog, while open.
    pub hosts_dialog: Option<hosts::HostsDraft>,
    /// The What's new dialog, while open.
    pub whats_new_dialog: bool,
    /// The Local network dialog, while open.
    pub lan_dialog: bool,
    /// The project config editor, while open.
    pub config_dialog: Option<config::ConfigDraft>,
    /// A standing agent's instructions editor, while open.
    pub standing_dialog: Option<config::StandingDraft>,
    /// The "Review a plan" dialog while it is open.
    pub review_dialog: Option<workflow::ReviewDraft>,
    /// Which round each review page shows, its diff toggle, its note.
    pub review_views: workflow::ReviewViews,
    /// The review whose cleanup awaits confirmation.
    pub confirm_cleanup: Option<WorkflowId>,
    /// The Dispatch ticket whose close awaits confirmation.
    pub confirm_close_ticket: Option<String>,
    /// The project whose new supervisor session awaits confirmation: it
    /// kills the current one.
    pub confirm_supervisor_fresh: Option<String>,
    /// The confirmation for restarting the tmux server is open.
    pub confirm_host_restart: bool,
    /// Run logs read from disk, by record and run, with the file time
    /// they were read at.
    pub run_logs: HashMap<(RecordId, u32), (Option<SystemTime>, String)>,
    /// The run a command's page shows; the latest when unset.
    pub run_selected: HashMap<RecordId, u32>,
    /// What a command's card body shows: its output or one artifact.
    pub run_modes: HashMap<RecordId, runs::RunCardMode>,
    /// PDF pages rasterized for preview, by file.
    pub pdf_renders: HashMap<PathBuf, document::PdfRender>,
    /// One message shown unformatted in a dialog ("View raw"), while
    /// open. The way to read a message whose Markdown renders badly.
    pub raw_message: Option<String>,
    /// The web links of one message, shown as a clickable list in a
    /// dialog ("View links"), while open.
    pub message_links: Option<Vec<String>>,
    /// How the message dialog shows its text; kept between openings.
    pub message_view: dialogs::MessageView,
    /// How many grid units the working set fits across right now, so
    /// a card added from another view lands where it will be seen.
    pub working_set_columns: u32,
    /// Arrange mode of the working set and the drag under way.
    pub arrange: working_set::Arrange,
    /// Whose side panes are being drawn right now (a carousel's or a
    /// session view's), so a file link in a session view goes to them
    /// and a session's header knows whether to draw the pane toggles.
    pub pane_holder: Option<crate::core::PaneHolder>,
    /// Whether the left and right panes of `pane_holder` are folded this
    /// frame, for the session header's toggles.
    pub pane_folded: [bool; 2],
    /// The last line each pane scrolled to, with its file and the link
    /// request it answered, so a line is scrolled to once per request.
    pub pane_lines:
        HashMap<(crate::core::PaneHolder, crate::core::PaneSlot), (PathBuf, Option<u32>, u64)>,
    /// The session being drawn in a carousel side pane right now: it
    /// never shows the raw pane, which is one flag for every session
    /// view, and its message box is never the I key's target.
    pub in_pane: Option<RecordId>,
    /// The session whose message box takes focus when it is next drawn
    /// as a carousel's card (the I and Enter keys).
    pub focus_message: Option<RecordId>,
    /// The edited file each session's edited-files pane has open.
    pub edited_selected: HashMap<RecordId, PathBuf>,
    /// What the conversation looked like when each edited file's diff
    /// was last asked for: its end and its turn count.
    pub edited_read: HashMap<(RecordId, PathBuf), EditedRead>,
    /// The selected card the working set grid last scrolled to, so it
    /// follows a change of selection and leaves a manual scroll alone.
    pub followed_card: Option<(SetId, PinTarget)>,
    /// The view the rail last scrolled to, so the rail follows a change
    /// of selection and leaves a manual scroll alone.
    pub rail_followed: Option<View>,
    /// What the core asked the UI to show (the radial menu's View and
    /// Terminal), served by the next frame.
    pub requests: Vec<UiRequest>,
    /// The session whose live pane the Terminal dialog shows.
    pub pane_dialog: Option<RecordId>,
    /// Where the controller's message jumps stand in a conversation:
    /// the session and the turn index, or the turns' count for the end.
    pub turn_cursor: Option<(RecordId, usize)>,
    /// The turn to scroll to the top on the next draw of its
    /// conversation, from a jump; the turns' count means the end.
    pub jump_to_turn: Option<usize>,
    /// The Prompt Box preview panel's place, tracked per opening.
    pub preview_panel: prompt_box::PreviewPanel,
    /// The attached displays for the launch hold, read once from `AppKit`
    /// so its per-frame check does not ask again. Later window opens read
    /// the list afresh.
    pub displays: Option<Vec<crate::core::window_fit::Display>>,
    /// Previews for the working set's file cards, one per path.
    pub previews: HashMap<PathBuf, Option<document::Preview>>,
    /// How each file card shows its file: rendered or raw, wrapped or
    /// scrolling sideways.
    pub file_modes: HashMap<PathBuf, working_set::FileMode>,
    /// A working set's name being edited in its header.
    pub set_rename: Option<(SetId, String)>,
    /// A rule set's hours being typed in its header, until committed.
    pub set_hours: Option<(SetId, String)>,
    /// The working set whose deletion is being confirmed.
    pub delete_set: Option<SetId>,
    /// The space name dialog: a new space (`None`) or a rename, with
    /// the draft name.
    pub space_editor: Option<(Option<crate::core::SpaceId>, String)>,
    /// Messages being composed, one per session, so switching away and
    /// back does not lose a half-written prompt.
    pub input_drafts: HashMap<RecordId, String>,
    /// Sessions with a message from their box on its way to the pane.
    /// The draft stays in the box until the pane has it, so Send is inert
    /// meanwhile: a second press would send the same text twice.
    pub sending: HashSet<RecordId>,
    /// Answers being typed to a session's text ask, with the time of
    /// the ask each was typed for; apart from `input_drafts`, which a
    /// send the owner makes clears.
    pub ask_drafts: HashMap<RecordId, (SystemTime, String)>,
    /// Options chosen on an items card and not yet sent: `(agent as
    /// drawn, item key)` to the option word. Send takes them all at once.
    pub item_staged: crate::core::items::Staged,
    /// The text of each "other" chosen on an items card, keyed as
    /// `item_staged`; dropped when its row stops waiting.
    pub item_own: crate::core::items::Staged,
    /// Each items card's message box, by lower-case agent name. Cleared
    /// by a Send; a message the core could not type comes back here.
    pub item_messages: HashMap<String, String>,
    /// Items card rows whose detail and history are open, keyed as
    /// `item_staged`. Folds start shut and nothing opens them all: an
    /// open detail is laid out every frame.
    pub item_unfolded: HashSet<(String, String)>,
    /// By agent as drawn, how many closed items its card lists; no entry
    /// means the closed list is shut.
    pub item_closed: HashMap<String, usize>,
    /// Prompts primed for a session's Prompt Box editor (a clone's or a
    /// discard's, or an editor Send that found no pane, from the core; or
    /// one whose write failed, which the app puts back), taken when that
    /// editor is next drawn.
    /// Separate from the drafts, which the cards' quick-send lines share.
    pub primed: HashMap<RecordId, String>,
    /// Embedded terminals, only for the panes drawn last frame: a
    /// session's own, or the agent at work on a review page.
    pub terminals: HashMap<RecordId, EmbeddedTerminal>,
    /// The terminals drawn this frame, each with the window that drew it
    /// (see [`UiState::claim_terminal`]); the rest are dropped at the
    /// next frame's start, which detaches their tmux client.
    pub terminals_drawn: HashMap<RecordId, WindowId>,
    /// Session windows the core asked to raise; `logic` brings them to
    /// the front, even while the main window is hidden.
    pub focus_windows: Vec<RecordId>,
    /// The session whose own window is being drawn right now, so the
    /// page knows it is not in the main window.
    pub in_popout: Option<RecordId>,
    /// Each conversation each window drew on the previous pass and on
    /// this one, as (window, record), the main window being `None`, so a
    /// session just opened, or come back to, starts scrolled to its end.
    /// A window can draw several: a session and the sessions in its side
    /// panes. A pass showing only the loading line drew no conversation,
    /// so the jump waits for the first one that does.
    pub conversation_was: HashSet<(Option<RecordId>, RecordId)>,
    pub conversation_now: HashSet<(Option<RecordId>, RecordId)>,
    /// Each session window's frame as last seen and since when, so a
    /// move is saved once it settles.
    pub popout_frames: HashMap<RecordId, (WindowFrame, std::time::Instant)>,
    /// Where each session window was opened, in its own zoomed points,
    /// kept for the life of the window: egui re-sends a builder's
    /// position whenever it changes, which would drag a window back to
    /// its saved place as its zoom changes between displays.
    pub popout_opened: HashMap<RecordId, Option<(egui::Pos2, egui::Vec2)>>,
    /// The main window's frame as last seen and since when, so a move
    /// is saved once it settles.
    pub main_frame: Option<(WindowFrame, std::time::Instant)>,
    /// When the first frame was drawn: for a moment after launch the
    /// main window is put back at its saved frame if the system moved
    /// it (a Dock launch drags a new window onto the Dock's display).
    pub first_frame: Option<std::time::Instant>,
    /// The main window's outer size, title bar included, in native
    /// points, that a script line asked for: held during the launch
    /// hold, and the run then saves no main window frame.
    pub window_size: Option<(i32, i32)>,
    /// The `screenshot <file>` line's request, taken in `App::logic`;
    /// not kept across a relaunch.
    pub screenshot: Option<crate::screenshot::Pending>,
    /// The widget that had focus at the end of the last frame. egui
    /// drops focus on Escape before the frame runs, so this is how the
    /// Escape that left a text field is told from one meant as Back.
    pub had_focus: Option<egui::Id>,
    /// The field an Escape left in this frame, set by `keyboard` on
    /// every main-window frame so it never outlives its frame. A
    /// [`rename_field`] or a rule set's hours field with this id
    /// cancels; egui has already blurred it, and the gate has spent the key. It names the field that had
    /// focus rather than following an open draft, because a draft
    /// outlives its editor (navigating away, a pop-out).
    pub cancel_rename: Option<egui::Id>,
    /// The main window's zoom factor as of the end of the last frame,
    /// put back before its next pass (see `ui/zoom.rs`).
    pub main_zoom: Option<f32>,
    /// The zoom, in percent, of the pop-out the pointer is over this
    /// frame, left installed once the frame ends.
    pub zoom_under_pointer: Option<u32>,
    /// The theme last pushed into egui; pushed again only when it changes.
    pub applied_theme: Option<ThemeMode>,
    /// Whether the main window has been told to make its `NSWindow`
    /// opaque; sent once, on the first frame.
    pub opaque_sent: bool,
    /// The Prompt Box editors of agent sessions and the voice runtime.
    pub prompt_boxes: prompt_box::PromptBoxes,
    /// The preferences window, with its search and selected section.
    pub preferences: Option<switcher::Preferences>,
    pub voice_draft: Option<switcher::VoiceDraft>,
    next_terminal_id: u64,
}

impl UiState {
    pub(crate) fn open_schedules(&mut self) {
        self.schedules = Some(schedules::Board::default());
    }

    /// Take `record`'s terminal for the window being drawn; `false` when
    /// another window drew it first this frame. There is one terminal per
    /// record and every draw resizes it, so two windows would fight over
    /// its size.
    fn claim_terminal(&mut self, record: RecordId) -> bool {
        let window = WindowId {
            surface: self.surface,
            popout: self.in_popout,
        };
        *self.terminals_drawn.entry(record).or_insert(window) == window
    }
}

impl Default for UiState {
    #[allow(clippy::too_many_lines)] // one line per field
    fn default() -> Self {
        Self {
            embed_terminals: true,
            item_helper: None,
            log_file: None,
            captions: HashMap::new(),
            snapshots: HashMap::new(),
            reading_since: HashMap::new(),
            expand_activity: false,
            expand_applied: None,
            terminal_open: false,
            run_env: None,
            markdown: egui_commonmark::CommonMarkCache::default(),
            file_links: crate::core::file_refs::Cache::new(),
            card_links: card_links::Cache::new(),
            document_scrolled: None,
            add_project: None,
            new_session: None,
            schedules: None,
            new_standing: None,
            notes_draft: None,
            rename_draft: None,
            dispatch_console_draft: String::new(),
            dispatch_settings: false,
            dispatch_tools: false,
            worktree_draft: String::new(),
            dispatch_note_drafts: std::collections::HashMap::new(),
            dispatch_question_folds: std::collections::HashMap::new(),
            dispatch_artifact: None,
            focus_feedback: None,
            dispatch_ticket_tabs: HashMap::new(),
            ticket_changes: HashMap::new(),
            ticket_diff_open: HashMap::new(),
            diff_unfolded: HashSet::new(),
            dispatch_project: None,
            dispatch_listing: crate::core::TicketListing::default(),
            dispatch_waiting_fold_set: false,
            dispatch_choices: HashMap::new(),
            surface: Surface::Main,
            dispatch_window_ticket: None,
            dispatch_frame: None,
            dispatch_opened: None,
            files: HashMap::new(),
            preview: None,
            editor_draft: None,
            palette: None,
            env_dialog: None,
            remote_dialog: None,
            hosts_dialog: None,
            whats_new_dialog: false,
            lan_dialog: false,
            config_dialog: None,
            standing_dialog: None,
            review_dialog: None,
            review_views: HashMap::new(),
            confirm_cleanup: None,
            confirm_close_ticket: None,
            confirm_supervisor_fresh: None,
            confirm_host_restart: false,
            run_logs: HashMap::new(),
            run_selected: HashMap::new(),
            run_modes: HashMap::new(),
            pdf_renders: HashMap::new(),
            raw_message: None,
            message_links: None,
            message_view: dialogs::MessageView::Rendered,
            working_set_columns: 24,
            arrange: working_set::Arrange::default(),
            pane_holder: None,
            pane_folded: [false, false],
            pane_lines: HashMap::new(),
            in_pane: None,
            focus_message: None,
            edited_selected: HashMap::new(),
            edited_read: HashMap::new(),
            followed_card: None,
            rail_followed: None,
            requests: Vec::new(),
            pane_dialog: None,
            turn_cursor: None,
            jump_to_turn: None,
            preview_panel: prompt_box::PreviewPanel::default(),
            displays: None,
            previews: HashMap::new(),
            file_modes: HashMap::new(),
            set_rename: None,
            set_hours: None,
            delete_set: None,
            space_editor: None,
            input_drafts: HashMap::new(),
            sending: HashSet::new(),
            ask_drafts: HashMap::new(),
            item_staged: HashMap::new(),
            item_own: HashMap::new(),
            item_messages: HashMap::new(),
            item_unfolded: HashSet::new(),
            item_closed: HashMap::new(),
            primed: HashMap::new(),
            terminals: HashMap::new(),
            applied_theme: None,
            opaque_sent: false,
            prompt_boxes: prompt_box::PromptBoxes::default(),
            preferences: None,
            voice_draft: None,
            next_terminal_id: 0,
            terminals_drawn: HashMap::new(),
            focus_windows: Vec::new(),
            in_popout: None,
            conversation_was: HashSet::new(),
            conversation_now: HashSet::new(),
            popout_frames: HashMap::new(),
            popout_opened: HashMap::new(),
            main_frame: None,
            first_frame: None,
            window_size: None,
            screenshot: None,
            had_focus: None,
            cancel_rename: None,
            main_zoom: None,
            zoom_under_pointer: None,
            ticket_pane: ticket_pane::TicketPaneUi::default(),
        }
    }
}

/// Everything one frame of drawing can see and produce.
pub struct DrawCtx<'a> {
    pub core: &'a AppCore,
    pub services: &'a Services,
    /// The parsed transcripts the app holds.
    pub conversations: &'a ConversationCache,
    pub state: &'a mut UiState,
    /// The port the remote port is bound on, while it is: the one a
    /// pairing invite names (a dev instance overrides the identity's).
    pub remote_port: Option<u16>,
    actions: Vec<AppAction>,
}

impl DrawCtx<'_> {
    /// Queue an action; it is dispatched after the frame is drawn.
    pub fn dispatch(&mut self, action: AppAction) {
        self.actions.push(action);
    }
}

pub fn draw(app: &mut SwitchboardApp, ui: &mut Ui) {
    let mut state = std::mem::take(&mut app.ui_state);
    let actions = {
        let mut cx = DrawCtx {
            core: app.core(),
            services: app.services(),
            conversations: &app.conversations,
            state: &mut state,
            remote_port: app.remote_addr().map(|a| a.port()),
            actions: Vec::new(),
        };
        draw_frame(&mut cx, ui);
        cx.actions
    };
    app.ui_state = state;
    let columns = app.ui_state.working_set_columns;
    if columns != app.core().view_columns() {
        app.set_view_columns(columns);
    }
    for action in actions {
        // Only a creation from this window should navigate. The core
        // also creates standing agents for scripts and remote devices.
        let created = match &action {
            AppAction::NewStanding { name, .. }
                if app.core().standing_record_named(name).is_none() =>
            {
                Some(name.clone())
            }
            _ => None,
        };
        app.dispatch(action);
        if let Some(name) = created
            && let Some(record) = app.core().standing_record_named(&name)
        {
            app.dispatch(AppAction::ShowSession(record));
            app.dispatch(AppAction::SetSessionPaneContent {
                record,
                slot: crate::core::PaneSlot::Right,
                content: Some(crate::core::PaneContent::Items(name)),
            });
        }
    }
    app.send_editor_prompts();
}

fn draw_frame(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    cx.state.conversation_was = std::mem::take(&mut cx.state.conversation_now);
    cx.state.ticket_pane.begin_frame(ui.ctx());
    let theme = cx.core.settings().theme;
    if cx.state.applied_theme != Some(theme) {
        ui.ctx().set_theme(match theme {
            ThemeMode::Auto => egui::ThemePreference::System,
            ThemeMode::Light => egui::ThemePreference::Light,
            ThemeMode::Dark => egui::ThemePreference::Dark,
        });
        cx.state.applied_theme = Some(theme);
    }
    if !cx.state.opaque_sent {
        // Why the root stays transparent and is made opaque here: see
        // `native_options` in `main.rs`.
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Transparent(false));
        cx.state.opaque_sent = true;
    }
    zoom::main_window(cx, ui.ctx());
    let view = cx.core.view();
    working_set::serve_requests(cx, ui.ctx());
    ticket::drop_stale_close_dialog(cx);
    keyboard(cx, ui, &view);
    if let Some(delay) = prompt_box::pump(cx) {
        ui.ctx().request_repaint_after(delay);
    }

    // An embedded terminal only lives while its pane is on screen: the
    // ones drawn last frame stay, the rest are dropped, which closes the
    // pty, detaches the tmux client, and leaves the session running.
    // Keyed on what was drawn rather than on the view, because a review
    // page and a command page draw panes of their own.
    let drawn = std::mem::take(&mut cx.state.terminals_drawn);
    cx.state.terminals.retain(|id, _| drawn.contains_key(id));

    // The rail's surface fill is the only edge between the columns.
    let palette = theme::palette(ui);
    let rail_fill = palette.surface;
    let page_fill = palette.bg;
    egui::Panel::left("rail")
        .resizable(true)
        .default_size(rail::DEFAULT_WIDTH)
        .size_range(56.0..=360.0)
        .show_separator_line(false)
        .frame(egui::Frame::new().fill(rail_fill))
        .show(ui, |ui| rail::show(cx, ui, &view));
    // The file side lives next to the board, next to the full preview it
    // opens, and, when toggled on, next to a session. The full preview
    // shows the selection itself; elsewhere the side previews inline.
    // Only an agent session has a message box for paths to go to.
    let files_for = match &view {
        View::Board(pid) => Some((*pid, true, None, None)),
        View::Document(pid, _) => Some((*pid, false, None, None)),
        View::Session(id) if cx.core.settings().files_open => cx.core.session(*id).map(|s| {
            let message = matches!(s.kind, crate::core::SessionKind::Agent(_)).then_some(*id);
            (s.project, true, message, Some(*id))
        }),
        View::Session(_)
        | View::Switchboard
        | View::WorkingSet(_)
        | View::Workflow(_)
        | View::Dispatch
        | View::Ticket(_) => None,
    };
    if let Some((pid, inline, message, session)) = files_for {
        side_panel(cx, ui, pid, inline, message, session, None);
    }
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(page_fill)
                .inner_margin(page_margin(&view)),
        )
        .show(ui, |ui| {
            cx.state.working_set_columns = working_set::columns(ui.available_width());
            match view {
                View::Switchboard => switchboard::show(cx, ui),
                View::WorkingSet(set) => working_set::show(cx, ui, set),
                View::Board(pid) => board::show(cx, ui, pid),
                // A session with a window of its own shows only the
                // pointer to it here, so it gets no panes.
                View::Session(id) if cx.core.popped_out(id) => session::show(cx, ui, id),
                View::Session(id) => {
                    panes::columns(cx, ui, crate::core::PaneHolder::Session(id), |cx, ui| {
                        session::show(cx, ui, id);
                    });
                }
                View::Document(pid, path) => document::show(cx, ui, pid, &path),
                View::Workflow(id) => workflow::show(cx, ui, id),
                View::Dispatch | View::Ticket(_) if popout::dispatch_is_elsewhere(cx, &view) => {
                    dispatch::elsewhere(cx, ui);
                }
                View::Dispatch => dispatch::show(cx, ui),
                View::Ticket(id) => ticket::ticket(cx, ui, &id),
            }
        });

    // The session page's radial menu sits mid-window, where the eye
    // already is; a card's is drawn over its card.
    if let Some(menu) = cx.core.radial_menu()
        && menu.kind == crate::core::MenuKind::Session
        && matches!(cx.core.view(), View::Session(_))
    {
        working_set::radial_menu(ui, ui.ctx().content_rect().center(), menu);
    }
    popout::show_all(cx, ui.ctx());
    switcher::toasts(cx, ui.ctx(), None);
    prompt_box::overlays(cx, ui.ctx());
    draw_dialogs(cx, ui.ctx());
    zoom::end_frame(cx, ui.ctx());
    cx.state.had_focus = ui.ctx().memory(egui::Memory::focused);
}

fn draw_dialogs(cx: &mut DrawCtx<'_>, ctx: &egui::Context) {
    switcher::preferences(cx, ctx);
    dialogs::show(cx, ctx);
    schedules::show(cx, ctx);
    palette::show(cx, ctx);
    env::show(cx, ctx);
    remote::show(cx, ctx);
    hosts::show(cx, ctx);
    whats_new::show(cx, ctx);
    lan::show(cx, ctx);
    config::show(cx, ctx);
    config::show_standing(cx, ctx);
    workflow::dialog_show(cx, ctx);
}

/// The side panel (Files, Run, Notes) beside the page: on its right by
/// default, or on its left between the rail and the page.
fn side_panel(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    pid: ProjectId,
    inline: bool,
    message: Option<RecordId>,
    session: Option<RecordId>,
    window: Option<RecordId>,
) {
    // On the left the side sits between the rail and the page, so
    // its wider margin faces the page either way. A session window's
    // panel has an id of its own, so its size is remembered apart from
    // the main window's.
    let on_left = cx.core.settings().side_left;
    let name = if on_left { "files-left" } else { "files" };
    let id = match window {
        Some(w) => egui::Id::unique((name, w)),
        None => egui::Id::unique(name),
    };
    let panel = if on_left {
        egui::Panel::left(id)
    } else {
        egui::Panel::right(id)
    };
    let (left_margin, right_margin) = if on_left { (20, 12) } else { (12, 20) };
    let side = panel
        .resizable(true)
        .default_size(360.0)
        .show_separator_line(false)
        .frame(
            egui::Frame::new()
                .fill(theme::palette(ui).pane)
                .inner_margin(egui::Margin {
                    left: left_margin,
                    right: right_margin,
                    top: 22,
                    bottom: 0,
                }),
        )
        .show(ui, |ui| {
            theme::on_pane(ui);
            let tab = side_tabs(cx, ui, pid, session);
            match (tab, session) {
                (SideTab::Notes, Some(id)) => notes::show(cx, ui, id),
                (SideTab::Files | SideTab::Notes, _) => {
                    files::show(cx, ui, pid, inline, message);
                }
                (SideTab::Run, _) => run::show(cx, ui, pid),
            }
        });
    // In dark the side shares the page's ground, so a hairline on the
    // edge facing the content is what marks it off from it.
    let rect = side.response.rect;
    let edge = if on_left { rect.right() } else { rect.left() };
    ui.painter()
        .vline(edge, rect.y_range(), theme::palette(ui).hairline());
}

/// Sessions and documents fill their area edge to edge (terminal,
/// preview); the board and the switchboard get the page margin.
pub(super) fn page_margin(view: &View) -> egui::Margin {
    match view {
        View::Switchboard
        | View::Board(_)
        | View::WorkingSet(_)
        | View::Workflow(_)
        | View::Dispatch
        | View::Ticket(_) => egui::Margin {
            left: 28,
            right: 28,
            top: 24,
            bottom: 20,
        },
        View::Session(_) | View::Document(..) => egui::Margin {
            left: 24,
            right: 24,
            top: 20,
            bottom: 16,
        },
    }
}

/// The side panel's tab row: Files, Run, and beside a session Notes,
/// the current one in teal, with Refresh at the right of the Files tab.
/// Beside a session a click on the tab already showing closes the side,
/// as its shortcut does. Returns the tab to draw: Notes stays chosen
/// while a board is on screen but the board's side shows Files.
fn side_tabs(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    pid: ProjectId,
    session: Option<RecordId>,
) -> SideTab {
    let closable = session.is_some();
    let tab = match cx.core.settings().side_tab {
        SideTab::Notes if session.is_none() => SideTab::Files,
        tab => tab,
    };
    let p = theme::palette(ui);
    let tabs: &[SideTab] = if closable {
        &[SideTab::Files, SideTab::Run, SideTab::Notes]
    } else {
        &[SideTab::Files, SideTab::Run]
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        for &t in tabs {
            let text = if tab == t {
                RichText::new(t.label())
                    .text_style(theme::strong())
                    .color(p.accent_text)
            } else {
                RichText::new(t.label()).color(p.n600)
            };
            let hint = if tab == t && closable {
                "Click again to close the side"
            } else {
                ""
            };
            if ui
                .add(egui::Button::new(text).frame_when_inactive(false))
                .on_hover_text(hint)
                .clicked()
            {
                if tab != t {
                    cx.dispatch(AppAction::SetSideTab(t));
                } else if closable {
                    cx.dispatch(AppAction::SetFilesOpen(false));
                }
            }
        }
        if tab == SideTab::Files {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let refresh = theme::ghost_muted(ui, "Refresh")
                    .on_hover_text("Re-read the tree and the finder index");
                if refresh.clicked()
                    && let Some(f) = cx.state.files.get_mut(&pid)
                {
                    f.refresh();
                }
            });
        }
    });
    ui.add_space(6.0);
    tab
}

/// Cmd+B, Cmd+R, and Cmd+N each name a tab of the side panel: they
/// show it, opening the side beside a session if it is closed, and a
/// second press on the tab already showing closes the side again.
/// Boards always have the side, so there the keys only switch tabs,
/// and Notes belongs to a session alone. `session` says which of the
/// two the keys are beside.
fn side_tab_keys(cx: &mut DrawCtx<'_>, ctx: &egui::Context, session: bool) {
    for (key, tab) in [
        (Key::B, SideTab::Files),
        (Key::R, SideTab::Run),
        (Key::N, SideTab::Notes),
    ] {
        let allowed = session || tab != SideTab::Notes;
        if !allowed || !ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, key)) {
            continue;
        }
        let settings = cx.core.settings();
        let showing = settings.side_tab == tab;
        if showing && settings.files_open && session {
            cx.dispatch(AppAction::SetFilesOpen(false));
            continue;
        }
        if !showing {
            cx.dispatch(AppAction::SetSideTab(tab));
        }
        if session && !settings.files_open {
            cx.dispatch(AppAction::SetFilesOpen(true));
        }
    }
}

fn dialog_open(state: &UiState) -> bool {
    state.add_project.is_some()
        || state.new_session.is_some()
        || state.new_standing.is_some()
        || state.schedules.is_some()
        || state.palette.is_some()
        || state.env_dialog.is_some()
        || state.remote_dialog.is_some()
        || state.hosts_dialog.is_some()
        || state.whats_new_dialog
        || state.lan_dialog
        || state.config_dialog.is_some()
        || state.standing_dialog.is_some()
        || state.review_dialog.is_some()
        || state.confirm_cleanup.is_some()
        || state.confirm_close_ticket.is_some()
        || state.confirm_supervisor_fresh.is_some()
        || state.confirm_host_restart
        || state.raw_message.is_some()
        || state.message_links.is_some()
        || state.delete_set.is_some()
        || state.pane_dialog.is_some()
        || state.ticket_pane.dialog_open()
}

/// Esc goes back, Cmd+1..9 switch project, Cmd+0 shows the switchboard,
/// Cmd+K opens the quick-switcher, Cmd+B, Cmd+R, and Cmd+N show the
/// Files, Run, and Notes tabs of the side panel (again to close it
/// beside a session; Notes only there),
/// Cmd+T the raw pane under the message box, and Cmd+. sends Escape to
/// the session's terminal. On a working set, h, j, k, l (or the
/// arrows) move the selected card, i or Enter puts the cursor in its
/// "Send a line" field (Esc leaves it), v starts and stops listening
/// into it, and o opens it. A carousel has its own keys
/// (`CAROUSEL_KEYS`), whose chords work with a field focused too.
/// In the main window, an Escape with a text field or the terminal
/// focused is spent (a rename field also cancels on it); with a dialog
/// open it is the dialog's; in a session view Cmd+. is how Escape
/// reaches the pane.
fn keyboard(cx: &mut DrawCtx<'_>, ui: &Ui, view: &View) {
    const DIGITS: [Key; 9] = [
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
        Key::Num8,
        Key::Num9,
    ];
    let ctx = ui.ctx();
    let nothing_focused = ctx.memory(|m| m.focused().is_none());
    let has_dialog = dialog_open(cx.state);

    if cx.state.preferences.is_some() {
        return;
    }
    if !has_dialog && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Comma)) {
        cx.state.preferences = Some(switcher::Preferences::default());
        return;
    }
    if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) {
        cx.state.palette = Some(palette::PaletteDraft::default());
    }
    match view {
        View::Session(_) => side_tab_keys(cx, ctx, true),
        View::Board(_) => side_tab_keys(cx, ctx, false),
        _ => {}
    }
    // Cmd+Shift+P gives the session a window of its own.
    if let View::Session(id) = view
        && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::P))
    {
        cx.dispatch(AppAction::PopOut(*id));
    }
    // Cmd+. is the macOS "stop" key; Escape already means Back here and
    // would also blur the message box.
    if let View::Session(id) = view
        && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Period))
    {
        cx.dispatch(AppAction::Interrupt(*id));
    }
    if matches!(view, View::Session(_))
        && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::T))
    {
        cx.state.terminal_open = !cx.state.terminal_open;
    }
    if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Num0)) {
        cx.dispatch(AppAction::ShowSwitchboard);
    }
    let projects: Vec<_> = cx
        .core
        .projects_in_rail_order()
        .into_iter()
        .map(|p| p.id)
        .collect();
    for (n, key) in DIGITS.iter().enumerate() {
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, *key))
            && let Some(pid) = projects.get(n)
        {
            cx.dispatch(AppAction::ShowBoard(*pid));
        }
    }
    // The Escape that just left a text field is spent: egui blurred the
    // field already, and Back would be a second step the user did not
    // ask for. A dialog's field is different: its Escape closes the
    // dialog, and the dialog takes it itself. The field left is kept as
    // `cancel_rename`, so a rename field or a rule set's hours field can
    // tell its Escape was spent.
    cx.state.cancel_rename = escape_left(ctx, cx.state.had_focus, has_dialog);
    if nothing_focused
        && !has_dialog
        && cx.state.cancel_rename.is_none()
        && *view != View::Switchboard
        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
    {
        cx.dispatch(AppAction::Back);
    }
    if let View::WorkingSet(set) = view
        && !has_dialog
        && is_carousel(cx.core, *set)
    {
        carousel_chords(cx, ctx, *set);
    }
    if let View::Session(id) = view
        && !has_dialog
        && !cx.core.popped_out(*id)
    {
        pane_chords(cx, ctx, crate::core::PaneHolder::Session(*id));
    }
    if let View::WorkingSet(set) = view
        && nothing_focused
        && !has_dialog
    {
        working_set_keys(cx, ctx, *set);
    }
}

/// What a carousel key does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarouselKey {
    /// Show the card before the shown one.
    Previous,
    /// Show the card after the shown one.
    Next,
    /// Open or close the left pane.
    ToggleLeft,
    /// Open or close the right pane.
    ToggleRight,
    /// Show the next card waiting on the user.
    NextWaiting,
}

/// One carousel key: what it does, the bare keys that work while
/// nothing has focus, and the chord that works with a text field or a
/// terminal focused too.
pub struct CarouselBinding {
    /// What the key does.
    pub key: CarouselKey,
    /// Keys with no modifier, taken only while nothing has focus.
    pub bare: &'static [Key],
    /// The chord's modifiers.
    pub chord_modifiers: Modifiers,
    /// The chord's key.
    pub chord_key: Key,
}

/// The carousel's keys, one row each. Bare keys and Cmd+Arrow are taken
/// by a focused field or terminal, Ctrl and Alt chords by a terminal, so
/// the chords are Cmd and Cmd+Shift. The README's key list follows this
/// table.
pub const CAROUSEL_KEYS: [CarouselBinding; 5] = [
    CarouselBinding {
        key: CarouselKey::Previous,
        bare: &[Key::H, Key::ArrowLeft],
        chord_modifiers: Modifiers::COMMAND,
        chord_key: Key::OpenBracket,
    },
    CarouselBinding {
        key: CarouselKey::Next,
        bare: &[Key::L, Key::ArrowRight],
        chord_modifiers: Modifiers::COMMAND,
        chord_key: Key::CloseBracket,
    },
    CarouselBinding {
        key: CarouselKey::ToggleLeft,
        bare: &[],
        chord_modifiers: Modifiers::COMMAND.plus(Modifiers::SHIFT),
        chord_key: Key::H,
    },
    CarouselBinding {
        key: CarouselKey::ToggleRight,
        bare: &[],
        chord_modifiers: Modifiers::COMMAND.plus(Modifiers::SHIFT),
        chord_key: Key::L,
    },
    CarouselBinding {
        key: CarouselKey::NextWaiting,
        bare: &[Key::Y],
        chord_modifiers: Modifiers::COMMAND.plus(Modifiers::SHIFT),
        chord_key: Key::Y,
    },
];

/// The chord of carousel key `key` as a hover text names it, such as
/// `Cmd+Shift+H`, read from `CAROUSEL_KEYS` so a hint cannot name a
/// chord the table no longer has. Every `CarouselKey` has a binding; a
/// missing one is a bug and trips a debug assertion.
#[must_use]
pub fn chord_label(key: CarouselKey) -> String {
    let Some(binding) = CAROUSEL_KEYS.iter().find(|b| b.key == key) else {
        debug_assert!(false, "no CAROUSEL_KEYS binding for {key:?}");
        return String::new();
    };
    let m = binding.chord_modifiers;
    let mut parts = Vec::new();
    if m.command || m.mac_cmd {
        parts.push("Cmd");
    }
    if m.ctrl {
        parts.push("Ctrl");
    }
    if m.alt {
        parts.push("Option");
    }
    if m.shift {
        parts.push("Shift");
    }
    parts.push(binding.chord_key.symbol_or_name());
    parts.join("+")
}

fn is_carousel(core: &crate::core::AppCore, set: SetId) -> bool {
    core.working_set(set)
        .is_some_and(|s| s.layout == crate::core::SetLayout::Carousel)
}

/// The action a carousel key asks for on `set`.
fn carousel_action(key: CarouselKey, set: SetId) -> AppAction {
    use crate::core::PaneSlot;
    use crate::ports::controller::Direction;
    match key {
        CarouselKey::Previous => AppAction::StepCard(Direction::Left),
        CarouselKey::Next => AppAction::StepCard(Direction::Right),
        CarouselKey::ToggleLeft => AppAction::TogglePane {
            set,
            slot: PaneSlot::Left,
        },
        CarouselKey::ToggleRight => AppAction::TogglePane {
            set,
            slot: PaneSlot::Right,
        },
        CarouselKey::NextWaiting => AppAction::NextWaitingCard,
    }
}

/// The carousel's chords, consumed before any widget sees them, so they
/// work with the message box or a terminal focused.
fn carousel_chords(cx: &mut DrawCtx<'_>, ctx: &egui::Context, set: SetId) {
    chords(cx, ctx, |key| Some(carousel_action(key, set)));
}

/// A session view's two pane chords, Cmd+Shift+H and Cmd+Shift+L, from
/// the carousel's table; no other carousel key is taken there, since a
/// lone session has no strip to step along.
fn pane_chords(cx: &mut DrawCtx<'_>, ctx: &egui::Context, holder: crate::core::PaneHolder) {
    use crate::core::PaneSlot;
    chords(cx, ctx, |key| match key {
        CarouselKey::ToggleLeft => Some(panes::toggle_action(holder, PaneSlot::Left)),
        CarouselKey::ToggleRight => Some(panes::toggle_action(holder, PaneSlot::Right)),
        CarouselKey::Previous | CarouselKey::Next | CarouselKey::NextWaiting => None,
    });
}

/// Consume the chord of each `CAROUSEL_KEYS` row `action` has an action
/// for, and dispatch it.
fn chords(
    cx: &mut DrawCtx<'_>,
    ctx: &egui::Context,
    action: impl Fn(CarouselKey) -> Option<AppAction>,
) {
    for binding in &CAROUSEL_KEYS {
        let Some(act) = action(binding.key) else {
            continue;
        };
        if ctx.input_mut(|i| i.consume_key(binding.chord_modifiers, binding.chord_key)) {
            cx.dispatch(act);
        }
    }
}

/// The keys that drive a working set with no hands on the mouse: the
/// same moves as the controller, plus getting into and out of a card.
fn working_set_keys(cx: &mut DrawCtx<'_>, ctx: &egui::Context, set: SetId) {
    use crate::ports::controller::Direction;
    const STEPS: [(Key, Key, Direction); 4] = [
        (Key::H, Key::ArrowLeft, Direction::Left),
        (Key::J, Key::ArrowDown, Direction::Down),
        (Key::K, Key::ArrowUp, Direction::Up),
        (Key::L, Key::ArrowRight, Direction::Right),
    ];
    if is_carousel(cx.core, set) {
        carousel_keys(cx, ctx, set);
        return;
    }
    for (letter, arrow, direction) in STEPS {
        if ctx.input_mut(|i| {
            i.consume_key(Modifiers::NONE, letter) || i.consume_key(Modifiers::NONE, arrow)
        }) {
            cx.dispatch(AppAction::StepCard(direction));
        }
    }
    let Some(PinTarget::Session(id)) = cx.core.active_card(set) else {
        return;
    };
    session_card_keys(cx, ctx, id, |_, ctx, id| {
        ctx.memory_mut(|m| m.request_focus(working_set::send_field_id(id)));
    });
}

/// A carousel's bare keys, while nothing has focus: the table's, then
/// the shown session's keys as on a grid, except that I or Enter asks
/// for the message box to be focused as it is next drawn.
fn carousel_keys(cx: &mut DrawCtx<'_>, ctx: &egui::Context, set: SetId) {
    for binding in &CAROUSEL_KEYS {
        if ctx.input_mut(|i| {
            binding
                .bare
                .iter()
                .any(|k| i.consume_key(Modifiers::NONE, *k))
        }) {
            cx.dispatch(carousel_action(binding.key, set));
        }
    }
    let Some(PinTarget::Session(id)) = cx.core.active_card(set) else {
        return;
    };
    session_card_keys(cx, ctx, id, |cx, _, id| {
        if cx
            .core
            .session(id)
            .is_some_and(|s| matches!(s.kind, SessionKind::Agent(_)))
        {
            cx.state.focus_message = Some(id);
        }
    });
}

/// The keys of a selected session card, grid or carousel: i or Enter
/// calls `focus`, o opens the session, v starts and stops listening.
fn session_card_keys(
    cx: &mut DrawCtx<'_>,
    ctx: &egui::Context,
    id: RecordId,
    focus: impl FnOnce(&mut DrawCtx<'_>, &egui::Context, RecordId),
) {
    if ctx.input_mut(|i| {
        i.consume_key(Modifiers::NONE, Key::I) || i.consume_key(Modifiers::NONE, Key::Enter)
    }) {
        focus(cx, ctx, id);
    }
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::O)) {
        cx.dispatch(AppAction::ShowSession(id));
    }
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::V))
        && cx.core.settings().prompt_box
        && let Some(record) = cx.core.session(id).cloned()
        && matches!(record.kind, SessionKind::Agent(_))
    {
        prompt_box::toggle_listening(cx, &record);
    }
}

/// How far a held stick scrolls this frame: a steady speed, up and
/// left as the stick points, and a repaint asked for so it keeps
/// going while the stick is held over.
#[must_use]
pub fn stick_delta(
    ui: &Ui,
    stick: Option<crate::ports::controller::Direction>,
) -> Option<egui::Vec2> {
    use crate::ports::controller::Direction;
    const SPEED: f32 = 700.0;
    let stick = stick?;
    ui.ctx().request_repaint();
    let step = SPEED * ui.input(|i| i.stable_dt).min(0.1);
    Some(match stick {
        Direction::Up => egui::vec2(0.0, step),
        Direction::Down => egui::vec2(0.0, -step),
        Direction::Left => egui::vec2(step, 0.0),
        Direction::Right => egui::vec2(-step, 0.0),
    })
}

/// Spacing for a row of text actions under a card or a preview: wide
/// gaps and no side padding, so the first action's text sits flush
/// with the title above. (A negative item spacing would push the row's
/// edge out and grow the panel instead.)
pub fn action_spacing(ui: &mut Ui) {
    ui.spacing_mut().item_spacing.x = 14.0;
    ui.spacing_mut().button_padding = egui::vec2(0.0, 4.0);
}

/// The field that had focus when an Escape came, with the key consumed;
/// `None`, and the key left in the input, when nothing had focus or a
/// dialog is open (a dialog takes its own Escape).
fn escape_left(
    ctx: &egui::Context,
    had_focus: Option<egui::Id>,
    has_dialog: bool,
) -> Option<egui::Id> {
    let left_a_field = had_focus.is_some()
        && !has_dialog
        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
    if left_a_field { had_focus } else { None }
}

/// What a [`rename_field`] did this frame.
pub enum Renaming {
    /// The user is still typing.
    Editing,
    /// Enter: the draft, trimmed.
    Done(String),
    /// Escape.
    Cancelled,
}

/// A labelled single-line field that holds focus while it is drawn,
/// except when `cancel` names it.
///
/// `cancel` is [`UiState::cancel_rename`]: the field an Escape left this
/// frame. The main window's key gate spends that Escape before anything
/// is drawn, so the field cannot see the key itself; when `cancel` names
/// this field it returns `Cancelled` and does not take focus back, so
/// the next Escape is Back rather than another blur (with a terminal
/// pane on screen, the pane takes the free focus and that Escape leaves
/// it instead). A pop-out passes the main window's value, which never
/// names its field, so there the field keeps its own reading of the
/// key.
pub fn rename_field(
    ui: &mut Ui,
    label: &str,
    draft: &mut String,
    width: f32,
    cancel: Option<egui::Id>,
) -> Renaming {
    let label = ui.label(label).id;
    let response = ui
        .add(egui::TextEdit::singleline(draft).desired_width(width))
        .labelled_by(label);
    if cancel == Some(response.id) {
        return Renaming::Cancelled;
    }
    response.request_focus();
    let (enter, escape) = ui.input(|i| {
        (
            i.key_pressed(egui::Key::Enter),
            i.key_pressed(egui::Key::Escape),
        )
    });
    if enter {
        Renaming::Done(draft.trim().to_owned())
    } else if escape {
        Renaming::Cancelled
    } else {
        Renaming::Editing
    }
}

/// The gap between neighbouring items.
pub const GAP: f32 = 8.0;
/// `Margin` takes whole pixels as `i8`; this is `GAP` in that form.
const GAP_PX: i8 = 8;

/// Where rendered previews of documents are cached.
fn renders_dir(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("renders")
}
/// Inner padding of every filled block (turn blocks, preview pane,
/// docked message panel), so boundaries line up across views.
pub const PAD: f32 = 14.0;

#[cfg(test)]
mod tests {
    use super::{CarouselKey, Surface, UiState, chord_label};
    use crate::core::RecordId;

    /// The headless harness embeds a session window in the main one, so
    /// it never runs the window's callback twice as a real one can.
    #[test]
    fn one_window_draws_a_terminal_and_may_draw_it_again() {
        let (shell, popout) = (RecordId::new(), RecordId::new());
        let mut state = UiState {
            in_popout: Some(popout),
            ..UiState::default()
        };
        assert!(state.claim_terminal(shell));
        assert!(state.claim_terminal(shell), "a second pass of one window");
        state.in_popout = None;
        assert!(!state.claim_terminal(shell), "the main window");
        state.surface = Surface::DispatchWindow;
        assert!(!state.claim_terminal(shell), "the Dispatch window");
        assert!(state.claim_terminal(RecordId::new()), "another terminal");
        // A new frame starts with no claims, so any window may take it.
        state.terminals_drawn.clear();
        assert!(state.claim_terminal(shell));
    }

    #[test]
    fn a_chord_label_follows_the_carousel_table() {
        assert_eq!(chord_label(CarouselKey::ToggleLeft), "Cmd+Shift+H");
        assert_eq!(chord_label(CarouselKey::ToggleRight), "Cmd+Shift+L");
        assert_eq!(chord_label(CarouselKey::Previous), "Cmd+[");
    }
}
