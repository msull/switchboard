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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use switchboard_control as wire;

use super::action::{AppAction, AppCore, Clock, Effect, HOST_RESTARTING, Out};
use super::decision_subs::{decision_fire, tell};
use super::model::{Activity, AgentKind, RecordId, SessionKind};
use super::owed::{mark_owed, owed_due_line, owed_fire};
use super::ticket_waits::unsent_line;
use super::tickets::bytes;

/// Schema of an items file. A reader takes older versions; the adapter
/// refuses to write over a newer one.
pub const ITEMS_SCHEMA_VERSION: u32 = 6;

/// The first version whose due times fire. A file below it had its past
/// due times found by the agent, so they are marked not to fire when it is
/// loaded. Its own constant, or a later version would switch off due times
/// set under this one.
const DUE_FIRES_SCHEMA: u32 = 6;

/// The data directory's folder that holds the items files.
pub const ITEMS_DIR: &str = "standing-items";

/// How an amend's history line starts.
const AMENDED_PREFIX: &str = "amended: ";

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

/// The most bytes the remote items reply's body serializes to: the remote
/// port's 1 MiB cap less room for the envelope around it, which the cap
/// counts too.
pub const ITEMS_BODY_BUDGET: usize = (1 << 20) - 4096;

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
    /// The due time passed and fired, which ends the ticket wait too
    /// (`core::ticket_waits`). Its line is owed while `sent` is none.
    #[serde(default)]
    pub due_fired: Option<Fired>,
    /// The due time had already passed when a build that fires them first
    /// read this file, so it never fires.
    #[serde(default)]
    pub due_off: bool,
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
/// waiting, `fired` is none and no due time ended it
/// ([`WaitsOn::due_fired`]); its line is owed while `fired.sent` is
/// none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketWait {
    pub ticket: String,
    /// The host the ticket runs on: `None` is this one, else a paired
    /// host's `server_id` as text, which a rename on that host never
    /// changes. An older build skips such a wait.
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

/// A ticket wait or a due time that fired: the line for the agent, and
/// when it was handed over, typed or shown at a tool call (`core::owed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fired {
    pub at: SystemTime,
    /// What fired it (`d3`, `parked`, `closed`, `due`); a ticket's moves
    /// to `told` when the wait is armed again on the same ticket.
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
    /// The board recorded it: an option the owner tapped, or an answer in
    /// their own words. The history line tells which (`tapped "..."` from
    /// [`tap`], `other "..."` from [`tap_own`]).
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
    /// How many history lines there were when the owner last opened this
    /// item on the card; an amend line past it is news to them. A count
    /// rather than a time: history only appends, so it needs no clock and
    /// cannot tie with an amend made in the same instant.
    #[serde(default)]
    pub seen_history: usize,
}

fn one() -> u32 {
    1
}

impl Item {
    /// An item that waits on the owner: a question or a to-do with no
    /// answer yet. Exactly what the board files under "Needs you".
    #[must_use]
    pub fn needs_owner(&self) -> bool {
        matches!(self.state, ItemState::NeedsAnswer | ItemState::OwnerTodo) && self.answer.is_none()
    }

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

    /// A waiting item whose due time has passed and has still to fire: not
    /// one marked off, nor one whose ticket wait fired first.
    pub(super) fn due_fires(&self, now: SystemTime) -> bool {
        self.is_due(now)
            && self.waits_on.as_ref().is_some_and(|w| {
                !w.due_off
                    && w.due_fired.is_none()
                    && w.ticket.as_ref().is_none_or(|t| t.fired.is_none())
            })
    }

    /// The due line this item's wait holds is about to go with the wait:
    /// keep in the history whether the agent was told it.
    fn note_due_line(&mut self, now: SystemTime) {
        let Some(fired) = self.waits_on.as_ref().and_then(|w| w.due_fired.as_ref()) else {
            return;
        };
        let told = fired.sent.map_or_else(
            || "never told".to_owned(),
            |t| format!("told {}", rfc3339(t)),
        );
        let text = format!("due line of {}: {told}", rfc3339(fired.at));
        self.note(now, HistoryKind::Note, text);
    }

    /// An open item the agent amended after the owner last opened it on
    /// the card. Only an `amended: ` line counts, because a wait and a
    /// close write `changed` lines too.
    #[must_use]
    pub fn amended_since_seen(&self) -> bool {
        self.state.is_open()
            && self
                .history
                .iter()
                .skip(self.seen_history)
                .any(|h| h.kind == HistoryKind::Changed && h.text.starts_with(AMENDED_PREFIX))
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
    /// The projects whose waiting decisions the agent is told of.
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
    /// Every decision a subscription found. One is never removed, only
    /// marked `over`, so nothing can tell the agent of it twice.
    #[serde(default)]
    pub notices: Vec<DecisionNotice>,
    /// The decisions a ticket wait's line told the agent of.
    #[serde(default)]
    pub told: Vec<ToldDecision>,
}

/// Which decisions of a project a subscription is told of.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionsFilter {
    /// Those the project's supervisor may not answer.
    #[default]
    Owner,
    /// Every pending one.
    All,
}

impl DecisionsFilter {
    /// The word `--decisions` takes and `list` shows.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::All => "all",
        }
    }

    /// The filter `word` names, if any.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        [Self::Owner, Self::All]
            .into_iter()
            .find(|f| f.word() == word.trim().to_ascii_lowercase())
    }
}

/// A Dispatch project whose waiting decisions reach the agent
/// (`core::decision_subs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    /// The project as its runner lists it.
    pub project: String,
    /// Where it runs, as [`TicketWait::host`] says it.
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub decisions: DecisionsFilter,
}

