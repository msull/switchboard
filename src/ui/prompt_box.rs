//! The Prompt Box editor as an agent session's message box. One
//! [`Editor`] per session keeps its own draft and undo history in memory;
//! one [`Voice`] runtime, bound to at most one session, keeps listening
//! while other views are on screen. Send hands the prompt to the
//! session's pane; nothing here touches the clipboard or any file of the
//! standalone Prompt Box app.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use egui::{RichText, Ui};
use promptbox::adapters::clipboard::{FakeClipboard, SystemClipboard};
use promptbox::adapters::persistence::MemoryStore;
use promptbox::ports::saver::FileSaver;
use promptbox::ports::sink::PromptSink;
use promptbox::{Editor, Voice};

use super::{DrawCtx, UiState, theme};
use crate::app::Services;
use crate::core::{
    AppAction, AppCore, RecordId, SessionRecord, VOICE_KEY_ACCOUNT, VoiceSettings, WindowFrame,
};
use crate::sync::lock_recover;

/// Prompts sent from editors, waiting for the app to be free to
/// dispatch them: the end of a frame, or the next `logic` pass while
/// the window is hidden and no frame comes.
pub type Outbox = Arc<Mutex<Vec<(RecordId, String)>>>;

/// Where a session's editor sends: the pane, if it is running. The flag
/// is refreshed by [`service`] and whenever [`ensure_editor`] hands the
/// editor out, so a Send into a dead session fails at once and the
/// prompt stays.
struct PaneSink {
    id: RecordId,
    running: Arc<AtomicBool>,
    outbox: Outbox,
}

impl PromptSink for PaneSink {
    fn deliver(&mut self, text: &str) -> Result<(), String> {
        if !self.running.load(Ordering::Relaxed) {
            return Err("the session is not running".into());
        }
        lock_recover(&self.outbox, "outbox (deliver)").push((self.id, text.to_owned()));
        Ok(())
    }
}

/// Paths the editors saved to, waiting for the frame to refresh the file
/// side of the project they landed in.
pub type SavedPaths = Arc<Mutex<Vec<std::path::PathBuf>>>;

/// The saver the editors get: the native dialog (or the fake in tests)
/// with every saved path noted, so the file tree can pick it up.
struct NotingSaver {
    inner: Box<dyn FileSaver>,
    saved: SavedPaths,
}

impl FileSaver for NotingSaver {
    fn save(
        &mut self,
        seed: &std::path::Path,
        text: &str,
    ) -> Result<Option<std::path::PathBuf>, String> {
        let result = self.inner.save(seed, text)?;
        if let Some(path) = &result {
            lock_recover(&self.saved, "saved paths (save)").push(path.clone());
        }
        Ok(result)
    }
}

/// The Keychain is read once per run, on the first editor.
#[derive(Debug, Clone, Default)]
enum KeyState {
    #[default]
    Unread,
    Read(Option<String>),
}

/// Everything the embedded editors share.
pub struct PromptBoxes {
    pub editors: std::collections::HashMap<RecordId, Editor>,
    /// The per-session "pane is running" flags the sinks read.
    running: std::collections::HashMap<RecordId, Arc<AtomicBool>>,
    pub voice: Voice,
    /// The session the voice runtime dictates into.
    pub bound: Option<RecordId>,
    /// The session the controller's C button holds open and the press
    /// that started it, as last synced from the core.
    held: Option<(RecordId, u64)>,
    pub outbox: Outbox,
    /// The `OpenAI` key as last read from the Keychain.
    key: KeyState,
    /// Use the real clipboard and save dialog. Tests turn this off and
    /// get a fake saver that saves to `test_save_path` without asking.
    pub native: bool,
    pub test_save_path: Option<std::path::PathBuf>,
    /// Files saved from the editors since the last frame.
    pub saved: SavedPaths,
    /// The captions setting last pushed into the runtime, so the CC
    /// button's own change is not overwritten on the next frame.
    applied_captions: Option<bool>,
}

