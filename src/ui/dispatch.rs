//! The Dispatch page: every ticket with what waits on the user and a
//! console for `dispatch` commands; one ticket in full is `ticket.rs`.
//! Everything shown came through Dispatch's port as a view; a button is
//! an action the core turns into one call.

use std::path::PathBuf;

use egui::{RichText, Ui};

use super::ticket::{TicketTab, finalize_note_id};
use super::{DrawCtx, GAP, theme};
use crate::core::dispatch::{parked, revisable, ticket_source, ticket_stage};
use crate::core::{
    AppAction, RunnerStanding, SupervisorState, TicketOnly, TicketSort, View, WaitingAgent,
};
use crate::ports::dispatch::{DecisionView, NoteRouteView, ProjectView, TicketView};

/// The console pane's height on the overview.
const CONSOLE_HEIGHT: f32 = 280.0;
/// The runner pane's height on the overview.
const RUNNER_HEIGHT: f32 = 220.0;

pub fn show(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    let p = theme::palette(ui);
    ui.spacing_mut().item_spacing = egui::vec2(GAP, GAP);
    let core = cx.core;
    let status = &core.dispatch_state().status;
    ui.horizontal(|ui| {
        ui.label(RichText::new("Dispatch").text_style(theme::h1()));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            pop_out_button(cx, ui);
            if theme::ghost_muted(ui, "Settings…")
                .on_hover_text("Ticket worktrees")
                .clicked()
            {
                if cx.state.surface == super::Surface::Main {
                    cx.state.preferences = Some(super::switcher::Preferences::dispatch());
                } else {
                    cx.state.dispatch_settings = !cx.state.dispatch_settings;
                }
            }
        });
    });
    if cx.state.surface == super::Surface::DispatchWindow && cx.state.dispatch_settings {
        let modal = egui::Modal::new(egui::Id::unique("worktrees")).show(ui.ctx(), |ui| {
            ui.set_width((ui.ctx().content_rect().width() - 64.0).clamp(240.0, 460.0));
            worktrees(cx, ui);
            if theme::secondary(ui, "Done").clicked() {
                ui.close();
            }
        });
        if modal.should_close() {
            cx.state.dispatch_settings = false;
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (title, console) in [("Tickets", false), ("Runner & console", true)] {
            if theme::tab(ui, title, cx.state.dispatch_tools == console).clicked() {
                cx.state.dispatch_tools = console;
            }
        }
        ui.separator();
        runner_row(cx, ui, status.tickets.len());
    });
    ui.separator();
    if cx.state.dispatch_tools {
        egui::ScrollArea::vertical()
            .id_salt("dispatch-tools")
            .show(ui, |ui| {
                theme::kicker(ui, "Console", p.n600);
                console(cx, ui);
                if let Some(record) = core.runner().and_then(|id| core.session(id)) {
                    theme::section(ui, "Runner");
                    runner(cx, ui, record);
                }
            });
        return;
    }
    project_chips(cx, ui, &status.projects);
    let chosen = cx.state.dispatch_project.clone();
    let pending = core.pending_decisions_in(chosen.as_deref());
    let agents = core.waiting_agents_in(chosen.as_deref());
    let waiting = pending.len() + agents.len();
    let wide = ui.available_width() >= 850.0 && waiting > 0;
    let inbox = |cx: &mut DrawCtx<'_>, ui: &mut Ui| {
        waiting_section(cx, ui, wide, &pending, &agents, &status.tickets);
    };
    if wide {
        // Independent scroll positions keep decisions reachable while
        // browsing a long queue and vice versa.
        let width = ui.available_width();
        let right = (width * 0.42).min(560.0);
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            let left = width - right - 2.0 * GAP;
            ui.allocate_ui(egui::vec2(left, height), |ui| {
                ui.vertical(|ui| {
                    ui.set_width(left);
                    queue(cx, ui, &status.projects);
                });
            });
            ui.vertical(|ui| {
                ui.set_width(right);
                egui::ScrollArea::vertical()
                    .id_salt("inbox")
                    .auto_shrink(false)
                    .show(ui, |ui| inbox(cx, ui));
            });
        });
    } else {
        egui::ScrollArea::vertical()
            .id_salt("inbox")
            .max_height((ui.available_height() * 0.45).max(72.0))
            .auto_shrink([false, true])
            .show(ui, |ui| inbox(cx, ui));
        queue(cx, ui, &status.projects);
    }
}

fn queue(cx: &mut DrawCtx<'_>, ui: &mut Ui, projects: &[ProjectView]) {
    let chosen = cx.state.dispatch_project.clone();
    listing_controls(cx, ui);
    egui::ScrollArea::vertical()
        .id_salt(("queue", &chosen, cx.state.dispatch_listing.only.label()))
        .auto_shrink(false)
        .show(ui, |ui| {
            let visible = projects
                .iter()
                .filter(|p| chosen.as_ref().is_none_or(|c| c == &p.name));
            // Above the tickets, which can run to hundreds: the
            // supervisor's controls and why nothing new starts must not
            // be at the end of that list.
            for project in visible.clone() {
                supervisor_ask(cx, ui, project);
            }
            if !projects.is_empty() {
                theme::kicker(ui, "Project capacity", theme::palette(ui).n600);
                project_limits(cx, ui, visible);
            }
            ticket_table(cx, ui);
        });
}

