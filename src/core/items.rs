//! A standing agent's items: what waits on the owner (a question with
//! options, a to-do) and what waits on a time, an event or a ticket, each
//! with a key the owner can answer by (`D97 merge`). The agent writes
//! them with `switchboard-item` over `control.sock`; the owner reads them
//! on a working-set card and answers a question by tapping an option.
//!
//! The record is one file per agent, `<data dir>/standing-items/<name>.json`,
//! outside the agent's own directory so it is changed only through the
//! calls here. It is not a workspace, so it carries its own
//! [`ITEMS_SCHEMA_VERSION`]. A key is shown only after the write that made
//! it completed (`AppAction::ItemsSaved`), so every key the owner saw is
//! on disk.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use switchboard_control as wire;

use super::action::{AppAction, AppCore, Clock, Effect, HOST_RESTARTING, Out};
use super::model::{Activity, AgentKind, RecordId, SessionKind};
use super::ticket_waits::unsent_line;

/// Schema of an items file. A reader takes older versions; the adapter
/// refuses to write over a newer one.
pub const ITEMS_SCHEMA_VERSION: u32 = 3;

/// The data directory's folder that holds the items files.
pub const ITEMS_DIR: &str = "standing-items";

/// The letter every top-level key starts with.
const KEY_PREFIX: char = 'D';

const TITLE_MAX: usize = 200;
const BODY_MAX: usize = 4000;
const TEXT_MAX: usize = 1000;
const OPTIONS_MAX: usize = 6;
const WORD_MAX: usize = 24;
const LINKS_MAX: usize = 8;
const LINK_MAX: usize = 500;

/// The most characters an item's detail keeps. A whole file of items at
/// this size still saves in about 9 ms, and one detail with the rest of
/// `show` stays under the roughly 30,000 characters Claude Code shows a
/// command's output inline (`spikes/20261207-2015-item-detail-size`).
pub const DETAIL_MAX: usize = 16_000;

/// Where an item stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    /// A question for the owner, answered with one of its options.
    NeedsAnswer,
    /// Something the owner does.
    OwnerTodo,
    /// Waits on a time, an event or a ticket, then the agent does `next`.
    Waiting,
    Done,
    Dropped,
}

impl ItemState {
    /// Not done and not dropped.
    #[must_use]
    pub fn is_open(self) -> bool {
        !matches!(self, Self::Done | Self::Dropped)
    }

    /// The word the wire and the helper's list use.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::NeedsAnswer => "needs_answer",
            Self::OwnerTodo => "owner_todo",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Dropped => "dropped",
        }
    }
}

/// One option of a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemOption {
    /// One word, answered as `<key> <word>`.
    pub word: String,
    #[serde(default)]
    pub consequence: String,
    #[serde(default)]
    pub recommended: bool,
}

/// What a waiting item waits on, and what follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitsOn {
    #[serde(default)]
    pub due: Option<SystemTime>,
    /// A note of what the agent waits for; it never fires.
    #[serde(default)]
    pub event: Option<String>,
    pub next: String,
    /// The owner already agreed to `next`.
    #[serde(default)]
    pub authorized: bool,
    /// A Dispatch ticket whose change Switchboard watches for and types
    /// into the agent's session (`core::ticket_waits`).
    #[serde(default)]
    pub ticket: Option<TicketWait>,
}

/// The change of a ticket a wait ends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketWhat {
    /// A decision waits on the owner; also a park or a close.
    Decision,
    /// The ticket moved to another stage; also a park or a close.
    Stage,
    /// The ticket closed with every stage done; any other close ends
    /// the wait without its next step.
    Done,
    /// The ticket parked or closed short of that; a finish ends the
    /// wait without its next step.
    Failed,
}

impl TicketWhat {
    /// The word `--for` takes and the board shows.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Stage => "stage",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    /// The kind `word` names, if any.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        [Self::Decision, Self::Stage, Self::Done, Self::Failed]
            .into_iter()
            .find(|w| w.word() == word.trim().to_ascii_lowercase())
    }
}

/// A wait on a Dispatch ticket. Armed while its item is open and
/// waiting and `fired` is none; its line is owed while `fired.sent` is
/// none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketWait {
    pub ticket: String,
    /// The host the ticket runs on; `None` is this one, and the only
    /// one served.
    #[serde(default)]
    pub host: Option<String>,
    pub what: TicketWhat,
    /// The ticket's stage index when the wait was armed.
    #[serde(default)]
    pub stage: usize,
    /// The marks of earlier fires on this ticket, which never fire again.
    #[serde(default)]
    pub told: Vec<String>,
    #[serde(default)]
    pub fired: Option<Fired>,
}

/// A ticket wait that fired: the line for the agent, and when it was
/// typed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fired {
    pub at: SystemTime,
    /// What fired it (`d3`, `parked`, `closed`); moves to `told` when
    /// the wait is armed again on the same ticket.
    pub mark: String,
    pub line: String,
    #[serde(default)]
    pub sent: Option<SystemTime>,
}

/// How an answer reached the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnsweredBy {
    /// The owner typed it in the pane and the agent recorded it.
    Typed,
    /// The owner tapped an option on the board.
    Tapped,
}

/// An answer recorded and not yet carried out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemAnswer {
    pub words: String,
    pub by: AnsweredBy,
    pub at: SystemTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryKind {
    Asked,
    Answered,
    Changed,
    CarriedOut,
    Note,
}

impl HistoryKind {
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Asked => "asked",
            Self::Answered => "answered",
            Self::Changed => "changed",
            Self::CarriedOut => "carried_out",
            Self::Note => "note",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub at: SystemTime,
    pub kind: HistoryKind,
    pub text: String,
}

/// One item. A done or dropped item stays in the file, so its key is
/// never issued again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// `D97`; a child is `D97.2`. Stored upper-case.
    pub key: String,
    #[serde(default)]
    pub parent: Option<String>,
    /// The number the next child takes; never goes down.
    #[serde(default = "one")]
    pub next_child: u32,
    pub state: ItemState,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub options: Vec<ItemOption>,
    #[serde(default)]
    pub waits_on: Option<WaitsOn>,
    #[serde(default)]
    pub answer: Option<ItemAnswer>,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    #[serde(default)]
    pub links: Vec<String>,
    pub opened_at: SystemTime,
    #[serde(default)]
    pub closed_at: Option<SystemTime>,
    /// Long text the agent keeps beside the body, at most
    /// [`DETAIL_MAX`] characters.
    #[serde(default)]
    pub detail: String,
    /// How many characters the cap removed from `detail`; 0 when it is
    /// whole. A number rather than a marker in the text, so the text is
    /// only what the agent wrote.
    #[serde(default)]
    pub detail_left_out: usize,
}

fn one() -> u32 {
    1
}

impl Item {
    /// A waiting item whose due time has passed.
    #[must_use]
    pub fn is_due(&self, now: SystemTime) -> bool {
        self.state == ItemState::Waiting
            && self
                .waits_on
                .as_ref()
                .and_then(|w| w.due)
                .is_some_and(|due| due <= now)
    }

    pub(super) fn note(&mut self, at: SystemTime, kind: HistoryKind, text: impl Into<String>) {
        self.history.push(HistoryEntry {
            at,
            kind,
            text: text.into(),
        });
    }

    /// A recorded answer is carried out by the change that follows it.
    fn carry_out(&mut self, at: SystemTime) {
        if let Some(answer) = self.answer.take() {
            self.note(
                at,
                HistoryKind::CarriedOut,
                format!("carried out \"{}\"", answer.words),
            );
        }
    }
}

/// One agent's items file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemStore {
    pub schema_version: u32,
    /// The number the next top-level key takes; never goes down.
    #[serde(default = "one")]
    pub next: u32,
    #[serde(default)]
    pub items: Vec<Item>,
}

impl Default for ItemStore {
    fn default() -> Self {
        Self {
            schema_version: ITEMS_SCHEMA_VERSION,
            next: 1,
            items: Vec::new(),
        }
    }
}

