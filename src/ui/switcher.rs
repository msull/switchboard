//! The Settings window and the toasts (notice, host error) that float at
//! the top of the window. The project switcher itself is the rail.

use egui::{Context, RichText, Ui};

use super::{DrawCtx, theme};
use crate::core::{AppAction, RecordId, ThemeMode, VoiceSettings};

/// The Prompt Box fields as typed in Settings, until each loses focus.
#[derive(Debug, Clone, Default)]
pub struct VoiceDraft {
    pub trigger: String,
    pub model: String,
    pub key: String,
}

/// The two sides of the remote port: the devices this Mac serves, and
/// the hosts it paired with.
fn remote_items(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    if theme::ghost(ui, "Remote devices…")
        .on_hover_text("Pair a device, choose what it may do, revoke it")
        .clicked()
    {
        cx.state.remote_dialog = Some(super::remote::RemoteDraft::open(cx.core));
        ui.close();
    }
    if theme::ghost(ui, "Paired hosts…")
        .on_hover_text("Pair with another Mac so a standing agent can wait on its tickets")
        .clicked()
    {
        cx.state.hosts_dialog = Some(super::hosts::HostsDraft::default());
        ui.close();
    }
}

/// A section can also be opened directly from the page it configures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Section {
    #[default]
    General,
    Voice,
    Access,
    Dispatch,
    System,
}

impl Section {
    const ALL: [Self; 5] = [
        Self::General,
        Self::Voice,
        Self::Access,
        Self::Dispatch,
        Self::System,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Voice => "Voice & input",
            Self::Access => "Connections",
            Self::Dispatch => "Dispatch",
            Self::System => "System & updates",
        }
    }

    fn matches(self, query: &str) -> bool {
        let words = match self {
            Self::General => {
                "general appearance light dark auto theme terminal agent starts launch side panel left editor command files layout"
            }
            Self::Voice => {
                "voice & input prompt box editor agent sessions microphone captions preview listening overlays screen trigger word openai model api key dictation"
            }
            Self::Access => {
                "connections remote devices paired hosts local network mac vision pro environment setup variables secrets credentials lock unlock"
            }
            Self::Dispatch => "dispatch tickets worktrees directory move migrate root project",
            Self::System => {
                "system version automatically check for updates release notes what's new restart tmux server reveal log download"
            }
        };
        query.split_whitespace().all(|word| words.contains(word))
    }
}

#[derive(Default)]
pub struct Preferences {
    section: Section,
    query: String,
}

impl Preferences {
    pub fn dispatch() -> Self {
        Self {
            section: Section::Dispatch,
            ..Self::default()
        }
    }
}

pub fn settings_button(cx: &mut DrawCtx<'_>, ui: &mut Ui, compact: bool) {
    let label = if compact { "⚙" } else { "Settings" };
    let button = egui::Button::new(theme::meta_text(ui, label).color(theme::palette(ui).n700))
        .frame_when_inactive(false);
    if ui.add(button).on_hover_text("Settings (Cmd+,)").clicked() {
        cx.state.preferences = Some(Preferences::default());
    }
}

pub fn preferences(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(mut prefs) = cx.state.preferences.take() else {
        return;
    };
    let size = (ctx.content_rect().size() - egui::Vec2::splat(80.0))
        .clamp(egui::vec2(260.0, 180.0), egui::vec2(708.0, 450.0));
    let modal = egui::Modal::new(egui::Id::unique("settings"))
        .frame(egui::Frame::window(&ctx.style_of(ctx.theme())))
        .show(ctx, |ui| {
            ui.set_width(size.x);
            ui.horizontal(|ui| {
                ui.heading("Settings");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::secondary(ui, "Done").clicked() {
                        ui.close();
                    }
                });
            });
            ui.add_space(6.0);
            let mut next = None;
            if size.x >= 570.0 && size.y >= 270.0 {
                ui.horizontal_top(|ui| {
                    ui.allocate_ui(egui::vec2(164.0, size.y), |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(164.0);
                            next = navigation(ui, &mut prefs);
                        });
                    });
                    ui.separator();
                    settings_body(cx, ui, &prefs, size.y);
                });
            } else {
                egui::ScrollArea::vertical()
                    .max_height(size.y)
                    .show(ui, |ui| {
                        next = navigation(ui, &mut prefs);
                        ui.separator();
                        sections(cx, ui, &prefs);
                    });
            }
            // Draw the old page once on change so the editor being left
            // receives its lost-focus event and saves the draft.
            if let Some(section) = next {
                prefs.section = section;
                prefs.query.clear();
            }
        });
    if modal.should_close() {
        // The next dialog can open on this same click. Retire the
        // modal layer before it accepts keyboard or accessibility focus.
        ctx.request_discard("settings closed");
        cx.state.voice_draft = None;
        cx.state.editor_draft = None;
    } else {
        cx.state.preferences = Some(prefs);
    }
}

