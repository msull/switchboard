//! A standing agent's items card on a working set: what needs the owner,
//! what is answered and not yet carried out, what waits on a time, an
//! event or a ticket, and how many closed today. Drawing only: the
//! groups, the due flags, a to-do's `done` option and the reason an
//! option cannot be tapped come from `AppCore::item_board`, and so do a
//! ticket wait's state and the line it fired with. A tap stages an
//! option, a draft kept in `UiState`, as does an "other" answer's text
//! and the message box; Send hands every staged answer and the message
//! to the core at once, and asks the core first whether it would refuse
//! them.

use std::time::SystemTime;

use egui::{Button, RichText, Sense, Ui, vec2};

use super::{DrawCtx, GAP, theme};
use crate::core::items::{self, BoardItem, Item, ItemState, OWN_CHOICE};
use crate::core::{
    AgentKind, AppAction, PaneHolder, PinTarget, SessionKind, SessionRecord, SetId, SetLayout,
};

/// Room kept under the scrolling list for the card's footer, without
/// its row of buttons: the message box's scroll area, which egui never
/// makes shorter than 64 pt, and the spacing above and below it.
const FOOTER_HEIGHT: f32 = 72.0;

/// The message box's height before it scrolls: two rows.
const MESSAGE_ROWS: usize = 2;

/// Said wherever the card offers a form the agent reads from its base
/// text, which a running agent has only from its last launch.
const RESTART_NOTE: &str = "An agent started before this build learns this at its next Restart.";

/// How many more closed items each "Show more" lists.
pub const CLOSED_PAGE: usize = 50;

/// The least height the list keeps when the card is squeezed.
const MIN_BODY_HEIGHT: f32 = 20.0;

/// Local midnight today: what "done today" counts from. It is read here
/// because the card is the only reader and the day is the owner's local
/// one; the core receives it as a plain argument to `item_board`, so its
/// own tests never touch a clock.
fn day_start() -> SystemTime {
    use chrono::{Local, TimeZone};
    let midnight = Local::now().date_naive().and_time(chrono::NaiveTime::MIN);
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map_or_else(SystemTime::now, SystemTime::from)
}

/// A time as the board shows it: local, to the minute.
fn local_time(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(t)
        .format("%b %-d %H:%M")
        .to_string()
}

/// The items card of `agent` on `set`.
pub fn items_card(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, agent: &str) {
    items_view(cx, ui, PaneHolder::Set(set), agent, true);
}

