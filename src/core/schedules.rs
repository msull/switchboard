//! Scheduled messages use the host's local calendar. The shell supplies
//! local time, including changes of offset. A skipped minute becomes due
//! on the next poll and a repeated minute never fires twice.
use std::time::SystemTime;

use chrono::{Datelike, Days, NaiveDateTime, Weekday};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::action::{AppCore, Clock, Effect, Out, within_typed_hold};
use super::{AgentKind, CardState, ProjectId, RecordId, SessionKind};

/// The std-only hook recognizes this same marker. Include the response
/// rule in the prompt so already running agents also know what to do.
pub const WAKE_PREFIX: &str = "Switchboard scheduled wake:";

#[must_use]
pub fn is_scheduled_wake(text: &str) -> bool {
    text.trim_start().starts_with(WAKE_PREFIX)
}

#[must_use]
pub fn wake_prompt(message: &str) -> String {
    let silent = super::standing::SILENT_REPLY;
    format!(
        "{WAKE_PREFIX} Report changes, failures and decisions. If there is nothing to report, reply only {silent}. Task: {message}"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Repeat {
    Once,
    Hourly,
    Daily,
    Weekdays,
    Weekly,
}

impl Repeat {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Once => "Once",
            Self::Hourly => "Hourly",
            Self::Daily => "Daily",
            Self::Weekdays => "Weekdays",
            Self::Weekly => "Weekly",
        }
    }

    /// Jump directly to the first future occurrence on the original
    /// cadence, even when the app has been closed for months.
    #[must_use]
    pub fn after(self, due: NaiveDateTime, now: NaiveDateTime) -> Option<NaiveDateTime> {
        let elapsed = now - due;
        if elapsed < chrono::Duration::zero() {
            return Some(due);
        }
        let interval = match self {
            Self::Once => return None,
            Self::Hourly => 1,
            Self::Daily | Self::Weekdays => 24,
            Self::Weekly => 168,
        };
        let hours = (elapsed.num_hours() / interval + 1) * interval;
        let mut next = due.checked_add_signed(chrono::Duration::hours(hours))?;
        if self == Self::Weekdays {
            while matches!(next.weekday(), Weekday::Sat | Weekday::Sun) {
                next = next.checked_add_days(Days::new(1))?;
            }
        }
        Some(next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Active,
    Paused,
    Sent,
    Failed,
    /// Persisted before queuing the write. On restart require the owner
    /// to check the chat before retrying an ambiguous delivery.
    Sending(NaiveDateTime),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub key: Uuid,
    pub message: String,
    pub due: NaiveDateTime,
    pub repeat: Repeat,
    pub state: State,
    pub last_sent: Option<NaiveDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Save {
        key: Option<Uuid>,
        message: String,
        due: NaiveDateTime,
        repeat: Repeat,
    },
    Pause(Uuid),
    Resume(Uuid),
    Delete(Uuid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    Blocked,
    Failed,
}

#[derive(Debug)]
pub(super) struct Delivery {
    project: ProjectId,
    pub(super) id: RecordId,
    key: Uuid,
    queued: bool,
}

#[must_use]
pub fn valid_message(message: &str) -> bool {
    !message.trim().is_empty() && !message.chars().any(|c| c.is_control() && c != '\n')
}

impl AppCore {
    #[must_use]
    pub fn schedule_in_flight(&self, key: Uuid) -> bool {
        self.scheduled_writes.iter().any(|w| w.key == key)
    }

    pub(super) fn change_schedule(&mut self, id: RecordId, change: Change, out: &mut Out) {
        if self.read_only {
            return;
        }
        let key = match &change {
            Change::Save {
                key,
                message,
                due,
                repeat,
            } => {
                if !valid_message(message)
                    || (*repeat == Repeat::Weekdays
                        && matches!(due.weekday(), Weekday::Sat | Weekday::Sun))
                {
                    self.error("Enter a valid scheduled message and start date.");
                    return;
                }
                *key
            }
            Change::Pause(k) | Change::Resume(k) | Change::Delete(k) => Some(*k),
        };
        if key.is_some_and(|k| self.schedule_in_flight(k)) {
            return;
        }
        let Some(record) = self.session_mut(id) else {
            return;
        };
        let Some(agent) = record.standing.as_mut() else {
            return;
        };
        let tasks = &mut agent.schedules;
        if let Some(key) = key {
            let Some(index) = tasks.iter().position(|t| t.key == key) else {
                return;
            };
            let task = &mut tasks[index];
            match change {
                Change::Delete(_) => {
                    tasks.remove(index);
                }
                Change::Pause(_) if task.state == State::Active => task.state = State::Paused,
                Change::Resume(_) if task.state != State::Sent => task.state = State::Active,
                Change::Save {
                    message,
                    due,
                    repeat,
                    ..
                } => {
                    task.message = message;
                    task.due = due;
                    task.repeat = repeat;
                    if task.state != State::Paused {
                        task.state = State::Active;
                    }
                }
                _ => return,
            }
        } else if let Change::Save {
            message,
            due,
            repeat,
            ..
        } = change
        {
            tasks.push(Schedule {
                key: Uuid::new_v4(),
                message,
                due,
                repeat,
                state: State::Active,
                last_sent: None,
            });
        }
        out.touch(record.project);
    }

    /// Whether an unattended line may be typed to `id` now: a scheduled
    /// message, or a Codex agent's due line.
    pub(super) fn schedule_ready(&self, id: RecordId, now: SystemTime) -> bool {
        let Some(s) = self.session(id) else {
            return false;
        };
        if self.host_restarting()
            || !self.is_running(id)
            || self.at_trust_prompt(id)
            || self.at_auto_mode_dialog(id)
            || s.asking.is_some()
            || s.waiting_on.is_some()
            || s.standing.as_ref().is_none_or(|a| a.brief_pending)
            || self.held_items.iter().any(|(r, _)| *r == id)
            || self.answer_typed.contains(&id)
            || self
                .typed
                .iter()
                .any(|(r, t, _)| *r == id && within_typed_hold(now, *t))
        {
            return false;
        }
        match s.kind {
            SessionKind::Agent(AgentKind::ClaudeCode) => self.ready_for_prompt(id, now).is_ok(),
            SessionKind::Agent(AgentKind::Codex) => self.card_state(id) == CardState::Idle,
            _ => false,
        }
    }

    /// Claim each idle agent's oldest due message; `skip` are the agents
    /// a due item just fired for, whose line goes first.
    pub(super) fn check_schedules(
        &mut self,
        local: NaiveDateTime,
        skip: &[RecordId],
        now: Clock,
        out: &mut Out,
    ) {
        if self.read_only {
            return;
        }
        let due: Vec<_> = self
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .filter_map(|s| {
                let task = s
                    .standing
                    .as_ref()?
                    .schedules
                    .iter()
                    .filter(|t| {
                        t.state == State::Active && t.due <= local && valid_message(&t.message)
                    })
                    .min_by_key(|t| t.due)?;
                (!skip.contains(&s.id)
                    && !self.scheduled_writes.iter().any(|w| w.id == s.id)
                    && self.schedule_ready(s.id, now.wall))
                .then_some((s.project, s.id, task.key))
            })
            .collect();
        for (project, id, key) in due {
            self.scheduled_writes.push(Delivery {
                project,
                id,
                key,
                queued: false,
            });
            self.edit_session(id, out, |s| {
                if let Some(t) = s
                    .standing
                    .as_mut()
                    .and_then(|a| a.schedules.iter_mut().find(|t| t.key == key))
                {
                    t.state = State::Sending(local);
                }
            });
        }
    }

    /// Workspace saves are synchronous. Only their successful return
    /// releases the claimed messages to the asynchronous pane writer.
    pub(super) fn release_schedules(
        &mut self,
        project: ProjectId,
        saved: bool,
        now: Clock,
        out: &mut Out,
    ) {
        let pending: Vec<_> = self
            .scheduled_writes
            .iter_mut()
            .filter(|w| w.project == project && !w.queued)
            .map(|w| {
                w.queued = true;
                (w.id, w.key)
            })
            .collect();
        for (id, key) in pending {
            if !saved {
                self.schedule_result(id, key, Outcome::Failed, out);
                continue;
            }
            if let Some(s) = self.session(id)
                && let SessionKind::Agent(agent) = s.kind
                && let Some(task) = s
                    .standing
                    .as_ref()
                    .and_then(|a| a.schedules.iter().find(|t| t.key == key))
                && let Some(host) = self.running_host(id)
                && self.schedule_ready(id, now.wall)
            {
                out.push(Effect::SendScheduled {
                    id,
                    key,
                    host,
                    agent,
                    text: wake_prompt(&task.message),
                });
                if agent == AgentKind::ClaudeCode {
                    self.mark_injected_write(id, now.wall);
                } else {
                    self.mark_typed(id, now.wall, true);
                }
            } else {
                self.schedule_result(id, key, Outcome::Blocked, out);
            }
        }
    }

    pub(super) fn schedule_result(
        &mut self,
        id: RecordId,
        key: Uuid,
        result: Outcome,
        out: &mut Out,
    ) {
        self.scheduled_writes.retain(|w| w.key != key || w.id != id);
        let Some(s) = self.session_mut(id) else {
            return;
        };
        let Some(task) = s
            .standing
            .as_mut()
            .and_then(|a| a.schedules.iter_mut().find(|t| t.key == key))
        else {
            return;
        };
        let State::Sending(at) = task.state else {
            return;
        };
        task.state = match result {
            // The prompt mark set when the write was queued stays, so
            // `schedule_ready` holds this agent for `TYPED_HOLD` and a
            // pane that refuses the write is not claimed, and saved, on
            // every poll.
            Outcome::Blocked => State::Active,
            Outcome::Failed => State::Failed,
            Outcome::Sent => {
                task.last_sent = Some(at);
                if let Some(next) = task.repeat.after(task.due, at) {
                    task.due = next;
                    State::Active
                } else {
                    State::Sent
                }
            }
        };
        out.touch(s.project);
        if result != Outcome::Sent {
            self.injected_writes.retain(|(r, _)| *r != id);
        }
    }
}