impl ItemStore {
    /// The item filed under `key`, if there is one.
    #[must_use]
    pub fn item(&self, key: &str) -> Option<&Item> {
        let key = normal_key(key);
        self.items.iter().find(|i| i.key == key)
    }

    fn item_mut(&mut self, key: &str) -> Result<&mut Item, String> {
        let key = normal_key(key);
        self.items
            .iter_mut()
            .find(|i| i.key == key)
            .ok_or_else(|| format!("no item {key}"))
    }

    fn has_open_child(&self, key: &str) -> bool {
        self.items
            .iter()
            .any(|i| i.parent.as_deref() == Some(key) && i.state.is_open())
    }
}

/// A key as stored: trimmed and upper-case, so `d97` is `D97`.
#[must_use]
pub fn normal_key(key: &str) -> String {
    key.trim().to_ascii_uppercase()
}

/// A standing agent's name as its items file is keyed: lower-case,
/// since names are compared without case.
#[must_use]
pub fn agent_key(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// The one word a to-do is tapped with: the owner did it.
pub const DONE_WORD: &str = "done";

/// What the owner types to answer `key` with `word`, and what a tap
/// types for them: `d97 merge`.
#[must_use]
pub fn typed_answer(key: &str, word: &str) -> String {
    format!("{} {word}", key.to_ascii_lowercase())
}

/// The line that answers several items at once, each in the form of
/// [`typed_answer`], in the order given: `d5 file, d6 no, d7 file`.
#[must_use]
pub fn typed_batch(answers: &[(String, String)]) -> String {
    answers
        .iter()
        .map(|(key, word)| typed_answer(key, word))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `text` as one trimmed line of at most `max` characters, or an error
/// naming `what` when nothing is left.
fn line(text: &str, max: usize, what: &str) -> Result<String, String> {
    let first = text.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return Err(format!("{what} may not be blank"));
    }
    Ok(cut(first, max))
}

pub(super) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// A detail as kept: what [`detail`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Detail {
    text: String,
    /// Characters the cut removed.
    left_out: usize,
    /// Characters after trimming, before the cut.
    total: usize,
}

/// `given` with blank lines at the start and whitespace at the end
/// trimmed, then cut to [`DETAIL_MAX`]. Secret masking replaces whole
/// values only, so the cut falls on the last whitespace before the cap
/// rather than inside a word; with none it is a hard cut.
fn detail(given: &str) -> Detail {
    let mut start = 0;
    for line in given.split_inclusive('\n') {
        if !line.trim().is_empty() {
            break;
        }
        start += line.len();
    }
    let text = given[start..].trim_end();
    let total = text.chars().count();
    let Some((at, next)) = text.char_indices().nth(DETAIL_MAX) else {
        return Detail {
            text: text.to_owned(),
            left_out: 0,
            total,
        };
    };
    let hard = &text[..at];
    let kept = if next.is_whitespace() {
        hard.trim_end()
    } else {
        match hard.rfind(char::is_whitespace) {
            Some(space) if !hard[..space].trim_end().is_empty() => hard[..space].trim_end(),
            _ => hard,
        }
    };
    let kept_chars = kept.chars().count();
    Detail {
        text: kept.to_owned(),
        left_out: total - kept_chars,
        total,
    }
}

impl Detail {
    /// The reply's line saying what was kept.
    fn reply_line(&self) -> String {
        if self.left_out == 0 {
            format!("detail stored: {} characters", self.total)
        } else {
            format!(
                "detail cut: kept {} of {} characters (the limit is {DETAIL_MAX})",
                self.total - self.left_out,
                self.total
            )
        }
    }
}

fn options(given: Vec<wire::ItemOptionView>) -> Result<Vec<ItemOption>, String> {
    if given.len() > OPTIONS_MAX {
        return Err(format!("an item takes at most {OPTIONS_MAX} options"));
    }
    let mut kept: Vec<ItemOption> = Vec::with_capacity(given.len());
    for option in given {
        let word = option.word.trim().to_ascii_lowercase();
        // A comma would make a line of several answers, `d5 a, d6 b`,
        // ambiguous.
        if word.is_empty() || word.chars().any(|c| c.is_whitespace() || c == ',') {
            return Err("an option is one word, with no spaces or commas".into());
        }
        if word.chars().count() > WORD_MAX {
            return Err(format!("an option's word is at most {WORD_MAX} characters"));
        }
        if kept.iter().any(|k| k.word == word) {
            return Err(format!("the option {word} is given twice"));
        }
        kept.push(ItemOption {
            word,
            consequence: cut(option.consequence.trim(), TITLE_MAX),
            recommended: option.recommended,
        });
    }
    if kept.iter().filter(|o| o.recommended).count() > 1 {
        return Err("at most one option is recommended".into());
    }
    Ok(kept)
}

fn links(given: Vec<String>) -> Result<Vec<String>, String> {
    if given.len() > LINKS_MAX {
        return Err(format!("an item takes at most {LINKS_MAX} links"));
    }
    given
        .into_iter()
        .map(|l| line(&l, LINK_MAX, "a link"))
        .collect()
}

fn due_time(text: &str) -> Result<SystemTime, String> {
    let parsed = chrono::DateTime::parse_from_rfc3339(text.trim())
        .map_err(|e| format!("--due {text:?} is not an RFC 3339 time: {e}"))?;
    let ms = u64::try_from(parsed.timestamp_millis())
        .map_err(|_| format!("--due {text:?} is before 1970"))?;
    Ok(UNIX_EPOCH + Duration::from_millis(ms))
}

