//! The two side panes either side of a card, with a bar to drag between
//! each and the card: a working set's carousel and a session's own view
//! draw them alike. What the panes hold and where the bars sit is the
//! holder's record in the views; the widths come from
//! `core::carousel::widths`, so what is drawn and what a dragged bar
//! saves agree.

use std::path::Path;

use egui::accesskit::Role;
use egui::{Rect, Sense, Ui, UiBuilder, pos2, vec2};

use super::cards::file_name;
use super::working_set::FilePane;
use super::{CarouselKey, DrawCtx, chord_label, theme};
use crate::core::carousel::{self, BAR, Widths};
use crate::core::{
    ActiveDocument, AppAction, AppCore, Pane, PaneContent, PaneHolder, PaneSlot, PinTarget,
    SessionKind, SessionRecord,
};

/// The set a region's ids are salted with. A session view's regions
/// take no session id: the session view keys what it keeps per session
/// itself, and an id per session would give every one of its scroll
/// areas a second state.
fn set_of(holder: PaneHolder) -> Option<crate::core::SetId> {
    match holder {
        PaneHolder::Set(set) => Some(set),
        PaneHolder::Session(_) => None,
    }
}

/// The action that opens or closes `holder`'s pane `slot`.
#[must_use]
pub(super) fn toggle_action(holder: PaneHolder, slot: PaneSlot) -> AppAction {
    match holder {
        PaneHolder::Set(set) => AppAction::TogglePane { set, slot },
        PaneHolder::Session(record) => AppAction::ToggleSessionPane { record, slot },
    }
}

/// The action that puts `content` in pane `slot` beside `card`.
fn content_action(
    holder: PaneHolder,
    card: &PinTarget,
    slot: PaneSlot,
    content: Option<PaneContent>,
) -> AppAction {
    match holder {
        PaneHolder::Set(set) => AppAction::SetPaneContent {
            set,
            card: card.clone(),
            slot,
            content,
        },
        PaneHolder::Session(record) => AppAction::SetSessionPaneContent {
            record,
            slot,
            content,
        },
    }
}

/// Bring a standing agent's board alongside its session. Respect even
/// closed panes' saved contents. If both are occupied, the user chooses
/// which one to replace, just like Change in the pane header.
pub(super) fn items_button(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let Some(holder) = cx.state.pane_holder else {
        return;
    };
    let Some(name) = cx.core.standing_agent_name(record.id) else {
        return;
    };
    let card = PinTarget::Session(record.id);
    let panes = cx.core.holder_panes(holder, &card);
    let slots = [PaneSlot::Right, PaneSlot::Left];
    let existing = slots
        .into_iter()
        .filter_map(|slot| {
            let pane = panes?.slot(slot);
            match &pane.content {
                Some(PaneContent::Items(agent)) if agent.eq_ignore_ascii_case(&name) => {
                    Some((slot, pane.open))
                }
                _ => None,
            }
        })
        .max_by_key(|(_, open)| *open);
    let free = slots
        .into_iter()
        .find(|&slot| panes.is_none_or(|p| p.slot(slot).content.is_none()));
    let count = cx
        .core
        .standing_items(&name)
        .map_or(0, |s| s.items.iter().filter(|i| i.needs_owner()).count());
    let label = if count == 0 {
        "Items".to_owned()
    } else {
        format!("Items · {count}")
    };
    let p = theme::palette(ui);
    let open = existing.is_some_and(|(_, open)| open);
    let ink = if count > 0 {
        p.accent_2_text
    } else {
        p.accent_text
    };
    let mut button = egui::Button::selectable(open, egui::RichText::new(label).color(ink))
        .stroke(egui::Stroke::new(1.0, ink.gamma_multiply(0.42)));
    if open {
        // The default selection fill is too close to the coral count.
        button = button.fill(p.accent_fill);
    }
    let button = ui.add(button).on_hover_text(if open {
        "Hide the items board"
    } else {
        "Show decisions and to-dos for this agent"
    });
    let show = |slot| content_action(holder, &card, slot, Some(PaneContent::Items(name.clone())));
    if let Some((slot, _)) = existing {
        if button.clicked() {
            cx.dispatch(toggle_action(holder, slot));
        }
    } else if let Some(slot) = free {
        if button.clicked() {
            cx.dispatch(show(slot));
        }
    } else {
        egui::Popup::menu(&button).show(|ui| {
            for (slot, label) in [
                (PaneSlot::Left, "Replace left pane"),
                (PaneSlot::Right, "Replace right pane"),
            ] {
                if ui.button(label).clicked() {
                    cx.dispatch(show(slot));
                    ui.close();
                }
            }
        });
    }
}

