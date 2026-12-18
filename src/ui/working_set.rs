//! The Working Set: the user's own grid of cards from any project,
//! sessions and files alike, each where they put it. Cards sit on a
//! grid of fixed units; the number of columns comes from the window,
//! and a card past the right edge is reached by scrolling.

use std::path::{Path, PathBuf};

use egui::{Pos2, RichText, Sense, Ui, UiBuilder, vec2};

use super::cards::{action_buttons, file_name, kicker_text, kind_label};
use super::document::{self, Body};
use super::{DrawCtx, GAP, Renaming, UiState, theme};
use crate::core::grid::{MIN_HEIGHT, MIN_WIDTH};
use crate::core::{
    AppAction, AppCore, CardState, Composer, GridRect, KindGroup, MenuKind, PaneHolder, PinTarget,
    PinnedItem, RULE_SCALE, RadialMenu, RecordId, RuleTally, SessionKind, SessionRecord, SetId,
    SetLayout, SetRule, UiRequest, clamp_scale,
};

/// Arrange mode: while on, cards are moved and resized instead of
/// used, and the one being dragged follows the pointer in whole units.
#[derive(Debug, Default)]
pub struct Arrange {
    pub on: bool,
    pub drag: Option<Drag>,
}

/// One drag in progress: what is dragged, where it started, and where
/// it would land if released now.
#[derive(Debug, Clone)]
pub struct Drag {
    pub target: PinTarget,
    pub from: GridRect,
    /// The corner handle resizes; anywhere else moves.
    pub resize: bool,
    pub start: Pos2,
    pub preview: GridRect,
}

/// The corner handle's side, in points.
const HANDLE: f32 = 16.0;

/// Where a drag that started at `from` lands after the pointer moved
/// by `delta` points: the same rectangle shifted (or grown) by the
/// nearest whole number of units, never past the left or top edge and
/// never below the minimum size.
#[must_use]
fn dragged_rect(from: GridRect, resize: bool, delta: egui::Vec2) -> GridRect {
    #[allow(clippy::cast_possible_truncation)]
    let (dx, dy) = (
        (delta.x / UNIT).round() as i64,
        (delta.y / UNIT).round() as i64,
    );
    let shift = |base: u32, by: i64, min: u32| -> u32 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let v = (i64::from(base) + by).max(i64::from(min)) as u32;
        v
    };
    if resize {
        GridRect {
            w: shift(from.w, dx, MIN_WIDTH),
            h: shift(from.h, dy, MIN_HEIGHT),
            ..from
        }
    } else {
        GridRect {
            x: shift(from.x, dx, 0),
            y: shift(from.y, dy, 0),
            ..from
        }
    }
}

/// One grid unit in points, gap included: seven units make a board
/// card's 230 px.
pub const UNIT: f32 = 34.0;

/// How many whole units fit in `width` points.
#[must_use]
pub fn columns(width: f32) -> u32 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = ((width + GAP) / UNIT).floor() as u32;
    n.max(crate::core::grid::MIN_WIDTH)
}

/// The points rectangle of a grid rectangle placed at `origin`.
#[must_use]
pub fn cell_rect(origin: egui::Pos2, rect: GridRect) -> egui::Rect {
    #[allow(clippy::cast_precision_loss)]
    let (x, y, w, h) = (rect.x as f32, rect.y as f32, rect.w as f32, rect.h as f32);
    egui::Rect::from_min_size(
        origin + vec2(x * UNIT, y * UNIT),
        vec2(w * UNIT - GAP, h * UNIT - GAP),
    )
}

pub fn show(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId) {
    ui.spacing_mut().item_spacing = egui::vec2(10.0, 6.0);
    // The width `draw_frame` measured from this same `ui`, which the
    // core's steps use too.
    let columns = cx.state.working_set_columns;
    let Some((name, rule, running_only, layout, mut items)) = cx.core.working_set(set).map(|s| {
        (
            s.name.clone(),
            s.rule,
            s.running_only,
            s.layout,
            cx.core.set_cards(s, columns).into_owned(),
        )
    }) else {
        ui.label("This working set no longer exists.");
        return;
    };
    let carousel = layout == SetLayout::Carousel;
    let tally = cx.core.rule_tally(set);
    let count = count_text(items.len(), rule, running_only, tally);
    // A carousel with cards puts its name, switch, count and strip on
    // one row of its own, so the shown card starts higher.
    if carousel && !items.is_empty() {
        let top = super::carousel::TopRow {
            name: &name,
            count: &count,
            tally,
        };
        super::carousel::show(cx, ui, set, &items, &top);
        return;
    }
    let fixed = items.is_empty() || rule.is_some() || carousel;
    header(cx, ui, set, &name, layout, fixed);
    rule_rows(cx, ui, set, tally);
    ui.label(theme::meta_text(ui, count));
    if items.is_empty() {
        if rule.is_none() {
            empty_hint(ui);
        }
        return;
    }
    ui.add_space(8.0);
    // A rule set's cards are laid out by the core, never dragged.
    let arranging = cx.state.arrange.on && rule.is_none();
    // The card being dragged is drawn where it would land, so it snaps
    // along under the pointer; the record itself moves on release.
    if let Some(drag) = &cx.state.arrange.drag
        && let Some(item) = items.iter_mut().find(|i| i.target == drag.target)
    {
        item.rect = drag.preview;
    }
    let width_units = items
        .iter()
        .map(|i| i.rect.x + i.rect.w)
        .fold(columns, u32::max);
    // Room below the last card while arranging, to drag one down into.
    let extra = if arranging { 8 } else { 0 };
    let height_units = items.iter().map(|i| i.rect.y + i.rect.h).max().unwrap_or(0) + extra;
    egui::ScrollArea::both()
        .id_salt("working-set")
        .auto_shrink(false)
        .show(ui, |ui| {
            #[allow(clippy::cast_precision_loss)]
            let total = vec2(
                width_units as f32 * UNIT - GAP,
                height_units as f32 * UNIT - GAP,
            );
            let (rect, _) = ui.allocate_exact_size(total, Sense::hover());
            let origin = rect.min;
            if arranging {
                let cells: Vec<egui::Rect> =
                    items.iter().map(|i| cell_rect(origin, i.rect)).collect();
                grid_dots(ui, rect, width_units, height_units, &cells);
            }
            let active = cx.core.active_card(set);
            let follow = active
                .as_ref()
                .is_some_and(|a| cx.state.followed_card.as_ref() != Some(&(set, a.clone())));
            for item in &items {
                let cell = cell_rect(origin, item.rect);
                ui.scope_builder(UiBuilder::new().max_rect(cell), |ui| {
                    ui.set_clip_rect(cell.intersect(ui.clip_rect()));
                    if arranging {
                        ui.disable();
                    }
                    card(cx, ui, set, rule.is_some(), item);
                });
                if active.as_ref() == Some(&item.target) {
                    selected(cx, ui, set, item, cell, follow);
                }
                // A press anywhere on the card selects it, without taking
                // the click from whatever it landed on.
                if !arranging
                    && ui.rect_contains_pointer(cell)
                    && ui.input(|i| i.pointer.primary_pressed())
                {
                    cx.dispatch(AppAction::ActivateCard {
                        set,
                        target: item.target.clone(),
                    });
                }
                if arranging {
                    arrange_handles(cx, ui, set, item, cell);
                }
            }
        });
}

/// What an empty hand set says about getting cards onto it.
fn empty_hint(ui: &mut Ui) {
    let p = theme::palette(ui);
    ui.add_space(8.0);
    ui.label(
        RichText::new(
            "Add a session from its card's menu or its header's Working sets button, and a file from the file tree's menu.",
        )
        .color(p.n700),
    );
}

