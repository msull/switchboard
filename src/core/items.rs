//! A standing agent's items: what waits on the owner (a question with
//! options, a to-do) and what waits on a time or an event, each with a
//! key the owner can answer by (`D97 merge`). The agent writes them with
//! `switchboard-item` over `control.sock`; the owner reads them on a
//! working-set card and answers a question by tapping an option.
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

use super::action::{AppAction, AppCore, Clock, Effect, Out};
use super::model::{Activity, AgentKind, RecordId, SessionKind};

/// Schema of an items file. A reader takes older versions; the adapter
/// refuses to write over a newer one.
pub const ITEMS_SCHEMA_VERSION: u32 = 1;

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

/// Where an item stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    /// A question for the owner, answered with one of its options.
    NeedsAnswer,
    /// Something the owner does.
    OwnerTodo,
    /// Waits on a time or an event, then the agent does `next`.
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
    #[serde(default)]
    pub event: Option<String>,
    pub next: String,
    /// The owner already agreed to `next`.
    #[serde(default)]
    pub authorized: bool,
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

    fn note(&mut self, at: SystemTime, kind: HistoryKind, text: impl Into<String>) {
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
                format!("carried out {:?}", answer.words),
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

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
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
    let mut next = store.clone();
    let reply = match call {
        wire::ItemCall::Open {
            parent,
            title,
            body,
            options,
            todo,
            links,
        } => {
            let opening = Opening {
                parent,
                title,
                body,
                options,
                todo,
                links,
            };
            open(&mut next, opening, now)?
        }
        wire::ItemCall::Answer { key, words } => answer(&mut next, &key, &words, now)?,
        wire::ItemCall::Wait {
            key,
            due,
            event,
            next: then,
            authorized,
            note,
        } => {
            let waiting = Waiting {
                due,
                event,
                then,
                authorized,
                note,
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
}

/// A new item, or a child of an open one; its key comes from the
/// counter, which only goes up.
fn open(store: &mut ItemStore, call: Opening, now: SystemTime) -> Result<String, String> {
    let title = line(&call.title, TITLE_MAX, "a title")?;
    let body = cut(call.body.trim(), BODY_MAX);
    let options = options(call.options)?;
    let links = links(call.links)?;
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
    });
    Ok(key)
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
    item.note(now, HistoryKind::Answered, format!("typed {words:?}"));
    Ok(format!("{} answered {words:?}; carry it out", item.key))
}

/// A `wait` call's fields.
struct Waiting {
    due: Option<String>,
    event: Option<String>,
    then: String,
    authorized: bool,
    note: Option<String>,
}

/// The item waits on a time or an event, then `then` is done; a
/// recorded answer is carried out by it.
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
    if due.is_none() && event.is_none() {
        return Err("a wait needs --due or --on".into());
    }
    let then = line(&call.then, TITLE_MAX, "--then")?;
    let item = store.item_mut(key)?;
    if !item.state.is_open() {
        return Err(format!("{} is closed", item.key));
    }
    item.carry_out(now);
    item.state = ItemState::Waiting;
    let on = match (&due, &event) {
        (Some(due), Some(event)) => format!("{} or {event}", rfc3339(*due)),
        (Some(due), None) => rfc3339(*due),
        (None, Some(event)) => event.clone(),
        (None, None) => String::new(),
    };
    item.waits_on = Some(WaitsOn {
        due,
        event,
        next: then.clone(),
        authorized: call.authorized,
    });
    let mut text = format!("waiting on {on}, then {then}");
    if let Some(note) = call.note.filter(|n| !n.trim().is_empty()) {
        text.push_str(": ");
        text.push_str(&cut(note.trim(), TEXT_MAX));
    }
    item.note(now, HistoryKind::Changed, text);
    Ok(format!("{} waiting", item.key))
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
    item.note(now, HistoryKind::Answered, format!("tapped {word:?}"));
    Ok(next)
}