/// The panes of one holder as measured this frame, before anything is
/// drawn: what is shown between them, each pane, and the widths.
pub(super) struct Measured {
    holder: PaneHolder,
    /// The card between the panes.
    pub shown: PinTarget,
    left: Pane,
    right: Pane,
    total: f32,
    left_id: egui::Id,
    right_id: egui::Id,
    /// How the width is shared this frame, a held bar followed.
    pub widths: Widths,
    /// Whether each pane is open.
    pub open: PanesOpen,
}

/// Measure `holder`'s panes on the width `ui` has left, and send the
/// width to the core when it moved. `None` with no card to show.
pub(super) fn measure(cx: &mut DrawCtx<'_>, ui: &Ui, holder: PaneHolder) -> Option<Measured> {
    let shown = cx.core.holder_card(holder)?;
    let (left, right) = cx
        .core
        .holder_panes(holder, &shown)
        .map(|p| (p.left.clone(), p.right.clone()))
        .unwrap_or_default();
    let (left_permille, right_permille) = cx.core.holder_bars(holder);
    let total = ui.available_width();
    if (cx.core.pane_width(holder) - total).abs() >= 1.0 {
        cx.dispatch(match holder {
            PaneHolder::Set(_) => AppAction::CarouselWidth(total),
            PaneHolder::Session(record) if cx.state.in_popout == Some(record) => {
                AppAction::PopoutPanesWidth {
                    record,
                    width: total,
                }
            }
            PaneHolder::Session(_) => AppAction::SessionPanesWidth(total),
        });
    }
    let origin_x = ui.available_rect_before_wrap().left();
    let left_id = bar_id(ui, holder, PaneSlot::Left);
    let right_id = bar_id(ui, holder, PaneSlot::Right);
    // While a bar is held, its pane follows the pointer through the same
    // clamp; nothing is kept until it is let go.
    let held = |id: egui::Id| {
        let ctx = ui.ctx();
        (ctx.dragged_id() == Some(id) || ctx.drag_stopped_id() == Some(id))
            .then(|| ctx.pointer_interact_pos())
            .flatten()
    };
    let left_at = held(left_id).map_or(left_permille, |p| {
        carousel::permille_of(p.x - origin_x, total)
    });
    let right_at = held(right_id).map_or(right_permille, |p| {
        carousel::permille_of(origin_x + total - p.x, total)
    });
    let widths = carousel::widths(
        total,
        left.open.then_some(left_at),
        right.open.then_some(right_at),
    );
    let open = PanesOpen {
        left: left.open,
        right: right.open,
    };
    Some(Measured {
        holder,
        shown,
        left,
        right,
        total,
        left_id,
        right_id,
        widths,
        open,
    })
}

