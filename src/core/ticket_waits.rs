//! Ticket waits: a standing agent's item that waits on a Dispatch
//! ticket on this machine or on a paired host. The wait is kept on the
//! item, checked against the runner's status the app already polls (or,
//! for a paired host, the reads its follow makes, `paired_hosts`), and,
//! when the ticket asks a decision, moves, parks or closes, typed into
//! the agent's session as one line between its turns.
//!
//! The status is state, not history: a stage passed or a gate opened and
//! answered while the app was shut is not reported. A wait fires once
//! and records what fired it, so the agent arms it again for the next
//! gate and the gate already told never fires twice.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use switchboard_control as wire;

use super::action::{AppCore, Clock, Effect, Out};
use super::items::{
    Fired, HistoryKind, Item, ItemState, ItemStore, ItemsThen, TicketWait, TicketWhat, cut,
    one_line,
};
use super::model::{AgentKind, RecordId, SessionKind};
use super::paired_hosts::Refusal;
use crate::ports::dispatch::{DONE_REASON, TicketView};

/// How every event line starts: what typed it, and that the owner did
/// not. The owner did not type it, so the hook reports a prompt that
/// starts this way as injected and the agent's turn on it is a wake,
/// whose silent reply is hidden like a notification's.
pub const EVENT_PREFIX: &str = "Switchboard ticket event, not the owner";

/// Whether a prompt is an event line: after leading whitespace, it
/// starts with `EVENT_PREFIX` and its colon. The transcript reads such a
/// line as a System row on the turn before and as a wake; the hook binary
/// applies the same rule with its own copy of the prefix, which
/// `the_ticket_prefix_matches_the_core` in `src/bin/switchboard-hook.rs`
/// pins to `EVENT_PREFIX`.
#[must_use]
pub fn is_event_line(text: &str) -> bool {
    text.trim_start()
        .strip_prefix(EVENT_PREFIX)
        .is_some_and(|rest| rest.starts_with(':'))
}

/// What every event line says of the wait that fired, before the key:
/// it fires once, so the agent arms it again or closes the item.
const SPENT: &str = "This wait has fired and is no longer armed: arm it again or close";

/// How long no status may answer, while a wait is armed, before the
/// owner is told: a runner restart takes less.
pub const RUNNER_SILENCE: Duration = Duration::from_secs(30);

/// The notice raised once per outage of the runner.
pub const RUNNER_SILENT: &str =
    "Dispatch's runner is not answering; ticket waits cannot fire until it does";

/// The longest a reason from the runner is carried in a line.
const REASON_MAX: usize = 200;

/// The longest any other piece from the runner is carried.
const PIECE_MAX: usize = 80;

/// The characters of a head a line names.
const HEAD_CHARS: usize = 12;

/// A piece of the runner's text as one line: control characters
/// removed, runs of space joined, and cut to `max`.
fn clean(text: &str, max: usize) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cut(
        &spaced.split_whitespace().collect::<Vec<_>>().join(" "),
        max,
    )
}

/// A parked or closed ticket's line: its word and reason.
fn ended_text(id: &str, view: &TicketView) -> String {
    let reason = view.reason.as_deref().map(|r| clean(r, REASON_MAX));
    match (view.state.as_str(), reason) {
        ("closed", Some(r)) if r == DONE_REASON => format!("ticket {id} finished: {r}"),
        (state, Some(r)) if !r.is_empty() => format!("ticket {id} {state}: {r}"),
        (state, _) => format!("ticket {id} {state}"),
    }
}

/// How a line names the wait's ticket: its id, and the host's name
/// when it runs on another host.
fn ticket_label(wait: &TicketWait, on: Option<&str>) -> String {
    let id = clean(&wait.ticket, PIECE_MAX);
    match on {
        Some(host) => format!("{id} on {}", clean(host, PIECE_MAX)),
        None => id,
    }
}