/// [`items_card`], with Take off only when `take_off`: a side pane shows
/// the items without being a card of a set. The title's working-set menu
/// and Take off are a set's alone.
pub(super) fn items_view(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    agent: &str,
    take_off: bool,
) {
    let p = theme::palette(ui);
    let target = PinTarget::StandingItems(agent.to_owned());
    let present = cx.core.standing_items(agent).is_some();
    let mut board = cx.core.item_board(agent, SystemTime::now(), day_start());
    let codex = cx
        .core
        .standing_record_named(agent)
        .and_then(|id| cx.core.session(id))
        .filter(|r| r.kind == SessionKind::Agent(AgentKind::Codex));
    if codex.is_some() {
        allow_local_drafts(&mut board);
    }
    let staged = board.staged_answers(agent, &mut cx.state.item_staged, &mut cx.state.item_own);
    let message_key = items::agent_key(agent);
    theme::surface(ui)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            if take_off {
                theme::kicker(ui, "Items", p.n600);
                let title = ui.add(egui::Label::new(RichText::new(agent).text_style(theme::card_title()))
                    .truncate().sense(Sense::click())).on_hover_text("Right-click for the working sets");
                title.context_menu(|ui| {
                    if super::working_set::set_menu(cx, ui, &target) { ui.close(); }
                });
            }
            let focus = present && needs_you_only(ui, agent);
            let row = FooterRow::load(ui, agent);
            let body_height =
                (ui.available_height() - FOOTER_HEIGHT - row.height).max(MIN_BODY_HEIGHT);
            egui::ScrollArea::vertical()
                .id_salt(("items-card", agent, focus))
                .max_height(body_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if !present {
                        ui.label(theme::meta_text(
                            ui,
                            "No items read for this agent. A standing agent of this name finds them again.",
                        ));
                        return;
                    }
                    group(cx, ui, holder, agent, "Needs you", &board.needs_you);
                    if board.needs_you.is_empty() {
                        ui.label(theme::meta_text(ui, "No decisions or to-dos need you."));
                    }
                    if !focus {
                        group(cx, ui, holder, agent, "Answered", &board.answered);
                        group(cx, ui, holder, agent, "Waiting", &board.waiting);
                    }
                    if board.held {
                        ui.add_space(4.0);
                        ui.label(
                            theme::meta_text(
                                ui,
                                "Held until the agent is between turns; a restart drops what is not yet typed. Recorded answers stay.",
                            )
                            .color(p.accent_text),
                        );
                    }
                    ui.add_space(8.0);
                    theme::kicker(ui, &format!("Done today {}", board.done_today), p.n600);
                    if !focus && board.closed > 0 {
                        closed_list(cx, ui, holder, agent, board.closed);
                    }
                });
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                row.show(ui, |ui| {
                    ui.spacing_mut().button_padding = vec2(8.0, 4.0);
                    if let Some(record) = codex {
                        draft_button(cx, ui, holder, record, agent, &staged);
                    } else {
                        send_button(cx, ui, agent, staged, &message_key);
                    }
                    if let PaneHolder::Set(set) = holder
                        && take_off
                        && theme::ghost_muted(ui, "Take off")
                            .on_hover_text("Take it off the working set")
                            .clicked()
                    {
                        cx.dispatch(AppAction::RemoveFromWorkingSet {
                            set,
                            target: target.clone(),
                        });
                    }
                });
                if codex.is_some() {
                    ui.label(theme::meta_text(
                        ui,
                        "Review in chat before sending. Codex records your choices.",
                    ));
                } else {
                    message_box(cx, ui, &message_key, board.message_disabled);
                }
            });
        });
}

/// The footer's row of buttons, which wraps in a narrow pane. The list
/// above it is sized, and the bottom-up layout placed, before the row is
/// drawn, so its height cannot be measured first: it is the height the
/// row had last frame.
struct FooterRow {
    id: egui::Id,
    height: f32,
}

impl FooterRow {
    fn load(ui: &mut Ui, agent: &str) -> Self {
        let id = ui.make_persistent_id(("items-footer-row", agent));
        let height = ui
            .data(|data| data.get_temp::<f32>(id))
            // One button high: right for a row that does not wrap, and a
            // wrapped row corrects it on the next frame.
            .unwrap_or(ui.spacing().interact_size.y);
        Self { id, height }
    }

    /// Draw the row, and draw again when it came out at another height.
    fn show(self, ui: &mut Ui, buttons: impl FnOnce(&mut Ui)) {
        let size = vec2(ui.available_width(), self.height);
        let layout = egui::Layout::top_down(egui::Align::Min);
        let row = ui
            .allocate_ui_with_layout(size, layout, |ui| ui.horizontal_wrapped(buttons))
            .inner;
        let height = row.response.rect.height();
        if (height - self.height).abs() > 0.5 {
            ui.data_mut(|data| data.insert_temp(self.id, height));
            ui.ctx().request_repaint();
        }
    }
}

fn needs_you_only(ui: &mut Ui, agent: &str) -> bool {
    let filter = ui.make_persistent_id(("items-focus", agent));
    let mut focus = ui.data(|data| data.get_temp::<bool>(filter).unwrap_or_default());

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().button_padding.x = 7.0;
        for (label, on) in [("All items", false), ("Needs you", true)] {
            if theme::tab(ui, label, focus == on).clicked() {
                focus = on;
                ui.data_mut(|data| data.insert_temp(filter, on));
            }
        }
    });

    focus
}

