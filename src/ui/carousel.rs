//! A working set as a carousel: a strip naming every card, the shown
//! card at full size, and a pane on either side of it with a bar to
//! drag. The shown card, the panes and the bars are the set's record;
//! the widths come from `core::carousel::widths`, so what is drawn and
//! what a dragged bar saves agree.

use std::path::Path;

use egui::accesskit::Role;
use egui::{Rect, RichText, Sense, Ui, UiBuilder, pos2, vec2};

use super::cards::file_name;
use super::working_set::FilePane;
use super::{CarouselKey, DrawCtx, chord_label, theme};
use crate::core::carousel::{self, BAR, Widths};
use crate::core::{
    ActiveDocument, AppAction, AppCore, Pane, PaneContent, PaneSlot, PinTarget, PinnedItem,
    RuleTally, SessionKind, SessionRecord, SetId, SetLayout,
};

/// What the carousel's top row says of its set.
pub struct TopRow<'a> {
    /// The set's name.
    pub name: &'a str,
    /// How many cards, as the set's count line words it.
    pub count: &'a str,
    /// The rule's tally for the filter pills under the row.
    pub tally: RuleTally,
}

/// The carousel of `set`, whose cards in strip order are `items`, under
/// its top row. While it is drawn, a file link in a session view goes
/// to the set.
pub fn show(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, items: &[PinnedItem], top: &TopRow<'_>) {
    cx.state.carousel_set = Some(set);
    draw(cx, ui, set, items, top);
    cx.state.carousel_set = None;
    cx.state.in_pane = None;
}

fn draw(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, items: &[PinnedItem], top: &TopRow<'_>) {
    let shown = cx.core.active_card(set);
    let Some(shown) = shown else {
        top_row(cx, ui, set, items, None, top, None);
        return;
    };
    let Some(ws) = cx.core.working_set(set) else {
        return;
    };
    let panes = ws.panes_of(&shown).cloned();
    let (left, right) = panes.map(|p| (p.left, p.right)).unwrap_or_default();
    let (left_permille, right_permille) = (ws.left_permille, ws.right_permille);

    // `Widths` is computed before the top row is drawn because the
    // pane toggles at its ends need `left_folded` and `right_folded`.
    // The row is as wide as the carousel, so the width is the same.
    let total = ui.available_width();
    if (cx.core.carousel_width() - total).abs() >= 1.0 {
        cx.dispatch(AppAction::CarouselWidth(total));
    }
    let origin_x = ui.available_rect_before_wrap().left();
    let left_id = bar_id(ui, set, PaneSlot::Left);
    let right_id = bar_id(ui, set, PaneSlot::Right);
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
    top_row(cx, ui, set, items, Some(&shown), top, Some((open, &widths)));
    super::working_set::rule_rows(cx, ui, set, top.tally);
    fold_note(ui, &widths);

    let area = ui.available_rect_before_wrap();
    let column = |x: f32, w: f32| Rect::from_min_size(pos2(x, area.top()), vec2(w, area.height()));
    let mut x = area.left();
    if let Some(w) = widths.left {
        region(cx, ui, set, "left", column(x, w), |cx, ui| {
            pane(cx, ui, set, &shown, PaneSlot::Left, &left);
        });
        x += w;
        let handle = Bar {
            slot: PaneSlot::Left,
            id: left_id,
            rect: column(x, BAR),
            width: w,
        };
        bar(cx, ui, set, total, &handle);
        x += BAR;
    }
    region(cx, ui, set, "card", column(x, widths.card), |cx, ui| {
        card(cx, ui, set, &shown);
    });
    x += widths.card;
    if let Some(w) = widths.right {
        let handle = Bar {
            slot: PaneSlot::Right,
            id: right_id,
            rect: column(x, BAR),
            width: w,
        };
        bar(cx, ui, set, total, &handle);
        x += BAR;
        region(cx, ui, set, "right", column(x, w), |cx, ui| {
            pane(cx, ui, set, &shown, PaneSlot::Right, &right);
        });
    }
    ui.advance_cursor_after_rect(area);
}

