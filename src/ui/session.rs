//! The session view: header for one record, and either an
//! embedded terminal (shells, commands, services) or, for agents, the
//! conversation read from the transcript with a message box docked at
//! the bottom. Agents run in Ghostty; the raw screen snapshot is
//! shown in a panel under the message box.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};

use std::time::SystemTime;

use egui::{CornerRadius, Frame, Margin, RichText, Stroke, Ui};
use egui_commonmark::CommonMarkCache;
use egui_term::{BackendSettings, PtyEvent, TerminalBackend, TerminalView};

use super::cards::kind_label;
use super::files::DraggedPath;
use super::{DrawCtx, GAP, Renaming, UiState, theme};
use crate::adapters::files::existing_file;
use crate::core::file_refs;
use crate::core::{
    AgentKind, AppAction, CardState, Composer, PaneHolder, PaneSlot, PinTarget, RecordId,
    ResumeHandle, SessionKind, SessionRecord, Standing, View,
};
use crate::ports::host::HostId;
use crate::ports::transcript::{
    Activity, ActivityKind, Conversation, ToolDetail, Turn, context_window,
};

/// An `egui_term` backend attached to one host session, plus the channel
/// that tells us when its pty closed.
pub struct EmbeddedTerminal {
    backend: TerminalBackend,
    events: Receiver<(u64, PtyEvent)>,
    /// The egui id of the terminal widget after its first frame, so focus
    /// can be handed to it only when nothing else has it.
    widget_id: Option<egui::Id>,
    detached: bool,
}

/// The user's login shell, which runs the attach command and user
/// commands so their PATH and aliases apply.
#[must_use]
pub fn login_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into())
}

fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

impl EmbeddedTerminal {
    /// Spawn `attach` (an argv) through the login shell in `cwd`.
    fn attach(
        id: u64,
        ctx: egui::Context,
        attach: &[String],
        cwd: PathBuf,
    ) -> anyhow::Result<Self> {
        let command = attach
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let env: HashMap<String, String> = [
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("COLORTERM".to_string(), "truecolor".to_string()),
        ]
        .into_iter()
        .collect();
        let (tx, rx) = channel();
        let backend = TerminalBackend::new(
            id,
            ctx,
            tx,
            BackendSettings {
                shell: login_shell(),
                args: vec!["-lc".into(), format!("exec {command}")],
                working_directory: Some(cwd),
                env,
            },
        )?;
        Ok(Self {
            backend,
            events: rx,
            widget_id: None,
            detached: false,
        })
    }

    fn poll(&mut self) {
        while let Ok((_, event)) = self.events.try_recv() {
            if matches!(event, PtyEvent::Exit) {
                self.detached = true;
            }
        }
    }
}

pub fn show(cx: &mut DrawCtx<'_>, ui: &mut Ui, id: RecordId) {
    let Some(record) = cx.core.session(id).cloned() else {
        ui.label("This session no longer exists.");
        return;
    };
    ui.spacing_mut().item_spacing = egui::vec2(GAP, GAP);
    // The page is drawn in one place: while the session has a window
    // of its own, the main window only points there.
    if cx.core.popped_out(id) && cx.state.in_popout != Some(id) {
        ui.label(theme::strong_text(&record.name));
        ui.label(theme::meta_text(
            ui,
            "This session is open in its own window.",
        ));
        if theme::secondary(ui, "Show its window").clicked() {
            cx.dispatch(AppAction::PopOut(id));
        }
        return;
    }
    header(cx, ui, &record);
    match record.kind {
        SessionKind::Agent(_) => agent_body(cx, ui, &record),
        SessionKind::Shell => terminal_body(cx, ui, &record),
        SessionKind::Command | SessionKind::Service => super::runs::page(cx, ui, &record),
    }
}

/// Below this width even a wrapped row of actions would make the header
/// three rows, so only the toggles and More take the second row and the
/// actions go inside More.
const COMPACT_HEADER: f32 = 700.0;

/// The name's least width on the header's one row. Below it the actions
/// move to a row of their own instead.
const NAME_FLOOR: f32 = 120.0;

/// The name's least width on one row while it is being renamed: the
/// editor is a "Session name" label and a 220 pt field, which
/// [`NAME_FLOOR`] would squeeze to a sliver.
const EDITOR_FLOOR: f32 = 320.0;

/// The width the state text counts for when deciding one row or two,
/// whatever it says. Counted whole, a waiting reason naming a long tool
/// would move the header to two rows when the agent starts waiting and
/// back when it is answered; on a tight row the text truncates instead,
/// down to this width, and shows whole on hover.
const STATE_FLOOR: f32 = 120.0;

/// The header: the name as a title with the state beside it and the
/// actions, the view's toggles and More at the right. A shell, command
/// or service page adds one meta line (kind, directory, autostart); an
/// agent's meta line is its conversation's, so it has none here. The
/// directory, the resume handle and the project's commands and
/// services are under More. No frame; the whitespace is the edge.
///
/// Every row here can shrink: a row that cannot widens everything drawn
/// after it, and the conversation would then run under the side panel
/// instead of wrapping. The title truncates. The header is one row when
/// what that row shows (the actions, toggles, More, pane toggles, Rename,
/// the ticket and standing chips) fits beside [`NAME_FLOOR`] of name
/// ([`EDITOR_FLOOR`] while renaming) and [`STATE_FLOOR`] of state text,
/// measured each frame by laying the same widgets out unseen. Otherwise
/// the actions move to a row of their own, and into More in a compact
/// column (under [`COMPACT_HEADER`]) or when that row would wrap, as a
/// standing agent's longer one does beside a pane: at most two rows.
fn header(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let state = cx.core.card_state(record.id);
    let running = cx.core.is_running(record.id);
    questions(cx, ui, record);
    let one_row =
        ui.available_width() >= COMPACT_HEADER && fits_one_row(cx, ui, record, &state, running);
    if !one_row
        && (ui.available_width() < COMPACT_HEADER || !actions_fit_a_row(cx, ui, record, running))
    {
        first_row(cx, ui, record, &state);
        ui.horizontal_wrapped(|ui| {
            header_toggles(cx, ui, record, false);
            header_more(cx, ui, record, true);
        });
    } else if !one_row {
        first_row(cx, ui, record, &state);
        ui.horizontal_wrapped(|ui| {
            header_actions(cx, ui, record, running, false);
            header_toggles(cx, ui, record, false);
            header_more(cx, ui, record, false);
        });
    } else {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                pane_toggle(cx, ui, record, PaneSlot::Right);
                header_more(cx, ui, record, false);
                header_toggles(cx, ui, record, true);
                header_actions(cx, ui, record, running, true);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    pane_toggle(cx, ui, record, PaneSlot::Left);
                    title_row(cx, ui, record, &state);
                });
            });
        });
    }
    if !matches!(record.kind, SessionKind::Agent(_)) {
        page_meta(cx, ui, record);
    }
}

/// Whether the header's one row fits: the same functions the row calls,
/// in the same order so the gaps match, laid out unseen, plus the name's
/// floor and the 2 pt gap after it.
fn fits_one_row(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    record: &SessionRecord,
    state: &CardState,
    running: bool,
) -> bool {
    let probe = measured(ui, "header-probe", |ui| {
        pane_toggle(cx, ui, record, PaneSlot::Right);
        header_more(cx, ui, record, false);
        header_toggles(cx, ui, record, true);
        header_actions(cx, ui, record, running, true);
        pane_toggle(cx, ui, record, PaneSlot::Left);
        title_tail(cx, ui, record, state, Some(STATE_FLOOR));
    });
    probe + name_floor(cx, record.id) + 2.0 <= ui.available_width()
}

/// Whether the actions, toggles and More fit the header's second row
/// without wrapping.
fn actions_fit_a_row(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    record: &SessionRecord,
    running: bool,
) -> bool {
    let probe = measured(ui, "actions-probe", |ui| {
        header_actions(cx, ui, record, running, false);
        header_toggles(cx, ui, record, false);
        header_more(cx, ui, record, false);
    });
    probe <= ui.available_width()
}

/// The least width the title row keeps for `id`'s name or, while it is
/// being renamed, its editor.
fn name_floor(cx: &DrawCtx<'_>, id: RecordId) -> f32 {
    let renaming = cx
        .state
        .rename_draft
        .as_ref()
        .is_some_and(|(draft, _)| *draft == id);
    if renaming { EDITOR_FLOOR } else { NAME_FLOOR }
}

/// The width `draw` takes laid out left to right. The child `Ui` is
/// invisible, which also disables it so nothing in it can be clicked,
/// and a sizing pass, so it paints nothing and adds no accessibility
/// nodes; it is never allocated in `ui`, so the parent's cursor stays
/// put. `salt` keeps its widgets' ids apart from the real ones, whose
/// popups hang off them.
fn measured(ui: &mut Ui, salt: &str, draw: impl FnOnce(&mut Ui)) -> f32 {
    let mut probe = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(salt)
            .sizing_pass()
            .invisible()
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    draw(&mut probe);
    probe.min_rect().width()
}

/// The header's first row when the actions go below it: the left pane's
/// toggle, the title, and the right pane's toggle at the right edge.
fn first_row(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord, state: &CardState) {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            pane_toggle(cx, ui, record, PaneSlot::Right);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                pane_toggle(cx, ui, record, PaneSlot::Left);
                title_row(cx, ui, record, state);
            });
        });
    });
}

