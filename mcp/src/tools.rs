//! The tools: each takes `host`, the name a host was paired under
//! (optional while only one is paired), and maps to the host's remote
//! port. There is no raw `send` and no shell: what an agent may type
//! into another agent goes through the owner channel, headed as its
//! own unless the project's pipeline lists the device in `relays`, and
//! what it may run is what the owner made or approved.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use switchboard_control::SESSION_PREFIX_MIN;

use crate::config::{self, Host};
use crate::events::{self, Waited};
use crate::http;
use crate::server::Server;
use crate::shape;

/// `wait`'s default and largest timeouts, in seconds: under the minute
/// a desktop client allows a call, and under the 30-minute idle limit.
pub const WAIT_DEFAULT_SECS: u64 = 45;
/// `wait`'s largest timeout, in seconds: 25 minutes, so a call ends
/// before the client's 30-minute idle limit with time to spare.
pub const WAIT_MAX_SECS: u64 = 1500;
/// `run` and `ask_supervisor`'s default wait, in seconds.
pub const RUN_DEFAULT_SECS: u64 = 45;
/// How often a wait reads again when no event came.
const POLL: Duration = Duration::from_secs(2);
/// How often a long wait reports progress, when the client asked.
const PROGRESS_EVERY: Duration = Duration::from_secs(15);

/// What a `session` argument takes.
const SESSION_ARG: &str = "Session id, or a unique prefix of at least 8 characters";

/// The states after which an owner-channel message changes no more
/// without a new turn of the supervisor, so a wait ends there.
const ASK_FINAL: [&str; 3] = ["answered", "dropped", "withdrawn"];

/// One tool call: the server, its cancel flag, and the client's
/// progress token if it sent one.
pub struct Call<'a> {
    pub server: &'a Server,
    pub cancel: &'a AtomicBool,
    pub progress: Option<Value>,
}

type Outcome = Result<Value, String>;