/// This board can compose text locally even when direct delivery is
/// disabled. The core and remote board retain their normal send gates.
fn allow_local_drafts(board: &mut items::ItemBoard) {
    for row in &mut board.needs_you {
        for option in &mut row.options {
            option.disabled = None;
        }
        if let Some(other) = &mut row.other {
            other.disabled = None;
        }
    }
}

/// Move only completed choices into the agent's normal editable draft.
/// This must never type into a pane or record an answer on its own.
fn draft_button(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    record: &SessionRecord,
    agent: &str,
    staged: &items::StagedSend,
) {
    let reply = items::HeldSend {
        words: items::typed_batch(&staged.answers),
        own: staged
            .own
            .iter()
            .map(|(key, text)| items::typed_own(key, text))
            .collect(),
        messages: Vec::new(),
    }
    .text();
    let id = record.id;
    let enabled = !reply.is_empty() && cx.core.is_running(id) && !cx.state.sending.contains(&id);
    let button = ui
        .add_enabled_ui(enabled, |ui| theme::primary(ui, "Draft in Codex"))
        .inner;
    if !button
        .on_hover_text(&reply)
        .on_disabled_hover_text("Select an answer for a running Codex agent to draft a reply.")
        .clicked()
    {
        return;
    }

    let append = |draft: &mut String| {
        if !draft.is_empty() && !draft.ends_with('\n') {
            draft.push('\n');
        }
        draft.push_str(&reply);
    };
    if cx.core.settings().prompt_box {
        let editor = super::prompt_box::ensure_editor(cx.core, cx.services, cx.state, record);
        let mut text = editor.core().doc().rendered();
        append(&mut text);
        editor.set_text(&text);
    } else {
        append(cx.state.input_drafts.entry(id).or_default());
    }
    for (key, _) in staged.answers.iter().chain(&staged.own) {
        let choice = (agent.to_owned(), key.clone());
        cx.state.item_staged.remove(&choice);
        cx.state.item_own.remove(&choice);
    }
    let visible = match holder {
        PaneHolder::Session(main) => main == id,
        PaneHolder::Set(set) => {
            cx.core
                .working_set(set)
                .is_some_and(|s| s.layout == SetLayout::Carousel)
                && cx.core.active_card(set) == Some(PinTarget::Session(id))
        }
    };
    if !visible {
        cx.dispatch(AppAction::ShowSession(id));
    }
    cx.state.focus_message = Some(id);
}

/// The Send button: its label counts what goes, and it is disabled for
/// exactly what the core would refuse, saying why on hover.
fn send_button(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    agent: &str,
    staged: items::StagedSend,
    message_key: &str,
) {
    let draft = cx
        .state
        .item_messages
        .get(message_key)
        .map_or("", String::as_str);
    let message = items::message_text(draft);
    let count = staged.answers.len() + staged.own.len();
    let answers = match count {
        1 => "1 answer".to_owned(),
        n => format!("{n} answers"),
    };
    let label = match (count, message.is_some()) {
        (0, true) => "Send message".to_owned(),
        (_, true) => format!("Send {answers} + message"),
        _ => format!("Send {answers}"),
    };
    let something = count > 0 || message.is_some();
    let blocked = cx
        .core
        .item_send_blocked(agent, &staged.answers, &staged.own, message.as_deref())
        .err();
    let enabled = something && blocked.is_none();
    let send = ui
        .add_enabled_ui(enabled, |ui| theme::primary(ui, &label))
        .inner;
    let send = match &blocked {
        _ if !something => {
            send.on_disabled_hover_text("Choose an option on an item, or write a message, first")
        }
        Some(block) => send.on_disabled_hover_text(match &block.key {
            Some(key) => format!("{key} cannot be sent: {}", block.why),
            None => format!("Cannot be sent: {}", block.why),
        }),
        None if staged.own.is_empty() && message.is_none() => {
            let line = items::typed_batch(&staged.answers);
            send.on_hover_text(format!("Records them and types \"{line}\""))
        }
        None => send.on_hover_text(
            "Records the answers, then types them and your message into the session as one prompt",
        ),
    };
    if send.clicked() {
        cx.state.item_messages.remove(message_key);
        cx.dispatch(AppAction::ItemsSend {
            agent: agent.to_owned(),
            answers: staged.answers,
            own: staged.own,
            message,
        });
    }
}

