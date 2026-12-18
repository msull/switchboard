//! The project rail: the left column that names the app, lists every
//! project with its most urgent state as a dot, and pins Go to and
//! Settings at the bottom. Beside a session it lists that project's
//! entries instead, so the neighbours are one click away. The working
//! sets and that list scroll between the fixed head and the pinned
//! bottom, and follow a change of selection once. Below about 120 px it
//! draws only dots and initials.

use egui::{Align2, FontId, Response, RichText, Sense, TextStyle, Ui, Vec2, WidgetInfo};

use super::dialogs::AddProjectDraft;
use super::{DrawCtx, theme};
use crate::core::{
    AppAction, AppCore, CardState, ProjectId, RecordId, SetRule, SideTab, SpaceId, View,
};

/// The rail's width when it opens; the user may drag it.
pub const DEFAULT_WIDTH: f32 = 200.0;
/// Below this the rail draws dots and initials only.
const COMPACT_BELOW: f32 = 120.0;
/// Inner padding, the same on every side, so rows line up with the
/// head.
const PAD: i8 = 16;

fn waiting_in(core: &AppCore, project: ProjectId) -> usize {
    core.workspace(project).map_or(0, |w| {
        w.sessions
            .iter()
            .filter(|s| core.counts_as_waiting(s.id))
            .count()
    })
}

pub fn show(cx: &mut DrawCtx<'_>, ui: &mut Ui, view: &View) {
    let compact = ui.available_width() < COMPACT_BELOW;
    // A plain `bool`, so the calls below can still borrow `cx` mutably.
    let follow = cx.state.rail_followed.as_ref() != Some(view);
    // Each list keeps its own offset, so the project list's survives a
    // visit to a session.
    let salt = match view {
        View::Session(id) => cx
            .core
            .session(*id)
            .map_or(egui::Id::unique(("rail", "session")), |s| {
                egui::Id::unique(("rail", s.project))
            }),
        _ => egui::Id::unique(("rail", "projects")),
    };
    ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: PAD,
            right: PAD,
            top: 20,
            bottom: 16,
        })
        .show(ui, |ui| {
            ui.set_min_height(ui.available_height());
            // The bottom items are laid out first from the bottom up so
            // they stay pinned; the rest fills from the top.
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                bottom(cx, ui, view, compact);
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    head(cx, ui, view, compact);
                    // Leave room to follow the selected project on short windows.
                    let pin_schedules = ui.available_height() >= 200.0;
                    if pin_schedules {
                        schedules_row(cx, ui, compact);
                    }
                    // The scroll area bounds the list to the space left
                    // above the bottom items, so a long one cannot paint
                    // over them. Its rows inherit the bottom's 4 px
                    // spacing, as the head's do.
                    egui::ScrollArea::vertical()
                        .id_salt(salt)
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            middle(cx, ui, view, compact, follow);
                            if !pin_schedules {
                                schedules_row(cx, ui, compact);
                            }
                            // Keeps the last row off Go to at the end.
                            ui.add_space(12.0);
                        });
                });
            });
        });
    cx.state.rail_followed = Some(view.clone());
}

/// The Dispatch page's row: its pending decisions as the count, muted
/// while no runner answers.
fn dispatch_row(cx: &mut DrawCtx<'_>, ui: &mut Ui, view: &View, compact: bool) {
    // Decisions, and agents of tickets at a prompt of their own.
    let decisions = cx.core.pending_decisions().len() + cx.core.waiting_agents().len();
    let dispatch = row(
        ui,
        &RowSpec {
            text: "Dispatch",
            dot: None,
            selected: super::dispatch::is_dispatch_view(view),
            muted: !cx.core.dispatch_state().connected,
            count: decisions,
            compact,
            initial: "D",
        },
    );
    if dispatch
        .on_hover_text("Tickets, what waits on you, and the dispatch console")
        .clicked()
    {
        if cx.core.settings().dispatch_window.is_some() {
            let ctx = ui.ctx().clone();
            super::popout::raise_or_pop_out_dispatch(cx, &ctx);
        } else {
            cx.dispatch(AppAction::ShowDispatch);
        }
    }
}

