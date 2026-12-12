//! The Settings menu and the toasts (notice, host error) that float at
//! the top of the window. The project switcher itself is the rail.

use egui::{Context, RichText, Ui};

use super::{DrawCtx, theme};
use crate::core::{AppAction, RecordId, ThemeMode, VoiceSettings};

/// The Prompt Box fields as typed in the menu, until each loses focus.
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

/// The Settings menu: theme, editor command, environment.
/// Compact draws only a glyph, for the narrow rail.
pub fn settings_menu(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    settings: &crate::core::Settings,
    compact: bool,
) {
    let p = theme::palette(ui);
    let label = if compact { "⚙" } else { "Settings" };
    // A click into one of the text fields must not close the menu; the
    // items that close it call `ui.close()` themselves.
    let config = egui::containers::menu::MenuConfig::new()
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
    egui::containers::menu::MenuButton::new(
        RichText::new(label).text_style(theme::meta()).color(p.n700),
    )
    .config(config)
    .ui(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            theme::kicker(ui, "Theme", p.n600);
            for mode in ThemeMode::ALL {
                if ui.radio(mode == settings.theme, mode.label()).clicked() {
                    cx.dispatch(AppAction::SetTheme(mode));
                    ui.close();
                }
            }
            ui.add_space(6.0);
            theme::kicker(ui, "Editor command", p.n600);
            let draft = cx
                .state
                .editor_draft
                .get_or_insert_with(|| settings.editor.clone());
            let field = ui.add(
                egui::TextEdit::singleline(draft)
                    .hint_text("code, zed, cursor (blank: system editor)")
                    .desired_width(220.0),
            );
            if field.lost_focus() {
                let editor = draft.clone();
                cx.state.editor_draft = None;
                if editor.trim() != settings.editor {
                    cx.dispatch(AppAction::SetEditor(editor));
                }
            }
            if theme::ghost(ui, "Environment…").clicked() {
                cx.state.env_dialog = Some(super::env::EnvDraft::global(cx.core, cx.services));
                ui.close();
            }
            remote_items(cx, ui);
            restart_host_item(cx, ui);
            reveal_log_item(cx, ui);
            // `switchboard-env`'s setup commands are accepted only while
            // this is open, so an agent cannot grant itself credentials.
            let unlocked = cx.core.env_setup_until().is_some();
            let label = if unlocked {
                "Lock environment setup"
            } else {
                "Unlock environment setup (5 min)"
            };
            if theme::ghost(ui, label)
                .on_hover_text("Lets switchboard-env create sets, store their secrets and grant them")
                .clicked()
            {
                cx.dispatch(AppAction::SetEnvSetup { open: !unlocked });
                ui.close();
            }
            ui.add_space(6.0);
            let mut side_left = settings.side_left;
            if ui
                .checkbox(&mut side_left, "Side panel on the left")
                .on_hover_text("Files, Run, and Notes between the project rail and the page")
                .changed()
            {
                cx.dispatch(AppAction::SetSideLeft(side_left));
                ui.close();
            }
            let mut open_terminal = settings.open_terminal_on_launch;
            if ui
                .checkbox(&mut open_terminal, "Open the terminal when an agent starts")
                .on_hover_text(
                    "Off, a started or resumed agent runs in its pane and the window opens only from Open",
                )
                .changed()
            {
                cx.dispatch(AppAction::SetOpenTerminalOnLaunch(open_terminal));
                ui.close();
            }
            let mut check = settings.check_for_updates;
            if ui
                .checkbox(&mut check, "Check for updates automatically")
                .on_hover_text(
                    "Off: no check at launch or once a day. The Check for updates button still works",
                )
                .changed()
            {
                cx.dispatch(AppAction::SetCheckForUpdates(check));
                ui.close();
            }
            ui.add_space(6.0);
            prompt_box_settings(cx, ui, settings);
            ui.add_space(6.0);
            theme::kicker(ui, "Version", p.n600);
            super::updates::settings_rows(cx, ui);
            super::lan::settings_button(cx, ui);
    });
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
    ui.horizontal(|ui| {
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
    let p = theme::palette(ui);
    theme::kicker(ui, "Prompt Box", p.n600);
    let mut on = settings.prompt_box;
    if ui
        .checkbox(&mut on, "Prompt Box editor for agent sessions")
        .on_hover_text("Voice dictation, AI clean-up, and Save in the message box")
        .changed()
    {
        cx.dispatch(AppAction::SetPromptBox(on));
        ui.close();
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
            "Show the whole prompt in a panel whenever listening is on; drag it where you like,              and it comes back there",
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
    let trigger = ui.add(
        egui::TextEdit::singleline(&mut draft.trigger)
            .hint_text("Trigger word (blank: Zevro)")
            .desired_width(220.0),
    );
    let model = ui.add(
        egui::TextEdit::singleline(&mut draft.model)
            .hint_text("OpenAI model (blank: Prompt Box's default)")
            .desired_width(220.0),
    );
    let key = ui.add(
        egui::TextEdit::singleline(&mut draft.key)
            .password(true)
            .hint_text("OpenAI API key (kept in the Keychain)")
            .desired_width(220.0),
    );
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