/// The card's message box: several lines, Enter making a new one, sent
/// only by the Send button. `disabled` is why it takes no text.
fn message_box(cx: &mut DrawCtx<'_>, ui: &mut Ui, key: &str, disabled: Option<&str>) {
    let row_height = ui.text_style_height(&egui::TextStyle::Body);
    #[allow(clippy::cast_precision_loss)]
    let max_height = row_height * MESSAGE_ROWS as f32 + 8.0;
    let p = theme::palette(ui);
    ui.visuals_mut().text_edit_bg_color = Some(p.bg);
    let draft = cx.state.item_messages.entry(key.to_owned()).or_default();
    let mut field = None;
    egui::ScrollArea::vertical()
        .id_salt(("items-message", key))
        .max_height(max_height)
        .show(ui, |ui| {
            field = Some(
                ui.add_enabled(
                    disabled.is_none(),
                    egui::TextEdit::multiline(draft)
                        .id(ui.scope_id().with(("items-message", key)))
                        .hint_text("Add a message…")
                        .desired_rows(MESSAGE_ROWS)
                        .desired_width(f32::INFINITY),
                ),
            );
        });
    // The label is invisible but keeps the field findable by name.
    let label = ui.add(egui::Label::new(RichText::new("Message").size(0.1)));
    if let Some(field) = field {
        let field = field.labelled_by(label.id);
        if let Some(why) = disabled {
            field.on_disabled_hover_text(why);
        } else {
            field.on_hover_text(format!(
                "Typed below the answers, labelled as yours. {RESTART_NOTE}"
            ));
        }
    }
}

/// One group's heading with its count, then its rows; nothing when empty.
fn group(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    agent: &str,
    name: &str,
    rows: &[BoardItem],
) {
    if rows.is_empty() {
        return;
    }
    let p = theme::palette(ui);
    ui.add_space(8.0);
    let color = match name {
        "Needs you" => p.accent_2_text,
        "Answered" => p.accent_text,
        _ => p.n600,
    };
    theme::kicker(ui, &format!("{name} {}", rows.len()), color);
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            ui.add_space(GAP);
        }
        // Round the call, not inside `item_row`, which returns early for
        // answered and fired rows. A `Frame` is only as wide as its
        // content, so a short row's card is widened to the list.
        let chosen = cx
            .state
            .item_staged
            .contains_key(&(agent.to_owned(), row.key.clone()));
        let mut card = theme::item_card(ui).fill(p.surface);
        if chosen {
            card = card.stroke(egui::Stroke::new(1.0, p.accent));
        }
        card.show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            item_row(cx, ui, holder, agent, row);
        });
    }
}

fn choice_button(p: &theme::Palette, chosen: bool, label: &str) -> Button<'static> {
    let button = Button::selectable(chosen, label.to_owned()).corner_radius(5);
    if chosen {
        button
            .fill(p.accent_fill)
            .stroke(egui::Stroke::new(1.0, p.accent))
    } else {
        button.stroke(p.hairline())
    }
}

/// The "other" choice after a question's options: chosen, it opens a
/// one-line input for the owner's own words.
fn other_button(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    staged_key: &(String, String),
    disabled: Option<&str>,
) {
    let p = theme::palette(ui);
    let chosen = cx.state.item_staged.get(staged_key).map(String::as_str) == Some(OWN_CHOICE);
    let button = ui.add_enabled(disabled.is_none(), choice_button(p, chosen, "other"));
    let button = match disabled {
        Some(why) => button.on_disabled_hover_text(format!(
            "{why}; type \"{}\" in its pane instead",
            items::typed_own(&staged_key.1, "…")
        )),
        None => button.on_hover_text(format!("Answer in your own words. {RESTART_NOTE}")),
    };
    if button.clicked() {
        choose(cx, staged_key, OWN_CHOICE, chosen);
    }
}