/// A session view's toggle for its pane `slot`, at that end of the
/// header's first row. Drawn only on the session's own view, never for a
/// card on a carousel (the strip has them) or a session in a pane.
fn pane_toggle(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord, slot: PaneSlot) {
    let holder = PaneHolder::Session(record.id);
    if cx.state.pane_holder != Some(holder) || cx.state.in_pane == Some(record.id) {
        return;
    }
    let open = cx
        .core
        .holder_panes(holder, &PinTarget::Session(record.id))
        .is_some_and(|p| p.slot(slot).open);
    let folded = match slot {
        PaneSlot::Left => cx.state.pane_folded[0],
        PaneSlot::Right => cx.state.pane_folded[1],
    };
    super::panes::pane_toggle(cx, ui, holder, slot, open, folded);
}

/// A shell's, command's or service's one meta line: its kind, its
/// directory and, for a service the user made, the Autostart checkbox.
fn page_meta(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let p = theme::palette(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(theme::meta_text(ui, kind_label(record.kind)).color(p.n700));
        ui.label(theme::meta_text(ui, "·"));
        let path = record.cwd.display().to_string();
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // A defined service's autostart is the file's request,
            // shown on the Run tab; only the user's own records
            // carry the checkbox.
            if record.kind == SessionKind::Service && record.source.is_none() {
                let mut autostart = record.autostart;
                if ui
                    .checkbox(
                        &mut autostart,
                        RichText::new("Autostart").text_style(theme::meta()),
                    )
                    .on_hover_text("Start with Switchboard when its pane is gone")
                    .changed()
                {
                    cx.dispatch(AppAction::SetAutostart(record.id, autostart));
                }
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(theme::mono_text(ui, path)).truncate());
            });
        });
    });
}

/// The view's own toggles: Side, and for an agent outside a carousel's
/// pane, Terminal and Expand activity. `reversed` draws them last to
/// first, for a right-to-left row.
fn header_toggles(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord, reversed: bool) {
    ui.spacing_mut().item_spacing.x = 2.0;
    ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
    let agent_view =
        matches!(record.kind, SessionKind::Agent(_)) && cx.state.in_pane != Some(record.id);
    if agent_view && !reversed {
        super::panes::items_button(cx, ui, record);
    }
    let mut order = [Toggle::Side, Toggle::Terminal, Toggle::Activity];
    let shown = if agent_view { 3 } else { 1 };
    let order = &mut order[..shown];
    if reversed {
        order.reverse();
    }
    for toggle in order.iter() {
        match toggle {
            Toggle::Side => {
                let on = cx.core.settings().files_open;
                let hint =
                    "Show the project's files and its Run tab beside the session (Cmd+B, Cmd+R)";
                if toggle_button(ui, "Side", on, Some(hint)).clicked() {
                    cx.dispatch(AppAction::SetFilesOpen(!on));
                }
            }
            Toggle::Terminal => {
                let on = cx.state.terminal_open;
                let hint = "Show the raw pane under the message box (Cmd+T)";
                if toggle_button(ui, "Terminal", on, Some(hint)).clicked() {
                    cx.state.terminal_open = !on;
                }
            }
            Toggle::Activity => {
                let on = cx.state.expand_activity;
                if toggle_button(ui, "Expand activity", on, None).clicked() {
                    cx.state.expand_activity = !on;
                }
            }
        }
    }
    if agent_view && reversed {
        super::panes::items_button(cx, ui, record);
    }
}

/// The header's toggles, in the order they read left to right.
enum Toggle {
    Side,
    Terminal,
    Activity,
}

/// A ghost button lit while `on`, with `hint` on hover when it has one.
fn toggle_button(ui: &mut Ui, label: &str, on: bool, hint: Option<&str>) -> egui::Response {
    let button = if on {
        theme::ghost(ui, label)
    } else {
        theme::ghost_muted(ui, label)
    };
    match hint {
        Some(hint) => button.on_hover_text(hint),
        None => button,
    }
}

/// More: what kind of session this is and where it works, its resume
/// handle on the clipboard, and the project's commands and services.
///
/// `with_actions` adds the header's actions as a submenu, for the narrow
/// header whose second row has room for the toggles and More alone.
fn header_more(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord, with_actions: bool) {
    let p = theme::palette(ui);
    ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
    let button = theme::ghost_muted(ui, "More")
        .on_hover_text("The directory, the session id, and the project's commands and services");
    egui::Popup::menu(&button).show(|ui| {
        ui.label(theme::meta_text(ui, kind_label(record.kind)).color(p.n700));
        ui.label(theme::mono_text(ui, record.cwd.display().to_string()));
        if let Some(standing) = &record.standing {
            ui.label(theme::meta_text(ui, standing_text(standing)).color(p.n700));
        }
        ui.separator();
        if with_actions {
            let running = cx.core.is_running(record.id);
            ui.menu_button("Actions", |ui| {
                header_actions(cx, ui, record, running, false);
            });
        }
        if ui.button("Copy directory").clicked() {
            ui.ctx().copy_text(record.cwd.display().to_string());
            ui.close();
        }
        if let Some(handle) = &record.resume {
            id_items(ui, handle);
        }
        if !cx.core.run_entries(record.project).is_empty() {
            ui.separator();
            ui.menu_button("Commands and services", |ui| {
                super::runbar::menu(cx, ui, record.project);
            });
        }
    });
}

/// What a standing agent's More says of it: how often it restarted and
/// how old its hand-off is.
fn standing_text(standing: &Standing) -> String {
    let mut text = format!("standing · restarted {}×", standing.restart_count);
    if let Some(at) = standing.handoff_at {
        text.push_str(" · hand-off ");
        text.push_str(&super::cards::ago_text(at, SystemTime::now()));
    }
    text
}

/// A standing agent's chips that say a Restart is due, its launch
/// prompt never went in, or it asks for Remote Control, after the state
/// text on the title row.
fn standing_chips(cx: &DrawCtx<'_>, ui: &mut Ui, id: RecordId) {
    let p = theme::palette(ui);
    for (text, hint) in standing_chip_texts(cx, id) {
        theme::kicker(ui, text, p.accent_2_text).on_hover_text(hint);
    }
}

/// The standing chips `id` shows, with their hover text.
fn standing_chip_texts(cx: &DrawCtx<'_>, id: RecordId) -> Vec<(&'static str, &'static str)> {
    let mut chips = Vec::new();
    if cx.core.standing_stale(id) {
        chips.push((
            "stale",
            "Its instructions changed since it started; Restart to use them",
        ));
    }
    if cx.core.standing_brief_unsent(id) {
        chips.push((
            "brief not sent",
            "Its launch prompt did not go in; Restart, or tell it to read its notes",
        ));
    }
    if let Some(chip) = cx.core.standing_remote_control(id) {
        chips.push((chip.text(), chip.hint()));
    }
    chips
}

/// What waits on the owner above the title: Claude's folder trust
/// question, and the session's own question, uncut, since the title
/// row's state text has no room for it.
fn questions(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let p = theme::palette(ui);
    // Claude's own folder trust question, answerable from here.
    if cx.core.at_trust_prompt(record.id) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new("Claude asks whether to trust this folder").color(p.accent_2_text),
            );
            if theme::secondary(ui, "Trust this folder")
                .on_hover_text("Answer yes in the pane")
                .clicked()
            {
                cx.dispatch(AppAction::TrustFolder(record.id));
            }
        });
    }
    if let Some(ask) = cx.core.standing_ask(record.id) {
        let ask = ask.to_owned();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.add(egui::Label::new(RichText::new(ask).color(p.accent_2_text)).wrap());
            super::cards::dismiss_ask(cx, ui, record.id);
        });
        super::cards::ask_answer(cx, ui, record.id);
    }
}

/// The resume handle's items in More: copy the session id, or the
/// path of the conversation on disk. The id itself is not shown; it
/// is only ever wanted on the clipboard.
fn id_items(ui: &mut Ui, handle: &ResumeHandle) {
    if ui.button("Copy session id").clicked() {
        ui.ctx().copy_text(handle.provider_id());
        ui.close();
    }
    if let Some(path) = handle.transcript()
        && ui.button("Copy transcript path").clicked()
    {
        ui.ctx().copy_text(path.display().to_string());
        ui.close();
    }
}

/// The title, Rename, and the state with its dot. The title truncates to
/// the room the rest leaves, measured first: a truncating label in a row
/// would otherwise take the whole width and push the rest past the edge.
/// With room to spare the state shows whole; when tight the name keeps
/// its [`name_floor`] and the state truncates, down to [`STATE_FLOOR`].
fn title_row(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord, state: &CardState) {
    let p = theme::palette(ui);
    let fixed = measured(ui, "title-tail-probe", |ui| {
        title_tail(cx, ui, record, state, Some(0.0));
    }) + ui.spacing().item_spacing.x;
    let state_w = ui
        .painter()
        .layout_no_wrap(
            cx.core.state_text(record.id),
            theme::meta().resolve(ui.style()),
            p.text,
        )
        .size()
        .x;
    let available = ui.available_width();
    let whole = available - fixed - state_w;
    let floored = available - fixed - state_w.min(STATE_FLOOR);
    let room = whole.max(floored.min(name_floor(cx, record.id))).max(60.0);
    ui.scope(|ui| {
        ui.set_max_width(room);
        name_or_editor(cx, ui, record);
    });
    title_tail(cx, ui, record, state, None);
}

