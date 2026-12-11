//! One button per command and service of a project, drawn under the
//! board strip, and the same entries in a session header's More menu,
//! so a rerun or a start/stop is a click away from anywhere in the
//! project. Entries that are not approved yet open the Run tab instead,
//! where the definition can be read before it is allowed to run.

use egui::{RichText, Ui};

use super::{DrawCtx, theme};
use crate::core::{AppAction, Launch, ProjectId, SessionKind, SessionRecord, SideTab};

/// What an entry's run control does now, for the bar's glyph and the
/// menu's item alike.
struct RunControl {
    /// Run, Start or Stop: what the control is called.
    verb: &'static str,
    glyph: &'static str,
    hint: &'static str,
    /// None for an entry not approved yet: it runs from the Run tab.
    action: Option<AppAction>,
}

fn run_control(record: &SessionRecord, running: bool) -> RunControl {
    let service = record.kind == SessionKind::Service;
    let verb = if running {
        "Stop"
    } else if service {
        "Start"
    } else {
        "Run"
    };
    let (glyph, hint, action) = if running {
        ("■", "Stop", Some(AppAction::KillSession(record.id)))
    } else if !record.runnable() {
        ("▶", "Not approved yet: open it on the Run tab", None)
    } else if service {
        ("▶", "Start", Some(AppAction::RestartSession(record.id)))
    } else {
        ("▶", "Run", Some(AppAction::RestartSession(record.id)))
    };
    RunControl {
        verb,
        glyph,
        hint,
        action,
    }
}

/// Open an entry: its page or, for one not approved yet, the Run tab.
fn open_entry(cx: &mut DrawCtx<'_>, record: &SessionRecord) {
    if record.runnable() {
        cx.dispatch(AppAction::ShowSession(record.id));
    } else {
        open_run_tab(cx);
    }
}

/// The Run tab, opening the side first when it is closed.
fn open_run_tab(cx: &mut DrawCtx<'_>) {
    cx.dispatch(AppAction::SetSideTab(SideTab::Run));
    if !cx.core.settings().files_open {
        cx.dispatch(AppAction::SetFilesOpen(true));
    }
}

/// The entries as menu items, for a session header's More: per entry
/// its run control and Open, then the Run tab. A session view's side
/// may be closed, so reaching the Run tab opens it.
pub fn menu(cx: &mut DrawCtx<'_>, ui: &mut Ui, pid: ProjectId) {
    let core = cx.core;
    for record in core.run_entries(pid) {
        let running = core.is_running(record.id);
        let control = run_control(record, running);
        ui.horizontal(|ui| {
            let run = ui
                .add_enabled(
                    control.action.is_some(),
                    egui::Button::new(format!("{} {}", control.verb, record.name)),
                )
                .on_hover_text(control.hint)
                .on_disabled_hover_text(control.hint);
            if run.clicked()
                && let Some(action) = control.action
            {
                cx.dispatch(action);
                ui.close();
            }
            if ui
                .button(format!("Open {}", record.name))
                .on_hover_text("Its runs and output")
                .clicked()
            {
                open_entry(cx, record);
                ui.close();
            }
        });
    }
    ui.separator();
    if ui.button("Open Run tab (Cmd+R)").clicked() {
        open_run_tab(cx);
        ui.close();
    }
}

/// The bar.
pub fn show(cx: &mut DrawCtx<'_>, ui: &mut Ui, pid: ProjectId) {
    let core = cx.core;
    let entries = core.run_entries(pid);
    if entries.is_empty() {
        return;
    }
    let p = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.spacing_mut().button_padding = egui::vec2(8.0, 5.0);
        for record in entries {
            let state = core.card_state(record.id);
            let running = core.is_running(record.id);
            let service = record.kind == SessionKind::Service;
            let command = match &record.launch {
                Launch::Command { command, .. } => command.clone(),
                Launch::Shell | Launch::Argv(_) => String::new(),
            };
            let last = super::runs::kicker(record, running, std::time::SystemTime::now());
            // The name opens the entry's page; the glyph beside it is the
            // one thing here that starts or stops a run.
            let mut name = RichText::new(&record.name).text_style(theme::meta());
            if !record.runnable() {
                name = name.color(p.n500);
            } else if running {
                name = name.color(p.state_text(&state));
            }
            let name_button = ui
                .add(egui::Button::new(name).frame_when_inactive(false))
                .on_hover_text(format!("{command}\n{last}\nOpen: runs and output"));
            // Screen readers and tests tell the two buttons apart by
            // what they do, not by the glyph.
            ui.ctx().accesskit_node_builder(name_button.id, |node| {
                node.set_label(format!("Open {}", record.name));
            });
            if name_button.clicked() {
                open_entry(cx, record);
            }
            let control = run_control(record, running);
            let glyph_text = RichText::new(control.glyph)
                .text_style(theme::meta())
                .color(if control.action.is_some() {
                    p.accent_text
                } else {
                    p.n500
                });
            let glyph_button = ui
                .add(egui::Button::new(glyph_text).frame_when_inactive(false))
                .on_hover_text(control.hint);
            ui.ctx().accesskit_node_builder(glyph_button.id, |node| {
                node.set_label(format!("{} {}", control.verb, record.name));
            });
            if glyph_button.clicked()
                && let Some(action) = control.action
            {
                cx.dispatch(action);
            }
            // A command ends on its own, so a running one gets a spinner
            // and its latest line right here; a service is just on.
            if running && !service {
                ui.add(egui::Spinner::new().size(ui.text_style_height(&egui::TextStyle::Body)));
                if let Some(line) = cx.state.captions.get(&record.id) {
                    ui.add(egui::Label::new(theme::mono_text(ui, line)).truncate());
                }
            }
            ui.add_space(6.0);
        }
    });
}
