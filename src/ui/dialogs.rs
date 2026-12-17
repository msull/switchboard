//! Small modal dialogs: add a project, start a session, edit or delete
//! a space or a working set, and the message dialogs (a message raw,
//! its links, a pane's text). Each is a draft or a value in `UiState`
//! that exists only while its window is open.

use std::path::PathBuf;

use egui::{Context, RichText, Ui};

use super::{DrawCtx, GAP, theme};
use crate::core::{
    AgentKind, AppAction, Launch, Project, ProjectId, RestartCost, RunnerAfterRestart, SessionKind,
    SpaceId,
};

#[derive(Debug, Default, Clone)]
pub struct AddProjectDraft {
    pub name: String,
    pub root: String,
    /// The workspace picked in the dialog: `Some` only while the global
    /// space is active, which holds no project of its own.
    pub space: Option<SpaceId>,
}

#[derive(Debug, Clone)]
pub struct NewSessionDraft {
    pub project: ProjectId,
    pub name: String,
    pub kind: SessionKind,
    pub cwd: String,
    pub command: String,
    /// Output patterns for a command, one per line or comma-separated.
    pub outputs: String,
}

impl NewSessionDraft {
    #[must_use]
    pub fn new(project: &Project) -> Self {
        Self {
            project: project.id,
            name: String::new(),
            kind: SessionKind::Shell,
            cwd: project.root.display().to_string(),
            command: String::new(),
            outputs: String::new(),
        }
    }

    /// The action this draft becomes. Agents get `Launch::Shell` too: the
    /// core composes their argv from the kind, so the UI never guesses it.
    #[must_use]
    pub fn into_action(self, shell: String) -> AppAction {
        let launch = match self.kind {
            SessionKind::Shell | SessionKind::Agent(_) => Launch::Shell,
            SessionKind::Command | SessionKind::Service => Launch::Command {
                command: self.command.trim().to_string(),
                shell,
            },
        };
        let outputs = if self.kind == SessionKind::Command {
            split_patterns(&self.outputs)
        } else {
            Vec::new()
        };
        AppAction::NewSession {
            project: self.project,
            name: self.name.trim().to_string(),
            kind: self.kind,
            cwd: PathBuf::from(self.cwd.trim()),
            launch,
            outputs,
        }
    }
}