impl Default for PromptBoxes {
    fn default() -> Self {
        Self {
            editors: std::collections::HashMap::new(),
            running: std::collections::HashMap::new(),
            voice: Voice::default(),
            bound: None,
            held: None,
            outbox: Outbox::default(),
            key: KeyState::Unread,
            native: true,
            test_save_path: None,
            saved: SavedPaths::default(),
            applied_captions: None,
        }
    }
}

impl PromptBoxes {
    /// The session being listened to, while the runtime is live.
    #[must_use]
    pub fn listening(&self) -> Option<RecordId> {
        self.bound
            .filter(|_| self.voice.is_live() || self.voice.is_demo_running())
    }

    /// Stops listening (or the demo), wherever it was bound.
    pub fn stop(&mut self) {
        let mut actions = self.voice.stop();
        actions.extend(self.voice.stop_demo());
        if let Some(editor) = self.bound.and_then(|id| self.editors.get_mut(&id)) {
            editor.apply(actions);
        }
    }

    /// Starts (or moves) listening into `id`'s editor. Another session's
    /// utterance in progress is finished into its own editor first.
    fn listen_into(&mut self, id: RecordId) {
        if self.bound != Some(id) {
            self.stop();
            self.bound = Some(id);
        }
        let Some(editor) = self.editors.get_mut(&id) else {
            return;
        };
        let actions = self.voice.start(editor.vocabulary_hint());
        editor.apply(actions);
    }

    /// The key is stored once per app run; a change pushes into every editor.
    pub fn set_key(&mut self, key: Option<String>) {
        for editor in self.editors.values_mut() {
            editor.set_api_key(key.clone());
        }
        self.key = KeyState::Read(key);
    }
}

/// The per-frame work, wherever the app is: the runtime's audio into the
/// bound editor, every editor's workers, editors of gone sessions
/// dropped. Returns how soon a repaint is wanted.
pub fn pump(cx: &mut DrawCtx<'_>) -> Option<std::time::Duration> {
    let core = cx.core;
    // A file saved from an editor shows up in its project's tree at once.
    let saved: Vec<std::path::PathBuf> = std::mem::take(&mut *lock_recover(
        &cx.state.prompt_boxes.saved,
        "saved paths (take)",
    ));
    for path in saved {
        for workspace in core.workspaces() {
            if path.starts_with(&workspace.project.root)
                && let Some(files) = cx.state.files.get_mut(&workspace.project.id)
            {
                files.refresh();
            }
        }
    }
    hold_listen(cx);
    service(core, &mut cx.state.prompt_boxes)
}

/// The editors' upkeep that cannot wait for a frame. A device dictates
/// into an editor and an AI pass finishes in one whether or not the
/// window is drawn, and eframe draws nothing while it is occluded, which
/// a locked screen makes it.
pub fn service(core: &AppCore, boxes: &mut PromptBoxes) -> Option<std::time::Duration> {
    boxes.editors.retain(|id, _| core.session(*id).is_some());
    boxes.running.retain(|id, _| core.session(*id).is_some());
    // Every editor's sink learns whether its pane runs, every frame:
    // an editor made from a card's microphone is never drawn as a
    // panel, and its sends would otherwise be refused as not running.
    for (id, flag) in &boxes.running {
        flag.store(core.is_running(*id), Ordering::Relaxed);
    }
    if let Some(bound) = boxes.bound
        && !boxes.editors.contains_key(&bound)
    {
        boxes.voice.stop();
        boxes.bound = None;
    }
    let pumped = boxes.voice.pump();
    let mut repaint = pumped.repaint;
    if let Some(editor) = boxes.bound.and_then(|id| boxes.editors.get_mut(&id)) {
        editor.apply(pumped.actions);
    }
    let mut stop = false;
    for (id, editor) in &mut boxes.editors {
        let delay = editor.pump();
        repaint = match (repaint, delay) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if editor.take_stop_request() && boxes.bound == Some(*id) {
            stop = true;
        }
    }
    if stop {
        boxes.stop();
    }
    repaint
}