/// One region of the carousel in a `Ui` of its own, with a salt of its
/// own: a session view's panels take their ids from the `Ui` they are
/// shown in, so two session views side by side need distinct ones.
fn region(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    name: &'static str,
    rect: Rect,
    add: impl FnOnce(&mut DrawCtx<'_>, &mut Ui),
) {
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(rect)
            .id_salt(("carousel", set, name)),
        |ui| {
            ui.set_clip_rect(rect.intersect(ui.clip_rect()));
            add(cx, ui);
        },
    );
}

/// What a card is called on the strip.
fn card_name(core: &AppCore, target: &PinTarget) -> String {
    match target {
        PinTarget::Session(id) => core
            .session(*id)
            .map_or_else(|| "Gone".to_owned(), |s| s.name.clone()),
        PinTarget::File(_, rel) => file_name(rel),
        PinTarget::StandingItems(name) => format!("Items · {name}"),
        PinTarget::ActiveDocument => "Document".to_owned(),
    }
}

/// Whether each pane of the shown card is open.
#[derive(Clone, Copy)]
struct PanesOpen {
    left: bool,
    right: bool,
}

/// The size of a pane's toggle at an end of the top row.
const TOGGLE: egui::Vec2 = vec2(26.0, 22.0);

/// Below this the strip leaves the top row for a row of its own.
const MIN_STRIP: f32 = 120.0;

/// The set's one top row: the left pane's toggle, its name (or the
/// rename field), Grid | Carousel, the count, then the strip in what is
/// left, and More and the right pane's toggle at the right edge, so
/// each toggle sits at its own pane's end. Where less than
/// [`MIN_STRIP`] is left, the strip takes a row of its own under it.
/// `toggles` is None while no card is shown: there are no panes.
fn top_row(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    items: &[PinnedItem],
    shown: Option<&PinTarget>,
    top: &TopRow<'_>,
    toggles: Option<(PanesOpen, &Widths)>,
) {
    let mut strip_fits = true;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some((open, widths)) = toggles {
                pane_toggle(
                    cx,
                    ui,
                    set,
                    PaneSlot::Right,
                    open.right,
                    widths.right_folded,
                );
            }
            super::working_set::set_more(cx, ui, set, top.name);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if let Some((open, widths)) = toggles {
                    pane_toggle(cx, ui, set, PaneSlot::Left, open.left, widths.left_folded);
                }
                // The name gets up to a third of the row and truncates
                // past it, so the strip keeps the rest.
                ui.scope(|ui| {
                    ui.set_max_width((ui.available_width() / 3.0).max(80.0));
                    super::working_set::set_name(cx, ui, set, top.name);
                });
                super::working_set::layout_switch(cx, ui, set, SetLayout::Carousel, false);
                ui.label(theme::meta_text(ui, top.count));
                strip_fits = ui.available_width() >= MIN_STRIP;
                if strip_fits {
                    strip(cx, ui, set, items, shown);
                }
            });
        });
    });
    if !strip_fits {
        strip(cx, ui, set, items, shown);
    }
    ui.add_space(4.0);
}

/// A pane's toggle: a click opens or closes `slot`'s pane, as its chord
/// does. It is drawn lit while the pane is open, and disabled while the
/// pane is folded or what it kept is drawn already, when a click would
/// do nothing.
fn pane_toggle(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    slot: PaneSlot,
    open: bool,
    folded: bool,
) {
    let refused = cx.core.pane_reopen_refused(set, slot);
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
        cx.dispatch(AppAction::TogglePane { set, slot });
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

/// The strip: one chip per card in strip order, the shown one lit and
/// a session waiting on the user marked. A click shows that card.
fn strip(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    items: &[PinnedItem],
    shown: Option<&PinTarget>,
) {
    let p = theme::palette(ui);
    egui::ScrollArea::horizontal()
        .id_salt(("carousel-strip", set))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for item in items {
                    let waiting = matches!(item.target, PinTarget::Session(id) if cx.core.counts_as_waiting(id));
                    let name = card_name(cx.core, &item.target);
                    let text = if waiting {
                        RichText::new(format!("● {name}")).color(p.accent_text)
                    } else {
                        RichText::new(name)
                    };
                    let mut chip = ui.selectable_label(shown == Some(&item.target), text);
                    if waiting {
                        chip = chip.on_hover_text("Waiting on you");
                    }
                    if chip.clicked() {
                        cx.dispatch(AppAction::ActivateCard {
                            set,
                            target: item.target.clone(),
                        });
                    }
                }
            });
        });
}