/// The selected card's border, drawn over the card since it is where
/// the controller's next press lands; the radial menu while Z holds
/// it; and, on a new selection, a scroll to bring it into view (after
/// that the user scrolls where they like).
fn selected(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    item: &PinnedItem,
    cell: egui::Rect,
    follow: bool,
) {
    let p = theme::palette(ui);
    if follow {
        ui.scroll_to_rect(cell, None);
        cx.state.followed_card = Some((set, item.target.clone()));
    }
    ui.painter().rect_stroke(
        cell,
        2,
        egui::Stroke::new(2.0, p.accent),
        egui::StrokeKind::Inside,
    );
    if let Some(menu) = cx.core.radial_menu()
        && menu.kind == MenuKind::Card
        && item.target == PinTarget::Session(menu.target)
    {
        radial_menu(ui, cell.center(), menu);
    }
}

/// A dot at every unit corner not under a card, so the grid a card
/// snaps to is visible (the dimmed cards would let dots show through).
fn grid_dots(ui: &Ui, rect: egui::Rect, width_units: u32, height_units: u32, cells: &[egui::Rect]) {
    let p = theme::palette(ui);
    let painter = ui.painter();
    for y in 0..=height_units {
        for x in 0..=width_units {
            #[allow(clippy::cast_precision_loss)]
            let at = rect.min + vec2(x as f32 * UNIT, y as f32 * UNIT) - vec2(GAP / 2.0, GAP / 2.0);
            if cells.iter().any(|c| c.contains(at)) {
                continue;
            }
            painter.circle_filled(at, 1.0, p.n300);
        }
    }
}

/// The move and resize senses over one card while arranging: the whole
/// cell moves it, the bottom-right corner resizes it. The outline shows
/// the drop: teal where it fits, coral where it would land on
/// another card and be refused.
fn arrange_handles(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    item: &PinnedItem,
    cell: egui::Rect,
) {
    let p = theme::palette(ui);
    let id = ui.scope_id().with(("arrange", &item.target));
    let handle = egui::Rect::from_min_size(cell.max - vec2(HANDLE, HANDLE), vec2(HANDLE, HANDLE));
    let body = ui
        .interact(cell, id.with("move"), Sense::drag())
        .on_hover_cursor(egui::CursorIcon::Grab);
    let corner = ui
        .interact(handle, id.with("resize"), Sense::drag())
        .on_hover_cursor(egui::CursorIcon::ResizeNwSe);
    let dragging = cx
        .state
        .arrange
        .drag
        .as_ref()
        .is_some_and(|d| d.target == item.target);
    for (response, resize) in [(&corner, true), (&body, false)] {
        if response.drag_started()
            && let Some(start) = response.interact_pointer_pos()
        {
            cx.state.arrange.drag = Some(Drag {
                target: item.target.clone(),
                from: item.rect,
                resize,
                start,
                preview: item.rect,
            });
        }
        if response.dragged()
            && let Some(at) = response.interact_pointer_pos()
            && let Some(drag) = cx.state.arrange.drag.as_mut()
            && drag.target == item.target
        {
            drag.preview = dragged_rect(drag.from, drag.resize, at - drag.start);
        }
        if response.drag_stopped()
            && let Some(drag) = cx.state.arrange.drag.take()
        {
            cx.dispatch(AppAction::PlacePin {
                set,
                target: drag.target,
                rect: drag.preview,
            });
        }
    }
    let fits = cx
        .core
        .working_set(set)
        .is_some_and(|s| crate::core::grid::fits(&s.items, &item.target, item.rect));
    let color = if !fits {
        p.accent_2
    } else if dragging || body.hovered() || corner.hovered() {
        p.accent
    } else {
        p.n300
    };
    let painter = ui.painter();
    painter.rect_stroke(
        cell,
        egui::CornerRadius::same(2),
        egui::Stroke::new(1.0, color),
        egui::StrokeKind::Inside,
    );
    painter.rect_filled(handle, egui::CornerRadius::same(2), color);
}

fn card(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, ruled: bool, item: &PinnedItem) {
    let rule_set = ruled.then_some(set);
    match &item.target {
        PinTarget::Session(id) => {
            let Some(record) = cx.core.session(*id) else {
                return;
            };
            match record.kind {
                SessionKind::Command | SessionKind::Service => {
                    super::runs::set_card(cx, ui, record, rule_set);
                }
                SessionKind::Agent(_) | SessionKind::Shell => {
                    set_card(cx, ui, set, record, rule_set);
                }
            }
        }
        PinTarget::File(pid, rel) => file_card(cx, ui, set, *pid, rel),
        PinTarget::StandingItems(name) => super::items::items_card(cx, ui, set, name),
        PinTarget::ActiveDocument => active_document_card(cx, ui, set),
    }
}

/// How a file card shows its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMode {
    /// The source as it is, instead of Markdown rendered.
    pub raw: bool,
    /// Raw text wraps at the card; off, it scrolls sideways.
    pub wrap: bool,
}

impl Default for FileMode {
    fn default() -> Self {
        Self {
            raw: false,
            wrap: true,
        }
    }
}

/// A tooltip is a screenful at most; the rest is a click away in the
/// raw message dialog.
const HOVER_CHARS: usize = 1500;

fn capped(text: &str) -> String {
    let mut out: String = text.chars().take(HOVER_CHARS).collect();
    if out.len() < text.len() {
        out.push_str("\n…");
    }
    out
}

/// Height kept under the body for the send line and the action row.
const FOOTER: f32 = 62.0;

/// The part of [`FOOTER`] that holds one row of actions. A card whose
/// row wraps takes the extra rows' height from its body.
const ACTION_ROW: f32 = 29.0;

/// Where a card keeps the height its action row measured, and the band
/// that height gives the row this pass.
#[derive(Clone, Copy)]
struct ActionRow {
    id: egui::Id,
    band: f32,
}

impl ActionRow {
    /// The row of `record`'s card. `ui` must be the card's own `Ui`: an id
    /// taken inside the footer's layouts would differ, and a height stored
    /// under it would never reach the body.
    fn of(ui: &Ui, record: RecordId) -> Self {
        let id = ui.scope_id().with(("card-actions", record));
        // Immediate-mode drawing keeps nothing between frames, so the
        // measured height lives in egui's temporary store.
        let measured = ui.data(|d| d.get_temp::<f32>(id));
        Self {
            id,
            band: measured.unwrap_or(ACTION_ROW).max(ACTION_ROW),
        }
    }

    /// Shares what `ui` has left under the card's header between the body,
    /// whose height this returns, and the band. Wrapped rows take their
    /// height from the body, all of it if they must, and no more: on a
    /// short card they are cut at the bottom instead of pushing the send
    /// box up over the header.
    fn fit(&mut self, ui: &Ui) -> f32 {
        let room = ui.available_height() - (FOOTER - ACTION_ROW);
        self.band = self.band.min(room.max(ui.spacing().interact_size.y));
        let floor = if self.band > ACTION_ROW { 0.0 } else { 20.0 };
        (room - self.band).max(floor)
    }
}

/// What an agent or shell card says, gathered before drawing.
struct SetCardText {
    kicker: String,
    meta: String,
    prompt: Option<String>,
    answer: Option<String>,
    /// The answer is an agent's final response: Markdown.
    rendered: bool,
    reason: Option<String>,
    /// What the session asked, when it is not already the reason.
    ask: Option<String>,
    agent: bool,
    state: CardState,
    running: bool,
}