/// Push-to-talk from the controller: listening starts when the core
/// says C is holding a session and stops when it lets go, through the
/// same path as the microphone button. A click that stopped listening
/// in between is respected: only what the button started is stopped.
fn hold_listen(cx: &mut DrawCtx<'_>) {
    let core = cx.core;
    let want = core
        .hold_listen()
        .filter(|_| core.settings().prompt_box)
        .filter(|id| core.session(*id).is_some())
        .map(|id| (id, core.listen_presses()));
    let had = cx.state.prompt_boxes.held;
    if want == had {
        return;
    }
    cx.state.prompt_boxes.held = want;
    match want {
        Some((id, _)) => {
            if let Some(record) = core.session(id) {
                editor_for(cx, record);
                cx.state.prompt_boxes.listen_into(id);
            }
        }
        None => {
            if cx.state.prompt_boxes.listening() == had.map(|(id, _)| id) {
                cx.state.prompt_boxes.stop();
            }
        }
    }
}

/// The caption and preview overlays of the bound editor, on the screen
/// chosen in Settings, else the one this window is on.
pub fn overlays(cx: &mut DrawCtx<'_>, ctx: &egui::Context) {
    let settings = cx.core.settings().voice.clone();
    let boxes = &mut cx.state.prompt_boxes;
    let listening = boxes.voice.is_live() || boxes.voice.is_demo_running();
    let Some(editor) = boxes.bound.and_then(|id| boxes.editors.get_mut(&id)) else {
        preview_frame(cx, ctx, false, &settings);
        return;
    };
    let (root, monitor) = ctx.input(|i| (i.viewport().outer_rect, i.viewport().monitor_size));
    let fallback = egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        monitor.unwrap_or(egui::Vec2::new(1920.0, 1080.0)),
    );
    let area = promptbox::adapters::screens::overlay_area(
        &promptbox::adapters::screens::screens(),
        &editor.settings().overlay_screen,
        root,
        fallback,
    );
    promptbox::caption::draw(&mut boxes.voice, editor.core(), ctx, area);
    promptbox::preview::draw(editor, ctx, area, listening, settings.auto_preview);
    let open = editor.core().preview_open();
    preview_frame(cx, ctx, open, &settings);
}

/// Where the preview panel is, per opening: whether the saved frame
/// has been put on it yet, and the frame last seen and since when, so
/// a drag is saved once it settles.
#[derive(Debug, Default)]
pub struct PreviewPanel {
    pub placed: bool,
    pub seen: Option<(WindowFrame, std::time::Instant)>,
}

/// The preview panel's own viewport, as Prompt Box names it.
fn preview_viewport() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("prompt-preview")
}

/// The preview panel comes back where it was left. Each editor keeps
/// its own idea of the panel's place for the run, so on each opening
/// the saved frame is put on the viewport itself; after that, where
/// the panel settles is saved, in native screen points like a window.
fn preview_frame(cx: &mut DrawCtx<'_>, ctx: &egui::Context, open: bool, settings: &VoiceSettings) {
    if !open {
        cx.state.preview_panel = PreviewPanel::default();
        return;
    }
    let id = preview_viewport();
    let factor = ctx.zoom_factor();
    let rects = ctx.input(|i| {
        let v = i.raw.viewports.get(&id)?;
        v.inner_rect.zip(v.outer_rect)
    });
    // The viewport exists from the frame after Prompt Box asks for it.
    let Some((inner, outer)) = rects else {
        return;
    };
    if !cx.state.preview_panel.placed {
        cx.state.preview_panel.placed = true;
        if let Some(saved) = &settings.preview_frame
            && super::zoom::monitor_attached(&saved.monitor)
        {
            let displays = crate::adapters::displays::displays();
            let fitted = crate::core::window_fit::fit(saved, &displays);
            let r = super::popout::rect_of(&fitted);
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::OuterPosition(r.min / factor));
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::InnerSize(r.size() / factor));
            return;
        }
    }
    let monitor = super::zoom::monitor_of(Some(outer * factor));
    let now = super::popout::frame_of(inner * factor, outer * factor, monitor);
    let seen = cx
        .state
        .preview_panel
        .seen
        .get_or_insert_with(|| (now.clone(), std::time::Instant::now()));
    if super::popout::settled(seen, now.clone()) && settings.preview_frame.as_ref() != Some(&now) {
        cx.dispatch(AppAction::SetVoiceSettings(VoiceSettings {
            preview_frame: Some(now),
            ..settings.clone()
        }));
    }
}

