//! What an agent is sent of the port's ticket replies: filtered and
//! compact where the port sends every field, windowed where it sends a
//! whole file, and always within [`REPLY_BUDGET`], so a reply reaches the
//! agent's context rather than a file it must read back. Pure functions
//! over the port's JSON: they run against a host that has not updated,
//! and cut only text the host has already masked.

use serde_json::{Map, Value, json};

/// The most characters a reply's text carries, measured as the server
/// sends it. Claude Code saves a text result over 50,000 characters to
/// a file; characters per token is unmeasured, so this stays well under
/// that rather than relying on the edge.
pub const REPLY_BUDGET: usize = 40_000;

/// The most characters of a file one `ticket_file` call returns, under
/// the budget by its header line.
pub const FILE_WINDOW: usize = 39_000;

/// `ticket_events`' `limit` when none is given.
pub const EVENTS_DEFAULT: usize = 20;
/// The largest `limit` `ticket_events` takes.
pub const EVENTS_MAX: usize = 500;

/// The longest event `text` sent; longer is cut and marked.
const EVENT_TEXT: usize = 200;
/// The longest title and standing on a ticket's line.
const LINE_TITLE: usize = 100;
const LINE_STANDING: usize = 120;
/// What the last trim of a ticket keeps of its longer strings.
const TRIM_BODY: usize = 4_000;
const TRIM_HEAD: usize = 200;
const TRIM_QUESTION: usize = 2_000;

/// The states `tickets` filters by, besides `open` and `all`.
pub const STATES: [&str; 5] = ["active", "parking", "parked", "closing", "closed"];

/// The characters `value` takes as the server sends it: a string as it
/// is, anything else as indented JSON.
#[must_use]
pub fn size(value: &Value) -> usize {
    match value {
        Value::String(s) => s.chars().count(),
        v => serde_json::to_string_pretty(v).map_or(0, |s| s.chars().count()),
    }
}

/// `text` cut to `max` characters with `…`, its line breaks made spaces.
fn line_cut(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    cut(&flat, max).0
}

/// `text` cut to `max` characters with `…`; whether it was.
fn cut(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_owned(), false);
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    (out, true)
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

/// What an element costs inside an array at `depth` objects deep: its
/// indented text, re-indented, and the comma and line break after it.
fn cost(item: &Value, depth: usize) -> usize {
    let indent = 2 * (depth + 1);
    let text = serde_json::to_string_pretty(item).unwrap_or_default();
    let lines = text.lines().count();
    text.chars().count() + lines * indent + 2
}

// --- tickets

/// Which tickets `tickets` keeps.
fn state_matches(filter: &str, state: &str) -> bool {
    match filter {
        "open" => state != "closed",
        "all" => true,
        f => f == state,
    }
}