fn set_card_text(cx: &DrawCtx<'_>, record: &SessionRecord) -> SetCardText {
    let state = cx.core.card_state(record.id);
    let running = cx.core.is_running(record.id);
    let agent = matches!(record.kind, SessionKind::Agent(_));
    let project = cx
        .core
        .workspace(record.project)
        .map(|w| w.project.name.clone())
        .unwrap_or_default();
    let conversation = cx.conversations.get(record.id);
    let last = conversation.and_then(|c| c.turns.last());
    let prompt = last.map(|t| t.user.clone()).filter(|u| !u.is_empty());
    let rendered = agent && last.is_some_and(|t| !t.final_text.is_empty());
    let answer = if agent {
        last.map(|t| {
            if t.final_text.is_empty() {
                t.activity
                    .last()
                    .map(|a| a.line.clone())
                    .unwrap_or_default()
            } else {
                t.final_text.clone()
            }
        })
    } else {
        cx.state
            .snapshots
            .get(&record.id)
            .map(|s| pane_tail(s, 40))
            .or_else(|| cx.state.captions.get(&record.id).cloned())
    }
    .filter(|a| !a.trim().is_empty());
    let reason = (state == CardState::WaitingOnYou)
        .then(|| cx.core.waiting_reason(record.id))
        .flatten();
    let ask = cx.core.ask_beside_reason(record.id).map(str::to_owned);
    let mut parts = vec![kind_label(record.kind).to_owned()];
    parts.extend(conversation.and_then(|c| c.model.clone()));
    parts.push(file_name(&record.cwd));
    SetCardText {
        kicker: format!("{} · {project}", kicker_text(record, &state, running)),
        meta: parts.join(" · "),
        prompt,
        answer,
        rendered,
        reason,
        ask,
        agent,
        state,
        running,
    }
}

/// The card's top row: kicker, status dot, and on an agent card with the
/// Prompt Box a microphone that binds the one voice runtime to this
/// session's editor. Returns whether the microphone was clicked.
fn set_card_top(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    record: &SessionRecord,
    kicker: &str,
    state: &CardState,
    agent: bool,
    rule_set: Option<SetId>,
) -> bool {
    let p = theme::palette(ui);
    let mut listen = false;
    ui.horizontal(|ui| {
        theme::kicker(ui, kicker, p.state_text(state));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            theme::status_dot(ui, state, 8.0);
            if let Some(set) = rule_set {
                dismiss_button(cx, ui, set, record.id);
            }
            if agent && cx.core.settings().prompt_box {
                let listening = cx.state.prompt_boxes.listening() == Some(record.id);
                let hint = if listening {
                    "Listening into this session; click to stop"
                } else {
                    "Dictate into this session's prompt"
                };
                listen = super::prompt_box::mic_button(ui, listening)
                    .on_hover_text(hint)
                    .clicked();
            }
        });
    });
    listen
}

/// An agent or shell on the working set: state and project, name, the
/// last prompt on one line, the last answer (an agent's rendered as
/// Markdown and scrolling, so the whole of it can be read on the set;
/// a shell: the pane's tail), a one-line send box, and the usual
/// actions. Hovering the prompt shows more of it. A rendered answer
/// has "View" in the actions row, which opens it in the message dialog
/// (rendered or raw, for reading a long one or copying). A plain
/// answer (an agent still working, or a shell) shows more on hover and
/// opens unformatted on click. A file the rendered answer names is a
/// link, sent for `set` (`OpenFileLink`).
fn set_card(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    record: &SessionRecord,
    rule_set: Option<SetId>,
) {
    let p = theme::palette(ui);
    let SetCardText {
        kicker,
        meta,
        prompt,
        answer,
        rendered,
        reason,
        ask,
        agent,
        state,
        running,
    } = set_card_text(cx, record);
    let mut open = false;
    let mut show_raw = None;
    theme::surface(ui)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let mut row = ActionRow::of(ui, record.id);
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            ui.style_mut().interaction.selectable_labels = false;
            if set_card_top(cx, ui, record, &kicker, &state, agent, rule_set) {
                super::prompt_box::toggle_listening(cx, record);
            }
            let title = ui
                .add(
                    egui::Label::new(RichText::new(&record.name).text_style(theme::card_title()))
                        .truncate()
                        .sense(Sense::click()),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            open = title.clicked();
            title.context_menu(|ui| {
                // Both items are drawn every frame, so neither call may be
                // skipped when the other was clicked.
                let set_picked = set_menu(cx, ui, &PinTarget::Session(record.id));
                let kill_picked = kill_and_dismiss(cx, ui, rule_set, record.id, running);
                if set_picked || kill_picked {
                    ui.close();
                }
            });
            ui.add(egui::Label::new(RichText::new(&meta).small().color(p.n600)).truncate());
            if let Some(prompt) = &prompt {
                let line = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("You: {line}"))
                            .text_style(theme::meta())
                            .color(p.accent_text),
                    )
                    .truncate(),
                )
                .on_hover_text(capped(prompt));
            }
            // The body takes what is left above the footer and is cut
            // there; the card's clip rectangle does the cutting.
            let body_height = row.fit(ui);
            let body_rect =
                egui::Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), body_height));
            // A child that allocates nothing in the card: text taller
            // than the body is cut, not allowed to push the footer down.
            let mut body = ui.new_child(UiBuilder::new().max_rect(body_rect));
            body.set_clip_rect(body_rect.intersect(ui.clip_rect()));
            {
                let ui = &mut body;
                for line in reason.iter().chain(&ask) {
                    ui.label(
                        RichText::new(line)
                            .text_style(theme::meta())
                            .color(p.accent_2_text),
                    );
                }
                set_card_answer(
                    cx,
                    ui,
                    set,
                    record,
                    answer.as_deref(),
                    rendered,
                    body_height,
                );
            }
            ui.advance_cursor_after_rect(body_rect);
            if let Some(answer) = answer.as_ref().filter(|_| !rendered) {
                let hover = ui
                    .interact(
                        body_rect,
                        ui.scope_id().with(("body", record.id)),
                        Sense::click(),
                    )
                    .on_hover_text(capped(answer))
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if hover.clicked() {
                    show_raw = Some(answer.clone());
                }
            }
            let view = answer.as_deref().filter(|_| rendered);
            set_footer(cx, ui, record, running, view, rule_set, row);
        });
    if let Some(text) = show_raw {
        cx.state.raw_message = Some(text);
    }
    if open {
        cx.dispatch(AppAction::ShowSession(record.id));
    }
}

/// The answer in the card's body: an agent's final response rendered
/// as Markdown that scrolls, an agent's activity line as an excerpt,
/// and a shell's tail in monospace. Only the rendered answer links the
/// files it names: the plain answer's whole region opens the raw dialog.
fn set_card_answer(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    record: &SessionRecord,
    answer: Option<&str>,
    rendered: bool,
    body_height: f32,
) {
    let p = theme::palette(ui);
    let agent = matches!(record.kind, SessionKind::Agent(_));
    match answer {
        Some(answer) if rendered => {
            egui::ScrollArea::vertical()
                .id_salt(("answer", record.id))
                .max_height(body_height)
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    super::document::markdown_style(ui);
                    let from = PinTarget::Session(record.id);
                    super::card_links::card_prose(cx, ui, PaneHolder::Set(set), &from, answer);
                });
        }
        Some(answer) if agent => {
            let text = RichText::new(answer)
                .text_style(theme::excerpt())
                .color(p.n800);
            ui.add(egui::Label::new(text).wrap());
        }
        Some(answer) => {
            let text = RichText::new(answer).monospace().color(p.n800);
            ui.add(egui::Label::new(text).wrap());
        }
        None => {}
    }
}