/// One decision a subscription found. Host, ticket and decision are its
/// key: decision ids count up per ticket and are never used again. Its
/// line is owed while it is neither `sent` nor `over`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionNotice {
    #[serde(default)]
    pub host: Option<String>,
    pub project: String,
    pub ticket: String,
    pub decision: String,
    /// The question's first line, or the decision's name without one.
    #[serde(default)]
    pub asks: String,
    /// When the decision was made, so those found late go oldest first.
    pub at: SystemTime,
    /// The line for the agent; empty while `over`.
    #[serde(default)]
    pub line: String,
    #[serde(default)]
    pub sent: Option<SystemTime>,
    /// The decision no longer waits, or no subscription wants it.
    #[serde(default)]
    pub over: bool,
}

/// A decision told by a ticket wait's line, which a subscription, made
/// before or after it, does not tell again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToldDecision {
    #[serde(default)]
    pub host: Option<String>,
    pub ticket: String,
    pub decision: String,
}

impl Default for ItemStore {
    fn default() -> Self {
        Self {
            schema_version: ITEMS_SCHEMA_VERSION,
            next: 1,
            items: Vec::new(),
            subscriptions: Vec::new(),
            notices: Vec::new(),
            told: Vec::new(),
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

    /// Mark every due time already past at `now` not to fire, and the
    /// store as of this version, when it is from before due times fired.
    /// Whether it was: the caller saves it then, marks or none, or the
    /// next load would judge again at a later time.
    fn retire_past_due(&mut self, now: SystemTime) -> bool {
        if self.schema_version >= DUE_FIRES_SCHEMA {
            return false;
        }
        self.schema_version = ITEMS_SCHEMA_VERSION;
        for item in &mut self.items {
            if item.is_due(now)
                && let Some(w) = &mut item.waits_on
            {
                w.due_off = true;
            }
        }
        true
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

/// What the board stages for a row whose "other" is chosen. It has a
/// space, so it can never be an option word, even if the options change.
pub const OWN_CHOICE: &str = "own words";

/// The option word an agent may give itself; a question that has one
/// gets no second "other" from the board.
pub const OTHER_WORD: &str = "other";

/// The most characters one items send types, what is already held for
/// the pane included. Typed text past 4.2 KB was never measured
/// (`spikes/20261207-2116-typed-newline`).
pub const SEND_MAX: usize = 4000;

/// Why the board types nothing into a Codex agent's pane.
const CODEX_REFUSAL: &str = "Codex takes typed answers only";

/// The most characters an answer in the owner's own words keeps.
pub const OWN_MAX: usize = TEXT_MAX;

/// What starts the owner's message in a typed send.
pub const MESSAGE_LABEL: &str = "Owner message: ";

/// The line that answers `key` in the owner's own words: `d7 other: ship
/// it, but not on Friday`. The text runs to the end of the line, so it
/// needs no escaping.
#[must_use]
pub fn typed_own(key: &str, text: &str) -> String {
    format!("{} {OTHER_WORD}: {text}", key.to_ascii_lowercase())
}

/// An own-words answer as it is recorded and typed: every line break
/// and run of spaces folded into one space, trimmed, cut at [`OWN_MAX`].
/// Empty when nothing is left.
#[must_use]
pub fn own_text(text: &str) -> String {
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&folded, OWN_MAX)
}

/// The owner's message as it is typed: line breaks as LF, trimmed, and
/// `None` when blank.
#[must_use]
pub fn message_text(text: &str) -> Option<String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// What one items send hands the pane, joined with any send that is
/// still held for it: the option words for one comma-joined line, one
/// line per own-words answer, and the owner's messages, each labelled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldSend {
    /// `d5 file, d6 no`, or empty.
    pub words: String,
    /// Each [`typed_own`] line, in card order.
    pub own: Vec<String>,
    /// Each message as sent, without its label.
    pub messages: Vec<String>,
}

impl HeldSend {
    /// Only option words: typed through the one-line path
    /// (`Effect::SendAnswer`).
    #[must_use]
    pub fn is_plain(&self) -> bool {
        self.own.is_empty() && self.messages.is_empty()
    }

    /// `later` after this one. Option words stay on one line, never
    /// mixed into the own-words or message lines.
    pub fn join(&mut self, later: Self) {
        if self.words.is_empty() {
            self.words = later.words;
        } else if !later.words.is_empty() {
            self.words.push_str(", ");
            self.words.push_str(&later.words);
        }
        self.own.extend(later.own);
        self.messages.extend(later.messages);
    }

    /// The text typed: the words line when there is one, then the own
    /// lines, then each message after its label.
    #[must_use]
    pub fn text(&self) -> String {
        let words = (!self.words.is_empty()).then(|| self.words.clone());
        words
            .into_iter()
            .chain(self.own.iter().cloned())
            .chain(self.messages.iter().map(|m| format!("{MESSAGE_LABEL}{m}")))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Why an items send is refused: the item it names, if any, and the
/// reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendBlock {
    pub key: Option<String>,
    pub why: String,
}

impl SendBlock {
    fn on(key: &str, why: impl Into<String>) -> Self {
        Self {
            key: Some(normal_key(key)),
            why: why.into(),
        }
    }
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
        wire::ItemCall::Subscribe { .. } | wire::ItemCall::Unsubscribe { .. } => {
            return Err("a subscription is made only through Switchboard".into());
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
        seen_history: 0,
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
    item.note_due_line(now);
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
        due_fired: None,
        due_off: false,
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
        format!("{AMENDED_PREFIX}{}", was.join("; ")),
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
    item.note_due_line(now);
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

/// The record of an answer in the owner's own words to a question with
/// options, recorded as tapped since the board recorded it. `text` is
/// already one line ([`own_text`]).
///
/// # Errors
/// The item is missing, not a question with options, or already
/// answered.
pub fn tap_own(
    store: &ItemStore,
    key: &str,
    text: &str,
    now: SystemTime,
) -> Result<ItemStore, String> {
    let mut next = store.clone();
    let item = next.item_mut(key)?;
    if item.state != ItemState::NeedsAnswer || item.options.is_empty() {
        return Err(format!("{} is not a question with options", item.key));
    }
    if item.answer.is_some() {
        return Err(format!("{} is already answered", item.key));
    }
    item.answer = Some(ItemAnswer {
        words: text.to_owned(),
        by: AnsweredBy::Tapped,
        at: now,
    });
    item.note(
        now,
        HistoryKind::Answered,
        format!("{OTHER_WORD} \"{text}\""),
    );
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
            due_fired: w.due_fired.as_ref().map(|f| f.line.clone()),
            due_fired_ms: w.due_fired.as_ref().map(|f| ms(f.at)),
            due_sent_ms: w.due_fired.as_ref().and_then(|f| f.sent).map(ms),
            due_off: w.due_off,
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
        history_left_out: 0,
        detail_shortened: 0,
        body_shortened: 0,
    }
}

/// Fit the remote items reply's `body` (already masked, its items under
/// `items`) within `budget` serialized bytes. A body within it is not
/// touched. Over it, closed items are left out, the oldest close first,
/// and counted in `closed_left_out`. If the open items alone are over it,
/// their history lines go oldest first, then their details and then their
/// bodies are cut to one common size, each cut counted on its item. An
/// open item is never left out, so a store of very many can stay over.
///
/// Returns false, with `body` as it was, when its items do not read back
/// as [`wire::ItemView`]s.
#[must_use]
pub fn fit_items_reply(body: &mut serde_json::Value, budget: usize) -> bool {
    let mut total = bytes(body);
    if total <= budget {
        return true;
    }
    let Some(Ok(mut items)) = body.get("items").map(Vec::<wire::ItemView>::deserialize) else {
        return false;
    };
    // Sized from here as they will be written, defaults included.
    total = total - bytes(&body["items"]) + bytes(&items);
    // By `closed_ms` and not by `state`: masking can rewrite a string.
    let mut closed: Vec<(u64, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| item.closed_ms.map(|at| (at, i)))
        .collect();
    closed.sort_unstable();
    if !closed.is_empty() {
        total += mark_room("closed_left_out", closed.len());
    }
    let mut out = HashSet::new();
    for &(_, i) in &closed {
        if total <= budget {
            break;
        }
        total -= bytes(&items[i]) + 1;
        out.insert(i);
    }
    let mut i = 0;
    items.retain(|_| {
        let keep = !out.contains(&i);
        i += 1;
        keep
    });
    if total > budget {
        shorten(&mut items, total, budget);
    }
    let Ok(fitted) = serde_json::to_value(items) else {
        return false;
    };
    body["items"] = fitted;
    if !out.is_empty() {
        body["closed_left_out"] = out.len().into();
    }
    true
}

/// The most bytes a count of at most `most` under `name` adds to an
/// object, with one over for the comma the last of a list does not have.
fn mark_room(name: &str, most: usize) -> usize {
    r#","":"#.len() + name.len() + most.to_string().len() + 1
}

/// Cut `items`, which are part of a body of `total` bytes, until it is
/// within `budget`: history, then details, then bodies.
fn shorten(items: &mut [wire::ItemView], mut total: usize, budget: usize) {
    // Room for every mark first, so adding one never passes the budget.
    total += items
        .iter()
        .map(|item| {
            mark_room("history_left_out", item.history.len())
                + mark_room("detail_shortened", item.detail.len())
                + mark_room("body_shortened", item.body.len())
        })
        .sum::<usize>();
    let mut lines: Vec<(u64, usize, usize)> = items
        .iter()
        .enumerate()
        .flat_map(|(i, item)| {
            item.history
                .iter()
                .enumerate()
                .map(move |(n, line)| (line.at_ms, i, n))
        })
        .collect();
    lines.sort_unstable();
    let mut out = HashSet::new();
    for (_, i, n) in lines {
        if total <= budget {
            break;
        }
        total -= bytes(&items[i].history[n]) + 1;
        out.insert((i, n));
    }
    for (i, item) in items.iter_mut().enumerate() {
        let before = item.history.len();
        let mut n = 0;
        item.history.retain(|_| {
            let keep = !out.contains(&(i, n));
            n += 1;
            keep
        });
        item.history_left_out += (before - item.history.len()) as u64;
    }
    total = level(
        items
            .iter_mut()
            .map(|item| (&mut item.detail, &mut item.detail_shortened))
            .collect(),
        total,
        budget,
    );
    level(
        items
            .iter_mut()
            .map(|item| (&mut item.body, &mut item.body_shortened))
            .collect(),
        total,
        budget,
    );
}

/// Cut `texts` to one common size, the largest that brings `total` within
/// `budget`, adding the characters cut to each one's count; the new total.
/// A text already within that size stays whole.
fn level(texts: Vec<(&mut String, &mut u64)>, total: usize, budget: usize) -> usize {
    if total <= budget {
        return total;
    }
    let sizes: Vec<usize> = texts.iter().map(|(text, _)| escaped(text)).collect();
    let rest = total - sizes.iter().sum::<usize>();
    let fits = |most: usize| rest + sizes.iter().map(|s| *s.min(&most)).sum::<usize>() <= budget;
    // The largest size that fits, or none of the text when none does.
    let (mut most, mut over) = (0, sizes.iter().copied().max().unwrap_or(0));
    while over - most > 1 {
        let mid = most.midpoint(over);
        if fits(mid) {
            most = mid;
        } else {
            over = mid;
        }
    }
    let mut kept = rest;
    for ((text, cut), size) in texts.into_iter().zip(sizes) {
        if size <= most {
            kept += size;
            continue;
        }
        let mut used = 0;
        let mut end = 0;
        for (at, c) in text.char_indices() {
            let next = used + escaped_char(c);
            if next > most {
                break;
            }
            used = next;
            end = at + c.len_utf8();
        }
        *cut += text[end..].chars().count() as u64;
        text.truncate(end);
        kept += used;
    }
    kept
}

/// The bytes `text` serializes to inside its quotes.
fn escaped(text: &str) -> usize {
    text.chars().map(escaped_char).sum()
}

/// The bytes `serde_json` writes `c` as.
fn escaped_char(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        '\0'..='\u{1f}' => 6,
        _ => c.len_utf8(),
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

/// Whether the answer recorded now is the owner's own words, not an
/// option: its history line is `other "<text>"` ([`tap_own`]). The
/// record's `by` says only that the board recorded it.
fn in_own_words(item: &wire::ItemView) -> bool {
    item.answer.is_some()
        && item
            .history
            .iter()
            .rfind(|h| h.kind == HistoryKind::Answered.word())
            .is_some_and(|h| h.text.starts_with(&format!("{OTHER_WORD} \"")))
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
        let own = if in_own_words(i) {
            " in their own words"
        } else {
            ""
        };
        let _ = write!(
            line,
            " ANSWERED{own} \"{}\", not yet carried out",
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
            let _ = write!(line, " on ticket {}", one_line(&t.ticket));
            if let Some(host) = &t.host {
                let _ = write!(line, " on {}", one_line(host));
            }
            let _ = write!(line, " ({})", t.what);
            if w.due_fired.is_some() {
                line.push_str(ENDED_BY_DUE);
            } else if t.fired.is_some() {
                line.push_str(" FIRED");
            }
        }
        let _ = write!(line, " then {}", one_line(&w.next));
    }
    if i.due {
        line.push_str(" DUE");
    }
    if let (true, Some(w)) = (i.state == ItemState::Waiting.word(), &i.waits_on) {
        line.push_str(&due_standing(w));
    }
    line
}

/// What a ticket wait says once its item's due time ended it.
const ENDED_BY_DUE: &str = ", ended by its due time";

/// Where a due time stands beyond being past: fired and told or not, or
/// never to fire. Empty for one still ahead.
fn due_standing(w: &wire::ItemWaitView) -> String {
    match (w.due_fired_ms, w.due_sent_ms) {
        (Some(fired), Some(sent)) => format!(", fired {}, told {}", at(fired), at(sent)),
        (Some(fired), None) => format!(", fired {}, not told", at(fired)),
        (None, _) if w.due_off => ", passed before due times fired; will not fire".to_owned(),
        (None, _) => String::new(),
    }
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
        OTHER_WORD => format!(
            "answered in their own words on the board, \"{}\", at {}",
            one_line(words),
            at(at_ms)
        ),
        other => format!("{other} \"{}\" at {}", one_line(words), at(at_ms)),
    };
    let last = item
        .history
        .iter()
        .rposition(|h| h.kind == HistoryKind::Answered.word());
    if let Some(answer) = &item.answer {
        // The line names how it was given; the record's `by` does not
        // tell a tap from the owner's own words.
        let by = last
            .and_then(|i| item.history[i].text.split_once(' '))
            .map_or(answer.by.as_str(), |(by, _)| by);
        return OwnersAnswer {
            said: describe(by, &answer.words, answer.at_ms),
            carried_out: Some("not yet".to_owned()),
        };
    }
    let Some(index) = last else {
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

/// An item's history as the card shows it, oldest first: each line named
/// as `show` and `export` name it, with the opening line supplied when
/// the item was stored without one.
#[must_use]
pub fn card_history(item: &Item) -> Vec<(SystemTime, String)> {
    history(item)
        .iter()
        .map(|h| (UNIX_EPOCH + Duration::from_millis(h.at_ms), history_line(h)))
        .collect()
}

/// A history line as `show` and `export` name it.
fn history_line(h: &wire::ItemHistoryView) -> String {
    match h.kind.as_str() {
        "asked" => format!("opened: {}", h.text),
        "answered" => match h
            .text
            .strip_prefix(OTHER_WORD)
            .and_then(|t| t.strip_prefix(' '))
        {
            // `other "<text>"` from [`tap_own`]: the words are not an option.
            Some(words) => format!("answered: in their own words on the board, {words}"),
            None => format!("answered: {}", h.text),
        },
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
                format!(
                    "{}{}{}",
                    at(due),
                    if item.due { " (DUE)" } else { "" },
                    due_standing(w)
                ),
                false,
            );
        }
        if let Some(line) = &w.due_fired {
            push("due line", one_line(line), false);
        }
        if let Some(event) = &w.event {
            push("event", one_line(event), false);
        }
        if let Some(t) = &w.ticket {
            let on = t
                .host
                .as_deref()
                .map(|h| format!(" on {}", one_line(h)))
                .unwrap_or_default();
            push(
                "ticket",
                format!(
                    "{}{on} ({}){}",
                    one_line(&t.ticket),
                    t.what,
                    if w.due_fired.is_some() {
                        ENDED_BY_DUE
                    } else {
                        ""
                    }
                ),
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
    /// Type the owner's tapped answers into the agent's pane once it is
    /// between turns: `text` the option words' line (may be empty), `own`
    /// the own-words lines, then the owner's `message`. `op` is the
    /// control command that asked, whose outcome takes a failed save's
    /// error; `None` from the app's own card.
    Send {
        id: RecordId,
        text: String,
        own: Vec<String>,
        message: Option<String>,
        op: Option<String>,
    },
    /// Waits of the agent `id` fired and are on disk: type what it
    /// is owed when it is between turns.
    TicketFired {
        id: RecordId,
    },
    /// The owed lines `lines` are marked sent on disk: type `text`, all
    /// of them as one line, into the agent's pane now.
    TicketType {
        id: RecordId,
        text: String,
        lines: Vec<super::owed::OwedRef>,
    },
}

/// A question's "other" choice on the board, with why it cannot be
/// chosen now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtherChoice {
    /// `None` when it can be sent.
    pub disabled: Option<&'static str>,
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
    /// Where the line of a due time that fired stands: waits to reach the
    /// agent, or sent.
    pub due_delivery: Option<&'static str>,
    pub event: Option<String>,
    /// What the agent does once the wait is over.
    pub then: Option<String>,
    /// A recorded answer's words, not yet carried out.
    pub answer: Option<String>,
    /// The armed ticket wait, as `ticket 8a0dd2c1 (decision)`.
    pub ticket: Option<String>,
    /// The ticket wait is armed on this Mac and Dispatch's runner did
    /// not answer the last status poll.
    pub runner_down: bool,
    /// The ticket wait is armed on a paired host that cannot fire it
    /// now: the host, or its runner, is not answering.
    pub host_chip: Option<&'static str>,
    /// The line a ticket wait fired with.
    pub fired: Option<String>,
    /// Where that line stands: waits to reach the agent, sent, or not
    /// delivered to Codex.
    pub delivery: Option<&'static str>,
    /// An unanswered question with options and none named `other` takes
    /// an answer in the owner's own words.
    pub other: Option<OtherChoice>,
    /// The agent amended the item after the owner last opened it.
    pub changed: bool,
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
    /// Closed, done or dropped, at any time.
    pub closed: usize,
    /// A send, answers or a message, waits for the agent to be between
    /// turns.
    pub held: bool,
    /// Why the message box takes no text; `None` when it does.
    pub message_disabled: Option<&'static str>,
}

/// Choices made on an items card and not yet sent: `(agent, item key)`
/// to an option word, or [`OWN_CHOICE`]; the same map type also holds
/// the own-words drafts.
pub type Staged = HashMap<(String, String), String>;

/// What a Send on an items card would carry: the staged answers in the
/// card's row order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedSend {
    pub answers: Vec<(String, String)>,
    /// `(key, text)` of each "other" chosen with text in it, in row order.
    pub own: Vec<(String, String)>,
}

impl ItemBoard {
    /// `agent`'s staged answers, in the card's row order, with the
    /// own-words answers whose text in `own` is not blank. Drops from
    /// `staged` and `own` only those whose row no longer waits on the
    /// owner with no answer or whose choice is gone, so an accepted Send
    /// empties the draft; one whose option is disabled for now (the agent
    /// at a prompt, or not running) is kept, and an "other" with no text
    /// yet stays chosen and is not counted.
    pub fn staged_answers(&self, agent: &str, staged: &mut Staged, own: &mut Staged) -> StagedSend {
        let mut send = StagedSend::default();
        let mut kept: Vec<String> = Vec::new();
        for row in self.needs_you.iter().filter(|row| row.answer.is_none()) {
            let draft = (agent.to_owned(), row.key.clone());
            let Some(word) = staged.get(&draft) else {
                continue;
            };
            if word == OWN_CHOICE {
                if row.other.is_none() {
                    continue;
                }
                kept.push(row.key.clone());
                let text = own_text(own.get(&draft).map_or("", String::as_str));
                if text.is_empty() {
                    continue;
                }
                send.own.push((row.key.clone(), text));
            } else if row.options.iter().any(|o| o.word == *word) {
                kept.push(row.key.clone());
                send.answers.push((row.key.clone(), word.clone()));
            }
        }
        staged.retain(|(a, key), _| a != agent || kept.contains(key));
        own.retain(|(a, key), _| {
            a != agent
                || staged.get(&(a.clone(), key.clone())).map(String::as_str) == Some(OWN_CHOICE)
        });
        send
    }
}

impl AppCore {
    /// The items actions, split out of `dispatch`.
    pub(super) fn items_action(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        match action {
            AppAction::ItemsLoaded { agent, result } => match result {
                Ok(store) => {
                    let mut store = store.unwrap_or_default();
                    if store.retire_past_due(now.wall) && !self.read_only {
                        out.push(Effect::SaveItems {
                            agent: agent_key(&agent),
                            store: store.clone(),
                            then: ItemsThen::Nothing,
                        });
                    }
                    self.install_items(&agent, store);
                }
                Err(e) => self.error(format!("{agent}: items not read: {e}")),
            },
            AppAction::ItemsSaved {
                agent,
                store,
                result,
                then,
            } => self.items_saved(&agent, store, result, then, now, out),
            AppAction::ItemAnswer { agent, key, word } => {
                self.item_send(&agent, &[(key, word)], &[], None, None, now, out);
            }
            AppAction::ItemsSend {
                agent,
                answers,
                own,
                message,
            } => {
                self.item_send(&agent, &answers, &own, message.as_deref(), None, now, out);
            }
            AppAction::ItemSeen { agent, key } => self.item_seen(&agent, &key, out),
            _ => unreachable!("not an items action"),
        }
    }

    /// Mark an amended item seen. The copy is installed only when its
    /// save lands, so a failed save leaves the mark.
    fn item_seen(&self, agent: &str, key: &str, out: &mut Out) {
        let agent = agent_key(agent);
        let Some(store) = self.items.get(&agent) else {
            return;
        };
        if !store.item(key).is_some_and(Item::amended_since_seen) {
            return;
        }
        let mut next = store.clone();
        if let Ok(item) = next.item_mut(key) {
            item.seen_history = item.history.len();
        }
        out.push(Effect::SaveItems {
            agent,
            store: next,
            then: ItemsThen::Nothing,
        });
    }

    pub(super) fn install_items(&mut self, agent: &str, store: ItemStore) {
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
                // A wait armed, fired or closed on another host changes
                // what is followed.
                self.follow_hosts(out);
                match then {
                    ItemsThen::Nothing => {}
                    ItemsThen::Reply { op, text } => {
                        if let Some(outcome) = self.control_outcomes.iter_mut().find(|o| o.op == op)
                        {
                            outcome.text = Some(text);
                        }
                    }
                    ItemsThen::Send {
                        id,
                        text,
                        own,
                        message,
                        ..
                    } => {
                        let send = HeldSend {
                            words: text,
                            own,
                            messages: message.into_iter().collect(),
                        };
                        self.hold_items(id, send, out);
                    }
                    ItemsThen::TicketFired { id } => self.deliver_at_stop(id, now.wall, out),
                    ItemsThen::TicketType { id, text, .. } => {
                        self.type_ticket_line(id, text, now, out);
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
                    // The next poll or host list tries these again by
                    // itself, so they are said once until a save lands.
                    ItemsThen::TicketFired { .. } => self.ticket_save_failed(agent, error),
                    ItemsThen::TicketType { id, lines, .. } => {
                        // Nothing was typed, so the next turn's end may try again.
                        self.answer_typed.retain(|r| *r != id);
                        // A Codex line's typed mark was set ahead of this save
                        // (`deliver_codex_due`); left, it would hold the
                        // agent's schedules for a line never typed.
                        if self.is_codex(id) {
                            self.typed.retain(|(r, ..)| *r != id);
                        }
                        self.owed_save_failed(agent, &lines);
                        self.ticket_save_failed(agent, error);
                    }
                    ItemsThen::Nothing => self.error(error),
                    ItemsThen::Send { message, op, .. } => {
                        // A remote send's reply already says done unless
                        // its outcome takes the error; the window stays
                        // quiet for it, as for `Reply`.
                        match op
                            .and_then(|op| self.control_outcomes.iter_mut().find(|o| o.op == op))
                        {
                            Some(outcome) => outcome.error = Some(error),
                            None => self.error(error),
                        }
                        if let Some(text) = message {
                            out.push(Effect::ReturnItemMessage {
                                agent: agent_key(agent),
                                text,
                            });
                        }
                    }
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
    /// the card's order, the answers in their own words, `(key, text)`,
    /// and a message: every answer recorded in one save, then typed into
    /// the pane once the agent is between turns. One answer that cannot
    /// be taken refuses them all, and nothing is stored. A message alone
    /// stores nothing and goes straight to the pane's held send. `op` is
    /// the control command that asked, if any (`ItemsThen::Send`).
    #[allow(clippy::too_many_arguments)] // `op` rides along to the save
    pub(super) fn item_send(
        &mut self,
        agent: &str,
        answers: &[(String, String)],
        own: &[(String, String)],
        message: Option<&str>,
        op: Option<String>,
        now: Clock,
        out: &mut Out,
    ) {
        let own: Vec<(String, String)> = own
            .iter()
            .map(|(key, text)| (key.clone(), own_text(text)))
            .filter(|(_, text)| !text.is_empty())
            .collect();
        let message = message.and_then(message_text);
        if answers.is_empty() && own.is_empty() && message.is_none() {
            return;
        }
        // The card empties its box on Send, so a message that is not
        // taken goes back to it.
        let give_back = |message: Option<String>, out: &mut Out| {
            if let Some(text) = message {
                out.push(Effect::ReturnItemMessage {
                    agent: agent_key(agent),
                    text,
                });
            }
        };
        let id = match self.item_send_blocked(agent, answers, &own, message.as_deref()) {
            Ok(id) => id,
            Err(block) => {
                self.error(match block.key {
                    Some(key) => format!("{key} not sent: {}; nothing was sent", block.why),
                    None => format!("Not sent: {}; nothing was sent", block.why),
                });
                give_back(message, out);
                return;
            }
        };
        let own_lines: Vec<String> = own.iter().map(|(k, t)| typed_own(k, t)).collect();
        if answers.is_empty() && own.is_empty() {
            let send = HeldSend {
                messages: message.into_iter().collect(),
                ..HeldSend::default()
            };
            self.hold_items(id, send, out);
            return;
        }
        let Some(mut next) = self.items.get(&agent_key(agent)).cloned() else {
            give_back(message, out);
            return;
        };
        let refuse =
            |key: &str, why: &str| format!("{} not sent: {why}; nothing was sent", normal_key(key));
        for (key, word) in answers {
            match tap(&next, key, word, now.wall) {
                Ok(tapped) => next = tapped,
                Err(e) => {
                    self.error(refuse(key, &e));
                    give_back(message, out);
                    return;
                }
            }
        }
        for (key, text) in &own {
            match tap_own(&next, key, text, now.wall) {
                Ok(tapped) => next = tapped,
                Err(e) => {
                    self.error(refuse(key, &e));
                    give_back(message, out);
                    return;
                }
            }
        }
        out.push(Effect::SaveItems {
            agent: agent_key(agent),
            store: next,
            then: ItemsThen::Send {
                id,
                text: typed_batch(answers),
                own: own_lines,
                message,
                op,
            },
        });
    }

    /// Whether an items send can go now: the agent's record when it can,
    /// else what refuses it. Every key must pass [`Self::item_tap_gate`];
    /// a message alone needs only [`Self::item_agent_gate`]; an option
    /// word may not hold a comma; and the text typed, with what is still
    /// held for the pane, stays within [`SEND_MAX`]. `own` and `message`
    /// are as [`own_text`] and [`message_text`] leave them. The card asks
    /// the same, so Send is disabled for exactly what the core refuses.
    ///
    /// # Errors
    /// The first thing that refuses the send.
    pub fn item_send_blocked(
        &self,
        agent: &str,
        answers: &[(String, String)],
        own: &[(String, String)],
        message: Option<&str>,
    ) -> Result<RecordId, SendBlock> {
        if let Some((key, _)) = answers.iter().find(|(_, word)| word.contains(',')) {
            return Err(SendBlock::on(key, "its option has a comma"));
        }
        let mut gated = None;
        for (key, _) in answers.iter().chain(own) {
            gated = Some(
                self.item_tap_gate(agent, key)
                    .map_err(|why| SendBlock::on(key, why))?,
            );
        }
        let id = match gated {
            Some(id) => id,
            None => self.item_agent_gate(agent).map_err(|why| SendBlock {
                key: None,
                why: why.to_owned(),
            })?,
        };
        let mut send = self
            .held_items
            .iter()
            .find(|(h, _)| *h == id)
            .map(|(_, held)| held.clone())
            .unwrap_or_default();
        send.join(HeldSend {
            words: typed_batch(answers),
            own: own.iter().map(|(k, t)| typed_own(k, t)).collect(),
            messages: message.map(str::to_owned).into_iter().collect(),
        });
        let length = send.text().chars().count();
        if length > SEND_MAX {
            return Err(SendBlock {
                key: None,
                why: format!(
                    "{length} characters with what is held, over the {SEND_MAX} one send takes"
                ),
            });
        }
        Ok(id)
    }

    /// Joins `send` to what is held for `id`, then types it if the pane
    /// is between turns.
    fn hold_items(&mut self, id: RecordId, send: HeldSend, out: &mut Out) {
        if let Some((_, held)) = self.held_items.iter_mut().find(|(h, _)| *h == id) {
            held.join(send);
        } else {
            self.held_items.push((id, send));
        }
        self.deliver_held_items(id, out);
    }

    /// What waits for a turn's end: an answered ask first, else the held
    /// items send, else its owed lines, as one. Only one is typed,
    /// since the first starts a turn and the second would queue behind
    /// it; the next waits for that turn's `Stop`. Each marks
    /// `answer_typed` when it types, which holds the ones after it.
    pub(super) fn deliver_at_stop(&mut self, id: RecordId, now: SystemTime, out: &mut Out) {
        if self.deliver_answer(id, out) {
            return;
        }
        self.deliver_held_items(id, out);
        self.deliver_owed_lines(id, now, out);
    }

    /// Types the send held for `id` once the pane is between turns,
    /// removing it in the same step so it goes out once; drops it with a
    /// notice when the pane is gone, handing its messages back to the
    /// card. The answers stay recorded either way. Option words alone go
    /// as one line (`Effect::SendAnswer`); anything more is typed with its
    /// line breaks as one prompt, not pasted, so the agent reads it as the
    /// owner's (`spikes/20261207-2116-typed-newline`). Called after a save, and
    /// through `deliver_at_stop` at a `Stop` and on every host list.
    pub(super) fn deliver_held_items(&mut self, id: RecordId, out: &mut Out) {
        let Some(at) = self.held_items.iter().position(|(h, _)| *h == id) else {
            return;
        };
        // Kept through a server restart, which refuses every pane write;
        // the host list after it finds the pane gone and hands any
        // message back.
        if self.host_restarting() {
            return;
        }
        if !self.is_running(id) {
            let (_, held) = self.held_items.remove(at);
            let name = self.session_name(id);
            self.error(format!("{name} is not running; return to it first"));
            if let (Some(agent), false) = (self.standing_agent_name(id), held.messages.is_empty()) {
                out.push(Effect::ReturnItemMessage {
                    agent,
                    text: held.messages.join("\n\n"),
                });
            }
            return;
        }
        if !self.between_turns(id) || self.answer_typed.contains(&id) {
            return;
        }
        let (_, held) = self.held_items.remove(at);
        let plain = held.is_plain();
        let text = if plain {
            held.words.clone()
        } else {
            held.text()
        };
        self.hold_in_hand(id, &text, super::sessions::Unsent::Held(held));
        if plain {
            self.aim_at_pane(id, out, |host| Effect::SendAnswer { host, text });
        } else {
            self.aim_at_pane(id, out, |host| Effect::SendTyped { host, text });
        }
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
        let id = self.item_agent_gate(agent)?;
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

    /// The agent half of [`Self::item_tap_gate`]: whether anything from
    /// the board can be typed into `agent`'s pane now, whatever the item.
    ///
    /// # Errors
    /// The reason nothing is typed.
    pub fn item_agent_gate(&self, agent: &str) -> Result<RecordId, &'static str> {
        if self.host_restarting() {
            return Err(HOST_RESTARTING);
        }
        if self.read_only {
            return Err("another Switchboard owns the store");
        }
        let id = self.standing_named(agent).ok_or("not running")?;
        let record = self.session(id).ok_or("not running")?;
        if record.kind != SessionKind::Agent(AgentKind::ClaudeCode) {
            return Err(CODEX_REFUSAL);
        }
        // A pane whose agent exited can still run a shell, which would
        // take the line as a command.
        if !self.is_running(id) || record.activity == Activity::Ended {
            return Err("not running");
        }
        if record.activity == Activity::WaitingOnYou || self.at_trust_prompt(id) {
            return Err("at a prompt");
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
            message_disabled: record
                .and_then(|id| self.session(id))
                .is_some_and(|r| r.kind != SessionKind::Agent(AgentKind::ClaudeCode))
                .then_some(CODEX_REFUSAL),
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
                board.closed += 1;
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
                due_delivery: None,
                event: item.waits_on.as_ref().and_then(|w| w.event.clone()),
                then: item.waits_on.as_ref().map(|w| w.next.clone()),
                answer: item.answer.as_ref().map(|a| a.words.clone()),
                ticket: None,
                runner_down: false,
                host_chip: None,
                fired: None,
                delivery: None,
                other: (item.state == ItemState::NeedsAnswer
                    && item.answer.is_none()
                    && !item.options.is_empty()
                    && !item.options.iter().any(|o| o.word == OTHER_WORD))
                .then_some(OtherChoice { disabled: gate }),
                changed: item.amended_since_seen(),
            };
            let row = wait_row(row, item, codex, runner_down, self);
            match (item.state, row.answer.is_some() || row.fired.is_some()) {
                (_, true) => board.answered.push(row),
                (ItemState::Waiting, false) => board.waiting.push(row),
                _ => board.needs_you.push(row),
            }
        }
        board.waiting.sort_by_key(|r| (!r.due, r.due_at));
        board
    }

    /// `agent`'s closed items, newest close first, at most `limit`.
    #[must_use]
    pub fn closed_items(&self, agent: &str, limit: usize) -> Vec<&Item> {
        let Some(store) = self.standing_items(agent) else {
            return Vec::new();
        };
        let mut closed: Vec<&Item> = store.items.iter().filter(|i| !i.state.is_open()).collect();
        // The sort is stable, so of items closed in one instant the
        // later-filed comes first.
        closed.reverse();
        closed.sort_by_key(|i| std::cmp::Reverse(i.closed_at));
        closed.truncate(limit);
        closed
    }

    /// `agent`'s items as the wire carries them, or `None` when no
    /// standing agent has that name.
    #[must_use]
    pub fn item_views(&self, agent: &str, now: SystemTime) -> Option<Vec<wire::ItemView>> {
        self.standing_named(agent)?;
        let mut views: Vec<wire::ItemView> = self
            .standing_items(agent)
            .map(|s| s.items.iter().map(|i| item_view(i, now)).collect())
            .unwrap_or_default();
        self.name_wait_hosts(&mut views);
        Some(views)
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
        if let Some(result) = self.subscription_call(id, store, &call, now) {
            match result {
                Ok((store, text)) => out.push(Effect::SaveItems {
                    agent,
                    store,
                    then: ItemsThen::Reply { op, text },
                }),
                Err((e, read)) => {
                    self.error(e);
                    if let Some((host, project)) = read {
                        self.start_project_read(host, project, out);
                    }
                }
            }
            return;
        }
        let armed = match self.arm_ticket_wait(id, store, &call, now) {
            Ok(armed) => armed,
            Err((e, read)) => {
                self.error(e);
                if let Some((host, ticket)) = read {
                    self.start_host_read(host, ticket, out);
                }
                return;
            }
        };
        let (armed, said) = armed.unzip();
        let replaced = match &call {
            wire::ItemCall::Wait { key, .. } => unsent_line(store, key)
                .map(|line| format!("; it replaces a fired line you were never told: {line}")),
            _ => None,
        };
        // The decision notices carried by a due line the reply quotes as
        // replaced: the reply hands them over, so they are marked sent.
        let due_notices = match &call {
            wire::ItemCall::Wait { key, .. } => owed_due_line(store, key).map(|l| l.also),
            _ => None,
        };
        // The reply below hands that line over.
        let quoted = match &call {
            wire::ItemCall::Wait { key, .. } => store
                .item(key)
                .filter(|i| owed_fire(i).is_some())
                .and_then(decision_fire)
                .map(|(host, ticket, decision)| ToldDecision {
                    host: host.map(str::to_owned),
                    ticket: ticket.to_owned(),
                    decision: decision.to_owned(),
                }),
            _ => None,
        };
        match apply_armed(store, call, now.wall, armed) {
            Ok((mut next, text)) => {
                if let Some(told) = quoted {
                    tell(&mut next, told, now.wall);
                }
                mark_owed(&mut next, &due_notices.unwrap_or_default(), Some(now.wall));
                out.push(Effect::SaveItems {
                    agent,
                    store: next,
                    then: ItemsThen::Reply {
                        op,
                        text: text
                            + said.as_deref().unwrap_or_default()
                            + replaced.as_deref().unwrap_or_default(),
                    },
                });
            }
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
        let mut views: Vec<wire::ItemView> =
            store.items.iter().map(|i| item_view(i, now)).collect();
        self.name_wait_hosts(&mut views);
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

/// Where a line still owed stands on the board.
const LINE_OWED: &str = "waits to reach the agent";
/// Where a line handed over stands on the board.
const LINE_SENT: &str = "sent, not yet carried out";

/// `row` with what its item's wait fired with: a due time, with where its
/// line stands, or its ticket wait, armed, with the runner's standing, or
/// fired. A due time that fired ended the ticket wait, which then shows
/// nothing.
fn wait_row(
    mut row: BoardItem,
    item: &Item,
    codex: bool,
    runner_down: bool,
    core: &AppCore,
) -> BoardItem {
    if item.state != ItemState::Waiting {
        return row;
    }
    let Some(wait) = &item.waits_on else {
        return row;
    };
    if let Some(f) = &wait.due_fired {
        row.due_delivery = Some(if f.sent.is_some() {
            LINE_SENT
        } else {
            LINE_OWED
        });
        return row;
    }
    let Some(t) = &wait.ticket else {
        return row;
    };
    match &t.fired {
        None => match &t.host {
            None => {
                row.ticket = Some(format!("ticket {} ({})", t.ticket, t.what.word()));
                row.runner_down = runner_down;
            }
            Some(host) => {
                row.ticket = Some(format!(
                    "ticket {} on {} ({})",
                    t.ticket,
                    core.wait_host_name(host),
                    t.what.word()
                ));
                row.host_chip = core.wait_host_chip(host);
            }
        },
        Some(f) => {
            row.fired = Some(f.line.clone());
            row.delivery = Some(match (codex, f.sent) {
                (true, _) => "not delivered to Codex",
                (false, None) => LINE_OWED,
                (false, Some(_)) => LINE_SENT,
            });
        }
    }
    row
}

/// Every item store the core holds, by lower-case agent name.
pub type ItemStores = BTreeMap<String, ItemStore>;