/// The ticket list as an agent reads it: filtered by `state` (default
/// `open`) and `project`, one line a ticket unless `full`, within the
/// budget. Closed tickets are left out first, the longest untouched
/// first, then open ones from the end; `omitted` counts them.
pub fn tickets(
    listing: &Value,
    state: Option<&str>,
    project: Option<&str>,
    full: bool,
) -> Result<Value, String> {
    let filter = state.unwrap_or("open");
    if !(filter == "open" || filter == "all" || STATES.contains(&filter)) {
        return Err(format!(
            "state {filter:?}: give open (the default: every state but closed), all, or one of {}",
            STATES.join(", ")
        ));
    }
    let kept: Vec<&Value> = listing["tickets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| state_matches(filter, str_of(t, "state")))
        .filter(|t| project.is_none_or(|p| str_of(t, "project") == p))
        .collect();
    let projects: Vec<Value> = listing["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| project.is_none_or(|name| str_of(p, "name") == name))
        .map(project_line)
        .collect();
    let items: Vec<Value> = kept
        .iter()
        .map(|t| {
            if full {
                (*t).clone()
            } else {
                json!(ticket_line(t))
            }
        })
        .collect();
    // The order to leave tickets out in: closed, oldest write first,
    // then the rest from the end.
    let mut order: Vec<usize> = (0..kept.len())
        .filter(|&i| str_of(kept[i], "state") == "closed")
        .collect();
    order.sort_by_key(|&i| kept[i]["updated_ms"].as_u64().unwrap_or(0));
    order.extend(
        (0..kept.len())
            .rev()
            .filter(|&i| str_of(kept[i], "state") != "closed"),
    );
    let build = |out: &[bool]| {
        let mut reply = json!({
            "connected": listing["connected"],
            "projects": projects,
            "tickets": items
                .iter()
                .zip(out)
                .filter(|(_, out)| !**out)
                .map(|(t, _)| t.clone())
                .collect::<Vec<_>>(),
        });
        let omitted = out.iter().filter(|o| **o).count();
        if omitted > 0 {
            reply["omitted"] = json!(omitted);
            reply["hint"] = json!(
                "more tickets than fit: narrow by `project` or `state`, or read one with `ticket`"
            );
        }
        if let Some(d) = listing["dropped"].as_u64().filter(|d| *d > 0) {
            reply["dropped"] = json!(d);
        }
        reply
    };
    let mut out = vec![false; items.len()];
    // Room for `omitted` and its hint.
    let budget = REPLY_BUDGET - 200;
    let mut total = size(&build(&out));
    let mut next = order.iter();
    while total > budget {
        let Some(&i) = next.next() else { break };
        out[i] = true;
        total = total.saturating_sub(cost(&items[i], 1));
    }
    // The estimate is close; settle on the measured size.
    let mut reply = build(&out);
    while size(&reply) > REPLY_BUDGET {
        let Some(&i) = next.next() else { break };
        out[i] = true;
        reply = build(&out);
    }
    Ok(reply)
}

/// A project's line: `waiting_on_me` is the count of decisions waiting,
/// which the port names `pending`, beside its limit.
fn project_line(p: &Value) -> Value {
    let mut p = p.clone();
    if let Some(map) = p.as_object_mut() {
        let limit = map.remove("waiting_on_me").unwrap_or(Value::Null);
        let count = map.remove("pending").unwrap_or(Value::Null);
        map.insert("waiting_on_me".into(), count);
        map.insert("waiting_on_me_limit".into(), limit);
    }
    p
}

/// `id | #number | project | state | stage | standing | title`, then the
/// pending decisions.
fn ticket_line(t: &Value) -> String {
    let number = t["number"]
        .as_u64()
        .map_or_else(|| "-".to_owned(), |n| format!("#{n}"));
    let stage = t["stage"].as_str().unwrap_or("done");
    let mut line = format!(
        "{} | {number} | {} | {} | {stage} | {} | {}",
        str_of(t, "id"),
        str_of(t, "project"),
        str_of(t, "state"),
        line_cut(str_of(t, "standing"), LINE_STANDING),
        line_cut(str_of(t, "title"), LINE_TITLE),
    );
    let pending: Vec<String> = t["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| str_of(d, "state") == "pending")
        .map(|d| format!("{} {}", str_of(d, "id"), str_of(d, "name")))
        .collect();
    if !pending.is_empty() {
        line.push_str(" | decisions: ");
        line.push_str(&pending.join(", "));
    }
    line
}

// --- events

/// One event as an agent reads it: null fields left out, `text` cut.
#[must_use]
pub fn event_line(e: &Value) -> Value {
    let mut out = Map::new();
    if let Some(map) = e.as_object() {
        for (k, v) in map {
            if v.is_null() {
                continue;
            }
            if k == "text"
                && let Some(text) = v.as_str()
            {
                let (text, was) = cut(text, EVENT_TEXT);
                out.insert(k.clone(), json!(text));
                if was {
                    out.insert("cut".into(), json!(true));
                }
                continue;
            }
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// A ticket's events as `ticket_events` returns them: without `since`
/// the newest `limit`, with it the first `limit` after it; oldest to
/// newest either way, within the budget. `last` is the seq to pass back
/// as `since`.
#[must_use]
pub fn events(reply: &Value, since: Option<u64>, limit: Option<u64>) -> Value {
    let limit = limit.map_or(EVENTS_DEFAULT, |l| {
        usize::try_from(l)
            .unwrap_or(EVENTS_MAX)
            .clamp(1, EVENTS_MAX)
    });
    let all: Vec<&Value> = reply["events"].as_array().into_iter().flatten().collect();
    let (mut page, mut earlier, mut more): (Vec<Value>, usize, bool) = if let Some(since) = since {
        let after: Vec<&Value> = all.iter().copied().filter(|e| seq(e) > since).collect();
        let more = after.len() > limit;
        (
            after.into_iter().take(limit).map(event_line).collect(),
            0,
            more,
        )
    } else {
        let from = all.len().saturating_sub(limit);
        (
            all[from..].iter().copied().map(event_line).collect(),
            from,
            false,
        )
    };
    let build = |page: &[Value], earlier: usize, more: bool| {
        let last = page.last().map_or(since.unwrap_or(0), seq);
        let mut out = json!({ "events": page, "last": last });
        if earlier > 0 {
            out["earlier"] = json!(earlier);
        }
        if more {
            out["more"] = json!(true);
        }
        if reply["unavailable"].as_bool() == Some(true) {
            out["unavailable"] = json!(true);
        }
        if let Some(d) = reply["dropped"].as_u64().filter(|d| *d > 0) {
            out["dropped"] = json!(d);
        }
        out
    };
    let mut out = build(&page, earlier, more);
    while size(&out) > REPLY_BUDGET && !page.is_empty() {
        if since.is_some() {
            page.pop();
            more = true;
        } else {
            page.remove(0);
            earlier += 1;
        }
        out = build(&page, earlier, more);
    }
    out
}

// --- one ticket

/// One ticket within the budget: whole when it fits, else trimmed step
/// by step, each cut flagged, the last step bounded in every part.
#[must_use]
pub fn ticket(detail: &Value) -> Value {
    let hint = "parts were left out to fit: ask `ticket` again with `attempt` (\"stage/n\") for an attempt's record and files";
    let mut t = detail.clone();
    if size(&t) <= REPLY_BUDGET {
        return t;
    }
    // 1: settled decisions keep their outcome only.
    if let Some(ds) = t["decisions"].as_array_mut() {
        for d in ds.iter_mut() {
            if str_of(d, "state") != "pending" {
                let mut short = Map::new();
                for k in ["id", "stage", "name", "state", "answer", "answered_by"] {
                    short.insert(k.into(), d[k].clone());
                }
                // What a fix note selected is part of the outcome.
                if !d["fix_selection"].is_null() {
                    short.insert("fix_selection".into(), d["fix_selection"].clone());
                }
                short.insert("cut".into(), json!(true));
                *d = Value::Object(short);
            }
        }
    }
    t["hint"] = json!(hint);
    if size(&t) <= REPLY_BUDGET {
        return t;
    }
    // 2: evidence of an attempt its stage has a newer one of.
    let newest = newest_attempts(&t);
    if let Some(attempts) = t["attempts"].as_array_mut() {
        for a in attempts.iter_mut() {
            let stage = str_of(a, "stage").to_owned();
            let n = a["n"].as_u64().unwrap_or(0);
            if newest.get(&stage).is_some_and(|m| *m > n)
                && let Some(files) = a["files"].as_array_mut()
            {
                let before = files.len();
                files.retain(|f| str_of(f, "kind") != "evidence");
                let gone = before - files.len();
                if gone > 0 {
                    a["files_omitted"] = json!(gone);
                }
            }
        }
    }
    if size(&t) <= REPLY_BUDGET {
        return t;
    }
    // 3: the body.
    if let Some(body) = t["body"].as_str() {
        let (body, was) = cut(body, TRIM_BODY);
        if was {
            t["body"] = json!(body);
            t["body_cut"] = json!(true);
        }
    }
    if size(&t) <= REPLY_BUDGET {
        return t;
    }
    last_trim(detail, hint)
}

/// Each stage's newest attempt number.
fn newest_attempts(t: &Value) -> std::collections::HashMap<String, u64> {
    let mut newest = std::collections::HashMap::new();
    for a in t["attempts"].as_array().into_iter().flatten() {
        let n = a["n"].as_u64().unwrap_or(0);
        let e = newest.entry(str_of(a, "stage").to_owned()).or_insert(0);
        *e = (*e).max(n);
    }
    newest
}

/// The ticket's head, its pending decisions in half the budget, and an
/// attempt a line, newest first, in what is left; the rest counted.
fn last_trim(detail: &Value, hint: &str) -> Value {
    let mut t = json!({
        "id": detail["id"],
        "number": detail["number"],
        "project": detail["project"],
        "state": detail["state"],
        "stage": detail["stage"],
        "title": cut(str_of(detail, "title"), TRIM_HEAD).0,
        "standing": cut(str_of(detail, "standing"), TRIM_HEAD).0,
        "decisions": [],
        "attempts": [],
        "trimmed": true,
        "hint": hint,
    });
    // Room for the counts.
    let budget = REPLY_BUDGET - 200;
    let pending: Vec<Value> = detail["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| str_of(d, "state") == "pending")
        .map(|d| {
            let mut head = decision_head(d);
            head["question"] = json!(cut(str_of(d, "question"), TRIM_QUESTION).0);
            head
        })
        .collect();
    let mut used = size(&t);
    let mut kept = Vec::new();
    let mut omitted = 0;
    for d in pending {
        let c = cost(&d, 1);
        if omitted == 0 && used + c <= budget / 2 {
            used += c;
            kept.push(d);
        } else {
            omitted += 1;
        }
    }
    t["decisions"] = json!(kept);
    if omitted > 0 {
        t["decisions_omitted"] = json!(omitted);
    }
    let lines: Vec<Value> = detail["attempts"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .map(|a| {
            json!(format!(
                "{}/{} {}, {} files",
                str_of(a, "stage"),
                a["n"].as_u64().unwrap_or(0),
                str_of(a, "state"),
                a["files"].as_array().map_or(0, Vec::len)
            ))
        })
        .collect();
    let mut kept = Vec::new();
    let mut omitted = 0;
    for line in lines {
        let c = cost(&line, 1);
        if omitted == 0 && used + c <= budget {
            used += c;
            kept.push(line);
        } else {
            omitted += 1;
        }
    }
    t["attempts"] = json!(kept);
    if omitted > 0 {
        t["attempts_omitted"] = json!(omitted);
    }
    t
}

/// Attempt `which` (`stage/n`) of the ticket whole: its records (one per
/// lane that ran it) without files, then its files from `from`, as many
/// as fit; `next_from` is where the next call starts.
pub fn attempt(detail: &Value, which: &str, from: usize) -> Result<Value, String> {
    let (stage, n) = which
        .rsplit_once('/')
        .and_then(|(s, n)| Some((s, n.parse::<u64>().ok()?)))
        .ok_or_else(|| format!("attempt {which:?}: give it as stage/n, as an event names it"))?;
    let found: Vec<&Value> = detail["attempts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| str_of(a, "stage") == stage && a["n"].as_u64() == Some(n))
        .collect();
    if found.is_empty() {
        return Err(format!(
            "the ticket has no attempt {which}; `ticket` lists its attempts"
        ));
    }
    let records: Vec<Value> = found
        .iter()
        .map(|a| {
            let mut a = (*a).clone();
            if let Some(map) = a.as_object_mut() {
                map.remove("files");
            }
            a
        })
        .collect();
    let files: Vec<Value> = found
        .iter()
        .flat_map(|a| a["files"].as_array().cloned().unwrap_or_default())
        .collect();
    let mut out = json!({
        "id": detail["id"],
        "attempt": which,
        "records": records,
        "files": [],
    });
    let budget = REPLY_BUDGET - 200;
    let mut used = size(&out);
    let mut kept = Vec::new();
    let mut next = None;
    for (i, f) in files.iter().enumerate().skip(from) {
        let c = cost(f, 1);
        if !kept.is_empty() && used + c > budget {
            next = Some(i);
            break;
        }
        used += c;
        kept.push(f.clone());
    }
    out["files"] = json!(kept);
    if let Some(i) = next {
        out["next_from"] = json!(i);
        out["hint"] = json!("more files: ask again with `files_from` set to `next_from`");
    }
    Ok(out)
}

// --- files

/// What `ticket_file` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileReply {
    /// A window of text with its header line.
    Text(String),
    /// A picture, with a line naming it.
    Image {
        data: String,
        mime: String,
        caption: String,
    },
}

/// A file read as an agent gets it: an image as a picture, text as one
/// window of at most [`FILE_WINDOW`] characters from `offset` (from the
/// end when negative) under a header line saying where it is.
#[must_use]
pub fn file(reply: &Value, offset: Option<i64>) -> FileReply {
    let key = str_of(reply, "key");
    if let (Some(media), Some(data)) = (reply["media"].as_str(), reply["data"].as_str()) {
        return FileReply::Image {
            data: data.to_owned(),
            mime: media.to_owned(),
            caption: format!("file {key}: {media}"),
        };
    }
    let text = str_of(reply, "text");
    let total = text.chars().count();
    let start = match offset {
        None => 0,
        Some(o) if o >= 0 => usize::try_from(o).unwrap_or(usize::MAX).min(total),
        Some(o) => total.saturating_sub(usize::try_from(o.unsigned_abs()).unwrap_or(usize::MAX)),
    };
    let end = (start + FILE_WINDOW).min(total);
    let window: String = text.chars().skip(start).take(end - start).collect();
    let mut header = format!("file {key}: characters {start}-{end} of {total}");
    if end < total {
        use std::fmt::Write as _;
        let _ = write!(header, "; next offset {end}");
    }
    let host_cut = reply["truncated"]
        .as_array()
        .is_some_and(|t| t.iter().any(|f| f == "text"));
    if host_cut {
        header.push_str(if reply["cut"] == "start" {
            "; the host kept the end of a longer file (its start was cut)"
        } else {
            "; the host kept the start of a longer file (its end was cut)"
        });
    }
    FileReply::Text(format!("{header}\n{window}"))
}

// --- waits

/// What a ticket `wait` waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitFor {
    Decision,
    Stage,
    Done,
    Any,
}

impl WaitFor {
    /// The word an agent gives, `any` when none.
    pub fn parse(word: Option<&str>) -> Result<Self, String> {
        Ok(match word.unwrap_or("any") {
            "decision" => Self::Decision,
            "stage" => Self::Stage,
            "done" => Self::Done,
            "any" => Self::Any,
            other => {
                return Err(format!("for {other:?}: give decision, stage, done or any"));
            }
        })
    }

    /// Whether it reads the event log, or the record alone may answer.
    #[must_use]
    pub fn needs_events(self) -> bool {
        matches!(self, Self::Stage | Self::Any)
    }
}

/// What [`judge`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum Judged {
    /// The reply to send.
    Return(Value),
    /// Nothing yet. `last` is the highest seq looked at, held below the
    /// first event whose write may still be landing; `settle` says the
    /// record and the log are out of step, so read again soon.
    Wait { last: u64, settle: bool },
}

/// The record's stage name, `done` once past the last.
fn record_stage(ticket: &Value) -> &str {
    ticket["stage"].as_str().unwrap_or("done")
}

fn seq(e: &Value) -> u64 {
    e["seq"].as_u64().unwrap_or(0)
}

/// Whether the record bears out event `e`, as Dispatch's own wait checks
/// it. A restart is borne out once the record's write reaches the
/// event's time; the port serves no restarts to check it closer.
fn confirmed(e: &Value, ticket: &Value) -> bool {
    match str_of(e, "kind") {
        "decision" => e["decision"].as_str().is_some_and(|id| {
            ticket["decisions"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|d| str_of(d, "id") == id)
        }),
        "stage" | "sent-back" => e["stage"].as_str().unwrap_or("done") == record_stage(ticket),
        _ => ticket["updated_ms"].as_u64().unwrap_or(0) >= e["at_ms"].as_u64().unwrap_or(0),
    }
}

/// Whether the write that logged `e` may not have landed in the record
/// yet: a line is appended before its record is written, and a record at
/// the line's own time may be the first of two writes that millisecond.
fn in_flight(e: &Value, ticket: &Value) -> bool {
    ticket["updated_ms"].as_u64().unwrap_or(0) <= e["at_ms"].as_u64().unwrap_or(0)
}

/// The cursor of a wait given no `since`: the newest seq at the first
/// read, held below the first line whose write may still be landing, so
/// that line is returned once the record bears it out.
#[must_use]
pub fn base(ticket: &Value, events: &[Value]) -> u64 {
    events
        .iter()
        .take_while(|e| confirmed(e, ticket) || !in_flight(e, ticket))
        .last()
        .map_or(0, seq)
}

/// The ticket's part of a wait's reply.
fn ticket_head(t: &Value) -> Value {
    json!({
        "id": t["id"],
        "number": t["number"],
        "state": t["state"],
        "stage": t["stage"],
        "standing": t["standing"],
    })
}

/// A decision as a wait returns it: what answering it takes, and what
/// a fix note was read as when the decision carries that.
fn decision_head(d: &Value) -> Value {
    let mut head = json!({
        "id": d["id"],
        "stage": d["stage"],
        "name": d["name"],
        "question": d["question"],
        "options": d["options"],
        "recommendation": d["recommendation"],
        "multiple": d["multiple"],
        "needs_note": d["needs_note"],
    });
    if !d["fix_selection"].is_null() {
        head["fix_selection"] = d["fix_selection"].clone();
    }
    head
}

/// Decide a ticket wait from the record `ticket` and its `events` (none
/// when the host serves no event log). `since` is the agent's cursor;
/// [`base`] of the first read is the cursor without one.
#[must_use]
pub fn judge(
    what: WaitFor,
    since: Option<u64>,
    base: u64,
    ticket: &Value,
    events: Option<&[Value]>,
) -> Judged {
    let cursor = since.unwrap_or(base);
    let state = str_of(ticket, "state");
    let ended = matches!(state, "parked" | "closed");
    let reply = |reason: &str, event: Option<&Value>, decision: Option<&Value>, last: u64| {
        let mut out = json!({
            "changed": true,
            "reason": reason,
            "ticket": ticket_head(ticket),
            "last": last,
        });
        if let Some(e) = event {
            out["event"] = event_line(e);
        }
        if let Some(d) = decision {
            out["decision"] = decision_head(d);
        }
        out
    };
    let pending: Vec<&Value> = {
        let mut p: Vec<&Value> = ticket["decisions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| str_of(d, "state") == "pending")
            .collect();
        p.sort_by_key(|d| d["made_ms"].as_u64().unwrap_or(0));
        p
    };
    let all = events.unwrap_or_default();
    let newest = all.iter().map(seq).max().unwrap_or(cursor).max(cursor);
    let is_pending = |id: &str| pending.iter().any(|d| str_of(d, "id") == id);

    // The log after the cursor in seq order, each line confirmed against
    // the record, up to the first whose write may still be landing.
    let mut last = cursor;
    let mut settle = false;
    let mut borne: Vec<&Value> = Vec::new();
    for e in all.iter().filter(|e| seq(e) > cursor) {
        if confirmed(e, ticket) {
            borne.push(e);
            last = seq(e);
        } else if in_flight(e, ticket) {
            settle = true;
            break;
        } else {
            // Superseded or withdrawn: the record has passed it.
            last = seq(e);
        }
    }

    // A pending decision wins over every other event, and is reported
    // ahead of an ended state for every kind of wait. Without `since`, a
    // `decision` wait or an ended ticket returns it at once, as does a
    // host with no log to place it; else it is one logged after the cursor.
    if matches!(what, WaitFor::Decision | WaitFor::Any) || ended {
        let at_once = since.is_none() && (what == WaitFor::Decision || ended);
        let found = if at_once || events.is_none() {
            pending.first().map(|d| {
                let id = str_of(d, "id");
                let e = all
                    .iter()
                    .rev()
                    .find(|e| str_of(e, "kind") == "decision" && str_of(e, "decision") == id);
                (*d, e)
            })
        } else {
            borne.iter().find_map(|e| {
                let id = str_of(e, "decision");
                (str_of(e, "kind") == "decision" && is_pending(id))
                    .then(|| pending.iter().find(|d| str_of(d, "id") == id))
                    .flatten()
                    .map(|d| (*d, Some(*e)))
            })
        };
        if let Some((d, e)) = found {
            let last = e.map_or(newest, seq);
            return Judged::Return(reply("decision", e, Some(d), last));
        }
    }
    let wanted = |kind: &str| match what {
        WaitFor::Stage => matches!(kind, "stage" | "sent-back" | "restarted"),
        WaitFor::Any => true,
        WaitFor::Decision | WaitFor::Done => false,
    };
    if let Some(e) = borne.iter().find(|e| wanted(str_of(e, "kind"))) {
        let mut out = reply(str_of(e, "kind"), Some(e), None, seq(e));
        if ended {
            out["ended"] = json!(true);
        }
        return Judged::Return(out);
    }

    if what == WaitFor::Done
        && state == "closed"
        && str_of(ticket, "reason") == dispatch_control::DONE_REASON
    {
        let event = all.iter().rev().find(|e| str_of(e, "kind") == "closed");
        return Judged::Return(reply("done", event, None, newest));
    }
    if ended {
        let mut out = reply(state, None, None, last);
        out["ended"] = json!(true);
        return Judged::Return(out);
    }
    Judged::Wait { last, settle }
}

#[cfg(test)]
#[allow(
    clippy::needless_pass_by_value,
    clippy::cast_possible_truncation,
    clippy::assert_is_empty,
    clippy::similar_names
)] // fixtures read as the tests use them
mod tests {
    use super::*;

    fn summary(i: usize, state: &str, updated: u64) -> Value {
        json!({
            "id": format!("t{i}"),
            "project": if i.is_multiple_of(2) { "Orchard" } else { "Grove" },
            "number": i,
            "title": format!("ticket {i} {}", "w".repeat(150)),
            "state": state,
            "stage": "implement",
            "standing": "running implement\nfor a while",
            "stages": ["investigate", "plan", "implement", "review", "ready"],
            "url": "https://example.invalid/issues/1",
            "current_session": "0123abcd-0000-0000-0000-000000000000",
            "root_project": "Orchard",
            "decisions": [],
            "updated_ms": updated,
            "created_ms": 1,
        })
    }

    fn listing(tickets: Vec<Value>) -> Value {
        json!({
            "connected": true,
            "projects": [
                { "name": "Orchard", "slots": 2, "running": 1, "pending": 3, "waiting_on_me": 5, "queue": [] },
                { "name": "Grove", "slots": 1, "running": 0, "pending": 0, "waiting_on_me": 5, "queue": [] },
            ],
            "tickets": tickets,
            "dropped": 2,
        })
    }

    #[test]
    fn the_default_list_holds_open_tickets_one_line_each() {
        let mut ts: Vec<Value> = (0..100).map(|i| summary(i, "closed", i as u64)).collect();
        ts.extend((100..105).map(|i| summary(i, "active", 1)));
        ts[100]["decisions"] = json!([
            { "id": "d1", "name": "lanes", "state": "pending" },
            { "id": "d0", "name": "merge", "state": "answered" },
        ]);
        let l = listing(ts);
        let out = tickets(&l, None, None, false).unwrap();
        let lines = out["tickets"].as_array().unwrap();
        assert_eq!(lines.len(), 5);
        let first = lines[0].as_str().unwrap();
        assert!(first.starts_with("t100 | #100 | Orchard | active | implement | running implement for a while | ticket 100"), "{first}");
        assert!(first.ends_with("… | decisions: d1 lanes"), "{first}");
        assert!(!first.contains('\n'));
        assert_eq!(out["dropped"], 2);
        assert!(out.get("omitted").is_none());

        let all = tickets(&l, Some("all"), None, false).unwrap();
        assert!(size(&all) <= REPLY_BUDGET);
        let full = tickets(&l, Some("all"), None, true).unwrap();
        assert!(size(&full) <= REPLY_BUDGET, "{}", size(&full));
        assert!(full["omitted"].as_u64().unwrap() > 0);
        // The closed ones go first, so every open one stays.
        let ids: Vec<&str> = full["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        for i in 100..105 {
            assert!(ids.contains(&format!("t{i}").as_str()));
        }
        assert!(!ids.contains(&"t0"), "the longest untouched goes first");

        let grove = tickets(&l, Some("closed"), Some("Grove"), false).unwrap();
        assert_eq!(grove["tickets"].as_array().unwrap().len(), 50);
        assert_eq!(grove["projects"].as_array().unwrap().len(), 1);
        assert!(
            tickets(&l, Some("waiting"), None, false)
                .unwrap_err()
                .contains("parking")
        );
    }

    #[test]
    fn three_hundred_open_tickets_fit_with_the_rest_counted() {
        let ts: Vec<Value> = (0..300).map(|i| summary(i, "active", 1)).collect();
        let out = tickets(&listing(ts), None, None, false).unwrap();
        assert!(size(&out) <= REPLY_BUDGET, "{}", size(&out));
        let kept = out["tickets"].as_array().unwrap().len();
        assert_eq!(kept + out["omitted"].as_u64().unwrap() as usize, 300);
        assert!(out["hint"].as_str().unwrap().contains("project"));
        // From the end: the first stays.
        assert!(out["tickets"][0].as_str().unwrap().starts_with("t0 |"));
    }

    #[test]
    fn waiting_on_me_is_the_count_beside_its_limit() {
        let out = tickets(&listing(vec![]), None, None, false).unwrap();
        let p = &out["projects"][0];
        assert_eq!(
            (p["waiting_on_me"].clone(), p["waiting_on_me_limit"].clone()),
            (json!(3), json!(5))
        );
        assert!(p.get("pending").is_none());
    }

    fn ev(seq: u64, kind: &str, text: &str) -> Value {
        json!({
            "seq": seq, "at_ms": seq, "stage": "implement", "kind": kind, "text": text,
            "attempt": null, "decision": null, "head": null, "url": null,
        })
    }

    fn log(seqs: impl IntoIterator<Item = u64>, text: &str) -> Value {
        json!({
            "events": seqs.into_iter().map(|s| ev(s, "note", text)).collect::<Vec<_>>(),
            "last": 9_999,
            "unavailable": false,
        })
    }

    fn seqs(out: &Value) -> Vec<u64> {
        out["events"].as_array().unwrap().iter().map(seq).collect()
    }

    #[test]
    fn events_tail_and_page_forward_and_say_where_they_end() {
        let l = log(1..=50, "x");
        let tail = events(&l, None, None);
        assert_eq!(seqs(&tail), (31..=50).collect::<Vec<_>>());
        assert_eq!(
            (tail["earlier"].clone(), tail["last"].clone()),
            (json!(30), json!(50))
        );
        assert!(
            tail["events"][0].get("decision").is_none(),
            "nulls left out"
        );

        let page = events(&l, Some(10), Some(5));
        assert_eq!(seqs(&page), [11, 12, 13, 14, 15]);
        assert_eq!(
            (page["more"].clone(), page["last"].clone()),
            (json!(true), json!(15))
        );

        let none = events(&l, Some(50), None);
        assert!(seqs(&none).is_empty());
        assert_eq!(none["last"], 50, "nothing new returns since");
        assert!(none.get("more").is_none());
        // The port's own cursor, of every ticket, is never passed on.
        assert_ne!(tail["last"], 9_999);
    }

    #[test]
    fn a_large_limit_over_long_lines_stays_under_the_budget_and_moves_last_back() {
        let l = log(1..=500, &"y".repeat(400));
        let page = events(&l, Some(0), Some(500));
        assert!(size(&page) <= REPLY_BUDGET);
        let got = seqs(&page);
        assert!(got.len() < 500 && got[0] == 1);
        assert_eq!(page["last"], *got.last().unwrap());
        assert_eq!(page["more"], true);
        assert_eq!(page["events"][0]["cut"], true);
        assert_eq!(
            page["events"][0]["text"].as_str().unwrap().chars().count(),
            200
        );
        let tail = events(&l, None, Some(500));
        assert!(size(&tail) <= REPLY_BUDGET);
        assert_eq!(*seqs(&tail).last().unwrap(), 500);
        assert!(tail["earlier"].as_u64().unwrap() > 0);
    }

    #[test]
    fn paging_interleaved_seqs_skips_none() {
        let l = log([2, 5, 9], "x");
        let mut since = 0;
        let mut seen = Vec::new();
        loop {
            let page = events(&l, Some(since), Some(1));
            let got = seqs(&page);
            if got.is_empty() {
                break;
            }
            seen.extend(got);
            since = page["last"].as_u64().unwrap();
        }
        assert_eq!(seen, [2, 5, 9]);
    }

    fn file_entry(stage: &str, n: u64, name: &str, kind: &str) -> Value {
        json!({
            "key": format!("{stage}{n}{name}"), "stage": stage, "n": n, "name": name,
            "kind": kind, "bytes": null, "modified_ms": null, "inline": true, "image": false,
        })
    }

    fn attempt_of(stage: &str, n: u64, evidence: usize) -> Value {
        let mut files = vec![
            file_entry(stage, n, "notes", "artifact"),
            file_entry(stage, n, "round 1 findings", "findings"),
            file_entry(stage, n, "round 1 response", "response"),
        ];
        files.extend((0..evidence).map(|i| file_entry(stage, n, &format!("e{i}.md"), "evidence")));
        json!({ "stage": stage, "n": n, "state": "complete", "kind": "agent", "rounds": [], "files": files })
    }

    fn detail(attempts: Vec<Value>, decisions: Vec<Value>, body: usize) -> Value {
        json!({
            "id": "t1", "number": 7, "project": "Orchard", "state": "active", "stage": "implement",
            "title": "t".repeat(300), "standing": "s", "decisions": decisions,
            "body": "b".repeat(body), "attempts": attempts, "lanes": [], "holds": [],
        })
    }

    fn settled(i: usize) -> Value {
        json!({
            "id": format!("s{i}"), "stage": "plan", "name": "finalize", "state": "answered",
            "answer": "finalize", "answered_by": "owner", "question": "q".repeat(2_000),
            "options": ["finalize", "revise"], "note_routes": [],
        })
    }

    fn keys(v: &Value) -> Vec<String> {
        v["attempts"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|a| a["files"].as_array().unwrap().clone())
            .map(|f| f["key"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_settled_decision_keeps_its_fix_selection_through_the_trim() {
        let mut ds: Vec<Value> = (0..30).map(settled).collect();
        ds[0]["fix_selection"] = json!("fix note selects points 1, 3 of 5");
        let out = ticket(&detail(vec![attempt_of("plan", 1, 1)], ds, 10));
        assert_eq!(out["decisions"][0]["cut"], true);
        assert_eq!(
            out["decisions"][0]["fix_selection"],
            "fix note selects points 1, 3 of 5"
        );
        assert!(out["decisions"][1].get("fix_selection").is_none());
    }

    #[test]
    fn a_ticket_that_fits_is_whole_and_trims_apply_in_order() {
        let small = detail(vec![attempt_of("plan", 1, 1)], vec![settled(0)], 10);
        assert_eq!(ticket(&small), small);

        // Step 1 is enough.
        let t = detail(
            vec![attempt_of("plan", 1, 1)],
            (0..30).map(settled).collect(),
            10,
        );
        let out = ticket(&t);
        assert!(size(&out) <= REPLY_BUDGET);
        assert_eq!(out["decisions"][0]["cut"], true);
        assert!(out["decisions"][0].get("question").is_none());
        assert!(out.get("body_cut").is_none());

        // Step 2: old evidence goes, every round file stays.
        let t = detail(
            vec![attempt_of("try", 1, 400), attempt_of("try", 2, 3)],
            vec![],
            10,
        );
        let out = ticket(&t);
        assert!(size(&out) <= REPLY_BUDGET, "{}", size(&out));
        assert_eq!(out["attempts"][0]["files_omitted"], 400);
        assert_eq!(out["attempts"][1]["files"].as_array().unwrap().len(), 6);
        assert!(keys(&out).iter().any(|k| k == "try1round 1 response"));

        // Step 3: the body.
        let t = detail(vec![attempt_of("plan", 1, 1)], vec![], 60_000);
        let out = ticket(&t);
        assert_eq!(out["body_cut"], true);
        assert_eq!(out["body"].as_str().unwrap().chars().count(), 4_000);
        assert_eq!(keys(&out).len(), 4);
        assert!(out["hint"].as_str().unwrap().contains("attempt"));
    }

    #[test]
    fn a_ticket_still_over_fits_at_the_last_step_and_every_key_pages_once() {
        let mut attempts: Vec<Value> = (1..=600).map(|n| attempt_of("implement", n, 0)).collect();
        attempts[599] = attempt_of("implement", 600, 500);
        let pending: Vec<Value> = (0..30)
            .map(|i| {
                json!({
                    "id": format!("p{i}"), "stage": "plan", "name": "finalize", "state": "pending",
                    "question": "q".repeat(3_000), "options": ["finalize", "revise"],
                    "recommendation": null, "multiple": false, "needs_note": [], "made_ms": i,
                })
            })
            .collect();
        let t = detail(attempts, pending, 100);
        let out = ticket(&t);
        assert!(size(&out) <= REPLY_BUDGET, "{}", size(&out));
        assert_eq!(out["trimmed"], true);
        assert!(out["decisions_omitted"].as_u64().unwrap() > 0);
        assert!(out["attempts_omitted"].as_u64().unwrap() > 0);
        assert_eq!(out["attempts"][0], "implement/600 complete, 503 files");
        assert_eq!(out["title"].as_str().unwrap().chars().count(), 200);
        assert_eq!(
            out["decisions"][0]["question"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            2_000
        );

        let mut seen = Vec::new();
        let mut from = 0;
        loop {
            let page = attempt(&t, "implement/600", from).unwrap();
            assert!(size(&page) <= REPLY_BUDGET);
            assert!(page["records"][0].get("files").is_none());
            seen.extend(
                page["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|f| f["key"].as_str().unwrap().to_owned()),
            );
            match page["next_from"].as_u64() {
                Some(n) => from = n as usize,
                None => break,
            }
        }
        let want: Vec<String> = t["attempts"][599]["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["key"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(seen, want);
        assert!(attempt(&t, "implement/601", 0).is_err());
        assert!(attempt(&t, "implement", 0).is_err());
    }

    fn text_of(reply: &FileReply) -> &str {
        match reply {
            FileReply::Text(t) => t,
            FileReply::Image { .. } => panic!("an image"),
        }
    }

    #[test]
    fn file_windows_from_the_start_the_end_and_on_a_character() {
        let text: String = "é".repeat(50_000) + "the end";
        let reply = json!({ "key": "k", "text": text });
        let first = file(&reply, None);
        let (head, body) = text_of(&first).split_once('\n').unwrap();
        assert_eq!(
            head,
            "file k: characters 0-39000 of 50007; next offset 39000"
        );
        assert_eq!(body.chars().count(), FILE_WINDOW);
        assert!(size(&json!(text_of(&first))) <= REPLY_BUDGET);
        let next = file(&reply, Some(39_000));
        assert!(text_of(&next).starts_with("file k: characters 39000-50007 of 50007\n"));
        let tail = file(&reply, Some(-7));
        assert_eq!(
            text_of(&tail),
            "file k: characters 50000-50007 of 50007\nthe end"
        );
        let past = file(&reply, Some(90_000));
        assert!(text_of(&past).starts_with("file k: characters 50007-50007"));

        let cut = json!({ "key": "k", "text": "tail", "truncated": ["text"], "cut": "start" });
        assert!(text_of(&file(&cut, None)).contains("its start was cut"));
        let image = json!({ "key": "k", "media": "image/png", "data": "iVBO" });
        assert_eq!(
            file(&image, None),
            FileReply::Image {
                data: "iVBO".into(),
                mime: "image/png".into(),
                caption: "file k: image/png".into()
            }
        );
    }

    fn record(state: &str, stage: Option<&str>, updated: u64, decisions: Value) -> Value {
        json!({
            "id": "t1", "number": 7, "state": state, "stage": stage, "standing": "s",
            "reason": null, "updated_ms": updated, "decisions": decisions, "body": "long",
        })
    }

    fn pending(id: &str, made: u64) -> Value {
        json!({
            "id": id, "stage": "plan", "name": "finalize", "state": "pending", "made_ms": made,
            "question": "Finalize?", "options": ["finalize", "revise"], "recommendation": "finalize",
            "multiple": false, "needs_note": ["revise"],
        })
    }

    fn at(seq: u64, at_ms: u64, kind: &str, stage: Option<&str>, decision: Option<&str>) -> Value {
        json!({ "seq": seq, "at_ms": at_ms, "kind": kind, "stage": stage, "text": kind, "decision": decision })
    }

    fn returned(j: &Judged) -> &Value {
        match j {
            Judged::Return(v) => v,
            Judged::Wait { .. } => panic!("waits: {j:?}"),
        }
    }

    #[test]
    fn a_pending_decision_returns_at_once_without_since_and_after_since_with_it() {
        let t = record(
            "active",
            Some("plan"),
            50,
            json!([pending("d2", 9), pending("d1", 3)]),
        );
        let log = vec![
            at(4, 3, "decision", Some("plan"), Some("d1")),
            at(8, 9, "decision", Some("plan"), Some("d2")),
        ];
        let out = judge(WaitFor::Decision, None, 8, &t, Some(&log));
        let v = returned(&out);
        assert_eq!(v["decision"]["id"], "d1", "the oldest first");
        assert_eq!(v["decision"]["options"], json!(["finalize", "revise"]));
        assert!(v["ticket"].get("body").is_none());
        assert_eq!(v["last"], 4);
        let v = judge(WaitFor::Decision, Some(4), 8, &t, Some(&log));
        assert_eq!(returned(&v)["decision"]["id"], "d2");
        assert_eq!(returned(&v)["last"], 8);
        assert_eq!(
            judge(WaitFor::Decision, Some(8), 8, &t, Some(&log)),
            Judged::Wait {
                last: 8,
                settle: false
            }
        );
        // No log to place it: the record answers.
        let v = judge(WaitFor::Decision, Some(8), 0, &t, None);
        assert_eq!(returned(&v)["decision"]["id"], "d1");
        assert!(returned(&v).get("event").is_none());
    }

    #[test]
    fn an_answered_decision_after_since_is_not_returned_and_one_ahead_of_the_record_holds() {
        let mut answered = pending("d1", 3);
        answered["state"] = json!("answered");
        let t = record("active", Some("plan"), 50, json!([answered]));
        let log = vec![at(4, 3, "decision", Some("plan"), Some("d1"))];
        assert_eq!(
            judge(WaitFor::Decision, Some(0), 0, &t, Some(&log)),
            Judged::Wait {
                last: 4,
                settle: false
            }
        );
        // Logged, not yet in the record: held below it, read again soon.
        let t = record("active", Some("plan"), 3, json!([]));
        assert_eq!(
            judge(WaitFor::Decision, Some(0), 0, &t, Some(&log)),
            Judged::Wait {
                last: 0,
                settle: true
            }
        );
        let t = record("active", Some("plan"), 5, json!([pending("d1", 3)]));
        let v = judge(WaitFor::Decision, Some(0), 0, &t, Some(&log));
        assert_eq!(returned(&v)["decision"]["id"], "d1");
    }

    #[test]
    fn a_stage_is_returned_once_the_record_bears_it_out() {
        let log = vec![
            at(3, 10, "attempt-ended", Some("plan"), None),
            at(4, 20, "stage", Some("implement"), None),
        ];
        let behind = record("active", Some("plan"), 20, json!([]));
        assert_eq!(
            judge(WaitFor::Stage, Some(2), 2, &behind, Some(&log)),
            Judged::Wait {
                last: 3,
                settle: true
            }
        );
        let moved = record("active", Some("implement"), 21, json!([]));
        let v = judge(WaitFor::Stage, Some(2), 2, &moved, Some(&log));
        assert_eq!(returned(&v)["reason"], "stage");
        assert_eq!(returned(&v)["last"], 4);
        assert_eq!(returned(&v)["event"]["stage"], "implement");

        let sent = vec![at(5, 30, "sent-back", Some("plan"), None)];
        assert!(matches!(
            judge(WaitFor::Stage, Some(4), 4, &moved, Some(&sent)),
            Judged::Wait {
                last: 4,
                settle: true
            }
        ));
        // Passed by the record with another stage: dropped, not held.
        let later = record("active", Some("review"), 40, json!([]));
        assert_eq!(
            judge(WaitFor::Stage, Some(4), 4, &later, Some(&sent)),
            Judged::Wait {
                last: 5,
                settle: false
            }
        );
        let back = record("active", Some("plan"), 31, json!([]));
        assert_eq!(
            returned(&judge(WaitFor::Stage, Some(4), 4, &back, Some(&sent)))["reason"],
            "sent-back"
        );
    }

    #[test]
    fn a_restart_ahead_of_the_records_write_is_held() {
        let log = vec![at(6, 50, "restarted", Some("plan"), None)];
        let t = record("active", Some("plan"), 49, json!([]));
        assert_eq!(
            judge(WaitFor::Stage, Some(5), 5, &t, Some(&log)),
            Judged::Wait {
                last: 5,
                settle: true
            }
        );
        let t = record("active", Some("plan"), 51, json!([]));
        assert_eq!(
            returned(&judge(WaitFor::Stage, Some(5), 5, &t, Some(&log)))["reason"],
            "restarted"
        );
    }

    #[test]
    fn done_is_a_close_with_every_stage_done_and_another_close_ends_the_wait() {
        let mut done = record("closed", None, 60, json!([]));
        done["reason"] = json!(dispatch_control::DONE_REASON);
        let log = vec![at(9, 59, "closed", None, None)];
        let v = judge(WaitFor::Done, None, 9, &done, Some(&log));
        assert_eq!(
            (
                returned(&v)["reason"].clone(),
                returned(&v)["changed"].clone()
            ),
            (json!("done"), json!(true))
        );
        assert!(returned(&v).get("ended").is_none());

        let mut other = record("closed", Some("plan"), 60, json!([]));
        other["reason"] = json!("closed by the owner");
        let v = judge(WaitFor::Done, None, 9, &other, Some(&log));
        assert_eq!(returned(&v)["ended"], true);
    }

    #[test]
    fn a_park_ends_each_kind_but_a_pending_decision_is_reported_ahead_of_it() {
        let parked = record("parked", Some("plan"), 60, json!([]));
        for what in [
            WaitFor::Decision,
            WaitFor::Stage,
            WaitFor::Done,
            WaitFor::Any,
        ] {
            let v = judge(what, Some(9), 9, &parked, Some(&[]));
            assert_eq!(returned(&v)["ended"], true, "{what:?}");
            assert_eq!(returned(&v)["reason"], "parked");
        }
        let waiting = record("parked", Some("plan"), 60, json!([pending("d1", 3)]));
        let log = vec![at(10, 59, "decision", Some("plan"), Some("d1"))];
        for what in [WaitFor::Stage, WaitFor::Done] {
            for since in [None, Some(9)] {
                let v = judge(what, since, 9, &waiting, Some(&log));
                assert_eq!(returned(&v)["decision"]["id"], "d1", "{what:?}");
                assert!(returned(&v).get("ended").is_none());
            }
            // Once the agent has passed it, the park ends the wait.
            let v = judge(what, Some(10), 10, &waiting, Some(&log));
            assert_eq!(returned(&v)["ended"], true);
        }
        // Parking is not settled yet.
        let parking = record("parking", Some("plan"), 60, json!([]));
        assert!(matches!(
            judge(WaitFor::Stage, Some(9), 9, &parking, Some(&[])),
            Judged::Wait { .. }
        ));
    }

    #[test]
    fn a_line_in_flight_at_the_first_read_is_returned_once_borne_out() {
        let log = vec![
            at(11, 10, "attempt-ended", Some("plan"), None),
            at(12, 20, "stage", Some("implement"), None),
        ];
        let behind = record("active", Some("plan"), 15, json!([]));
        let from = base(&behind, &log);
        assert_eq!(from, 11);
        assert_eq!(
            judge(WaitFor::Stage, None, from, &behind, Some(&log)),
            Judged::Wait {
                last: 11,
                settle: true
            }
        );
        let moved = record("active", Some("implement"), 21, json!([]));
        let v = judge(WaitFor::Stage, None, from, &moved, Some(&log));
        assert_eq!(returned(&v)["last"], 12);
        assert_eq!(base(&moved, &log), 12);
    }

    #[test]
    fn an_event_of_an_ended_ticket_says_it_ended() {
        let log = vec![
            at(10, 50, "stage", Some("plan"), None),
            at(11, 59, "parked", Some("plan"), None),
        ];
        let t = record("parked", Some("plan"), 60, json!([]));
        for what in [WaitFor::Stage, WaitFor::Any] {
            let v = judge(what, Some(9), 9, &t, Some(&log));
            assert_eq!(returned(&v)["event"]["seq"], 10, "{what:?}");
            assert_eq!(returned(&v)["ended"], true, "{what:?}");
        }
        let v = judge(WaitFor::Any, Some(10), 10, &t, Some(&log));
        assert_eq!(returned(&v)["reason"], "parked");
        assert_eq!(returned(&v)["ended"], true);
    }

    #[test]
    fn an_any_wait_without_since_waits_past_a_decision_already_pending() {
        let t = record("active", Some("plan"), 50, json!([pending("d1", 3)]));
        let mut log = vec![at(4, 3, "decision", Some("plan"), Some("d1"))];
        assert_eq!(
            judge(WaitFor::Any, None, 4, &t, Some(&log)),
            Judged::Wait {
                last: 4,
                settle: false
            }
        );
        log.push(at(5, 40, "pushed", Some("plan"), None));
        let v = judge(WaitFor::Any, None, 4, &t, Some(&log));
        assert_eq!(returned(&v)["reason"], "pushed");
    }

    #[test]
    fn a_timeout_cursor_is_the_highest_seq_looked_at() {
        let log = vec![
            at(3, 10, "attempt-ended", Some("plan"), None),
            at(4, 11, "pushed", Some("plan"), None),
        ];
        let t = record("active", Some("plan"), 30, json!([]));
        assert_eq!(
            judge(WaitFor::Stage, None, 2, &t, Some(&log)),
            Judged::Wait {
                last: 4,
                settle: false
            }
        );
        let v = judge(WaitFor::Any, Some(2), 2, &t, Some(&log));
        assert_eq!(returned(&v)["last"], 3);
        assert_eq!(returned(&v)["reason"], "attempt-ended");
    }
}