/// Both the main preferences and the detached window edit the same
/// draft. Moving existing worktrees always takes a separate action.
pub(super) fn worktrees(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    let root = &cx.core.dispatch_state().status.worktrees;
    ui.label(theme::strong_text("Ticket worktrees"));
    if root.as_os_str().is_empty() {
        ui.label(theme::meta_text(
            ui,
            "Start the runner in Dispatch to read the current directory.",
        ));
    } else {
        ui.label(theme::mono_text(ui, root.display().to_string()));
    }
    let label = ui.label("Move to");
    let draft = &mut cx.state.worktree_draft;
    ui.add(
        egui::TextEdit::singleline(draft)
            .hint_text("~/.dispatch/worktrees")
            .desired_width(f32::INFINITY),
    )
    .labelled_by(label.id);
    let path = draft.trim().to_owned();
    ui.label(theme::meta_text(ui, "Set changes the location for new tickets. Set and migrate also moves existing idle worktrees."));
    ui.add_enabled_ui(
        !path.is_empty() && cx.core.dispatch_state().connected,
        |ui| {
            ui.horizontal_wrapped(|ui| {
                for (label, migrate) in [("Set", false), ("Set and migrate", true)] {
                    if theme::secondary(ui, label).clicked() {
                        cx.dispatch(AppAction::DispatchWorktrees {
                            path: Some(PathBuf::from(&path)),
                            migrate,
                        });
                    }
                }
            });
        },
    );
}

/// One chip per project, and All; the chosen one filled.
fn project_chips(cx: &mut DrawCtx<'_>, ui: &mut Ui, projects: &[ProjectView]) {
    if cx
        .state
        .dispatch_project
        .as_ref()
        .is_some_and(|name| !projects.iter().any(|p| &p.name == name))
    {
        cx.state.dispatch_project = None;
    }
    if projects.len() < 2 {
        cx.state.dispatch_project = None;
        return;
    }
    // Keep the ticket controls in reach even with dozens of projects.
    if projects.len() > 6 {
        let choice = &mut cx.state.dispatch_project;
        egui::ComboBox::from_id_salt("dispatch-project")
            .selected_text(choice.as_deref().unwrap_or("All projects"))
            .width(ui.available_width().min(300.0))
            .truncate()
            .show_ui(ui, |ui| {
                ui.selectable_value(choice, None, "All projects");
                for project in projects {
                    ui.selectable_value(choice, Some(project.name.clone()), &project.name);
                }
            });
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let mut choice = cx.state.dispatch_project.clone();
        let all = choice.is_none();
        if theme::tab(ui, "All", all).clicked() {
            choice = None;
        }
        for project in projects {
            let on = choice.as_deref() == Some(project.name.as_str());
            if theme::tab(ui, &project.name, on)
                .on_hover_text(format!("Only {}'s tickets and decisions", project.name))
                .clicked()
            {
                choice = Some(project.name.clone());
            }
        }
        cx.state.dispatch_project = choice;
    });
}

/// One line per project: how many slots and decisions its policy
/// allows and what holds new starts back, and its supervisor's chip.
fn project_limits<'a>(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    projects: impl Iterator<Item = &'a ProjectView>,
) {
    let p = theme::palette(ui);
    for project in projects {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(theme::strong_text(&project.name));
            ui.label(theme::meta_text(
                ui,
                format!(
                    "{} · {} of {} decisions waiting",
                    project.slots_line(),
                    project.pending,
                    project.waiting_on_me
                ),
            ));
            if let Some(why) = project.held() {
                ui.label(theme::meta_text(ui, "·"));
                ui.label(
                    RichText::new(format!("nothing new starts: {why}"))
                        .text_style(theme::meta())
                        .color(p.accent_2_text),
                );
            }
            supervisor_chip(cx, ui, project);
        });
    }
    confirm_supervisor_fresh(cx, ui.ctx());
}

/// What the supervisor asked, uncut on a line of its own: the chip's
/// row has no room for a question the owner must read to answer.
fn supervisor_ask(cx: &mut DrawCtx<'_>, ui: &mut Ui, project: &ProjectView) {
    let Some(chip) = cx.core.supervisor_chip(project) else {
        return;
    };
    let (Some(id), Some(ask)) = (chip.session, chip.ask) else {
        return;
    };
    let p = theme::palette(ui);
    ui.label(theme::strong_text(format!("{} · Supervisor", project.name)));
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add(
            egui::Label::new(
                RichText::new(ask)
                    .text_style(theme::meta())
                    .color(p.accent_2_text),
            )
            .wrap(),
        );
        super::cards::dismiss_ask(cx, ui, id);
    });
    super::cards::ask_answer(cx, ui, id);
}

