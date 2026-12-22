//! What the remote port says of Dispatch's tickets: each ticket as a
//! device shows it at a glance, with its standing worded as the Mac's
//! own page words it, the decisions a device may answer, and in the
//! single-ticket view the body, attempts and lanes, each attempt with
//! the files it wrote or kept, named by a key that stands for the path.
//! Shaped here, in the core, so the port's fingerprint and its replies
//! are one value. A side pane that shows a paired Mac's tickets reads
//! the same shapes back, so every field has a default and one an older
//! host does not send reads as that.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{AppCore, RecordId};
use crate::ports::dispatch::{
    AttemptView, DecisionView, EventView, LaneView, ProjectView, TicketView,
};

/// A decision as a device answers it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketDecision {
    pub id: String,
    pub stage: String,
    pub name: String,
    pub question: String,
    pub options: Vec<String>,
    pub recommendation: Option<String>,
    pub multiple: bool,
    pub state: String,
    pub answer: Option<String>,
    pub note: Option<String>,
    pub made_ms: u64,
    pub answered_by: Option<String>,
    pub answered_ms: Option<u64>,
    pub needs_note: Vec<String>,
    /// Where a note with each option goes, or went with the answer.
    pub note_routes: Vec<TicketNoteRoute>,
    /// The head of the attempt the decision is about, when it has one;
    /// left out when none, so a reader of an older host sees the same.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// For a review's `fix` or `more` answered with a note, which points
    /// the note selects, or that all pass; left out when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_selection: Option<String>,
}

/// Where a note given with `answer` goes: the stages that read it, or
/// why it is refused. Neither is a note no agent reads (a `park`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketNoteRoute {
    pub answer: String,
    pub goes_to: Vec<String>,
    pub refusal: Option<String>,
}

/// Why Dispatch would refuse `note` with the chosen answers of `d`, as
/// the decision's routes say; `None` with no note, or a note it takes.
/// Checked before a device's answer is sent, as a missing note is.
#[must_use]
pub fn note_refusal(d: &DecisionView, chosen: &[&str], note: Option<&str>) -> Option<String> {
    if note.is_none_or(|n| n.trim().is_empty()) {
        return None;
    }
    d.note_routes
        .iter()
        .filter(|r| chosen.contains(&r.answer.as_str()))
        .find_map(|r| r.refusal.clone())
}

impl TicketDecision {
    /// Nothing more happens to it: answered, acted on or cancelled. A
    /// state this build does not know counts as still open.
    #[must_use]
    pub fn settled(&self) -> bool {
        matches!(self.state.as_str(), "answered" | "acted" | "cancelled")
    }
}

impl From<&DecisionView> for TicketDecision {
    fn from(d: &DecisionView) -> Self {
        Self {
            id: d.id.clone(),
            stage: d.stage.clone(),
            name: d.name.clone(),
            question: d.question.clone(),
            options: d.options.clone(),
            recommendation: d.recommendation.clone(),
            multiple: d.multiple,
            state: d.state.clone(),
            answer: d.answer.clone(),
            note: d.note.clone(),
            made_ms: d.made_ms,
            answered_by: d.answered_by.clone(),
            answered_ms: d.answered_ms,
            needs_note: d.needs_note.clone(),
            note_routes: d
                .note_routes
                .iter()
                .map(|r| TicketNoteRoute {
                    answer: r.answer.clone(),
                    goes_to: r.goes_to.clone(),
                    refusal: r.refusal.clone(),
                })
                .collect(),
            head: d.head.clone(),
            fix_selection: d.fix_selection.clone(),
        }
    }
}

/// A pull request an attempt is bound to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketPullRequest {
    pub number: u64,
    pub url: String,
    pub checks: String,
}

/// A file of an attempt: an artifact it wrote (its notes, a plan, a
/// review summary), a review round's findings or response, the log of
/// the stage's checks, or a file of its evidence directory. A device
/// reads one by its `key`, which stands for the path; the path stays
/// on the Mac.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketFile {
    pub key: String,
    pub stage: String,
    pub n: u32,
    /// The artifact's name, `checks`, `round N findings` or `round N
    /// response`, or an evidence file's path under its directory.
    pub name: String,
    /// `artifact`, `checks`, `findings`, `response`, `evidence`, or
    /// `secret` for an artifact Dispatch never reads.
    pub kind: String,
    /// Known for evidence, which the runner recorded when the writer
    /// finished.
    pub bytes: Option<u64>,
    pub modified_ms: Option<u64>,
    /// Text the port serves.
    pub inline: bool,
    /// An image the port serves.
    pub image: bool,
}