/// Every tool: name, description, and its arguments' properties and
/// required names (`host` is added to each).
#[allow(clippy::too_many_lines)] // one row per tool
fn table() -> Vec<(&'static str, &'static str, Value, Vec<&'static str>)> {
    let s = |d: &str| json!({ "type": "string", "description": d });
    let n = |d: &str| json!({ "type": "integer", "description": d });
    let b = |d: &str| json!({ "type": "boolean", "description": d });
    vec![
        (
            "hosts",
            "The hosts this server is paired with: name, address, scope, and whether one needs pairing again.",
            json!({}),
            vec![],
        ),
        (
            "projects",
            "The host's projects and their ids.",
            json!({ "all": b("Include Dispatch's own worker projects") }),
            vec![],
        ),
        (
            "sessions",
            "A project's sessions (agents, shells, commands, services) and their state.",
            json!({ "project": s("Project id or name") }),
            vec!["project"],
        ),
        (
            "session",
            "One session's record and state.",
            json!({ "session": s(SESSION_ARG) }),
            vec!["session"],
        ),
        (
            "conversation",
            "The last turns of an agent session's conversation, masked.",
            json!({ "session": s(SESSION_ARG), "turns": n("How many turns, from the last (default 5)") }),
            vec!["session"],
        ),
        (
            "last_response",
            "An agent session's last answer.",
            json!({ "session": s(SESSION_ARG) }),
            vec!["session"],
        ),
        (
            "screen",
            "The last lines of a running session's pane, masked.",
            json!({ "session": s(SESSION_ARG), "lines": n("Lines (default 40)") }),
            vec!["session"],
        ),
        (
            "waiting",
            "The sessions waiting on the owner.",
            json!({}),
            vec![],
        ),
        (
            "tickets",
            "Dispatch's tickets on the host, one line each: `id | #number | project | state | stage | standing | title`, then the decisions waiting on the owner. Open tickets by default. Projects say how many decisions wait (`waiting_on_me`) against their limit. A list too long to fit says how many it left out (`omitted`): narrow it by `project` or `state`.",
            json!({
                "state": s("open (default: every state but closed), all, active, parking, parked, closing or closed"),
                "project": s("Dispatch project name, as tickets carry it"),
                "full": b("Every field of each ticket rather than one line"),
            }),
            vec![],
        ),
        (
            "ticket",
            "One Dispatch ticket: summary, body, attempts with their files (each with a key for `ticket_file`), lanes, decisions. A ticket too large to fit is trimmed and says so; `attempt` then returns one attempt's record and every file key, a page at a time.",
            json!({
                "ticket": s("Ticket id"),
                "attempt": s("One attempt as stage/n, as an event's `attempt` names it"),
                "files_from": n("With `attempt`: the `next_from` of the last page"),
            }),
            vec!["ticket"],
        ),
        (
            "ticket_events",
            "A ticket's event log, oldest to newest: the newest `limit` (default 20), or with `since` the first `limit` after it. `last` is the event seq to pass as `since` next; `earlier` and `more` count what lies outside the page. Seqs are Dispatch's event sequence, shared by every ticket, so they skip.",
            json!({
                "ticket": s("Ticket id"),
                "since": n("An event seq: return the events after it"),
                "limit": n("How many events (default 20, at most 500)"),
            }),
            vec!["ticket"],
        ),
        (
            "ticket_file",
            "One file of a ticket's attempt, by the key `ticket` lists. Text comes back as plain text in windows of at most 39,000 characters under one header line (`characters A-B of N`, the next offset, and whether the host cut a longer file); an image comes back as a picture. A failed check is at the end of the checks log: read it with `offset: -39000`.",
            json!({
                "ticket": s("Ticket id"),
                "key": s("File key"),
                "offset": n("Characters from the start; negative counts from the end"),
            }),
            vec!["ticket", "key"],
        ),
        (
            "brief",
            "A Dispatch project's brief: supervisor (with whether it is running, idle or busy), tickets, what waits on the owner, owner-channel messages not delivered yet, recent events, worktrees, hand-off.",
            json!({ "project": s("Dispatch project name, as tickets carry it") }),
            vec!["project"],
        ),
        (
            "run_output",
            "The output of a command session's run, masked; the last run unless `n` is given.",
            json!({ "session": s(SESSION_ARG), "n": n("Run number"), "lines": n("Lines (default 200)") }),
            vec!["session"],
        ),
        (
            "wait",
            "Block until a session, a ticket or a project changes on the host, or the timeout passes. Loop on it for longer waits. On a ticket, `for` picks what to wait for: `decision` (one waiting on the owner; without `since` a pending one returns at once), `stage` (a stage entered, sent back or restarted), `done` (closed with every stage done) or `any` (the default: any event). A parked or closed ticket ends every wait with `ended: true`, after any decision still pending. The reply carries `last`, the event seq to pass back as `since` so a loop misses nothing, except that a pending decision is reported ahead of earlier events and `last` is then its seq: read those with `ticket_events` from your previous `since`; on a timeout it is `{changed: false, last}`.",
            json!({
                "session": s(SESSION_ARG),
                "ticket": s("Ticket id"),
                "project": s("Project id"),
                "for": s("With `ticket`: decision, stage, done or any (default)"),
                "since": n("With `ticket`: the event seq (a reply's `last`) to wait past; not the event feed's revision"),
                "timeout": n("Seconds (default 45, at most 1500)"),
            }),
            vec![],
        ),
        (
            "new_session",
            "Open a session in a project: claude, codex or shell, in the root or a directory under it.",
            json!({ "project": s("Project id or name"), "name": s("Session name"), "kind": s("claude, codex or shell"), "cwd": s("Directory under the project root"), "prompt": s("An agent's first message") }),
            vec!["project", "name", "kind"],
        ),
        (
            "run",
            "Run a project's command entry (one the owner made or approved) and return its exit code and output, or that it still runs at the timeout.",
            json!({ "project": s("Project id or name"), "entry": s("The command session's name"), "timeout": n("Seconds to wait (default 45)") }),
            vec!["project", "entry"],
        ),
        (
            "decide",
            "Answer a ticket's pending decision; held to what the project's supervisor table allows an agent.",
            json!({ "ticket": s("Ticket id"), "decision": s("Decision id"), "answer": s("The option, or options joined by commas"), "note": s("A note, where the option needs one") }),
            vec!["ticket", "decision", "answer"],
        ),
        (
            "close_ticket",
            "Close a ticket: its worktrees removed, its branch and records kept.",
            json!({ "ticket": s("Ticket id") }),
            vec!["ticket"],
        ),
        (
            "ask_supervisor",
            "Message a Dispatch project's supervisor session through the owner channel. It is typed into the supervisor's pane when it is idle, headed as from this agent, not the owner, unless the project's pipeline lists the device in `relays`. Returns a receipt: the message's `id`, its `state` and, while queued, the `reason` it waits and the supervisor's standing. States: queued (nothing typed; can be withdrawn), typed (keys sent, not yet seen in the conversation; a reason says if a dialog may have taken them), delivered (seen in the conversation), answered (with `reply`), dropped (the supervisor it was for was replaced or killed) or withdrawn. With `wait`, polls until answered, dropped or withdrawn, or the timeout, and returns the last receipt; read it again later with `ask_status` and the id, never by sending it again.",
            json!({ "project": s("Dispatch project name"), "text": s("The message"), "wait": b("Wait for the answer"), "timeout": n("Seconds to wait (default 45)") }),
            vec!["project", "text"],
        ),
        (
            "ask_status",
            "Where an owner-channel message this device sent stands, by the id `ask_supervisor` returned: the same receipt, with the supervisor's `reply` once answered. With `wait`, polls until answered, dropped or withdrawn, or the timeout.",
            json!({ "project": s("Dispatch project name"), "id": s("The message's id, ask- and 12 hex digits"), "wait": b("Wait for the answer"), "timeout": n("Seconds to wait (default 45)") }),
            vec!["project", "id"],
        ),
        (
            "withdraw_ask",
            "Take back an owner-channel message this device sent while it is still queued. Refused (not_queued) once it is being typed or was typed.",
            json!({ "project": s("Dispatch project name"), "id": s("The message's id") }),
            vec!["project", "id"],
        ),
        (
            "dispatch",
            "Dispatch verbs with no tool of their own: `report` a ticket, or `park` it.",
            json!({ "verb": s("report or park"), "ticket": s("Ticket id"), "reason": s("Why it is parked") }),
            vec!["verb", "ticket"],
        ),
        (
            "resume",
            "Resume an agent session's conversation. Spends a paid turn: set `confirm` only when the owner said to resume this session.",
            json!({ "session": s(SESSION_ARG), "confirm": b("The owner said to resume it") }),
            vec!["session", "confirm"],
        ),
        (
            "add_project",
            "Add a project on the host, rooted at a directory inside a folder of the host user's home.",
            json!({ "name": s("Project name"), "root": s("Absolute path on the host"), "space": s("Space id (default: the host's current)") }),
            vec!["name", "root"],
        ),
    ]
}