/// Milliseconds since the epoch, as the wire carries times.
#[must_use]
pub fn ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `t` in RFC 3339 at UTC, to the second.
#[must_use]
pub fn rfc3339(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Apply one call to a copy of `store`: the new store and the line the
/// helper prints, or why the call is refused. Nothing changes on a
/// refusal.
///
/// # Errors
/// The call breaks a rule: a child of a closed item, a question with no
/// options, a second answer, a wait with nothing to wait on, a close
/// while a child is open, an unknown key.
pub fn apply(
    store: &ItemStore,
    call: wire::ItemCall,
    now: SystemTime,
) -> Result<(ItemStore, String), String> {
    apply_armed(store, call, now, None)
}

/// [`apply`] with the ticket wait the core armed for a `wait` call
/// that names a ticket; such a call is refused without one, since only
/// the core can read the ticket's state.
///
/// # Errors
/// As [`apply`].
pub fn apply_armed(
    store: &ItemStore,
    call: wire::ItemCall,
    now: SystemTime,
    armed: Option<TicketWait>,
) -> Result<(ItemStore, String), String> {
    let mut next = store.clone();
    let reply = match call {
        wire::ItemCall::Open {
            parent,
            title,
            body,
            options,
            todo,
            links,
            detail,
        } => {
            let opening = Opening {
                parent,
                title,
                body,
                options,
                todo,
                links,
                detail,
            };
            open(&mut next, opening, now)?
        }
        wire::ItemCall::Amend {
            key,
            title,
            body,
            detail,
            options,
            recommend,
        } => {
            let amending = Amending {
                title,
                body,
                detail,
                options,
                recommend,
            };
            amend(&mut next, &key, amending, now)?
        }
        wire::ItemCall::Answer { key, words } => answer(&mut next, &key, &words, now)?,
        wire::ItemCall::Wait {
            key,
            due,
            event,
            next: then,
            authorized,
            note,
            ticket,
            ..
        } => {
            if ticket.is_some() && armed.is_none() {
                return Err("a wait on a ticket is armed only through Switchboard".into());
            }
            let waiting = Waiting {
                due,
                event,
                then,
                authorized,
                note,
                ticket: armed,
            };
            wait(&mut next, &key, waiting, now)?
        }
        wire::ItemCall::Done { key, note } => close(&mut next, &key, ItemState::Done, note, now)?,
        wire::ItemCall::Drop { key, note } => {
            close(&mut next, &key, ItemState::Dropped, note, now)?
        }
        wire::ItemCall::Note { key, text } => {
            let text = cut(text.trim(), TEXT_MAX);
            if text.is_empty() {
                return Err("a note may not be blank".into());
            }
            let item = next.item_mut(&key)?;
            item.note(now, HistoryKind::Note, text);
            format!("{} noted", item.key)
        }
    };
    Ok((next, reply))
}

/// An `open` call's fields.
struct Opening {
    parent: Option<String>,
    title: String,
    body: String,
    options: Vec<wire::ItemOptionView>,
    todo: bool,
    links: Vec<String>,
    detail: String,
}

/// A new item, or a child of an open one; its key comes from the
/// counter, which only goes up.
fn open(store: &mut ItemStore, call: Opening, now: SystemTime) -> Result<String, String> {
    let title = line(&call.title, TITLE_MAX, "a title")?;
    let body = cut(call.body.trim(), BODY_MAX);
    let options = options(call.options)?;
    let links = links(call.links)?;
    let kept = detail(&call.detail);
    let state = match (options.is_empty(), call.todo) {
        (false, false) => ItemState::NeedsAnswer,
        (true, true) => ItemState::OwnerTodo,
        (false, true) => return Err("a to-do takes no options".into()),
        (true, false) => {
            return Err(
                "give --option for a question to the owner, or --todo for something the owner does"
                    .into(),
            );
        }
    };
    let key = if let Some(parent) = call.parent {
        let parent = store.item_mut(&parent)?;
        if !parent.state.is_open() {
            return Err(format!(
                "{} is closed; a child needs an open item",
                parent.key
            ));
        }
        let key = format!("{}.{}", parent.key, parent.next_child);
        parent.next_child += 1;
        key
    } else {
        let key = format!("{KEY_PREFIX}{}", store.next);
        store.next += 1;
        key
    };
    let parent = key.rsplit_once('.').map(|(p, _)| p.to_owned());
    store.items.push(Item {
        key: key.clone(),
        parent,
        next_child: 1,
        state,
        title: title.clone(),
        body,
        options,
        waits_on: None,
        answer: None,
        history: vec![HistoryEntry {
            at: now,
            kind: HistoryKind::Asked,
            text: title,
        }],
        links,
        opened_at: now,
        closed_at: None,
        detail: kept.text.clone(),
        detail_left_out: kept.left_out,
    });
    // The key stays the first line: it is what the agent quotes.
    if call.detail.is_empty() {
        Ok(key)
    } else {
        Ok(format!("{key}\n{}", kept.reply_line()))
    }
}

/// The owner's typed answer, recorded by the agent; refused when one is
/// already recorded, typed or tapped.
fn answer(
    store: &mut ItemStore,
    key: &str,
    words: &str,
    now: SystemTime,
) -> Result<String, String> {
    let words = line(words, TEXT_MAX, "an answer")?;
    let item = store.item_mut(key)?;
    // Checked first so a to-do tapped done tells the agent to close it.
    if let Some(answer) = &item.answer {
        let by = match answer.by {
            AnsweredBy::Typed => "typed",
            AnsweredBy::Tapped => "tapped",
        };
        return Err(format!(
            "{} is already recorded as {by} ({:?}); carry it out",
            item.key, answer.words
        ));
    }
    if item.state != ItemState::NeedsAnswer {
        return Err(format!(
            "{} is not a question waiting for an answer",
            item.key
        ));
    }
    item.answer = Some(ItemAnswer {
        words: words.clone(),
        by: AnsweredBy::Typed,
        at: now,
    });
    item.note(now, HistoryKind::Answered, format!("typed \"{words}\""));
    Ok(format!("{} answered {words:?}; carry it out", item.key))
}

/// A `wait` call's fields.
struct Waiting {
    due: Option<String>,
    event: Option<String>,
    then: String,
    authorized: bool,
    note: Option<String>,
    ticket: Option<TicketWait>,
}

/// The item waits on a time, an event or a ticket, then `then` is
/// done; a recorded answer is carried out by it. A new wait replaces
/// the item's last one, a ticket wait included.
fn wait(
    store: &mut ItemStore,
    key: &str,
    call: Waiting,
    now: SystemTime,
) -> Result<String, String> {
    let due = call.due.as_deref().map(due_time).transpose()?;
    let event = call
        .event
        .filter(|e| !e.trim().is_empty())
        .map(|e| line(&e, TITLE_MAX, "an event"))
        .transpose()?;
    if due.is_none() && event.is_none() && call.ticket.is_none() {
        return Err("a wait needs --due, --on or --on-ticket".into());
    }
    let then = line(&call.then, TITLE_MAX, "--then")?;
    let item = store.item_mut(key)?;
    if !item.state.is_open() {
        return Err(format!("{} is closed", item.key));
    }
    item.carry_out(now);
    item.state = ItemState::Waiting;
    let on: Vec<String> = [
        due.map(rfc3339),
        event.clone(),
        call.ticket
            .as_ref()
            .map(|t| format!("ticket {} ({})", t.ticket, t.what.word())),
    ]
    .into_iter()
    .flatten()
    .collect();
    let on = on.join(" or ");
    item.waits_on = Some(WaitsOn {
        due,
        event,
        next: then.clone(),
        authorized: call.authorized,
        ticket: call.ticket,
    });
    let mut text = format!("waiting on {on}, then {then}");
    if let Some(note) = call.note.filter(|n| !n.trim().is_empty()) {
        text.push_str(": ");
        text.push_str(&cut(note.trim(), TEXT_MAX));
    }
    item.note(now, HistoryKind::Changed, text);
    Ok(format!("{} waiting", item.key))
}

/// An `amend` call's fields.
struct Amending {
    title: Option<String>,
    body: Option<String>,
    detail: Option<String>,
    options: Vec<wire::ItemOptionView>,
    recommend: Option<String>,
}

/// An option list as an amend line keeps it: every word, its mark and
/// what it does.
fn options_text(options: &[ItemOption]) -> String {
    options
        .iter()
        .map(|o| {
            let mut text = o.word.clone();
            if o.recommended {
                text.push_str(" (recommended)");
            }
            if !o.consequence.is_empty() {
                let _ = write!(text, ": {}", o.consequence);
            }
            text
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The option list an amend leaves: the new one, or the old one with
/// the mark moved. Refused under an answer not yet carried out, on a
/// to-do, and for a recommendation naming no option.
fn amended_options(
    item: &Item,
    new_options: Option<Vec<ItemOption>>,
    recommend: Option<&str>,
) -> Result<Vec<ItemOption>, String> {
    if new_options.is_none() && recommend.is_none() {
        return Ok(item.options.clone());
    }
    if item.answer.is_some() {
        return Err(format!(
            "{} has an answer recorded and not yet carried out; its options stay as the owner saw them",
            item.key
        ));
    }
    if new_options.is_some() && item.state == ItemState::OwnerTodo {
        return Err("a to-do takes no options".into());
    }
    let mut options = new_options.unwrap_or_else(|| item.options.clone());
    if let Some(word) = recommend {
        if !options.iter().any(|o| o.word == word) {
            return Err(format!(
                "--recommend {word} names no option of {}",
                item.key
            ));
        }
        for option in &mut options {
            option.recommended = option.word == word;
        }
    }
    Ok(options)
}

/// Changes an open item's title, body, detail or options, with one
/// history line holding what was there before. The state, the answer and
/// the links are left alone. Options cannot change under an answer not
/// yet carried out: the owner chose from the list they saw.
fn amend(
    store: &mut ItemStore,
    key: &str,
    call: Amending,
    now: SystemTime,
) -> Result<String, String> {
    let title = call
        .title
        .as_deref()
        .map(|t| line(t, TITLE_MAX, "a title"))
        .transpose()?;
    let body = call.body.as_deref().map(|b| cut(b.trim(), BODY_MAX));
    let given_detail = call.detail.as_deref().is_some_and(|d| !d.is_empty());
    let kept = call.detail.as_deref().map(detail);
    let new_options = if call.options.is_empty() {
        None
    } else {
        Some(options(call.options)?)
    };
    let recommend = call
        .recommend
        .map(|r| r.trim().to_ascii_lowercase())
        .filter(|r| !r.is_empty());
    let item = store.item_mut(key)?;
    if !item.state.is_open() {
        return Err(format!("{} is closed; it cannot be amended", item.key));
    }
    if title.is_none()
        && body.is_none()
        && kept.is_none()
        && new_options.is_none()
        && recommend.is_none()
    {
        return Err(
            "nothing to amend: give --title, --body, --detail-file, --option or --recommend".into(),
        );
    }
    let options = amended_options(item, new_options, recommend.as_deref())?;
    let mut changed: Vec<&str> = Vec::new();
    let mut was: Vec<String> = Vec::new();
    if let Some(title) = title.filter(|t| *t != item.title) {
        was.push(format!("title was \"{}\"", item.title));
        changed.push("title");
        item.title = title;
    }
    if options != item.options {
        was.push(format!("options were {}", options_text(&item.options)));
        changed.push("options");
        item.options = options;
    }
    if let Some(body) = body.filter(|b| *b != item.body) {
        if item.body.is_empty() {
            was.push("body was empty".to_owned());
        } else {
            was.push(format!("body was: {}", item.body));
        }
        changed.push("body");
        item.body = body;
    }
    let detail_line = kept
        .as_ref()
        .filter(|_| given_detail)
        .map(Detail::reply_line);
    if let Some(kept) = kept.filter(|k| k.text != item.detail || k.left_out != item.detail_left_out)
    {
        // The old detail is not kept, so each edit does not grow the
        // file by a whole detail.
        let before = item.detail.chars().count();
        was.push(match (before, kept.text.is_empty()) {
            (0, _) => "detail added".to_owned(),
            (n, true) => format!("detail removed (was {n} characters)"),
            (n, false) => format!("detail changed (was {n} characters)"),
        });
        changed.push("detail");
        item.detail = kept.text;
        item.detail_left_out = kept.left_out;
    }
    if changed.is_empty() {
        return Err(format!("nothing changed on {}", item.key));
    }
    item.note(
        now,
        HistoryKind::Changed,
        format!("amended: {}", was.join("; ")),
    );
    let mut reply = format!("{} amended: {}", item.key, changed.join(", "));
    if let Some(line) = detail_line {
        reply.push('\n');
        reply.push_str(&line);
    }
    Ok(reply)
}

fn close(
    store: &mut ItemStore,
    key: &str,
    state: ItemState,
    note: Option<String>,
    now: SystemTime,
) -> Result<String, String> {
    let key = normal_key(key);
    if store.has_open_child(&key) {
        return Err(format!("{key} has an open child; close it first"));
    }
    let item = store.item_mut(&key)?;
    if !item.state.is_open() {
        return Err(format!("{} is already closed", item.key));
    }
    item.carry_out(now);
    item.state = state;
    item.closed_at = Some(now);
    let word = state.word();
    let text = match note.filter(|n| !n.trim().is_empty()) {
        Some(note) => format!("{word}: {}", cut(note.trim(), TEXT_MAX)),
        None => word.to_owned(),
    };
    item.note(now, HistoryKind::Changed, text);
    Ok(format!("{} {word}", item.key))
}

/// The record of a tap: the answer recorded as tapped, before anything
/// is typed into the pane. A question takes one of its options; a to-do
/// takes [`DONE_WORD`], which the agent carries out by closing it.
///
/// # Errors
/// The item is missing, neither a question nor a to-do, already
/// answered, or `word` is not one it takes.
pub fn tap(store: &ItemStore, key: &str, word: &str, now: SystemTime) -> Result<ItemStore, String> {
    let mut next = store.clone();
    let item = next.item_mut(key)?;
    if !matches!(item.state, ItemState::NeedsAnswer | ItemState::OwnerTodo) {
        return Err(format!("{} is not waiting on the owner", item.key));
    }
    if item.answer.is_some() {
        return Err(format!("{} is already answered", item.key));
    }
    let takes = match item.state {
        ItemState::OwnerTodo => word == DONE_WORD,
        _ => item.options.iter().any(|o| o.word == word),
    };
    if !takes {
        return Err(format!("{word} is not an option of {}", item.key));
    }
    item.answer = Some(ItemAnswer {
        words: word.to_owned(),
        by: AnsweredBy::Tapped,
        at: now,
    });
    item.note(now, HistoryKind::Answered, format!("tapped \"{word}\""));
    Ok(next)
}

/// One item as the wire carries it.
#[must_use]
pub fn item_view(item: &Item, now: SystemTime) -> wire::ItemView {
    wire::ItemView {
        key: item.key.clone(),
        parent: item.parent.clone(),
        state: item.state.word().to_owned(),
        title: item.title.clone(),
        body: item.body.clone(),
        options: item
            .options
            .iter()
            .map(|o| wire::ItemOptionView {
                word: o.word.clone(),
                consequence: o.consequence.clone(),
                recommended: o.recommended,
            })
            .collect(),
        waits_on: item.waits_on.as_ref().map(|w| wire::ItemWaitView {
            due_ms: w.due.map(ms),
            event: w.event.clone(),
            next: w.next.clone(),
            authorized: w.authorized,
            ticket: w.ticket.as_ref().map(|t| wire::ItemTicketWaitView {
                ticket: t.ticket.clone(),
                host: t.host.clone(),
                what: t.what.word().to_owned(),
                fired: t.fired.as_ref().map(|f| f.line.clone()),
                fired_ms: t.fired.as_ref().map(|f| ms(f.at)),
                sent_ms: t.fired.as_ref().and_then(|f| f.sent).map(ms),
            }),
        }),
        due: item.is_due(now),
        answer: item.answer.as_ref().map(|a| wire::ItemAnswerView {
            words: a.words.clone(),
            by: match a.by {
                AnsweredBy::Typed => "typed",
                AnsweredBy::Tapped => "tapped",
            }
            .to_owned(),
            at_ms: ms(a.at),
        }),
        history: history(item),
        links: item.links.clone(),
        opened_ms: ms(item.opened_at),
        closed_ms: item.closed_at.map(ms),
        detail: item.detail.clone(),
        detail_left_out: u64::try_from(item.detail_left_out).unwrap_or(u64::MAX),
    }
}

/// An item's history as the wire carries it. An item stored with no
/// `asked` line gets one from its opening, so every read starts with it;
/// nothing is written.
fn history(item: &Item) -> Vec<wire::ItemHistoryView> {
    let asked = (!item.history.iter().any(|h| h.kind == HistoryKind::Asked)).then(|| {
        wire::ItemHistoryView {
            at_ms: ms(item.opened_at),
            kind: HistoryKind::Asked.word().to_owned(),
            text: item.title.clone(),
        }
    });
    asked
        .into_iter()
        .chain(item.history.iter().map(|h| wire::ItemHistoryView {
            at_ms: ms(h.at),
            kind: h.kind.word().to_owned(),
            text: h.text.clone(),
        }))
        .collect()
}

/// A time the wire carries, as RFC 3339 at UTC.
fn at(ms_: u64) -> String {
    rfc3339(UNIX_EPOCH + Duration::from_millis(ms_))
}

/// Line breaks as one kind: `CommonMark` ends a line at a lone `\r`, and
/// `str::lines` does not.
fn breaks(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Text meant to be one line, with any break left in it as a space.
pub(super) fn one_line(text: &str) -> String {
    breaks(text).replace('\n', " ")
}

/// `text`'s lines after the first, each started with `prefix`.
fn continued(text: &str, prefix: &str) -> String {
    breaks(text).replace('\n', &format!("\n{prefix}"))
}

/// Every line of `text` started with `prefix`.
fn prefixed(text: &str, prefix: &str) -> String {
    breaks(text)
        .split('\n')
        .map(|l| {
            if l.is_empty() {
                prefix.trim_end().to_owned()
            } else {
                format!("{prefix}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Which items `list` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListFilter {
    /// Every item, open ones first.
    All,
    /// Items not done and not dropped.
    Open,
    /// Waiting items past their due time.
    Due,
    /// Done and dropped items, oldest close first, closed at or after
    /// `since` when given.
    Closed { since: Option<SystemTime> },
}

/// Whether `needle` (already lower-case) is in the item's title, body,
/// detail, current answer or any history line.
fn found(item: &wire::ItemView, needle: &str) -> bool {
    let has = |text: &str| text.to_lowercase().contains(needle);
    has(&item.title)
        || has(&item.body)
        || has(&item.detail)
        || item.answer.as_ref().is_some_and(|a| has(&a.words))
        || item.history.iter().any(|h| has(&h.text))
}

/// [`ItemState::is_open`] for a view, which carries the state's word.
fn is_open(item: &wire::ItemView) -> bool {
    item.state != ItemState::Done.word() && item.state != ItemState::Dropped.word()
}

/// The helper's `list`: one line per item. Runs over views already
/// masked, so a search cannot find a secret's value and no line splits
/// one.
#[must_use]
pub fn list_text(items: &[wire::ItemView], filter: ListFilter, search: Option<&str>) -> String {
    let needle = search
        .map(str::to_lowercase)
        .filter(|n| !n.trim().is_empty());
    let mut items: Vec<&wire::ItemView> = items
        .iter()
        .filter(|i| match filter {
            ListFilter::All => true,
            ListFilter::Open => is_open(i),
            ListFilter::Due => i.due,
            ListFilter::Closed { since } => {
                !is_open(i) && since.is_none_or(|s| i.closed_ms.is_some_and(|c| c >= ms(s)))
            }
        })
        .filter(|i| needle.as_deref().is_none_or(|n| found(i, n)))
        .collect();
    if let ListFilter::Closed { .. } = filter {
        items.sort_by_key(|i| i.closed_ms);
    } else {
        items.sort_by_key(|i| !is_open(i));
    }
    if items.is_empty() {
        return "no items".to_owned();
    }
    items
        .into_iter()
        .map(list_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn list_line(i: &wire::ItemView) -> String {
    let mut line = format!("{} [{}] {}", i.key, i.state, one_line(&i.title));
    if !i.options.is_empty() && i.state == ItemState::NeedsAnswer.word() {
        let words: Vec<String> = i
            .options
            .iter()
            .map(|o| {
                if o.recommended {
                    format!("{}*", one_line(&o.word))
                } else {
                    one_line(&o.word)
                }
            })
            .collect();
        let _ = write!(line, " ({})", words.join(" | "));
    }
    if let Some(answer) = &i.answer {
        let _ = write!(
            line,
            " ANSWERED \"{}\", not yet carried out",
            one_line(&answer.words)
        );
    }
    if let (true, Some(w)) = (i.state == ItemState::Waiting.word(), &i.waits_on) {
        if let Some(due) = w.due_ms {
            let _ = write!(line, " due {}", at(due));
        }
        if let Some(event) = &w.event {
            let _ = write!(line, " on {}", one_line(event));
        }
        if let Some(t) = &w.ticket {
            let _ = write!(line, " on ticket {} ({})", one_line(&t.ticket), t.what);
            if t.fired.is_some() {
                line.push_str(" FIRED");
            }
        }
        let _ = write!(line, " then {}", one_line(&w.next));
    }
    if i.due {
        line.push_str(" DUE");
    }
    line
}

/// The owner's answer as `show` states it: the one recorded now, else
/// the last one in the history, with when it was carried out.
struct OwnersAnswer {
    /// `typed "..." (as the agent recorded it) at <t>` and the like.
    said: String,
    /// `None` when no answer was ever recorded.
    carried_out: Option<String>,
}

fn owners_answer(item: &wire::ItemView) -> OwnersAnswer {
    let describe = |by: &str, words: &str, at_ms: u64| match by {
        "typed" => format!(
            "typed \"{}\" (as the agent recorded it) at {}",
            one_line(words),
            at(at_ms)
        ),
        "tapped" => format!("tapped the option \"{}\" at {}", one_line(words), at(at_ms)),
        other => format!("{other} \"{}\" at {}", one_line(words), at(at_ms)),
    };
    if let Some(answer) = &item.answer {
        return OwnersAnswer {
            said: describe(&answer.by, &answer.words, answer.at_ms),
            carried_out: Some("not yet".to_owned()),
        };
    }
    let Some(index) = item
        .history
        .iter()
        .rposition(|h| h.kind == HistoryKind::Answered.word())
    else {
        return OwnersAnswer {
            said: "none recorded".to_owned(),
            carried_out: None,
        };
    };
    let entry = &item.history[index];
    // `typed "words"`; a line stored before quoting changed holds the
    // words escaped, and is shown as it is.
    let said = entry
        .text
        .split_once(' ')
        .and_then(|(by, rest)| {
            let words = rest.strip_prefix('"')?.strip_suffix('"')?;
            Some(describe(by, words, entry.at_ms))
        })
        .unwrap_or_else(|| format!("{} at {}", one_line(&entry.text), at(entry.at_ms)));
    let carried_out = item.history[index..]
        .iter()
        .find(|h| h.kind == HistoryKind::CarriedOut.word())
        .map_or_else(
            || "not recorded".to_owned(),
            |h| format!("at {}", at(h.at_ms)),
        );
    OwnersAnswer {
        said,
        carried_out: Some(carried_out),
    }
}

/// A history line as `show` and `export` name it.
fn history_line(h: &wire::ItemHistoryView) -> String {
    match h.kind.as_str() {
        "asked" => format!("opened: {}", h.text),
        "answered" => format!("answered: {}", h.text),
        "note" => format!("note: {}", h.text),
        _ => h.text.clone(),
    }
}

/// The close note of a closed item: its last `changed` line.
fn closed_line(item: &wire::ItemView) -> Option<&str> {
    if is_open(item) {
        return None;
    }
    item.history
        .iter()
        .rev()
        .find(|h| h.kind == HistoryKind::Changed.word())
        .map(|h| h.text.as_str())
}

/// The lines `show` and `export` share, in order, each a label and its
/// text. `multi` marks text that may hold several lines.
struct Field {
    label: String,
    text: String,
    multi: bool,
}

fn fields(item: &wire::ItemView) -> Vec<Field> {
    let mut out = Vec::new();
    let mut push = |label: &str, text: String, multi: bool| {
        out.push(Field {
            label: label.to_owned(),
            text,
            multi,
        });
    };
    if let Some(parent) = &item.parent {
        push("sub-item of", parent.clone(), false);
    }
    push("opened", at(item.opened_ms), false);
    if let Some(closed) = item.closed_ms {
        push("closed at", at(closed), false);
    }
    let answer = owners_answer(item);
    push("owner's answer", answer.said, false);
    if let Some(carried) = answer.carried_out {
        push("carried out", carried, false);
    }
    if let Some(note) = closed_line(item) {
        push("closed", note.to_owned(), true);
    }
    if let (true, Some(w)) = (item.state == ItemState::Waiting.word(), &item.waits_on) {
        if let Some(due) = w.due_ms {
            push(
                "due",
                format!("{}{}", at(due), if item.due { " (DUE)" } else { "" }),
                false,
            );
        }
        if let Some(event) = &w.event {
            push("event", one_line(event), false);
        }
        if let Some(t) = &w.ticket {
            push(
                "ticket",
                format!("{} ({})", one_line(&t.ticket), t.what),
                false,
            );
            if let Some(fired) = &t.fired {
                push("fired", one_line(fired), false);
            }
        }
        push("then", one_line(&w.next), false);
        push(
            "authorized",
            if w.authorized { "yes" } else { "no" }.to_owned(),
            false,
        );
    }
    out
}

fn option_line(o: &wire::ItemOptionView) -> String {
    let mut text = one_line(&o.word);
    if o.recommended {
        text.push_str(" (recommended)");
    }
    if !o.consequence.is_empty() {
        let _ = write!(text, ": {}", o.consequence);
    }
    text
}

/// The helper's `show`: one item, its decision first, so it is in the
/// first lines even when a long history pushes the output past what the
/// agent sees inline; the detail last and whole.
#[must_use]
pub fn show_text(item: &wire::ItemView) -> String {
    const MORE: &str = "    ";
    let mut out = format!("{} [{}] {}", item.key, item.state, one_line(&item.title));
    for field in fields(item) {
        let text = if field.multi {
            continued(&field.text, MORE)
        } else {
            one_line(&field.text)
        };
        let _ = write!(out, "\n{}: {text}", field.label);
    }
    if !item.options.is_empty() {
        out.push_str("\noptions:");
        for option in &item.options {
            let _ = write!(out, "\n  {}", continued(&option_line(option), MORE));
        }
    }
    if !item.links.is_empty() {
        out.push_str("\nlinks:");
        for link in &item.links {
            let _ = write!(out, "\n  {}", one_line(link));
        }
    }
    if !item.body.is_empty() {
        let _ = write!(out, "\nbody:\n{}", prefixed(&item.body, "  "));
    }
    out.push_str("\nhistory:");
    for h in &item.history {
        let _ = write!(
            out,
            "\n  {} {}",
            at(h.at_ms),
            continued(&history_line(h), MORE)
        );
    }
    if !item.detail.is_empty() {
        if item.detail_left_out > 0 {
            let _ = write!(
                out,
                "\ndetail (cut: {} characters left out):",
                item.detail_left_out
            );
        } else {
            out.push_str("\ndetail:");
        }
        let _ = write!(out, "\n{}", breaks(&item.detail));
    }
    out
}

/// The helper's `export` as markdown. Everything an agent wrote is
/// quoted (every line started with `>`), so a heading or an open fence
/// in it stays inside the quote and the export keeps one heading per
/// item.
#[must_use]
pub fn export_text(agent: &str, items: &[wire::ItemView], since: Option<SystemTime>) -> String {
    let mut out = format!(
        "# Items of {agent}\n\nOnly the secret values of the environment sets granted to this agent and its project are masked; everything else is as written. Treat this export as private.\n"
    );
    for item in exported(items, since) {
        let _ = write!(
            out,
            "\n## {} — {}\n\n- state: {}\n",
            item.key,
            one_line(&item.title),
            item.state
        );
        for field in fields(item) {
            let text = if field.multi {
                continued(&field.text, "> ")
            } else {
                one_line(&field.text)
            };
            let _ = writeln!(out, "- {}: {text}", field.label);
        }
        if !item.options.is_empty() {
            out.push_str("\n### options\n\n");
            for option in &item.options {
                let _ = writeln!(out, "- {}", continued(&option_line(option), "> "));
            }
        }
        if !item.links.is_empty() {
            out.push_str("\n### links\n\n");
            for link in &item.links {
                let _ = writeln!(out, "- {}", one_line(link));
            }
        }
        if !item.body.is_empty() {
            let _ = write!(out, "\n### body\n\n{}\n", prefixed(&item.body, "> "));
        }
        out.push_str("\n### history\n\n");
        for h in &item.history {
            let _ = writeln!(
                out,
                "- {} {}",
                at(h.at_ms),
                continued(&history_line(h), "> ")
            );
        }
        if !item.detail.is_empty() {
            let cut = if item.detail_left_out > 0 {
                format!(" (cut: {} characters left out)", item.detail_left_out)
            } else {
                String::new()
            };
            let _ = write!(
                out,
                "\n### detail{cut}\n\n{}\n",
                prefixed(&item.detail, "> ")
            );
        }
    }
    out
}

/// The items an export keeps: every one, or those with any history at
/// or after `since`.
fn exported(items: &[wire::ItemView], since: Option<SystemTime>) -> Vec<&wire::ItemView> {
    items
        .iter()
        .filter(|i| since.is_none_or(|s| i.history.iter().any(|h| h.at_ms >= ms(s))))
        .collect()
}

/// The helper's `export --json`: `{ "agent", "items" }`, pretty-printed.
#[must_use]
pub fn export_json(agent: &str, items: &[wire::ItemView], since: Option<SystemTime>) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "agent": agent,
        "items": exported(items, since),
    }))
    .unwrap_or_default()
}

/// What a finished save does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemsThen {
    Nothing,
    /// Complete the control command `op`'s outcome with `text`, the
    /// line the helper prints (an opened item's key).
    Reply {
        op: String,
        text: String,
    },
    /// Type the owner's tapped answers into the agent's pane, as one
    /// line, once it is between turns.
    Send {
        id: RecordId,
        text: String,
    },
    /// Ticket waits of the agent `id` fired and are on disk: type the
    /// oldest owed line when the agent is between turns.
    TicketFired {
        id: RecordId,
    },
    /// A fired ticket wait's line is marked sent on disk: type `text`
    /// into the agent's pane now.
    TicketType {
        id: RecordId,
        text: String,
    },
}

/// One option on the board, with why it cannot be tapped now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardOption {
    pub word: String,
    pub consequence: String,
    pub recommended: bool,
    /// `None` when a tap is allowed.
    pub disabled: Option<&'static str>,
}

/// One row of the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardItem {
    pub key: String,
    pub title: String,
    pub body: String,
    pub state: ItemState,
    pub options: Vec<BoardOption>,
    /// A waiting item past its due time.
    pub due: bool,
    pub due_at: Option<SystemTime>,
    pub event: Option<String>,
    /// What the agent does once the wait is over.
    pub then: Option<String>,
    /// A recorded answer's words, not yet carried out.
    pub answer: Option<String>,
    /// The armed ticket wait, as `ticket 8a0dd2c1 (decision)`.
    pub ticket: Option<String>,
    /// The ticket wait is armed and Dispatch's runner did not answer
    /// the last status poll.
    pub runner_down: bool,
    /// The line a ticket wait fired with.
    pub fired: Option<String>,
    /// Where that line stands: waits to be typed, sent, or not
    /// delivered to Codex.
    pub delivery: Option<&'static str>,
}

/// A standing agent's items as the board groups them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemBoard {
    /// Questions with no answer, and the owner's to-dos.
    pub needs_you: Vec<BoardItem>,
    /// Answered, not yet carried out, and ticket waits that fired.
    pub answered: Vec<BoardItem>,
    /// Waiting on a time, an event or a ticket, due ones first.
    pub waiting: Vec<BoardItem>,
    /// Closed since `day_start`.
    pub done_today: usize,
    /// Answers are recorded and their line waits for the agent to be
    /// between turns.
    pub held: bool,
}

/// Choices made on an items card and not yet sent: `(agent, item key)`
/// to an option word.
pub type Staged = HashMap<(String, String), String>;

/// What a Send on an items card would carry: the staged answers in the
/// card's row order, and the first of them that cannot go now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedSend {
    pub answers: Vec<(String, String)>,
    /// The first staged answer whose option is disabled, with the
    /// reason: Send waits while there is one.
    pub blocked: Option<(String, &'static str)>,
}

impl ItemBoard {
    /// `agent`'s staged answers, in the card's row order. Drops from
    /// `staged` only those whose row no longer waits on the owner with no
    /// answer or whose option word is gone, so an accepted Send empties
    /// the draft; one whose option is disabled for now (the agent at a
    /// prompt, or not running) is kept and blocks the Send.
    pub fn staged_answers(&self, agent: &str, staged: &mut Staged) -> StagedSend {
        let mut send = StagedSend::default();
        for row in self.needs_you.iter().filter(|row| row.answer.is_none()) {
            let Some(word) = staged.get(&(agent.to_owned(), row.key.clone())) else {
                continue;
            };
            let Some(option) = row.options.iter().find(|o| o.word == *word) else {
                continue;
            };
            if let (None, Some(why)) = (&send.blocked, option.disabled) {
                send.blocked = Some((normal_key(&row.key), why));
            }
            send.answers.push((row.key.clone(), word.clone()));
        }
        staged.retain(|(a, key), _| a != agent || send.answers.iter().any(|(k, _)| k == key));
        send
    }
}

impl AppCore {
    /// The items actions, split out of `dispatch`.
    pub(super) fn items_action(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        match action {
            AppAction::ItemsLoaded { agent, result } => match result {
                Ok(store) => self.install_items(&agent, store.unwrap_or_default()),
                Err(e) => self.error(format!("{agent}: items not read: {e}")),
            },
            AppAction::ItemsSaved {
                agent,
                store,
                result,
                then,
            } => self.items_saved(&agent, store, result, then, now, out),
            AppAction::ItemAnswer { agent, key, word } => {
                self.item_send(&agent, &[(key, word)], now, out);
            }
            AppAction::ItemsSend { agent, answers } => {
                self.item_send(&agent, &answers, now, out);
            }
            _ => unreachable!("not an items action"),
        }
    }

    fn install_items(&mut self, agent: &str, store: ItemStore) {
        let agent = agent_key(agent);
        *self.items_revs.entry(agent.clone()).or_default() += 1;
        self.items.insert(agent, store);
    }

    fn items_saved(
        &mut self,
        agent: &str,
        store: ItemStore,
        result: Result<(), String>,
        then: ItemsThen,
        now: Clock,
        out: &mut Out,
    ) {
        match result {
            Ok(()) => {
                self.ticket_saves_failing.remove(agent);
                self.install_items(agent, store);
                match then {
                    ItemsThen::Nothing => {}
                    ItemsThen::Reply { op, text } => {
                        if let Some(outcome) = self.control_outcomes.iter_mut().find(|o| o.op == op)
                        {
                            outcome.text = Some(text);
                        }
                    }
                    ItemsThen::Send { id, text } => {
                        if let Some((_, held)) = self.held_items.iter_mut().find(|(h, _)| *h == id)
                        {
                            // Still one line when a second send joins it.
                            held.push_str(", ");
                            held.push_str(&text);
                        } else {
                            self.held_items.push((id, text));
                        }
                        self.deliver_held_items(id, out);
                    }
                    ItemsThen::TicketFired { id } => self.deliver_at_stop(id, now.wall, out),
                    ItemsThen::TicketType { id, text } => self.type_ticket_line(id, text, now, out),
                }
            }
            Err(e) => {
                let error = format!("{agent}: items not saved: {e}");
                match then {
                    ItemsThen::Reply { op, .. } => {
                        if let Some(outcome) = self.control_outcomes.iter_mut().find(|o| o.op == op)
                        {
                            outcome.error = Some(error);
                        }
                    }
                    // The next poll or host list tries these again by
                    // itself, so they are said once until a save lands.
                    ItemsThen::TicketFired { .. } => self.ticket_save_failed(agent, error),
                    ItemsThen::TicketType { id, .. } => {
                        // Nothing was typed, so the next turn's end may try again.
                        self.answer_typed.retain(|r| *r != id);
                        self.ticket_save_failed(agent, error);
                    }
                    ItemsThen::Nothing | ItemsThen::Send { .. } => self.error(error),
                }
            }
        }
    }

    /// A failed save of a ticket wait's own write, raised once per
    /// stretch of failures.
    fn ticket_save_failed(&mut self, agent: &str, error: String) {
        if self.ticket_saves_failing.insert(agent.to_owned()) {
            self.error(error);
        }
    }

    /// The owner sends the answers chosen on the board, `(key, word)` in
    /// the card's order: every one recorded in one save, then typed into
    /// the pane as one line once the agent is between turns. One answer
    /// that cannot be taken refuses them all, and nothing is stored.
    fn item_send(&mut self, agent: &str, answers: &[(String, String)], now: Clock, out: &mut Out) {
        if self.read_only {
            self.error("another Switchboard owns the store; nothing is written");
            return;
        }
        if answers.is_empty() {
            return;
        }
        let refuse =
            |key: &str, why: &str| format!("{} not sent: {why}; nothing was sent", normal_key(key));
        if let Some((key, _)) = answers.iter().find(|(_, word)| word.contains(',')) {
            self.error(refuse(key, "its option has a comma"));
            return;
        }
        let mut gated = None;
        for (key, _) in answers {
            match self.item_tap_gate(agent, key) {
                Ok(id) => gated = Some(id),
                Err(why) => {
                    self.error(refuse(key, why));
                    return;
                }
            }
        }
        let Some(id) = gated else {
            return;
        };
        let agent = agent_key(agent);
        let Some(mut next) = self.items.get(&agent).cloned() else {
            return;
        };
        for (key, word) in answers {
            match tap(&next, key, word, now.wall) {
                Ok(tapped) => next = tapped,
                Err(e) => {
                    self.error(refuse(key, &e));
                    return;
                }
            }
        }
        out.push(Effect::SaveItems {
            agent,
            store: next,
            then: ItemsThen::Send {
                id,
                text: typed_batch(answers),
            },
        });
    }

    /// What waits for a turn's end: an answered ask first, else a held
    /// line of item answers, else a fired ticket wait's line. Only one is
    /// typed, since the first starts a turn and the second would queue
    /// behind it; the next waits for that turn's `Stop`. Each marks
    /// `answer_typed` when it types, which holds the ones after it.
    pub(super) fn deliver_at_stop(&mut self, id: RecordId, now: SystemTime, out: &mut Out) {
        if self.deliver_answer(id, out) {
            return;
        }
        self.deliver_held_items(id, out);
        self.deliver_ticket_line(id, now, out);
    }

    /// Types the line of answers held for `id` once the pane is between
    /// turns, removing it in the same step so it goes out once; drops it
    /// with a notice when the pane is gone. The answers stay recorded
    /// either way. Called after a save, and through `deliver_at_stop` at
    /// a `Stop` and on every host list.
    pub(super) fn deliver_held_items(&mut self, id: RecordId, out: &mut Out) {
        let Some(at) = self.held_items.iter().position(|(h, _)| *h == id) else {
            return;
        };
        if !self.is_running(id) {
            self.held_items.remove(at);
            let name = self.session_name(id);
            self.error(format!("{name} is not running; return to it first"));
            return;
        }
        if !self.between_turns(id) || self.answer_typed.contains(&id) {
            return;
        }
        let (_, text) = self.held_items.remove(at);
        self.aim_at_pane(id, out, |host| Effect::SendAnswer { host, text });
        self.answer_typed.push(id);
    }

    /// Whether the owner's tap on `key` can be typed into `agent`'s pane
    /// now: the agent's record when it can, else the reason the board
    /// shows. A Claude Code pane that runs and is not at a permission
    /// prompt or a question dialog takes a typed line; one sent while a
    /// turn runs is held and typed when the agent is between turns, so
    /// it never queues behind the turn (`spikes/29-silent-turn`).
    ///
    /// # Errors
    /// The reason a tap is not offered.
    pub fn item_tap_gate(&self, agent: &str, key: &str) -> Result<RecordId, &'static str> {
        if self.host_restarting() {
            return Err(HOST_RESTARTING);
        }
        let id = self.standing_named(agent).ok_or("not running")?;
        let record = self.session(id).ok_or("not running")?;
        if record.kind != SessionKind::Agent(AgentKind::ClaudeCode) {
            return Err("Codex takes typed answers only");
        }
        // A pane whose agent exited can still run a shell, which would
        // take the line as a command.
        if !self.is_running(id) || record.activity == Activity::Ended {
            return Err("not running");
        }
        if record.activity == Activity::WaitingOnYou || self.at_trust_prompt(id) {
            return Err("at a prompt");
        }
        let item = self
            .items
            .get(&agent_key(agent))
            .and_then(|s| s.item(key))
            .ok_or("no such item")?;
        if !matches!(item.state, ItemState::NeedsAnswer | ItemState::OwnerTodo) {
            return Err("not waiting on you");
        }
        if item.answer.is_some() {
            return Err("already answered");
        }
        Ok(id)
    }

    /// The items of `agent` (any case), once read.
    #[must_use]
    pub fn standing_items(&self, agent: &str) -> Option<&ItemStore> {
        self.items.get(&agent_key(agent))
    }

    /// How many times `agent`'s items were installed since the app
    /// started: a version for the remote port, not persisted.
    #[must_use]
    pub fn items_rev(&self, agent: &str) -> u64 {
        self.items_revs.get(&agent_key(agent)).copied().unwrap_or(0)
    }

    /// `agent`'s board: rows grouped as the card draws them, each option
    /// with the reason it cannot be tapped. `day_start` is local midnight,
    /// which the caller knows and the core does not.
    #[must_use]
    pub fn item_board(&self, agent: &str, now: SystemTime, day_start: SystemTime) -> ItemBoard {
        let record = self.standing_named(agent);
        let mut board = ItemBoard {
            held: record.is_some_and(|id| self.held_items.iter().any(|(h, _)| *h == id)),
            ..ItemBoard::default()
        };
        let codex = record
            .and_then(|id| self.session(id))
            .is_some_and(|r| r.kind == SessionKind::Agent(AgentKind::Codex));
        let runner_down = !self.dispatch.connected;
        let Some(store) = self.standing_items(agent) else {
            return board;
        };
        for item in &store.items {
            if !item.state.is_open() {
                if item.closed_at.is_some_and(|t| t >= day_start) {
                    board.done_today += 1;
                }
                continue;
            }
            let gate = self.item_tap_gate(agent, &item.key).err();
            // A to-do's one tap is the owner saying it is done.
            let todo_done = (item.state == ItemState::OwnerTodo).then(|| BoardOption {
                word: DONE_WORD.to_owned(),
                consequence: "tell the agent you did it".to_owned(),
                recommended: false,
                disabled: gate,
            });
            let row = BoardItem {
                key: item.key.clone(),
                title: item.title.clone(),
                body: item.body.clone(),
                state: item.state,
                options: item
                    .options
                    .iter()
                    .map(|o| BoardOption {
                        word: o.word.clone(),
                        consequence: o.consequence.clone(),
                        recommended: o.recommended,
                        disabled: gate,
                    })
                    .chain(todo_done)
                    .collect(),
                due: item.is_due(now),
                due_at: item.waits_on.as_ref().and_then(|w| w.due),
                event: item.waits_on.as_ref().and_then(|w| w.event.clone()),
                then: item.waits_on.as_ref().map(|w| w.next.clone()),
                answer: item.answer.as_ref().map(|a| a.words.clone()),
                ticket: None,
                runner_down: false,
                fired: None,
                delivery: None,
            };
            let row = ticket_row(row, item, codex, runner_down);
            match (item.state, row.answer.is_some() || row.fired.is_some()) {
                (_, true) => board.answered.push(row),
                (ItemState::Waiting, false) => board.waiting.push(row),
                _ => board.needs_you.push(row),
            }
        }
        board.waiting.sort_by_key(|r| (!r.due, r.due_at));
        board
    }

    /// `agent`'s items as the wire carries them, or `None` when no
    /// standing agent has that name.
    #[must_use]
    pub fn item_views(&self, agent: &str, now: SystemTime) -> Option<Vec<wire::ItemView>> {
        self.standing_named(agent)?;
        Some(
            self.standing_items(agent)
                .map(|s| s.items.iter().map(|i| item_view(i, now)).collect())
                .unwrap_or_default(),
        )
    }

    /// The record of the standing agent called `name` (any case), if it
    /// is still on a board.
    #[must_use]
    pub fn standing_record_named(&self, name: &str) -> Option<RecordId> {
        self.standing_named(name)
            .filter(|id| self.session(*id).is_some())
    }

    /// The name a standing record's items are kept under.
    #[must_use]
    pub fn standing_agent_name(&self, id: RecordId) -> Option<String> {
        let record = self.session(id)?;
        record.standing.as_ref()?;
        record
            .cwd
            .file_name()
            .and_then(|n| n.to_str())
            .map(agent_key)
    }

    /// One call from `switchboard-item`: the token checked as
    /// `session.ask` checks it, the call applied to a copy, and the copy
    /// saved; the key reaches the outcome only when the save returns.
    pub(super) fn item_call(
        &mut self,
        id: RecordId,
        token: &str,
        call: wire::ItemCall,
        now: Clock,
        out: &mut Out,
    ) {
        if let Err(e) = self.check_token(id, token) {
            self.error(e);
            return;
        }
        if self.read_only {
            self.error("another Switchboard owns the store; nothing is written");
            return;
        }
        let Some(agent) = self.standing_agent_name(id) else {
            self.error("not a standing agent");
            return;
        };
        let Some(store) = self.items.get(&agent) else {
            self.error(format!(
                "{agent}'s items file could not be read; nothing is written over it"
            ));
            return;
        };
        let Some(op) = self.quiet_op.clone() else {
            return;
        };
        let armed = match self.arm_ticket_wait(id, store, &call) {
            Ok(armed) => armed,
            Err(e) => {
                self.error(e);
                return;
            }
        };
        let (armed, said) = armed.unzip();
        let replaced = match &call {
            wire::ItemCall::Wait { key, .. } => unsent_line(store, key)
                .map(|line| format!("; it replaces a fired line never typed: {line}")),
            _ => None,
        };
        match apply_armed(store, call, now.wall, armed) {
            Ok((next, text)) => out.push(Effect::SaveItems {
                agent,
                store: next,
                then: ItemsThen::Reply {
                    op,
                    text: text
                        + said.as_deref().unwrap_or_default()
                        + replaced.as_deref().unwrap_or_default(),
                },
            }),
            Err(e) => self.error(e),
        }
    }

    /// The token holder's own items as the wire carries them, with its
    /// agent name: what every helper read renders, once masked.
    ///
    /// # Errors
    /// The token does not match, the record is not a standing agent, or
    /// its items file could not be read.
    pub fn agent_items(
        &self,
        id: RecordId,
        token: &str,
        now: SystemTime,
    ) -> Result<(String, Vec<wire::ItemView>), String> {
        self.check_token(id, token)?;
        let agent = self.standing_agent_name(id).ok_or("not a standing agent")?;
        let store = self
            .items
            .get(&agent)
            .ok_or_else(|| format!("{agent}'s items file could not be read"))?;
        let views = store.items.iter().map(|i| item_view(i, now)).collect();
        Ok((agent, views))
    }

    /// The items files to read for every standing record, at load.
    pub(super) fn load_all_items(&self, out: &mut Out) {
        let mut names: Vec<String> = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter_map(|s| self.standing_agent_name(s.id))
            .collect();
        names.sort();
        names.dedup();
        for agent in names {
            out.push(Effect::LoadItems { agent });
        }
    }
}

/// `row` with its item's ticket wait: armed, with the runner's
/// standing, or fired, with where its line stands.
fn ticket_row(mut row: BoardItem, item: &Item, codex: bool, runner_down: bool) -> BoardItem {
    let Some(t) = item.waits_on.as_ref().and_then(|w| w.ticket.as_ref()) else {
        return row;
    };
    if item.state != ItemState::Waiting {
        return row;
    }
    match &t.fired {
        None => {
            row.ticket = Some(format!("ticket {} ({})", t.ticket, t.what.word()));
            row.runner_down = runner_down;
        }
        Some(f) => {
            row.fired = Some(f.line.clone());
            row.delivery = Some(match (codex, f.sent) {
                (true, _) => "not delivered to Codex",
                (false, None) => "waits to be typed",
                (false, Some(_)) => "sent, not yet carried out",
            });
        }
    }
    row
}

/// Every item store the core holds, by lower-case agent name.
pub type ItemStores = BTreeMap<String, ItemStore>;