/// The session's editor, made on first sight with the session's own
/// sink, save directory, and the shared key and settings.
fn editor_for<'a>(cx: &'a mut DrawCtx<'_>, record: &SessionRecord) -> &'a mut Editor {
    ensure_editor(cx.core, cx.services, cx.state, record)
}

/// The session's editor, outside a frame: a device's dictation lands
/// in an editor whether or not the session is drawn, as the card's
/// microphone does.
pub fn ensure_editor<'a>(
    core: &AppCore,
    services: &Services,
    state: &'a mut UiState,
    record: &SessionRecord,
) -> &'a mut Editor {
    let settings = core.settings().voice.clone();
    let root = core
        .workspace(record.project)
        .map(|w| w.project.root.clone());
    let key_source = services;
    let boxes = &mut state.prompt_boxes;
    if matches!(boxes.key, KeyState::Unread) {
        let key = match key_source.secrets.get(VOICE_KEY_ACCOUNT) {
            Ok(key) => key,
            Err(e) => {
                log::warn!("could not read the OpenAI key: {e}");
                None
            }
        };
        boxes.key = KeyState::Read(key);
    }
    let running = boxes
        .running
        .entry(record.id)
        .or_insert_with(|| Arc::new(AtomicBool::new(false)))
        .clone();
    // A request can reach the editor with no frame since the pane changed.
    running.store(core.is_running(record.id), Ordering::Relaxed);
    let native = boxes.native;
    let outbox = boxes.outbox.clone();
    let saved = boxes.saved.clone();
    let test_save_path = boxes.test_save_path.clone();
    // A primed draft (a cloned session's prompt, or the one a discard
    // cut back to) becomes the editor's text, first or replacing.
    let primed = state.primed.remove(&record.id);
    let boxes = &mut state.prompt_boxes;
    if let Some(text) = &primed
        && let Some(editor) = boxes.editors.get_mut(&record.id)
    {
        editor.set_text(text);
    }
    let key = match &boxes.key {
        KeyState::Read(key) => key.clone(),
        KeyState::Unread => None,
    };
    let editor = boxes.editors.entry(record.id).or_insert_with(|| {
        let clipboard: Box<dyn promptbox::ports::clipboard::Clipboard> = if native {
            Box::new(SystemClipboard::default())
        } else {
            Box::new(FakeClipboard::default())
        };
        let mut editor = Editor::with_services(clipboard, Box::new(MemoryStore::default()));
        editor.set_id(egui::Id::unique(("prompt-box", record.id)));
        editor.set_embedded(true);
        editor.set_sink(Box::new(PaneSink {
            id: record.id,
            running,
            outbox,
        }));
        let inner: Box<dyn FileSaver> = if native {
            Box::new(promptbox::adapters::saver::NativeSaver)
        } else {
            Box::new(promptbox::adapters::saver::FakeSaver {
                choose: test_save_path,
                ..Default::default()
            })
        };
        editor.set_saver(Box::new(NotingSaver { inner, saved }));
        editor.set_save_dir(root);
        editor.set_api_key(key);
        if let Some(text) = primed {
            editor.set_text(&text);
        }
        editor
    });
    // Settings changed in the menu reach every editor as it is drawn.
    let current = editor.settings();
    if current.trigger != settings.trigger
        || current.openai_model != settings.openai_model
        || current.captions != settings.captions
        || current.overlay_screen != settings.overlay_screen
        || current.auto_preview != settings.auto_preview
    {
        editor.settings_draft.trigger = settings.trigger;
        editor.settings_draft.openai_model = settings.openai_model;
        editor.settings_draft.captions = settings.captions;
        editor.settings_draft.overlay_screen = settings.overlay_screen;
        editor.settings_draft.auto_preview = settings.auto_preview;
        editor.save_settings_draft();
    }
    editor
}