/// The stage's checks of an attempt, once they ran.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketChecks {
    pub head: String,
    /// None while they run.
    pub exit: Option<i32>,
}

/// One round of a code review attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketRound {
    pub n: u32,
    pub state: String,
    pub open_points: u32,
}

/// One attempt of a stage, with the session it ran in and its files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketAttempt {
    pub stage: String,
    pub n: u32,
    pub context: String,
    pub kind: String,
    pub state: String,
    pub reason: Option<String>,
    pub session: Option<String>,
    pub pr: Option<TicketPullRequest>,
    pub checks: Option<TicketChecks>,
    pub rounds: Vec<TicketRound>,
    pub files: Vec<TicketFile>,
    /// Whether the attempt ran with environment grants: its checks under
    /// `switchboard-env exec`, or an agent session that holds sets now.
    /// No mask reads pixels, so a device labels such an attempt's images
    /// rather than losing them.
    pub env: bool,
    /// When the evidence directory was removed, in ms.
    pub evidence_swept_ms: Option<u64>,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
    /// The commit the attempt's work is bound to: the one it was made
    /// at when its lane has moved since, else its own, else the one its
    /// checks ran at. Left out when none, and by an older host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

impl From<&AttemptView> for TicketAttempt {
    fn from(a: &AttemptView) -> Self {
        Self {
            stage: a.stage.clone(),
            n: a.n,
            context: a.context.clone(),
            kind: a.kind.clone(),
            state: a.state.clone(),
            reason: a.reason.clone(),
            session: a.session.clone(),
            pr: a.pr.as_ref().map(|pr| TicketPullRequest {
                number: pr.number,
                url: pr.url.clone(),
                checks: pr.checks.clone(),
            }),
            checks: a.checks.as_ref().map(|c| TicketChecks {
                head: c.head.clone(),
                exit: c.exit,
            }),
            rounds: a
                .rounds
                .iter()
                .map(|r| TicketRound {
                    n: r.n,
                    state: r.state.clone(),
                    open_points: r.open_points,
                })
                .collect(),
            files: attempt_files(a, &[]).into_iter().map(|(f, _)| f).collect(),
            env: false,
            evidence_swept_ms: a.evidence_swept_ms,
            started_ms: a.started_ms,
            ended_ms: a.ended_ms,
            head: a
                .made_at_head
                .clone()
                .or_else(|| a.head.clone())
                .or_else(|| a.checks.as_ref().map(|c| c.head.clone()))
                .filter(|h| !h.is_empty()),
        }
    }
}

/// Evidence a device reads as text: the tester's notes, what an agent's
/// probes print, and a spike's scripts and configuration.
const EVIDENCE_TEXT: [&str; 15] = [
    "md", "txt", "log", "json", "csv", "tsv", "py", "sh", "rs", "swift", "js", "ts", "toml",
    "yaml", "yml",
];
/// Evidence a device shows as a picture: the tester's screenshots.
const EVIDENCE_IMAGES: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

fn extension_in(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| list.contains(&e.to_ascii_lowercase().as_str()))
}