fn navigation(ui: &mut Ui, prefs: &mut Preferences) -> Option<Section> {
    let mut next = None;
    ui.add(
        egui::TextEdit::singleline(&mut prefs.query)
            .id_salt("search-settings")
            .hint_text("Find a setting…")
            .desired_width(f32::INFINITY),
    );
    ui.add_space(6.0);
    for section in Section::ALL {
        let on = prefs.query.is_empty() && prefs.section == section;
        let p = theme::palette(ui);
        let text = RichText::new(section.title()).color(if on { p.accent_text } else { p.n700 });
        let mut button = egui::Button::selectable(on, text)
            .min_size(egui::vec2(ui.available_width(), 32.0))
            .frame_when_inactive(on);
        if on {
            button = button.fill(p.accent_fill);
        }
        if ui.add(button).clicked() {
            next = Some(section);
        }
    }
    next
}

fn settings_body(cx: &mut DrawCtx<'_>, ui: &mut Ui, prefs: &Preferences, height: f32) {
    ui.vertical(|ui| {
        ui.set_height(height);
        egui::ScrollArea::vertical()
            .id_salt(("preferences", prefs.section, !prefs.query.is_empty()))
            .auto_shrink(false)
            .show(ui, |ui| sections(cx, ui, prefs));
    });
}

fn sections(cx: &mut DrawCtx<'_>, ui: &mut Ui, prefs: &Preferences) {
    let query = prefs.query.to_lowercase();
    let mut found = false;
    for section in Section::ALL {
        let matches = if query.is_empty() {
            prefs.section == section
        } else {
            section.matches(&query)
        };
        if !matches {
            continue;
        }
        found = true;
        ui.push_id(section, |ui| {
            theme::surface(ui).inner_margin(16).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 9.0;
                theme::on_pane(ui);
                let p = theme::palette(ui);
                theme::kicker(ui, section.title(), p.accent_text);
                let settings = cx.core.settings();
                match section {
                    Section::General => general(cx, ui, settings),
                    Section::Voice => prompt_box_settings(cx, ui, settings),
                    Section::Access => connections(cx, ui),
                    Section::Dispatch => super::dispatch::worktrees(cx, ui),
                    Section::System => system(cx, ui, settings),
                }
            });
        });
    }
    if !found {
        ui.label("No matching settings.");
        ui.label(theme::meta_text(
            ui,
            "Try “editor”, “captions” or “worktrees”.",
        ));
    }
}

fn general(cx: &mut DrawCtx<'_>, ui: &mut Ui, settings: &crate::core::Settings) {
    ui.label(theme::strong_text("Appearance"));
    ui.horizontal_wrapped(|ui| {
        for mode in ThemeMode::ALL {
            if theme::tab(ui, mode.label(), mode == settings.theme).clicked() {
                cx.dispatch(AppAction::SetTheme(mode));
            }
        }
    });
    ui.separator();
    ui.label(theme::strong_text("Sessions"));
    let mut side_left = settings.side_left;
    if ui
        .checkbox(&mut side_left, "Side panel on the left")
        .changed()
    {
        cx.dispatch(AppAction::SetSideLeft(side_left));
    }
    let mut open = settings.open_terminal_on_launch;
    if ui
        .checkbox(&mut open, "Open the terminal when an agent starts")
        .changed()
    {
        cx.dispatch(AppAction::SetOpenTerminalOnLaunch(open));
    }
    ui.separator();
    let label = ui.label(theme::strong_text("Editor command"));
    let draft = cx
        .state
        .editor_draft
        .get_or_insert_with(|| settings.editor.clone());
    let field = ui
        .add(
            egui::TextEdit::singleline(draft)
                .hint_text("code, zed, cursor")
                .desired_width(f32::INFINITY),
        )
        .labelled_by(label.id);
    ui.label(theme::meta_text(
        ui,
        "Leave blank to use the system editor.",
    ));
    if field.lost_focus() {
        let editor = draft.clone();
        cx.state.editor_draft = None;
        if editor.trim() != settings.editor {
            cx.dispatch(AppAction::SetEditor(editor));
        }
    }
}