/// The card's bottom: the send box, and under it the actions row (then
/// "View" for a rendered answer, and the terminal peek at its right for
/// agents), laid out from the bottom so they stay put whatever the body
/// holds. On a narrow card the row wraps, its rows growing upward.
fn set_footer(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    record: &SessionRecord,
    running: bool,
    view: Option<&str>,
    rule_set: Option<SetId>,
    row: ActionRow,
) {
    let agent = matches!(record.kind, SessionKind::Agent(_));
    ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
        // Rows wrapped in a bottom-up layout would grow downward, off the
        // card, so the band is reserved first and filled top-down.
        let (_, band) = ui.allocate_space(vec2(ui.available_width(), row.band));
        let mut rows = ui.new_child(
            UiBuilder::new()
                .max_rect(band)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        let mut clip = rows.clip_rect();
        clip.max.y = clip.max.y.min(band.bottom());
        rows.set_clip_rect(clip);
        let height = rows
            .horizontal_wrapped(|ui| {
                // A button moves to the next row whole; a wrapping layout
                // would otherwise break its label in two.
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                action_buttons(cx, ui, record, running);
                // A stopped session on a rule set has nothing to send to;
                // taking it off is the likelier next step.
                if let Some(set) = rule_set
                    && !running
                    && theme::ghost_muted(ui, "Dismiss")
                        .on_hover_text(DISMISS_HINT)
                        .clicked()
                {
                    cx.dispatch(AppAction::DismissFromSet {
                        set,
                        record: record.id,
                    });
                }
                if let Some(answer) = view
                    && theme::ghost_muted(ui, "View")
                        .on_hover_text("Open the answer in a dialog, rendered or raw")
                        .clicked()
                {
                    cx.state.raw_message = Some(answer.to_owned());
                }
                if agent {
                    let snapshot = cx.state.snapshots.get(&record.id);
                    // A right-to-left child takes only what is left of the
                    // row and never wraps, so a "Terminal" wider than that
                    // would be drawn over the buttons before it.
                    if ui.available_size_before_wrap().x >= peek_width(ui) {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            pane_peek(ui, snapshot);
                        });
                    } else {
                        pane_peek(ui, snapshot);
                    }
                }
            })
            .response
            .rect
            .height();
        // The raw height, not the band: a one-row card would otherwise
        // differ from its floor on every pass.
        let stored = ui.data(|d| d.get_temp::<f32>(row.id));
        if stored.is_none_or(|h| (h - height).abs() > 0.5) {
            ui.data_mut(|d| d.insert_temp(row.id, height));
            // The pass that measured a new height drew the body and the
            // band at the old one; the next pass is the one shown.
            ui.ctx()
                .request_discard("a card's action row changed its height");
        }
        send_line(cx, ui, record, running);
    });
}

/// The width [`PEEK_LABEL`] takes as a button in `ui`.
fn peek_width(ui: &Ui) -> f32 {
    let galley = egui::WidgetText::from(PEEK_LABEL).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    galley.size().x + 2.0 * ui.spacing().button_padding.x
}

/// What the dismiss controls of a rule-set card promise.
const DISMISS_HINT: &str = "Dismiss until it is active again";

/// The muted "×" at the top right of a rule-set card.
pub(super) fn dismiss_button(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, record: RecordId) {
    let p = theme::palette(ui);
    let button = egui::Button::new(RichText::new("×").color(p.n600)).frame_when_inactive(false);
    if ui.add(button).on_hover_text(DISMISS_HINT).clicked() {
        cx.dispatch(AppAction::DismissFromSet { set, record });
    }
}

/// "Kill and dismiss" in a running rule-set card's menu: the pane is
/// stopped and the card goes, and the end the kill sends does not bring
/// it back. Returns whether it was chosen.
pub(super) fn kill_and_dismiss(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    rule_set: Option<SetId>,
    record: RecordId,
    running: bool,
) -> bool {
    let Some(set) = rule_set.filter(|_| running) else {
        return false;
    };
    ui.separator();
    if !ui.button("Kill and dismiss").clicked() {
        return false;
    }
    cx.dispatch(AppAction::KillAndDismiss { set, record });
    true
}

/// Lines of the pane a hover over "Terminal" shows.
const PEEK_LINES: usize = 40;

/// A muted "Terminal" at the card's bottom right; hovering it shows the
/// pane's tail, so an agent's raw output is a glance away without
/// opening the session. The snapshot is the one the captions refresh.
fn pane_peek(ui: &mut Ui, snapshot: Option<&String>) {
    let response = theme::ghost_muted(ui, PEEK_LABEL);
    match snapshot.map(|s| pane_tail(s, PEEK_LINES)) {
        Some(tail) if !tail.is_empty() => {
            response.on_hover_ui(|ui| {
                ui.set_min_width(PEEK_WIDTH.min(ui.ctx().content_rect().width() - 40.0));
                super::session::code_block(ui, &tail);
            });
        }
        _ => {
            response.on_hover_text("No terminal output yet");
        }
    }
}

/// How wide the terminal peek is when the window allows it.
const PEEK_WIDTH: f32 = 720.0;

/// The terminal peek's button, measured by [`peek_width`].
const PEEK_LABEL: &str = "Terminal";

/// The last `lines` lines of a pane with something on them.
pub(super) fn pane_tail(snapshot: &str, lines: usize) -> String {
    let kept: Vec<&str> = snapshot
        .lines()
        .rev()
        .skip_while(|l| l.trim().is_empty())
        .take(lines)
        .collect();
    kept.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// What the core asked for that this view knows how to show: the
/// answer text of a card in the message dialog, its pane, or the
/// controller's Escape (a dialog closed, a text field left).
pub fn serve_requests(cx: &mut DrawCtx<'_>, ctx: &egui::Context) {
    for request in std::mem::take(&mut cx.state.requests) {
        match request {
            UiRequest::Escape => {
                cx.state.pane_dialog = None;
                cx.state.raw_message = None;
                cx.state.message_links = None;
                ctx.memory_mut(|m| {
                    if let Some(id) = m.focused() {
                        m.surrender_focus(id);
                    }
                });
            }
            UiRequest::ViewAnswer(id) => {
                let Some(record) = cx.core.session(id) else {
                    continue;
                };
                let text = set_card_text(cx, record);
                cx.state.raw_message = Some(
                    text.answer
                        .filter(|a| !a.is_empty())
                        .unwrap_or_else(|| "No answer yet.".into()),
                );
            }
            UiRequest::Terminal(id) => cx.state.pane_dialog = Some(id),
            UiRequest::ToggleTerminal => cx.state.terminal_open = !cx.state.terminal_open,
            UiRequest::JumpMessage { id, back } => super::session::jump_message(cx, id, back),
        }
    }
}

/// The controller's radial menu: a disc at `centre` with a label per
/// stick direction, the one the stick points at filled, and a ring
/// growing around the disc as the dwell on it runs.
pub fn radial_menu(ui: &Ui, centre: egui::Pos2, menu: &RadialMenu) {
    use crate::ports::controller::Direction;
    const RADIUS: f32 = 72.0;
    let p = theme::palette(ui);
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("radial-menu"),
    ));
    painter.circle(centre, RADIUS, p.surface, egui::Stroke::new(1.0, p.n500));
    painter.circle_filled(centre, 4.0, p.n500);
    let progress = menu.progress();
    if progress > 0.0 {
        // The dwell, from the top and clockwise; an animation, so keep
        // the frames coming while it runs.
        ui.ctx().request_repaint();
        let sweep = std::f32::consts::TAU * progress;
        let points: Vec<egui::Pos2> = (0..=48)
            .map(|i| {
                #[allow(clippy::cast_precision_loss)]
                let angle = -std::f32::consts::FRAC_PI_2 + sweep * (i as f32 / 48.0);
                centre + vec2(angle.cos(), angle.sin()) * (RADIUS - 2.0)
            })
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(3.0, p.accent)));
    }
    let font = egui::FontId::proportional(14.0);
    for (direction, offset) in [
        (Direction::Up, vec2(0.0, -RADIUS * 0.62)),
        (Direction::Right, vec2(RADIUS * 0.62, 0.0)),
        (Direction::Down, vec2(0.0, RADIUS * 0.62)),
        (Direction::Left, vec2(-RADIUS * 0.62, 0.0)),
    ] {
        let at = centre + offset;
        let label = menu.label(direction);
        let lit = menu.highlighted == Some(direction);
        if lit {
            let galley = painter.layout_no_wrap(label.to_owned(), font.clone(), p.accent_on_fill);
            let pill = egui::Rect::from_center_size(at, galley.size() + vec2(16.0, 8.0));
            painter.rect_filled(pill, 10.0, p.accent);
        }
        painter.text(
            at,
            egui::Align2::CENTER_CENTER,
            label,
            font.clone(),
            if lit { p.accent_on_fill } else { p.n800 },
        );
    }
}