/// The tools as `tools/list` lists them.
#[must_use]
pub fn list() -> Vec<Value> {
    table()
        .into_iter()
        .map(|(name, description, props, required)| {
            let mut props = props;
            props["host"] = json!({
                "type": "string",
                "description": "The host's name, as `hosts` lists it; may be left out while one is paired",
            });
            json!({
                "name": name,
                "description": description,
                "inputSchema": { "type": "object", "properties": props, "required": required },
            })
        })
        .collect()
}

/// Whether `name` is a tool.
#[must_use]
pub fn known(name: &str) -> bool {
    table().iter().any(|(n, ..)| *n == name)
}

fn arg<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args[name].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn need<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    arg(args, name).ok_or_else(|| format!("`{name}` is required"))
}

fn number(args: &Value, name: &str) -> Option<u64> {
    args[name]
        .as_u64()
        .or_else(|| args[name].as_str().and_then(|s| s.trim().parse().ok()))
}

fn signed(args: &Value, name: &str) -> Option<i64> {
    args[name]
        .as_i64()
        .or_else(|| args[name].as_str().and_then(|s| s.trim().parse().ok()))
}

/// What a tool returns: JSON (or a string sent as it is), or a picture
/// with a line of text naming it.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Json(Value),
    Image {
        data: String,
        mime: String,
        caption: String,
    },
}

/// A value that goes into a path as one segment; anything that would
/// change the path's shape is refused rather than encoded.
fn segment(value: &str) -> Result<&str, String> {
    if value.is_empty()
        || value
            .chars()
            .any(|c| matches!(c, '/' | '?' | '#' | '%' | ' ') || c.is_control())
    {
        return Err(format!("{value:?} cannot be named in a path"));
    }
    Ok(value)
}

fn op() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Run tool `name`.
pub fn run(call: &Call, name: &str, args: &Value) -> Result<Output, String> {
    if name == "hosts" {
        return hosts(call).map(Output::Json);
    }
    let host = pick_host(call, arg(args, "host"))?;
    let c = Conn {
        call,
        addresses: RefCell::new(host.addresses.clone()),
        host,
    };
    if name == "ticket_file" {
        let reply = c.get(&format!(
            "/api/v1/dispatch/tickets/{}/files/{}",
            segment(need(args, "ticket")?)?,
            segment(need(args, "key")?)?
        ))?;
        return Ok(match shape::file(&reply, signed(args, "offset")) {
            shape::FileReply::Text(text) => Output::Json(Value::String(text)),
            shape::FileReply::Image {
                data,
                mime,
                caption,
            } => Output::Image {
                data,
                mime,
                caption,
            },
        });
    }
    run_json(&c, name, args).map(Output::Json)
}