/// Whether `wait` fires on the ticket as `view` shows it, absent when
/// the runner does not list it; `on` names the host for a wait on
/// another one. The mark that records what fired, the
/// event's words, and whether it is what the wait was for. `done` is a
/// close with every stage done and `failed` a park or any other close;
/// the other outcome, and a ticket gone, still end such a wait, which
/// could otherwise stay armed forever. A pending decision fires
/// `decision` whatever the ticket's state, since one asked while it
/// parks or closes holds it there; a park and a close count only once
/// settled, and then win over a stage change.
#[must_use]
pub fn fires(
    wait: &TicketWait,
    view: Option<&TicketView>,
    on: Option<&str>,
) -> Option<(String, String, bool)> {
    let id = ticket_label(wait, on);
    let Some(view) = view else {
        return Some((
            "gone".to_owned(),
            format!("ticket {id} is not in the runner's tickets; the wait ended"),
            !matches!(wait.what, TicketWhat::Done | TicketWhat::Failed),
        ));
    };
    let told = |mark: &str| wait.told.iter().any(|m| m == mark);
    if wait.what == TicketWhat::Decision
        && let Some(d) = view
            .decisions
            .iter()
            .find(|d| d.state == "pending" && !told(&d.id))
    {
        let mut text = format!(
            "ticket {id} asks decision {} ({})",
            clean(&d.id, PIECE_MAX),
            clean(&d.name, PIECE_MAX)
        );
        if let Some(head) = d.head.as_deref().map(|h| clean(h, PIECE_MAX)) {
            let head: String = head.chars().take(HEAD_CHARS).collect();
            if !head.is_empty() {
                let _ = write!(text, " at head {head}");
            }
        }
        return Some((d.id.clone(), text, true));
    }
    let state = view.state.as_str();
    let settled = matches!(state, "parked" | "closed");
    // A settled end says more than the stage it ended at.
    if wait.what == TicketWhat::Stage
        && !settled
        && view.stage != wait.stage
        && let Some(stage) = view.stages.get(view.stage)
    {
        return Some((
            format!("stage-{}", view.stage),
            format!("ticket {id} moved to stage {}", clean(stage, PIECE_MAX)),
            true,
        ));
    }
    let ends = match wait.what {
        TicketWhat::Done => &["closed"][..],
        _ => &["parked", "closed"][..],
    };
    let finished = state == "closed" && view.reason.as_deref() == Some(DONE_REASON);
    let met = match wait.what {
        TicketWhat::Done => finished,
        TicketWhat::Failed => !finished,
        TicketWhat::Decision | TicketWhat::Stage => true,
    };
    (ends.contains(&state) && !told(state)).then(|| (state.to_owned(), ended_text(&id, view), met))
}

/// The line typed into the agent's session for `key`'s event. `next` is
/// handed over only when the event is what the wait was for. It says the
/// wait is spent because an agent told only by its base text took the
/// wait for still armed (`ticket_event_live`).
#[must_use]
pub fn event_line(key: &str, event: &str, what: TicketWhat, met: bool, next: &str) -> String {
    let then = if met {
        format!("Then: {next}")
    } else {
        format!(
            "The wait was for {}, so do not do its next step",
            what.word()
        )
    };
    format!("{EVENT_PREFIX}: {key} {event}. {SPENT} {key}. {then}")
}

/// Drops the end marks a ticket in `state` has left behind, so one
/// brought back can park again.
fn forget_left_ends(told: &mut Vec<String>, state: &str) {
    told.retain(|m| !matches!(m.as_str(), "parked" | "closed") || m == state);
}

/// An open, waiting item's ticket wait whose line is not typed yet.
fn owed(item: &Item) -> Option<&Fired> {
    if item.state != ItemState::Waiting {
        return None;
    }
    let fired = item.waits_on.as_ref()?.ticket.as_ref()?.fired.as_ref()?;
    fired.sent.is_none().then_some(fired)
}