fn connections(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    ui.label(theme::strong_text("Devices & hosts"));
    remote_items(cx, ui);
    super::lan::settings_button(cx, ui);
    ui.separator();
    ui.label(theme::strong_text("Credentials"));
    if theme::ghost(ui, "Environment…").clicked() {
        cx.state.env_dialog = Some(super::env::EnvDraft::global(cx.core, cx.services));
        ui.close();
    }
    let unlocked = cx.core.env_setup_until().is_some();
    let label = if unlocked {
        "Lock environment setup"
    } else {
        "Unlock environment setup (5 min)"
    };
    ui.label(theme::meta_text(
        ui,
        "While unlocked, switchboard-env can create sets, store secrets and grant access.",
    ));
    if theme::secondary(ui, label).clicked() {
        cx.dispatch(AppAction::SetEnvSetup { open: !unlocked });
    }
}

fn system(cx: &mut DrawCtx<'_>, ui: &mut Ui, settings: &crate::core::Settings) {
    super::updates::settings_rows(cx, ui);
    let mut check = settings.check_for_updates;
    if ui
        .checkbox(&mut check, "Check for updates automatically")
        .changed()
    {
        cx.dispatch(AppAction::SetCheckForUpdates(check));
    }
    ui.separator();
    ui.label(theme::strong_text("Diagnostics"));
    reveal_log_item(cx, ui);
    restart_host_item(cx, ui);
}

/// Which screen the caption bar and the preview panel use: the one the
/// window is on, or a display by name. The names come from the system
/// (empty off macOS), so a chosen display that is unplugged is shown as
/// not connected and Prompt Box falls back to the window's screen.
fn overlay_screen_picker(cx: &mut DrawCtx<'_>, ui: &mut Ui, voice: &VoiceSettings) {
    const SAME: &str = "Same screen as Switchboard";
    let current = voice.overlay_screen.clone();
    let screens = promptbox::adapters::screens::screens();
    let shown = if current.is_empty() {
        SAME.to_owned()
    } else if screens.iter().any(|s| s.name == current) {
        current.clone()
    } else {
        format!("{current} (not connected)")
    };
    let mut chosen = current.clone();
    ui.horizontal_wrapped(|ui| {
        ui.label("Overlays on");
        egui::ComboBox::from_id_salt("overlay-screen")
            .selected_text(shown)
            .width(220.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut chosen, String::new(), SAME);
                for s in &screens {
                    ui.selectable_value(&mut chosen, s.name.clone(), &s.name);
                }
            });
    });
    if chosen != current {
        cx.dispatch(AppAction::SetVoiceSettings(VoiceSettings {
            overlay_screen: chosen,
            ..voice.clone()
        }));
    }
}

/// The embedded Prompt Box: on or off, and what it needs. Its state is
/// Switchboard's own (this file and the Keychain), never the standalone
/// app's.
fn prompt_box_settings(cx: &mut DrawCtx<'_>, ui: &mut Ui, settings: &crate::core::Settings) {
    ui.label(theme::strong_text("Prompt Box"));
    let mut on = settings.prompt_box;
    if ui
        .checkbox(&mut on, "Prompt Box editor for agent sessions")
        .on_hover_text("Voice dictation, AI clean-up, and Save in the message box")
        .changed()
    {
        cx.dispatch(AppAction::SetPromptBox(on));
    }
    let voice = settings.voice.clone();
    let mut captions = voice.captions;
    if ui
        .checkbox(&mut captions, "Captions while listening")
        .changed()
    {
        cx.dispatch(AppAction::SetVoiceSettings(VoiceSettings {
            captions,
            ..voice.clone()
        }));
    }
    let mut auto_preview = voice.auto_preview;
    if ui
        .checkbox(&mut auto_preview, "Preview while listening")
        .on_hover_text(
            "Show the whole prompt while listening. Drag the panel to choose where it opens next time.",
        )
        .changed()
    {
        cx.dispatch(AppAction::SetVoiceSettings(VoiceSettings {
            auto_preview,
            ..voice.clone()
        }));
    }
    overlay_screen_picker(cx, ui, &voice);
    let draft = cx.state.voice_draft.get_or_insert_with(|| VoiceDraft {
        trigger: voice.trigger.clone(),
        model: voice.openai_model.clone(),
        key: String::new(),
    });
    let label = ui.label(theme::meta_text(ui, "Trigger word"));
    let trigger = ui
        .add(
            egui::TextEdit::singleline(&mut draft.trigger)
                .hint_text("Zevro")
                .desired_width(f32::INFINITY),
        )
        .labelled_by(label.id);
    let label = ui.label(theme::meta_text(ui, "OpenAI model"));
    let model = ui
        .add(
            egui::TextEdit::singleline(&mut draft.model)
                .hint_text("Use the Prompt Box default")
                .desired_width(f32::INFINITY),
        )
        .labelled_by(label.id);
    let label = ui.label(theme::meta_text(ui, "OpenAI API key"));
    let key = ui
        .add(
            egui::TextEdit::singleline(&mut draft.key)
                .password(true)
                .hint_text("Stored in Keychain")
                .desired_width(f32::INFINITY),
        )
        .labelled_by(label.id);
    // Read what changed while the draft is borrowed, act once it is not.
    let words = ((trigger.lost_focus() || model.lost_focus())
        && (draft.trigger.trim() != voice.trigger || draft.model.trim() != voice.openai_model))
        .then(|| {
            (
                draft.trigger.trim().to_owned(),
                draft.model.trim().to_owned(),
            )
        });
    let new_key = (key.lost_focus() && !draft.key.trim().is_empty())
        .then(|| std::mem::take(&mut draft.key).trim().to_owned());
    if let Some((trigger, openai_model)) = words {
        cx.dispatch(AppAction::SetVoiceSettings(VoiceSettings {
            trigger,
            openai_model,
            ..voice.clone()
        }));
    }
    if let Some(value) = new_key {
        cx.state.prompt_boxes.set_key(Some(value.clone()));
        cx.dispatch(AppAction::StoreVoiceKey(value));
    }
}