/// The id of a card's "Send a line" field, so the keyboard can focus it.
#[must_use]
pub fn send_field_id(id: RecordId) -> egui::Id {
    egui::Id::unique(("quick-send", id))
}

/// One line to type into the session without opening it: Enter sends
/// it as a line to the pane. Off while the session is not running.
fn send_line(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &SessionRecord, running: bool) {
    let p = theme::palette(ui);
    let field_id = send_field_id(record.id);
    let sending = cx.state.sending.contains(&record.id);
    let draft = cx.state.input_drafts.entry(record.id).or_default();
    let hint = if running {
        "Send a line…"
    } else {
        "Not running"
    };
    // The label is invisible but names the field for tests and screen
    // readers, as the session view's message box does.
    let label = ui.add(egui::Label::new(RichText::new("Line to send").size(0.1)));
    let response = ui
        .add_enabled(
            running,
            egui::TextEdit::singleline(draft)
                .id(field_id)
                .hint_text(hint)
                .font(egui::TextStyle::Body)
                .background_color(p.bg)
                .margin(egui::Margin::symmetric(8, 5))
                .desired_width(f32::INFINITY),
        )
        .labelled_by(label.id);
    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.is_none());
    if response.lost_focus() && enter && !sending && !draft.trim().is_empty() {
        let text = draft.clone();
        cx.dispatch(AppAction::SendMessage {
            id: record.id,
            text,
            from: Composer::Line,
        });
        ui.memory_mut(|m| m.request_focus(field_id));
    }
}

/// A file on the working set: its name and project, the file itself
/// scrolling inside the card (Markdown rendered, or raw; raw text
/// wrapped or scrolling sideways), and Open in app and Take off.
pub(super) fn file_card(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    pid: crate::core::ProjectId,
    rel: &Path,
) {
    let Some(project) = cx.core.workspace(pid).map(|w| &w.project) else {
        return;
    };
    let target = PinTarget::File(pid, rel.to_path_buf());
    let path = project.root.join(rel);
    file_pane(
        cx,
        ui,
        PaneHolder::Set(set),
        FilePane {
            card: &target,
            kicker: format!("File · {}", project.name),
            show: AppAction::ShowDocument(pid, path.clone()),
            path,
            menu: Some(target.clone()),
            open_button: false,
            close: None,
            line: None,
        },
    );
}

/// The set's active document card: the file a link on another card of
/// the set last named, drawn as a file card is, with an Open button for
/// the full document view. Empty, or with its project gone, it says how
/// a file gets here.
pub(super) fn active_document_card(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId) {
    let followed = cx
        .core
        .working_set(set)
        .and_then(|s| s.active_document.as_ref())
        // A hand-edited `views.json` could name one; a link never does.
        .filter(|d| !crate::core::file_refs::is_dotenv(&d.path))
        .and_then(|d| {
            let project = &cx.core.workspace(d.project)?.project;
            Some((
                d.project,
                project.name.clone(),
                project.root.clone(),
                d.path.clone(),
            ))
        });
    let target = PinTarget::ActiveDocument;
    let Some((pid, name, root, path)) = followed else {
        active_document_empty(cx, ui, set, &target);
        return;
    };
    // The working-set menu pins the file itself, which needs it under
    // its project's root.
    let menu = path
        .strip_prefix(&root)
        .ok()
        .map(|rel| PinTarget::File(pid, rel.to_path_buf()));
    file_pane(
        cx,
        ui,
        PaneHolder::Set(set),
        FilePane {
            card: &target,
            kicker: format!("Document · {name}"),
            show: AppAction::ShowDocument(pid, path.clone()),
            path,
            menu,
            open_button: true,
            close: None,
            line: None,
        },
    );
}

/// What an active document card says before a link has named a file.
const ACTIVE_DOCUMENT_HINT: &str = "Click a file path on another card to read it here.";

/// The active document card with no file to show: the hint and Take off.
fn active_document_empty(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, target: &PinTarget) {
    let p = theme::palette(ui);
    theme::surface(ui)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            theme::kicker(ui, "Document", p.n600);
            ui.label(RichText::new(ACTIVE_DOCUMENT_HINT).color(p.n700));
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.horizontal(|ui| {
                    super::action_spacing(ui);
                    take_off_button(cx, ui, set, target);
                });
            });
        });
}

/// "Take off" in a card's actions row.
fn take_off_button(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, target: &PinTarget) {
    if theme::ghost_muted(ui, "Take off")
        .on_hover_text("Take it off the working set")
        .clicked()
    {
        cx.dispatch(AppAction::RemoveFromWorkingSet {
            set,
            target: target.clone(),
        });
    }
}

/// What a card showing one file draws around the file.
pub(super) struct FilePane<'a> {
    /// The card's own target: what Take off removes and the held stick
    /// scrolls.
    pub card: &'a PinTarget,
    pub kicker: String,
    /// The file, absolute.
    pub path: PathBuf,
    /// What a click on the title (and Open) does.
    pub show: AppAction,
    /// What the title's working-set menu offers to pin; `None`, no menu.
    pub menu: Option<PinTarget>,
    /// An "Open" button for `show` in the actions row.
    pub open_button: bool,
    /// In place of Take off, a Close that does this: a carousel's side
    /// pane is not a card of the set.
    pub close: Option<AppAction>,
    /// The line a link named, marked in a text file, and whether to
    /// scroll to it this frame. Markdown, PDF and other bodies ignore it.
    pub line: Option<(u32, bool)>,
}