/// An open, waiting item's ticket wait that has not fired.
fn armed(item: &Item) -> Option<&TicketWait> {
    if item.state != ItemState::Waiting {
        return None;
    }
    item.waits_on
        .as_ref()?
        .ticket
        .as_ref()
        .filter(|t| t.fired.is_none())
}

/// The line `key`'s wait fired with and never typed, which a new wait on
/// the item would drop without the agent having seen it.
pub(super) fn unsent_line(store: &ItemStore, key: &str) -> Option<String> {
    store.item(key).and_then(owed).map(|f| f.line.clone())
}

/// What arming a wait adds to the helper's reply: what fires it and how
/// it arrives.
fn armed_reply(wait: &TicketWait, on: Option<&str>, codex: bool) -> String {
    let on_what = match wait.what {
        TicketWhat::Decision => "asks a decision, parks or closes",
        TicketWhat::Stage => "moves to another stage, parks or closes",
        TicketWhat::Done => "closes (only a finish hands over the next step)",
        TicketWhat::Failed => "parks or closes (a finish does not hand over the next step)",
    };
    let mut text = format!(
        " on ticket {} ({}); it fires once, when the ticket {on_what}",
        ticket_label(wait, on),
        wait.what.word()
    );
    if codex {
        text.push_str("; nothing is typed into a Codex session, so find it with list --waits");
    } else {
        text.push_str("; Switchboard types one line into this session then");
    }
    text
}

