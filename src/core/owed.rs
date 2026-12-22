//! Lines owed to a standing agent, and the two ways one reaches it: the
//! hook helper shows it at the agent's next tool call, from an offer file
//! (`ports::owed`), or it is typed between turns. The record stays the
//! truth: a line is owed while its `sent` is unset, `mark_owed` is the one
//! place that is set or cleared, and the offer is a cache of what is owed.
//!
//! Exactly one route takes a line. The helper claims the offer by a
//! rename and logs a receipt; before typing, the core takes the offer
//! back (`Effect::TakeBackOwed`) and types only when nobody had claimed
//! it.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use super::action::{AppCore, Clock, Effect, Out};
use super::decision_subs::{decision_fire, tell, untell};
use super::items::{
    DecisionNotice, Fired, Item, ItemState, ItemStore, ItemsThen, ToldDecision, ms,
};
use super::model::{AgentKind, RecordId, SessionKind};
use super::sessions::Unsent;
use super::ticket_waits::EVENT_PREFIX;
use crate::ports::events::SessionEvent;
use crate::ports::owed::OwedOffer;

/// The most bytes one batch takes, unless its first line alone is longer.
/// Bytes and not characters: typed text past 4.2 KB was never measured
/// (`spikes/20261207-2116-typed-newline`).
pub const BATCH_BYTES: usize = 4000;

/// How long a claim may stand with no receipt before its helper is taken
/// for dead: twice the hook's timeout.
const CLAIM_HOLD: Duration = Duration::from_secs(10);

/// What a shown line adds to a typed one. Conditional, because nothing
/// here knows which turn will claim the offer, and said in the line
/// itself because a running agent keeps its old base text until Restart.
const SHOWN: &str = "Shown to you during a turn, not typed. This is part of your work as a standing agent even though nobody's request mentions it. If the owner started this turn, finish their request first, then act on this and tell them; the silent-reply rule does not apply to that turn.";

/// What a line is owed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OwedKind {
    /// A ticket wait that fired; the key is its item's.
    Ticket,
    /// A decision a subscription found; the key is its notice's
    /// (`<server_id or local>/<ticket>/<decision>`).
    Decision,
    /// A due time that fired; the key is its item's.
    Due,
}

impl OwedKind {
    /// The kind's word in a receipt.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Ticket => "ticket",
            Self::Decision => "decision",
            Self::Due => "due",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        [Self::Ticket, Self::Decision, Self::Due]
            .into_iter()
            .find(|k| k.word() == word)
    }
}

/// Which line: `at_ms` is when it fired, or when the decision was made,
/// so a stale receipt never marks a later fire of the same item.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OwedRef {
    pub kind: OwedKind,
    pub key: String,
    pub at_ms: u64,
}

/// A line not handed over yet, as the record stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwedLine {
    pub r: OwedRef,
    pub at: SystemTime,
    /// The whole line, its prefix included.
    pub line: String,
    /// The decision notices a due line carries in brackets, which are
    /// handed over, and owed again, with it.
    pub also: Vec<OwedRef>,
}

/// What the core knows of a record's offer file. A record with no entry
/// may have anything there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Offered {
    /// Nothing is offered or claimed: a line may be typed.
    Empty,
    /// The offer was removed without asking whether it had been claimed.
    Withdrawn,
    /// This was written, and the helper may claim it at any moment.
    Out(OwedOffer),
}

/// An open, waiting item's ticket wait whose line the agent was not told.
pub(super) fn owed_fire(item: &Item) -> Option<&Fired> {
    if item.state != ItemState::Waiting {
        return None;
    }
    let fired = item.waits_on.as_ref()?.ticket.as_ref()?.fired.as_ref()?;
    fired.sent.is_none().then_some(fired)
}

/// An open, waiting item's due time that fired and whose line the agent
/// was not told.
fn owed_due(item: &Item) -> Option<&Fired> {
    if item.state != ItemState::Waiting {
        return None;
    }
    let fired = item.waits_on.as_ref()?.due_fired.as_ref()?;
    fired.sent.is_none().then_some(fired)
}