/// What follows the name on the title row: Rename, the ticket chip, the
/// dot, the state text and the standing chips. `state_slot` of `Some(w)`
/// leaves `w` blank points where the state text goes, for measuring;
/// `None` draws the text, truncated to what the row has left once the
/// standing chips are placed, so a long waiting reason cannot push them
/// off the row.
fn title_tail(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    record: &SessionRecord,
    state: &CardState,
    state_slot: Option<f32>,
) {
    let p = theme::palette(ui);
    if cx.state.rename_draft.is_none() {
        ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
        if theme::ghost_muted(ui, "Rename").clicked() {
            cx.state.rename_draft = Some((record.id, record.name.clone()));
        }
    }
    // A session Dispatch made for a ticket links back to it.
    if let Some(ticket) = cx.core.ticket_of_session(record.id) {
        let (id, label) = (
            ticket.id.clone(),
            ticket
                .number
                .map_or("Ticket".to_owned(), |n| format!("#{n}")),
        );
        if theme::ghost(ui, &label)
            .on_hover_text("The Dispatch ticket this session ran for")
            .clicked()
        {
            cx.dispatch(AppAction::ShowTicket(id));
        }
    }
    theme::status_dot(ui, state, 8.0);
    if let Some(width) = state_slot {
        ui.allocate_exact_size(egui::vec2(width, 1.0), egui::Sense::hover());
    } else {
        let chips = if standing_chip_texts(cx, record.id).is_empty() {
            0.0
        } else {
            measured(ui, "chips-probe", |ui| standing_chips(cx, ui, record.id))
                + ui.spacing().item_spacing.x
        };
        let label = egui::Label::new(
            RichText::new(cx.core.state_text(record.id))
                .text_style(theme::meta())
                .color(p.state_text(state)),
        )
        .truncate();
        ui.scope(|ui| {
            ui.set_max_width((ui.available_width() - chips).max(0.0));
            ui.add(label);
        });
    }
    standing_chips(cx, ui, record.id);
}

/// Open in terminal (or Return), Stop agent, Restart, Kill, Back.
/// `reversed` draws them last to first, for a right-to-left row.
#[allow(clippy::too_many_lines)] // one arm per button
fn header_actions(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    record: &SessionRecord,
    running: bool,
    reversed: bool,
) {
    ui.spacing_mut().item_spacing.x = 2.0;
    let agent = matches!(record.kind, SessionKind::Agent(_));
    let open = if running {
        "Open in terminal"
    } else {
        "Return"
    };
    let entry = matches!(record.kind, SessionKind::Command | SessionKind::Service);
    let standing = record.standing.is_some();
    let mut order = vec![open, "Restart", "Kill", "Working sets", "Back"];
    // An agent's Restart would lose its conversation; a standing agent's
    // memory is its directory, so it keeps one, and its instructions.
    if agent && !standing {
        order.retain(|b| *b != "Restart");
    }
    if standing {
        order.insert(2, "Instructions");
    }
    // A command's page speaks the card's language: ▶ Run (or Start) and
    // Stop, never Return or Restart, which read as something else.
    if entry {
        let run = if record.kind == SessionKind::Service {
            "▶ Start"
        } else {
            "▶ Run"
        };
        order = if running {
            vec!["Stop", "Working sets", "Back"]
        } else {
            vec![run, "Working sets", "Back"]
        };
    }
    // A plan review clones the conversation, so only a Claude Code
    // session with one to clone can start it.
    let reviewable = record.kind == SessionKind::Agent(AgentKind::ClaudeCode)
        && matches!(record.resume, Some(ResumeHandle::ClaudeCode { .. }));
    if reviewable {
        order.insert(1, "Review plan");
    }
    // Undo stays offered while the conversation is still the cut one: a
    // message sent from Switchboard clears it in the record, one typed
    // in the terminal shows as a turn past the cut.
    let undo = record.discard.as_ref().is_some_and(|d| {
        cx.conversations
            .get(record.id)
            .is_none_or(|c| c.turns.len() < d.before)
    });
    if undo {
        order.insert(1, "Undo discard");
    }
    // With the Prompt Box the message panel has no Stop of its own; the
    // plain message box keeps one beside Send.
    if agent && cx.core.settings().prompt_box {
        order.insert(1, "Stop agent");
    }
    // In a session window Back means nothing: it would move the main
    // window. Close window puts the window's own page back there; any
    // other session, one in a side pane included, gets Pop out.
    if cx.state.in_popout == Some(record.id) {
        order.push("Close window");
    } else {
        let at = order.len() - 1;
        order.insert(at, "Pop out");
    }
    // Any window's page, not only the session's own, has no board under
    // it to go back to: a pane session there would move the main window.
    if cx.state.in_popout.is_some() {
        order.retain(|b| *b != "Back");
    }
    if reversed {
        order.reverse();
    }
    for button in order {
        let response = match button {
            "Restart" if standing => theme::ghost(ui, button).on_hover_text(
                "Kill it if it runs, then start a fresh session that reads its instructions and notes",
            ),
            "Restart" => {
                theme::ghost(ui, button).on_hover_text("Stop it if it runs, then start it again")
            }
            "Instructions" => theme::ghost_muted(ui, button)
                .on_hover_text("Edit this standing agent's instructions; Restart to use them"),
            "Working sets" => {
                let response = theme::ghost_muted(ui, button)
                    .on_hover_text("Which working sets show this session");
                egui::Popup::menu(&response).show(|ui| {
                    if super::working_set::set_menu(cx, ui, &PinTarget::Session(record.id)) {
                        ui.close();
                    }
                });
                continue;
            }
            "Kill" | "Back" => theme::ghost_muted(ui, button),
            "Pop out" => theme::ghost_muted(ui, button)
                .on_hover_text("Open this session in a window of its own (Cmd+Shift+P)"),
            "Close window" => theme::ghost_muted(ui, button)
                .on_hover_text("Close this window; the session shows in the main one (Cmd+W)"),
            "Undo discard" => theme::ghost(ui, button)
                .on_hover_text("Put back the conversation the last discard cut away"),
            "Review plan" => theme::ghost(ui, button).on_hover_text(
                "Have a fresh reviewer and a clone of this session revise a plan it wrote",
            ),
            "Stop" => theme::ghost_muted(ui, button).on_hover_text("Kill the process"),
            "Stop agent" => ui
                .add_enabled_ui(running, |ui| theme::ghost_muted(ui, button))
                .inner
                .on_hover_text("Send Escape to the agent (Cmd+.)"),
            "▶ Run" | "▶ Start" => ui
                .add_enabled_ui(record.runnable(), |ui| theme::secondary(ui, button))
                .inner
                .on_hover_text("Run it now; every run keeps its own output"),
            _ => theme::secondary(ui, button),
        };
        if !response.clicked() {
            continue;
        }
        match button {
            "Restart" | "▶ Run" | "▶ Start" => {
                cx.dispatch(AppAction::RestartSession(record.id));
            }
            "Instructions" => {
                cx.state.standing_dialog =
                    super::config::StandingDraft::read(cx.core, cx.services, record.id);
            }
            "Review plan" => {
                let draft = super::workflow::ReviewDraft::open(cx, record.id);
                cx.state.review_dialog = Some(draft);
            }
            "Kill" | "Stop" => cx.dispatch(AppAction::KillSession(record.id)),
            "Stop agent" => cx.dispatch(AppAction::Interrupt(record.id)),
            "Undo discard" => cx.dispatch(AppAction::UndoDiscard(record.id)),
            "Back" => cx.dispatch(AppAction::Back),
            "Pop out" => cx.dispatch(AppAction::PopOut(record.id)),
            "Close window" => cx.dispatch(AppAction::ClosePopout(record.id)),
            _ => cx.dispatch(AppAction::ReturnToSession(record.id)),
        }
    }
}

/// The session name as a heading or, while a rename is under way, a
/// text field: Enter commits, Esc cancels.
fn name_or_editor(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let editing = cx
        .state
        .rename_draft
        .as_ref()
        .is_some_and(|(id, _)| *id == record.id);
    if !editing {
        let name = RichText::new(&record.name).text_style(egui::TextStyle::Heading);
        ui.add(egui::Label::new(name).truncate());
        return;
    }
    let cancel = cx.state.cancel_rename;
    let Some((_, draft)) = cx.state.rename_draft.as_mut() else {
        return;
    };
    match super::rename_field(ui, "Session name", draft, 220.0, cancel) {
        Renaming::Done(name) => {
            cx.state.rename_draft = None;
            if !name.is_empty() && name != record.name {
                cx.dispatch(AppAction::RenameSession(record.id, name));
            }
        }
        Renaming::Cancelled => cx.state.rename_draft = None,
        Renaming::Editing => {}
    }
}

