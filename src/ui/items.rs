//! A standing agent's items card on a working set: what needs the owner,
//! what is answered and not yet carried out, what waits on a time, an
//! event or a ticket, and how many closed today. Drawing only: the
//! groups, the due flags, a to-do's `done` option and the reason an
//! option cannot be tapped come from `AppCore::item_board`, and so do a
//! ticket wait's state and the line it fired with. A tap stages an
//! option, a draft kept in `UiState`; Send hands every staged answer to
//! the core at once.

use std::time::SystemTime;

use egui::{Button, RichText, Sense, Ui, vec2};

use super::{DrawCtx, theme};
use crate::core::items::{BoardItem, ItemState};
use crate::core::{AppAction, PinTarget, SetId};

/// Room kept under the scrolling list for the card's footer row.
const FOOTER_HEIGHT: f32 = 34.0;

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
    let p = theme::palette(ui);
    let target = PinTarget::StandingItems(agent.to_owned());
    let present = cx.core.standing_items(agent).is_some();
    let board = cx.core.item_board(agent, SystemTime::now(), day_start());
    let staged = board.staged_answers(agent, &mut cx.state.item_staged);
    theme::surface(ui)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            theme::kicker(ui, "Items", p.n600);
            let title = ui
                .add(
                    egui::Label::new(RichText::new(agent).text_style(theme::card_title()))
                        .truncate()
                        .sense(Sense::click()),
                )
                .on_hover_text("Right-click for the working sets");
            title.context_menu(|ui| {
                if super::working_set::set_menu(cx, ui, &target) {
                    ui.close();
                }
            });
            let body_height = (ui.available_height() - FOOTER_HEIGHT).max(MIN_BODY_HEIGHT);
            egui::ScrollArea::vertical()
                .id_salt(("items-card", agent))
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
                    group(cx, ui, agent, "Needs you", &board.needs_you);
                    group(cx, ui, agent, "Answered", &board.answered);
                    group(cx, ui, agent, "Waiting", &board.waiting);
                    if board.held {
                        ui.add_space(4.0);
                        ui.label(
                            theme::meta_text(
                                ui,
                                "Answers recorded; sent when the agent is between turns.",
                            )
                            .color(p.accent_text),
                        );
                    }
                    ui.add_space(8.0);
                    theme::kicker(ui, &format!("Done today {}", board.done_today), p.n600);
                });
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.horizontal(|ui| {
                    super::action_spacing(ui);
                    let label = match staged.answers.len() {
                        1 => "Send 1 answer".to_owned(),
                        n => format!("Send {n} answers"),
                    };
                    let line = crate::core::items::typed_batch(&staged.answers);
                    let enabled = !staged.answers.is_empty() && staged.blocked.is_none();
                    let send = ui
                        .add_enabled_ui(enabled, |ui| theme::primary(ui, &label))
                        .inner;
                    let send = match &staged.blocked {
                        _ if staged.answers.is_empty() => {
                            send.on_disabled_hover_text("Choose an option on an item first")
                        }
                        Some((key, why)) => {
                            send.on_disabled_hover_text(format!("{key} cannot be sent: {why}"))
                        }
                        None => send.on_hover_text(format!("Records them and types \"{line}\"")),
                    };
                    if send.clicked() {
                        cx.dispatch(AppAction::ItemsSend {
                            agent: agent.to_owned(),
                            answers: staged.answers,
                        });
                    }
                    if theme::ghost_muted(ui, "Take off")
                        .on_hover_text("Take it off the working set")
                        .clicked()
                    {
                        cx.dispatch(AppAction::RemoveFromWorkingSet {
                            set,
                            target: target.clone(),
                        });
                    }
                });
            });
        });
}

/// One group's heading with its count, then its rows; nothing when empty.
fn group(cx: &mut DrawCtx<'_>, ui: &mut Ui, agent: &str, name: &str, rows: &[BoardItem]) {
    if rows.is_empty() {
        return;
    }
    let p = theme::palette(ui);
    ui.add_space(8.0);
    theme::kicker(ui, &format!("{name} {}", rows.len()), p.n600);
    for row in rows {
        item_row(cx, ui, agent, row);
    }
}

fn item_row(cx: &mut DrawCtx<'_>, ui: &mut Ui, agent: &str, row: &BoardItem) {
    let p = theme::palette(ui);
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(theme::strong_text(&row.key));
        ui.label(&row.title);
    });
    if !row.body.is_empty() {
        ui.label(theme::meta_text(ui, &row.body));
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
                    let button = ui.add_enabled(
                        option.disabled.is_none(),
                        Button::selectable(chosen, label)
                            .stroke(p.hairline())
                            .corner_radius(2),
                    );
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
                        if chosen {
                            cx.state.item_staged.remove(&staged_key);
                        } else {
                            cx.state
                                .item_staged
                                .insert(staged_key.clone(), option.word.clone());
                        }
                    }
                }
            });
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
                ui.label(theme::meta_text(ui, on.join(" or ")));
                if row.runner_down {
                    ui.label(
                        RichText::new("runner not answering")
                            .color(p.accent_2_text)
                            .strong(),
                    )
                    .on_hover_text("The wait cannot fire until Dispatch's runner answers");
                }
            });
            if let Some(then) = &row.then {
                ui.label(theme::meta_text(ui, format!("then: {then}")));
            }
        }
        ItemState::Done | ItemState::Dropped => {}
    }
}