/// Draw `[left | bar | card | bar | right]` in what `ui` has left, as
/// `m` measured it, with `card` drawing the card.
pub(super) fn draw(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    m: &Measured,
    card: impl FnOnce(&mut DrawCtx<'_>, &mut Ui),
) {
    let Measured {
        holder,
        ref shown,
        ref left,
        ref right,
        total,
        left_id,
        right_id,
        ref widths,
        ..
    } = *m;
    let area = ui.available_rect_before_wrap();
    let column = |x: f32, w: f32| Rect::from_min_size(pos2(x, area.top()), vec2(w, area.height()));
    let mut x = area.left();
    if let Some(w) = widths.left {
        region(cx, ui, holder, "left", column(x, w), |cx, ui| {
            pane(cx, ui, holder, shown, PaneSlot::Left, left);
        });
        x += w;
        let handle = Bar {
            slot: PaneSlot::Left,
            id: left_id,
            rect: column(x, BAR),
            width: w,
        };
        bar(cx, ui, holder, total, &handle);
        x += BAR;
    }
    region(cx, ui, holder, "card", column(x, widths.card), card);
    x += widths.card;
    if let Some(w) = widths.right {
        let handle = Bar {
            slot: PaneSlot::Right,
            id: right_id,
            rect: column(x, BAR),
            width: w,
        };
        bar(cx, ui, holder, total, &handle);
        x += BAR;
        region(cx, ui, holder, "right", column(x, w), |cx, ui| {
            pane(cx, ui, holder, shown, PaneSlot::Right, right);
        });
    }
    ui.advance_cursor_after_rect(area);
}

/// A session view's columns: its two panes either side of `card`, which
/// draws the session, in the main window or in the session's own. While
/// they are drawn, a file link in the session goes to its panes, and the
/// session's header draws the two toggles.
pub(super) fn columns(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    card: impl FnOnce(&mut DrawCtx<'_>, &mut Ui),
) {
    let Some(m) = measure(cx, ui, holder) else {
        card(cx, ui);
        return;
    };
    cx.state.pane_holder = Some(holder);
    cx.state.pane_folded = [m.widths.left_folded, m.widths.right_folded];
    fold_note(ui, &m.widths);
    draw(cx, ui, &m, card);
    cx.state.pane_holder = None;
    cx.state.pane_folded = [false, false];
    cx.state.in_pane = None;
}

/// One region of the columns in a `Ui` of its own, with a salt of its
/// own: a session view's panels take their ids from the `Ui` they are
/// shown in, so two session views side by side need distinct ones.
fn region(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    name: &'static str,
    rect: Rect,
    add: impl FnOnce(&mut DrawCtx<'_>, &mut Ui),
) {
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(rect)
            .id_salt(("panes", set_of(holder), name)),
        |ui| {
            ui.set_clip_rect(rect.intersect(ui.clip_rect()));
            add(cx, ui);
        },
    );
}

/// Whether each pane of the shown card is open.
#[derive(Clone, Copy)]
pub(super) struct PanesOpen {
    pub left: bool,
    pub right: bool,
}

/// The size of a pane's toggle at an end of the top row.
const TOGGLE: egui::Vec2 = vec2(26.0, 22.0);

/// A pane's toggle: a click opens or closes `slot`'s pane, as its chord
/// does. It is drawn lit while the pane is open, and disabled while the
/// pane is folded or what it kept is drawn already, when a click would
/// do nothing.
pub(super) fn pane_toggle(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    slot: PaneSlot,
    open: bool,
    folded: bool,
) {
    let refused = cx.core.pane_reopen_refused(holder, slot);
    let state = if folded {
        ToggleState::Folded
    } else if refused {
        ToggleState::Refused
    } else if open {
        ToggleState::Open
    } else {
        ToggleState::Closed
    };
    let enabled = matches!(state, ToggleState::Open | ToggleState::Closed);
    let key = match slot {
        PaneSlot::Left => CarouselKey::ToggleLeft,
        PaneSlot::Right => CarouselKey::ToggleRight,
    };
    let hint = pane_toggle_hint(slot, state, &chord_label(key));
    let name = match slot {
        PaneSlot::Left => "Left pane",
        PaneSlot::Right => "Right pane",
    };
    let p = theme::palette(ui);
    let clicked = ui
        .add_enabled_ui(enabled, |ui| {
            let (rect, response) = ui.allocate_exact_size(TOGGLE, Sense::click());
            response.widget_info(|| egui::WidgetInfo::selected(Role::Button, enabled, open, name));
            let lit = open || (enabled && response.hovered());
            let line = if lit { p.accent } else { p.n300 };
            paint_pane_glyph(ui.painter(), rect, slot, open, line, p.accent);
            let response = if enabled {
                response.on_hover_text(&hint)
            } else {
                response.on_disabled_hover_text(&hint)
            };
            response.clicked()
        })
        .inner;
    if clicked {
        cx.dispatch(toggle_action(holder, slot));
    }
}

/// A rounded outline with a band on `slot`'s side: filled while the pane
/// is `open`, divided off from the rest while it is closed.
fn paint_pane_glyph(
    painter: &egui::Painter,
    rect: Rect,
    slot: PaneSlot,
    open: bool,
    line: egui::Color32,
    fill: egui::Color32,
) {
    let frame = rect.shrink2(vec2(3.0, 4.0));
    painter.rect_stroke(
        frame,
        3.0,
        egui::Stroke::new(1.0, line),
        egui::StrokeKind::Inside,
    );
    let band_w = frame.width() / 3.0;
    let band = match slot {
        PaneSlot::Left => {
            Rect::from_min_max(frame.min, pos2(frame.left() + band_w, frame.bottom()))
        }
        PaneSlot::Right => Rect::from_min_max(pos2(frame.right() - band_w, frame.top()), frame.max),
    };
    if open {
        painter.rect_filled(band, 3.0, fill);
    } else {
        let divider = match slot {
            PaneSlot::Left => band.right(),
            PaneSlot::Right => band.left(),
        };
        painter.vline(divider, band.y_range(), egui::Stroke::new(1.0, line));
    }
}

/// What a pane's toggle can be doing, which decides its hover text and
/// whether it is enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToggleState {
    Open,
    Closed,
    /// Open, but too narrow a window to show it.
    Folded,
    /// Closed, and reopening is refused because its kept content is drawn
    /// in the other pane.
    Refused,
}

/// What a pane's toggle says on hover: what a click does and the chord
/// that does the same, or why a click does nothing.
fn pane_toggle_hint(slot: PaneSlot, state: ToggleState, chord: &str) -> String {
    let side = match slot {
        PaneSlot::Left => "left",
        PaneSlot::Right => "right",
    };
    match state {
        ToggleState::Folded => format!(
            "The {side} pane is open but folded: widen the window to see it, or close it with {chord}"
        ),
        ToggleState::Refused => {
            format!("The {side} pane stays closed: what it kept is already shown in the other pane")
        }
        ToggleState::Open => format!("Close the {side} pane ({chord})"),
        ToggleState::Closed => format!("Open the {side} pane ({chord})"),
    }
}

/// A line saying which open pane the window is too narrow for.
pub(super) fn fold_note(ui: &mut Ui, widths: &Widths) {
    let text = match (widths.left_folded, widths.right_folded) {
        (true, true) => "Both panes are folded: widen the window to see them.",
        (false, true) => "The right pane is folded: widen the window to see it.",
        (true, false) => "The left pane is folded: widen the window to see it.",
        (false, false) => return,
    };
    ui.label(theme::meta_text(ui, text));
}

/// The id of a bar's drag sense.
fn bar_id(ui: &Ui, holder: PaneHolder, slot: PaneSlot) -> egui::Id {
    ui.scope_id().with(("pane-bar", holder, slot))
}

/// A bar between a pane and the card, as drawn this frame.
#[derive(Clone, Copy)]
struct Bar {
    slot: PaneSlot,
    id: egui::Id,
    rect: Rect,
    /// The width of the pane it belongs to.
    width: f32,
}

/// A bar between a pane and the card: dragged, it moves the pane's
/// edge; let go, the pane's share of the width is saved once.
fn bar(cx: &mut DrawCtx<'_>, ui: &mut Ui, holder: PaneHolder, total: f32, bar: &Bar) {
    let Bar {
        slot,
        id,
        rect,
        width,
    } = *bar;
    let p = theme::palette(ui);
    let response = ui
        .interact(rect, id, Sense::drag())
        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
    let label = match slot {
        PaneSlot::Left => "Resize left pane",
        PaneSlot::Right => "Resize right pane",
    };
    response.widget_info(|| egui::WidgetInfo::labeled(Role::Splitter, true, label));
    let color = if response.hovered() || response.dragged() {
        p.accent
    } else {
        p.n300
    };
    ui.painter().vline(
        rect.center().x,
        rect.y_range(),
        egui::Stroke::new(1.0, color),
    );
    ui.painter().rect_filled(
        Rect::from_center_size(rect.center(), vec2(3.0, 34.0)),
        2.0,
        color,
    );
    if response.drag_stopped() {
        let permille = carousel::permille_of(width, total);
        cx.dispatch(match holder {
            PaneHolder::Set(set) => AppAction::SetCarouselBar {
                set,
                slot,
                permille,
            },
            PaneHolder::Session(_) => AppAction::SetSessionBar { slot, permille },
        });
    }
}

/// What a pane's header calls its content.
fn content_label(content: Option<&PaneContent>) -> &'static str {
    match content {
        None => "Pane",
        Some(PaneContent::Document(_)) => "Document",
        Some(PaneContent::Session(_)) => "Session",
        Some(PaneContent::Edited) => "Edited files",
        Some(PaneContent::Items(_)) => "Items",
        Some(PaneContent::Tickets(_)) => "Tickets",
    }
}