/// The project's supervisor: what it is doing, and Open, Resume, Trust
/// and Fresh where they apply. Nothing for a project without one.
fn supervisor_chip(cx: &mut DrawCtx<'_>, ui: &mut Ui, project: &ProjectView) {
    let Some(chip) = cx.core.supervisor_chip(project) else {
        return;
    };
    let Some(view) = project.supervisor.as_ref() else {
        return;
    };
    let p = theme::palette(ui);
    ui.label(theme::meta_text(ui, "·"));
    let mut words = format!("Supervisor · {}", chip.state.label());
    if view.seed_stale {
        words.push_str(" · seed changed");
    }
    if view.fresh_pending {
        words.push_str(" · starting");
    }
    let label = ui.label(theme::meta_text(ui, words));
    if let Some(reason) = &chip.reason {
        label.on_hover_text(reason);
        ui.add(
            egui::Label::new(
                RichText::new(reason)
                    .text_style(theme::meta())
                    .color(p.accent_2_text),
            )
            .truncate(),
        );
    }
    if let Some(e) = &view.error {
        ui.label(
            RichText::new(e)
                .text_style(theme::meta())
                .color(p.accent_2_text),
        );
    }
    if let Some(id) = chip.session {
        if theme::ghost(ui, "Open supervisor")
            .on_hover_text("Show the supervisor's session")
            .clicked()
        {
            cx.dispatch(AppAction::ShowSession(id));
        }
        if chip.resumable
            && theme::ghost(ui, "Resume supervisor")
                .on_hover_text("Resume the supervisor's conversation (a paid run)")
                .clicked()
        {
            cx.dispatch(AppAction::ReturnToSession(id));
        }
        if chip.state == SupervisorState::AsksTrust
            && theme::ghost(ui, "Trust its folder")
                .on_hover_text("Answer Claude's trust question for the workspace with yes")
                .clicked()
        {
            cx.dispatch(AppAction::TrustFolder(id));
        }
    }
    if !view.fresh_pending
        && theme::ghost(ui, "Fresh supervisor")
            .on_hover_text("Start a new supervisor from the seed, replacing this one")
            .clicked()
    {
        cx.state.confirm_supervisor_fresh = Some(project.name.clone());
    }
}

/// The confirmation before a new supervisor replaces the current one,
/// since the current one is killed.
fn confirm_supervisor_fresh(cx: &mut DrawCtx<'_>, ctx: &egui::Context) {
    let Some(project) = cx.state.confirm_supervisor_fresh.clone() else {
        return;
    };
    let mut done = false;
    super::dialogs::dialog(ctx, "Start a new supervisor", |ui| {
        ui.label(format!(
            "{project}'s supervisor session is killed and kept in its history, its hand-off \
             is rotated, and a new one starts from the seed. Starting it is a paid run."
        ));
        let (confirmed, cancelled) = super::dialogs::dialog_actions(ui, "Start new", true);
        if confirmed {
            cx.dispatch(AppAction::DispatchSupervisorFresh(project.clone()));
            done = true;
        }
        if cancelled {
            done = true;
        }
    });
    if done || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        cx.state.confirm_supervisor_fresh = None;
    }
}

/// The decisions and agents that wait on the user, as cards. A few are
/// shown in full; a pile of them folds behind its count, so the table
/// is not pushed off the page. The fold is chosen once, when the first
/// status arrives, and the user's clicks on it are remembered after.
fn waiting_section(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    wide: bool,
    pending: &[&DecisionView],
    agents: &[WaitingAgent],
    tickets: &[TicketView],
) {
    let waiting = pending.len() + agents.len();
    let heading = if waiting == 0 {
        "Waiting on you".to_owned()
    } else {
        format!("Waiting on you · {waiting}")
    };
    let fold = ui.make_persistent_id("dispatch-waiting");
    let mut st =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), fold, true);
    if cx.core.dispatch_state().seen && !cx.state.dispatch_waiting_fold_set {
        st.set_open(wide || waiting <= 3);
        cx.state.dispatch_waiting_fold_set = true;
    }
    // The heading toggles the fold too, not only the small arrow.
    let mut clicked = false;
    let mut header = st.show_header(ui, |ui| {
        clicked = ui
            .add(
                egui::Label::new(
                    RichText::new(heading)
                        .text_style(theme::card_title())
                        .color(if waiting > 0 {
                            theme::palette(ui).accent_2_text
                        } else {
                            theme::palette(ui).n600
                        }),
                )
                .sense(egui::Sense::click()),
            )
            .clicked();
    });
    if clicked {
        header.toggle();
    }
    header.body(|ui| {
        if waiting == 0 {
            ui.label(theme::meta_text(ui, "Nothing waits on you."));
        }
        for d in pending {
            let ticket = tickets.iter().find(|t| t.id == d.ticket);
            ui.push_id((&d.ticket, &d.id), |ui| {
                decision_card(cx, ui, d, ticket, true);
            });
        }
        for a in agents {
            let ticket = tickets.iter().find(|t| t.id == a.ticket);
            agent_card(cx, ui, a, ticket);
        }
    });
}