/// Chat layout: the terminal panel, when open, is drawn first so it sits
/// lowest; the message box is a panel docked above it, and the
/// conversation fills what is left.
fn agent_body(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    // The raw pane's flag is one for every session view; a carousel's
    // side pane leaves it to the card.
    if cx.state.terminal_open && cx.state.in_pane != Some(record.id) {
        terminal_panel(cx, ui, record);
    }
    let p = theme::palette(ui);
    // A file row dragged from the file side lights the panel up and, on
    // release, lands in the draft as its path.
    let hovering = egui::DragAndDrop::has_payload_of_type::<DraggedPath>(ui.ctx());
    let stroke = if hovering {
        Stroke::new(2.0, p.accent)
    } else {
        Stroke::NONE
    };
    let prompt_box = cx.core.settings().prompt_box;
    let mut panel = egui::Panel::bottom("message_panel").resizable(prompt_box);
    if prompt_box {
        panel = panel.default_size(super::prompt_box::DEFAULT_HEIGHT);
    }
    let panel = panel
        .frame(Frame::new().stroke(stroke).inner_margin(Margin {
            left: 0,
            right: 0,
            top: if prompt_box { 2 } else { 12 },
            bottom: 4,
        }))
        .show(ui, |ui| {
            if prompt_box {
                super::prompt_box::panel(cx, ui, record);
            } else {
                message_box(cx, ui, record);
            }
        })
        .response;
    if let Some(dropped) = panel.dnd_release_payload::<DraggedPath>() {
        if prompt_box {
            if let Some(editor) = cx.state.prompt_boxes.editors.get_mut(&record.id) {
                let mut text = editor.core().doc().rendered();
                append_path(&mut text, &dropped.0);
                editor.set_text(&text);
            }
        } else {
            let draft = cx.state.input_drafts.entry(record.id).or_default();
            append_path(draft, &dropped.0);
        }
    }
    Frame::new()
        .inner_margin(Margin::symmetric(0, super::GAP_PX / 2))
        .show(ui, |ui| conversation_or_pane(cx, ui, record));
}

/// The raw pane as the lowest panel, under the message box. Hide
/// floats over its top-right corner, so the panel spends no height
/// on a header and closing it never means scrolling back up.
fn terminal_panel(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let p = theme::palette(ui);
    egui::Panel::bottom("terminal_panel")
        .resizable(true)
        .default_size(240.0)
        .frame(Frame::new().fill(p.code_fill).corner_radius(2))
        .show(ui, |ui| {
            let rect = ui.max_rect();
            egui::ScrollArea::both()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| match cx.state.snapshots.get(&record.id) {
                    Some(text) => code_block_with_margin(ui, text, Margin::symmetric(8, 0)),
                    None => {
                        Frame::new()
                            .inner_margin(Margin::symmetric(8, 0))
                            .show(ui, |ui| {
                                ui.label(RichText::new("No snapshot yet.").weak());
                            });
                    }
                });
            // Added after the scroll area in the same layer, so it
            // paints on top and wins the hit test; the right inset
            // clears the vertical scrollbar.
            let mut corner = rect.shrink(4.0);
            corner.max.x -= ui.spacing().scroll.bar_width;
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(corner)
                    .layout(egui::Layout::right_to_left(egui::Align::Min)),
                |ui| {
                    let hide = egui::Button::new(RichText::new("Hide").color(p.n700))
                        .fill(ui.visuals().faint_bg_color);
                    if ui
                        .add(hide)
                        .on_hover_text("Hide the terminal (Cmd+T)")
                        .clicked()
                    {
                        cx.state.terminal_open = false;
                    }
                },
            );
        });
}

/// How long, in seconds, a session's transcript is read before its
/// conversation says "Updating…": an agent at work changes the file at
/// every tool call, and a word that came and went with each read would
/// only blink.
const UPDATING_AFTER: f64 = 1.0;

/// The conversation when the transcript is readable, otherwise the
/// pointer to the terminal and the pane snapshot. Fills what is left.
fn conversation_or_pane(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    // Cloning is offered on the user's own messages of a Claude Code
    // session that has a transcript; the core refuses the rest anyway.
    let cloneable = crate::core::can_fork(record);
    let mut clone_at: Option<usize> = None;
    let mut discard_at: Option<usize> = None;
    let mut open_file: Option<(PathBuf, Option<u32>)> = None;
    // Cloned because the state is borrowed mutably below.
    let root = cx
        .core
        .workspace(record.project)
        .map_or_else(|| record.cwd.clone(), |w| w.project.root.clone());
    ui.set_min_size(ui.available_size());
    // Drawing needs several fields of the UI state at once; taking
    // them apart borrows each on its own, which the borrow checker
    // allows where `cx.state.x` next to `cx.state.y` would not.
    let conversations = cx.conversations;
    let UiState {
        expand_activity,
        expand_applied,
        markdown,
        file_links,
        snapshots,
        reading_since,
        raw_message,
        message_links,
        in_popout,
        conversation_was,
        conversation_now,
        jump_to_turn,
        ..
    } = &mut *cx.state;
    let window = *in_popout;
    let (nudge, jump) = if window.is_none() && cx.core.view() == View::Session(record.id) {
        (super::stick_delta(ui, cx.core.stick()), jump_to_turn.take())
    } else {
        (None, None)
    };
    let snapshot = snapshots.get(&record.id);
    let Some(conversation) = conversations.get(record.id) else {
        no_conversation(ui, record, conversations.error(record.id), snapshot);
        return;
    };
    let updating = reading_since
        .get(&record.id)
        .is_some_and(|since| ui.input(|i| i.time) - since >= UPDATING_AFTER);
    // Just opened in this window, or a message just sent (which forgets
    // the session was drawn): the end is what the user came for.
    let opened = just_opened(conversation_was, conversation_now, (window, record.id));
    conversation_view(
        ui,
        &record.name,
        conversation,
        Toggles {
            expand: expand_activity,
            expand_applied,
            opened,
            updating,
            nudge,
            jump,
        },
        &mut Prose {
            markdown,
            links: file_links,
            record: record.id,
            codex: record.kind == SessionKind::Agent(AgentKind::Codex),
            root: &root,
            cwd: &record.cwd,
        },
        Menus {
            raw_message,
            message_links,
            clone_at: cloneable.then_some(&mut clone_at),
            discard_at: cloneable.then_some(&mut discard_at),
            open_file: &mut open_file,
        },
    );
    // Both borrow the conversation, so the prompts are looked up before
    // dispatching, which needs the whole context again.
    let prompt_of = |before: usize| {
        conversation
            .turns
            .iter()
            .find(|t| t.n == before)
            .map(|t| t.user.clone())
            .unwrap_or_default()
    };
    let clone = clone_at.map(|before| (before, prompt_of(before)));
    let discard = discard_at.map(|before| (before, prompt_of(before)));
    if let Some((before, prompt)) = clone {
        cx.dispatch(AppAction::CloneSession {
            id: record.id,
            before,
            prompt,
        });
    }
    if let Some((before, prompt)) = discard {
        cx.dispatch(AppAction::DiscardTo {
            id: record.id,
            before,
            prompt,
        });
    }
    if let Some((path, line)) = open_file {
        open_file_link(cx, record.id, path, line);
    }
}

/// A file path clicked in a conversation. On a carousel the link goes
/// to the set, and on a session view to its panes, either of which may
/// show it in a side pane; elsewhere it opens the document view.
fn open_file_link(cx: &mut DrawCtx<'_>, record: RecordId, path: PathBuf, line: Option<u32>) {
    match cx.state.pane_holder {
        Some(PaneHolder::Set(set)) => cx.dispatch(AppAction::OpenFileLink {
            set,
            from: crate::core::PinTarget::Session(record),
            path,
            line,
        }),
        Some(PaneHolder::Session(holder)) => cx.dispatch(AppAction::OpenSessionFileLink {
            holder,
            from: record,
            path,
            line,
        }),
        None => cx.dispatch(AppAction::ShowFileRef { record, path, line }),
    }
}

/// What shows with no conversation to draw: the loading view while a
/// first read is due, or, when the transcript cannot be read or there is
/// none to read, the pointer to the terminal, why, and the pane snapshot.
fn no_conversation(
    ui: &mut Ui,
    record: &SessionRecord,
    error: Option<&str>,
    snapshot: Option<&String>,
) {
    if error.is_none() && record.resume.is_some() {
        loading_conversation(ui, record.id, snapshot);
        return;
    }
    let p = theme::palette(ui);
    if record.kind == SessionKind::Agent(AgentKind::Codex) && error.is_none() && snapshot.is_none()
    {
        theme::section(ui, "Codex");
        ui.label("The conversation will appear here when Codex saves its first prompt.");
        ui.label(theme::meta_text(
            ui,
            "Open Terminal to check for sign-in or a folder trust question.",
        ));
        return;
    }
    ui.label(
        RichText::new("This session runs in Ghostty. Use Open in terminal to bring its window up.")
            .color(p.n700),
    );
    if let Some(e) = error {
        ui.label(theme::meta_text(ui, format!("No conversation view: {e}")));
    }
    if let Some(text) = snapshot {
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| code_block(ui, text));
    }
}

/// What shows while a session's first read runs: the conversation's own
/// scroll area, there from the first frame so a wheel event always lands
/// on it, holding a line that says so and the pane snapshot.
fn loading_conversation(ui: &mut Ui, record: RecordId, snapshot: Option<&String>) {
    let p = theme::palette(ui);
    egui::ScrollArea::vertical()
        .id_salt(conversation_salt(record))
        .auto_shrink([false, false])
        .stick_to_bottom(true)
        .show(ui, |ui| {
            ui.label(RichText::new("Loading the conversation…").color(p.n700));
            if let Some(text) = snapshot {
                code_block(ui, text);
            }
        });
}