/// Notices and the host error as toasts at the top centre: surface
/// fill, a shadow, errors led by a magenta dot. The main window also
/// shows the local network notice, which does not expire.
pub fn toasts(cx: &mut DrawCtx<'_>, ctx: &Context, window: Option<RecordId>) {
    let notice = cx.core.notice_shown();
    let host_error = cx.core.host_error().map(str::to_owned);
    // The main window only, where the dialog the notice opens is drawn.
    // `window` is `None` for the Dispatch window too.
    let main = window.is_none() && cx.state.surface == super::Surface::Main;
    let lan = main.then(|| cx.core.lan_toast()).flatten();
    if notice.is_none() && host_error.is_none() && lan.is_none() {
        return;
    }
    egui::Area::new(egui::Id::unique(("toasts", window)))
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 12.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let p = theme::palette(ui);
            let mut dismiss = false;
            let mut undo = None;
            for (text, is_error, dismissable, undoes) in host_error
                .iter()
                .map(|e| (e.clone(), true, false, None))
                .chain(
                    notice
                        .iter()
                        .map(|n| (n.text.clone(), n.is_error, true, n.undo)),
                )
            {
                egui::Frame::new()
                    .fill(p.surface)
                    .corner_radius(2)
                    .shadow(ui.visuals().popup_shadow)
                    .inner_margin(egui::Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if is_error {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(8.0, 8.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(rect.center(), 4.0, p.accent_2);
                            }
                            ui.label(RichText::new(&text).text_style(theme::meta()));
                            if let Some(id) = undoes
                                && theme::ghost(ui, "Undo")
                                    .on_hover_text("Put the session back on its board")
                                    .clicked()
                            {
                                undo = Some(id);
                            }
                            if dismissable && theme::ghost_muted(ui, "Dismiss").clicked() {
                                dismiss = true;
                            }
                        });
                    });
            }
            if let Some(text) = &lan {
                super::lan::toast(cx, ui, text);
            }
            if let Some(id) = undo {
                cx.dispatch(AppAction::UndoRemove(id));
            } else if dismiss {
                cx.dispatch(AppAction::DismissNotice);
            }
        });
}

/// Shows the host's log file in Finder; only when it opened.
fn reveal_log_item(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    let Some(path) = cx.state.log_file.clone() else {
        return;
    };
    if theme::ghost(ui, "Reveal log")
        .on_hover_text("Shows this app's log file in Finder")
        .clicked()
    {
        cx.dispatch(AppAction::RevealDocument(path));
        ui.close();
    }
}

/// Opens the restart confirmation; off while a restart would be refused.
fn restart_host_item(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    let can_restart = cx.core.host_restart_refusal().is_none();
    if ui
        .add_enabled_ui(can_restart, |ui| theme::ghost(ui, "Restart tmux server…"))
        .inner
        .on_hover_text("Ends every session, then starts approved autostart services again")
        .clicked()
    {
        cx.state.confirm_host_restart = true;
        ui.close();
    }
}
