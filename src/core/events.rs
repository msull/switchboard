//! Hook events -> record activity. Correlation never uses cwd: the
//! record id injected into the pane wins, then the provider's session
//! id. Delivery is append-first and replayed after a crash, so an event
//! no newer than the record's last applied one is ignored rather than
//! applied out of order.

use std::time::SystemTime;

use uuid::Uuid;

use crate::core::action::{AppCore, Clock, Out, within_typed_hold};
use crate::core::model::{Activity, RecordId, ResumeHandle, SessionRecord};
use crate::ports::events::{EventKind, SessionEvent};

impl AppCore {
    pub(super) fn apply_events(&mut self, events: Vec<SessionEvent>, now: Clock, out: &mut Out) {
        for event in events {
            let Some(id) = self.match_event(&event) else {
                continue;
            };
            // Outside the ordering rule of `passed_over`: the
            // `ToolFinished` of its own log line has just set
            // `last_event_at` to this `at`, and parallel helpers append
            // out of order. The receipt says which lines, so a replay
            // marks nothing twice.
            if let EventKind::OwedShown { receipt } = &event.kind {
                self.owed_shown(id, &event, receipt, out);
            } else {
                self.apply_event(id, event, now, out);
            }
        }
    }

    /// Mark a send to `id` as not the owner's, so the prompt it becomes
    /// leaves the session's ask standing. Only an asking session with a
    /// running pane is marked: nothing reaches a pane that is gone, so
    /// no prompt would consume the mark.
    pub(super) fn mark_relayed(&mut self, id: RecordId) {
        if self.session(id).is_some_and(|s| s.asking.is_some())
            && self.is_running(id)
            && !self.relayed.contains(&id)
        {
            self.relayed.push(id);
        }
    }

    /// Switchboard types ticket and scheduled wakes through the pane.
    /// Their injected echo must release the prompt hold just like a typed one.
    pub(super) fn mark_injected_write(&mut self, id: RecordId, now: SystemTime) {
        self.mark_relayed(id);
        self.mark_typed(id, now, true);
        self.injected_writes.retain(|(r, _)| *r != id);
        self.injected_writes.push((id, now));
    }

    /// Drop `id`'s injected write entry and say whether it was live: typed
    /// within `TYPED_HOLD` of `now`.
    fn take_injected_write(&mut self, id: RecordId, now: SystemTime) -> bool {
        let live = self
            .injected_writes
            .iter()
            .any(|(r, at)| *r == id && within_typed_hold(now, *at));
        self.injected_writes.retain(|(r, _)| *r != id);
        live
    }

    /// The new Claude Code session id an event carries for a pane that
    /// Switchboard started, when it differs from the record's: `/clear`
    /// keeps the process and starts a fresh conversation under a new
    /// id, and the record must follow it or keep reading (and resuming)
    /// the old one. Only an event tied to the pane by record id counts;
    /// a provider id alone could be another process in the same cwd.
    /// `passed_over` has already dropped a replaced id's events, all but
    /// the `source=resume` `SessionStart` of an in-pane `/resume` back
    /// to it, which rebinds here.
    fn rebound_session(
        record_id: RecordId,
        event: &SessionEvent,
        resume: Option<&ResumeHandle>,
    ) -> Option<Uuid> {
        if event.record_id != Some(record_id) {
            return None;
        }
        let new = Uuid::parse_str(event.provider_session_id.as_deref()?).ok()?;
        match resume {
            Some(ResumeHandle::ClaudeCode { session_id, .. }) if *session_id != new => Some(new),
            _ => None,
        }
    }

    /// An event the record has moved past: no newer than the last one
    /// applied (a replay), or from a replaced conversation.
    fn passed_over(record: &SessionRecord, event: &SessionEvent) -> bool {
        record.last_event_at.is_some_and(|last| event.at <= last)
            || Self::from_replaced(record, event)
    }

    /// An event from a conversation a launch, a discard or its undo took
    /// the record off. That one's dying process still reports, before or
    /// after the new one starts: its end would end the new session and
    /// its id would pull the record back. Only an in-pane `/resume` to it
    /// is heard (`docs/design.md`, "Following /clear").
    pub(super) fn from_replaced(record: &SessionRecord, event: &SessionEvent) -> bool {
        let Some(id) = event
            .provider_session_id
            .as_deref()
            .and_then(|p| Uuid::parse_str(p).ok())
        else {
            return false;
        };
        let resumed =
            event.kind == EventKind::SessionStart && event.source.as_deref() == Some("resume");
        record.replaced.contains(&id) && !resumed
    }