/// A pane's header: what it shows, Change and Close.
fn header(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    shown: &PinTarget,
    slot: PaneSlot,
    this: &Pane,
) {
    let p = theme::palette(ui);
    let toggle = toggle_action(holder, slot);
    ui.horizontal(|ui| {
        let named = match &this.content {
            Some(PaneContent::Items(name)) => Some(format!("Items · {name}")),
            Some(PaneContent::Tickets(source)) => Some(super::ticket_pane::label(cx.core, source)),
            _ => None,
        };
        if let Some(name) = named {
            ui.scope(|ui| {
                ui.set_max_width((ui.available_width() - 146.0).max(48.0));
                ui.add(egui::Label::new(theme::strong_text(name)).truncate());
            });
        } else {
            theme::kicker(ui, content_label(this.content.as_ref()), p.n600);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if theme::ghost_muted(ui, "Close")
                .on_hover_text("Close the pane; what it shows is kept")
                .clicked()
            {
                cx.dispatch(toggle);
            }
            if this.content.is_some()
                && theme::ghost_muted(ui, "Change")
                    .on_hover_text("Choose what the pane shows")
                    .clicked()
            {
                cx.dispatch(content_action(holder, shown, slot, None));
            }
        });
    });
}

/// One side pane: a header with its kind, Change and Close, over what
/// it shows, or the chooser when it shows nothing (or what it showed is
/// gone).
fn pane(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    shown: &PinTarget,
    slot: PaneSlot,
    this: &Pane,
) {
    let p = theme::palette(ui);
    // The pane's own ground: a step off the page in light, the page
    // itself in dark. Painted on `max_rect`, not a `Frame`: a frame
    // shrinks to its content and would leave the column unfilled.
    ui.painter().rect_filled(ui.max_rect(), 0.0, p.pane);
    theme::on_pane(ui);
    header(cx, ui, holder, shown, slot, this);
    match &this.content {
        Some(PaneContent::Document(doc)) => {
            let found = cx
                .core
                .workspace(doc.project)
                .map(|w| w.project.name.clone())
                .filter(|_| !crate::core::file_refs::is_dotenv(&doc.path));
            match found {
                Some(name) => {
                    // A line a link named is scrolled to once per
                    // request: not again on a later frame, after a close
                    // and re-open, or on coming back to the view, but
                    // again on a second click of the same link.
                    let key = (holder, slot);
                    let request = (
                        doc.path.clone(),
                        this.line,
                        cx.core.pane_link_request(holder, slot),
                    );
                    let scroll =
                        this.line.is_some() && cx.state.pane_lines.get(&key) != Some(&request);
                    let drawn = super::working_set::file_pane(
                        cx,
                        ui,
                        holder,
                        FilePane {
                            card: shown,
                            kicker: format!("Document · {name}"),
                            show: AppAction::ShowDocument(doc.project, doc.path.clone()),
                            path: doc.path.clone(),
                            menu: None,
                            open_button: true,
                            close: Some(toggle_action(holder, slot)),
                            line: this.line.map(|l| (l, scroll)),
                        },
                    );
                    if scroll && drawn {
                        cx.state.pane_lines.insert(key, request);
                    }
                }
                None => chooser(cx, ui, holder, shown, slot),
            }
        }
        Some(PaneContent::Session(id)) => {
            if *shown == PinTarget::Session(*id) {
                ui.label(theme::meta_text(ui, "Shown in the card."));
            } else if cx.core.session(*id).is_some() {
                cx.state.in_pane = Some(*id);
                super::session::show(cx, ui, *id);
                cx.state.in_pane = None;
            } else {
                chooser(cx, ui, holder, shown, slot);
            }
        }
        Some(PaneContent::Edited) => match agent_of(cx.core, shown) {
            Some(record) => edited(cx, ui, &record),
            None => {
                ui.label(theme::meta_text(
                    ui,
                    "The card shown is not an agent's, so it edited no files.",
                ));
            }
        },
        Some(PaneContent::Items(name)) => {
            if *shown == PinTarget::StandingItems(name.clone()) {
                ui.label(theme::meta_text(ui, "Shown in the card."));
            } else {
                super::items::items_view(cx, ui, holder, name, false);
            }
        }
        Some(PaneContent::Tickets(source)) => {
            super::ticket_pane::show(cx, ui, holder, slot, source);
        }
        None => chooser(cx, ui, holder, shown, slot),
    }
}