/// Every tool that answers in JSON but `hosts`; `run` handles that one
/// and `ticket_file`.
#[allow(clippy::too_many_lines)] // one arm per tool
fn run_json(c: &Conn, name: &str, args: &Value) -> Outcome {
    match name {
        "projects" => c.get(if args["all"].as_bool() == Some(true) {
            "/api/v1/projects?scope=all"
        } else {
            "/api/v1/projects"
        }),
        "sessions" => {
            let p = c.project_id(need(args, "project")?)?;
            c.get(&format!("/api/v1/projects/{p}/sessions"))
        }
        "session" => c.get(&format!(
            "/api/v1/sessions/{}",
            c.session_id(need(args, "session")?)?
        )),
        "conversation" => {
            let turns = number(args, "turns").unwrap_or(5).clamp(1, 100);
            c.get(&format!(
                "/api/v1/sessions/{}/conversation?from=last&limit={turns}",
                c.session_id(need(args, "session")?)?
            ))
        }
        "last_response" => c.get(&format!(
            "/api/v1/sessions/{}/last-response",
            c.session_id(need(args, "session")?)?
        )),
        "screen" => {
            let lines = number(args, "lines").unwrap_or(40);
            c.get(&format!(
                "/api/v1/sessions/{}/screen?lines={lines}",
                c.session_id(need(args, "session")?)?
            ))
        }
        "waiting" => c.get("/api/v1/waiting"),
        "tickets" => shape::tickets(
            &c.get("/api/v1/dispatch/tickets")?,
            arg(args, "state"),
            arg(args, "project"),
            args["full"].as_bool() == Some(true),
        ),
        "ticket" => {
            let detail = c.get(&format!(
                "/api/v1/dispatch/tickets/{}",
                segment(need(args, "ticket")?)?
            ))?;
            match arg(args, "attempt") {
                Some(which) => {
                    let from = number(args, "files_from").unwrap_or(0);
                    shape::attempt(&detail, which, usize::try_from(from).unwrap_or(usize::MAX))
                }
                None => Ok(shape::ticket(&detail)),
            }
        }
        "ticket_events" => Ok(shape::events(
            &c.get(&format!(
                "/api/v1/dispatch/tickets/{}/events",
                segment(need(args, "ticket")?)?
            ))?,
            number(args, "since"),
            number(args, "limit"),
        )),
        "brief" => {
            c.owner_channel()?;
            c.get(&format!(
                "/api/v1/dispatch/projects/{}/brief",
                segment(need(args, "project")?)?
            ))
        }
        "run_output" => run_output(c, args),
        "wait" => wait(c, args),
        "new_session" => {
            let p = c.project_id(need(args, "project")?)?;
            let mut body = json!({
                "op": op(),
                "name": need(args, "name")?,
                "kind": need(args, "kind")?,
            });
            for field in ["cwd", "prompt"] {
                if let Some(v) = arg(args, field) {
                    body[field] = json!(v);
                }
            }
            c.post(&format!("/api/v1/projects/{p}/sessions"), &body)
        }
        "run" => run_entry(c, args),
        "decide" => {
            c.agent_device()?;
            let mut body = json!({
                "decision": need(args, "decision")?,
                "answer": need(args, "answer")?,
            });
            if let Some(note) = arg(args, "note") {
                body["note"] = json!(note);
            }
            c.post(
                &format!(
                    "/api/v1/dispatch/tickets/{}/decide",
                    segment(need(args, "ticket")?)?
                ),
                &body,
            )
        }
        "close_ticket" => {
            c.agent_device()?;
            c.post(
                &format!(
                    "/api/v1/dispatch/tickets/{}/close",
                    segment(need(args, "ticket")?)?
                ),
                &json!({}),
            )
        }
        "ask_supervisor" => ask_supervisor(c, args),
        "ask_status" => {
            c.owner_channel()?;
            let project = segment(need(args, "project")?)?;
            let id = segment(need(args, "id")?)?;
            let path = format!("/api/v1/dispatch/projects/{project}/supervisor/ask/{id}");
            if args["wait"].as_bool() == Some(true) {
                let until = Instant::now() + seconds(args, RUN_DEFAULT_SECS);
                let feed = c.feed()?;
                let mut since = feed.mark();
                let first = c.get(&path)?;
                poll_ask(c, &feed, &mut since, &path, first, until)
            } else {
                c.get(&path)
            }
        }
        "withdraw_ask" => {
            c.capability(
                "ask_receipt",
                "which cannot withdraw an owner-channel message",
            )?;
            let project = segment(need(args, "project")?)?;
            let id = segment(need(args, "id")?)?;
            c.post(
                &format!("/api/v1/dispatch/projects/{project}/supervisor/ask/{id}/withdraw"),
                &json!({}),
            )
        }
        "dispatch" => {
            c.owner_channel()?;
            let ticket = segment(need(args, "ticket")?)?;
            match need(args, "verb")? {
                "report" => c.get(&format!("/api/v1/dispatch/tickets/{ticket}/report")),
                "park" => {
                    let mut body = json!({});
                    if let Some(reason) = arg(args, "reason") {
                        body["reason"] = json!(reason);
                    }
                    c.post(&format!("/api/v1/dispatch/tickets/{ticket}/park"), &body)
                }
                other => Err(format!(
                    "verb {other:?}: this tool takes report or park; `brief`, `ticket` and `decide` are tools of their own"
                )),
            }
        }
        "resume" => {
            if args["confirm"].as_bool() != Some(true) {
                return Err("resume spends a paid turn and was not sent: set `confirm: true` only when the owner has said to resume this session".into());
            }
            let session = c.session_id(need(args, "session")?)?;
            c.post(
                &format!("/api/v1/sessions/{session}/resume"),
                &json!({ "op": op() }),
            )
        }
        "add_project" => {
            c.owner_channel()?;
            let mut body = json!({
                "op": op(),
                "name": need(args, "name")?,
                "root": need(args, "root")?,
            });
            if let Some(space) = arg(args, "space") {
                body["space"] = json!(space);
            }
            c.post("/api/v1/projects", &body)
        }
        _ => Err(format!("no tool {name}")),
    }
}

/// The paired hosts with no token.
fn hosts(call: &Call) -> Outcome {
    let hosts = config::load(&call.server.dir)?;
    Ok(json!({
        "hosts": hosts.hosts.iter().map(|h| json!({
            "name": h.name,
            "addresses": h.addresses,
            "server_id": h.server_id,
            "scope": h.scope,
            "paired_ms": h.paired_ms,
            "needs_pairing": h.needs_pairing,
        })).collect::<Vec<_>>(),
    }))
}

fn pick_host(call: &Call, name: Option<&str>) -> Result<Host, String> {
    let hosts = config::load(&call.server.dir)?;
    let host = match name {
        Some(name) => hosts.get(name).cloned().ok_or_else(|| {
            format!(
                "no host {name:?} is paired; `hosts` lists them, `switchboard-mcp pair` adds one"
            )
        })?,
        None => match hosts.hosts.as_slice() {
            [one] => one.clone(),
            [] => return Err("no host is paired; run `switchboard-mcp pair` first".into()),
            _ => return Err("several hosts are paired; name one with `host`".into()),
        },
    };
    if host.needs_pairing {
        return Err(repair(&host.name));
    }
    Ok(host)
}

fn repair(name: &str) -> String {
    format!(
        "host {name} needs pairing again (its key changed or it no longer knows this device): open a control pairing window with Agent ticked on the host and run `switchboard-mcp pair {name} --address <host:port> --spki <key> --code <code>`"
    )
}