/// The filter row: words every row must contain somewhere, and which
/// states are listed. The project chips above narrow it too.
fn listing_controls(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    ui.horizontal(|ui| {
        let label = ui.label(theme::meta_text(ui, "Filter")).id;
        ui.add(
            egui::TextEdit::singleline(&mut cx.state.dispatch_listing.text)
                .hint_text("Number, title, stage or status")
                .desired_width((ui.available_width() - 64.0).max(90.0)),
        )
        .labelled_by(label);
        if !cx.state.dispatch_listing.text.is_empty() && theme::ghost_muted(ui, "Clear").clicked() {
            cx.state.dispatch_listing.text.clear();
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.spacing_mut().button_padding.x = 7.0;
        for only in TicketOnly::ALL {
            let on = cx.state.dispatch_listing.only == only;
            if theme::tab(ui, only.label(), on).clicked() {
                cx.state.dispatch_listing.only = only;
            }
        }
    });
}

/// The columns, in order; the actions column has no sort.
const COLUMNS: [TicketSort; 5] = [
    TicketSort::Source,
    TicketSort::Project,
    TicketSort::Stage,
    TicketSort::Standing,
    TicketSort::Updated,
];

/// A queue row has room for a real title even in a half-width window.
/// Keep its action at the trailing edge and allow the status to wrap.
fn ticket_table(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    let core = cx.core;
    let p = theme::palette(ui);
    let mut listing = cx.state.dispatch_listing.clone();
    listing.project.clone_from(&cx.state.dispatch_project);
    let rows = core.tickets_listed(&listing);
    let now = super::cards::now_ms();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.spacing_mut().button_padding = egui::vec2(5.0, 3.0);
        theme::kicker(ui, &format!("{} shown", rows.len()), p.n600);
        for sort in COLUMNS {
            let arrow = if listing.sort == sort {
                if listing.ascending { " ▲" } else { " ▼" }
            } else {
                ""
            };
            if theme::ghost_muted(ui, &format!("{}{arrow}", sort.label()))
                .on_hover_text("Sort by this field, click again to reverse")
                .clicked()
            {
                cx.state.dispatch_listing.sort_by(sort);
            }
        }
    });
    if rows.is_empty() {
        if core.dispatch_state().status.tickets.is_empty() {
            ui.label(if core.dispatch_state().connected {
                "No tickets yet."
            } else {
                "No ticket data. Start the runner to load the queue."
            });
        } else {
            ui.label(theme::meta_text(ui, "No tickets match."));
            if theme::ghost(ui, "Reset filters").clicked() {
                cx.state.dispatch_listing.text.clear();
                cx.state.dispatch_listing.only = TicketOnly::All;
                cx.state.dispatch_project = None;
            }
        }
    }
    for t in rows {
        let urgent = core.ticket_urgent(t);
        let color = if urgent { p.accent_2_text } else { p.n700 };
        ui.push_id(&t.id, |ui| {
            theme::surface(ui)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if parked(t)
                                && theme::secondary(ui, "Resume")
                                    .on_hover_text(RESUME_HINT)
                                    .clicked()
                            {
                                cx.dispatch(AppAction::DispatchResume(t.id.clone()));
                            }
                            if core.ticket_waits(t) && theme::ghost(ui, "Answer").clicked() {
                                open_ticket(cx, &t.id);
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let title = title_of(t);
                                    ui.spacing_mut().button_padding.x = 0.0;
                                    if ui
                                        .add(
                                            egui::Button::new(theme::strong_text(&title))
                                                .frame_when_inactive(false)
                                                .truncate(),
                                        )
                                        .on_hover_text(&title)
                                        .clicked()
                                    {
                                        open_ticket(cx, &t.id);
                                    }
                                },
                            );
                        });
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::meta_text(ui, &t.project).color(p.accent_text));
                        stage_meter(ui, t);
                        ui.label(theme::meta_text(ui, ticket_stage(t)));
                        let label = ui.label(theme::meta_text(
                            ui,
                            super::cards::ago_ms(t.updated_ms, now),
                        ));
                        if t.updated_ms > 0 {
                            label.on_hover_text(super::cards::at_local(t.updated_ms));
                        }
                    });
                    ui.label(theme::meta_text(ui, core.ticket_standing(t)).color(color));
                });
        });
    }
}