/// A file inside a card: kicker, Raw/Rendered and Wrap/Sideways, the
/// file's name, the file scrolling, and Open in app and Take off.
/// Returns whether the pane's line was drawn in the text.
pub(super) fn file_pane(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    pane: FilePane<'_>,
) -> bool {
    let p = theme::palette(ui);
    let FilePane {
        card,
        kicker,
        path,
        show,
        menu,
        open_button,
        close,
        line,
    } = pane;
    let mut line_drawn = false;
    let mut open = false;
    let mut mode = cx.state.file_modes.get(&path).copied().unwrap_or_default();
    let text_file = {
        let slot = cx.state.previews.entry(path.clone()).or_insert(None);
        document::ensure_in(slot, &path);
        slot.as_ref()
            .is_some_and(|pr| matches!(pr.body, Body::Text(_) | Body::Markdown(_)))
    };
    let is_markdown = cx
        .state
        .previews
        .get(&path)
        .and_then(Option::as_ref)
        .is_some_and(|pr| matches!(pr.body, Body::Markdown(_)));
    theme::surface(ui)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            ui.horizontal(|ui| {
                theme::kicker(ui, &kicker, p.n600);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.spacing_mut().button_padding = vec2(0.0, 2.0);
                    if text_file && (mode.raw || !is_markdown) {
                        let wrap = if mode.wrap { "Sideways" } else { "Wrap" };
                        if theme::ghost_muted(ui, wrap)
                            .on_hover_text("Wrap long lines, or scroll sideways for them")
                            .clicked()
                        {
                            mode.wrap = !mode.wrap;
                        }
                    }
                    if is_markdown {
                        let raw = if mode.raw { "Rendered" } else { "Raw" };
                        if theme::ghost_muted(ui, raw)
                            .on_hover_text("Markdown rendered, or the source as it is")
                            .clicked()
                        {
                            mode.raw = !mode.raw;
                        }
                    }
                });
            });
            let title = ui
                .add(
                    egui::Label::new(
                        RichText::new(file_name(&path)).text_style(theme::card_title()),
                    )
                    .truncate()
                    .sense(Sense::click()),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            open = title.clicked();
            if let Some(menu) = &menu {
                title.context_menu(|ui| {
                    if set_menu(cx, ui, menu) {
                        ui.close();
                    }
                });
            }
            let body_height = (ui.available_height() - 34.0).max(20.0);
            let body_rect =
                egui::Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), body_height));
            let mut body = ui.new_child(UiBuilder::new().max_rect(body_rect));
            body.set_clip_rect(body_rect.intersect(ui.clip_rect()));
            let renders = super::renders_dir(&cx.services.store.data_dir());
            let nudge = stick_scroll(cx, ui, card);
            line_drawn = file_body(cx.state, &mut body, &path, mode, &renders, nudge, line);
            ui.advance_cursor_after_rect(body_rect);
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.horizontal(|ui| {
                    open |= file_actions(cx, ui, holder, card, &path, open_button, close.as_ref());
                });
            });
        });
    cx.state.file_modes.insert(path, mode);
    if open {
        cx.dispatch(show);
    }
    line_drawn
}

/// A file card's actions row: Open (when asked for), Open in app, and
/// Take off, or Close in its place. Returns whether Open was clicked.
fn file_actions(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    card: &PinTarget,
    path: &Path,
    open_button: bool,
    close: Option<&AppAction>,
) -> bool {
    super::action_spacing(ui);
    let open = open_button
        && theme::ghost(ui, "Open")
            .on_hover_text("Read it in the full document view")
            .clicked();
    if theme::ghost(ui, "Open in app").clicked() {
        cx.dispatch(AppAction::OpenDocument(path.to_path_buf()));
    }
    match close {
        Some(action) => {
            if theme::ghost_muted(ui, "Close")
                .on_hover_text("Close the pane")
                .clicked()
            {
                cx.dispatch(action.clone());
            }
        }
        None => {
            if let PaneHolder::Set(set) = holder {
                take_off_button(cx, ui, set, card);
            }
        }
    }
    open
}

/// How far the held stick scrolls this card this frame, while C holds
/// the card: a steady speed, up and left as the stick points.
fn stick_scroll(cx: &DrawCtx<'_>, ui: &Ui, target: &PinTarget) -> Option<egui::Vec2> {
    let (held, stick) = cx.core.scroll_hold()?;
    if held != target {
        return None;
    }
    ui.ctx().request_repaint();
    super::stick_delta(ui, stick)
}

/// The file inside its card: a scroll area, wrapped or sideways, with
/// the preview rendered or its source. A text file with a `line` is
/// drawn as the document view draws it, the line marked and scrolled to
/// when asked; returns whether it was.
fn file_body(
    state: &mut UiState,
    ui: &mut Ui,
    path: &Path,
    mode: FileMode,
    renders: &Path,
    nudge: Option<egui::Vec2>,
    line: Option<(u32, bool)>,
) -> bool {
    let is_pdf = state
        .previews
        .get(path)
        .and_then(Option::as_ref)
        .is_some_and(|p| p.body == Body::Pdf);
    if is_pdf {
        egui::ScrollArea::vertical()
            .id_salt(("file-card", path))
            .auto_shrink(false)
            .show(ui, |ui| {
                if let Some(delta) = nudge {
                    ui.scroll_with_delta(delta);
                }
                document::pdf_page(state, ui, path, renders);
            });
        return false;
    }
    let UiState {
        previews, markdown, ..
    } = state;
    let Some(preview) = previews.get(path).and_then(Option::as_ref) else {
        return false;
    };
    if let (Body::Text(text), Some((at, scroll))) = (&preview.body, line) {
        egui::ScrollArea::both()
            .id_salt(("file-card", path))
            .auto_shrink(false)
            .show(ui, |ui| {
                if let Some(delta) = nudge {
                    ui.scroll_with_delta(delta);
                }
                document::draw_text(ui, preview, text, Some(at), scroll);
            });
        return true;
    }
    let raw = match &preview.body {
        Body::Markdown(text) if mode.raw => Some(text),
        Body::Text(text) => Some(text),
        _ => None,
    };
    let width = ui.available_width();
    let scroll = if raw.is_some() && !mode.wrap {
        egui::ScrollArea::both()
    } else {
        egui::ScrollArea::vertical()
    };
    scroll
        .id_salt(("file-card", path))
        .auto_shrink(false)
        .show(ui, |ui| {
            if let Some(delta) = nudge {
                ui.scroll_with_delta(delta);
            }
            if let Some(text) = raw {
                let label = egui::Label::new(RichText::new(text).monospace());
                if mode.wrap {
                    ui.set_max_width(width);
                    ui.add(label.wrap());
                } else {
                    ui.add(label.wrap_mode(egui::TextWrapMode::Extend));
                }
            } else {
                ui.set_max_width(width);
                document::draw_body(preview, markdown, ui);
            }
        });
    false
}

/// The working-set menu for `target`: one line per set, checked where
/// the set holds it (a click toggles), and a line for a new set with
/// it. Returns the actions and whether a line was chosen.
#[must_use]
pub fn set_menu_actions(
    core: &AppCore,
    ui: &mut Ui,
    target: &PinTarget,
    columns: u32,
) -> (Vec<AppAction>, bool) {
    let p = theme::palette(ui);
    let holding = core.sets_holding(target);
    let mut actions = Vec::new();
    ui.label(theme::meta_text(ui, "Working sets").color(p.n600));
    // A rule set chooses its own cards; nothing can be put on one.
    for set in core.visible_working_sets().filter(|s| s.rule.is_none()) {
        let on = holding.contains(&set.id);
        let label = if on {
            format!("✓ {}", set.name)
        } else {
            format!("   {}", set.name)
        };
        if ui.button(label).clicked() {
            actions.push(if on {
                AppAction::RemoveFromWorkingSet {
                    set: set.id,
                    target: target.clone(),
                }
            } else {
                AppAction::AddToWorkingSet {
                    set: set.id,
                    target: target.clone(),
                    columns,
                }
            });
        }
    }
    if ui.button("New working set with this").clicked() {
        actions.push(AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(target.clone()),
            columns,
        });
    }
    let chosen = !actions.is_empty();
    (actions, chosen)
}