/// Patterns as typed: separated by newlines or commas, blanks dropped.
#[must_use]
fn split_patterns(text: &str) -> Vec<String> {
    text.split(['\n', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn show(cx: &mut DrawCtx<'_>, ctx: &Context) {
    add_project(cx, ctx);
    new_session(cx, ctx);
    new_standing(cx, ctx);
    raw_message(cx, ctx);
    pane_dialog(cx, ctx);
    message_links(cx, ctx);
    delete_set(cx, ctx);
    space_editor(cx, ctx);
    confirm_host_restart(cx, ctx);
}

/// `1 agent`, `3 shells`.
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The confirmation before the tmux server restarts: what ends, what
/// starts again, and what Dispatch does about it, worked out afresh each
/// frame. Mid-turn work is listed, never a reason to refuse.
fn confirm_host_restart(cx: &mut DrawCtx<'_>, ctx: &Context) {
    if !cx.state.confirm_host_restart {
        return;
    }
    let cost = cx.core.restart_cost(std::time::SystemTime::now());
    let unlocked = cx.core.host_restart_until().is_some();
    let ready = cx.core.host_restart_refusal().is_none();
    let mut done = false;
    dialog(ctx, "Restart the tmux server", |ui| {
        ui.set_max_width(520.0);
        egui::ScrollArea::vertical()
            .max_height(360.0)
            .auto_shrink([false, true])
            .show(ui, |ui| host_restart_cost_lines(ui, &cost));
        let p = theme::palette(ui);
        ui.horizontal(|ui| {
            let label = if unlocked {
                "Lock"
            } else {
                "Allow from the control port (5 min)"
            };
            if theme::ghost(ui, label)
                .on_hover_text("Lets one host.restart over control.sock do this, once")
                .clicked()
            {
                cx.dispatch(AppAction::SetHostRestartUnlock { open: !unlocked });
            }
            if unlocked {
                ui.label(RichText::new("allowed once").color(p.n600));
            }
        });
        let (confirmed, cancelled) = dialog_actions(ui, "Restart tmux server", ready);
        if confirmed {
            cx.dispatch(AppAction::RestartHost);
            done = true;
        }
        if cancelled {
            done = true;
        }
    });
    if done || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        cx.state.confirm_host_restart = false;
    }
}

/// The body of the restart confirmation.
fn host_restart_cost_lines(ui: &mut Ui, cost: &RestartCost) {
    let p = theme::palette(ui);
    let list = |ui: &mut Ui, names: &[String]| {
        for name in names {
            ui.label(format!("· {name}"));
        }
    };
    ui.label("Every session, shell, command and service Switchboard runs on this Mac ends.");
    let live = cost.live;
    if live.total() == 0 {
        ui.label(RichText::new("Nothing is running now.").color(p.n600));
    } else {
        let parts: Vec<String> = [
            (live.agents, "agent", "agents"),
            (live.shells, "shell", "shells"),
            (live.commands, "command", "commands"),
            (live.services, "service", "services"),
        ]
        .into_iter()
        .filter(|(n, ..)| *n > 0)
        .map(|(n, one, many)| count(n, one, many))
        .collect();
        ui.label(format!("Running now: {}.", parts.join(", ")));
    }
    if !cost.mid_turn.is_empty() {
        ui.label(theme::strong_text("Mid-turn"));
        list(ui, &cost.mid_turn);
        ui.label("A turn in progress is cut off and may be lost; the session can be resumed.");
    }
    if !cost.waiting.is_empty() {
        ui.label(theme::strong_text("Waiting on you"));
        list(ui, &cost.waiting);
    }
    let runner_back = cost
        .dispatch
        .as_ref()
        .is_some_and(|d| d.runner == RunnerAfterRestart::ComesBack);
    if cost.starts_again.is_empty() {
        // The runner is a service too, named under Dispatch below.
        ui.label(if runner_back {
            "Starts again: no other services."
        } else {
            "Starts again: none of the services."
        });
    } else {
        ui.label(format!("Starts again: {}.", cost.starts_again.join(", ")));
    }
    ui.label("No agent is resumed.");
    if cost.reviews_paused > 0 {
        ui.label(format!(
            "{} until you continue them.",
            count(cost.reviews_paused, "review pauses", "reviews pause")
        ));
    }
    ui.label("A process that ignores hang-up keeps running.");
    let Some(dispatch) = &cost.dispatch else {
        return;
    };
    ui.label(theme::strong_text("Dispatch"));
    ui.label(match dispatch.runner {
        RunnerAfterRestart::ComesBack => "Dispatch runner: comes back by itself.",
        RunnerAfterRestart::NotRunByApp => {
            "A runner is up that the app's runner service is not running. The restart does not \
             start it again; one in a session here ends with it."
        }
        RunnerAfterRestart::StaysDown => "Dispatch runner: does not come back.",
    });
    if dispatch.open_attempts > 0 {
        ui.label(format!(
            "{} on:",
            count(dispatch.open_attempts, "open attempt", "open attempts")
        ));
        list(ui, &dispatch.tickets);
    }
    if dispatch.runner != RunnerAfterRestart::StaysDown {
        ui.label(
            "An attempt whose agent is cut off fails or is held and asks you before it runs \
             again. Lost checks start again by themselves, and a runner that is up goes on \
             scheduling, which can start paid agent runs without a click.",
        );
    }
}

/// Name a new space, or rename the active one. Enter or the button
/// commits, Escape or Cancel closes.
fn space_editor(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some((target, mut draft)) = cx.state.space_editor.take() else {
        return;
    };
    let title = if target.is_some() {
        "Rename workspace"
    } else {
        "New workspace"
    };
    let mut done = false;
    dialog(ctx, title, |ui| {
        let label = ui.label("Name").id;
        let field = ui
            .add(egui::TextEdit::singleline(&mut draft).desired_width(300.0))
            .labelled_by(label);
        field.request_focus();
        let ready = !draft.trim().is_empty();
        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
        let (confirmed, cancelled) = dialog_actions(
            ui,
            if target.is_some() { "Rename" } else { "Create" },
            ready,
        );
        if (confirmed || enter) && ready {
            cx.dispatch(match target {
                Some(id) => AppAction::RenameSpace(id, draft.trim().to_owned()),
                None => AppAction::NewSpace(draft.trim().to_owned()),
            });
            done = true;
        }
        if cancelled {
            done = true;
        }
    });
    if done || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        cx.state.space_editor = None;
    } else {
        cx.state.space_editor = Some((target, draft));
    }
}

/// A muted "Move to" menu listing the spaces other than `from` (the one
/// the project or set is in), for a project's board and a working set's
/// header; `action` makes the move. Drawn only when there is another
/// space, so a single-space rail shows nothing of the feature.
pub fn move_to_space_menu(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    from: SpaceId,
    action: impl Fn(SpaceId) -> AppAction,
) {
    let others: Vec<(SpaceId, String)> = cx
        .core
        .spaces()
        .iter()
        .filter(|s| s.id != from)
        .map(|s| (s.id, s.name.clone()))
        .collect();
    if others.is_empty() {
        return;
    }
    let p = theme::palette(ui);
    let text = egui::RichText::new("Move to")
        .text_style(theme::meta())
        .color(p.n600);
    let items = |ui: &mut Ui| {
        ui.label(theme::meta_text(ui, "Another workspace").color(p.n600));
        for (id, name) in &others {
            if ui.button(name).clicked() {
                cx.dispatch(action(*id));
            }
        }
    };
    // Inside a menu (a working set's More) it opens as a submenu.
    let response = if egui::containers::menu::is_in_menu(ui) {
        egui::containers::menu::SubMenuButton::new(text)
            .ui(ui, items)
            .0
    } else {
        egui::containers::menu::MenuButton::new(text)
            .ui(ui, items)
            .0
    };
    response.on_hover_text("Move this to another workspace");
}

/// Confirm dropping a working set. Its cards are only references, so
/// nothing else is lost.
fn delete_set(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(id) = cx.state.delete_set else {
        return;
    };
    let Some(name) = cx.core.working_set(id).map(|s| s.name.clone()) else {
        cx.state.delete_set = None;
        return;
    };
    let mut done = false;
    dialog(ctx, "Delete working set", |ui| {
        ui.label(format!(
            "Delete \"{name}\"? Its sessions and files stay where they are."
        ));
        let (confirmed, cancelled) = dialog_actions(ui, "Delete set", true);
        if confirmed {
            cx.dispatch(AppAction::DeleteWorkingSet(id));
            done = true;
        }
        if cancelled {
            done = true;
        }
    });
    if done || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        cx.state.delete_set = None;
    }
}