/// One host for one call.
struct Conn<'a> {
    call: &'a Call<'a>,
    host: Host,
    /// The host's addresses in the order to try them, the one that
    /// last answered first. Dial from this: `host.addresses` keeps the
    /// order the call started with. A `RefCell` lets the `&self` methods
    /// reorder it; the borrow rules are checked at run time instead of
    /// by the compiler.
    addresses: RefCell<Vec<String>>,
}

impl Conn<'_> {
    fn exchange(&self, method: &str, path: &str, body: Option<&Value>) -> Outcome {
        self.try_exchange(method, path, body).map_err(|(_, e)| e)
    }

    /// One request; a failure says whether the request went out with
    /// no reply (`true`), so whether the host acted on it is unknown.
    fn try_exchange(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, (bool, String)> {
        // A clone, so no borrow is held across the network call.
        let addresses = self.addresses.borrow().clone();
        let reply = http::request(
            &addresses,
            &self.host.spki_sha256,
            method,
            path,
            Some(&self.host.token),
            body,
        );
        if let Ok(r) = &reply {
            self.prefer(&r.address);
        }
        match reply {
            Err(http::Failure::Pin) => Err((false, self.needs_pairing())),
            Err(http::Failure::Io(e)) => Err((false, format!("host {}: {e}", self.host.name))),
            Err(http::Failure::Unanswered(e)) => {
                Err((true, format!("host {}: {e}", self.host.name)))
            }
            Ok(r) if r.status == 401 => Err((false, self.needs_pairing())),
            Ok(r) if r.ok() => Ok(r.body().clone()),
            Ok(r) => {
                let (code, message) = r.error();
                Err((false, format!("{code} ({}): {message}", r.status)))
            }
        }
    }

    /// Try `address` first from now on, in this call and in later ones,
    /// when it answered from behind an address that did not.
    fn prefer(&self, address: &str) {
        if !config::move_to_front(&mut self.addresses.borrow_mut(), address) {
            return;
        }
        if let Err(e) = config::prefer_address(
            &self.call.server.dir,
            &self.host.name,
            &self.host.token,
            address,
        ) {
            eprintln!("switchboard-mcp: {e}");
        }
    }

    fn needs_pairing(&self) -> String {
        if let Err(e) =
            config::mark_needs_pairing(&self.call.server.dir, &self.host.name, &self.host.token)
        {
            eprintln!("switchboard-mcp: {e}");
        }
        repair(&self.host.name)
    }

    fn get(&self, path: &str) -> Outcome {
        self.exchange("GET", path, None)
    }

    fn post(&self, path: &str, body: &Value) -> Outcome {
        self.exchange("POST", path, Some(body))
    }

    /// Refuse a host from before the owner channel and its routes.
    fn owner_channel(&self) -> Result<(), String> {
        self.capability(
            "owner_channel",
            "which has no owner channel, brief, runs or new projects on its port",
        )
    }

    /// The host's `/info`, read once per process.
    fn info(&self) -> Outcome {
        let cached = self
            .call
            .server
            .info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.host.name)
            .cloned();
        if let Some(info) = cached {
            return Ok(info);
        }
        let info = self.get("/api/v1/info")?;
        self.call
            .server
            .info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.host.name.clone(), info.clone());
        Ok(info)
    }

    /// Whether the host's `/info` lists `name`.
    fn has_capability(&self, name: &str) -> Result<bool, String> {
        Ok(self.info()?["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c == name)))
    }

    /// Refuse a host whose `/info` does not list `name`, saying `lacks`
    /// of it.
    fn capability(&self, name: &str, lacks: &str) -> Result<(), String> {
        if self.has_capability(name)? {
            return Ok(());
        }
        Err(format!(
            "host too old: {} runs Switchboard {}, {lacks}; update it",
            self.host.name,
            self.info()?["version"]
                .as_str()
                .unwrap_or("of an earlier version")
        ))
    }

    /// A session's id from its id or a unique prefix of at least
    /// `SESSION_PREFIX_MIN` characters. A full id costs no request; a
    /// shorter value is sent as it is, for the host to refuse. A prefix
    /// costs one read, plus `/info` the first time a process needs it;
    /// a host without the `session_prefix` capability is swept instead.
    /// A failed read fails the call and never falls back to the sweep,
    /// whose requests would go to a host that is already refusing.
    fn session_id(&self, value: &str) -> Result<String, String> {
        let value = segment(value)?;
        if uuid::Uuid::parse_str(value).is_ok() || value.len() < SESSION_PREFIX_MIN {
            return Ok(value.to_owned());
        }
        // No id holds anything else, and a query would be cut at an `&`.
        let found = if !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
        {
            Vec::new()
        } else if self.has_capability("session_prefix")? {
            let listed = self.get(&format!("/api/v1/sessions?prefix={value}&scope=all"))?;
            sessions_starting(&listed, value)
        } else {
            self.sweep_sessions(value)?
        };
        one_session(&self.host.name, value, &found)
    }

    /// The sessions whose id starts with `value`, as `(id, name)`, read
    /// one project at a time: the only way on a host without the
    /// `session_prefix` capability.
    fn sweep_sessions(&self, value: &str) -> Result<Vec<(String, String)>, String> {
        let listed = self.get("/api/v1/projects?scope=all")?;
        let mut found = Vec::new();
        for p in listed["projects"].as_array().into_iter().flatten() {
            let Some(pid) = p["id"].as_str() else {
                continue;
            };
            let sessions = self.get(&format!(
                "/api/v1/projects/{}/sessions?scope=all",
                segment(pid)?
            ))?;
            found.extend(sessions_starting(&sessions, value));
        }
        Ok(found)
    }

    /// Refuse a decision or a close unless the host knows this device as
    /// an agent. Against a host without the owner channel, or a device
    /// paired without Agent ticked, the host would take the call as the
    /// owner's own, with no `by` and so no supervisor `decides` table.
    fn agent_device(&self) -> Result<(), String> {
        self.owner_channel()?;
        if self.get("/api/v1/me")?["agent"].as_bool() == Some(true) {
            Ok(())
        } else {
            Err(format!(
                "this device is not paired as an agent on {}: its decisions and closes would be taken as the owner's. Open a control pairing window with Agent ticked and pair again",
                self.host.name
            ))
        }
    }

    /// A project's id from its id or its name.
    fn project_id(&self, project: &str) -> Result<String, String> {
        if uuid::Uuid::parse_str(project).is_ok() {
            return Ok(project.to_owned());
        }
        let listed = self.get("/api/v1/projects?scope=all")?;
        let projects = listed["projects"].as_array().cloned().unwrap_or_default();
        let found: Vec<&Value> = projects.iter().filter(|p| p["name"] == project).collect();
        match found.as_slice() {
            [one] => one["id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "a project without an id".to_owned()),
            [] => Err(format!(
                "no project named {project:?} on {}",
                self.host.name
            )),
            _ => Err(format!(
                "several projects are named {project:?}; give its id"
            )),
        }
    }

    fn feed(&self) -> Result<std::sync::Arc<events::Feed>, String> {
        let host = Host {
            addresses: self.addresses.borrow().clone(),
            ..self.host.clone()
        };
        match self.call.server.hub.feed(&host) {
            Ok(feed) => Ok(feed),
            Err(http::Failure::Pin) => Err(self.needs_pairing()),
            Err(http::Failure::Io(e)) if e == "unauthorized" => Err(self.needs_pairing()),
            Err(http::Failure::Io(e) | http::Failure::Unanswered(e)) => {
                Err(format!("host {}: {e}", self.host.name))
            }
        }
    }

    /// Wait on `feed` for a frame `matches`, at most `step`, reporting
    /// progress when the client asked for it. Whether one came.
    fn wake(
        &self,
        feed: &events::Feed,
        since: &mut u64,
        until: Instant,
        matches: &dyn Fn(&Value) -> bool,
    ) -> Result<Option<Value>, String> {
        let start = Instant::now();
        let mut last_progress = start;
        loop {
            let next = until.min(Instant::now() + PROGRESS_EVERY);
            match feed.wait_for(since, next, self.call.cancel, matches) {
                Waited::Matched(frame) => return Ok(Some(frame)),
                Waited::Cancelled => return Err("cancelled".into()),
                Waited::Closed(why) => {
                    return Err(format!(
                        "the event stream of {} closed: {why}",
                        self.host.name
                    ));
                }
                Waited::TimedOut if Instant::now() >= until => return Ok(None),
                Waited::TimedOut => {
                    if let Some(token) = &self.call.progress
                        && last_progress.elapsed() >= PROGRESS_EVERY
                    {
                        last_progress = Instant::now();
                        self.call.server.send(&json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": {
                                "progressToken": token,
                                "progress": start.elapsed().as_secs(),
                                "message": "waiting",
                            },
                        }));
                    }
                }
            }
        }
    }
}