/// [`set_menu_actions`] dispatched through `cx`. Returns whether a line
/// was chosen, so the menu can close.
pub fn set_menu(cx: &mut DrawCtx<'_>, ui: &mut Ui, target: &PinTarget) -> bool {
    let columns = cx.state.working_set_columns;
    let (actions, mut chosen) = set_menu_actions(cx.core, ui, target, columns);
    for action in actions {
        cx.dispatch(action);
    }
    // A standing agent's items go on a set as a card of their own.
    if let PinTarget::Session(id) = target
        && let Some(name) = cx.core.standing_agent_name(*id)
    {
        ui.separator();
        ui.menu_button("Items", |ui| {
            let items = PinTarget::StandingItems(name);
            let (actions, picked) = set_menu_actions(cx.core, ui, &items, columns);
            for action in actions {
                cx.dispatch(action);
            }
            if picked {
                chosen = true;
                ui.close();
            }
        });
    }
    // A session can also go to a window of its own, from any card.
    if let PinTarget::Session(id) = target {
        ui.separator();
        let label = if cx.core.popped_out(*id) {
            "Show its window"
        } else {
            "Open in window"
        };
        if ui.button(label).clicked() {
            cx.dispatch(AppAction::PopOut(*id));
            chosen = true;
        }
    }
    chosen
}

/// The set's name (or its editor), with Arrange, Rename, Clone, and
/// Delete on the right. `fixed` hides Arrange: an empty set has nothing
/// to move, and a rule set's cards are laid out by the core.
fn header(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    name: &str,
    layout: SetLayout,
    fixed: bool,
) {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            layout_switch(cx, ui, set, layout, true);
            if !fixed {
                let arranging = cx.state.arrange.on;
                let button = if arranging {
                    theme::primary(ui, "Done")
                } else {
                    theme::secondary(ui, "Arrange")
                };
                if button
                    .on_hover_text("Drag cards to move them; drag a corner to resize")
                    .clicked()
                {
                    cx.state.arrange.on = !arranging;
                    cx.state.arrange.drag = None;
                }
            }
            if theme::ghost_muted(ui, "Delete").clicked() {
                cx.state.delete_set = Some(set);
            }
            if cx.core.set_movable(set)
                && let Some(from) = cx.core.working_set(set).map(|s| s.space)
            {
                super::dialogs::move_to_space_menu(cx, ui, from, |space| {
                    AppAction::MoveSetToSpace(set, space)
                });
            }
            if theme::ghost(ui, "Clone")
                .on_hover_text(CLONE_HINT)
                .clicked()
            {
                clone_set(cx, set);
            }
            if offers_document_card(cx.core, set)
                && theme::ghost(ui, "Add document card")
                    .on_hover_text(DOCUMENT_CARD_HINT)
                    .clicked()
            {
                add_document_card(cx, set);
            }
            let editing = cx
                .state
                .set_rename
                .as_ref()
                .is_some_and(|(id, _)| *id == set);
            if !editing && theme::ghost(ui, "Rename").clicked() {
                cx.state.set_rename = Some((set, name.to_owned()));
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if editing {
                    name_editor(cx, ui, set);
                } else {
                    ui.add(
                        egui::Label::new(RichText::new(name).text_style(theme::h1())).truncate(),
                    );
                }
            });
        });
    });
}

const CLONE_HINT: &str = "A new working set with the same cards";
const DOCUMENT_CARD_HINT: &str = "A card that shows the file a path on another card names";

/// A new working set with `set`'s cards, shown.
fn clone_set(cx: &mut DrawCtx<'_>, set: SetId) {
    cx.dispatch(AppAction::NewWorkingSet {
        name: None,
        clone_of: Some(set),
        with: None,
        columns: cx.state.working_set_columns,
    });
}

/// The active document card, added to `set`.
fn add_document_card(cx: &mut DrawCtx<'_>, set: SetId) {
    cx.dispatch(AppAction::AddToWorkingSet {
        set,
        target: PinTarget::ActiveDocument,
        columns: cx.state.working_set_columns,
    });
}

/// A carousel's More: the set's own actions, which its one top row has
/// no room for. Delete still asks first.
pub(super) fn set_more(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, name: &str) {
    let button = theme::ghost_muted(ui, "More")
        .on_hover_text("Clone, move, rename or delete this working set");
    egui::Popup::menu(&button).show(|ui| {
        if ui.button("Clone").on_hover_text(CLONE_HINT).clicked() {
            clone_set(cx, set);
            ui.close();
        }
        if cx.core.set_movable(set)
            && let Some(from) = cx.core.working_set(set).map(|s| s.space)
        {
            super::dialogs::move_to_space_menu(cx, ui, from, |space| {
                AppAction::MoveSetToSpace(set, space)
            });
        }
        if offers_document_card(cx.core, set)
            && ui
                .button("Add document card")
                .on_hover_text(DOCUMENT_CARD_HINT)
                .clicked()
        {
            add_document_card(cx, set);
            ui.close();
        }
        ui.separator();
        if ui.button("Rename").clicked() {
            cx.state.set_rename = Some((set, name.to_owned()));
            ui.close();
        }
        if ui.button("Delete").clicked() {
            cx.state.delete_set = Some(set);
            ui.close();
        }
    });
}

/// The set's name as a 19 pt heading or, while a rename is under way,
/// its field; for a carousel's top row.
pub(super) fn set_name(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, name: &str) {
    let editing = cx
        .state
        .set_rename
        .as_ref()
        .is_some_and(|(id, _)| *id == set);
    if editing {
        name_editor(cx, ui, set);
    } else {
        let text = RichText::new(name).text_style(egui::TextStyle::Heading);
        ui.add(egui::Label::new(text).truncate());
    }
}

/// A rule set's rule line and filter pills, with its `tally`; nothing
/// for a hand set.
pub(super) fn rule_rows(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, tally: RuleTally) {
    let Some((rule, running_only, card_scale)) = cx
        .core
        .working_set(set)
        .and_then(|s| s.rule.map(|r| (r, s.running_only, s.card_scale)))
    else {
        return;
    };
    rule_line(cx, ui, set, rule, running_only, card_scale);
    filter_pills(cx, ui, set, rule, tally);
}

/// Grid | Carousel, the one in use lit, and a separator after them.
/// `right_to_left` draws them for a right-to-left row, Carousel first.
/// Every kind of set has both.
pub(super) fn layout_switch(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    layout: SetLayout,
    right_to_left: bool,
) {
    let mut options = [
        ("Grid", SetLayout::Grid, "Every card where it was put"),
        (
            "Carousel",
            SetLayout::Carousel,
            "One card at full size, with a pane on either side",
        ),
    ];
    if right_to_left {
        options.reverse();
    }
    for (label, option, hint) in options {
        if theme::tab(ui, label, layout == option)
            .on_hover_text(hint)
            .clicked()
            && layout != option
        {
            cx.dispatch(AppAction::SetSetLayout {
                set,
                layout: option,
            });
        }
    }
    ui.separator();
}

/// Whether the header offers an active document card: on a set the user
/// made by hand that has none yet. A rule set and a set the control
/// port made never take one (the core refuses them too).
fn offers_document_card(core: &AppCore, set: SetId) -> bool {
    core.working_set(set).is_some_and(|s| {
        s.rule.is_none()
            && s.op.is_none()
            && !s
                .items
                .iter()
                .any(|i| i.target == PinTarget::ActiveDocument)
    })
}