impl AppCore {
    /// The ticket wait a `wait` call arms, with the words its reply
    /// gains, or `None` for a call that names no ticket. Refused, and
    /// nothing changed, while the runner (this Mac's, or the paired
    /// host's as last read) does not answer, for a ticket it does not
    /// list, for a host that is not paired, and when the kind asked for
    /// could report nothing but an end the item was already told: a wait
    /// that could never fire would leave the agent waiting on nothing.
    /// A wait on another host arms only on a current read of its ticket
    /// (`remote_ticket`); a refusal there carries the read to start, so
    /// the agent's rerun arms.
    ///
    /// # Errors
    /// Why the wait is not armed, and the read to start.
    pub(super) fn arm_ticket_wait(
        &self,
        id: RecordId,
        store: &ItemStore,
        call: &wire::ItemCall,
        now: Clock,
    ) -> Result<Option<(TicketWait, String)>, Refusal> {
        let wire::ItemCall::Wait {
            key,
            ticket,
            host,
            what,
            ..
        } = call
        else {
            return Ok(None);
        };
        let Some(ticket) = ticket else {
            if host.is_some() || what.is_some() {
                return Err(("--host and --for go with --on-ticket".into(), None));
            }
            return Ok(None);
        };
        let ticket = ticket.trim();
        if ticket.is_empty() || ticket.chars().any(char::is_whitespace) {
            return Err(("--on-ticket takes one ticket id".into(), None));
        }
        let paired = match host.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
            Some(name) => self.resolve_wait_host(name).map_err(|e| (e, None))?,
            None => None,
        };
        let what = match what.as_deref() {
            None => TicketWhat::Decision,
            Some(word) => TicketWhat::parse(word).ok_or((
                "--for takes decision, stage, done or failed".to_owned(),
                None,
            ))?,
        };
        let view = if let Some(h) = &paired {
            self.remote_ticket(h, ticket, now)?
        } else {
            if !self.dispatch.connected {
                return Err((
                    "Dispatch's runner is not answering; no wait was armed".into(),
                    None,
                ));
            }
            self.dispatch
                .status
                .tickets
                .iter()
                .find(|t| t.id == ticket)
                .cloned()
                .ok_or_else(|| {
                    (
                        format!("Dispatch's runner has no ticket {ticket}; no wait was armed"),
                        None,
                    )
                })?
        };
        let stored = paired.as_ref().map(|h| h.server_id.to_string());
        let old = store
            .item(key)
            .filter(|i| i.state == ItemState::Waiting)
            .and_then(|i| i.waits_on.as_ref())
            .and_then(|w| w.ticket.as_ref());
        // Sent or not, a fired mark is told: the replacement fires on
        // the next gate, never again on a gate still pending. A mark
        // carries over only for the same ticket on the same host.
        let mut told = Vec::new();
        if let Some(old) = old.filter(|o| o.ticket == ticket && o.host == stored) {
            told.clone_from(&old.told);
            if let Some(f) = &old.fired
                && !told.contains(&f.mark)
            {
                told.push(f.mark.clone());
            }
        }
        let state = view.state.as_str();
        let over = state == "closed" || (state == "parked" && what == TicketWhat::Failed);
        if over && told.iter().any(|m| m == state) {
            return Err((
                format!(
                    "ticket {ticket} is already {state}, and this item was told; no wait was armed"
                ),
                None,
            ));
        }
        forget_left_ends(&mut told, state);
        let wait = TicketWait {
            ticket: ticket.to_owned(),
            host: stored,
            what,
            stage: view.stage,
            told,
            fired: None,
        };
        let codex = self
            .session(id)
            .is_some_and(|s| s.kind == SessionKind::Agent(AgentKind::Codex));
        let reply = armed_reply(&wait, paired.as_ref().map(|h| h.name.as_str()), codex);
        Ok(Some((wait, reply)))
    }

    /// After a fresh status: fire every armed wait on this Mac it ends
    /// and forget the park of a ticket brought back, one save per agent.
    /// Never on the stale status kept while the runner is away, whose
    /// absences are not real.
    pub(super) fn check_ticket_waits(&mut self, now: Clock, out: &mut Out) {
        let views: HashMap<String, Option<TicketView>> = self
            .items
            .values()
            .flat_map(|s| &s.items)
            .filter_map(armed)
            .filter(|w| w.host.is_none())
            .map(|w| {
                let view = self
                    .dispatch
                    .status
                    .tickets
                    .iter()
                    .find(|t| t.id == w.ticket)
                    .cloned();
                (w.ticket.clone(), view)
            })
            .collect();
        self.fire_ticket_waits(None, None, &views, now, out);
    }

    /// Fire every armed wait on `host` (`None` is this Mac) whose ticket
    /// `views` has, `None` there being a ticket gone; `on` is the host's
    /// name for the line. One save per agent.
    pub(super) fn fire_ticket_waits(
        &mut self,
        host: Option<&str>,
        on: Option<&str>,
        views: &HashMap<String, Option<TicketView>>,
        now: Clock,
        out: &mut Out,
    ) {
        if self.read_only {
            return;
        }
        let agents: Vec<String> = self.items.keys().cloned().collect();
        for agent in agents {
            let Some(id) = self.standing_record_named(&agent) else {
                continue;
            };
            let Some(mut next) = self.items.get(&agent).cloned() else {
                continue;
            };
            let mut changed = false;
            for item in &mut next.items {
                let Some(wait) = armed(item).filter(|w| w.host.as_deref() == host) else {
                    continue;
                };
                let Some(view) = views.get(&wait.ticket) else {
                    continue;
                };
                let view = view.as_ref();
                let mut wait = wait.clone();
                if let Some(view) = view {
                    forget_left_ends(&mut wait.told, &view.state);
                }
                let then = item.waits_on.as_ref().map_or("", |w| w.next.as_str());
                if let Some((mark, event, met)) = fires(&wait, view, on) {
                    wait.fired = Some(Fired {
                        at: now.wall,
                        mark,
                        line: event_line(&item.key, &event, wait.what, met, then),
                        sent: None,
                    });
                    item.note(
                        now.wall,
                        HistoryKind::Note,
                        format!("{event}; the wait fired"),
                    );
                }
                if let Some(held) = item.waits_on.as_mut().and_then(|w| w.ticket.as_mut())
                    && *held != wait
                {
                    *held = wait;
                    changed = true;
                }
            }
            if changed {
                out.push(Effect::SaveItems {
                    agent,
                    store: next,
                    then: ItemsThen::TicketFired { id },
                });
            }
        }
    }

    /// End every armed wait on `host` with `event(ticket id)`: the
    /// pairing it ran over is gone, so it could never fire. It ends
    /// unmet, so the line hands over no next step.
    pub(super) fn end_host_waits(
        &mut self,
        host: &str,
        event: &dyn Fn(&str) -> String,
        now: Clock,
        out: &mut Out,
    ) {
        if self.read_only {
            return;
        }
        let agents: Vec<String> = self.items.keys().cloned().collect();
        for agent in agents {
            let Some(id) = self.standing_record_named(&agent) else {
                continue;
            };
            let Some(mut next) = self.items.get(&agent).cloned() else {
                continue;
            };
            let mut changed = false;
            for item in &mut next.items {
                if armed(item).is_none_or(|w| w.host.as_deref() != Some(host)) {
                    continue;
                }
                let then = item.waits_on.as_ref().map_or("", |w| w.next.as_str());
                let Some(wait) = item.waits_on.as_ref().and_then(|w| w.ticket.clone()) else {
                    continue;
                };
                let text = event(&clean(&wait.ticket, PIECE_MAX));
                let line = event_line(&item.key, &text, wait.what, false, then);
                if let Some(held) = item.waits_on.as_mut().and_then(|w| w.ticket.as_mut()) {
                    held.fired = Some(Fired {
                        at: now.wall,
                        mark: "unpaired".to_owned(),
                        line,
                        sent: None,
                    });
                }
                item.note(
                    now.wall,
                    HistoryKind::Note,
                    format!("{text}; the wait fired"),
                );
                changed = true;
            }
            if changed {
                out.push(Effect::SaveItems {
                    agent,
                    store: next,
                    then: ItemsThen::TicketFired { id },
                });
            }
        }
    }

    /// A status poll's outcome for the owner's notice: after
    /// [`RUNNER_SILENCE`] with no answer while a wait is armed, one
    /// notice per outage; an answer ends the outage.
    pub(super) fn track_runner_silence(&mut self, answered: bool, now: Clock) {
        if answered {
            self.runner_silence = None;
            return;
        }
        let (since, said) = *self.runner_silence.get_or_insert((now.mono, false));
        if said || now.mono.saturating_sub(since) < RUNNER_SILENCE {
            return;
        }
        // A wait on another host has its own silence (`paired_tick`).
        let any_armed = self
            .items
            .values()
            .flat_map(|s| &s.items)
            .any(|i| armed(i).is_some_and(|w| w.host.is_none()));
        if any_armed {
            self.runner_silence = Some((since, true));
            self.error(RUNNER_SILENT);
        }
    }

    /// Types the oldest owed line of `id`'s ticket waits, when nothing
    /// else is owed first and a line typed now would arrive as its own
    /// prompt. Marked sent and saved first, so a crash loses a line
    /// rather than repeating it; the line is typed when the save lands
    /// (`type_ticket_line`).
    pub(super) fn deliver_ticket_line(&mut self, id: RecordId, now: SystemTime, out: &mut Out) {
        if self.read_only
            || self.held_items.iter().any(|(h, _)| *h == id)
            || self.answer_typed.contains(&id)
            || self.claude_brief_pending(id)
            || self.ready_for_prompt(id, now).is_err()
        {
            return;
        }
        let Some(agent) = self.standing_agent_name(id) else {
            return;
        };
        let Some(mut next) = self.items.get(&agent).cloned() else {
            return;
        };
        let Some(item) = next
            .items
            .iter_mut()
            .filter(|i| owed(i).is_some())
            .min_by_key(|i| (owed(i).map(|f| f.at), i.key.clone()))
        else {
            return;
        };
        let key = item.key.clone();
        let Some(fired) = item
            .waits_on
            .as_mut()
            .and_then(|w| w.ticket.as_mut())
            .and_then(|t| t.fired.as_mut())
        else {
            return;
        };
        fired.sent = Some(now);
        let text = fired.line.clone();
        self.hold_in_hand(
            id,
            &text,
            super::sessions::Unsent::TicketLine {
                agent: agent.clone(),
                key,
            },
        );
        self.answer_typed.push(id);
        out.push(Effect::SaveItems {
            agent,
            store: next,
            then: ItemsThen::TicketType { id, text },
        });
    }

    /// The line is on disk as sent: type it. It is not the owner's, so
    /// a question the agent has open for them stands, and the pane reads
    /// as busy until Claude Code reports the prompt. The hook reports it
    /// as injected, which the relayed and typed marks never see, so the
    /// line is noted in `ticket_lines` for its echo to clear them.
    pub(super) fn type_ticket_line(
        &mut self,
        id: RecordId,
        text: String,
        now: Clock,
        out: &mut Out,
    ) {
        self.mark_relayed(id);
        self.mark_typed(id, now.wall, true);
        self.ticket_lines.retain(|(r, _)| *r != id);
        self.ticket_lines.push((id, now.wall));
        self.aim_at_pane(id, out, |host| Effect::SendAnswer { host, text });
    }

    /// The standing records with a fired line not typed yet, for the
    /// host list to try again.
    pub(super) fn owed_ticket_records(&self) -> Vec<RecordId> {
        self.items
            .iter()
            .filter(|(_, s)| s.items.iter().any(|i| owed(i).is_some()))
            .filter_map(|(agent, _)| self.standing_record_named(agent))
            .collect()
    }

    /// What `list --waits` says beside the items: whether `id` is a
    /// Codex session, which is never typed into, and the hosts whose
    /// waits cannot fire now, by the name the views give them (`None` is
    /// this Mac), with what to say of each.
    #[must_use]
    pub fn waits_context(&self, id: RecordId) -> (bool, Vec<(Option<String>, String)>) {
        let codex = self
            .session(id)
            .is_some_and(|s| s.kind == SessionKind::Agent(AgentKind::Codex));
        (codex, self.hosts_down())
    }
}