/// The media type of an evidence image, by its extension.
#[must_use]
pub fn image_media(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

/// The key a device names a file by: a hash of its path, so the path
/// itself stays on the Mac. Stable for the life of the process, which
/// is as long as a device holds a listing from it.
#[must_use]
pub fn file_key(path: &Path) -> String {
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// A plan review round's files found beside the reviewed copy: the
/// runner never records them on the attempt, so they are found on disk
/// whenever a ticket is read. Either file may be there without the
/// other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRound {
    /// The plan review attempt's stage and number.
    pub stage: String,
    pub attempt: u32,
    /// The round.
    pub n: u32,
    pub feedback: Option<PathBuf>,
    pub response: Option<PathBuf>,
}

/// The rounds of attempt `attempt` of `stage` whose files are among
/// `names`, the files in the directory of `subject`, the reviewed copy:
/// `<stem>.feedback-<n>.md` and `<stem>.response-<n>.md`, as the review
/// names them. Rounds come first to last, gaps in the numbering kept.
#[must_use]
pub fn plan_rounds(stage: &str, attempt: u32, subject: &Path, names: &[String]) -> Vec<PlanRound> {
    let stem = subject
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("plan");
    let mut found: std::collections::BTreeMap<u32, PlanRound> = std::collections::BTreeMap::new();
    for name in names {
        let Some(rest) = name
            .strip_prefix(stem)
            .and_then(|r| r.strip_prefix('.'))
            .and_then(|r| r.strip_suffix(".md"))
        else {
            continue;
        };
        let (feedback, number) = if let Some(n) = rest.strip_prefix("feedback-") {
            (true, n)
        } else if let Some(n) = rest.strip_prefix("response-") {
            (false, n)
        } else {
            continue;
        };
        let Ok(n) = number.parse::<u32>() else {
            continue;
        };
        // The review's own namer has the last word on the spelling.
        let (f, r) = super::workflow::round_paths(subject, n);
        let path = if feedback { f } else { r };
        if path.file_name().and_then(|x| x.to_str()) != Some(name.as_str()) {
            continue;
        }
        let round = found.entry(n).or_insert_with(|| PlanRound {
            stage: stage.to_owned(),
            attempt,
            n,
            feedback: None,
            response: None,
        });
        if feedback {
            round.feedback = Some(path);
        } else {
            round.response = Some(path);
        }
    }
    found.into_values().collect()
}

/// Every file of an attempt with its path, in the order the Mac's page
/// lists them: artifacts, the checks log, each round's files (a code
/// review's from the record, a plan review's from `plan`, found on
/// disk), then the evidence. The runner lists the checks log among the
/// artifacts too; it is listed once, as `checks`, under the artifact's
/// name when there is one (`r1/checks` for a review round).
fn attempt_files(a: &AttemptView, plan: &[PlanRound]) -> Vec<(TicketFile, PathBuf)> {
    let file = |name: String, kind: &str, path: &PathBuf, inline: bool| TicketFile {
        key: file_key(path),
        stage: a.stage.clone(),
        n: a.n,
        name,
        kind: kind.to_owned(),
        bytes: None,
        modified_ms: None,
        inline,
        image: false,
    };
    let mut files = Vec::new();
    let checks_log = a.checks.as_ref().map(|c| &c.log);
    let mut checks_name = None;
    for (name, path) in &a.artifacts {
        if Some(path) == checks_log {
            checks_name.get_or_insert_with(|| name.clone());
            continue;
        }
        let secret = a.is_secret(name);
        let kind = if secret { "secret" } else { "artifact" };
        files.push((file(name.clone(), kind, path, !secret), path.clone()));
    }
    if let Some(c) = &a.checks {
        let name = checks_name.unwrap_or_else(|| "checks".into());
        files.push((file(name, "checks", &c.log, true), c.log.clone()));
    }
    let review = a.rounds.iter().map(|r| (r.n, &r.feedback, &r.response));
    let planned = plan
        .iter()
        .filter(|r| r.stage == a.stage && r.attempt == a.n)
        .map(|r| (r.n, &r.feedback, &r.response));
    for (n, feedback, response) in review.chain(planned) {
        if let Some(p) = feedback {
            let name = format!("round {n} findings");
            files.push((file(name, "findings", p, true), p.clone()));
        }
        if let Some(p) = response {
            let name = format!("round {n} response");
            files.push((file(name, "response", p, true), p.clone()));
        }
    }
    for e in &a.evidence {
        let inline = extension_in(&e.path, &EVIDENCE_TEXT);
        let mut f = file(e.rel.clone(), "evidence", &e.path, inline);
        f.bytes = Some(e.bytes);
        f.modified_ms = Some(e.modified_ms);
        f.image = extension_in(&e.path, &EVIDENCE_IMAGES);
        files.push((f, e.path.clone()));
    }
    files
}

/// A lane by its branch; paths stay on the Mac.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketLane {
    pub name: String,
    pub branch: String,
    pub chosen: bool,
    pub head: Option<String>,
}