/// The `(id, name)` of each session in a `sessions` reply whose id
/// starts with `value`.
fn sessions_starting(listed: &Value, value: &str) -> Vec<(String, String)> {
    listed["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let id = s["id"].as_str().filter(|id| id.starts_with(value))?;
            let name = s["name"].as_str().unwrap_or_default();
            Some((id.to_owned(), name.to_owned()))
        })
        .collect()
}

/// The one session `found` holds for prefix `value` on `host`, or why
/// there is not one: none, or several, each named.
fn one_session(host: &str, value: &str, found: &[(String, String)]) -> Result<String, String> {
    match found {
        [(id, _)] => Ok(id.clone()),
        [] => Err(format!(
            "no session on {host} has an id starting {value:?}; `sessions` lists them"
        )),
        several => Err(format!(
            "several sessions have an id starting {value:?}: {}; give more of it",
            several
                .iter()
                .map(|(id, name)| format!("{id} ({name})"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn seconds(args: &Value, default: u64) -> Duration {
    Duration::from_secs(
        number(args, "timeout")
            .unwrap_or(default)
            .clamp(1, WAIT_MAX_SECS),
    )
}

/// `wait`: one target, a change to it or the timeout.
fn wait(c: &Conn, args: &Value) -> Outcome {
    let until = Instant::now() + seconds(args, WAIT_DEFAULT_SECS);
    let ticket_only = arg(args, "for").is_some() || !args["since"].is_null();
    let feed = c.feed()?;
    let mut since = feed.mark();
    if let Some(session) = arg(args, "session") {
        if ticket_only {
            return Err("`for` and `since` go with `ticket`, not `session`".into());
        }
        let session = c.session_id(session)?;
        let frame = c.wake(&feed, &mut since, until, &|f| {
            events::is_change(f, &["session", "runs", "conversation"], &session)
        })?;
        return Ok(changed(frame));
    }
    if let Some(project) = arg(args, "project") {
        if ticket_only {
            return Err("`for` and `since` go with `ticket`, not `project`".into());
        }
        let project = c.project_id(project)?;
        let frame = c.wake(&feed, &mut since, until, &|f| {
            events::is_change(f, &["project", "sessions"], &project)
        })?;
        return Ok(changed(frame));
    }
    let ticket = segment(
        need(args, "ticket")
            .map_err(|_| "`wait` takes one of `session`, `ticket` or `project`".to_owned())?,
    )?;
    let what = shape::WaitFor::parse(arg(args, "for"))?;
    let cursor = number(args, "since");
    wait_ticket(c, &feed, &mut since, ticket, what, cursor, until)
}

/// A ticket's record and its events, as one read. The events are
/// `None` when the host serves no log, an error for a wait that needs it.
fn read_ticket(
    c: &Conn,
    ticket: &str,
    what: shape::WaitFor,
) -> Result<(Value, Option<Vec<Value>>), String> {
    let record = c.get(&format!("/api/v1/dispatch/tickets/{ticket}"))?;
    let log = c.get(&format!("/api/v1/dispatch/tickets/{ticket}/events"))?;
    if log["unavailable"].as_bool() == Some(true) {
        if what.needs_events() {
            return Err(
                "the host's Dispatch serves no event log, so this wait cannot be answered; wait `for: decision` or `done`, which the record answers"
                    .into(),
            );
        }
        return Ok((record, None));
    }
    let events = log["events"].as_array().cloned().unwrap_or_default();
    Ok((record, Some(events)))
}

/// A ticket wait: judge the first read, then each read after a
/// `tickets` frame, or after `POLL` when the record and the log are out
/// of step or a read failed. A failed first read is the error; a failed
/// later one is retried until the timeout and reported as `poll_error`.
fn wait_ticket(
    c: &Conn,
    feed: &events::Feed,
    mark: &mut u64,
    ticket: &str,
    what: shape::WaitFor,
    since: Option<u64>,
    until: Instant,
) -> Outcome {
    let (mut record, mut log) = read_ticket(c, ticket, what)?;
    let base = shape::base(&record, log.as_deref().unwrap_or_default());
    let mut error: Option<String> = None;
    let mut last = since.unwrap_or(base);
    loop {
        let mut settle = error.is_some();
        if error.is_none() {
            match shape::judge(what, since, base, &record, log.as_deref()) {
                shape::Judged::Return(v) => return Ok(v),
                shape::Judged::Wait { last: l, settle: s } => {
                    last = l;
                    settle = s;
                }
            }
        }
        if Instant::now() >= until {
            let mut out = json!({ "changed": false, "last": last });
            if let Some(e) = error {
                out["poll_error"] = json!(e);
            }
            return Ok(out);
        }
        let step = if settle {
            until.min(Instant::now() + POLL)
        } else {
            until
        };
        let woke = c.wake(feed, mark, step, &|f| {
            events::is_change(f, &["tickets"], "")
        });
        if let Err(e) = woke {
            if e == "cancelled" {
                return Err(e);
            }
            // A closed stream answers at once; keep the reads a step apart.
            let step = until.min(Instant::now() + POLL);
            if !c.call.cancel.load(Ordering::SeqCst) {
                std::thread::sleep(step.saturating_duration_since(Instant::now()));
            }
            if c.call.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".into());
            }
        }
        match read_ticket(c, ticket, what) {
            Ok((r, l)) => {
                record = r;
                log = l;
                error = None;
            }
            Err(e) => error = Some(e),
        }
    }
}

fn changed(frame: Option<Value>) -> Value {
    match frame {
        Some(f) => json!({
            "changed": true,
            "reason": format!(
                "{} {} {}",
                f["type"].as_str().unwrap_or(""),
                f["resource"]["kind"].as_str().unwrap_or(""),
                f["resource"]["id"].as_str().unwrap_or("")
            ).trim().to_owned(),
        }),
        None => json!({ "changed": false }),
    }
}

/// The runs of `session`, as the port lists them.
fn runs(c: &Conn, session: &str) -> Result<Vec<Value>, String> {
    Ok(c.get(&format!("/api/v1/sessions/{session}/runs"))?["runs"]
        .as_array()
        .cloned()
        .unwrap_or_default())
}

fn run_output(c: &Conn, args: &Value) -> Outcome {
    let session = &c.session_id(need(args, "session")?)?;
    let n = match number(args, "n") {
        Some(n) => n,
        None => runs(c, session)?
            .last()
            .and_then(|r| r["n"].as_u64())
            .ok_or_else(|| "the session has no run".to_owned())?,
    };
    let lines = number(args, "lines").unwrap_or(200);
    c.get(&format!(
        "/api/v1/sessions/{session}/runs/{n}/output?lines={lines}"
    ))
}

/// `run`: start a new run of the project's command entry, then wait
/// for it to end.
fn run_entry(c: &Conn, args: &Value) -> Outcome {
    c.owner_channel()?;
    let until = Instant::now() + seconds(args, RUN_DEFAULT_SECS);
    let project = c.project_id(need(args, "project")?)?;
    let entry = need(args, "entry")?;
    let sessions = c.get(&format!("/api/v1/projects/{project}/sessions?scope=all"))?;
    let listed = sessions["sessions"].as_array().cloned().unwrap_or_default();
    let found: Vec<&Value> = listed.iter().filter(|s| s["name"] == entry).collect();
    let session = match found.as_slice() {
        [one] => one["id"].as_str().unwrap_or_default().to_owned(),
        [] => {
            return Err(format!(
                "the project has no session named {entry:?}; `sessions` lists them"
            ));
        }
        _ => return Err(format!("several sessions are named {entry:?}")),
    };
    let session = segment(&session)?.to_owned();
    let feed = c.feed()?;
    let mut since = feed.mark();
    let started = c.post(
        &format!("/api/v1/sessions/{session}/run"),
        &json!({ "op": op() }),
    )?;
    let n = started["run"]
        .as_u64()
        .ok_or_else(|| format!("the host started no run: {started}"))?;
    loop {
        let run = runs(c, &session)?
            .into_iter()
            .find(|r| r["n"].as_u64() == Some(n));
        if let Some(run) = run.filter(|r| !r["ended_ms"].is_null()) {
            let output = c.get(&format!(
                "/api/v1/sessions/{session}/runs/{n}/output?lines=200"
            ))?;
            return Ok(json!({
                "session": session,
                "run": n,
                "exit": run["exit"],
                "output": output["text"],
                "truncated": output["truncated"],
            }));
        }
        if Instant::now() >= until {
            return Ok(json!({ "running": true, "session": session, "run": n }));
        }
        let step = until.min(Instant::now() + POLL);
        c.wake(&feed, &mut since, step, &|f| {
            events::is_change(f, &["runs", "session"], &session)
        })?;
    }
}

/// `ask_supervisor`: queue the message, and with `wait` read where it
/// stands until it is answered, dropped or withdrawn, or the timeout
/// passes. Once the host has answered the POST the id is never lost: a
/// failed read is tried again until the deadline, and the result is the
/// last receipt with `poll_error`. A POST that went out with no reply
/// is never sent again, since the host dedupes its op only until it
/// restarts: whether it was accepted is unknown.
fn ask_supervisor(c: &Conn, args: &Value) -> Outcome {
    c.owner_channel()?;
    let project = segment(need(args, "project")?)?;
    let text = need(args, "text")?;
    let until = Instant::now() + seconds(args, RUN_DEFAULT_SECS);
    let feed = if args["wait"].as_bool() == Some(true) {
        Some(c.feed()?)
    } else {
        None
    };
    let mut since = feed.as_ref().map_or(0, |f| f.mark());
    let path = format!("/api/v1/dispatch/projects/{project}/supervisor/ask");
    let asked = match c.try_exchange("POST", &path, Some(&json!({ "op": op(), "text": text }))) {
        Ok(asked) => asked,
        Err((true, e)) => {
            return Err(format!(
                "{e}: unknown whether it was accepted; check brief before sending again"
            ));
        }
        Err((false, e)) => return Err(e),
    };
    let Some(feed) = feed else {
        return Ok(asked);
    };
    let id = segment(asked["id"].as_str().unwrap_or_default())?.to_owned();
    poll_ask(c, &feed, &mut since, &format!("{path}/{id}"), asked, until)
}

/// Read an owner-channel message at `path` until it is final or `until`,
/// from the receipt `last`, waking on the host's changes, or on the
/// clock alone once the event stream has closed. A failed read is tried
/// again on the next step; the result is the last receipt read, with
/// `poll_error` when the last read failed. Only a cancel is an error,
/// so an accepted message's id always reaches the caller.
fn poll_ask(
    c: &Conn,
    feed: &events::Feed,
    since: &mut u64,
    path: &str,
    mut last: Value,
    until: Instant,
) -> Outcome {
    let mut error: Option<String> = None;
    loop {
        let state = last["state"].as_str().unwrap_or_default();
        if (error.is_none() && ASK_FINAL.contains(&state)) || Instant::now() >= until {
            if let Some(e) = error {
                last["poll_error"] = json!(e);
            }
            return Ok(last);
        }
        let step = until.min(Instant::now() + POLL);
        let woke = c.wake(feed, since, step, &|f| {
            matches!(
                f["resource"]["kind"].as_str(),
                Some("session" | "conversation" | "tickets")
            )
        });
        if woke.is_err() {
            // A closed stream answers at once; keep the reads a step apart.
            if !c.call.cancel.load(Ordering::SeqCst) {
                std::thread::sleep(step.saturating_duration_since(Instant::now()));
            }
            if c.call.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".into());
            }
        }
        error = match c.get(path) {
            Ok(status) => {
                last = status;
                None
            }
            Err(e) => Some(e),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::one_session;

    #[test]
    fn a_prefix_names_one_session_or_says_none_or_which() {
        let a = ("0123abcd-0000".to_owned(), "planner".to_owned());
        let b = ("0123abcd-1111".to_owned(), "reviewer".to_owned());
        assert_eq!(
            one_session("box", "0123abcd", std::slice::from_ref(&a)).unwrap(),
            a.0
        );
        let none = one_session("box", "0123abcd", &[]).unwrap_err();
        assert!(none.starts_with("no session on box"), "{none}");
        let both = one_session("box", "0123abcd", &[a, b]).unwrap_err();
        assert!(
            both.contains("0123abcd-0000 (planner)") && both.contains("0123abcd-1111 (reviewer)"),
            "{both}"
        );
    }
}