/// Height the editor panel opens at; the user drags it afterwards.
pub(super) const DEFAULT_HEIGHT: f32 = 300.0;

/// The message panel of an agent session: a host row (Stop) above the
/// Prompt Box editor. Files dropped on it land in the prompt as paths.
pub fn panel(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let running = cx.core.is_running(record.id);
    let captions = cx.core.settings().voice.captions;
    let dropped: Vec<std::path::PathBuf> = ui.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .map(|f| f.path().to_path_buf())
            .collect()
    });
    // One slim row of the host's own controls; everything else is
    // Prompt Box's, so the editor gets the height.
    let mut interrupt = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_enabled_ui(running, |ui| theme::ghost_muted(ui, "Stop agent"))
                .inner
                .on_hover_text("Send Escape to the agent (Cmd+.)")
                .clicked()
            {
                interrupt = true;
            }
        });
    });
    let focus = super::session::take_focus_request(cx, record.id);
    let editor = editor_for(cx, record);
    if focus {
        let field = editor.id("prompt-editor");
        ui.memory_mut(|m| m.request_focus(field));
    }
    for path in dropped {
        let mut text = editor.core().doc().rendered();
        super::session::append_path(&mut text, &path);
        editor.set_text(&text);
    }
    let boxes = &mut cx.state.prompt_boxes;
    // The stored setting reaches the runtime when it changes; the CC
    // button changes the runtime and is written back below.
    if boxes.applied_captions != Some(captions) {
        boxes.voice.set_captions_enabled(captions);
        boxes.applied_captions = Some(captions);
    }
    let bound = boxes.bound == Some(record.id);
    let mut listen = None;
    if let Some(editor) = boxes.editors.get_mut(&record.id) {
        let mut frame = promptbox::ui::Frame {
            editor,
            voice: &mut boxes.voice,
            window: None,
            bound,
            listen: None,
        };
        promptbox::ui::draw(&mut frame, ui);
        listen = frame.listen;
    }
    match listen {
        Some(true) => boxes.listen_into(record.id),
        Some(false) if bound => boxes.stop(),
        _ => {}
    }
    let toggled = boxes.voice.captions_enabled();
    if toggled != captions {
        boxes.applied_captions = Some(toggled);
        let voice = cx.core.settings().voice.clone();
        cx.dispatch(AppAction::SetVoiceSettings(crate::core::VoiceSettings {
            captions: toggled,
            ..voice
        }));
    }
    if interrupt {
        cx.dispatch(AppAction::Interrupt(record.id));
    }
}

/// The dot and the microphone while dictation is live.
const LISTENING_GREEN: egui::Color32 = egui::Color32::from_rgb(0x2e, 0xb8, 0x5c);