impl From<&LaneView> for TicketLane {
    fn from(l: &LaneView) -> Self {
        Self {
            name: l.name.clone(),
            branch: l.branch.clone(),
            chosen: l.chosen,
            head: l.head.clone(),
        }
    }
}

/// A ticket as the list shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketSummary {
    pub id: String,
    pub project: String,
    pub kind: String,
    pub number: Option<u64>,
    pub title: String,
    pub url: Option<String>,
    pub labels: Vec<String>,
    pub state: String,
    pub reason: Option<String>,
    /// The current stage's name; `None` once past the last.
    pub stage: Option<String>,
    pub stages: Vec<String>,
    /// The Mac page's one line on where the ticket stands.
    pub standing: String,
    /// It waits on the owner: a decision, or an agent at a prompt.
    pub waits: bool,
    /// Drawn as needing a look: it waits, or is not simply running.
    pub urgent: bool,
    pub current_session: Option<String>,
    pub root_project: Option<String>,
    pub waiting_for: Option<String>,
    pub closable: bool,
    pub decisions: Vec<TicketDecision>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// A ticket read alone: the summary with what the list leaves out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketDetail {
    #[serde(flatten)]
    pub summary: TicketSummary,
    pub body: String,
    pub attempts: Vec<TicketAttempt>,
    pub lanes: Vec<TicketLane>,
    pub holds: Vec<String>,
}

/// A project with a pipeline, and its supervisor's session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketProject {
    pub name: String,
    pub slots: u32,
    pub running: u32,
    pub pending: u32,
    pub waiting_on_me: u32,
    pub queue: Vec<String>,
    pub supervisor_session: Option<String>,
    /// The decisions, by name, the project's supervisor may answer:
    /// empty with no supervisor, and left out when the runner does not
    /// say, which a reader takes as unknown and never as empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decides: Option<Vec<String>>,
}

/// Every ticket in the last status, in an order that does not follow
/// the runner's (which lists by last write): by project, then oldest
/// first, so a list a device is about to tap in does not move.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketListing {
    /// A runner answered the last poll; without one the tickets are
    /// the last seen, if any.
    pub connected: bool,
    pub projects: Vec<TicketProject>,
    pub tickets: Vec<TicketSummary>,
    /// Closed tickets left out by [`TicketListing::fit`], the longest
    /// settled first; each is still read alone.
    #[serde(skip_serializing_if = "is_zero")]
    pub dropped: usize,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // the signature serde calls
fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl TicketListing {
    /// The project called `name`, by its exact name before any other
    /// case of it.
    pub(super) fn project(&self, name: &str) -> Option<&TicketProject> {
        self.projects.iter().find(|p| p.name == name).or_else(|| {
            self.projects
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(name))
        })
    }

    /// Leave out closed tickets, the one untouched longest first, until
    /// the list serializes within `budget` bytes, and count them in
    /// `dropped`. A host keeps every ticket it ever closed, so without
    /// this the list grows until no reply can carry it. Open tickets are
    /// never left out.
    pub fn fit(&mut self, budget: usize) {
        // One more byte a ticket for the comma after it.
        let mut total =
            bytes(&self.projects) + self.tickets.iter().map(|t| bytes(t) + 1).sum::<usize>();
        if total <= budget {
            return;
        }
        let mut closed: Vec<(u64, String, usize)> = self
            .tickets
            .iter()
            .filter(|t| t.state == "closed")
            .map(|t| (t.updated_ms, t.id.clone(), bytes(t) + 1))
            .collect();
        closed.sort();
        let mut out = std::collections::HashSet::new();
        for (_, id, size) in closed {
            if total <= budget {
                break;
            }
            total -= size;
            out.insert(id);
        }
        self.tickets.retain(|t| !out.contains(&t.id));
        self.dropped += out.len();
    }
}

/// The size a value serializes to, which is what a reply's cap counts.
pub(super) fn bytes<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(0, |v| v.len())
}

