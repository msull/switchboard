//! A supervisor's subscriptions: the tickets whose events the runner
//! types into the supervisor's pane, so an idle supervisor hears of a
//! move without a watch of its own.
//!
//! The record is the project's (`Supervision`), not the ticket's: a
//! cursor moved on every delivery would otherwise move the ticket's
//! `updated_ms`, which `wait` reads, and a Fresh inherits them as they
//! are. Delivery always goes to `supervisor.current`, through
//! Switchboard's `session.prompt`, which types only into a pane that is
//! ready for a prompt and checks that in the same step. The cursor is
//! the queue: a delivery the pane is not ready for waits on the record
//! and is offered again on the next pass. A delivery is written down
//! before it is sent and sent again under the same op after a lost
//! reply, which the app answers from its log without typing twice.

use anyhow::{Context, Result, bail};
use switchboard_control::{self as wire, Body, Liveness, Reply, Request};

use dispatch_control::{NO_SUCH_MESSAGE, NO_SUPERVISOR, NOT_QUEUED, QUEUE_FULL};

use crate::UsageError;
use crate::events::{self, Event, Kind};
use crate::scheduler::{BY_AGENT_PREFIX, Runner};
use crate::store::read_ticket;
use crate::ticket::{
    ASK_RETAIN_MS, ASKS_KEPT, Ask, AskState, Delivery, ProjectState, Subscription, Supervision,
    Ticket, TicketState,
};

/// A delivery stops taking tickets once it holds this many lines; the
/// rest goes in on a later pass.
pub const DELIVERY_MAX_LINES: usize = 30;

/// How long the runner waits before trying `session.prompt` again on an
/// app that did not know it.
pub const UNSUPPORTED_RETRY_MS: u64 = 10 * 60 * 1000;

/// The first words of every delivery, which the seed names so the
/// supervisor tells a delivery from the owner's prompts.
pub const DELIVERY_HEADER: &str = "Dispatch subscription";

/// `delivery_waits` for an app that answered `session.prompt` as a bad
/// request: it never parsed it, so nothing was typed.
pub const UPDATE_THE_APP: &str = "Switchboard does not know session.prompt; update the app";

/// The first words of an owner-channel message, then its id: the app
/// finds the supervisor's answer in the first turn whose prompt holds
/// them, anywhere in it (see [`reached_prompt`]).
pub const ASK_HEADER: &str = "Owner message";

/// The heading's second line for a sender `relays` does not list.
const FROM_A_SESSION: &str =
    "An orchestrating session, not the owner, asks; answer in your next response.";

/// The heading's second line for a paired device `relays` lists. A label
/// for the supervisor to read: it does not prove who sent the message,
/// and it changes nothing about what a permission check allows.
const RELAYED: &str = "Relayed for the owner by a session the pipeline trusts to carry the \
     owner's word; answer in your next response.";

/// What an owner-channel message is typed as: the header with its id
/// and sender, who it is from, then the text. `relays` is the live
/// `[supervisor]` table's list. The sender's name is typed on one line,
/// so a name cannot add lines of its own to the heading.
#[must_use]
pub fn ask_text(ask: &Ask, relays: &[String]) -> String {
    let second = if is_relay(ask, relays) {
        RELAYED
    } else {
        FROM_A_SESSION
    };
    format!(
        "{ASK_HEADER} {} (from {}):\n{second}\n{}",
        ask.id,
        ask.by.replace(breaks_line, " "),
        ask.text
    )
}

/// Whether the message came with a paired device's id, from a name
/// `relays` lists that would be typed as it is.
fn is_relay(ask: &Ask, relays: &[String]) -> bool {
    ask.device.is_some()
        && ask
            .by
            .strip_prefix(BY_AGENT_PREFIX)
            .is_some_and(|name| !name.contains(breaks_line) && relays.iter().any(|r| r == name))
}

