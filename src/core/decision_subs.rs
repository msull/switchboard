//! Decision subscriptions: a standing agent told of each decision that
//! waits in a Dispatch project, on this Mac or a paired one, without
//! arming a wait per ticket. Which project and what was found are kept in
//! the agent's items file, so they outlive its sessions.
//!
//! Every fresh read of a subscribed project is reconciled with the
//! notices kept: a decision that waits and is wanted gets one, a decision
//! that no longer waits ends its own. The reconcile runs on the same copy
//! of the store as the ticket waits (`ticket_waits::judge`), so both are
//! in one save and a decision that fires a wait too is told in one line.
//! A notice's line is delivered as any owed line is (`owed`).
//!
//! Which decisions are the owner's is read from what the runner says the
//! project's supervisor may answer. A runner that does not say is never
//! read as one that says none.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use switchboard_control as wire;
use uuid::Uuid;

use super::action::{AppCore, Clock};
use super::items::{
    DecisionNotice, DecisionsFilter, Item, ItemStore, Subscription, TicketWhat, ToldDecision,
};
use super::model::{AgentKind, RecordId, SessionKind};
use super::paired_hosts::Refusal;
use super::ticket_waits::{EVENT_PREFIX, PIECE_MAX, clean, judge};
use super::tickets::{TicketAttempt, TicketDetail, TicketFile, TicketProject, ticket_project};
use crate::ports::dispatch::TicketView;

/// The longest path a line carries. It is never cut, since a cut path
/// opens nothing: a longer one is left out.
const PATH_MAX: usize = 1024;

/// A project as a fresh read of its runner shows it: what a
/// reconcile judges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectNow {
    /// The name as the runner lists it, else as it was asked for.
    pub name: String,
    /// The runner lists the project.
    pub listed: bool,
    /// The decisions its supervisor may answer; `None` is not known.
    pub decides: Option<Vec<String>>,
    /// The decisions that wait.
    pub pending: Vec<PendingDecision>,
}

/// A decision that waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDecision {
    pub ticket: String,
    pub id: String,
    pub name: String,
    pub question: String,
    pub made_ms: u64,
    pub output: Option<Output>,
}

/// The file to read before deciding: an artifact, by its name and
/// the stage that wrote it, and where it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub stage: String,
    pub name: String,
    pub place: Place,
}

/// Where an [`Output`] opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// On this Mac.
    Path(PathBuf),
    /// On a paired one, whose paths stay there: the file's key.
    Key(String),
}

/// The newest attempt's first artifact, among the stages up to `stage`,
/// that is not a secret. A gate's own attempt writes none, so what it
/// asks about is an earlier stage's.
#[must_use]
pub fn output_of<'a>(
    stages: &[String],
    stage: &str,
    attempts: &'a [TicketAttempt],
) -> Option<&'a TicketFile> {
    let place = |name: &str| stages.iter().position(|s| s == name);
    let last = place(stage).unwrap_or(stages.len());
    attempts
        .iter()
        .filter(|a| place(&a.stage).is_some_and(|at| at <= last))
        .filter_map(|a| Some((a, a.files.iter().find(|f| f.kind == "artifact")?)))
        // Of two started at one moment the later in the record.
        .max_by_key(|(a, _)| a.started_ms)
        .map(|(_, f)| f)
}