/// The fixed head: the space menu, All sessions and Dispatch.
fn head(cx: &mut DrawCtx<'_>, ui: &mut Ui, view: &View, compact: bool) {
    ui.horizontal(|ui| {
        if !compact {
            // Two patch leads echo the application icon.
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::hover());
            let p = theme::palette(ui);
            let painter = ui.painter();
            for (start, end, color) in [(6.0, 17.0, p.accent), (18.0, 7.0, p.accent_2)] {
                let a = rect.min + egui::vec2(4.0, start);
                let b = rect.min + egui::vec2(20.0, end);
                painter.line_segment([a, b], egui::Stroke::new(2.2, color));
                for point in [a, b] {
                    painter.circle_filled(point, 3.5, color);
                    painter.circle_filled(point, 1.5, p.surface);
                }
            }
        }
        space_menu(cx, ui, compact);
    });
    ui.add_space(14.0);

    let waiting = cx.core.waiting_count_in(cx.core.active_space());
    let all = row(
        ui,
        &RowSpec {
            text: "All sessions",
            dot: None,
            selected: *view == View::Switchboard,
            muted: false,
            count: waiting,
            compact,
            initial: "A",
        },
    );
    if all.clicked() {
        cx.dispatch(AppAction::ShowSwitchboard);
    }
    dispatch_row(cx, ui, view, compact);
}

fn schedules_row(cx: &mut DrawCtx<'_>, ui: &mut Ui, compact: bool) {
    if row(
        ui,
        &RowSpec {
            text: "Schedules",
            dot: None,
            selected: cx.state.schedules.is_some(),
            muted: false,
            count: 0,
            compact,
            initial: "S",
        },
    )
    .on_hover_text("Scheduled messages for standing agents")
    .clicked()
    {
        cx.state.open_schedules();
    }
}

/// The scrolling middle: the working sets, then the view's list. With
/// `follow` the selected row scrolls into sight.
fn middle(cx: &mut DrawCtx<'_>, ui: &mut Ui, view: &View, compact: bool, follow: bool) {
    working_set_rows(cx, ui, view, compact, follow);

    match view {
        View::Session(id) => session_neighbours(cx, ui, *id, compact, follow),
        View::Switchboard
        | View::Board(_)
        | View::Document(..)
        | View::WorkingSet(_)
        | View::Workflow(_)
        | View::Dispatch
        | View::Ticket(_) => {
            let active = match view {
                View::Board(pid) | View::Document(pid, _) => Some(*pid),
                View::Workflow(id) => cx.core.workflow(*id).map(|r| r.project),
                View::Switchboard
                | View::Session(_)
                | View::WorkingSet(_)
                | View::Dispatch
                | View::Ticket(_) => None,
            };
            project_rows(cx, ui, active, compact, follow);
        }
    }
}

/// The project rows under "Projects", `active` marked, and the add
/// button; in the global space each workspace's under its name.
fn project_rows(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    active: Option<ProjectId>,
    compact: bool,
    follow: bool,
) {
    let p = theme::palette(ui);
    ui.add_space(12.0);
    let global = cx.core.active_space().is_global();
    if !compact && !global {
        theme::kicker(ui, "Projects", p.n600);
        ui.add_space(4.0);
    }
    let groups: Vec<_> = cx
        .core
        .projects_in_rail_groups()
        .into_iter()
        .map(|(space, projects)| {
            let label = space
                .map_or("Other workspaces", |s| s.name.as_str())
                .to_owned();
            let rows: Vec<_> = projects.iter().map(|p| (p.id, p.name.clone())).collect();
            (label, rows)
        })
        .collect();
    let mut n = 0;
    for (g, (label, rows)) in groups.iter().enumerate() {
        // In global, each space's projects sit under its name.
        if global && !compact {
            if g > 0 {
                ui.add_space(8.0);
            }
            theme::kicker(ui, label, p.n600);
            ui.add_space(4.0);
        }
        for (pid, name) in rows {
            let state = cx.core.project_state(*pid);
            let running = state.as_ref().is_some_and(|s| {
                !matches!(
                    s,
                    CardState::NotRunning | CardState::NotResumable | CardState::Exited(_)
                )
            });
            let response = row(
                ui,
                &RowSpec {
                    text: name,
                    dot: Some(state.unwrap_or(CardState::NotRunning)),
                    selected: active == Some(*pid),
                    muted: !running,
                    count: waiting_in(cx.core, *pid),
                    compact,
                    initial: &initial(name),
                },
            );
            if follow && active == Some(*pid) {
                response.scroll_to_me(None);
            }
            let hint = if n < 9 {
                format!("{name} (Cmd+{})", n + 1)
            } else {
                name.clone()
            };
            if response.on_hover_text(hint).clicked() {
                cx.dispatch(AppAction::ShowBoard(*pid));
            }
            n += 1;
        }
    }
    let launch = if compact { "+A" } else { "+ Standing agent" };
    if theme::ghost(ui, launch)
        .on_hover_text("Create a standing agent")
        .clicked()
    {
        cx.state.new_standing = Some(super::dialogs::StandingDraft::new());
    }
    let add = if compact { "+" } else { "+ Add project" };
    if ui
        .add(
            egui::Button::new(
                RichText::new(add)
                    .text_style(theme::meta())
                    .color(p.accent_text),
            )
            .frame_when_inactive(false),
        )
        .on_hover_text("Add project")
        .clicked()
    {
        // In global the dialog asks which workspace it goes in.
        cx.state.add_project = Some(AddProjectDraft {
            space: global.then(|| cx.core.add_project_space()),
            ..AddProjectDraft::default()
        });
    }
}