/// A control character, or one of the two Unicode line breaks that are
/// not control characters.
fn breaks_line(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// How long after it was typed a message's header is looked for in the
/// supervisor's transcript; after this the reads stop and it stays
/// `typed`. One no pass has looked at since it was due is read once
/// more, however late.
pub const CONFIRM_FOR_MS: u64 = 10 * 60 * 1000;

/// How long a typed message may go unseen before it says why.
pub const UNSEEN_AFTER_MS: u64 = 60 * 1000;

/// The most of a transcript read after a message's mark.
pub const TAIL_MAX: u64 = 1024 * 1024;

/// A typed message's reason once it has gone `UNSEEN_AFTER_MS` unseen.
pub const TYPED_UNSEEN: &str = "typed, but not seen in the conversation; a dialog may have had the \
     pane. Read screen before sending it again";

/// A queued message's reason once its supervisor is gone.
pub const DROPPED_REPLACED: &str = "the supervisor session was replaced or killed";

/// The same, when a delivery to the old session already carried it.
pub const DROPPED_IN_FLIGHT: &str = "the supervisor session was replaced or killed while it was being typed; it may have reached \
     the old session";

/// A typed message's reason once its supervisor is gone unseen.
pub const DROPPED_UNSEEN: &str = "the supervisor session was replaced or killed before the \
     message was seen in its conversation";

/// Whether owner-channel message `id` reached the supervisor's prompt,
/// from a transcript's tail: a main-chain record holds its header and
/// is either a `user` record's own text (not a tool result), or a
/// prompt queued into a running turn (`spikes/29-silent-turn`). The
/// header is matched anywhere in the text, not at its start, because a
/// multi-line message goes as a paste, which Claude Code records inside
/// `<pasted_content>` tags (`spikes/15-paste-buffer`). A bare
/// `UserPromptSubmit` is never taken as proof.
#[must_use]
pub fn reached_prompt(tail: &str, id: &str) -> bool {
    let head = format!("{ASK_HEADER} {id} (from ");
    tail.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .any(|r| prompt_text(&r).is_some_and(|t| t.contains(&head)))
}

/// The prompt text of a transcript record that is a person's prompt or
/// a prompt queued mid-turn; `None` for anything else.
fn prompt_text(r: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    let flag = |k: &str| r.get(k).and_then(Value::as_bool) == Some(true);
    if flag("isSidechain") {
        return None;
    }
    let text_of = |v: &Value| -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Array(blocks) => {
                if blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                {
                    return None;
                }
                Some(
                    blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            }
            _ => None,
        }
    };
    match r.get("type").and_then(Value::as_str) {
        Some("user") => text_of(r.pointer("/message/content")?),
        Some("attachment") => {
            let a = r.get("attachment")?;
            (a.get("type").and_then(Value::as_str) == Some("queued_command")
                && a.get("commandMode").and_then(Value::as_str) == Some("prompt"))
            .then(|| a.get("prompt").and_then(text_of))
            .flatten()
        }
        _ => None,
    }
}

/// The file `path` names, or where Claude Code really put it: the hook
/// payload keeps a space in the project directory's name that the file
/// on disk has as a dash, as Switchboard's transcript reader allows.
fn locate(path: &std::path::Path) -> std::path::PathBuf {
    if path.exists() {
        return path.to_path_buf();
    }
    let dashed = path.parent().zip(path.file_name()).and_then(|(dir, file)| {
        let name = dir.file_name()?.to_str()?;
        name.contains(' ')
            .then(|| dir.with_file_name(name.replace(' ', "-")).join(file))
    });
    match dashed {
        Some(p) if p.exists() => p,
        _ => path.to_path_buf(),
    }
}

/// A transcript's length now, the mark a message's header is looked for
/// after; 0 when it cannot be read.
fn transcript_len(path: &std::path::Path) -> u64 {
    std::fs::metadata(locate(path)).map_or(0, |m| m.len())
}

/// What a transcript holds after `mark`, at most `TAIL_MAX` bytes; from
/// its start if it is now shorter than the mark. `None` when it cannot
/// be read.
fn transcript_tail(path: &std::path::Path, mark: u64) -> Option<String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut f = std::fs::File::open(locate(path)).ok()?;
    let len = f.metadata().ok()?.len();
    let from = if len < mark { 0 } else { mark };
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = Vec::new();
    f.take(TAIL_MAX).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Whether typed message `a` is seen in the conversation it was typed
/// into.
fn seen(a: &Ask) -> bool {
    a.transcript
        .as_deref()
        .and_then(|p| transcript_tail(p, a.mark))
        .is_some_and(|tail| reached_prompt(&tail, &a.id))
}