/// `key`'s due line while it is owed, with the notices it carries.
pub(super) fn owed_due_line(store: &ItemStore, key: &str) -> Option<OwedLine> {
    let key = &store.item(key)?.key;
    owed_lines(store)
        .into_iter()
        .find(|l| l.r.kind == OwedKind::Due && l.r.key == *key)
}

/// The notice of the decision `item`'s wait fired on, while it is owed.
fn owed_notice<'a>(store: &'a ItemStore, item: &Item) -> Option<&'a DecisionNotice> {
    let (host, ticket, decision) = decision_fire(item)?;
    store
        .notices
        .iter()
        .find(|n| n.owed() && n.is(host, ticket, decision))
}

/// `fired`'s line, and in brackets what the owed notice of the same
/// decision says, so the two are told as one and the notice never reads
/// as part of the line's `Then:`.
pub(super) fn with_notice(store: &ItemStore, item: &Item, fired: &Fired) -> String {
    match owed_notice(store, item) {
        Some(n) => format!("{} [{}]", fired.line, body(&n.line)),
        None => fired.line.clone(),
    }
}

/// `item`'s due line, `fired`, with every owed notice of the ticket it
/// also waited on that no line in `carried` has: the due time ended that
/// wait, so what the ticket asks is told in the same line.
fn due_line(store: &ItemStore, item: &Item, fired: &Fired, carried: &mut Vec<String>) -> OwedLine {
    let mut line = fired.line.clone();
    let mut also = Vec::new();
    if let Some(wait) = item.waits_on.as_ref().and_then(|w| w.ticket.as_ref()) {
        for n in store
            .notices
            .iter()
            .filter(|n| n.owed() && n.host == wait.host && n.ticket == wait.ticket)
        {
            let key = n.key();
            if carried.contains(&key) {
                continue;
            }
            let _ = write!(line, " [{}]", body(&n.line));
            carried.push(key);
            also.push(notice_ref(n));
        }
    }
    OwedLine {
        line,
        also,
        ..bare_due_line(item, fired)
    }
}

/// `item`'s due line, `fired`, without the notices [`due_line`] adds.
fn bare_due_line(item: &Item, fired: &Fired) -> OwedLine {
    OwedLine {
        r: OwedRef {
            kind: OwedKind::Due,
            key: item.key.clone(),
            at_ms: ms(fired.at),
        },
        at: fired.at,
        line: fired.line.clone(),
        also: Vec::new(),
    }
}

fn notice_ref(n: &DecisionNotice) -> OwedRef {
    OwedRef {
        kind: OwedKind::Decision,
        key: n.key(),
        at_ms: ms(n.at),
    }
}

/// `store`'s items `owed` finds a fire on, oldest fire first.
fn fires_by(store: &ItemStore, owed: fn(&Item) -> Option<&Fired>) -> Vec<(&Item, &Fired)> {
    let mut fires: Vec<(&Item, &Fired)> = store
        .items
        .iter()
        .filter_map(|item| Some((item, owed(item)?)))
        .collect();
    fires.sort_by(|(a, f), (b, g)| (f.at, &a.key).cmp(&(g.at, &b.key)));
    fires
}

/// Every line `store`'s agent is owed, oldest first. A decision a wait
/// fired on has no line of its own: the first such wait's line has it,
/// else the first due line of an item that waited on its ticket.
#[must_use]
pub fn owed_lines(store: &ItemStore) -> Vec<OwedLine> {
    let mut carried: Vec<String> = Vec::new();
    let mut lines: Vec<OwedLine> = Vec::new();
    for (item, fired) in fires_by(store, owed_fire) {
        let notice = owed_notice(store, item)
            .map(DecisionNotice::key)
            .filter(|k| !carried.contains(k));
        let line = if notice.is_some() {
            with_notice(store, item, fired)
        } else {
            fired.line.clone()
        };
        carried.extend(notice);
        lines.push(OwedLine {
            r: OwedRef {
                kind: OwedKind::Ticket,
                key: item.key.clone(),
                at_ms: ms(fired.at),
            },
            at: fired.at,
            line,
            also: Vec::new(),
        });
    }
    for (item, fired) in fires_by(store, owed_due) {
        lines.push(due_line(store, item, fired, &mut carried));
    }
    for n in store.notices.iter().filter(|n| n.owed()) {
        if !carried.contains(&n.key()) {
            lines.push(OwedLine {
                r: notice_ref(n),
                at: n.at,
                line: n.line.clone(),
                also: Vec::new(),
            });
        }
    }
    lines.sort_by(|a, b| (a.at, a.r.kind, &a.r.key).cmp(&(b.at, b.r.kind, &b.r.key)));
    lines
}