/// Rows the message box shows before it scrolls.
const MESSAGE_MAX_ROWS: usize = 8;

/// The message box: a multi-line field docked under the conversation.
/// Enter (or Send) types the text into the session's terminal and
/// presses Enter there, without opening its window; Shift+Enter adds a
/// line. Files dropped on the window, or rows dragged in from the file
/// side, land in the draft as paths, which is how an agent is pointed
/// at an image or a document.
fn message_box(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let running = cx.core.is_running(record.id);
    let dropped: Vec<PathBuf> = ui.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .map(|f| f.path().to_path_buf())
            .collect()
    });
    let sending = cx.state.sending.contains(&record.id);
    if take_focus_request(cx, record.id) {
        let field_id = ui.scope_id().with(("message", record.id));
        ui.memory_mut(|m| m.request_focus(field_id));
    }
    let draft = cx.state.input_drafts.entry(record.id).or_default();
    for path in dropped {
        append_path(draft, &path);
    }
    let mut send = false;
    let mut interrupt = false;
    let field_id = ui.scope_id().with(("message", record.id));
    let p = theme::palette(ui);
    // The label is invisible but keeps the field findable by name.
    let label = ui.add(egui::Label::new(RichText::new("Message").size(0.1)));
    let row_height = ui.text_style_height(&egui::TextStyle::Body);
    #[allow(clippy::cast_precision_loss)]
    let max_height = row_height * MESSAGE_MAX_ROWS as f32 + GAP;
    egui::ScrollArea::vertical()
        .id_salt(("message_scroll", record.id))
        .max_height(max_height)
        .show(ui, |ui| {
            let response = ui
                .add_enabled(
                    running,
                    egui::TextEdit::multiline(draft)
                        .id(field_id)
                        .hint_text(
                            "Reply… Enter to send, Shift+Enter for a line, drop files for paths",
                        )
                        .desired_rows(3)
                        .margin(Margin::symmetric(12, 10))
                        .desired_width(f32::INFINITY)
                        .return_key(egui::KeyboardShortcut::new(
                            egui::Modifiers::SHIFT,
                            egui::Key::Enter,
                        )),
                )
                .labelled_by(label.id);
            // Plain Enter is not the field's return key any more, so it
            // reaches us here; Cmd+Enter sends too, for the habit.
            let enter = ui.input(|i| {
                i.key_pressed(egui::Key::Enter)
                    && (i.modifiers.is_none() || i.modifiers.command_only())
            });
            if response.has_focus() && enter {
                send = true;
            }
        });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if ui
            .add_enabled_ui(running, |ui| theme::primary(ui, "Send"))
            .inner
            .clicked()
        {
            send = true;
        }
        if ui
            .add_enabled_ui(running, |ui| theme::ghost_muted(ui, "Stop"))
            .inner
            .on_hover_text("Send Escape to the agent (Cmd+.)")
            .clicked()
        {
            interrupt = true;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new("Drag a file from the tree, or Shift+click it, for its path")
                        .small()
                        .color(p.n600),
                )
                .truncate(),
            );
        });
    });
    // The draft stays in the box until the pane has this message, and
    // only this Send clears it. A delivery or any other write leaves it
    // alone.
    if send && !sending && !draft.trim().is_empty() {
        let text = draft.clone();
        cx.dispatch(AppAction::SendMessage {
            id: record.id,
            text,
            from: Composer::Line,
        });
        ui.memory_mut(|m| m.request_focus(field_id));
    }
    // After the draft's last use, so the borrow of `cx.state` has ended.
    if interrupt {
        cx.dispatch(AppAction::Interrupt(record.id));
    }
}

/// Whether the I key asked for `id`'s message box, taking the ask. A
/// session drawn in a carousel's side pane is never the target.
pub(super) fn take_focus_request(cx: &mut DrawCtx<'_>, id: RecordId) -> bool {
    if cx.state.focus_message != Some(id) || cx.state.in_pane == Some(id) {
        return false;
    }
    cx.state.focus_message = None;
    true
}

/// Add a dropped file's path to a draft as its own word, quoted when
/// it holds spaces so the agent reads it as one path.
pub(super) fn append_path(draft: &mut String, path: &std::path::Path) {
    let shown = path.display().to_string();
    let word = if shown.contains(' ') {
        format!("'{shown}'")
    } else {
        shown
    };
    if !draft.is_empty() && !draft.ends_with([' ', '\n']) {
        draft.push(' ');
    }
    draft.push_str(&word);
}

/// A flick left or right on a session's page: the cursor steps to the
/// previous or next of the user's messages and the conversation is
/// scrolled to it. Past the end means the end of the conversation,
/// which is where a page opens, so the first flick back lands on the
/// latest message.
pub fn jump_message(cx: &mut DrawCtx<'_>, id: RecordId, back: bool) {
    let Some(conversation) = cx.conversations.get(id) else {
        return;
    };
    let count = conversation.turns.len();
    let at = match cx.state.turn_cursor {
        Some((cursor_id, at)) if cursor_id == id => at.min(count),
        _ => count,
    };
    let next = if back {
        at.saturating_sub(1)
    } else {
        (at + 1).min(count)
    };
    cx.state.turn_cursor = Some((id, next));
    cx.state.jump_to_turn = Some(next);
}

/// The salt of a session's conversation area, whether it holds the
/// conversation or the loading line. One per session: a shared one would
/// carry its offset and its stuck flag from one conversation to the next.
fn conversation_salt(record: RecordId) -> (&'static str, RecordId) {
    ("conversation", record)
}

/// Note that this pass draws the conversation `shown`, a (window, record)
/// pair, and say whether that makes it just opened: the window drew it
/// neither on the previous pass nor earlier on this one. The second half
/// is for a session's own window, which repeats a discarded drawing by
/// itself, without the main window's frame running again to turn `now`
/// into `was`.
fn just_opened(
    was: &HashSet<(Option<RecordId>, RecordId)>,
    now: &mut HashSet<(Option<RecordId>, RecordId)>,
    shown: (Option<RecordId>, RecordId),
) -> bool {
    // `insert` always runs, so the pair lands in `now` for the next pass;
    // its result is true only the first time the pair is drawn in this pass.
    now.insert(shown) && !was.contains(&shown)
}

/// Send the session's conversation area to its end, from before it is
/// drawn: a fresh scroll state sticks to the end, and the pass is
/// discarded so the next is the one painted. An offset past the end does
/// not work in egui 0.37; docs/design.md ("Session views open at the end
/// of the current conversation") has the account.
fn jump_to_end(ui: &Ui, record: RecordId) {
    // `ScrollArea::id_salt` makes an `IdSalt` of what it is given first, so
    // the stored state's id goes through one here as well.
    let id = ui.make_persistent_id(egui::IdSalt::new(conversation_salt(record)));
    ui.ctx()
        .data_mut(|d| d.remove::<egui::scroll_area::State>(id));
    ui.ctx()
        .request_discard("the conversation jumped to its end");
}

struct Toggles<'a> {
    /// The first frame of this conversation in its window: scroll to
    /// the end, whatever the scroll of the one shown before.
    opened: bool,
    /// A read of this transcript has run for [`UPDATING_AFTER`], so the
    /// copy shown may be behind the file.
    updating: bool,
    /// How far the controller's stick scrolls the conversation this
    /// frame, in the main window only: the controller has no window.
    nudge: Option<egui::Vec2>,
    /// The turn a jump scrolls to the top this frame; the turns' count
    /// is the end.
    jump: Option<usize>,
    /// The activity fold's state, written back to the UI state.
    expand: &'a mut bool,
    expand_applied: &'a mut Option<bool>,
}

/// The conversation under its toggles: a header line, then the turns in
/// a scroll area that follows new content, with the raw terminal
/// snapshot folded away at the end. Claude Code's own name for the
/// conversation (`/rename`) is shown only when it differs from the
/// record's name, marked as Claude's, so a rename in Switchboard does
/// not leave the old name sitting under the new one; in a narrow column
/// it gives way to the rest of the line.
fn conversation_view(
    ui: &mut Ui,
    name: &str,
    conversation: &Conversation,
    toggles: Toggles<'_>,
    prose: &mut Prose<'_>,
    mut menus: Menus<'_>,
) {
    let Toggles {
        expand,
        expand_applied,
        opened,
        updating,
        nudge,
        jump,
    } = toggles;
    meta_row(ui, name, conversation, updating, prose.codex);
    ui.add_space(2.0);
    // Push the toggle into every section only on the frame it changes,
    // so single sections can still be opened and closed by hand.
    let open = (*expand_applied != Some(*expand)).then_some(*expand);
    *expand_applied = Some(*expand);
    if opened || jump == Some(conversation.turns.len()) {
        jump_to_end(ui, prose.record);
    }
    let scroll = egui::ScrollArea::vertical()
        .id_salt(conversation_salt(prose.record))
        .auto_shrink([false, false])
        .stick_to_bottom(true);
    scroll.show(ui, |ui| {
        if let Some(delta) = nudge {
            ui.scroll_with_delta(delta);
        }
        // Measured once, before any turn: a word egui cannot break
        // widens the layout for everything after it, and a cap read
        // back per turn would only carry that widening along.
        let width = ui.available_width().min(super::document::MAX_READING_WIDTH);
        for (i, turn) in conversation.turns.iter().enumerate() {
            let block = ui.scope(|ui| turn_block(ui, turn, open, prose, width, menus.reborrow()));
            if jump == Some(i) {
                ui.scroll_to_rect(block.response.rect, Some(egui::Align::Min));
            }
        }
    });
}