/// One line of the runner's event log about a ticket.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct TicketEvent {
    pub seq: u64,
    pub at_ms: u64,
    pub stage: String,
    /// The log's word: `stage`, `attempt-ended`, `answered`, ...
    pub kind: String,
    pub text: String,
    /// The attempt it is about, as `stage/n`.
    pub attempt: Option<String>,
    pub decision: Option<String>,
    pub head: Option<String>,
    pub url: Option<String>,
}

impl From<&EventView> for TicketEvent {
    fn from(e: &EventView) -> Self {
        Self {
            seq: e.seq,
            at_ms: e.at_ms,
            stage: e.stage.clone(),
            kind: e.kind.clone(),
            text: e.text.clone(),
            attempt: e.attempt.as_ref().map(|(s, n)| format!("{s}/{n}")),
            decision: e.decision.clone(),
            head: e.head.clone(),
            url: e.url.clone(),
        }
    }
}

/// A ticket's events as the Mac holds them, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct TicketEvents {
    pub events: Vec<TicketEvent>,
    /// The cursor the next read continues from.
    pub last: u64,
    /// The runner does not serve events (an older build).
    pub unavailable: bool,
    /// The oldest events left out by [`TicketEvents::fit`].
    #[serde(skip_serializing_if = "is_zero")]
    pub dropped: usize,
}

impl TicketEvents {
    /// Leave out the oldest events until the rest serialize within
    /// `budget` bytes, and count them in `dropped`, so the reply is never
    /// refused for its size whatever the log holds.
    pub fn fit(&mut self, budget: usize) {
        // One more byte an event for the comma after it.
        let sizes: Vec<usize> = self.events.iter().map(|e| bytes(e) + 1).collect();
        let mut total: usize = sizes.iter().sum();
        let mut cut = 0;
        while total > budget && cut < sizes.len() {
            total -= sizes[cut];
            cut += 1;
        }
        self.events.drain(..cut);
        self.dropped += cut;
    }
}

impl AppCore {
    /// The tickets as the port lists them.
    #[must_use]
    pub fn ticket_listing(&self) -> TicketListing {
        let status = &self.dispatch.status;
        let mut tickets: Vec<TicketSummary> = status
            .tickets
            .iter()
            .map(|t| {
                // The list is what to act on: a decision already settled
                // is history, which the ticket read alone carries. Kept
                // here, each closed ticket's would stay in every reply.
                let mut summary = self.ticket_summary(t);
                summary.decisions.retain(|d| !d.settled());
                summary
            })
            .collect();
        tickets.sort_by(|a, b| {
            (&a.project, a.created_ms, &a.id).cmp(&(&b.project, b.created_ms, &b.id))
        });
        let projects = status.projects.iter().map(ticket_project).collect();
        TicketListing {
            connected: self.dispatch.connected,
            projects,
            tickets,
            dropped: 0,
        }
    }

    /// One ticket as the list shows it.
    #[must_use]
    pub fn ticket_summary(&self, t: &TicketView) -> TicketSummary {
        TicketSummary {
            id: t.id.clone(),
            project: t.project.clone(),
            kind: t.kind.clone(),
            number: t.number,
            title: t.title.clone(),
            url: t.url.clone(),
            labels: t.labels.clone(),
            state: t.state.clone(),
            reason: t.reason.clone(),
            stage: t.stages.get(t.stage).cloned(),
            stages: t.stages.clone(),
            standing: self.ticket_standing(t),
            waits: self.ticket_waits(t),
            urgent: self.ticket_urgent(t),
            current_session: t.current_session.clone(),
            root_project: t.root_project.clone(),
            waiting_for: t.waiting_for.clone(),
            closable: t.closable,
            decisions: t.decisions.iter().map(TicketDecision::from).collect(),
            created_ms: t.created_ms,
            updated_ms: t.updated_ms,
        }
    }