impl ProjectNow {
    /// What `tickets` say of the project asked for as `asked`, which the
    /// runner lists as `project`. `place` says where a ticket's file
    /// opens.
    pub(super) fn of(
        asked: &str,
        project: Option<&TicketProject>,
        tickets: &[TicketDetail],
        place: impl Fn(&str, &TicketFile) -> Option<Place>,
    ) -> Self {
        let mut pending = Vec::new();
        for t in tickets {
            let s = &t.summary;
            for d in s.decisions.iter().filter(|d| d.state == "pending") {
                let output = output_of(&s.stages, &d.stage, &t.attempts).and_then(|f| {
                    Some(Output {
                        stage: f.stage.clone(),
                        name: f.name.clone(),
                        place: place(&s.id, f)?,
                    })
                });
                pending.push(PendingDecision {
                    ticket: s.id.clone(),
                    id: d.id.clone(),
                    name: d.name.clone(),
                    question: d.question.clone(),
                    made_ms: d.made_ms,
                    output,
                });
            }
        }
        pending.sort_by_key(|d| d.made_ms);
        Self {
            name: project.map_or_else(|| asked.to_owned(), |p| p.name.clone()),
            listed: project.is_some(),
            decides: project.and_then(|p| p.decides.clone()),
            pending,
        }
    }

    /// Whether the supervisor may answer the decision called `name`,
    /// when that is known.
    fn supervisors(&self, name: &str) -> Option<bool> {
        self.decides
            .as_ref()
            .map(|d| d.iter().any(|listed| listed == name))
    }

    fn wanted(&self, filter: DecisionsFilter, d: &PendingDecision) -> bool {
        self.listed
            && match filter {
                DecisionsFilter::All => true,
                DecisionsFilter::Owner => self.supervisors(&d.name) == Some(false),
            }
    }
}

/// What a decision asks, as one short line.
fn asks(d: &PendingDecision) -> String {
    let question = d.question.lines().find(|l| !l.trim().is_empty());
    let asks = clean(question.unwrap_or_default(), PIECE_MAX);
    if asks.is_empty() {
        clean(&d.name, PIECE_MAX)
    } else {
        asks
    }
}

/// The path as the line carries it: byte for byte, or not at all.
fn whole(path: &Path) -> Option<&str> {
    path.to_str()
        .filter(|p| p.len() <= PATH_MAX && !p.chars().any(char::is_control))
}

/// The line told of `d`; `on` names the host it runs on when that is
/// another. It says by itself what the agent may and may not do, since a
/// running agent keeps its old base text until Restart.
#[must_use]
pub fn decision_line(project: &ProjectNow, d: &PendingDecision, on: Option<&str>) -> String {
    let piece = |text: &str| clean(text, PIECE_MAX);
    let on = on.map(|h| format!(" on {}", piece(h))).unwrap_or_default();
    let whose = match project.supervisors(&d.name) {
        Some(false) => "waits for the owner",
        Some(true) => "is pending, and the project's supervisor may answer it",
        None => "is pending; this runner does not say whether the supervisor may answer it",
    };
    let mut line = format!(
        "{EVENT_PREFIX}: decision {} ({}) of ticket {}{on}, project {}, {whose}: \"{}\". ",
        piece(&d.id),
        piece(&d.name),
        piece(&d.ticket),
        piece(&project.name),
        asks(d)
    );
    match &d.output {
        None => line.push_str("The ticket holds the question."),
        Some(o) => {
            let _ = write!(
                line,
                "Read: {} of stage {}",
                piece(&o.name),
                piece(&o.stage)
            );
            match &o.place {
                Place::Key(key) => {
                    let _ = write!(line, " (file key {})", piece(key));
                }
                Place::Path(path) => {
                    if let Some(path) = whole(path) {
                        let _ = write!(line, " (file \"{path}\")");
                    }
                }
            }
            line.push('.');
        }
    }
    line.push_str(
        " This approves nothing: tell the owner, and do not answer the decision yourself.",
    );
    line
}

/// The decision a fired wait of `item` named, as (host, ticket,
/// decision); `None` for a wait that fired on anything else.
pub(super) fn decision_fire(item: &Item) -> Option<(Option<&str>, &str, &str)> {
    let wait = item.waits_on.as_ref()?.ticket.as_ref()?;
    let mark = wait.fired.as_ref()?.mark.as_str();
    (wait.what == TicketWhat::Decision
        && !matches!(mark, "parked" | "closed" | "gone" | "unpaired"))
    .then_some((wait.host.as_deref(), wait.ticket.as_str(), mark))
}