/// How many cards a set shows, or why it shows none.
fn count_text(n: usize, rule: Option<SetRule>, running_only: bool, tally: RuleTally) -> String {
    match (n, rule) {
        (0, Some(SetRule::Recent { hours, .. })) if tally.any_reached_filters() => {
            format!("The filters hide every session active in the last {hours} h")
        }
        (0, Some(SetRule::Recent { hours, .. })) if running_only => {
            format!("No running session active in the last {hours} h")
        }
        (0, Some(SetRule::Recent { hours, .. })) => {
            format!("No session active in the last {hours} h")
        }
        (0, None) => "Nothing here yet.".to_owned(),
        (1, _) => "1 card".to_owned(),
        (n, _) => format!("{n} cards"),
    }
}

/// A rule set's rule under its name, the hours a small field that
/// commits on Enter or when it loses focus; Escape puts it back. Then
/// the running-only toggle and the card size.
fn rule_line(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    rule: SetRule,
    running_only: bool,
    card_scale: u32,
) {
    let SetRule::Recent { hours, .. } = rule;
    let cancel = cx.state.cancel_rename;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let label = ui
            .label(theme::meta_text(ui, "Sessions active in the last"))
            .id;
        let mut draft = match &cx.state.set_hours {
            Some((id, draft)) if *id == set => draft.clone(),
            _ => hours.to_string(),
        };
        let response = ui
            .add(egui::TextEdit::singleline(&mut draft).desired_width(40.0))
            .labelled_by(label);
        if response.changed() {
            cx.state.set_hours = Some((set, draft));
        }
        if response.lost_focus() {
            // The key gate spends the Escape that leaves the field and
            // names the field instead; under a dialog it leaves the key
            // in the input.
            let escape =
                cancel == Some(response.id) || ui.input(|i| i.key_pressed(egui::Key::Escape));
            let typed = cx.state.set_hours.take().filter(|(id, _)| *id == set);
            if escape {
                // This frame drew the draft; the next draws the stored
                // hours, and nothing else asks for it.
                ui.ctx().request_repaint();
            } else if let Some(asked) = typed.and_then(|(_, d)| d.trim().parse::<u32>().ok())
                && asked != hours
            {
                cx.dispatch(AppAction::SetRuleHours { set, hours: asked });
            }
        }
        ui.label(theme::meta_text(ui, "h"));
        ui.add_space(12.0);
        let mut on = running_only;
        if ui
            .checkbox(&mut on, "Running only")
            .on_hover_text("Hide sessions whose pane is not running")
            .changed()
        {
            cx.dispatch(AppAction::SetRuleRunningOnly { set, on });
        }
        ui.add_space(12.0);
        // The slider snaps to the core's steps, so a full drag writes
        // `views.json` a dozen times at most. It also clamps and snaps
        // its value on every frame, so it starts from the value it would
        // show: an off-grid scale in a hand-edited `views.json` is then
        // not saved until the slider is moved.
        let shown = clamp_scale(card_scale);
        let mut v = shown;
        ui.scope(|ui| {
            // The theme leaves inactive widgets unfilled, and a slider
            // paints its rail and handle with that fill.
            ui.visuals_mut().widgets.inactive.bg_fill = theme::palette(ui).text_alpha(0.14);
            ui.add(
                egui::Slider::new(&mut v, RULE_SCALE)
                    .step_by(10.0)
                    .show_value(false)
                    .trailing_fill(true)
                    .text("Card size"),
            );
        });
        if v != shown {
            cx.dispatch(AppAction::SetRuleCardScale { set, scale: v });
        }
    });
}

/// A rule set's filters as pills, lit when they let sessions through,
/// except the Dispatch pill, lit while it hides. A kind's pill shows
/// while a session of that kind passes the other filters or while the
/// kind is hidden, so a hidden kind can always be turned back on.
fn filter_pills(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, rule: SetRule, tally: RuleTally) {
    let SetRule::Recent {
        show_unattended,
        hidden,
        ..
    } = rule;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        if ui
            .selectable_label(!show_unattended, "Hide Dispatch's unattended")
            .on_hover_text(
                "Stage agents, reviewers, fixers, lane services and the runner. \
                 Held stages, supervisors and the console stay.",
            )
            .clicked()
        {
            cx.dispatch(AppAction::SetRuleShowUnattended {
                set,
                show: !show_unattended,
            });
        }
        for kind in KindGroup::ALL {
            let n = tally.count(kind);
            let shown = !hidden.hides(kind);
            if n == 0 && shown {
                continue;
            }
            if ui
                .selectable_label(shown, format!("{} {n}", kind_group_label(kind)))
                .clicked()
            {
                cx.dispatch(AppAction::SetRuleKindShown {
                    set,
                    kind,
                    show: !shown,
                });
            }
        }
    });
}

fn kind_group_label(kind: KindGroup) -> &'static str {
    match kind {
        KindGroup::Agents => "Agents",
        KindGroup::Shells => "Shells",
        KindGroup::Services => "Services",
        KindGroup::Commands => "Commands",
    }
}

/// The name field while a rename is under way: Enter commits, Escape
/// cancels.
fn name_editor(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId) {
    let cancel = cx.state.cancel_rename;
    let Some((_, draft)) = cx.state.set_rename.as_mut() else {
        return;
    };
    match super::rename_field(ui, "Working set name", draft, 280.0, cancel) {
        Renaming::Done(name) => {
            cx.state.set_rename = None;
            if !name.is_empty() {
                cx.dispatch(AppAction::RenameWorkingSet { set, name });
            }
        }
        Renaming::Cancelled => cx.state.set_rename = None,
        Renaming::Editing => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_snaps_to_whole_units_and_respects_the_edges_and_minimums() {
        let from = GridRect {
            x: 2,
            y: 1,
            w: 10,
            h: 8,
        };
        // Less than half a unit is nothing; more rounds to the unit.
        assert_eq!(dragged_rect(from, false, vec2(10.0, 0.0)), from);
        assert_eq!(
            dragged_rect(from, false, vec2(UNIT * 2.6, -UNIT * 1.4)),
            GridRect { x: 5, y: 0, ..from }
        );
        // Never past the top-left corner.
        assert_eq!(
            dragged_rect(from, false, vec2(-UNIT * 9.0, -UNIT * 9.0)),
            GridRect { x: 0, y: 0, ..from }
        );
        // Resizing keeps the corner and never goes under the minimums.
        assert_eq!(
            dragged_rect(from, true, vec2(UNIT * 2.0, UNIT)),
            GridRect {
                w: 12,
                h: 9,
                ..from
            }
        );
        assert_eq!(
            dragged_rect(from, true, vec2(-UNIT * 20.0, -UNIT * 20.0)),
            GridRect {
                w: MIN_WIDTH,
                h: MIN_HEIGHT,
                ..from
            }
        );
    }

    #[test]
    fn the_pane_tail_keeps_the_last_lines_with_text() {
        assert_eq!(pane_tail("a\nb\nc\n\n\n", 2), "b\nc");
        assert_eq!(pane_tail("", 3), "");
        assert_eq!(capped("short"), "short");
        let long = "x".repeat(HOVER_CHARS + 5);
        assert!(capped(&long).ends_with('…'));
    }

    #[test]
    fn seven_units_are_a_board_card_and_columns_come_from_the_width() {
        let seven = cell_rect(
            egui::Pos2::ZERO,
            GridRect {
                x: 0,
                y: 0,
                w: 7,
                h: 5,
            },
        );
        assert!((seven.width() - 230.0).abs() < 0.01);
        assert_eq!(columns(1000.0), 29);
        assert_eq!(columns(10.0), crate::core::grid::MIN_WIDTH);
    }
}