/// The rail's head: the active space's name, opening the one menu that
/// names the other spaces (each with its waiting count), with New,
/// Rename, and Delete under them. Outside the global space nothing else
/// on screen names another space, so a shared screen gives away only
/// the space being worked in; the global space lifts that boundary on
/// purpose, naming each space over its projects. The menu starts with
/// the global space when [`AppCore::global_space_offered`] says so; it
/// can be neither renamed nor deleted.
fn space_menu(cx: &mut DrawCtx<'_>, ui: &mut Ui, compact: bool) {
    let p = theme::palette(ui);
    let active = cx.core.active_space();
    let global = active.is_global();
    let name = if global {
        SpaceId::GLOBAL_NAME.to_owned()
    } else {
        cx.core
            .space(active)
            .map_or_else(|| "Switchboard".to_owned(), |s| s.name.clone())
    };
    let brand = match (compact, global) {
        (true, true) => "◇".to_owned(),
        (true, false) => initial(&name),
        (false, _) => format!("{name} ▾"),
    };
    let spaces: Vec<(SpaceId, String, usize)> = cx
        .core
        .spaces()
        .iter()
        .map(|s| (s.id, s.name.clone(), cx.core.waiting_count_in(s.id)))
        .collect();
    let empty = cx.core.space_empty(active);
    let one = spaces.len() == 1;
    let offer_global = cx.core.global_space_offered();
    egui::containers::menu::MenuButton::new(
        RichText::new(brand)
            .text_style(theme::brand())
            .color(p.text),
    )
    .config(
        egui::containers::menu::MenuConfig::new()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClick),
    )
    .ui(ui, |ui| {
        ui.set_min_width(200.0);
        ui.label(theme::meta_text(ui, "Workspaces").color(p.n600));
        if offer_global {
            let waiting = cx.core.waiting_count_in(SpaceId::GLOBAL);
            let label = format!("◇ {}", SpaceId::GLOBAL_NAME);
            if space_row(ui, &label, global, waiting)
                .on_hover_text("Every workspace's projects at once")
                .clicked()
                && !global
            {
                cx.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL));
            }
            ui.separator();
        }
        for (id, name, waiting) in &spaces {
            if space_row(ui, name, *id == active, *waiting).clicked() && *id != active {
                cx.dispatch(AppAction::ShowSpace(*id));
            }
        }
        ui.separator();
        if ui.button("New workspace…").clicked() {
            cx.state.space_editor = Some((None, String::new()));
        }
        if global {
            return;
        }
        if ui.button("Rename…").clicked() {
            cx.state.space_editor = Some((Some(active), name.clone()));
        }
        if ui
            .add_enabled(empty && !one, egui::Button::new("Delete"))
            .on_disabled_hover_text(if one {
                "The last workspace stays"
            } else {
                "Move or delete its projects and working sets first"
            })
            .clicked()
        {
            cx.dispatch(AppAction::DeleteSpace(active));
        }
    })
    .0
    .on_hover_text("The workspace being worked in; click for the others");
}