/// The helper's `list --waits`: each waiting item with a ticket wait,
/// armed or fired with its line. Runs over views already masked, as
/// every helper read does.
#[must_use]
pub fn waits_text(
    items: &[wire::ItemView],
    codex: bool,
    down: &[(Option<String>, String)],
) -> String {
    let lines: Vec<String> = items
        .iter()
        .filter(|i| i.state == ItemState::Waiting.word())
        .filter_map(|i| {
            let w = i.waits_on.as_ref()?;
            let t = w.ticket.as_ref()?;
            let mut line = format!("{} {}: ", i.key, one_line(&i.title));
            match &t.fired {
                None => {
                    let on = t
                        .host
                        .as_deref()
                        .map(|h| format!(" on {}", one_line(h)))
                        .unwrap_or_default();
                    let _ = write!(
                        line,
                        "armed on ticket {}{on} ({}), then {}",
                        one_line(&t.ticket),
                        t.what,
                        one_line(&w.next)
                    );
                    if let Some((_, why)) = down.iter().find(|(h, _)| *h == t.host) {
                        let _ = write!(line, " ({why})");
                    }
                }
                Some(fired) => {
                    let how = match (codex, t.sent_ms) {
                        (true, _) => "not typed into a Codex session",
                        (false, None) => "not typed yet",
                        (false, Some(_)) => "typed",
                    };
                    let _ = write!(line, "FIRED ({how}): {}", one_line(fired));
                }
            }
            Some(line)
        })
        .collect();
    if lines.is_empty() {
        "no armed waits".to_owned()
    } else {
        lines.join("\n")
    }
}