/// Stage position, not an estimate of elapsed work. The text beside it
/// names the stage even if the pipeline is too long to draw segment by segment.
fn stage_meter(ui: &mut Ui, t: &TicketView) {
    if t.stages.is_empty() || t.stages.len() > 16 {
        return;
    }
    let p = theme::palette(ui);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(58.0, 12.0), egui::Sense::hover());
    #[allow(clippy::cast_precision_loss)]
    let step = 60.0 / t.stages.len() as f32;
    let mut x = rect.left();
    for i in 0..t.stages.len() {
        let color = match i.cmp(&t.stage) {
            std::cmp::Ordering::Less => p.accent.gamma_multiply(0.55),
            std::cmp::Ordering::Equal => p.accent,
            std::cmp::Ordering::Greater => p.n300,
        };
        let mark = egui::Rect::from_min_size(
            egui::pos2(x, rect.center().y - 2.0),
            egui::vec2(step - 2.0, 4.0),
        );
        ui.painter().rect_filled(mark, 2.0, color);
        x += step;
    }
    response.on_hover_text(t.stages.join(" › "));
}

/// Pop out, or raise the window the page already has.
fn pop_out_button(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    if cx.state.surface == super::Surface::DispatchWindow {
        return;
    }
    ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
    if theme::ghost_muted(ui, "Pop out")
        .on_hover_text("Show Dispatch in a window of its own")
        .clicked()
    {
        let ctx = ui.ctx().clone();
        super::popout::raise_or_pop_out_dispatch(cx, &ctx);
    }
}

/// The main window's page while Dispatch has a window of its own.
pub fn elsewhere(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    let p = theme::palette(ui);
    theme::kicker(ui, "Dispatch", p.n600);
    ui.label(theme::meta_text(ui, "Dispatch is open in its own window."));
    if theme::secondary(ui, "Show its window").clicked() {
        let ctx = ui.ctx().clone();
        super::popout::raise_or_pop_out_dispatch(cx, &ctx);
    }
}

/// Go to a ticket: the window's own page inside the Dispatch window,
/// the main view otherwise.
pub(super) fn open_ticket(cx: &mut DrawCtx<'_>, id: &str) {
    if cx.state.surface == super::Surface::DispatchWindow {
        cx.state.dispatch_window_ticket = Some(id.to_owned());
    } else {
        cx.dispatch(AppAction::ShowTicket(id.to_owned()));
    }
}

/// The ticket's number and title, as links and headings name it.
pub(super) fn title_of(t: &TicketView) -> String {
    match ticket_source(t) {
        source if source.is_empty() => t.title.clone(),
        source => format!("{source} {}", t.title),
    }
}

/// Lines past a question's first paragraph that are drawn unfolded.
const FOLD_LINES: usize = 8;

/// A decision's question: its first paragraph always, the rest folded
/// behind a toggle when it runs past `FOLD_LINES` lines, so a long
/// `--stat` does not push the ticket page's tabs off a short window.
fn question(cx: &mut DrawCtx<'_>, ui: &mut Ui, d: &DecisionView) {
    let (head, rest) = d
        .question
        .split_once("\n\n")
        .unwrap_or((d.question.as_str(), ""));
    ui.add(egui::Label::new(RichText::new(head).font(theme::reading())).wrap());
    if rest.trim().is_empty() {
        return;
    }
    // Newlines, not wrapped rows, so the default does not depend on the
    // window's width.
    let n = rest.lines().count();
    let key = format!("{}/{}", d.ticket, d.id);
    let open = cx
        .state
        .dispatch_question_folds
        .get(&key)
        .copied()
        .unwrap_or(n <= FOLD_LINES);
    if open {
        ui.add(egui::Label::new(rest).wrap());
    }
    if n > FOLD_LINES {
        let toggle = if open {
            "Show less".to_owned()
        } else {
            format!("\u{2026} {n} more lines")
        };
        if theme::ghost(ui, &toggle).clicked() {
            cx.state.dispatch_question_folds.insert(key, !open);
        }
    }
}

/// Drops what the page kept for a decision once it is answered from a
/// card: its note draft and its question's fold.
pub(super) fn forget_decision(cx: &mut DrawCtx<'_>, d: &DecisionView) {
    cx.state
        .dispatch_note_drafts
        .remove(&(d.ticket.clone(), d.id.clone()));
    cx.state
        .dispatch_question_folds
        .remove(&format!("{}/{}", d.ticket, d.id));
}