/// One line of the space selector: a check before the active space,
/// and its waiting count at the right.
fn space_row(ui: &mut Ui, name: &str, active: bool, waiting: usize) -> Response {
    let p = theme::palette(ui);
    let label = if active {
        format!("✓ {name}")
    } else {
        format!("   {name}")
    };
    let mut button = egui::Button::new(label);
    if waiting > 0 {
        button = button.right_text(
            RichText::new(waiting.to_string())
                .small()
                .color(p.accent_2_text),
        );
    }
    ui.add(button)
}

/// The "Working sets" section: one row per set, the empty ones greyed,
/// and a way to make another.
fn working_set_rows(cx: &mut DrawCtx<'_>, ui: &mut Ui, view: &View, compact: bool, follow: bool) {
    let p = theme::palette(ui);
    ui.add_space(12.0);
    if !compact {
        theme::kicker(ui, "Working sets", p.n600);
        ui.add_space(4.0);
    }
    let sets: Vec<(crate::core::SetId, String, usize, Option<SetRule>)> = cx
        .core
        .working_sets_in_rail_order()
        .into_iter()
        .map(|s| (s.id, s.name.clone(), cx.core.set_card_count(s), s.rule))
        .collect();
    for (id, name, count, rule) in &sets {
        let tag = rule.map(|rule| match rule {
            SetRule::Recent { .. } => "recent",
        });
        let response = row_with_tag(
            ui,
            &RowSpec {
                text: name,
                dot: None,
                selected: *view == View::WorkingSet(*id),
                muted: *count == 0,
                count: 0,
                compact,
                initial: &initial(name),
            },
            tag,
        );
        if follow && *view == View::WorkingSet(*id) {
            response.scroll_to_me(None);
        }
        if response.on_hover_text(name).clicked() {
            cx.dispatch(AppAction::ShowWorkingSet(*id));
        }
    }
    let add = if compact { "+" } else { "+ New working set" };
    if ui
        .add(
            egui::Button::new(
                RichText::new(add)
                    .text_style(theme::meta())
                    .color(p.accent_text),
            )
            .frame_when_inactive(false),
        )
        .on_hover_text("A new, empty working set")
        .clicked()
    {
        cx.dispatch(AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: None,
            columns: cx.state.working_set_columns,
        });
    }
    let recent = if compact { "+R" } else { "+ Recent sessions" };
    let SetRule::Recent { hours, .. } = SetRule::DEFAULT;
    if ui
        .add(
            egui::Button::new(
                RichText::new(recent)
                    .text_style(theme::meta())
                    .color(p.accent_text),
            )
            .frame_when_inactive(false),
        )
        .on_hover_text(format!(
            "A working set of every session active in the last {hours} hours"
        ))
        .clicked()
    {
        cx.dispatch(AppAction::NewRuleSet {
            name: None,
            rule: SetRule::DEFAULT,
        });
    }
}

/// Beside a session: its project's name as a kicker, a way back to the
/// board, and every entry of the project with the current one selected.
fn session_neighbours(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    id: RecordId,
    compact: bool,
    follow: bool,
) {
    let p = theme::palette(ui);
    let Some((pid, project_name)) = cx.core.session(id).and_then(|s| {
        cx.core
            .workspace(s.project)
            .map(|w| (s.project, w.project.name.clone()))
    }) else {
        return;
    };
    ui.add_space(12.0);
    if !compact {
        theme::kicker(ui, &project_name, p.n600);
        ui.add_space(4.0);
    }
    let back = row(
        ui,
        &RowSpec {
            text: "← Board",
            dot: None,
            selected: false,
            muted: false,
            count: 0,
            compact,
            initial: "←",
        },
    );
    if back.on_hover_text("This project's board").clicked() {
        cx.dispatch(AppAction::ShowBoard(pid));
    }
    // Agents and shells first, then the project's commands and services
    // under their own label, the way the board keeps them apart.
    let sessions: Vec<(RecordId, String)> = cx
        .core
        .board_sessions(pid)
        .into_iter()
        .map(|s| (s.id, s.name.clone()))
        .collect();
    let entries: Vec<(RecordId, String)> = cx
        .core
        .run_entries(pid)
        .into_iter()
        .map(|s| (s.id, s.name.clone()))
        .collect();
    for (sid, name) in sessions {
        entry_row(cx, ui, sid, &name, id, compact, follow);
    }
    if !entries.is_empty() {
        ui.add_space(12.0);
        if !compact {
            theme::kicker(ui, "Commands and services", p.n600);
            ui.add_space(4.0);
        }
        for (sid, name) in entries {
            entry_row(cx, ui, sid, &name, id, compact, follow);
        }
    }
}