/// The rail's listening row, always the same one row so nothing else
/// moves: a green dot and "Listening · <session>" with a Stop beside it while
/// the runtime is live (the name goes to the session), a muted "Not
/// listening" that does nothing otherwise. The name truncates rather
/// than widening the rail.
pub fn rail_indicator(cx: &mut DrawCtx<'_>, ui: &mut Ui, compact: bool) {
    let p = theme::palette(ui);
    let listening = cx.state.prompt_boxes.listening().map(|id| {
        let name = cx
            .core
            .session(id)
            .map_or_else(|| "?".to_owned(), |s| s.name.clone());
        (id, name)
    });
    let height = ui.spacing().interact_size.y;
    ui.horizontal(|ui| {
        ui.set_height(height);
        ui.spacing_mut().item_spacing.x = 6.0;
        // A painted dot, as on the cards: the text font has no circle glyph.
        let fill = if listening.is_some() {
            LISTENING_GREEN
        } else {
            p.n400
        };
        let (dot, _) = ui.allocate_exact_size(egui::Vec2::splat(8.0), egui::Sense::hover());
        ui.painter().circle_filled(dot.center(), 4.0, fill);
        if compact {
            return;
        }
        let Some((id, name)) = listening else {
            // Left-aligned in the row's full width, as the live label is.
            let label = egui::Label::new(
                RichText::new("Not listening")
                    .text_style(theme::meta())
                    .color(p.n500),
            )
            .truncate();
            let size = egui::vec2(ui.available_width(), height);
            ui.allocate_ui_with_layout(
                size,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| ui.add(label),
            );
            return;
        };
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // A label like the idle one, so the row is one height whether
            // or not it is listening.
            let stop = egui::Label::new(
                RichText::new("Stop listening")
                    .text_style(theme::meta())
                    .color(p.n600),
            )
            .sense(egui::Sense::click());
            if ui
                .add(stop)
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                cx.state.prompt_boxes.stop();
            }
            let live = egui::Label::new(
                RichText::new(format!("Listening · {name}"))
                    .color(LISTENING_GREEN)
                    .text_style(theme::meta()),
            )
            .truncate()
            .sense(egui::Sense::click());
            let size = egui::vec2(ui.available_width(), height);
            let clicked = ui
                .allocate_ui_with_layout(
                    size,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(live)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!("Dictating into {name}; click to go there"))
                            .clicked()
                    },
                )
                .inner;
            if clicked {
                cx.dispatch(AppAction::ShowSession(id));
            }
        });
    });
}

/// Start listening into `record`'s editor from anywhere (a card), making
/// the editor first if the session has not been opened yet; a second
/// call while listening there stops it.
pub fn toggle_listening(cx: &mut DrawCtx<'_>, record: &SessionRecord) {
    if cx.state.prompt_boxes.listening() == Some(record.id) {
        cx.state.prompt_boxes.stop();
        return;
    }
    editor_for(cx, record);
    cx.state.prompt_boxes.listen_into(record.id);
}

