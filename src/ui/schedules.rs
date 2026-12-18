//! One local board for scheduled messages across standing agents.
use std::fmt::Write as _;

use chrono::{Datelike, Local, NaiveDateTime, Weekday};
use egui::{Context, Ui};
use uuid::Uuid;

use super::{DrawCtx, theme};
use crate::core::schedules::{Change, Repeat, Schedule, State, valid_message};
use crate::core::{AppAction, RecordId};

const FORMAT: &str = "%Y-%m-%d %H:%M";

#[derive(Default)]
pub(super) struct Board {
    draft: Option<Draft>,
    deleting: Option<Uuid>,
}

struct Draft {
    agent: RecordId,
    key: Option<Uuid>,
    message: String,
    start: String,
    repeat: Repeat,
}

pub(super) fn show(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(mut board) = cx.state.schedules.take() else {
        return;
    };
    let mut open = true;
    let now = Local::now().naive_local();
    let modal = egui::Modal::new(egui::Id::unique("scheduled-messages"))
        .frame(egui::Frame::window(&ctx.style_of(ctx.theme())))
        .show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(235.0, 640.0));
            ui.horizontal_wrapped(|ui| {
                ui.heading("Scheduled messages");
                if theme::ghost(ui, "Close").clicked() {
                    open = false;
                }
            });
            ui.label(theme::meta_text(
                ui,
                concat!(
                    "Local time · Sends when Switchboard is open and the agent is ready. ",
                    "Missed repeats send once."
                ),
            ));
            ui.add_space(10.0);
            // Reserve room for the editor even when the list is empty.
            let height = (ctx.content_rect().height() - 180.0).clamp(150.0, 420.0);
            egui::ScrollArea::vertical()
                .min_scrolled_height(height)
                .max_height(height)
                .auto_shrink(false)
                .show(ui, |ui| {
                    if cx.core.read_only() {
                        ui.label("Read-only workspace");
                    }
                    ui.add_enabled_ui(!cx.core.read_only(), |ui| {
                        if let Some(draft) = &mut board.draft {
                            if editor(cx, ui, draft, now) {
                                board.draft = None;
                            }
                        } else {
                            list(cx, ui, &mut board, now);
                        }
                    });
                });
        });
    // Keep an unfinished message when the owner clicks outside the editor.
    if open && (board.draft.is_some() || !modal.should_close()) {
        cx.state.schedules = Some(board);
    }
}

fn list(cx: &mut DrawCtx<'_>, ui: &mut Ui, board: &mut Board, now: NaiveDateTime) {
    let core = cx.core;
    let agents: Vec<_> = core
        .all_sessions_sorted()
        .into_iter()
        .filter(|s| s.standing.is_some())
        .collect();
    let Some(first) = agents.first() else {
        ui.label("Create a standing agent from the sidebar to schedule your first message.");
        return;
    };
    if theme::primary(ui, "New schedule").clicked() {
        board.deleting = None;
        board.draft = Some(Draft {
            agent: agents
                .iter()
                .find(|s| core.view() == crate::core::View::Session(s.id))
                .unwrap_or(first)
                .id,
            key: None,
            message: String::new(),
            start: (now + chrono::Duration::hours(1))
                .format(FORMAT)
                .to_string(),
            repeat: Repeat::Once,
        });
    }
    let mut rows: Vec<_> = agents
        .iter()
        .flat_map(|s| {
            s.standing
                .iter()
                .flat_map(|a| &a.schedules)
                .map(move |t| (*s, t))
        })
        .collect();
    rows.sort_by_key(|(_, t)| {
        (
            matches!(t.state, State::Sent),
            matches!(t.state, State::Paused),
            t.due,
        )
    });
    if rows.is_empty() {
        ui.add_space(12.);
        ui.label("No scheduled messages yet.");
        ui.label(theme::meta_text(
            ui,
            "Try a weekday briefing or a one-time follow-up after a release.",
        ));
    }
    for (s, task) in rows {
        ui.add_space(8.);
        ui.push_id(task.key, |ui| {
            theme::item_card(ui).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let pending = core.schedule_in_flight(task.key);
                let status = match task.state {
                    State::Active if task.due <= now => "Waiting for agent",
                    State::Active => "Upcoming",
                    State::Paused => "Paused",
                    State::Sent => "Sent",
                    State::Failed => "Failed · Check chat before retrying",
                    State::Sending(_) if pending => "Sending",
                    State::Sending(_) => "Unconfirmed · Check chat before retrying",
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::strong_text(&s.name));
                    theme::kicker(ui, status, theme::palette(ui).accent_text);
                });
                ui.label(&task.message);
                let mut detail = task.repeat.label().to_owned();
                if task.state != State::Sent {
                    let _ = write!(detail, " · Due {}", task.due.format(FORMAT));
                }
                if let Some(last) = task.last_sent {
                    let _ = write!(detail, " · Last sent {}", last.format(FORMAT));
                }
                ui.label(theme::meta_text(ui, detail));
                if !pending {
                    controls(cx, ui, board, s.id, task);
                }
            })
        });
    }
}