/// The width the counts keep while Claude's title truncates beside them.
const COUNTS_FLOOR: f32 = 135.0;
/// The least of a truncated title worth drawing.
const TITLE_FLOOR: f32 = 80.0;
/// The space between two parts of the header line.
const META_GAP: f32 = 6.0;

/// The header line over the turns: the counts, Claude's own title when it
/// differs from `name`, and "Updating…" at the end. The parts are measured
/// and the column's width shared out among them, because anything past the
/// edge widens the whole conversation under it. A truncating label still
/// takes the width of its ellipsis when it has no room, so what does not
/// fit is left out: the title first, then "Updating…". Room for
/// "Updating…" is kept whether or not it shows, so its coming and going
/// changes no other part.
fn meta_row(ui: &mut Ui, name: &str, conversation: &Conversation, updating: bool, codex: bool) {
    let p = theme::palette(ui);
    let counts = meta_line(conversation, codex);
    let title = conversation
        .title
        .as_deref()
        .filter(|t| *t != name)
        .map(|t| format!("Claude: {t}"));
    let font = theme::meta().resolve(ui.style());
    let width = |text: &str| {
        ui.painter()
            .layout_no_wrap(text.to_owned(), font.clone(), p.text)
            .size()
            .x
            .ceil()
    };
    let counts_w = width(&counts);
    let title_w = title.as_deref().map(width);
    let dot_w = width("·");
    let word_w = width("Updating…");
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = META_GAP;
        // A part after the counts costs its dot and the gaps around it.
        let dot = dot_w + 2.0 * META_GAP;
        let word = dot + word_w;
        let available = ui.available_width();
        let counts_min = counts_w.min(COUNTS_FLOOR);
        let word_fits = available - word >= counts_min;
        let rest = if word_fits {
            available - word
        } else {
            available
        };
        // The counts' width beside the title, when the title is drawn.
        let beside = title_w.filter(|_| word_fits).and_then(|title_w| {
            let counts_room = (rest - dot - title_w).max(counts_min).min(counts_w);
            let title_room = rest - dot - counts_room;
            (title_room >= TITLE_FLOOR.min(title_w)).then_some(counts_room)
        });
        let before = ui.cursor().left();
        ui.scope(|ui| {
            ui.set_max_width(beside.unwrap_or(rest));
            ui.add(egui::Label::new(theme::meta_text(ui, counts).color(p.n700)).truncate());
        });
        if let (Some(title), Some(_)) = (title, beside) {
            // A truncated line ends at a whole letter, so the counts can
            // leave a little more than was planned.
            let used = ui.cursor().left() - META_GAP - before;
            ui.label(theme::meta_text(ui, "·"));
            ui.scope(|ui| {
                ui.set_max_width(rest - dot - used);
                ui.add(egui::Label::new(theme::meta_text(ui, title)).truncate())
                    .on_hover_text(
                        "The conversation's name inside Claude Code (/rename); Rename above \
                         changes only Switchboard's name for the session",
                    );
            });
        }
        if updating && word_fits {
            ui.label(theme::meta_text(ui, "·"));
            ui.label(theme::meta_text(ui, "Updating…"));
        }
    });
}

fn meta_line(c: &Conversation, codex: bool) -> String {
    let mut parts = vec![format!("{} turns", c.turns.len())];
    parts.extend(c.model.clone());
    parts.extend(c.branch.clone());
    if let (Some(used), Some(model)) = (c.context_tokens(), c.model.as_deref()) {
        let used_k = f64_from(used) / 1000.0;
        if let Some(window) = c
            .context_limit
            .or_else(|| (!codex).then(|| context_window(model)))
        {
            parts.push(format!(
                "ctx {used_k:.0}k / {:.0}k ({}%)",
                f64_from(window) / 1000.0,
                used.saturating_mul(100) / window.max(1)
            ));
        } else {
            parts.push(format!("ctx {used_k:.0}k"));
        }
    }
    parts.extend(c.version.as_ref().map(|v| format!("v{v}")));
    if c.start.is_some() && c.end.is_some() {
        parts.push(format!(
            "{} → {} ({})",
            time_text(c.start),
            time_text(c.end),
            elapsed_text(c.start, c.end)
        ));
    }
    let mut out = format!("out {:.1}k tok", f64_from(c.usage.output) / 1000.0);
    if c.models.len() > 1 {
        let split: Vec<String> = c
            .models
            .iter()
            .map(|(m, u)| {
                let name = m.strip_prefix("claude-").unwrap_or(m);
                format!("{name} {:.1}k", f64_from(u.output) / 1000.0)
            })
            .collect();
        out = format!("{out} ({})", split.join(", "));
    }
    parts.push(out);
    parts.push(format!(
        "cache read {:.1}M",
        f64_from(c.usage.cache_read) / 1e6
    ));
    parts.join(" · ")
}

/// Precision loss is fine for a display figure.
#[allow(clippy::cast_precision_loss)]
fn f64_from(n: u64) -> f64 {
    n as f64
}

fn time_text(t: Option<SystemTime>) -> String {
    t.map_or_else(String::new, |t| {
        chrono::DateTime::<chrono::Local>::from(t)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    })
}

/// "5m" or "1.5h" between two times; empty when either is missing.
fn elapsed_text(a: Option<SystemTime>, b: Option<SystemTime>) -> String {
    let (Some(a), Some(b)) = (a, b) else {
        return String::new();
    };
    let secs = b.duration_since(a).map_or(0, |d| d.as_secs());
    let mins = secs.div_ceil(60).max(u64::from(secs > 30));
    if mins < 60 {
        format!("{mins}m")
    } else {
        format!("{:.1}h", f64_from(mins) / 60.0)
    }
}

fn user_prompt(ui: &mut Ui, turn: &Turn) -> egui::Rect {
    let p = theme::palette(ui);
    // The user's turn: teal-tinted block, kicker "YOU · time".
    Frame::new()
        .fill(p.accent_fill)
        .stroke(theme::block_edge(p))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(GAP, 6.0);
            ui.horizontal(|ui| {
                let mut kicker = format!("You · {}", time_text(turn.at));
                if let Some(mode) = &turn.permission_mode {
                    kicker = format!("{kicker} · {mode}");
                }
                theme::kicker(ui, &kicker, p.accent_text);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("#{}", turn.n))
                            .small()
                            .color(p.accent_on_fill.gamma_multiply(0.6)),
                    );
                });
            });
            scrolls_sideways(ui, ("user", turn.n), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&turn.user)
                            .font(theme::reading())
                            .color(p.accent_on_fill),
                    )
                    .wrap(),
                );
            });
        })
        .response
        .rect
}

/// One turn: the prompt, then the agent's messages in order, each with
/// the folded tool activity that led to it, and the final answer.
fn turn_block(
    ui: &mut Ui,
    turn: &Turn,
    open: Option<bool>,
    prose: &mut Prose<'_>,
    width: f32,
    mut menus: Menus<'_>,
) {
    let p = theme::palette(ui);
    // Back to the reading width whatever the turns above did to it.
    ui.set_max_width(width);
    ui.spacing_mut().item_spacing.y = 10.0;
    let user_rect = user_prompt(ui, turn);
    message_menu(
        ui,
        user_rect,
        ("user", turn.n),
        turn.n,
        &turn.user,
        menus.reborrow(),
    );
    // Text the agent wrote along the way splits the activity into groups:
    // the tools before each message fold under it, the message itself
    // reads like the answer. The first group carries the turn's totals.
    let mut group_start = 0;
    let mut groups = 0;
    for (i, a) in turn.activity.iter().enumerate() {
        if a.kind != ActivityKind::Text {
            continue;
        }
        activity_group(ui, turn, group_start..i, groups, open);
        groups += 1;
        group_start = i + 1;
        let text = file_refs::message_text(a);
        let (rect, clicked) = agent_block(ui, &time_text(a.at), text, ("agent", turn.n, i), prose);
        if clicked.is_some() {
            *menus.open_file = clicked;
        }
        message_menu(
            ui,
            rect,
            ("agent", turn.n, i),
            turn.n,
            text,
            menus.without_clone(),
        );
    }
    activity_group(ui, turn, group_start..turn.activity.len(), groups, open);
    // The answer: surface block, kicker "CLAUDE · time", Markdown.
    let mut clicked = None;
    let final_rect = theme::surface(ui)
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(GAP, 6.0);
            theme::kicker(
                ui,
                &format!("{} · {}", prose.speaker(), time_text(turn.end)),
                p.n600,
            );
            if turn.final_text.is_empty() {
                ui.label(
                    RichText::new("no final response (interrupted or tool-only)")
                        .text_style(theme::excerpt())
                        .color(p.n600),
                );
            } else {
                scrolls_sideways(ui, ("final", turn.n), |ui| {
                    super::document::markdown_style(ui);
                    clicked = linked_prose(ui, prose, &turn.final_text);
                });
            }
        })
        .response
        .rect;
    if clicked.is_some() {
        *menus.open_file = clicked;
    }
    if !turn.final_text.is_empty() {
        message_menu(
            ui,
            final_rect,
            ("final", turn.n),
            turn.n,
            &turn.final_text,
            menus.without_clone(),
        );
    }
    silent_note(ui, turn);
    ui.add_space(6.0);
}