    fn match_event(&self, event: &SessionEvent) -> Option<RecordId> {
        if let Some(id) = event.record_id
            && self.session(id).is_some()
        {
            return Some(id);
        }
        let provider = event.provider_session_id.as_deref()?;
        self.workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| {
                s.resume
                    .as_ref()
                    .is_some_and(|h| h.provider_id() == provider)
            })
            .map(|s| s.id)
    }

    /// The activity moved, so the marks that stood for the turn before
    /// it no longer apply.
    fn turn_moved(&mut self, id: RecordId) {
        self.started.retain(|r| *r != id);
        self.answer_typed.retain(|r| *r != id);
    }

    /// Claude Code compacts a long conversation left idle on its own and
    /// says so with a `SessionStart` of source `compact` and no `Stop`
    /// after, since no turn runs. Taken as a start it would leave the
    /// record `Working` on disk, and after a relaunch, with `started`
    /// empty, the session would read busy until its next hook. On a
    /// record already `Idle` it changes nothing.
    fn idle_compaction(record: &SessionRecord, event: &SessionEvent) -> bool {
        event.kind == EventKind::SessionStart
            && event.source.as_deref() == Some("compact")
            && record.activity == Activity::Idle
    }

    #[allow(clippy::too_many_lines)] // every mark one event moves, in the order it moves them
    fn apply_event(&mut self, id: RecordId, event: SessionEvent, now: Clock, out: &mut Out) {
        let Some(record) = self.session(id) else {
            return;
        };
        if Self::passed_over(record, &event) {
            return;
        }
        let idle_compaction = Self::idle_compaction(record, &event);
        let change = (!idle_compaction).then(|| interpret(&event.kind)).flatten();
        // Read before this event replaces it: it says whether a turn was
        // open when the prompt came. A `SessionStart` sets `Working`
        // without opening one.
        let turn_open = record.activity == Activity::Working && !self.started.contains(&id);
        let pending = record
            .asking
            .as_ref()
            .filter(|a| a.at < event.at)
            .and_then(|a| a.answer.clone());
        let name = record.name.clone();
        // Read before an event rebinds the record's session id.
        let brief = self.brief_due(id, &event);
        if let Some(new) = Self::rebound_session(id, &event, record.resume.as_ref()) {
            // Not `replace_resume`: the process moved in its own pane, so
            // the id it left must stay unlisted. Listing it would treat
            // its events like a replaced process's and ignore them.
            self.edit_session(id, out, |s| {
                s.resume = Some(ResumeHandle::ClaudeCode {
                    session_id: new,
                    transcript: event.transcript_path.clone(),
                });
                // The cut conversation is gone from the process too.
                s.discard = None;
                // A `/resume` back to a replaced one is heard from again.
                s.replaced.retain(|r| *r != new);
            });
            self.info_about(
                id,
                format!("{name} started a new conversation; the old one stays on disk"),
                now,
            );
        }
        if matches!(event.kind, EventKind::SessionEnded { .. }) {
            self.carry_dismissals(id, event.at, out);
        }
        // A hook ran, so Claude is past its own prompts.
        self.prompted.retain(|r| *r != id);
        // An event that leaves the activity alone leaves the `Working`
        // the `SessionStart` set, so the mark must stay with it.
        if change.is_some() {
            self.turn_moved(id);
        }
        if event.kind == EventKind::SessionStart && !turn_open && !idle_compaction {
            self.started.push(id);
        }
        // Only the owner answers a question: a notification, a
        // reminder, a subagent's hand-back or a fired wakeup arrives as
        // `PromptInjected`, a prompt typed while a turn is open is a
        // reminder the helper could not tell apart, and a tool's
        // `session.send` is marked when it is sent.
        let typed = event.kind == EventKind::PromptSubmitted;
        let injected = event.kind == EventKind::PromptInjected;
        // A Switchboard wake arrives as injected, so its echo clears
        // the marks it set itself; never the owner's keys.
        let injected_write = (typed || injected) && self.take_injected_write(id, now.wall);
        if injected_write && injected {
            self.relayed.retain(|r| *r != id);
            self.typed.retain(|(r, _, prompt)| !(*r == id && *prompt));
        }
        let relayed = typed && self.relayed.contains(&id);
        // A submitted prompt took whatever the input box held.
        if typed {
            self.typed.retain(|(r, ..)| *r != id);
        }
        if relayed {
            self.relayed.retain(|r| *r != id);
        }
        let answers = typed && !relayed && !turn_open;
        // The typed reply wins over an answer left on the card; sending
        // that after it would be a second, stale reply.
        let dropped = pending.filter(|_| answers);
        let stopped = matches!(event.kind, EventKind::Stopped { .. });
        self.track_silence(id, &event, turn_open, out);
        self.edit_session(id, out, |s| {
            s.last_event_at = Some(event.at);
            s.last_seen = s.last_seen.max(event.at);
            match &event.kind {
                EventKind::Stopped { pending, .. } => {
                    s.last_stop_at = Some(event.at);
                    s.pending_at_stop.clone_from(pending);
                }
                EventKind::SessionStart if idle_compaction => {}
                EventKind::SessionStart
                | EventKind::StopFailed { .. }
                | EventKind::SessionEnded { .. } => s.pending_at_stop = None,
                // Injected prompts are notifications and wakeups, which
                // arrive whether or not the round's ask was taken.
                EventKind::PromptSubmitted => s.last_prompt_at = Some(event.at),
                _ => {}
            }
            if let Some((activity, reason)) = change {
                s.activity = activity;
                s.activity_reason = reason;
            }
            // A prompt older than the ask started the turn that asked it.
            if answers && s.asking.as_ref().is_some_and(|a| a.at < event.at) {
                s.asking = None;
            }
            if event.kind == EventKind::SessionStart
                && let Some(path) = event.transcript_path
                && let Some(handle) = &mut s.resume
                && handle.transcript().is_none()
            {
                match handle {
                    ResumeHandle::ClaudeCode { transcript, .. }
                    | ResumeHandle::Codex { transcript, .. } => *transcript = Some(path),
                }
            }
        });
        if let Some(answer) = dropped {
            self.info_about(
                id,
                format!("{name}: your prompt replaced the answer \"{answer}\", which was not sent"),
                now,
            );
        }
        if stopped {
            self.deliver_at_stop(id, now.wall, out);
        }
        if brief {
            self.release_brief(id, false, out);
        }
        if typed {
            self.brief_confirmed(id, out);
        }
    }

    /// An end is not activity: a session killed after it was dismissed
    /// sends its end later than the stamp, which would bring it straight
    /// back. Dismissals in force just before the end move up to it.
    fn carry_dismissals(&mut self, id: RecordId, at: SystemTime, out: &mut Out) {
        let Some(before) = self.last_active(id) else {
            return;
        };
        self.update_views(out, |v| {
            for d in v.sets.iter_mut().flat_map(|s| &mut s.dismissed) {
                if d.record == id && before <= d.at {
                    d.at = d.at.max(at);
                }
            }
        });
    }
}