/// What the delivery pass does to one owner-channel message.
enum AskMove {
    /// Mark it settled in this state, with this reason.
    Settle(AskState, Option<String>),
    /// Say why a typed one is not confirmed yet.
    Reason(&'static str),
}

/// The `by` of a subscription the runner makes itself.
pub const BY_RUNNER: &str = "runner";

/// Whether a line of kind `kind` is one a subscription delivers: what
/// `wait --for move` returns, and the park or close that ends it.
#[must_use]
pub fn delivered(kind: Kind) -> bool {
    events::For::Move.candidate(kind) || matches!(kind, Kind::Parked | Kind::Closed)
}

/// The lines of `sub`'s ticket after its cursor that a delivery would
/// carry, not withdrawn, oldest first: what has not reached the
/// supervisor yet.
pub fn undelivered(data: &crate::store::DataDir, sub: &Subscription) -> Result<Vec<Event>> {
    let all = events::read_since(&events::log_path(data), sub.since)?;
    let gone = events::withdrawn(&all);
    Ok(all
        .into_iter()
        .filter(|e| e.ticket == sub.ticket && delivered(e.kind) && !gone.contains(&e.seq))
        .collect())
}

/// Set why deliveries wait; whether it changed, so the caller writes
/// and logs only a change.
fn set_waits(sup: &mut Supervision, waits: Option<String>, now_ms: u64) -> bool {
    if sup.delivery_waits == waits {
        return false;
    }
    sup.delivery_waits = waits;
    sup.delivery_waits_ms = now_ms;
    true
}

/// What one pass would deliver: the text and how it moves the cursors.
struct Due {
    text: String,
    through: Vec<(String, u64)>,
    closes: Vec<String>,
    parks: Vec<String>,
}

impl Runner {
    /// Follow `ticket` from the log's tail, or from `since`; subscribing
    /// again moves the cursor only when `since` is given. A closed
    /// ticket is refused. A standing park is marked seen, so it is not
    /// delivered as news.
    pub fn subscribe(
        &mut self,
        ticket: &str,
        what: &str,
        since: Option<u64>,
        by: &str,
        now_ms: u64,
    ) -> Result<Subscription> {
        if events::For::parse(what) != Some(events::For::Move) {
            return Err(UsageError("--for takes move".to_owned()).into());
        }
        self.transaction(|r| {
            let t = r.load_ticket(ticket)?;
            if matches!(
                t.state,
                TicketState::Closed { .. } | TicketState::Closing { .. }
            ) {
                bail!("ticket {ticket} is closed; there is nothing to follow");
            }
            let mut ps = r.load_project(&t.project)?;
            let subs = &mut ps.supervisor.subscriptions;
            let sub = if let Some(sub) = subs.iter_mut().find(|s| s.ticket == ticket) {
                if let Some(since) = since {
                    sub.since = since;
                }
                sub.clone()
            } else {
                let since = match since {
                    Some(since) => since,
                    None => events::last_seq(&events::log_path(&r.data))?,
                };
                let sub = Subscription {
                    ticket: ticket.to_owned(),
                    what: what.to_owned(),
                    since,
                    by: by.to_owned(),
                    at_ms: now_ms,
                    park_seen: matches!(t.state, TicketState::Parked { .. }),
                };
                subs.push(sub.clone());
                sub
            };
            r.save_project(&ps)?;
            Ok(sub)
        })
    }

    /// Follow `t` for the project's supervisor if nothing follows it yet;
    /// whether a subscription was added. The cursor is the log's tail,
    /// or one before the oldest `decision` line still waiting on the
    /// user, so a gate opened before the ticket was followed is
    /// delivered once. The caller holds the transaction and saves `ps`.
    pub(crate) fn follow_locked(
        &self,
        t: &Ticket,
        ps: &mut ProjectState,
        now_ms: u64,
    ) -> Result<bool> {
        if ps.supervisor.subscriptions.iter().any(|s| s.ticket == t.id) {
            return Ok(false);
        }
        let log = events::log_path(&self.data);
        let waiting: Vec<&str> = t.waiting_on_you().iter().map(|d| d.id.as_str()).collect();
        let gate = if waiting.is_empty() {
            None
        } else {
            let all = events::read_since(&log, 0)?;
            let gone = events::withdrawn(&all);
            all.iter()
                .filter(|e| {
                    e.ticket == t.id
                        && e.kind == Kind::Decision
                        && !gone.contains(&e.seq)
                        && e.decision.as_deref().is_some_and(|d| waiting.contains(&d))
                })
                .map(|e| e.seq)
                .min()
        };
        let since = match gate {
            Some(seq) => seq.saturating_sub(1),
            None => events::last_seq(&log)?,
        };
        ps.supervisor.subscriptions.push(Subscription {
            ticket: t.id.clone(),
            what: "move".to_owned(),
            since,
            by: BY_RUNNER.to_owned(),
            at_ms: now_ms,
            park_seen: false,
        });
        Ok(true)
    }