impl DecisionNotice {
    pub(super) fn is(&self, host: Option<&str>, ticket: &str, decision: &str) -> bool {
        self.host.as_deref() == host && self.ticket == ticket && self.decision == decision
    }

    /// Its line has not reached the agent and still should.
    #[must_use]
    pub fn owed(&self) -> bool {
        self.sent.is_none() && !self.over
    }

    /// What names it in a receipt; no part of it holds a space.
    pub(super) fn key(&self) -> String {
        format!(
            "{}/{}/{}",
            self.host.as_deref().unwrap_or("local"),
            self.ticket,
            self.decision
        )
    }

    fn end(&mut self) -> bool {
        let changed = !self.over;
        self.over = true;
        self.line.clear();
        changed
    }
}

/// Whether a ticket wait's line told the agent of the decision: noted
/// when it was, or kept on a wait that told it, which covers one told
/// before notices were kept.
fn told_by_wait(store: &ItemStore, host: Option<&str>, ticket: &str, decision: &str) -> bool {
    store
        .told
        .iter()
        .any(|t| t.host.as_deref() == host && t.ticket == ticket && t.decision == decision)
        || wait_holds(store, host, ticket, decision)
}

/// Whether some item's wait holds the decision as told or sent.
fn wait_holds(store: &ItemStore, host: Option<&str>, ticket: &str, decision: &str) -> bool {
    store
        .items
        .iter()
        .filter_map(|i| i.waits_on.as_ref()?.ticket.as_ref())
        .filter(|w| w.host.as_deref() == host && w.ticket == ticket)
        .any(|w| {
            w.told.iter().any(|m| m == decision)
                || w.fired
                    .as_ref()
                    .is_some_and(|f| f.sent.is_some() && f.mark == decision)
        })
}

/// A wait's line told the agent of a decision at `at`: its notice, if
/// there is one, is told too, and one filed later will be.
pub(super) fn tell(store: &mut ItemStore, told: ToldDecision, at: SystemTime) {
    for n in &mut store.notices {
        if n.is(told.host.as_deref(), &told.ticket, &told.decision) {
            n.sent.get_or_insert(at);
        }
    }
    if !store.told.contains(&told) {
        store.told.push(told);
    }
}

/// [`tell`] undone, for a line that was never typed, unless another
/// wait's line told of the same decision.
pub(super) fn untell(store: &mut ItemStore, told: &ToldDecision) {
    let host = told.host.as_deref();
    if wait_holds(store, host, &told.ticket, &told.decision) {
        return;
    }
    store.told.retain(|t| t != told);
    for n in &mut store.notices {
        if n.is(host, &told.ticket, &told.decision) {
            n.sent = None;
        }
    }
}

/// The decisions of `ticket` on `host` a notice told the agent of. A
/// wait armed after that does not fire on them.
pub(super) fn noticed(store: &ItemStore, host: Option<&str>, ticket: &str) -> Vec<String> {
    store
        .notices
        .iter()
        .filter(|n| n.sent.is_some() && n.host.as_deref() == host && n.ticket == ticket)
        .map(|n| n.decision.clone())
        .collect()
}