/// The two ways the message dialog shows a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageView {
    /// The text as it is, in monospace.
    Raw,
    /// Markdown drawn, as in the session view.
    #[default]
    Rendered,
}

/// One message as the transcript holds it, in a monospace box that
/// scrolls, with nothing rendered: the fallback when Markdown goes
/// wrong. The text is shown read-only and selectable.
fn raw_message(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(text) = cx.state.raw_message.clone() else {
        return;
    };
    let mut close = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let mut view = cx.state.message_view;
    let screen = ctx.content_rect();
    // Most of the window, so a long answer reads like a page.
    let width = (screen.width() * 0.72).clamp(320.0, 1080.0);
    let height = (screen.height() - 180.0).max(160.0);
    dialog(ctx, "Full message", |ui| {
        let p = theme::palette(ui);
        ui.set_width(width);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for (label, mode) in [
                ("Raw", MessageView::Raw),
                ("Rendered", MessageView::Rendered),
            ] {
                let button = if view == mode {
                    theme::ghost(ui, label)
                } else {
                    theme::ghost_muted(ui, label)
                };
                if button.clicked() {
                    view = mode;
                }
            }
        });
        egui::ScrollArea::both()
            .id_salt(("message-dialog", view == MessageView::Rendered))
            .max_height(height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if view == MessageView::Rendered {
                    // Prose wraps at the dialog; a table wider than it
                    // scrolls sideways, as in the session view.
                    ui.set_max_width(width);
                    egui::Frame::new()
                        .fill(p.surface)
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            ui.set_width(width - 32.0);
                            super::document::markdown_style(ui);
                            super::markdown::show(ui, &mut cx.state.markdown, &text);
                        });
                } else {
                    let mut shown = text.as_str();
                    ui.add(
                        egui::TextEdit::multiline(&mut shown)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(width)
                            .frame(egui::Frame::new().fill(p.surface).inner_margin(8)),
                    );
                }
            });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if theme::ghost_muted(ui, "Close").clicked() {
                close = true;
            }
            if theme::secondary(ui, "Copy").clicked() {
                ui.ctx().copy_text(text.clone());
            }
        });
    });
    cx.state.message_view = view;
    if close {
        cx.state.raw_message = None;
    }
}