    /// Follow every active ticket of `project` that nothing follows yet.
    /// A parked, closing or closed ticket is left for a later pass: one
    /// subscribed while parked would mark its standing park seen. A
    /// project whose tickets are all followed costs one read.
    pub fn subscribe_active(&mut self, project: &str, now_ms: u64) -> Result<()> {
        self.transaction(|r| {
            let mut ps = r.load_project(project)?;
            let unfollowed: Vec<String> = ps
                .queue
                .iter()
                .filter(|id| !ps.supervisor.subscriptions.iter().any(|s| &s.ticket == *id))
                .cloned()
                .collect();
            let mut added = false;
            for id in unfollowed {
                let t = match read_ticket(&r.data.ticket_file(&id)) {
                    Ok(t) => t,
                    Err(e) => {
                        log::warn!("{project}: following {id}: {e:#}");
                        continue;
                    }
                };
                if t.state == TicketState::Active && r.follow_locked(&t, &mut ps, now_ms)? {
                    log::info!("{project}: the supervisor follows {id}");
                    added = true;
                }
            }
            if added {
                r.save_project(&ps)?;
            }
            Ok(())
        })
    }

    /// Stop following `ticket`; whether it was followed.
    pub fn unsubscribe(&mut self, ticket: &str) -> Result<bool> {
        self.transaction(|r| {
            let t = r.load_ticket(ticket)?;
            let mut ps = r.load_project(&t.project)?;
            let before = ps.supervisor.subscriptions.len();
            ps.supervisor.subscriptions.retain(|s| s.ticket != ticket);
            let gone = ps.supervisor.subscriptions.len() != before;
            if gone {
                r.save_project(&ps)?;
            }
            Ok(gone)
        })
    }