/// Bring the notices of `sub` in line with `project`, a fresh read; `on`
/// names its host when that is another. Whether anything changed. What
/// was sent is never owed again.
pub(super) fn reconcile(
    store: &mut ItemStore,
    sub: &Subscription,
    project: &ProjectNow,
    on: Option<&str>,
    now: SystemTime,
) -> bool {
    let host = sub.host.as_deref();
    let live: HashMap<(&str, &str), &PendingDecision> = project
        .pending
        .iter()
        .map(|d| ((d.ticket.as_str(), d.id.as_str()), d))
        .collect();
    let mut changed = false;
    let mut notices = std::mem::take(&mut store.notices);
    for n in notices
        .iter_mut()
        .filter(|n| n.host == sub.host && n.project == sub.project)
    {
        let Some(d) = live.get(&(n.ticket.as_str(), n.decision.as_str())) else {
            changed |= n.end();
            continue;
        };
        if project.wanted(sub.decisions, d) {
            if n.over {
                n.over = false;
                n.line = decision_line(project, d, on);
                if told_by_wait(store, host, &n.ticket, &n.decision) {
                    n.sent.get_or_insert(now);
                }
                changed = true;
            }
        } else if project.supervisors(&d.name) == Some(true) {
            changed |= n.end();
        }
    }
    let known: HashSet<(String, String)> = notices
        .iter()
        .filter(|n| n.host == sub.host)
        .map(|n| (n.ticket.clone(), n.decision.clone()))
        .collect();
    for d in &project.pending {
        if known.contains(&(d.ticket.clone(), d.id.clone())) || !project.wanted(sub.decisions, d) {
            continue;
        }
        let sent = told_by_wait(store, host, &d.ticket, &d.id).then_some(now);
        notices.push(DecisionNotice {
            host: sub.host.clone(),
            project: sub.project.clone(),
            ticket: d.ticket.clone(),
            decision: d.id.clone(),
            asks: asks(d),
            at: UNIX_EPOCH + Duration::from_millis(d.made_ms),
            line: decision_line(project, d, on),
            sent,
            over: false,
        });
        changed = true;
    }
    store.notices = notices;
    changed
}

/// A project of a paired host as last read: whether its runner
/// answered, what it says, and the projects it lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HostProject {
    pub connected: bool,
    pub now: ProjectNow,
    pub known: Vec<String>,
}

/// Why no subscription was made for a runner that does not say what its
/// supervisors may answer, and what to do.
const UNKNOWN_DECIDES: &str = "does not say which decisions the project's supervisor may answer: update it, or subscribe with --decisions all";

fn unlisted(whose: &str, project: &str, known: &[String]) -> String {
    let project = clean(project, PIECE_MAX);
    if known.is_empty() {
        return format!("{whose} has no project {project}");
    }
    let known: Vec<String> = known.iter().map(|k| clean(k, PIECE_MAX)).collect();
    format!(
        "{whose} has no project {project}; its projects are {}",
        known.join(", ")
    )
}