/// One of the project's entries as a rail row; `current` is selected.
fn entry_row(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    sid: RecordId,
    name: &str,
    current: RecordId,
    compact: bool,
    follow: bool,
) {
    let state = cx.core.card_state(sid);
    let running = cx.core.is_running(sid);
    let response = row(
        ui,
        &RowSpec {
            text: name,
            dot: Some(state),
            selected: sid == current,
            muted: !running,
            count: 0,
            compact,
            initial: &initial(name),
        },
    );
    if follow && sid == current {
        response.scroll_to_me(None);
    }
    if response.on_hover_text(name).clicked() && sid != current {
        cx.dispatch(AppAction::ShowSession(sid));
    }
}

fn bottom(cx: &mut DrawCtx<'_>, ui: &mut Ui, view: &View, compact: bool) {
    let p = theme::palette(ui);
    ui.spacing_mut().item_spacing.y = 4.0;
    let settings = cx.core.settings().clone();
    // Bottom-up layout: the first item drawn is the lowest.
    super::prompt_box::rail_indicator(cx, ui, compact);
    if cx.core.read_only() {
        ui.label(
            RichText::new("read-only")
                .text_style(theme::meta())
                .color(p.accent_2_text),
        )
        .on_hover_text("Another Switchboard holds the store lock; changes are not saved");
    }
    super::switcher::settings_button(cx, ui, compact);
    if let Some((label, hover, action)) = super::updates::rail_item(cx.core)
        && bottom_item(ui, label, "↑", compact)
            .on_hover_text(hover)
            .clicked()
    {
        cx.dispatch(action);
    }
    if bottom_item(ui, "Go to", "⌘K", compact)
        .on_hover_text("Find a project or session (Cmd+K)")
        .clicked()
    {
        cx.state.palette = Some(super::palette::PaletteDraft::default());
    }
    if matches!(view, View::Session(_)) {
        if bottom_item(ui, "Terminal", "⌘T", compact)
            .on_hover_text("Show the raw pane under the message box (Cmd+T)")
            .clicked()
        {
            cx.state.terminal_open = !cx.state.terminal_open;
        }
        if bottom_item(ui, "Files", "⌘B", compact)
            .on_hover_text("Show the project's files beside the session (Cmd+B)")
            .clicked()
        {
            cx.dispatch(AppAction::SetFilesOpen(!settings.files_open));
        }
        let notes_showing = settings.files_open && settings.side_tab == SideTab::Notes;
        if bottom_item(ui, "Notes", "⌘N", compact)
            .on_hover_text("Show the session's notes beside it (Cmd+N)")
            .clicked()
        {
            if notes_showing {
                cx.dispatch(AppAction::SetFilesOpen(false));
            } else {
                cx.dispatch(AppAction::SetSideTab(SideTab::Notes));
                cx.dispatch(AppAction::SetFilesOpen(true));
            }
        }
    }
}

/// A pinned bottom row: label in neutral-700 with its shortcut in mono
/// neutral-500 after it.
fn bottom_item(ui: &mut Ui, label: &str, shortcut: &str, compact: bool) -> Response {
    let p = theme::palette(ui);
    let text = if compact {
        RichText::new(shortcut)
            .text_style(TextStyle::Monospace)
            .color(p.n500)
    } else {
        RichText::new(label).text_style(theme::meta()).color(p.n700)
    };
    let mut button = egui::Button::new(text).frame_when_inactive(false);
    if !compact {
        button = button.right_text(
            RichText::new(shortcut)
                .text_style(TextStyle::Monospace)
                .color(p.n500),
        );
    }
    ui.add(button)
}

/// First letter of a name, uppercased: the compact rail's label.
fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}

struct RowSpec<'a> {
    text: &'a str,
    /// The state dot before the text, or nothing for plain rows.
    dot: Option<CardState>,
    selected: bool,
    /// Nothing runs here: the name in neutral-700.
    muted: bool,
    /// Sessions waiting on you: a coral count at the right.
    count: usize,
    compact: bool,
    /// What stands for the text when compact.
    initial: &'a str,
}