/// A decision with its options as buttons, the recommended one filled.
/// `with_ticket` names the ticket above the question, for the overview.
pub(super) fn decision_card(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    d: &DecisionView,
    ticket: Option<&TicketView>,
    with_ticket: bool,
) {
    theme::surface(ui)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if with_ticket && let Some(t) = ticket {
                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::strong_text(&t.project));
                    ui.label(theme::meta_text(ui, "·"));
                    if theme::ghost(ui, &title_of(t)).clicked() {
                        open_ticket(cx, &t.id);
                    }
                    let stage = if d.stage == d.name {
                        d.stage.clone()
                    } else {
                        format!("{} · {}", d.stage, d.name)
                    };
                    ui.label(theme::meta_text(ui, stage));
                });
            } else {
                ui.label(theme::meta_text(ui, format!("{} · {}", d.stage, d.name)));
            }
            question(cx, ui, d);
            if d.state != "pending" {
                answered_line(ui, d);
                return;
            }
            if d.multiple {
                multiple_choice(cx, ui, d);
                return;
            }
            // On the ticket page, a plan review's objection is written in
            // the block pinned above the plan, so this card shows no box
            // and its other answers send no note the owner cannot see.
            let plan_block =
                !with_ticket && ticket.and_then(revisable).is_some_and(|r| r.id == d.id);
            let note = if plan_block {
                None
            } else {
                card_note(cx, ui, d)
            };
            ui.horizontal_wrapped(|ui| {
                for option in &d.options {
                    if plan_block && option == "revise" {
                        if theme::secondary(ui, "Revise…")
                            .on_hover_text("Write the objection above the plan")
                            .clicked()
                        {
                            cx.state
                                .dispatch_ticket_tabs
                                .insert(d.ticket.clone(), TicketTab::Plan);
                            cx.state.focus_feedback = Some(finalize_note_id(d));
                        }
                        continue;
                    }
                    let recommended = d.recommendation.as_deref() == Some(option);
                    // Dispatch refuses these without a note, so the card
                    // never sends one bare.
                    // And refuses a note no agent would read, so the card
                    // never sends one it would refuse.
                    let refusal = note
                        .as_ref()
                        .and_then(|_| route_of(d, option))
                        .and_then(|r| r.refusal.clone());
                    let enabled =
                        (note.is_some() || !d.needs_note.contains(option)) && refusal.is_none();
                    let clicked = ui
                        .add_enabled_ui(enabled, |ui| {
                            if recommended {
                                theme::primary(ui, option)
                            } else {
                                theme::secondary(ui, option)
                            }
                        })
                        .inner
                        .on_hover_text(if recommended {
                            "Dispatch suggests this"
                        } else {
                            "Answer with this"
                        })
                        .on_disabled_hover_text(
                            refusal.clone().unwrap_or_else(|| {
                                format!("Write the note first: {option} needs one")
                            }),
                        )
                        .clicked();
                    if clicked {
                        forget_decision(cx, d);
                        cx.dispatch(AppAction::DispatchDecide {
                            ticket: d.ticket.clone(),
                            decision: d.id.clone(),
                            answer: option.clone(),
                            note: note.clone(),
                        });
                    }
                }
            });
            if note.is_some() {
                note_routes(ui, d);
            }
        });
}

/// An answered card's line: the answer, who gave it, and where its
/// note went, said as `show` says it.
fn answered_line(ui: &mut Ui, d: &DecisionView) {
    let p = theme::palette(ui);
    let by = d
        .answered_by
        .as_ref()
        .map_or(String::new(), |by| format!(" by {by}"));
    let goes = d
        .note
        .as_deref()
        .filter(|n| !n.trim().is_empty())
        .and(d.note_routes.first())
        .and_then(NoteRouteView::clause)
        .map_or(String::new(), |c| format!("; {c}"));
    ui.label(
        RichText::new(format!(
            "{}: {}{by}{goes}",
            d.state,
            d.answer.clone().unwrap_or_default()
        ))
        .text_style(theme::meta())
        .color(p.n700),
    );
}

/// The route of a note given with `option`, when the runner sent one.
fn route_of<'a>(d: &'a DecisionView, option: &str) -> Option<&'a NoteRouteView> {
    d.note_routes.iter().find(|r| r.answer == option)
}

/// Under the note box, where the note would go with each option that
/// takes it: `A note with proceed goes to: plan, review-code`, or `no
/// agent reads a note on park`.
fn note_routes(ui: &mut Ui, d: &DecisionView) {
    let p = theme::palette(ui);
    for r in d.note_routes.iter().filter(|r| r.refusal.is_none()) {
        let line = if r.goes_to.is_empty() {
            format!("No agent reads a note on {}", r.answer)
        } else {
            format!("A note with {} goes to: {}", r.answer, r.goes_to.join(", "))
        };
        ui.label(RichText::new(line).text_style(theme::meta()).color(p.n700));
    }
}