/// One small muted line under the answer for a run of silent replies.
fn silent_note(ui: &mut Ui, turn: &Turn) {
    if let Some(run) = &turn.silent {
        let muted = theme::palette(ui).n600;
        ui.label(RichText::new(silent_line(run)).small().color(muted));
    }
}

/// The line under an answer a standing agent's silent wakes left in
/// place: `no update ×4, last 17:56`, the time local.
#[must_use]
fn silent_line(run: &crate::core::SilentRun) -> String {
    match run.last {
        Some(t) => format!(
            "no update ×{}, last {}",
            run.count,
            chrono::DateTime::<chrono::Local>::from(t).format("%H:%M")
        ),
        None => format!("no update ×{}", run.count),
    }
}

/// One folded list of activity rows. The first group of a turn shows
/// the turn's totals and appears even when empty; a later group shows
/// its own count and appears only with rows to show.
fn activity_group(
    ui: &mut Ui,
    turn: &Turn,
    range: std::ops::Range<usize>,
    group: usize,
    open: Option<bool>,
) {
    if group > 0 && range.is_empty() {
        return;
    }
    let p = theme::palette(ui);
    let rows = &turn.activity[range.clone()];
    let title = if group == 0 {
        stats_line(turn)
    } else {
        group_line(rows)
    };
    Frame::new()
        .inner_margin(Margin::symmetric(4, 0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(GAP, 4.0);
            egui::CollapsingHeader::new(
                RichText::new(title).text_style(theme::meta()).color(p.n700),
            )
            .id_salt(("activity", turn.n, group))
            .open(open)
            .show(ui, |ui| {
                if rows.is_empty() {
                    ui.label(
                        RichText::new("no tool activity")
                            .text_style(theme::excerpt())
                            .color(p.n600),
                    );
                }
                for (i, a) in rows.iter().enumerate() {
                    activity_row(ui, a, (turn.n, range.start + i));
                }
            });
        });
}

/// "3 tools · 1 error" for one group of activity rows.
fn group_line(rows: &[Activity]) -> String {
    let tools = rows.iter().filter(|a| a.kind == ActivityKind::Tool).count();
    let errors = rows.iter().filter(|a| a.error).count();
    let mut parts = vec![format!("{tools} tools")];
    if errors > 0 {
        parts.push(format!("{errors} errors"));
    }
    parts.join(" · ")
}

/// A message from the agent: surface block, kicker "AGENT · time",
/// Markdown. Returns its rect for the context menu, and the file of a
/// path link clicked in it.
fn agent_block(
    ui: &mut Ui,
    when: &str,
    text: &str,
    salt: (&str, usize, usize),
    prose: &mut Prose<'_>,
) -> (egui::Rect, Option<(PathBuf, Option<u32>)>) {
    let p = theme::palette(ui);
    let mut clicked = None;
    let rect = theme::surface(ui)
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(GAP, 6.0);
            theme::kicker(ui, &format!("{} · {when}", prose.speaker()), p.n600);
            scrolls_sideways(ui, salt, |ui| {
                super::document::markdown_style(ui);
                clicked = linked_prose(ui, prose, text);
            });
        })
        .response
        .rect;
    (rect, clicked)
}

/// What drawing an agent's prose needs: the Markdown cache, and the
/// file-link cache with the places a relative path resolves against.
struct Prose<'a> {
    codex: bool,
    markdown: &'a mut CommonMarkCache,
    links: &'a mut file_refs::Cache,
    record: RecordId,
    root: &'a Path,
    cwd: &'a Path,
}

impl Prose<'_> {
    fn speaker(&self) -> &'static str {
        if self.codex { "Codex" } else { "Agent" }
    }
}

/// Draw `text` with the file paths it names as links, scanning it the
/// first time it is drawn. Returns the file and line of a link clicked.
fn linked_prose(ui: &mut Ui, prose: &mut Prose<'_>, text: &str) -> Option<(PathBuf, Option<u32>)> {
    let (root, cwd) = (prose.root, prose.cwd);
    let linked = prose
        .links
        .entry((prose.record, file_refs::text_key(text)))
        .or_insert_with(|| file_refs::link(text, |r| existing_file(&r.path, root, cwd)));
    let hit =
        super::markdown::show_linked(ui, prose.markdown, &linked.markdown, linked.targets.len())?;
    linked.targets.get(hit).cloned()
}

/// Text that wraps at the visible width but, where a word or a table
/// cannot wrap, scrolls sideways inside its block instead of widening
/// the block and everything under it.
fn scrolls_sideways(ui: &mut Ui, salt: impl egui::AsIdSalt, add: impl FnOnce(&mut Ui)) {
    let width = ui.available_width();
    egui::ScrollArea::horizontal()
        .id_salt(salt)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.set_max_width(width);
            add(ui);
        });
}

/// What the message menus write back: the text to show in the raw
/// dialog, the links to list, and (when the session can be cloned) the
/// turn number the user chose to fork before.
struct Menus<'a> {
    raw_message: &'a mut Option<String>,
    message_links: &'a mut Option<Vec<String>>,
    clone_at: Option<&'a mut Option<usize>>,
    discard_at: Option<&'a mut Option<usize>>,
    /// A file path link clicked in the agent's prose, and its line.
    open_file: &'a mut Option<(PathBuf, Option<u32>)>,
}

impl Menus<'_> {
    fn reborrow(&mut self) -> Menus<'_> {
        Menus {
            raw_message: self.raw_message,
            message_links: self.message_links,
            clone_at: self.clone_at.as_deref_mut(),
            discard_at: self.discard_at.as_deref_mut(),
            open_file: self.open_file,
        }
    }
    /// The same menus without the clone and discard items, for the
    /// agent's messages.
    fn without_clone(&mut self) -> Menus<'_> {
        Menus {
            raw_message: self.raw_message,
            message_links: self.message_links,
            clone_at: None,
            discard_at: None,
            open_file: self.open_file,
        }
    }
}

/// The right-click menu of one message (the user's prompt or the
/// agent's answer) covering `rect`: Copy; View raw, which opens the
/// text unformatted in a dialog for when the Markdown renders badly;
/// and View links, which lists the message's web links to click. "Clone
/// session" is offered on the user's own messages of a cloneable session.
///
/// The block is not made clickable: that would put it above the labels
/// and links inside it in egui's hit test and take their clicks. The
/// pointer is checked directly instead, and the menu is opened by hand.
fn message_menu(
    ui: &mut Ui,
    rect: egui::Rect,
    salt: impl egui::AsIdSalt,
    turn: usize,
    text: &str,
    menus: Menus<'_>,
) {
    let response = ui.interact(rect, ui.scope_id().with(salt), egui::Sense::hover());
    let right_clicked = ui.input(|i| {
        i.pointer.button_clicked(egui::PointerButton::Secondary)
            && i.pointer.interact_pos().is_some_and(|p| rect.contains(p))
    });
    egui::Popup::menu(&response)
        .open_memory(right_clicked.then_some(egui::SetOpenCommand::Bool(true)))
        .at_pointer_fixed()
        .show(|ui| {
            if ui.button("Copy").clicked() {
                ui.ctx().copy_text(text.to_owned());
                ui.close();
            }
            if ui.button("View raw").clicked() {
                *menus.raw_message = Some(text.to_owned());
                ui.close();
            }
            // Offered only when there is something to list: an empty
            // dialog would say less than a missing item.
            let links = super::dialogs::web_links(text);
            if !links.is_empty() && ui.button("View links").clicked() {
                *menus.message_links = Some(links);
                ui.close();
            }
            if let Some(clone_at) = menus.clone_at
                && ui
                    .button("Clone session")
                    .on_hover_text(
                        "A new session with the conversation up to here, this message ready to send",
                    )
                    .clicked()
            {
                *clone_at = Some(turn);
                ui.close();
            }
            if let Some(discard_at) = menus.discard_at
                && ui
                    .button("Discard to here")
                    .on_hover_text(
                        "Cut this session back to before this message, with it ready to send \
                         again; Undo discard puts everything back until the next message is sent",
                    )
                    .clicked()
            {
                *discard_at = Some(turn);
                ui.close();
            }
        });
}

fn stats_line(t: &Turn) -> String {
    let mut parts = vec![
        format!("{} msgs", t.assistant_msgs),
        format!("{} tools", t.tools),
    ];
    if t.thinking > 0 {
        parts.push(format!("{} thinking", t.thinking));
    }
    if t.errors > 0 {
        parts.push(format!("{} errors", t.errors));
    }
    let d = elapsed_text(t.at, t.end);
    parts.push(if d.is_empty() { "0m".into() } else { d });
    parts.join(" · ")
}