/// One row of the rail: a full-width click target that paints its own
/// dot, text, and count, so the selected row can carry the paper fill
/// and semibold the design asks for. It reports itself as a button so
/// tests and screen readers find it by its text.
fn row(ui: &mut Ui, spec: &RowSpec<'_>) -> Response {
    row_with_tag(ui, spec, None)
}

fn row_with_tag(ui: &mut Ui, spec: &RowSpec<'_>, tag: Option<&str>) -> Response {
    let p = theme::palette(ui);
    let width = ui.available_width();
    let height = if spec.compact { 44.0 } else { 28.0 };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let text = spec.text.to_owned();
    let count = spec.count;
    // The count is painted, so it is also the node's value: a screen
    // reader says it, and a test can read what the row shows.
    response.widget_info(|| {
        let mut info = WidgetInfo::labeled(egui::Role::Button, true, &text);
        info.current_text_value = (count > 0).then(|| count.to_string());
        info
    });
    let painter = ui.painter();
    if spec.selected {
        painter.rect_filled(rect, 6.0, p.accent_fill);
        painter.rect_filled(
            egui::Rect::from_center_size(
                rect.left_center() + egui::vec2(1.0, 0.0),
                egui::vec2(2.0, 15.0),
            ),
            1.0,
            p.accent,
        );
    } else if response.hovered() {
        painter.rect_filled(rect, 6.0, p.text_alpha(0.07));
    }
    let color = if spec.selected {
        p.accent_text
    } else if spec.muted {
        p.n700
    } else {
        p.text
    };
    let font = if spec.selected {
        FontId::new(14.0, theme::bold())
    } else {
        FontId::new(14.0, egui::FontFamily::Proportional)
    };
    if spec.compact {
        let mut y = rect.center().y;
        if let Some(state) = &spec.dot {
            dot(
                painter,
                egui::pos2(rect.center().x, rect.top() + 12.0),
                7.0,
                state,
                p,
            );
            y = rect.top() + 30.0;
        }
        painter.text(
            egui::pos2(rect.center().x, y),
            Align2::CENTER_CENTER,
            spec.initial,
            font,
            color,
        );
        if spec.count > 0 {
            painter.circle_filled(
                egui::pos2(rect.right() - 6.0, rect.top() + 6.0),
                3.0,
                p.accent_2,
            );
        }
        return response;
    }
    let mut x = rect.left() + 8.0;
    if let Some(state) = &spec.dot {
        dot(painter, egui::pos2(x + 3.5, rect.center().y), 7.0, state, p);
        x += 16.0;
    }
    let right = row_badges(painter, rect, tag, spec.count, p);
    let mut job = egui::text::LayoutJob::simple_singleline(spec.text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width((right - x).max(1.0));
    let name = painter.layout_job(job);
    painter.galley(
        egui::pos2(x, rect.center().y - name.size().y / 2.0),
        name,
        color,
    );
    response
}

/// Paint the suffixes and return the space left for the row label.
fn row_badges(
    painter: &egui::Painter,
    rect: egui::Rect,
    tag: Option<&str>,
    count: usize,
    p: &theme::Palette,
) -> f32 {
    let mut right = rect.right() - 8.0;
    if let Some(tag) = tag {
        let bounds = painter.text(
            rect.right_center() - egui::vec2(8.0, 0.0),
            Align2::RIGHT_CENTER,
            tag,
            FontId::proportional(11.0),
            p.n600,
        );
        right = bounds.left() - 6.0;
    }
    if count > 0 {
        let count =
            painter.layout_no_wrap(count.to_string(), FontId::monospace(12.0), p.accent_2_text);
        let width = count.size().x + 12.0;
        let badge = egui::Rect::from_center_size(
            egui::pos2(right - width / 2.0, rect.center().y),
            egui::vec2(width, 18.0),
        );
        painter.rect_filled(badge, 9.0, p.accent_2.gamma_multiply(0.14));
        painter.galley(badge.center() - count.size() * 0.5, count, p.accent_2_text);
        right = badge.left() - 4.0;
    }
    right
}

fn dot(
    painter: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    state: &CardState,
    p: &theme::Palette,
) {
    match p.dot_fill(state) {
        Some(fill) => painter.circle_filled(center, size / 2.0, fill),
        None => painter.circle_stroke(center, size / 2.0 - 0.5, egui::Stroke::new(1.0, p.n500)),
    };
}