/// The shown card's session, when it is an agent's.
fn agent_of(core: &AppCore, shown: &PinTarget) -> Option<SessionRecord> {
    let PinTarget::Session(id) = shown else {
        return None;
    };
    core.session(*id)
        .filter(|s| matches!(s.kind, SessionKind::Agent(_)))
        .cloned()
}

/// What an empty pane offers: a document (a file on the holder, or one
/// the shown session edited), another session of the holder, the shown
/// session's edited files, a standing agent's items, or a Dispatch
/// project's tickets. The lists come from the core.
fn chooser(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    shown: &PinTarget,
    slot: PaneSlot,
) {
    let mut picked = None;
    let agent = agent_of(cx.core, shown);
    let written = agent.as_ref().and_then(|record| {
        let conversation = cx.conversations.get(record.id)?;
        Some((
            record.project,
            crate::core::file_refs::written_files(conversation, &record.cwd),
        ))
    });
    let documents = cx.core.pane_documents(
        holder,
        written
            .as_ref()
            .map(|(project, files)| (*project, files.as_slice())),
    );
    let sessions = cx.core.pane_sessions(holder, shown, slot);
    let agents = cx.core.pane_item_agents(holder, shown, slot);
    egui::ScrollArea::vertical()
        .id_salt(("pane-chooser", holder, slot))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.label(theme::meta_text(
                ui,
                "Choose what this pane shows, or click a file path on the card.",
            ));
            if !documents.is_empty() {
                theme::kicker(ui, "Document", theme::palette(ui).n600);
                for document in documents {
                    if ui
                        .button(file_name(&document.path))
                        .on_hover_text(document.path.display().to_string())
                        .clicked()
                    {
                        picked = Some(PaneContent::Document(ActiveDocument {
                            project: document.project,
                            path: document.path,
                        }));
                    }
                }
            }
            if !sessions.is_empty() {
                theme::kicker(ui, "Session", theme::palette(ui).n600);
                for id in sessions {
                    let name = cx
                        .core
                        .session(id)
                        .map_or_else(String::new, |s| s.name.clone());
                    let popped = cx.core.popped_out(id);
                    let label = if popped {
                        format!("{name} (in its own window)")
                    } else {
                        name
                    };
                    if ui.add_enabled(!popped, egui::Button::new(label)).clicked() {
                        picked = Some(PaneContent::Session(id));
                    }
                }
            }
            if agent.is_some() {
                theme::kicker(ui, "Edited files", theme::palette(ui).n600);
                if ui
                    .button("Files this session edited")
                    .on_hover_text("Each with its diff; follows the card shown")
                    .clicked()
                {
                    picked = Some(PaneContent::Edited);
                }
            }
            if !agents.is_empty() {
                theme::kicker(ui, "Items", theme::palette(ui).n600);
                for name in agents {
                    if ui.button(format!("Items · {name}")).clicked() {
                        picked = Some(PaneContent::Items(name));
                    }
                }
            }
            if let Some(tickets) = super::ticket_pane::choices(cx, ui, holder, shown, slot) {
                picked = Some(tickets);
            }
        });
    if let Some(content) = picked {
        cx.dispatch(content_action(holder, shown, slot, Some(content)));
    }
}