/// The closed items under "Done today": a toggle with the count, then,
/// shown, the newest [`CLOSED_PAGE`] at a time, read-only.
fn closed_list(cx: &mut DrawCtx<'_>, ui: &mut Ui, holder: PaneHolder, agent: &str, total: usize) {
    let shown = cx.state.item_closed.get(agent).copied();
    let label = match shown {
        Some(_) => "Hide closed".to_owned(),
        None => format!("Show closed ({total})"),
    };
    if theme::ghost(ui, &label).clicked() {
        match shown {
            Some(_) => cx.state.item_closed.remove(agent),
            None => cx.state.item_closed.insert(agent.to_owned(), CLOSED_PAGE),
        };
    }
    let Some(shown) = shown else {
        return;
    };
    // `core` is a shared reference held apart from `cx`, so the items it
    // lends stay readable while `cx.state` is borrowed mutably below.
    let core = cx.core;
    for item in core.closed_items(agent, shown) {
        ui.add_space(4.0);
        let (open, _) = ui
            .horizontal_wrapped(|ui| {
                ui.label(theme::strong_text(&item.key));
                ui.label(&item.title);
                fold_button(cx, ui, agent, &item.key)
            })
            .inner;
        let closed = match item.closed_at {
            Some(at) => format!("{} {}", item.state.word(), local_time(at)),
            None => item.state.word().to_owned(),
        };
        ui.label(theme::meta_text(ui, closed));
        if !item.body.is_empty() {
            item_body(cx, ui, holder, agent, &item.body);
        }
        if open {
            unfolded(cx, ui, holder, agent, item);
        }
    }
    if shown < total && theme::ghost(ui, "Show more").clicked() {
        cx.state
            .item_closed
            .insert(agent.to_owned(), shown + CLOSED_PAGE);
    }
}

/// A row's `Show detail` / `Hide detail` toggle; returns whether the
/// fold is open after this frame, and whether this frame's click is what
/// opened it.
fn fold_button(cx: &mut DrawCtx<'_>, ui: &mut Ui, agent: &str, key: &str) -> (bool, bool) {
    let fold_key = (agent.to_owned(), key.to_owned());
    let open = cx.state.item_unfolded.contains(&fold_key);
    let label = if open { "Hide detail" } else { "Show detail" };
    if !theme::ghost(ui, label).clicked() {
        return (open, false);
    }
    if open {
        cx.state.item_unfolded.remove(&fold_key);
    } else {
        cx.state.item_unfolded.insert(fold_key);
    }
    (!open, !open)
}

/// An open fold: the detail, what the cap left out of it, and the
/// history, oldest first. Salted by agent and key, because the markdown
/// viewer's own ids would collide between two open rows.
fn unfolded(cx: &mut DrawCtx<'_>, ui: &mut Ui, holder: PaneHolder, agent: &str, item: &Item) {
    let p = theme::palette(ui);
    ui.push_id(("item-fold", agent, &item.key), |ui| {
        egui::Frame::new()
            .inner_margin(egui::Margin {
                left: 10,
                ..egui::Margin::ZERO
            })
            .show(ui, |ui| {
                if !item.detail.is_empty() {
                    let from = PinTarget::StandingItems(agent.to_owned());
                    super::card_links::card_prose(cx, ui, holder, &from, &item.detail);
                }
                if item.detail_left_out > 0 {
                    ui.label(
                        theme::meta_text(
                            ui,
                            format!(
                                "{} more characters were cut by the cap",
                                item.detail_left_out
                            ),
                        )
                        .color(p.accent_text),
                    );
                }
                ui.add_space(4.0);
                theme::kicker(ui, "History", p.n600);
                for (at, line) in items::card_history(item) {
                    ui.add(
                        egui::Label::new(theme::meta_text(
                            ui,
                            format!("{}  {line}", local_time(at)),
                        ))
                        .wrap(),
                    );
                }
            });
    });
}