/// A session's live pane, as the card's Terminal hover shows it but
/// staying up until closed, so the controller can bring it up.
fn pane_dialog(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(id) = cx.state.pane_dialog else {
        return;
    };
    let mut close = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let name = cx
        .core
        .session(id)
        .map(|r| r.name.clone())
        .unwrap_or_default();
    let tail = cx
        .state
        .snapshots
        .get(&id)
        .map(|s| super::working_set::pane_tail(s, 40))
        .unwrap_or_default();
    let screen = ctx.content_rect();
    let width = (screen.width() * 0.72).clamp(320.0, 1080.0);
    let height = (screen.height() - 180.0).max(160.0);
    dialog(ctx, "Terminal", |ui| {
        ui.set_width(width);
        ui.label(theme::meta_text(ui, name));
        egui::ScrollArea::vertical()
            .id_salt("pane-dialog")
            .max_height(height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if tail.is_empty() {
                    ui.label("No terminal output yet");
                } else {
                    super::session::code_block(ui, &tail);
                }
            });
        ui.add_space(6.0);
        if theme::ghost_muted(ui, "Close").clicked() {
            close = true;
        }
    });
    if close {
        cx.state.pane_dialog = None;
    }
}

/// The web links of one message as a list to click, with the dialog's
/// scroll for a long one; each opens in the browser.
fn message_links(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(links) = cx.state.message_links.clone() else {
        return;
    };
    let mut close = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let screen = ctx.content_rect();
    let width = (screen.width() * 0.5).clamp(320.0, 720.0);
    let height = (screen.height() - 220.0).max(120.0);
    dialog(ctx, "Links in message", |ui| {
        ui.set_width(width);
        egui::ScrollArea::vertical()
            .id_salt("message-links")
            .max_height(height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for url in &links {
                    ui.horizontal(|ui| {
                        ui.hyperlink(url);
                        if theme::ghost_muted(ui, "Copy")
                            .on_hover_text("Copy this link")
                            .clicked()
                        {
                            ui.ctx().copy_text(url.clone());
                        }
                    });
                }
            });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if theme::ghost_muted(ui, "Close").clicked() {
                close = true;
            }
            if theme::secondary(ui, "Copy all").clicked() {
                ui.ctx().copy_text(links.join("\n"));
            }
        });
    });
    if close {
        cx.state.message_links = None;
    }
}