/// The files the shown agent edited, newest first, and the chosen one's
/// diff against the base of the checkout it works in.
fn edited(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord) {
    let Some(conversation) = cx.conversations.get(record.id) else {
        ui.label(theme::meta_text(ui, "Reading the conversation…"));
        return;
    };
    let files = crate::core::file_refs::written_files(conversation, &record.cwd);
    let since = conversation.start;
    if files.is_empty() {
        ui.label(theme::meta_text(
            ui,
            "This session has edited no files yet.",
        ));
        return;
    }
    let selected = cx
        .state
        .edited_selected
        .get(&record.id)
        .filter(|p| files.contains(p))
        .cloned()
        .unwrap_or_else(|| files[0].clone());
    let read = AppAction::ReadEditedDiff {
        record: record.id,
        dir: record.cwd.clone(),
        since,
        path: selected.clone(),
    };
    // Read again when the conversation moved on since the last read: the
    // agent may be editing the file as it is watched.
    let stamp = (conversation.end, conversation.turns.len());
    let key = (record.id, selected.clone());
    let held = cx.core.edited_diff(record.id, &selected);
    let stale =
        held.is_some_and(|h| !h.in_flight) && cx.state.edited_read.get(&key) != Some(&stamp);
    if held.is_none() || stale {
        cx.state.edited_read.insert(key, stamp);
        cx.dispatch(read.clone());
    }
    let list_height = (ui.available_height() * 0.3).clamp(60.0, 220.0);
    egui::ScrollArea::vertical()
        .id_salt(("edited-files", record.id))
        .max_height(list_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for path in &files {
                let shown = shown_path(path, &record.cwd);
                if ui
                    .selectable_label(*path == selected, shown)
                    .on_hover_text(path.display().to_string())
                    .clicked()
                {
                    cx.state.edited_selected.insert(record.id, path.clone());
                }
            }
        });
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(theme::strong_text(file_name(&selected)));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if theme::ghost_muted(ui, "Refresh")
                .on_hover_text("Read the diff again")
                .clicked()
            {
                cx.dispatch(read.clone());
            }
        });
    });
    // A copy of the shared reference, so the held diff stays borrowed
    // from the core while `cx` is borrowed mutably to dispatch.
    let core = cx.core;
    let held = core.edited_diff(record.id, &selected);
    egui::ScrollArea::vertical()
        .id_salt(("edited-diff", record.id))
        .auto_shrink([false, false])
        .show(ui, |ui| match held.and_then(|h| h.last.as_ref()) {
            None => {
                ui.label(theme::meta_text(ui, "Reading…"));
            }
            Some(Err(e)) => {
                ui.label(theme::meta_text(ui, format!("git: {e}")));
            }
            Some(Ok(diff)) => super::diff::plain(cx, ui, record.id, &selected, diff),
        });
}

/// A path as the list shows it: under the session's directory when it
/// is, else whole.
fn shown_path(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd)
        .map_or_else(|_| path.display().to_string(), |p| p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::{ToggleState, pane_toggle_hint};
    use crate::core::PaneSlot;

    #[test]
    fn a_toggle_hint_says_what_a_click_does_or_why_it_does_nothing() {
        let chord = "Cmd+Shift+H";
        assert_eq!(
            pane_toggle_hint(PaneSlot::Left, ToggleState::Closed, chord),
            "Open the left pane (Cmd+Shift+H)"
        );
        assert_eq!(
            pane_toggle_hint(PaneSlot::Right, ToggleState::Open, "Cmd+Shift+L"),
            "Close the right pane (Cmd+Shift+L)"
        );
        assert_eq!(
            pane_toggle_hint(PaneSlot::Left, ToggleState::Folded, chord),
            "The left pane is open but folded: widen the window to see it, or close it with Cmd+Shift+H"
        );
        assert_eq!(
            pane_toggle_hint(PaneSlot::Right, ToggleState::Refused, chord),
            "The right pane stays closed: what it kept is already shown in the other pane"
        );
    }
}