/// A small painted microphone (the text fonts have none): green while
/// listening into the session, muted otherwise. Named for tests and
/// screen readers as "Listen here" or "Listening here".
pub fn mic_button(ui: &mut Ui, listening: bool) -> egui::Response {
    let p = theme::palette(ui);
    let size = egui::vec2(14.0, 16.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let label = if listening {
        "Listening here"
    } else {
        "Listen here"
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    let color = if listening {
        LISTENING_GREEN
    } else if response.hovered() {
        p.n700
    } else {
        p.n500
    };
    let painter = ui.painter();
    let c = rect.center();
    // Capsule head, a cradle under it, and the stand.
    let head =
        egui::Rect::from_center_size(egui::pos2(c.x, rect.top() + 5.0), egui::vec2(5.0, 9.0));
    painter.rect_filled(head, 2.5, color);
    let cradle =
        egui::Rect::from_center_size(egui::pos2(c.x, rect.top() + 6.5), egui::vec2(10.0, 9.5));
    painter.rect_stroke(
        cradle,
        egui::CornerRadius {
            nw: 0,
            ne: 0,
            sw: 5,
            se: 5,
        },
        egui::Stroke::new(1.2, color),
        egui::StrokeKind::Middle,
    );
    painter.line_segment(
        [
            egui::pos2(c.x, cradle.bottom()),
            egui::pos2(c.x, rect.bottom() - 1.0),
        ],
        egui::Stroke::new(1.2, color),
    );
    painter.line_segment(
        [
            egui::pos2(c.x - 3.0, rect.bottom() - 1.0),
            egui::pos2(c.x + 3.0, rect.bottom() - 1.0),
        ],
        egui::Stroke::new(1.2, color),
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A session's prompt as a device reads it: the editor's text with the
/// live utterance marked, its status, and what the editor's tools can
/// do now. The text is the editor's own, so a device's edits and the
/// Mac's dictation meet in one document.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[allow(clippy::struct_excessive_bools)] // independent facts about the editor
pub struct DraftView {
    pub text: String,
    /// The byte range of the utterance still being recognized, if one.
    pub live: Option<(usize, usize)>,
    /// `idle`, `listening`, `finishing`, `degraded` or `error`.
    pub status: &'static str,
    /// Why, for `degraded` and `error`.
    pub status_text: Option<String>,
    pub can_undo: bool,
    pub can_redo: bool,
    /// The AI pass is possible: the host has an `OpenAI` key.
    pub ai: bool,
    /// An AI pass is running.
    pub busy: bool,
    /// On the reply to a dictation batch only: the batch's spoken send
    /// went, so the device can stop listening as its Send button does.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sent: bool,
}

/// How many prompts wait to reach their panes, to tell whether something
/// applied to an editor sent one.
#[must_use]
pub fn queued_sends(boxes: &PromptBoxes) -> usize {
    lock_recover(&boxes.outbox, "outbox (count)").len()
}

#[must_use]
pub fn draft_view(editor: &Editor) -> DraftView {
    use promptbox::core::SessionStatus;
    let core = editor.core();
    let doc = core.doc();
    let (status, status_text) = match core.status() {
        SessionStatus::Idle => ("idle", None),
        SessionStatus::Listening => ("listening", None),
        SessionStatus::Finishing => ("finishing", None),
        SessionStatus::Degraded(why) => ("degraded", Some(why.clone())),
        SessionStatus::Error(why) => ("error", Some(why.clone())),
    };
    DraftView {
        text: doc.rendered(),
        live: doc
            .provisional()
            .map(|p| (p.anchor, p.anchor + p.text.len())),
        status,
        status_text,
        can_undo: !doc.history().is_empty() || doc.provisional().is_some(),
        can_redo: doc.can_redo(),
        ai: editor.ai_available(),
        busy: core.ai_busy(),
        sent: false,
    }
}

/// A fingerprint of the draft as a device sees it, for `changed`.
#[must_use]
pub fn draft_mark(editor: &Editor) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    draft_view(editor).hash(&mut hasher);
    hasher.finish()
}

/// What a device may do to a draft besides dictating into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftAction {
    Replace(String),
    Undo,
    Redo,
    Clear,
    CleanUp,
    DeleteSentence,
    DeleteParagraph,
}

impl DraftAction {
    /// The action named on the wire, with its text where it takes one.
    #[must_use]
    pub fn parse(name: &str, text: Option<&str>) -> Option<Self> {
        Some(match name {
            "replace" => Self::Replace(text?.to_owned()),
            "undo" => Self::Undo,
            "redo" => Self::Redo,
            "clear" => Self::Clear,
            "clean_up" => Self::CleanUp,
            "delete_sentence" => Self::DeleteSentence,
            "delete_paragraph" => Self::DeleteParagraph,
            _ => return None,
        })
    }

    /// Applies the action to the editor. The AI pass needs a key, and
    /// says so rather than silently doing nothing.
    pub fn apply(self, editor: &mut Editor) -> Result<(), String> {
        use promptbox::core::AppAction as A;
        match self {
            Self::Replace(text) => editor.set_text(&text),
            Self::Undo => editor.dispatch(A::Undo),
            Self::Redo => editor.dispatch(A::Redo),
            Self::Clear => editor.dispatch(A::ClearPrompt),
            Self::CleanUp => {
                if !editor.ai_available() {
                    return Err("the host has no OpenAI key for the AI pass".into());
                }
                editor.dispatch(A::AiCleanUp);
            }
            Self::DeleteSentence => editor.dispatch(A::DeleteSentence),
            Self::DeleteParagraph => editor.dispatch(A::DeleteParagraph),
        }
        Ok(())
    }
}

/// One speech event as a device sends it: the recognizer's session
/// (a number the device picks, apart from the host's own), the
/// utterance within it, and what moved.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct DictationEvent {
    pub sequence: u64,
    /// `started`, `voice_started`, `partial`, `final`, `voice_ended`
    /// or `stopped`.
    pub kind: String,
    #[serde(default)]
    pub utterance: u64,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub text: String,
}

/// Feeds a device's speech events into the editor as the host's own
/// recognizer would: a start opens the recognizer session on the
/// editor (its status goes to listening), the utterances land as
/// provisional text and commit on their final, a stop closes it.
/// Unknown kinds are skipped, so an older host tolerates a newer
/// device.
///
/// A final that closes on the spoken send becomes two finals, the words
/// and then the command alone, so the editor's own parser runs the
/// command once. The second needs a sequence of its own between the
/// device's numbers, which is why every sequence here is doubled, and an
/// utterance the device never uses. A resent batch is still refused as a
/// duplicate, so it cannot send twice.
pub fn apply_dictation(editor: &mut Editor, session: u64, events: &[DictationEvent]) {
    use promptbox::core::AppAction as A;
    use promptbox::ports::speech::{SpeechEvent, SpeechEventKind};
    const SPOKEN_SEND_UTTERANCE: u64 = 1 << 63;
    let trigger = editor.settings().trigger.clone();
    let mut actions = Vec::with_capacity(events.len());
    for event in events {
        let kind = match event.kind.as_str() {
            "started" => {
                actions.push(A::SessionStarted(session));
                continue;
            }
            "stopped" => {
                actions.push(A::SessionStopping);
                actions.push(A::SessionStopped);
                continue;
            }
            "voice_started" => SpeechEventKind::VoiceStarted {
                utterance: event.utterance,
            },
            "voice_ended" => SpeechEventKind::VoiceEnded {
                utterance: event.utterance,
            },
            "partial" => SpeechEventKind::Partial {
                utterance: event.utterance,
                revision: event.revision,
                text: event.text.clone(),
            },
            "final" => {
                let (words, phrase) = split_trailing_send(&event.text, &trigger)
                    .map_or((event.text.as_str(), None), |(w, p)| (w, Some(p)));
                if let Some(phrase) = phrase {
                    let final_of = |sequence, utterance, text: &str| {
                        A::SpeechEventReceived(SpeechEvent {
                            session,
                            sequence,
                            audio_range: 0..0,
                            kind: SpeechEventKind::Final {
                                utterance,
                                text: text.to_owned(),
                                confidence: None,
                            },
                        })
                    };
                    let sequence = event.sequence.saturating_mul(2);
                    actions.push(final_of(sequence, event.utterance, words));
                    actions.push(final_of(
                        sequence.saturating_add(1),
                        event.utterance | SPOKEN_SEND_UTTERANCE,
                        phrase,
                    ));
                    continue;
                }
                SpeechEventKind::Final {
                    utterance: event.utterance,
                    text: event.text.clone(),
                    confidence: None,
                }
            }
            _ => continue,
        };
        actions.push(A::SpeechEventReceived(SpeechEvent {
            session,
            sequence: event.sequence.saturating_mul(2),
            audio_range: 0..0,
            kind,
        }));
    }
    editor.apply(actions);
}

/// Splits a chunk that has words and then closes on the trigger and
/// "send" into those words and the phrase. The recognizer decides where a
/// chunk ends and a pause does not reliably end one, so the parser's rule
/// that a trigger must come first would leave this phrase as text. Only
/// the send, and only as the very last words: the trigger anywhere else
/// is still dictation. The parser decides what counts as the trigger; the
/// last word has to be "send" exactly, since a send cannot be taken back.
fn split_trailing_send<'a>(text: &'a str, trigger: &str) -> Option<(&'a str, &'a str)> {
    use promptbox::core::commands::{Command, extract};
    let mut start = text.len();
    // A trigger can come through as two words, so up to three in all.
    for words in 1..=3 {
        start = text[..start]
            .trim_end()
            .trim_end_matches(|c: char| !c.is_whitespace())
            .len();
        let tail = &text[start..];
        if words == 1 {
            let last = tail.trim().trim_matches(|c: char| !c.is_alphanumeric());
            if !last.eq_ignore_ascii_case("send") {
                return None;
            }
        } else if extract(tail, trigger).commands == [Command::Send] {
            let before = text[..start].trim_end().trim_end_matches(',');
            return (!before.is_empty()).then_some((before, tail));
        }
    }
    None
}