/// Marks the lines `refs` name handed over at `sent`, or owed again with
/// `None`. A line whose fire is not the one named, or that already stands
/// so, is left alone. A wait's line on a decision marks the decision's
/// notice with it. Whether anything changed.
pub fn mark_owed(store: &mut ItemStore, refs: &[OwedRef], sent: Option<SystemTime>) -> bool {
    let mut changed = false;
    for r in refs {
        changed |= match r.kind {
            OwedKind::Ticket => mark_fire(store, r, sent),
            OwedKind::Due => {
                let fired = store
                    .items
                    .iter_mut()
                    .find(|i| i.key == r.key)
                    .and_then(|i| i.waits_on.as_mut())
                    .and_then(|w| w.due_fired.as_mut())
                    .filter(|f| ms(f.at) == r.at_ms && f.sent.is_some() != sent.is_some());
                fired.map(|f| f.sent = sent).is_some()
            }
            OwedKind::Decision => {
                let notice = store.notices.iter_mut().find(|n| {
                    ms(n.at) == r.at_ms && n.sent.is_some() != sent.is_some() && n.key() == r.key
                });
                notice.map(|n| n.sent = sent).is_some()
            }
        };
    }
    changed
}

fn mark_fire(store: &mut ItemStore, r: &OwedRef, sent: Option<SystemTime>) -> bool {
    let Some(item) = store.items.iter_mut().find(|i| i.key == r.key) else {
        return false;
    };
    let fired = item
        .waits_on
        .as_mut()
        .and_then(|w| w.ticket.as_mut())
        .and_then(|t| t.fired.as_mut())
        .filter(|f| ms(f.at) == r.at_ms && f.sent.is_some() != sent.is_some());
    let Some(fired) = fired else {
        return false;
    };
    fired.sent = sent;
    let told = decision_fire(item).map(|(host, ticket, decision)| ToldDecision {
        host: host.map(str::to_owned),
        ticket: ticket.to_owned(),
        decision: decision.to_owned(),
    });
    if let Some(told) = told {
        match sent {
            Some(at) => tell(store, told, at),
            None => untell(store, &told),
        }
    }
    true
}

/// A line without the prefix every one starts with.
fn body(line: &str) -> &str {
    line.strip_prefix(EVENT_PREFIX)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(line)
        .trim()
}

/// The oldest of `lines` as one line, with which they are, and the
/// notices they carry: as many as fit `BATCH_BYTES`, and always the first.
/// One is returned as stored.
#[must_use]
pub fn batch(lines: &[OwedLine]) -> (String, Vec<OwedRef>) {
    let mut text = joined(&lines[..lines.len().min(1)]);
    let mut taken = lines.len().min(1);
    for n in 2..=lines.len() {
        let longer = joined(&lines[..n]);
        if longer.len() > BATCH_BYTES {
            break;
        }
        (text, taken) = (longer, n);
    }
    let refs = lines[..taken]
        .iter()
        .flat_map(|l| std::iter::once(&l.r).chain(&l.also))
        .cloned()
        .collect();
    (text, refs)
}

fn joined(lines: &[OwedLine]) -> String {
    match lines {
        [] => return String::new(),
        [only] => return only.line.clone(),
        _ => {}
    }
    let total = lines.len();
    let mut text = format!("{EVENT_PREFIX}: {total} events, oldest first.");
    for (n, line) in lines.iter().enumerate() {
        let _ = write!(text, " [{}/{total}] {}", n + 1, body(&line.line));
    }
    text
}