    /// One ticket read alone, from the last status (a single-ticket
    /// read through the port adds only paths, which stay on the Mac),
    /// with the plan review rounds found on disk among its files.
    #[must_use]
    pub fn ticket_detail(&self, id: &str, rounds: &[PlanRound]) -> Option<TicketDetail> {
        let t = self.ticket(id)?;
        Some(TicketDetail {
            summary: self.ticket_summary(t),
            body: t.body.clone(),
            attempts: t
                .attempts
                .iter()
                .map(|a| TicketAttempt {
                    env: self.ran_with_env(a),
                    files: attempt_files(a, rounds)
                        .into_iter()
                        .map(|(f, _)| f)
                        .collect(),
                    ..TicketAttempt::from(a)
                })
                .collect(),
            lanes: t.lanes.iter().map(TicketLane::from).collect(),
            holds: t.holds.clone(),
        })
    }

    /// The file a device named by its key on ticket `id`, among them
    /// the plan review rounds found on disk, with the path the Mac reads
    /// it at.
    #[must_use]
    pub fn ticket_file(
        &self,
        id: &str,
        key: &str,
        rounds: &[PlanRound],
    ) -> Option<(TicketFile, PathBuf)> {
        self.ticket(id)?
            .attempts
            .iter()
            .flat_map(|a| attempt_files(a, rounds))
            .find(|(f, _)| f.key == key)
    }

    /// Where this Mac reads each file of ticket `id`, by its key, the
    /// plan review rounds left out.
    pub(super) fn ticket_file_paths(&self, id: &str) -> HashMap<String, PathBuf> {
        self.ticket(id)
            .iter()
            .flat_map(|t| &t.attempts)
            .flat_map(|a| attempt_files(a, &[]))
            .map(|(f, path)| (f.key, path))
            .collect()
    }

    /// Every plan review attempt of ticket `id` as `(stage, n, copy)`:
    /// a workflow attempt's one artifact is the reviewed copy, and its
    /// rounds' files sit beside it. A secret artifact is never looked
    /// beside.
    #[must_use]
    pub fn plan_review_subjects(&self, id: &str) -> Vec<(String, u32, PathBuf)> {
        let Some(t) = self.ticket(id) else {
            return Vec::new();
        };
        t.attempts
            .iter()
            .filter(|a| a.kind == "workflow")
            .filter_map(|a| {
                let (name, path) = a.artifacts.first()?;
                (!a.is_secret(name)).then(|| (a.stage.clone(), a.n, path.clone()))
            })
            .collect()
    }

    /// Whether attempt `n` of `stage` on ticket `id` ran with
    /// environment grants: its checks under `switchboard-env exec`, or
    /// an agent session that holds sets now. Its files may then hold a
    /// granted value in a form no text mask reaches (an image), which
    /// the attempt says to a device as `env`. An attempt recorded before
    /// the checks said so reads as without.
    #[must_use]
    pub fn attempt_ran_with_env(&self, id: &str, stage: &str, n: u32) -> bool {
        self.ticket(id).is_some_and(|t| {
            t.attempts
                .iter()
                .any(|a| a.stage == stage && a.n == n && self.ran_with_env(a))
        })
    }

    fn ran_with_env(&self, a: &AttemptView) -> bool {
        a.checks.as_ref().is_some_and(|c| c.env)
            || a.session
                .as_deref()
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .and_then(|s| self.session(RecordId(s)))
                .is_some_and(|r| !r.env_sets.is_empty())
    }

    /// A ticket's events as read so far; none before the first read.
    #[must_use]
    pub fn ticket_events(&self, id: &str) -> TicketEvents {
        let Some(e) = self.dispatch.events.get(id) else {
            return TicketEvents {
                events: Vec::new(),
                last: 0,
                unavailable: false,
                dropped: 0,
            };
        };
        TicketEvents {
            events: e.events.iter().map(TicketEvent::from).collect(),
            last: e.last,
            unavailable: e.unavailable,
            dropped: 0,
        }
    }
}

pub(super) fn ticket_project(p: &ProjectView) -> TicketProject {
    TicketProject {
        name: p.name.clone(),
        slots: p.slots,
        running: p.running,
        pending: p.pending,
        waiting_on_me: p.waiting_on_me,
        queue: p.queue.clone(),
        supervisor_session: p.supervisor.as_ref().and_then(|s| s.session.clone()),
        decides: match &p.supervisor {
            None => Some(Vec::new()),
            Some(s) => s.decides.clone(),
        },
    }
}