/// A tool row folds open to its input and result; text and system rows
/// are single lines.
fn activity_row(ui: &mut Ui, a: &Activity, salt: (usize, usize)) {
    let p = theme::palette(ui);
    let (glyph, color) = match (a.error, a.kind) {
        (true, _) => ("⚙", p.accent_2_text),
        (false, ActivityKind::Tool) => ("⚙", p.n700),
        (false, ActivityKind::Text) => ("…", p.n600),
        (false, ActivityKind::System) => ("·", p.n600),
    };
    let glyph_color = if a.error { color } else { p.accent_text };
    let mut line = RichText::new(&a.line).color(color);
    line = match a.kind {
        ActivityKind::Text => line.text_style(theme::excerpt()),
        ActivityKind::Tool | ActivityKind::System => line.text_style(theme::meta()),
    };
    match &a.detail {
        Some(detail) => {
            // Not a `CollapsingHeader`: its title never wraps or truncates,
            // and a long tool line would widen the whole conversation.
            let id = ui.make_persistent_id(("tool", salt));
            let mut open = ui.data(|d| d.get_temp(id).unwrap_or(false));
            let arrow = if open { "▾" } else { "▸" };
            let row = ui.add(
                egui::Button::new(
                    RichText::new(format!("{arrow} {glyph} {}", a.line))
                        .text_style(theme::meta())
                        .color(color),
                )
                .frame_when_inactive(false)
                .truncate(),
            );
            if row.on_hover_text(&a.line).clicked() {
                open = !open;
                ui.data_mut(|d| d.insert_temp(id, open));
            }
            if open {
                ui.indent(id, |ui| tool_detail(ui, detail, salt));
            }
        }
        None => {
            ui.horizontal(|ui| {
                ui.label(RichText::new(glyph).color(glyph_color));
                ui.add(egui::Label::new(line).wrap());
            });
        }
    }
}

fn tool_detail(ui: &mut Ui, detail: &ToolDetail, salt: (usize, usize)) {
    let p = theme::palette(ui);
    for (label, text) in [("input", &detail.input), ("result", &detail.result)] {
        theme::kicker(ui, label, p.n600);
        if text.is_empty() {
            ui.label(
                RichText::new("(empty)")
                    .text_style(theme::excerpt())
                    .color(p.n600),
            );
            continue;
        }
        egui::ScrollArea::both()
            .id_salt((label, salt))
            .max_height(200.0)
            .show(ui, |ui| code_block(ui, text));
    }
}

/// Read-only monospace text, selectable: the dark code block of the
/// design on both themes.
pub fn code_block(ui: &mut Ui, text: &str) {
    code_block_with_margin(ui, text, Margin::symmetric(14, 12));
}

/// A [`code_block`] with its own inner margin, for a block that fills a
/// panel edge to edge.
fn code_block_with_margin(ui: &mut Ui, text: &str, margin: Margin) {
    let p = theme::palette(ui);
    // A read-only `TextEdit` paints no background of its own, so the
    // dark fill comes from an explicit frame.
    ui.add(
        egui::TextEdit::multiline(&mut { text })
            .code_editor()
            .text_color(p.code_text)
            .frame(
                Frame::new()
                    .fill(p.code_fill)
                    .corner_radius(2)
                    .inner_margin(margin),
            )
            .desired_width(f32::INFINITY),
    );
}

pub(super) fn terminal_body(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    if !cx.core.is_running(record.id) {
        let note = if cx.state.snapshots.contains_key(&record.id) {
            "Not running. Return starts it again; below is the last output kept on disk."
        } else {
            "Not running. Return starts it again."
        };
        ui.label(RichText::new(note).color(theme::palette(ui).n700));
        if let Some(text) = cx.state.snapshots.get(&record.id) {
            egui::ScrollArea::vertical().show(ui, |ui| code_block(ui, text));
        }
        return;
    }
    live_pane(cx, ui, record);
}

/// The embedded terminal attached to the record's running pane, or a
/// note when another window already draws it.
pub(super) fn live_pane(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    if !cx.state.claim_terminal(record.id) {
        ui.label(theme::meta_text(
            ui,
            "This terminal is shown in another window.",
        ));
        return;
    }
    if !cx.state.embed_terminals {
        ui.label(RichText::new("Embedded terminal disabled.").weak());
        return;
    }
    if !cx.state.terminals.contains_key(&record.id) {
        let attach = cx
            .services
            .host
            .attach_command(&HostId(record.id.host_name()));
        cx.state.next_terminal_id += 1;
        let id = cx.state.next_terminal_id;
        match EmbeddedTerminal::attach(id, ui.ctx().clone(), &attach, record.cwd.clone()) {
            Ok(term) => {
                cx.state.terminals.insert(record.id, term);
            }
            Err(e) => {
                ui.label(
                    RichText::new(format!("Could not open a terminal: {e}"))
                        .color(ui.visuals().error_fg_color),
                );
                return;
            }
        }
    }
    let focused = ui.ctx().memory(egui::Memory::focused);
    let Some(term) = cx.state.terminals.get_mut(&record.id) else {
        return;
    };
    term.poll();
    if term.detached {
        ui.label(RichText::new("Terminal detached.").weak());
        if ui.button("Reconnect").clicked() {
            cx.state.terminals.remove(&record.id);
        }
        return;
    }
    // Take focus when nothing else has it (so typing just works) and keep
    // it once we have it, but never steal it from the notes field.
    let want_focus = match (focused, term.widget_id) {
        (None, _) => true,
        (Some(f), Some(w)) => f == w,
        (Some(_), None) => false,
    };
    let size = ui.available_size();
    let view = TerminalView::new(ui, &mut term.backend)
        .set_focus(want_focus)
        .set_size(size);
    let response = ui.add(view);
    term.widget_id = Some(response.id);
    // A key into the pane may leave a draft in the agent's input box,
    // which no hook reports; the core holds deliveries off for a while.
    let typed = response.has_focus()
        && ui.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Text(_)
                        | egui::Event::Paste(_)
                        | egui::Event::Key { pressed: true, .. }
                )
            })
        });
    if typed {
        cx.dispatch(AppAction::InputTyped { id: record.id });
    }
}

#[cfg(test)]
mod tests {
    use super::{EmbeddedTerminal, append_path, just_opened};
    use crate::core::RecordId;
    use std::collections::HashSet;
    use std::path::Path;

    #[test]
    fn a_conversation_is_just_opened_once_until_it_leaves_the_window() {
        let (a, b) = (RecordId::new(), RecordId::new());
        let own = Some(a);
        let (mut was, mut now) = (HashSet::new(), HashSet::new());
        assert!(just_opened(&was, &mut now, (own, a)));
        assert!(just_opened(&was, &mut now, (own, b)), "each on its own");
        // The window's drawing repeated within the frame: `was` is as it
        // was, and only `now` knows.
        assert!(!just_opened(&was, &mut now, (own, a)));
        assert!(!just_opened(&was, &mut now, (own, b)));
        assert!(just_opened(&was, &mut now, (None, b)), "another window");
        // The next pass, with `b` gone from the session's window.
        was = std::mem::take(&mut now);
        assert!(!just_opened(&was, &mut now, (own, a)));
        assert!(now.contains(&(own, a)), "noted though it was there");
        was = std::mem::take(&mut now);
        assert!(just_opened(&was, &mut now, (own, b)), "back again");
        assert!(!just_opened(&was, &mut now, (own, a)), "still there");
    }

    /// Open descriptors of this process, as the kernel lists them.
    fn open_fds() -> usize {
        std::fs::read_dir("/dev/fd").map_or(0, Iterator::count)
    }

    /// A dropped terminal gives back its pty, its poller, and its two
    /// threads; a page that opens one per frame must not run out of
    /// files.
    #[test]
    #[cfg(unix)]
    fn a_dropped_terminal_releases_its_descriptors() {
        // The login shell runs the attach; a CI box without it skips.
        if !Path::new(&super::login_shell()).exists() {
            return;
        }
        let ctx = egui::Context::default();
        let attach = vec!["sleep".to_owned(), "30".to_owned()];
        let cwd = std::env::temp_dir();
        // Warm up: the first terminal loads what the rest share.
        drop(EmbeddedTerminal::attach(0, ctx.clone(), &attach, cwd.clone()).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(300));
        let baseline = open_fds();
        for id in 1..=20 {
            let term = EmbeddedTerminal::attach(id, ctx.clone(), &attach, cwd.clone()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(term);
        }
        // The threads close their ends after the drop returns, and on a
        // loaded machine that takes longer than a fixed pause; wait for
        // the release rather than assume its speed.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut after = open_fds();
        while after > baseline + 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
            after = open_fds();
        }
        assert!(
            after <= baseline + 2,
            "{baseline} descriptors before, {after} after twenty terminals"
        );
    }

    #[test]
    fn dropped_paths_join_the_draft_as_words() {
        let mut draft = String::new();
        append_path(&mut draft, Path::new("/tmp/a.png"));
        assert_eq!(draft, "/tmp/a.png");
        append_path(&mut draft, Path::new("/tmp/with space.png"));
        assert_eq!(draft, "/tmp/a.png '/tmp/with space.png'");
        let mut draft = "look at\n".to_owned();
        append_path(&mut draft, Path::new("/x"));
        assert_eq!(draft, "look at\n/x");
    }
}