/// The helper's `list`: one line per item, open ones first; `filter` is
/// `open`, `due`, or every item.
#[must_use]
pub fn list_text(store: &ItemStore, filter: Option<&str>, now: SystemTime) -> String {
    let mut items: Vec<&Item> = store
        .items
        .iter()
        .filter(|i| match filter {
            Some("open") => i.state.is_open(),
            Some("due") => i.is_due(now),
            _ => true,
        })
        .collect();
    items.sort_by_key(|i| !i.state.is_open());
    if items.is_empty() {
        return "no items".to_owned();
    }
    items
        .into_iter()
        .map(|i| {
            let mut line = format!("{} [{}] {}", i.key, i.state.word(), i.title);
            if !i.options.is_empty() && i.state == ItemState::NeedsAnswer {
                let words: Vec<String> = i
                    .options
                    .iter()
                    .map(|o| {
                        if o.recommended {
                            format!("{}*", o.word)
                        } else {
                            o.word.clone()
                        }
                    })
                    .collect();
                let _ = write!(line, " ({})", words.join(" | "));
            }
            if let Some(answer) = &i.answer {
                let _ = write!(line, " ANSWERED {:?}, not yet carried out", answer.words);
            }
            if let (ItemState::Waiting, Some(w)) = (i.state, &i.waits_on) {
                if let Some(due) = w.due {
                    let _ = write!(line, " due {}", rfc3339(due));
                }
                if let Some(event) = &w.event {
                    let _ = write!(line, " on {event}");
                }
                let _ = write!(line, " then {}", w.next);
            }
            if i.is_due(now) {
                line.push_str(" DUE");
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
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
        history: item
            .history
            .iter()
            .map(|h| wire::ItemHistoryView {
                at_ms: ms(h.at),
                kind: h.kind.word().to_owned(),
                text: h.text.clone(),
            })
            .collect(),
        links: item.links.clone(),
        opened_ms: ms(item.opened_at),
        closed_ms: item.closed_at.map(ms),
    }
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
}

/// A standing agent's items as the board groups them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemBoard {
    /// Questions with no answer, and the owner's to-dos.
    pub needs_you: Vec<BoardItem>,
    /// Answered, not yet carried out.
    pub answered: Vec<BoardItem>,
    /// Waiting on a time or an event, due ones first.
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
            } => self.items_saved(&agent, store, result, then, out),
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
        out: &mut Out,
    ) {
        match result {
            Ok(()) => {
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
                    ItemsThen::Nothing | ItemsThen::Send { .. } => self.error(error),
                }
            }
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
    /// line of item answers. Only one is typed, since the first starts a
    /// turn and the second would queue behind it; the line waits for
    /// that turn's `Stop`.
    pub(super) fn deliver_at_stop(&mut self, id: RecordId, out: &mut Out) {
        if !self.deliver_answer(id, out) {
            self.deliver_held_items(id, out);
        }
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
        let mut board = ItemBoard {
            held: self
                .standing_named(agent)
                .is_some_and(|id| self.held_items.iter().any(|(h, _)| *h == id)),
            ..ItemBoard::default()
        };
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
            };
            match (item.state, row.answer.is_some()) {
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
        match apply(store, call, now.wall) {
            Ok((next, text)) => out.push(Effect::SaveItems {
                agent,
                store: next,
                then: ItemsThen::Reply { op, text },
            }),
            Err(e) => self.error(e),
        }
    }

    /// `switchboard-item list` for the token's holder.
    ///
    /// # Errors
    /// The token does not match, or the record is not a standing agent.
    pub fn items_list(
        &self,
        id: RecordId,
        token: &str,
        filter: Option<&str>,
        now: SystemTime,
    ) -> Result<String, String> {
        self.check_token(id, token)?;
        let agent = self.standing_agent_name(id).ok_or("not a standing agent")?;
        let store = self
            .items
            .get(&agent)
            .ok_or_else(|| format!("{agent}'s items file could not be read"))?;
        Ok(list_text(store, filter, now))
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

/// Every item store the core holds, by lower-case agent name.
pub type ItemStores = BTreeMap<String, ItemStore>;