/// The card's own note box; the trimmed note when it has text.
fn card_note(cx: &mut DrawCtx<'_>, ui: &mut Ui, d: &DecisionView) -> Option<String> {
    let draft = cx
        .state
        .dispatch_note_drafts
        .entry((d.ticket.clone(), d.id.clone()))
        .or_default();
    // An objection can run to paragraphs: two rows to start.
    let hint = if d.needs_note.is_empty() {
        "Note (optional)".to_owned()
    } else {
        format!("Note (needed for {})", d.needs_note.join(", "))
    };
    ui.visuals_mut().text_edit_bg_color = Some(theme::palette(ui).bg);
    ui.add(
        egui::TextEdit::multiline(draft)
            .id_salt(("decision-note", &d.ticket, &d.id))
            .hint_text(hint)
            .desired_rows(2)
            .desired_width(f32::INFINITY),
    )
    .on_hover_text("Sent with the answer; a rerun sends it to the agent");
    let text = draft.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// An agent at a prompt of its own: the ticket, the attempt, why, and
/// the session to open and answer it in.
fn agent_card(cx: &mut DrawCtx<'_>, ui: &mut Ui, a: &WaitingAgent, ticket: Option<&TicketView>) {
    let p = theme::palette(ui);
    theme::surface(ui)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if let Some(t) = ticket {
                    if theme::ghost(ui, &title_of(t)).clicked() {
                        open_ticket(cx, &t.id);
                    }
                    ui.label(theme::meta_text(ui, "·"));
                    ui.label(theme::meta_text(ui, &t.project));
                    ui.label(theme::meta_text(ui, "·"));
                }
                ui.label(theme::strong_text(format!(
                    "{} ({}) agent",
                    a.stage, a.context
                )));
            });
            ui.label(RichText::new(&a.reason).color(p.accent_2_text));
            // A permission prompt names itself as the reason; the
            // question it asked still stands under it.
            if let Some(ask) = cx.core.ask_beside_reason(a.session) {
                ui.label(RichText::new(ask).color(p.accent_2_text));
            }
            super::cards::ask_answer(cx, ui, a.session);
            ui.horizontal(|ui| {
                if cx.core.at_trust_prompt(a.session)
                    && theme::secondary(ui, "Trust this folder")
                        .on_hover_text("Answer yes in the pane")
                        .clicked()
                {
                    cx.dispatch(AppAction::TrustFolder(a.session));
                }
                if theme::ghost(ui, "Open session")
                    .on_hover_text("The pane, to answer it there")
                    .clicked()
                {
                    cx.dispatch(AppAction::ShowSession(a.session));
                }
                super::cards::dismiss_ask(cx, ui, a.session);
            });
        });
}

/// A decision that takes several options: a checkbox each, ticked from
/// the recommendation to start, and one Answer button that sends the
/// ticked ones joined by commas. Nothing is sent by a tick alone.
fn multiple_choice(cx: &mut DrawCtx<'_>, ui: &mut Ui, d: &DecisionView) {
    let key = format!("{}/{}", d.ticket, d.id);
    let suggested: Vec<String> = d
        .recommendation
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let chosen = cx
        .state
        .dispatch_choices
        .entry(key)
        .or_insert_with(|| suggested.clone());
    ui.horizontal_wrapped(|ui| {
        for option in &d.options {
            let mut on = chosen.contains(option);
            let hint = if suggested.contains(option) {
                "Dispatch suggests this one"
            } else {
                "Tick every one that applies, then Answer"
            };
            if ui.checkbox(&mut on, option).on_hover_text(hint).changed() {
                if on {
                    chosen.push(option.clone());
                } else {
                    chosen.retain(|c| c != option);
                }
            }
        }
    });
    let ordered: Vec<String> = d
        .options
        .iter()
        .filter(|o| chosen.contains(o))
        .cloned()
        .collect();
    let answer = ordered.join(",");
    ui.horizontal(|ui| {
        let label = if ordered.is_empty() {
            "Answer".to_owned()
        } else {
            format!("Answer: {}", ordered.join(", "))
        };
        if ui
            .add_enabled_ui(!ordered.is_empty(), |ui| theme::primary(ui, &label))
            .inner
            .on_hover_text("Send the ticked options as the answer")
            .clicked()
        {
            forget_decision(cx, d);
            cx.dispatch(AppAction::DispatchDecide {
                ticket: d.ticket.clone(),
                decision: d.id.clone(),
                answer,
                note: None,
            });
        }
        if ordered.is_empty() {
            ui.label(theme::meta_text(ui, "Tick at least one."));
        }
    });
}

/// The command line and the console's pane, or the button that makes
/// the console.
fn console(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    let console = cx.core.console();
    ui.horizontal(|ui| {
        ui.label(theme::mono_text(ui, "dispatch"));
        let width = ui.available_width() - 80.0;
        let response = ui.add_sized(
            [width.max(120.0), 24.0],
            egui::TextEdit::singleline(&mut cx.state.dispatch_console_draft)
                .hint_text("decisions · status · take <project> 104 · !any shell line")
                .font(egui::TextStyle::Monospace),
        );
        let submit = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if theme::primary(ui, "Run").clicked() || submit {
            let line = std::mem::take(&mut cx.state.dispatch_console_draft);
            cx.dispatch(AppAction::DispatchConsole(line));
            response.request_focus();
        }
    });
    match console.and_then(|id| cx.core.session(id).cloned()) {
        Some(record) => {
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), CONSOLE_HEIGHT),
                egui::Layout::top_down(egui::Align::Min),
                |ui| super::session::terminal_body(cx, ui, &record),
            );
        }
        None => {
            ui.horizontal(|ui| {
                ui.label(theme::meta_text(
                    ui,
                    "No console yet: a shell in Dispatch's data directory, under a Dispatch project.",
                ));
                if theme::secondary(ui, "Open console").clicked() {
                    cx.dispatch(AppAction::OpenDispatchConsole);
                }
            });
        }
    }
}