impl AppCore {
    /// This Mac's `project` as the last status shows it.
    pub(super) fn local_project(&self, project: &str) -> ProjectNow {
        let status = &self.dispatch.status;
        let listed = status
            .projects
            .iter()
            .find(|p| p.name == project)
            .or_else(|| {
                status
                    .projects
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(project))
            })
            .map(ticket_project);
        let name = listed.as_ref().map_or(project, |p| p.name.as_str());
        let tickets: Vec<TicketDetail> = status
            .tickets
            .iter()
            .filter(|t| t.project == name && t.decisions.iter().any(|d| d.state == "pending"))
            .filter_map(|t| self.ticket_detail(&t.id, &[]))
            .collect();
        ProjectNow::of(project, listed.as_ref(), &tickets, |ticket, file| {
            self.ticket_file(ticket, &file.key, &[])
                .map(|(_, path)| Place::Path(path))
        })
    }

    /// The subscriptions of agents still on a board.
    pub(super) fn subscribed(&self) -> impl Iterator<Item = &Subscription> {
        self.items
            .iter()
            .filter(|(agent, _)| self.standing_record_named(agent).is_some())
            .flat_map(|(_, s)| &s.subscriptions)
    }

    /// A `subscribe` or `unsubscribe` call: the store to save and the
    /// reply, or why not and the read to start. `None` for any other
    /// call.
    pub(super) fn subscription_call(
        &self,
        id: RecordId,
        store: &ItemStore,
        call: &wire::ItemCall,
        now: Clock,
    ) -> Option<Result<(ItemStore, String), Refusal>> {
        match call {
            wire::ItemCall::Subscribe {
                project,
                host,
                decisions,
            } => Some(
                self.subscribe(
                    id,
                    store,
                    project,
                    host.as_deref(),
                    decisions.as_deref(),
                    now,
                )
                .map_err(|(why, read)| {
                    // A read under way ends in the words the helper
                    // looks for.
                    if why.contains(wire::ARM_STILL_READING) {
                        (why, read)
                    } else {
                        (format!("{why}; nothing was subscribed"), read)
                    }
                }),
            ),
            wire::ItemCall::Unsubscribe { project, host } => Some(
                self.unsubscribe(store, project, host.as_deref())
                    .map_err(|why| (why, None)),
            ),
            _ => None,
        }
    }

    /// Subscribe, and file a notice for every decision already waiting in
    /// the same save. Subscribing again changes which decisions are
    /// wanted and keeps what was told.
    fn subscribe(
        &self,
        id: RecordId,
        store: &ItemStore,
        project: &str,
        host: Option<&str>,
        decisions: Option<&str>,
        now: Clock,
    ) -> Result<(ItemStore, String), Refusal> {
        let project = project.trim();
        if project.is_empty() {
            return Err(("no project".into(), None));
        }
        let filter = match decisions {
            None => DecisionsFilter::Owner,
            Some(word) => DecisionsFilter::parse(word)
                .ok_or_else(|| ("--decisions takes owner or all".to_owned(), None))?,
        };
        let paired = match host.map(str::trim).filter(|h| !h.is_empty()) {
            Some(name) => self.resolve_wait_host(name).map_err(|e| (e, None))?,
            None => None,
        };
        // An answer that refuses is read again for the next call.
        let read = paired
            .as_ref()
            .and_then(|h| self.project_read_due(h.server_id, project));
        let (view, tickets, whose) = if let Some(h) = &paired {
            let held = self.remote_project(h, project, now)?;
            if !held.now.listed {
                return Err((unlisted(&h.name, project, &held.known), read));
            }
            let views = self.read_views(h.server_id, &held.now);
            (held.now.clone(), views, format!("{}'s Dispatch", h.name))
        } else {
            let runner = "Dispatch's runner";
            if !self.dispatch.connected {
                return Err((format!("{runner} is not answering"), None));
            }
            let view = self.local_project(project);
            if !view.listed {
                return Err((unlisted(runner, project, &self.pane_projects()), None));
            }
            (view, self.local_views(), runner.to_owned())
        };
        if filter == DecisionsFilter::Owner && view.decides.is_none() {
            return Err((format!("{whose} {UNKNOWN_DECIDES}"), read));
        }
        let sub = Subscription {
            project: view.name.clone(),
            host: paired.as_ref().map(|h| h.server_id.to_string()),
            decisions: filter,
        };
        let mut next = store.clone();
        match next
            .subscriptions
            .iter_mut()
            .find(|s| s.host == sub.host && s.project == sub.project)
        {
            Some(held) => *held = sub.clone(),
            None => next.subscriptions.push(sub.clone()),
        }
        let on = paired.as_ref().map(|h| h.name.as_str());
        let name = clean(&sub.project, PIECE_MAX);
        // The waits are judged on the same read, or a decision a wait is
        // about to fire on would be told without its next step.
        judge(
            &mut next,
            sub.host.as_deref(),
            on,
            &tickets,
            std::slice::from_ref(&view),
            now,
        );
        let codex = self
            .session(id)
            .is_some_and(|s| s.kind == SessionKind::Agent(AgentKind::Codex));
        let on = on.map(|h| format!(" on {h}")).unwrap_or_default();
        let how = if codex {
            "no decision line is typed into a Codex session, so find them with list --waits"
        } else {
            "Switchboard hands this session one line for each decision"
        };
        let text = format!(
            "subscribed to {name}{on} ({}); {how}; {} pending now",
            sub.decisions.word(),
            pending_of(&next, &sub).count()
        );
        Ok((next, text))
    }

    /// End a subscription and what it still owes. The host is matched
    /// with what is stored first, so this works once its pairing is gone.
    fn unsubscribe(
        &self,
        store: &ItemStore,
        project: &str,
        host: Option<&str>,
    ) -> Result<(ItemStore, String), String> {
        let project = project.trim();
        let of_project = |s: &&Subscription| s.project.eq_ignore_ascii_case(project);
        let host = host.map(str::trim).filter(|h| !h.is_empty());
        let stored: Vec<Option<String>> = match host {
            None => vec![None],
            Some(name) => {
                let mut held: Vec<Option<String>> = store
                    .subscriptions
                    .iter()
                    .filter(of_project)
                    .filter(|s| {
                        s.host.as_deref().is_some_and(|h| {
                            h.eq_ignore_ascii_case(name)
                                || self.wait_host_name(h).eq_ignore_ascii_case(name)
                        })
                    })
                    .map(|s| s.host.clone())
                    .collect();
                if held.is_empty() {
                    held.push(
                        self.resolve_wait_host(name)?
                            .map(|h| h.server_id.to_string()),
                    );
                }
                held
            }
        };
        let [stored] = stored.as_slice() else {
            let ids: Vec<&str> = stored.iter().flatten().map(String::as_str).collect();
            return Err(format!(
                "more than one host has that name; give --host one of {}",
                ids.join(", ")
            ));
        };
        let Some(at) = store
            .subscriptions
            .iter()
            .position(|s| s.host == *stored && s.project.eq_ignore_ascii_case(project))
        else {
            let on = host.map(|h| format!(" on {h}")).unwrap_or_default();
            return Err(format!("not subscribed to {project}{on}"));
        };
        let mut next = store.clone();
        let sub = next.subscriptions.remove(at);
        for n in &mut next.notices {
            if n.host == sub.host && n.project == sub.project && n.sent.is_none() {
                n.end();
            }
        }
        let on = sub
            .host
            .as_deref()
            .map(|h| format!(" on {}", self.wait_host_name(h)))
            .unwrap_or_default();
        Ok((
            next,
            format!("unsubscribed from {}{on}", clean(&sub.project, PIECE_MAX)),
        ))
    }

    /// The tickets a paired host's project read brought, as the waits
    /// judge them.
    fn read_views(
        &self,
        server_id: Uuid,
        project: &ProjectNow,
    ) -> HashMap<String, Option<TicketView>> {
        project
            .pending
            .iter()
            .filter_map(|d| {
                let (_, read) = self.paired.results.get(&(server_id, d.ticket.clone()))?;
                let view = read.view.as_ref().filter(|_| read.connected)?;
                Some((d.ticket.clone(), Some((**view).clone())))
            })
            .collect()
    }

    /// What `list` ends with: each subscription, its waiting decisions
    /// and whether the agent was told, and why nothing new arrives when
    /// nothing can. `None` without one.
    #[must_use]
    pub fn subscriptions_text(&self, id: RecordId) -> Option<String> {
        let store = self.items.get(&self.standing_agent_name(id)?)?;
        if store.subscriptions.is_empty() {
            return None;
        }
        let (codex, down) = self.waits_context(id);
        let mut text = "subscriptions:".to_owned();
        for sub in &store.subscriptions {
            let host = sub.host.as_deref().map(|h| self.wait_host_name(h));
            let on = host
                .as_deref()
                .map(|h| format!(" on {}", clean(h, PIECE_MAX)))
                .unwrap_or_default();
            let mut pending: Vec<&DecisionNotice> = pending_of(store, sub).collect();
            pending.sort_by_key(|n| n.at);
            let _ = write!(
                text,
                "\n{}{on} ({}): {} pending",
                clean(&sub.project, PIECE_MAX),
                sub.decisions.word(),
                pending.len()
            );
            let why = self.subscription_trouble(sub).or_else(|| {
                down.iter()
                    .find(|(h, _)| *h == host)
                    .map(|(_, why)| why.clone())
            });
            if let Some(why) = why {
                let _ = write!(text, " ({why})");
            }
            for n in pending {
                let how = match (codex, n.sent) {
                    (true, _) => "not typed into a Codex session",
                    (false, None) => "not told yet",
                    (false, Some(_)) => "told",
                };
                let _ = write!(
                    text,
                    "\n  {} on ticket {}: {} ({how})",
                    clean(&n.decision, PIECE_MAX),
                    clean(&n.ticket, PIECE_MAX),
                    n.asks
                );
            }
        }
        Some(text)
    }

    /// Why `sub` finds nothing new, but for a host or runner that is
    /// only silent.
    fn subscription_trouble(&self, sub: &Subscription) -> Option<String> {
        let (view, whose) = match &sub.host {
            None => {
                if !self.dispatch.connected {
                    return None;
                }
                (
                    self.local_project(&sub.project),
                    "Dispatch's runner".to_owned(),
                )
            }
            Some(stored) => {
                let Some(hosts) = self.paired_hosts() else {
                    return Some("the paired hosts could not be read".into());
                };
                let Some(host) = hosts.iter().find(|h| h.server_id.to_string() == *stored) else {
                    return Some(
                        "the pairing was removed; nothing new arrives until it is paired again"
                            .into(),
                    );
                };
                if let Some(why) = host.broken {
                    return Some(format!(
                        "the pairing is broken ({}); nothing new arrives until it is paired again",
                        why.why()
                    ));
                }
                if self.host_serves_tickets(host.server_id) == Some(false) {
                    return Some(format!(
                        "{} runs a Switchboard too old to serve tickets; update it",
                        host.name
                    ));
                }
                let read = self
                    .paired
                    .projects
                    .get(&(host.server_id, sub.project.to_ascii_lowercase()))
                    .filter(|(_, read)| read.connected)?;
                (read.1.now.clone(), format!("{}'s Dispatch", host.name))
            }
        };
        if !view.listed {
            return Some(format!("{whose} does not list this project"));
        }
        (sub.decisions == DecisionsFilter::Owner && view.decides.is_none())
            .then(|| format!("{whose} {UNKNOWN_DECIDES}"))
    }
}