/// What an event says the session is doing, with a few words of why
/// when it is waiting; `None` for notifications the card does not care
/// about. Notification kinds are the ones Claude Code sends (see
/// `spikes/03-session-state`); an unknown kind changes nothing.
fn interpret(kind: &EventKind) -> Option<(Activity, Option<String>)> {
    let waiting = |why: &str| Some((Activity::WaitingOnYou, Some(why.to_owned())));
    match kind {
        EventKind::SessionStart
        | EventKind::PromptSubmitted
        | EventKind::PromptInjected
        | EventKind::ToolFinished
        | EventKind::PermissionDenied => Some((Activity::Working, None)),
        EventKind::PermissionRequested { tool } => match tool.as_deref() {
            Some("AskUserQuestion") => waiting("question"),
            Some(tool) => waiting(&format!("permission for {tool}")),
            None => waiting("permission"),
        },
        EventKind::StopFailed { reason } => {
            let why = reason
                .as_deref()
                .map_or_else(|| "failed".to_owned(), |r| r.replace('_', " "));
            waiting(&why)
        }
        EventKind::Stopped { .. } => Some((Activity::Idle, None)),
        EventKind::OwedShown { .. } => None,
        EventKind::SessionEnded { .. } => Some((Activity::Ended, None)),
        EventKind::Notification { kind } => match kind.as_str() {
            "permission_prompt" => waiting("permission"),
            "elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input" => {
                waiting("input requested")
            }
            "quota_auto_resume_stale" | "quota_auto_resume_disabled" => waiting("quota"),
            // An MCP tool's dialog closing hands back to the turn it
            // interrupted; only a `Stop` ends that turn.
            "quota_auto_resume_fired" | "elicitation_complete" | "elicitation_response" => {
                Some((Activity::Working, None))
            }
            "idle_prompt" => Some((Activity::Idle, None)),
            // Anything else, `agent_completed` among them, says nothing
            // about the main turn: a background agent can finish while
            // that turn runs on.
            _ => None,
        },
    }
}