/// Where the runner stands, and the toggle: Stop while the runner is
/// stoppable (its pane runs, or a Start is queued behind a Stop), Start
/// otherwise. Start is what relaunches it on every app
/// start, so its hover says so.
fn runner_row(cx: &mut DrawCtx<'_>, ui: &mut Ui, tickets: usize) {
    let p = theme::palette(ui);
    let standing = cx.core.runner_standing();
    let noun = if tickets == 1 { "ticket" } else { "tickets" };
    let text = match standing {
        RunnerStanding::Up { pid } => {
            let pid = pid.map(|pid| format!(" · pid {pid}")).unwrap_or_default();
            format!("runner up{pid} · {tickets} {noun}")
        }
        RunnerStanding::Starting => "runner starting…".to_owned(),
        RunnerStanding::StartQueued => "starting after the old runner stops…".to_owned(),
        RunnerStanding::Stopping => "runner stopping…".to_owned(),
        RunnerStanding::Outside => format!("runner up outside the app · {tickets} {noun}"),
        RunnerStanding::Gone => "runner gone; showing its last status".to_owned(),
        RunnerStanding::Stopped => "runner stopped".to_owned(),
    };
    let stale = cx.core.runner_stale();
    let text = if stale.is_some() {
        format!("{text} · older build")
    } else {
        text
    };
    let label = ui.label(
        RichText::new(text)
            .text_style(theme::meta())
            .color(if standing.up() {
                p.n700
            } else {
                p.accent_2_text
            }),
    );
    if let Some(why) = stale {
        label.on_hover_text(format!("The runner runs {}", why.text()));
        let refusal = cx.core.runner_restart_refusal();
        let hint = refusal.unwrap_or(
            "Restart the runner on the `dispatch` on disk now; an open agent attempt is \
             restarted with it",
        );
        if ui
            .add_enabled_ui(refusal.is_none(), |ui| theme::ghost(ui, "Restart"))
            .inner
            .on_hover_text(hint)
            .clicked()
        {
            cx.dispatch(AppAction::DispatchRunnerRestart);
        }
    }
    if standing.stoppable() {
        if theme::ghost_muted(ui, "Stop")
            .on_hover_text(
                "Kill the runner; it stays stopped across app starts until Start. \
                 After a rebundle, Stop then Start to run the new build",
            )
            .clicked()
        {
            cx.dispatch(AppAction::DispatchRunnerStop);
        }
    } else {
        let refusal = cx.core.runner_refusal();
        let hint = refusal.map_or_else(
            || {
                format!(
                    "Run `dispatch run` in {}. Started, it comes back when the app starts, \
                     and active tickets' agents start with it",
                    cx.core.dispatch_state().data_dir.display()
                )
            },
            str::to_owned,
        );
        if ui
            .add_enabled_ui(refusal.is_none(), |ui| theme::ghost(ui, "▶ Start"))
            .inner
            .on_hover_text(hint)
            .clicked()
        {
            cx.dispatch(AppAction::DispatchRunnerStart);
        }
        let record = cx.core.runner().and_then(|id| cx.core.session(id));
        if let Some(record) = record.filter(|r| r.last_run().is_some()) {
            let last = super::runs::kicker(record, false, std::time::SystemTime::now());
            ui.label(theme::meta_text(ui, format!("last run: {last}")));
        }
    }
}

/// The runner's pane while it runs; stopped, the tail of its last run's
/// log, so an exit says why.
fn runner(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &crate::core::SessionRecord) {
    if cx.core.is_running(record.id) {
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), RUNNER_HEIGHT),
            egui::Layout::top_down(egui::Align::Min),
            |ui| super::session::live_pane(cx, ui, record),
        );
    } else if record.last_run().is_some() {
        super::runs::last_output(cx, ui, record, RUNNER_HEIGHT);
    }
}

/// What a Resume click spends, on both Resume buttons: it is
/// `dispatch resume`, which reruns what the park cancelled mid-run.
pub(super) const RESUME_HINT: &str = "Back to active; what the park cancelled mid-run runs again (a paid run), and the rest is asked";

/// Whether `view` is one of Dispatch's, for the rail.
#[must_use]
pub fn is_dispatch_view(view: &View) -> bool {
    matches!(view, View::Dispatch | View::Ticket(_))
}