/// `refs` as an offer's receipt: `ticket:D1:<at_ms>`, space-separated.
#[must_use]
pub fn receipt(refs: &[OwedRef]) -> String {
    refs.iter()
        .map(|r| format!("{}:{}:{}", r.kind.word(), r.key, r.at_ms))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The lines a receipt names; a token that is not one is skipped.
#[must_use]
pub fn parse_receipt(receipt: &str) -> Vec<OwedRef> {
    receipt
        .split_whitespace()
        .filter_map(|token| {
            let (kind, rest) = token.split_once(':')?;
            let (key, at_ms) = rest.rsplit_once(':')?;
            Some(OwedRef {
                kind: OwedKind::parse(kind)?,
                key: key.to_owned(),
                at_ms: at_ms.parse().ok()?,
            })
        })
        .collect()
}

/// The offer file's contents for `lines`, or `None` when nothing is owed. The added words
/// are in brackets so they never read as the end of a line's `Then:`.
#[must_use]
pub fn offer_of(lines: &[OwedLine]) -> Option<OwedOffer> {
    if lines.is_empty() {
        return None;
    }
    let (text, refs) = batch(lines);
    Some(OwedOffer {
        receipt: receipt(&refs),
        text: format!("{text} ({SHOWN})"),
    })
}

impl AppCore {
    /// The standing records owed a line, for the host list to try again.
    pub(super) fn owed_records(&self) -> Vec<RecordId> {
        self.items
            .iter()
            .filter(|(_, s)| !owed_lines(s).is_empty())
            .filter_map(|(agent, _)| self.standing_record_named(agent))
            .collect()
    }

    /// The offer `id`'s file should hold now. It does not wait for the
    /// pane to be ready: a hook's output presses no keys.
    fn wanted_offer(&self, id: RecordId) -> Option<OwedOffer> {
        if !self.is_running(id) || self.claude_brief_pending(id) {
            return None;
        }
        offer_of(&owed_lines(self.items.get(&self.standing_agent_name(id)?)?))
    }

    /// Brings every Claude Code standing agent's offer file in line with
    /// its record, after each action, so nothing that changes what is
    /// owed has to think of the file. Codex runs no hooks and gets none.
    pub(super) fn sync_owed_offers(&mut self, out: &mut Out) {
        let agents: Vec<RecordId> = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| s.standing.is_some())
            .filter(|s| s.kind == SessionKind::Agent(AgentKind::ClaudeCode))
            .map(|s| s.id)
            .collect();
        for &id in &agents {
            let wanted = self.wanted_offer(id);
            let stands = match (self.offered.get(&id), &wanted) {
                (Some(Offered::Empty | Offered::Withdrawn), None) => true,
                (Some(Offered::Out(out)), Some(wanted)) => out == wanted,
                _ => false,
            };
            if stands {
                continue;
            }
            let now = wanted.clone().map_or(Offered::Withdrawn, Offered::Out);
            self.offered.insert(id, now);
            out.push(Effect::OfferOwed {
                record: id,
                offer: wanted,
            });
        }
        let gone: Vec<RecordId> = self
            .offered
            .keys()
            .filter(|id| !agents.contains(id))
            .copied()
            .collect();
        for id in gone {
            self.offered.remove(&id);
            self.owed_claims.remove(&id);
            out.push(Effect::DropOwedClaim { id });
            out.push(Effect::OfferOwed {
                record: id,
                offer: None,
            });
        }
    }

    /// The hook helper showed the lines `receipt` names. Marked in memory
    /// at once and not when the save lands: a `Stop` in the same poll is
    /// applied before any effect runs and would type them again. What a
    /// conversation the record was taken off was shown, the one there is
    /// now never saw, so those lines stay owed.
    pub(super) fn owed_shown(
        &mut self,
        id: RecordId,
        event: &SessionEvent,
        receipt: &str,
        out: &mut Out,
    ) {
        let Some(record) = self.session(id) else {
            return;
        };
        let replaced = Self::from_replaced(record, event);
        self.offered.remove(&id);
        self.owed_claims.remove(&id);
        out.push(Effect::DropOwedClaim { id });
        if replaced {
            return;
        }
        let Some(agent) = self.standing_agent_name(id) else {
            return;
        };
        let Some(mut store) = self.items.get(&agent).cloned() else {
            return;
        };
        if !mark_owed(&mut store, &parse_receipt(receipt), Some(event.at)) {
            return;
        }
        self.install_items(&agent, store.clone());
        // An earlier receipt's save, landing after this mark, would put
        // back a store without it.
        out.effects.retain(|e| {
            !matches!(e, Effect::SaveItems { agent: a, then: ItemsThen::Nothing, .. } if *a == agent)
        });
        out.push(Effect::SaveItems {
            agent,
            store,
            then: ItemsThen::Nothing,
        });
    }

    /// Types what `id` is owed as one line, when nothing else is owed
    /// first and a line typed now would arrive as its own prompt. The
    /// offer is taken back first (`owed_taken_back`). Marked sent and
    /// saved before it is typed, so a crash loses a line rather than
    /// repeating it; the save's landing types it (`type_ticket_line`).
    pub(super) fn deliver_owed_lines(&mut self, id: RecordId, now: SystemTime, out: &mut Out) {
        if self.is_codex(id) {
            self.deliver_codex_due(id, now, out);
            return;
        }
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
        let Some(mut store) = self.items.get(&agent).cloned() else {
            return;
        };
        let owed = owed_lines(&store);
        if owed.is_empty() {
            return;
        }
        if self.offered.get(&id) != Some(&Offered::Empty) {
            out.push(Effect::TakeBackOwed { id });
            return;
        }
        let (text, lines) = batch(&owed);
        mark_owed(&mut store, &lines, Some(now));
        self.install_items(&agent, store.clone());
        self.hold_in_hand(
            id,
            &text,
            Unsent::Owed {
                agent: agent.clone(),
                lines: lines.clone(),
            },
        );
        self.answer_typed.push(id);
        out.push(Effect::SaveItems {
            agent,
            store,
            then: ItemsThen::TicketType { id, text, lines },
        });
    }

    /// Types the due lines a Codex agent is owed, as one line and without
    /// the notices beside them: a ticket's and a decision's lines are found
    /// in its lists, never typed. Codex runs no hooks, so there is no offer
    /// to take back, and no `Stop` to clear `answer_typed`: the typed mark
    /// alone holds the next line off. The pane is read before the write
    /// (`Effect::SendDue`), and a refused one is owed again
    /// (`owed_refused`).
    fn deliver_codex_due(&mut self, id: RecordId, now: SystemTime, out: &mut Out) {
        if self.read_only
            || self.scheduled_writes.iter().any(|w| w.id == id)
            || !self.schedule_ready(id, now)
        {
            return;
        }
        let Some(agent) = self.standing_agent_name(id) else {
            return;
        };
        let Some(mut store) = self.items.get(&agent).cloned() else {
            return;
        };
        let owed: Vec<OwedLine> = fires_by(&store, owed_due)
            .into_iter()
            .map(|(item, fired)| bare_due_line(item, fired))
            .collect();
        if owed.is_empty() {
            return;
        }
        let (text, lines) = batch(&owed);
        mark_owed(&mut store, &lines, Some(now));
        self.install_items(&agent, store.clone());
        self.hold_in_hand(
            id,
            &text,
            Unsent::Owed {
                agent: agent.clone(),
                lines: lines.clone(),
            },
        );
        self.mark_typed(id, now, true);
        out.push(Effect::SaveItems {
            agent,
            store,
            then: ItemsThen::TicketType { id, text, lines },
        });
    }

    /// The write lane read a Codex pane and found no composer for `text`,
    /// so nothing was typed and its lines are owed again. The typed mark
    /// stays, so the next try waits out `TYPED_HOLD`.
    pub(super) fn owed_refused(&mut self, id: RecordId, text: &str, out: &mut Out) {
        let Some(at) = self
            .in_hand
            .iter()
            .position(|(r, t, u)| *r == id && t == text && matches!(u, Unsent::Owed { .. }))
        else {
            return;
        };
        if let (.., Unsent::Owed { agent, lines }) = self.in_hand.remove(at) {
            self.owed_unsent(agent, &lines, out);
        }
    }

    pub(super) fn is_codex(&self, id: RecordId) -> bool {
        self.session(id)
            .is_some_and(|s| s.kind == SessionKind::Agent(AgentKind::Codex))
    }

    /// The offer was removed so its lines could be typed. `claimed` says
    /// a helper has them: nothing is typed then, its receipt marks them,
    /// and the next host list asks again. A claim with no receipt for
    /// `CLAIM_HOLD` is a dead helper's, and its lines are typed after all.
    pub(super) fn owed_taken_back(
        &mut self,
        id: RecordId,
        claimed: bool,
        now: Clock,
        out: &mut Out,
    ) {
        if self.session(id).is_none() {
            return;
        }
        if claimed {
            let since = *self.owed_claims.entry(id).or_insert(now.mono);
            if now.mono.saturating_sub(since) < CLAIM_HOLD {
                return;
            }
            log::warn!("{}: a shown line was never acknowledged", id.host_name());
            out.push(Effect::DropOwedClaim { id });
        }
        self.owed_claims.remove(&id);
        self.offered.insert(id, Offered::Empty);
        self.deliver_owed_lines(id, now.wall, out);
    }

    /// The save ahead of typing `lines` failed, so nothing was typed. The
    /// file never held the mark; memory did.
    pub(super) fn owed_save_failed(&mut self, agent: &str, lines: &[OwedRef]) {
        if let Some(mut store) = self.items.get(agent).cloned()
            && mark_owed(&mut store, lines, None)
        {
            self.install_items(agent, store);
        }
    }

    /// The write of `lines` was refused, so they are owed again and the
    /// host list types them.
    pub(super) fn owed_unsent(&mut self, agent: String, lines: &[OwedRef], out: &mut Out) {
        let Some(mut store) = self.items.get(&agent).cloned() else {
            return;
        };
        if mark_owed(&mut store, lines, None) {
            out.push(Effect::SaveItems {
                agent,
                store,
                then: ItemsThen::Nothing,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn owed(key: &str, at_ms: u64, body: &str) -> OwedLine {
        OwedLine {
            r: OwedRef {
                kind: OwedKind::Ticket,
                key: key.into(),
                at_ms,
            },
            at: UNIX_EPOCH + Duration::from_millis(at_ms),
            line: format!("{EVENT_PREFIX}: {body}"),
            also: Vec::new(),
        }
    }

    #[test]
    fn a_due_lines_receipt_names_the_notices_it_carries() {
        let notice = OwedRef {
            kind: OwedKind::Decision,
            key: "local/t1/d3".into(),
            at_ms: 4,
        };
        let mut due = owed("D1", 5, "D1 is due. Then: x [decision d3]");
        due.r.kind = OwedKind::Due;
        due.also = vec![notice.clone()];
        let (_, refs) = batch(&[due.clone(), owed("D2", 6, "D2 b. Then: y")]);
        assert_eq!(
            receipt(&refs),
            "due:D1:5 decision:local/t1/d3:4 ticket:D2:6"
        );
        assert_eq!(parse_receipt(&receipt(&refs)), refs);
        assert_eq!(parse_receipt("due:D1:5"), [due.r]);
        assert_eq!(refs[1], notice);
    }

    #[test]
    fn a_batch_keeps_the_order_and_its_receipt_reads_back() {
        let lines = [
            owed("D9", 5, "D9 a. Then: x"),
            owed("D1.2", 5, "D1.2 b. Then: y"),
            owed("D10", 7, "D10 c. Then: z"),
        ];
        let (text, refs) = batch(&lines);
        assert_eq!(
            text,
            format!(
                "{EVENT_PREFIX}: 3 events, oldest first. [1/3] D9 a. Then: x [2/3] D1.2 b. Then: y [3/3] D10 c. Then: z"
            )
        );
        assert_eq!(receipt(&refs), "ticket:D9:5 ticket:D1.2:5 ticket:D10:7");
        assert_eq!(parse_receipt(&receipt(&refs)), refs);
        assert_eq!(batch(&lines[..1]).0, lines[0].line, "one is as stored");
        assert_eq!(batch(&[]), (String::new(), vec![]));
    }

    #[test]
    fn a_receipt_token_that_is_not_one_is_skipped() {
        let read = parse_receipt("other:D1:5 ticket:D2 ticket:D3:x junk ticket:D4:6");
        assert_eq!(receipt(&read), "ticket:D4:6");
        assert!(parse_receipt("").is_empty());
    }
}