/// An open item's title line: key, title, the fold toggle and, for an
/// amended item, its mark, so a shut row is no taller than one without
/// a fold. Returns whether the fold is open after this frame.
fn title_line(cx: &mut DrawCtx<'_>, ui: &mut Ui, agent: &str, row: &BoardItem) -> bool {
    let p = theme::palette(ui);
    let (open, opened) = ui
        .horizontal_wrapped(|ui| {
            ui.label(theme::mono_text(ui, &row.key).color(p.accent_text));
            ui.label(theme::strong_text(&row.title));
            let fold = fold_button(cx, ui, agent, &row.key);
            if row.changed {
                // Unwrapped when it fits the row, so the wrapped layout
                // moves the mark whole to a line of its own rather than
                // breaking it mid-phrase. Wider than the row (a narrow
                // card or pane), it wraps, or it would widen the item's
                // card past the list.
                let mark = egui::WidgetText::from(
                    theme::meta_text(ui, "amended since you last opened it").color(p.accent_text),
                );
                let width = mark
                    .clone()
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::TextStyle::Body,
                    )
                    .size()
                    .x;
                let mode = if width > ui.max_rect().width() {
                    egui::TextWrapMode::Wrap
                } else {
                    egui::TextWrapMode::Extend
                };
                ui.add(egui::Label::new(mark).wrap_mode(mode));
            }
            fold
        })
        .inner;
    // Sent on the click that opens the row, never from drawing, so a
    // failed save is not retried every frame.
    if opened && row.changed {
        cx.dispatch(AppAction::ItemSeen {
            agent: agent.to_owned(),
            key: row.key.clone(),
        });
    }
    open
}

/// An open row's unfolded detail and history. Every group has it,
/// answered and fired rows too.
fn row_fold(cx: &mut DrawCtx<'_>, ui: &mut Ui, holder: PaneHolder, agent: &str, row: &BoardItem) {
    let core = cx.core;
    if let Some(item) = core.standing_items(agent).and_then(|s| s.item(&row.key)) {
        unfolded(cx, ui, holder, agent, item);
    }
}

/// Why an armed ticket wait cannot fire now: this Mac's runner, or the
/// paired host or its runner, not answering.
fn silent_chips(ui: &mut Ui, row: &BoardItem) {
    let p = theme::palette(ui);
    if row.runner_down {
        ui.label(
            RichText::new("runner not answering")
                .color(p.accent_2_text)
                .strong(),
        )
        .on_hover_text("The wait cannot fire until Dispatch's runner answers");
    }
    if let Some(chip) = row.host_chip {
        ui.label(RichText::new(chip).color(p.accent_2_text).strong())
            .on_hover_text("The wait cannot fire until the paired host and its runner answer");
    }
}

/// An item's body: plain, or, when it names a file, as Markdown with the
/// file a link (a set holder opens it with `OpenFileLink`, a session
/// view with `OpenSessionFileLink`). The `has_links` probe is only
/// for the linkless body, which keeps `meta_text` styling that
/// `card_prose`'s plain-Markdown fallback would lose.
fn item_body(cx: &mut DrawCtx<'_>, ui: &mut Ui, holder: PaneHolder, agent: &str, body: &str) {
    let from = PinTarget::StandingItems(agent.to_owned());
    if super::card_links::has_links(cx, &from, body) {
        super::card_links::card_prose(cx, ui, holder, &from, body);
    } else {
        ui.label(theme::meta_text(ui, body));
    }
}