/// A line saying which open pane the window is too narrow for.
fn fold_note(ui: &mut Ui, widths: &Widths) {
    let text = match (widths.left_folded, widths.right_folded) {
        (true, true) => "Both panes are folded: widen the window to see them.",
        (false, true) => "The right pane is folded: widen the window to see it.",
        (true, false) => "The left pane is folded: widen the window to see it.",
        (false, false) => return,
    };
    ui.label(theme::meta_text(ui, text));
}

/// The id of a bar's drag sense.
fn bar_id(ui: &Ui, set: SetId, slot: PaneSlot) -> egui::Id {
    ui.scope_id().with(("carousel-bar", set, slot))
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
fn bar(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, total: f32, bar: &Bar) {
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
    if response.drag_stopped() {
        cx.dispatch(AppAction::SetCarouselBar {
            set,
            slot,
            permille: carousel::permille_of(width, total),
        });
    }
}

/// The shown card at full size: a session's own page, or the card a
/// file, the active document or a standing agent's items has on the
/// grid.
fn card(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, shown: &PinTarget) {
    match shown {
        PinTarget::Session(id) => super::session::show(cx, ui, *id),
        PinTarget::File(pid, rel) => super::working_set::file_card(cx, ui, set, *pid, rel),
        PinTarget::ActiveDocument => super::working_set::active_document_card(cx, ui, set),
        PinTarget::StandingItems(name) => super::items::items_card(cx, ui, set, name),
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
    }
}

/// One side pane: a header with its kind, Change and Close, over what
/// it shows, or the chooser when it shows nothing (or what it showed is
/// gone).
fn pane(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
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
    let toggle = AppAction::TogglePane { set, slot };
    ui.horizontal(|ui| {
        theme::kicker(ui, content_label(this.content.as_ref()), p.n600);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if theme::ghost_muted(ui, "Close")
                .on_hover_text("Close the pane; what it shows is kept")
                .clicked()
            {
                cx.dispatch(toggle.clone());
            }
            if this.content.is_some()
                && theme::ghost_muted(ui, "Change")
                    .on_hover_text("Choose what the pane shows")
                    .clicked()
            {
                cx.dispatch(AppAction::SetPaneContent {
                    set,
                    card: shown.clone(),
                    slot,
                    content: None,
                });
            }
        });
    });
    match &this.content {
        Some(PaneContent::Document(doc)) => {
            let found = cx
                .core
                .workspace(doc.project)
                .map(|w| w.project.name.clone())
                .filter(|_| !crate::core::file_refs::is_dotenv(&doc.path));
            match found {
                Some(name) => super::working_set::file_pane(
                    cx,
                    ui,
                    set,
                    FilePane {
                        card: shown,
                        kicker: format!("Document · {name}"),
                        show: AppAction::ShowDocument(doc.project, doc.path.clone()),
                        path: doc.path.clone(),
                        menu: None,
                        open_button: true,
                        close: Some(toggle),
                    },
                ),
                None => chooser(cx, ui, set, shown, slot),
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
                chooser(cx, ui, set, shown, slot);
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
                super::items::items_view(cx, ui, set, name, false);
            }
        }
        None => chooser(cx, ui, set, shown, slot),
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

/// What an empty pane offers: a document (a file on the set, or one the
/// shown session edited), another session of the set, the shown
/// session's edited files, or a standing agent's items. The lists come
/// from the core.
fn chooser(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, shown: &PinTarget, slot: PaneSlot) {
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
        set,
        written
            .as_ref()
            .map(|(project, files)| (*project, files.as_slice())),
    );
    let sessions = cx.core.pane_sessions(set, shown, slot);
    let agents = cx.core.pane_item_agents(set, shown, slot);
    egui::ScrollArea::vertical()
        .id_salt(("carousel-chooser", slot))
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
        });
    if let Some(content) = picked {
        cx.dispatch(AppAction::SetPaneContent {
            set,
            card: shown.clone(),
            slot,
            content: Some(content),
        });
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