/// The `http` and `https` URLs in `text`, in order of first appearance,
/// each once. A URL runs to whitespace or a quote or angle bracket, and
/// loses the punctuation prose or Markdown hangs on its end (a period,
/// a comma, the `)` of a `[text](url)` link) so the link still opens.
#[must_use]
pub fn web_links(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("http") {
        let candidate = &rest[start..];
        let Some(after_scheme) = candidate
            .strip_prefix("https://")
            .or_else(|| candidate.strip_prefix("http://"))
        else {
            rest = &candidate[4..];
            continue;
        };
        let end = after_scheme
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`'))
            .unwrap_or(after_scheme.len());
        let mut url = &candidate[..candidate.len() - after_scheme.len() + end];
        // Trailing punctuation belongs to the sentence, not the link,
        // except a `)` that closes a `(` inside the URL (Wikipedia).
        loop {
            let trimmed = url.trim_end_matches(['.', ',', ';', ':', '!', '?', ']', '}', '*']);
            let unbalanced = trimmed.ends_with(')')
                && trimmed.matches('(').count() < trimmed.matches(')').count();
            let next = if unbalanced {
                &trimmed[..trimmed.len() - 1]
            } else {
                trimmed
            };
            if next.len() == url.len() {
                break;
            }
            url = next;
        }
        if url.len() > "https://".len() && !found.iter().any(|f| f == url) {
            found.push(url.to_owned());
        }
        rest = &candidate[candidate.len() - after_scheme.len() + end..];
    }
    found
}

/// A single-line text field under its label, which tests (and screen
/// readers) find it by.
pub(super) fn field(ui: &mut Ui, label: &str, value: &mut String) {
    let p = theme::palette(ui);
    ui.spacing_mut().item_spacing.y = 4.0;
    let id = ui
        .label(RichText::new(label).text_style(theme::meta()).color(p.n600))
        .id;
    ui.add(
        egui::TextEdit::singleline(value)
            .background_color(p.bg)
            .margin(egui::Margin::symmetric(10, 7))
            .desired_width(360.0),
    )
    .labelled_by(id);
    ui.add_space(6.0);
}

/// A dialog window: no native title bar, the title as a heading, then
/// `body`. Surface fill and the large shadow come from the theme.
pub(super) fn dialog(ctx: &Context, title: &str, body: impl FnOnce(&mut Ui)) {
    scrim(ctx);
    // The window gets no title of its own: the heading below is the one
    // place the title appears, on screen and in the accessibility tree.
    egui::Window::new("")
        .id(egui::Id::unique(("dialog", title)))
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(GAP, GAP);
            ui.label(RichText::new(title).text_style(theme::brand()));
            ui.add_space(8.0);
            body(ui);
        });
}

/// A translucent sheet over the page under a dialog, so the dialog
/// reads as the thing in front. Drawn as an area below the window and
/// not interactable, so it takes no clicks itself.
fn scrim(ctx: &Context) {
    let dark = ctx.theme() == egui::Theme::Dark;
    let color = if dark {
        egui::Color32::from_black_alpha(120)
    } else {
        egui::Color32::from_black_alpha(60)
    };
    egui::Area::new(egui::Id::unique("dialog-scrim"))
        .order(egui::Order::Middle)
        .interactable(false)
        .fixed_pos(egui::Pos2::ZERO)
        .show(ctx, |ui| {
            let screen = ui.ctx().content_rect();
            ui.painter().rect_filled(screen, 0.0, color);
            ui.allocate_rect(screen, egui::Sense::hover());
        });
}

/// The action row of a dialog: Cancel, then the primary action last.
/// Drawn left to right: a right-to-left row inside an auto-sized window
/// never settles on a width.
pub(super) fn dialog_actions(ui: &mut Ui, primary: &str, ready: bool) -> (bool, bool) {
    let mut confirmed = false;
    let mut cancelled = false;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if theme::ghost_muted(ui, "Cancel").clicked() {
            cancelled = true;
        }
        if ui
            .add_enabled_ui(ready, |ui| theme::primary(ui, primary))
            .inner
            .clicked()
        {
            confirmed = true;
        }
    });
    (confirmed, cancelled)
}

fn add_project(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(mut draft) = cx.state.add_project.take() else {
        return;
    };
    let mut keep = true;
    dialog(ctx, "Add a project", |ui| {
        field(ui, "Name", &mut draft.name);
        field(ui, "Root path", &mut draft.root);
        if let Some(space) = &mut draft.space {
            space_combo(cx, ui, space);
        }
        let ready = !draft.name.trim().is_empty() && !draft.root.trim().is_empty();
        let (add, cancel) = dialog_actions(ui, "Add", ready);
        if add {
            let name = draft.name.trim().to_string();
            let root = PathBuf::from(draft.root.trim());
            cx.dispatch(match draft.space {
                Some(space) => AppAction::AddProjectTo { name, root, space },
                None => AppAction::AddProject { name, root },
            });
            keep = false;
        }
        if cancel {
            keep = false;
        }
    });
    if keep {
        cx.state.add_project = Some(draft);
    }
}

/// The add dialog's "Workspace" choice: the real spaces only.
fn space_combo(cx: &DrawCtx<'_>, ui: &mut Ui, space: &mut SpaceId) {
    let p = theme::palette(ui);
    let id = ui
        .label(
            RichText::new("Workspace")
                .text_style(theme::meta())
                .color(p.n600),
        )
        .id;
    let selected = cx.core.space(*space).map_or("", |s| s.name.as_str());
    egui::ComboBox::from_id_salt("add-project-space")
        .selected_text(selected)
        .width(360.0)
        .show_ui(ui, |ui| {
            for s in cx.core.spaces() {
                ui.selectable_value(space, s.id, &s.name);
            }
        })
        .response
        .labelled_by(id);
    ui.add_space(6.0);
}

pub(super) struct StandingDraft {
    name: String,
    agent: AgentKind,
    instructions: String,
}

impl StandingDraft {
    pub(super) fn new() -> Self {
        Self {
            name: String::new(),
            agent: AgentKind::Codex,
            instructions: String::new(),
        }
    }
}

fn new_standing(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(mut draft) = cx.state.new_standing.take() else {
        return;
    };
    let mut keep = true;
    let modal = egui::Modal::new(egui::Id::unique("create-standing"))
        .frame(egui::Frame::window(&ctx.style_of(ctx.theme())))
        .show(ctx, |ui| {
            let p = theme::palette(ui);
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(235.0, 425.0));
            ui.heading("New standing agent");
            ui.label(theme::meta_text(
                ui,
                "A fresh session on each restart, with its own notes, handoff and Items board.",
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                for kind in [AgentKind::Codex, AgentKind::ClaudeCode] {
                    if theme::tab(ui, kind.label(), draft.agent == kind).clicked() {
                        draft.agent = kind;
                    }
                }
            });
            ui.add_space(8.0);
            let label = ui.label(theme::strong_text("Agent name"));
            ui.add(
                egui::TextEdit::singleline(&mut draft.name)
                    .hint_text("release-desk")
                    .desired_width(f32::INFINITY),
            )
            .labelled_by(label.id);
            let name = draft.name.trim();
            let valid = crate::core::standing::valid_standing_name(name);
            let duplicate = valid && cx.core.standing_record_named(name).is_some();
            if duplicate {
                ui.label(theme::meta_text(ui, "That agent already exists.").color(p.accent_2_text));
            } else if !name.is_empty() && !valid {
                let hint = "Use 1–64 letters, digits, dashes, underscores or dots. No leading dot.";
                ui.label(theme::meta_text(ui, hint).color(p.accent_2_text));
            } else if valid {
                let file = draft.agent.instructions_file();
                ui.label(theme::mono_text(ui, format!("standing/{name}/{file}")));
            }
            ui.add_space(6.0);
            let label = ui.label(theme::strong_text("Instructions (optional)"));
            egui::ScrollArea::vertical()
                .max_height(115.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut draft.instructions)
                            .hint_text("Track releases and put decisions on my board.")
                            .desired_width(f32::INFINITY)
                            .desired_rows(4),
                    )
                    .labelled_by(label.id);
                });
            ui.label(theme::meta_text(
                ui,
                "Leave blank to keep any existing instructions. Text here replaces them.",
            ));
            let (go, cancel) = dialog_actions(ui, "Start agent", valid && !duplicate);
            if go {
                cx.dispatch(AppAction::NewStanding {
                    name: name.to_owned(),
                    agent: draft.agent,
                    instructions: (!draft.instructions.trim().is_empty())
                        .then(|| draft.instructions.clone()),
                    launch_flags: Vec::new(),
                    remote_control: false,
                });
            }
            keep = !go && !cancel;
        });
    if keep && !modal.should_close() {
        cx.state.new_standing = Some(draft);
    }
}

fn new_session(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(mut draft) = cx.state.new_session.take() else {
        return;
    };
    let mut keep = true;
    dialog(ctx, "Create a session", |ui| {
        field(ui, "Name", &mut draft.name);
        kind_radios(ui, &mut draft.kind);
        field(ui, "Directory", &mut draft.cwd);
        let needs_command = matches!(draft.kind, SessionKind::Command | SessionKind::Service);
        if needs_command {
            field(ui, "Command line", &mut draft.command);
        }
        if draft.kind == SessionKind::Command {
            field(ui, "Output files", &mut draft.outputs);
            ui.label(theme::meta_text(
                ui,
                "Patterns relative to the directory, comma-separated: reports/*.pdf",
            ));
        }
        let ready = !draft.name.trim().is_empty()
            && !draft.cwd.trim().is_empty()
            && (!needs_command || !draft.command.trim().is_empty());
        let (create, cancel) = dialog_actions(ui, "Create", ready);
        if create {
            let action = draft.clone().into_action(super::session::login_shell());
            cx.dispatch(action);
            keep = false;
        }
        if cancel {
            keep = false;
        }
    });
    if keep {
        cx.state.new_session = Some(draft);
    }
}

fn kind_radios(ui: &mut Ui, kind: &mut SessionKind) {
    let p = theme::palette(ui);
    ui.label(
        RichText::new("Kind")
            .text_style(theme::meta())
            .color(p.n600),
    );
    ui.horizontal(|ui| {
        ui.radio_value(kind, SessionKind::Shell, "Shell");
        ui.radio_value(
            kind,
            SessionKind::Agent(AgentKind::ClaudeCode),
            "Claude Code",
        );
        ui.radio_value(kind, SessionKind::Agent(AgentKind::Codex), "Codex");
        ui.radio_value(kind, SessionKind::Command, "Command");
        ui.radio_value(kind, SessionKind::Service, "Service");
    });
    ui.add_space(6.0);
}

#[cfg(test)]
mod tests {
    use super::web_links;

    #[test]
    fn web_links_finds_each_url_once_in_order_without_trailing_punctuation() {
        let text = "See https://example.com/a. Also [docs](https://docs.rs/egui), \
                    then <http://old.example.org/path?q=1&r=2>, and https://example.com/a again. \
                    Not a link: httpsomething, ftp://x.y. Wikipedia keeps its paren: \
                    https://en.wikipedia.org/wiki/Rust_(programming_language).";
        assert_eq!(
            web_links(text),
            vec![
                "https://example.com/a",
                "https://docs.rs/egui",
                "http://old.example.org/path?q=1&r=2",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
            ]
        );
    }

    #[test]
    fn web_links_ignores_a_bare_scheme_and_quotes() {
        assert!(web_links("https:// and http:// alone").is_empty());
        assert_eq!(
            web_links("url=\"https://a.b/c\" 'https://d.e/f'"),
            vec!["https://a.b/c", "https://d.e/f"]
        );
    }
}