fn item_row(cx: &mut DrawCtx<'_>, ui: &mut Ui, holder: PaneHolder, agent: &str, row: &BoardItem) {
    let p = theme::palette(ui);
    let open = title_line(cx, ui, agent, row);
    if !row.body.is_empty() {
        item_body(cx, ui, holder, agent, &row.body);
    }
    if open {
        row_fold(cx, ui, holder, agent, row);
    }
    if let Some(words) = &row.answer {
        ui.label(
            theme::meta_text(ui, format!("answered \"{words}\", not yet carried out"))
                .color(p.accent_text),
        );
        return;
    }
    if let Some(line) = &row.fired {
        ui.label(theme::meta_text(ui, line));
        if let Some(delivery) = row.delivery {
            ui.label(theme::meta_text(ui, delivery).color(p.accent_text));
        }
        return;
    }
    match row.state {
        ItemState::NeedsAnswer | ItemState::OwnerTodo => {
            if row.state == ItemState::OwnerTodo {
                ui.label(theme::meta_text(ui, "for you to do"));
            }
            let staged_key = (agent.to_owned(), row.key.clone());
            ui.horizontal_wrapped(|ui| {
                for option in &row.options {
                    let label = if option.recommended {
                        format!("{} (recommended)", option.word)
                    } else {
                        option.word.clone()
                    };
                    let chosen = cx.state.item_staged.get(&staged_key) == Some(&option.word);
                    let button =
                        ui.add_enabled(option.disabled.is_none(), choice_button(p, chosen, &label));
                    let button = match option.disabled {
                        Some(why) => button.on_disabled_hover_text(format!(
                            "{why}; type \"{}\" in its pane instead",
                            crate::core::items::typed_answer(&row.key, &option.word)
                        )),
                        None if !option.consequence.is_empty() => {
                            button.on_hover_text(&option.consequence)
                        }
                        None => button,
                    };
                    // A tap chooses; a tap on the chosen option takes it back.
                    if button.clicked() {
                        choose(cx, &staged_key, &option.word, chosen);
                    }
                }
                if let Some(other) = row.other {
                    other_button(cx, ui, &staged_key, other.disabled);
                }
            });
            if let Some(option) = row.options.iter().find(|option| {
                cx.state.item_staged.get(&staged_key) == Some(&option.word)
                    && !option.consequence.is_empty()
            }) {
                ui.label(theme::meta_text(ui, &option.consequence).color(p.accent_text));
            }
            if row.other.is_some()
                && cx.state.item_staged.get(&staged_key).map(String::as_str) == Some(OWN_CHOICE)
            {
                own_input(cx, ui, agent, &row.key);
            }
        }
        ItemState::Waiting => {
            let mut on = Vec::new();
            if let Some(due) = row.due_at {
                on.push(format!("until {}", local_time(due)));
            }
            if let Some(ticket) = &row.ticket {
                on.push(format!("on {ticket}"));
            }
            if let Some(event) = &row.event {
                on.push(format!("on {event} (a note; does not fire)"));
            }
            ui.horizontal_wrapped(|ui| {
                if row.due {
                    ui.label(RichText::new("due").color(p.accent_2_text).strong());
                }
                if let Some(delivery) = row.due_delivery {
                    ui.label(theme::meta_text(ui, delivery).color(p.accent_text));
                }
                ui.label(theme::meta_text(ui, on.join(" or ")));
                silent_chips(ui, row);
            });
            if let Some(then) = &row.then {
                ui.label(theme::meta_text(ui, format!("then: {then}")));
            }
        }
        ItemState::Done | ItemState::Dropped => {}
    }
}

/// A tap on a row's choice: chooses it, or takes back the chosen one.
fn choose(cx: &mut DrawCtx<'_>, staged_key: &(String, String), word: &str, chosen: bool) {
    if chosen {
        cx.state.item_staged.remove(staged_key);
    } else {
        cx.state
            .item_staged
            .insert(staged_key.clone(), word.to_owned());
    }
}

/// The one-line answer under a row whose "other" is chosen. Its id is
/// salted by agent and key, so focus stays with it when rows move.
fn own_input(cx: &mut DrawCtx<'_>, ui: &mut Ui, agent: &str, key: &str) {
    let label = ui
        .add(egui::Label::new(
            RichText::new(format!("{} in your words", items::normal_key(key))).size(0.1),
        ))
        .id;
    let id = ui.scope_id().with(("items-own", agent, key));
    let draft = cx
        .state
        .item_own
        .entry((agent.to_owned(), key.to_owned()))
        .or_default();
    ui.add(
        egui::TextEdit::singleline(draft)
            .id(id)
            .char_limit(items::OWN_MAX)
            .hint_text("Your answer")
            .desired_width(f32::INFINITY),
    )
    .labelled_by(label);
}