fn controls(cx: &mut DrawCtx<'_>, ui: &mut Ui, board: &mut Board, id: RecordId, t: &Schedule) {
    let k = t.key;
    ui.horizontal_wrapped(|ui| {
        if board.deleting == Some(k) {
            ui.label("Delete this schedule?");
            if theme::secondary(ui, "Confirm delete").clicked() {
                cx.dispatch(AppAction::Schedule(id, Change::Delete(k)));
                board.deleting = None;
            }
            if theme::ghost(ui, "Cancel").clicked() {
                board.deleting = None;
            }
            return;
        }
        let toggle = match t.state {
            State::Active => Some(("Pause", Change::Pause(k))),
            State::Paused => Some(("Resume", Change::Resume(k))),
            State::Failed | State::Sending(_) => Some(("Retry", Change::Resume(k))),
            State::Sent => None,
        };
        if let Some((label, change)) = toggle
            && theme::ghost(ui, label).clicked()
        {
            cx.dispatch(AppAction::Schedule(id, change));
        }
        if theme::ghost(
            ui,
            if t.state == State::Sent {
                "Reschedule"
            } else {
                "Edit"
            },
        )
        .clicked()
        {
            board.draft = Some(Draft {
                agent: id,
                key: Some(k),
                message: t.message.clone(),
                start: t.due.format(FORMAT).to_string(),
                repeat: t.repeat,
            });
        }
        if theme::ghost_muted(ui, "Delete").clicked() {
            board.deleting = Some(k);
        }
    });
}

fn editor(cx: &mut DrawCtx<'_>, ui: &mut Ui, d: &mut Draft, now: NaiveDateTime) -> bool {
    let core = cx.core;
    ui.label(theme::strong_text("Standing agent"));
    ui.horizontal_wrapped(|ui| {
        for s in core
            .all_sessions_sorted()
            .iter()
            .filter(|s| s.standing.is_some())
        {
            if (d.key.is_none() || d.agent == s.id)
                && theme::tab(ui, &s.name, s.id == d.agent).clicked()
            {
                d.agent = s.id;
            }
        }
    });
    let label = ui.label(theme::strong_text("Message"));
    ui.add(
        egui::TextEdit::multiline(&mut d.message)
            .desired_rows(4)
            .desired_width(f32::INFINITY)
            .hint_text("Summarize open decisions and flag anything overdue."),
    )
    .labelled_by(label.id);
    timing(ui, d, now);
    let start = NaiveDateTime::parse_from_str(d.start.trim(), FORMAT).ok();
    let error = match start {
        None => Some("Enter a date and 24-hour time."),
        Some(t) if t <= now => Some("Choose a future time."),
        Some(t)
            if d.repeat == Repeat::Weekdays
                && matches!(t.weekday(), Weekday::Sat | Weekday::Sun) =>
        {
            Some("Choose a weekday for the first send.")
        }
        _ if d.message.trim().is_empty() => Some("Enter a message to send."),
        _ if !valid_message(&d.message) => Some("Enter a message without control characters."),
        _ => None,
    };
    let preview = start.map(|t| {
        format!(
            "{} · {} local time",
            d.repeat.label(),
            t.format("%a, %b %-d at %H:%M")
        )
    });
    ui.label(theme::meta_text(
        ui,
        error.or(preview.as_deref()).unwrap_or_default(),
    ));
    ui.add_space(8.);
    ui.horizontal(|ui| {
        if ui
            .add_enabled_ui(error.is_none(), |ui| theme::primary(ui, "Save schedule"))
            .inner
            .clicked()
            && let Some(due) = start
        {
            cx.dispatch(AppAction::Schedule(
                d.agent,
                Change::Save {
                    key: d.key,
                    message: d.message.clone(),
                    due,
                    repeat: d.repeat,
                },
            ));
            return true;
        }
        theme::ghost(ui, "Cancel").clicked()
    })
    .inner
}

fn timing(ui: &mut Ui, d: &mut Draft, now: NaiveDateTime) {
    let label = ui.label(theme::strong_text("First send (YYYY-MM-DD HH:MM)"));
    ui.horizontal_wrapped(|ui| {
        ui.add(egui::TextEdit::singleline(&mut d.start).desired_width(165.0))
            .labelled_by(label.id);
        let tomorrow = now
            .date()
            .succ_opt()
            .and_then(|date| date.and_hms_opt(9, 0, 0));
        if theme::ghost(ui, "In 15 minutes").clicked() {
            d.start = (now + chrono::Duration::minutes(15))
                .format(FORMAT)
                .to_string();
        }
        if theme::ghost(ui, "Tomorrow at 09:00").clicked()
            && let Some(t) = tomorrow
        {
            d.start = t.format(FORMAT).to_string();
        }
    });
    ui.horizontal_wrapped(|ui| {
        for r in [
            Repeat::Once,
            Repeat::Hourly,
            Repeat::Daily,
            Repeat::Weekdays,
            Repeat::Weekly,
        ] {
            if theme::tab(ui, r.label(), d.repeat == r).clicked() {
                d.repeat = r;
            }
        }
    });
}