    /// Queue an owner-channel message to the project's current
    /// supervisor, saved before anything is typed; the delivery pass
    /// types it once the pane is ready. Refused with `NO_SUPERVISOR`
    /// when the project has no session, and with `QUEUE_FULL` while
    /// `ASKS_KEPT` messages wait untyped, so a pane that never becomes
    /// ready cannot grow the record without bound.
    ///
    /// The message is for the supervisor current now (`to`): if that
    /// session is replaced or killed first, the message is dropped, not
    /// typed into the next one. `device` is the sender's paired device,
    /// the only one that may read or withdraw it by id. Messages settled
    /// longer than `ASK_RETAIN_MS` ago are pruned here.
    pub fn supervisor_ask(
        &mut self,
        project: &str,
        text: &str,
        by: &str,
        device: Option<&str>,
        now_ms: u64,
    ) -> Result<Ask> {
        if text.trim().is_empty() {
            bail!("the message is empty");
        }
        self.transaction(|r| {
            let mut ps = r.load_project(project)?;
            let Some(current) = ps.supervisor.current.as_ref().map(|c| c.session.clone()) else {
                bail!(
                    "{NO_SUPERVISOR}: {project} has no supervisor session; the message was not accepted"
                );
            };
            let waiting = ps
                .supervisor
                .asks
                .iter()
                .filter(|a| a.state == AskState::Queued)
                .count();
            if waiting >= ASKS_KEPT {
                bail!("{QUEUE_FULL}: {project} has {waiting} messages the supervisor has not been sent");
            }
            let ask = Ask {
                id: format!("ask-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
                text: text.to_owned(),
                by: by.to_owned(),
                state: AskState::Queued,
                session: None,
                op: None,
                created_ms: now_ms,
                delivered_ms: None,
                device: device.map(str::to_owned),
                to: Some(current),
                resume: None,
                transcript: None,
                mark: 0,
                typed_ms: None,
                settled_ms: None,
                reason: None,
            };
            let asks = &mut ps.supervisor.asks;
            // A queued one is kept until it settles, and `QUEUE_FULL`
            // bounds those; a settled one has no text left, so age
            // alone bounds the rest.
            asks.retain(|a| {
                a.state == AskState::Queued
                    || now_ms.saturating_sub(a.settled_at().unwrap_or(a.created_ms))
                        < ASK_RETAIN_MS
            });
            asks.push(ask.clone());
            r.save_project(&ps)?;
            Ok(ask)
        })
    }

    /// An owner-channel message of `project` by id. With `device`, one
    /// another device sent, or one from before devices were kept,
    /// answers exactly as an unknown id does.
    pub fn ask_status(&self, project: &str, id: &str, device: Option<&str>) -> Result<Ask> {
        let ps = self.load_project(project)?;
        ps.supervisor
            .asks
            .into_iter()
            .find(|a| a.id == id && device.is_none_or(|d| a.device.as_deref() == Some(d)))
            .with_context(|| format!("{NO_SUCH_MESSAGE}: {project} has no message {id}"))
    }

    /// Take back owner-channel message `id` of `project` while it is
    /// still queued and no delivery carries it; one already withdrawn is
    /// answered as it stands. Only `device`, the one that sent it, may.
    /// The check and the write are one transaction; the delivery pass
    /// checks again before it sends, so a withdraw between its read and
    /// its write sends nothing.
    pub fn withdraw_ask(
        &mut self,
        project: &str,
        id: &str,
        device: &str,
        now_ms: u64,
    ) -> Result<Ask> {
        self.transaction(|r| {
            let mut ps = r.load_project(project)?;
            let carried = ps
                .supervisor
                .delivery
                .as_ref()
                .is_some_and(|d| d.ask.as_deref() == Some(id));
            let Some(a) = ps
                .supervisor
                .asks
                .iter_mut()
                .find(|a| a.id == id && a.device.as_deref() == Some(device))
            else {
                bail!("{NO_SUCH_MESSAGE}: {project} has no message {id}");
            };
            if a.state == AskState::Withdrawn {
                return Ok(a.clone());
            }
            if carried || a.state != AskState::Queued {
                bail!(
                    "{NOT_QUEUED}: message {id} is {}; it can no longer be withdrawn",
                    if carried && a.state == AskState::Queued {
                        "being typed"
                    } else {
                        a.state.word()
                    }
                );
            }
            a.settle(AskState::Withdrawn, None, now_ms);
            let a = a.clone();
            r.save_project(&ps)?;
            log::info!("{project}: ask {id} withdrawn");
            Ok(a)
        })
    }

    /// Drop the owner-channel messages whose supervisor is gone and
    /// confirm the typed ones from the transcript; whether anything was
    /// written. Reads files only, never Switchboard.
    fn settle_asks(&mut self, project: &str, ps: &ProjectState, now_ms: u64) -> Result<bool> {
        let sup = &ps.supervisor;
        let current = sup.current.as_ref().map(|c| c.session.as_str());
        let mut moves: Vec<(String, AskState, AskMove)> = Vec::new();
        for a in &sup.asks {
            let carried = sup
                .delivery
                .as_ref()
                .filter(|d| d.ask.as_deref() == Some(a.id.as_str()));
            match a.state {
                AskState::Queued => {
                    let gone = current.is_none()
                        || a.target(current) != current
                        || carried.is_some_and(|d| Some(d.session.as_str()) != current);
                    if gone {
                        let why = if carried.is_some() {
                            DROPPED_IN_FLIGHT
                        } else {
                            DROPPED_REPLACED
                        };
                        moves.push((
                            a.id.clone(),
                            a.state,
                            AskMove::Settle(AskState::Dropped, Some(why.to_owned())),
                        ));
                    }
                }
                AskState::Typed => {
                    let age = now_ms.saturating_sub(a.typed_ms.unwrap_or(a.created_ms));
                    if current.is_none() || a.session.as_deref() != current {
                        // One last look before it is given up.
                        let m = if seen(a) {
                            AskMove::Settle(AskState::Delivered, None)
                        } else {
                            AskMove::Settle(AskState::Dropped, Some(DROPPED_UNSEEN.to_owned()))
                        };
                        moves.push((a.id.clone(), a.state, m));
                    } else if age < CONFIRM_FOR_MS || a.reason.is_none() {
                        // No reason yet past the window means no pass
                        // looked: the runner was down or the Mac asleep.
                        if seen(a) {
                            moves.push((
                                a.id.clone(),
                                a.state,
                                AskMove::Settle(AskState::Delivered, None),
                            ));
                        } else if age >= UNSEEN_AFTER_MS && a.reason.is_none() {
                            moves.push((a.id.clone(), a.state, AskMove::Reason(TYPED_UNSEEN)));
                        }
                    }
                }
                AskState::Delivered | AskState::Dropped | AskState::Withdrawn => {}
            }
        }
        if moves.is_empty() {
            return Ok(false);
        }
        self.settle_project(project, |sup| {
            let mut changed = false;
            for (id, from, m) in moves {
                // A withdraw may have moved it since the read.
                let Some(a) = sup.asks.iter_mut().find(|a| a.id == id && a.state == from) else {
                    continue;
                };
                match m {
                    AskMove::Settle(state, reason) => {
                        if state == AskState::Delivered {
                            a.delivered_ms = Some(now_ms);
                        }
                        log::info!(
                            "{project}: ask {id} {}{}",
                            state.word(),
                            reason
                                .as_deref()
                                .map(|r| format!(": {r}"))
                                .unwrap_or_default()
                        );
                        a.settle(state, reason, now_ms);
                    }
                    AskMove::Reason(why) => {
                        log::info!("{project}: ask {id}: {why}");
                        a.reason = Some(why.to_owned());
                    }
                }
                changed = true;
            }
            changed
        })?;
        Ok(true)
    }

    /// Type each subscribed ticket's settled burst into the supervisor's
    /// pane, once it is ready for a prompt. A delivery left on the record
    /// is settled before anything new is offered. Nothing is resumed or
    /// launched, and a pass with nothing due writes nothing and asks
    /// Switchboard nothing.
    ///
    /// Owner-channel messages go first: those whose supervisor is gone
    /// are dropped, typed ones are confirmed from the transcript, then
    /// the first queued one for the current supervisor is offered ahead
    /// of any burst.
    pub fn deliver_subscriptions(&mut self, project: &str, now_ms: u64) -> Result<()> {
        let mut ps = self.load_project(project)?;
        if self.settle_asks(project, &ps, now_ms)? {
            ps = self.load_project(project)?;
        }
        let sup = &ps.supervisor;
        let current_session = sup.current.as_ref().map(|c| c.session.as_str());
        let queued = sup
            .asks
            .iter()
            .find(|a| a.state == AskState::Queued && a.target(current_session) == current_session)
            .cloned();
        if sup.subscriptions.is_empty() && sup.delivery.is_none() && queued.is_none() {
            return Ok(());
        }
        let Some(current) = sup.current.as_ref().map(|c| c.session.clone()) else {
            return Ok(());
        };
        if let Some(d) = sup.delivery.clone() {
            if d.session == current {
                return self.send_delivery(project, &d, now_ms);
            }
            // The supervisor was replaced with this in flight. A resend
            // could type into a past session the owner resumed by hand,
            // and its reply could not change the outcome; the cursors
            // stay, so the new supervisor gets the same lines.
            log::info!(
                "{project}: delivery {} to {} dropped: the supervisor was replaced",
                d.op,
                d.session
            );
            return self.transaction(|r| {
                let mut ps = r.load_project(project)?;
                if ps
                    .supervisor
                    .delivery
                    .as_ref()
                    .is_some_and(|x| x.op == d.op)
                {
                    ps.supervisor.delivery = None;
                    r.save_project(&ps)?;
                }
                Ok(())
            });
        }
        if sup.delivery_waits.as_deref() == Some(UPDATE_THE_APP)
            && now_ms < sup.delivery_waits_ms.saturating_add(UNSUPPORTED_RETRY_MS)
        {
            return Ok(());
        }
        // An owner-channel message goes before any burst; the bursts
        // wait for the next pass.
        let (due, unparked) = match &queued {
            Some(ask) => (
                Some(Due {
                    text: ask_text(ask, &crate::supervisor::relays(&self.data, project)),
                    through: Vec::new(),
                    closes: Vec::new(),
                    parks: Vec::new(),
                }),
                Vec::new(),
            ),
            None => self.due(&ps, now_ms),
        };
        let Some(due) = due else {
            if !unparked.is_empty() {
                self.settle_project(project, |sup| {
                    unpark(sup, &unparked);
                    true
                })?;
            }
            return Ok(());
        };
        // Asked first, and not logged by the app: a supervisor at work
        // costs one query a pass and no write in either program.
        let view = self.session_view(&current)?;
        let refusal = match &view {
            Err(reason) => Some(reason.clone()),
            Ok(view) if view.liveness != Liveness::Running => Some("not running".to_owned()),
            Ok(view) => view.prompt_refusal.clone(),
        };
        if let Some(reason) = refusal {
            return self.settle_project(project, |sup| {
                let changed = set_waits(sup, Some(reason.clone()), now_ms);
                if changed {
                    log::info!("{project}: a delivery waits: {reason}");
                }
                unpark(sup, &unparked) || changed
            });
        }
        let d = Delivery {
            op: format!("sub-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            session: current,
            text: due.text,
            through: due.through,
            closes: due.closes,
            parks: due.parks,
            at_ms: now_ms,
            ask: queued.as_ref().map(|a| a.id.clone()),
        };
        let view = view.ok();
        self.write_and_send(project, &d, view.as_ref(), &unparked, now_ms)
    }

    /// Write delivery `d` down, then send it. For an owner-channel
    /// message it also notes where it goes: the conversation, and how
    /// long its transcript is before the send, so the header is looked
    /// for only after it. A withdraw between the pass's read and this
    /// write wins: nothing is written down, so nothing is sent.
    fn write_and_send(
        &mut self,
        project: &str,
        d: &Delivery,
        view: Option<&wire::SessionView>,
        unparked: &[String],
        now_ms: u64,
    ) -> Result<()> {
        let (resume, transcript) = view
            .map(|v| (v.resume_id.clone(), v.transcript.clone()))
            .unwrap_or_default();
        let mark = transcript.as_deref().map_or(0, transcript_len);
        let mut send = true;
        self.settle_project(project, |sup| {
            let moved = unpark(sup, unparked);
            if let Some(id) = &d.ask {
                let Some(a) = sup
                    .asks
                    .iter_mut()
                    .find(|a| &a.id == id && a.state == AskState::Queued)
                else {
                    send = false;
                    return moved;
                };
                a.op = Some(d.op.clone());
                a.resume.clone_from(&resume);
                a.transcript.clone_from(&transcript);
                a.mark = mark;
            }
            sup.delivery = Some(d.clone());
            true
        })?;
        if !send {
            log::info!("{project}: ask withdrawn before it was typed; nothing sent");
            return Ok(());
        }
        self.send_delivery(project, d, now_ms)
    }

    /// What is due across the subscriptions, and the tickets whose
    /// `park_seen` no longer holds because they are not parked. A ticket
    /// that cannot be read is skipped and logged; the others still go.
    fn due(&self, ps: &ProjectState, now_ms: u64) -> (Option<Due>, Vec<String>) {
        let project = &ps.name;
        let mut unparked = Vec::new();
        let mut body: Vec<String> = Vec::new();
        let mut due = Due {
            text: String::new(),
            through: Vec::new(),
            closes: Vec::new(),
            parks: Vec::new(),
        };
        for sub in &ps.supervisor.subscriptions {
            let path = self.data.ticket_file(&sub.ticket);
            let parked = match read_ticket(&path) {
                Ok(t) => matches!(t.state, TicketState::Parked { .. }),
                Err(e) => {
                    log::warn!("{project}: subscription to {}: {e:#}", sub.ticket);
                    continue;
                }
            };
            if sub.park_seen && !parked {
                unparked.push(sub.ticket.clone());
            }
            if body.len() >= DELIVERY_MAX_LINES {
                continue;
            }
            let park_seen = sub.park_seen && parked;
            let lines =
                match events::next_burst(&self.data, &sub.ticket, sub.since, park_seen, now_ms) {
                    Ok(Some(lines)) if !lines.is_empty() => lines,
                    Ok(_) => continue,
                    Err(e) => {
                        log::warn!("{project}: subscription to {}: {e:#}", sub.ticket);
                        continue;
                    }
                };
            for e in &lines {
                body.push(events::line(e, false));
            }
            // Read again for the hint: a decision answered since its line
            // has no answer left to give.
            if let Some(last) = lines.last()
                && last.kind == Kind::Decision
                && let Ok(t) = read_ticket(&path)
            {
                let current = ps.supervisor.current.as_ref();
                let typed = crate::supervisor::dispatch_as_typed(
                    &self.data,
                    project,
                    &ps.supervisor,
                    current.map_or("", |c| c.session.as_str()),
                );
                body.extend(events::decide_hint(last, &t, &format!("{typed} decide")));
            }
            let top = lines.iter().map(|e| e.seq).max().unwrap_or(0);
            due.through.push((sub.ticket.clone(), top.max(sub.since)));
            if lines.iter().any(|e| e.kind == Kind::Closed) {
                due.closes.push(sub.ticket.clone());
            }
            if lines.iter().any(|e| e.kind == Kind::Parked) {
                due.parks.push(sub.ticket.clone());
            }
        }
        if body.is_empty() {
            return (None, unparked);
        }
        let tickets: Vec<&str> = due.through.iter().map(|(t, _)| t.as_str()).collect();
        due.text = format!(
            "{DELIVERY_HEADER}: events on {}\n{}\nAct on these as your seed says; nothing to re-arm.",
            tickets.join(", "),
            body.join("\n")
        );
        (Some(due), unparked)
    }

    /// Send `d` under its own op and settle it from the reply. A lost
    /// reply, or the port's `NO_ANSWER`, leaves it for the next pass to
    /// send again; the app answers a repeat from its log.
    fn send_delivery(&mut self, project: &str, d: &Delivery, now_ms: u64) -> Result<()> {
        let request = Request::new(
            d.op.clone(),
            Body::SessionPrompt {
                session: d.session.clone(),
                text: d.text.clone(),
            },
        );
        let reply = match self.call(None, &request) {
            Ok(reply) if !reply.is_no_answer() => reply,
            Ok(_) => {
                log::warn!(
                    "{project}: delivery {}: {}; sent again",
                    d.op,
                    wire::NO_ANSWER
                );
                return Ok(());
            }
            Err(e) => {
                log::warn!("{project}: delivery {}: {e}; sent again", d.op);
                return Ok(());
            }
        };
        self.settle_project(project, |sup| {
            if sup.delivery.as_ref().is_none_or(|x| x.op != d.op) {
                return false;
            }
            sup.delivery = None;
            if let Reply::Failed { reason } = &reply {
                let waits = if reason.starts_with("bad request") {
                    UPDATE_THE_APP.to_owned()
                } else {
                    reason.clone()
                };
                if set_waits(sup, Some(waits.clone()), now_ms) {
                    log::info!("{project}: a delivery waits: {waits}");
                } else if waits == UPDATE_THE_APP {
                    // The retry is throttled from the latest refusal, not
                    // the first, or every pass after one retry sends again.
                    sup.delivery_waits_ms = now_ms;
                }
                return true;
            }
            if let Some(id) = &d.ask {
                // `Ok` says the keys were queued, not that the prompt was
                // submitted: a dialog can still have taken them. It is
                // `typed` until the header is seen in the transcript, and
                // never typed again.
                if let Some(a) = sup.asks.iter_mut().find(|a| &a.id == id) {
                    a.state = AskState::Typed;
                    a.session = Some(d.session.clone());
                    a.typed_ms = Some(now_ms);
                }
                set_waits(sup, None, now_ms);
                log::info!("{project}: typed ask {id} as {} into {}", d.op, d.session);
                return true;
            }
            for sub in &mut sup.subscriptions {
                if let Some((_, seq)) = d.through.iter().find(|(t, _)| *t == sub.ticket) {
                    sub.since = sub.since.max(*seq);
                }
                if d.parks.contains(&sub.ticket) {
                    sub.park_seen = true;
                }
            }
            // Closing ends a subscription once the close is delivered.
            sup.subscriptions.retain(|s| !d.closes.contains(&s.ticket));
            set_waits(sup, None, now_ms);
            log::info!("{project}: delivered {} to {}", d.op, d.session);
            true
        })
    }

    /// Change the project's supervision under the writer lock, saving it
    /// when `f` says it changed.
    fn settle_project(
        &mut self,
        project: &str,
        f: impl FnOnce(&mut Supervision) -> bool,
    ) -> Result<()> {
        self.transaction(|r| {
            let mut ps = r.load_project(project)?;
            if f(&mut ps.supervisor) {
                r.save_project(&ps)?;
            }
            Ok(())
        })
    }
}

/// Clear `park_seen` on `tickets`; whether any was set.
fn unpark(sup: &mut Supervision, tickets: &[String]) -> bool {
    let mut changed = false;
    for sub in &mut sup.subscriptions {
        if sub.park_seen && tickets.contains(&sub.ticket) {
            sub.park_seen = false;
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::reached_prompt;
    use serde_json::json;

    const ID: &str = "ask-0123456789ab";

    fn header() -> String {
        format!(
            "Owner message {ID} (from mcp:laptop):\nAn orchestrating session, not the owner, asks; \
             answer in your next response.\nStatus?"
        )
    }

    /// The text as Claude Code records a paste.
    fn wrapped(text: &str) -> String {
        format!("\n\n<pasted_content id=\"p1\">\n{text}\n</pasted_content id=\"p1\">\n")
    }

    fn lines(records: &[serde_json::Value]) -> String {
        records.iter().map(|r| r.to_string() + "\n").collect()
    }

    fn user(content: &serde_json::Value) -> serde_json::Value {
        json!({"type": "user", "message": {"role": "user", "content": content}})
    }

    fn queued(prompt: &str, mode: &str) -> serde_json::Value {
        json!({"type": "attachment", "attachment": {
            "type": "queued_command", "commandMode": mode, "prompt": prompt,
            "origin": {"kind": "human"}}})
    }

    #[test]
    fn a_user_record_or_a_queued_prompt_reaches_it_plain_or_wrapped() {
        for text in [header(), wrapped(&header())] {
            assert!(reached_prompt(&lines(&[user(&json!(text))]), ID), "{text}");
            assert!(
                reached_prompt(
                    &lines(&[user(&json!([{"type": "text", "text": text}]))]),
                    ID
                ),
                "{text}"
            );
            assert!(
                reached_prompt(&lines(&[queued(&text, "prompt")]), ID),
                "{text}"
            );
        }
    }

    #[test]
    fn a_tool_result_a_sidechain_or_the_assistant_quoting_it_does_not() {
        let text = header();
        let mut side = user(&json!(text));
        side["isSidechain"] = json!(true);
        let records = [
            user(&json!([{"type": "tool_result", "tool_use_id": "t", "content": text}])),
            side,
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}),
            queued(&text, "bash"),
            user(&json!(
                "Owner message ask-0123456789ac (from mcp:laptop):\nhi"
            )),
        ];
        for r in &records {
            assert!(!reached_prompt(&lines(std::slice::from_ref(r)), ID), "{r}");
        }
        assert!(!reached_prompt("not json\n{\"type\":", ID));
    }
}