/// The decisions of `sub` that wait.
fn pending_of<'a>(
    store: &'a ItemStore,
    sub: &'a Subscription,
) -> impl Iterator<Item = &'a DecisionNotice> {
    store
        .notices
        .iter()
        .filter(|n| !n.over && n.host == sub.host && n.project == sub.project)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ticket_waits::is_event_line;

    fn attempt(stage: &str, started_ms: u64, files: &[(&str, &str)]) -> TicketAttempt {
        TicketAttempt {
            stage: stage.into(),
            started_ms,
            files: files
                .iter()
                .map(|(name, kind)| TicketFile {
                    key: format!("{stage}-{started_ms}-{name}"),
                    stage: stage.into(),
                    name: (*name).into(),
                    kind: (*kind).into(),
                    ..TicketFile::default()
                })
                .collect(),
            ..TicketAttempt::default()
        }
    }

    #[test]
    fn the_output_is_the_newest_artifact_up_to_the_decisions_stage() {
        let stages: Vec<String> = ["plan", "review", "gate", "build"]
            .map(String::from)
            .to_vec();
        let attempts = [
            attempt("plan", 1, &[("plan", "artifact")]),
            attempt("review", 3, &[("key", "secret"), ("log", "checks")]),
            attempt("plan", 2, &[("checks", "checks"), ("plan", "artifact")]),
            attempt("gate", 4, &[]),
            attempt("build", 5, &[("notes", "artifact")]),
        ];
        let key = |stage: &str, attempts: &[TicketAttempt]| {
            output_of(&stages, stage, attempts).map(|f| f.key.clone())
        };
        // The gate wrote nothing and the review only a secret.
        assert_eq!(key("gate", &attempts).as_deref(), Some("plan-2-plan"));
        assert_eq!(key("build", &attempts).as_deref(), Some("build-5-notes"));
        assert_eq!(key("gate", &attempts[1..2]), None);
        assert_eq!(key("gate", &[]), None);
    }

    fn decision(output: Option<Output>) -> PendingDecision {
        PendingDecision {
            ticket: "8a0dd2c1".into(),
            id: "d3".into(),
            name: "approve-plan".into(),
            question: "\nApprove the\tplan?\nMore of it".into(),
            made_ms: 5,
            output,
        }
    }

    fn orchard(decides: Option<&[&str]>) -> ProjectNow {
        ProjectNow {
            name: "Orchard".into(),
            listed: true,
            decides: decides.map(|d| d.iter().map(|n| (*n).to_owned()).collect()),
            pending: Vec::new(),
        }
    }

    #[test]
    fn a_project_says_what_its_supervisor_may_answer_or_that_it_does_not_know() {
        use crate::ports::dispatch::{ProjectView, SupervisorView};
        let project = |supervisor: Option<Option<Vec<String>>>| {
            ticket_project(&ProjectView {
                supervisor: supervisor.map(|decides| SupervisorView {
                    decides,
                    ..SupervisorView::default()
                }),
                ..ProjectView::default()
            })
        };
        let none = project(None);
        assert_eq!(none.decides, Some(vec![]), "no supervisor");
        let some = project(Some(Some(vec!["rerun".into()])));
        assert_eq!(some.decides, Some(vec!["rerun".to_owned()]));
        let unknown = project(Some(None));
        assert_eq!(unknown.decides, None, "an older runner");
        for (p, sent) in [(&none, true), (&some, true), (&unknown, false)] {
            let wire = serde_json::to_value(p).unwrap();
            assert_eq!(wire.get("decides").is_some(), sent, "{wire}");
            assert_eq!(&serde_json::from_value::<TicketProject>(wire).unwrap(), p);
        }
    }

    fn plan(place: Place) -> Output {
        Output {
            stage: "plan".into(),
            name: "plan".into(),
            place,
        }
    }

    #[test]
    fn the_line_says_whose_it_is_what_to_read_and_that_it_approves_nothing() {
        let d = decision(Some(plan(Place::Key("1a2b3c4d5e6f7a8b".into()))));
        let line = decision_line(&orchard(Some(&[])), &d, Some("studio"));
        assert_eq!(
            line,
            "Switchboard ticket event, not the owner: decision d3 (approve-plan) of ticket 8a0dd2c1 on studio, project Orchard, waits for the owner: \"Approve the plan?\". Read: plan of stage plan (file key 1a2b3c4d5e6f7a8b). This approves nothing: tell the owner, and do not answer the decision yourself."
        );
        assert!(is_event_line(&line));
        let line = decision_line(&orchard(Some(&["approve-plan"])), &decision(None), None);
        assert!(
            line.contains(
                "project Orchard, is pending, and the project's supervisor may answer it: "
            ),
            "{line}"
        );
        assert!(line.contains(" The ticket holds the question. "), "{line}");
        let line = decision_line(&orchard(None), &decision(None), None);
        assert!(
            line.contains("this runner does not say whether the supervisor may answer it"),
            "{line}"
        );
        assert!(!line.contains("waits for the owner"), "{line}");
    }

    #[test]
    fn a_path_arrives_whole_or_not_at_all() {
        let line = |path: &str| {
            let d = decision(Some(plan(Place::Path(path.into()))));
            decision_line(&orchard(Some(&[])), &d, None)
        };
        let long = format!("/data/Application  Support/{}/plan.md", "a".repeat(100));
        assert!(
            line(&long).contains(&format!("Read: plan of stage plan (file \"{long}\"). ")),
            "{}",
            line(&long)
        );
        for bad in [format!("/{}", "a".repeat(1024)), "/a\nb/plan.md".into()] {
            assert!(
                line(&bad).contains("Read: plan of stage plan. This approves"),
                "{}",
                line(&bad)
            );
        }
    }
}
