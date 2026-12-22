//! Dispatch's own port: `<data dir>/dispatch.sock`, served while
//! `dispatch run` is up. A client (Switchboard's Dispatch page, a
//! remote shell) reads tickets as views and does what the command line
//! does: answer a decision, reorder a queue, take an issue. Nothing here
//! bypasses the scheduler: every command goes through the same `Runner`
//! methods the CLI calls, under the same writer lock, so the runner's
//! loop and a request never interleave inside a record.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use dispatch_control::{
    AttemptView, Body, DecisionView, EventView, EventsView, FILE_TEXT_MAX, LaneFile, LaneView,
    NoteRouteView, PathsView, PlanRevision, PlanRoundView, ProjectView, Reply, Request,
    SOCKET_FILE, Status, TicketView, too_large_reason,
};

use crate::epoch_ms;
use crate::events;
use crate::github::Issues;
use crate::pipeline::{DeployWait, NoteRoute, Pipeline, Source};
use crate::scheduler::{Runner, lane_files, shown_lane_files};
use crate::store::DataDir;
use crate::ticket::{
    Attempt, AttemptKind, AttemptState, Decision, DecisionState, DiskFiles, PullRequestSource,
    SourceSnapshot, Ticket, TicketState,
};
use crate::usage;

/// A Unix socket path may be at most 104 bytes on macOS (108 on Linux);
/// binding a longer one fails obscurely, so it is refused with a reason.
const MAX_SOCKET_PATH: usize = 100;

/// What a request needs: the runner (its data directory, its way to
/// Switchboard and git) and the issue source, shared with every
/// connection under one lock.
pub struct Handler {
    pub runner: Runner,
    pub issues: Box<dyn Issues>,
}

impl Handler {
    /// Answer one request. Never panics on a bad one; the reply says.
    pub fn handle(&mut self, request: &Request, now_ms: u64) -> Reply {
        match self.answer(&request.body, now_ms) {
            Ok(reply) => reply,
            Err(e) => Reply::failed(format!("{e:#}")),
        }
    }

    /// A ticket's usage, its cache brought up to date first. Switchboard
    /// is never asked: the refs are what the runner recorded.
    fn usage(&self, ticket: &str, now_ms: u64) -> Result<dispatch_control::UsageView> {
        let t = self.runner.load_ticket(ticket)?;
        let p = self.runner.pipeline_of(&t).ok();
        let cache = usage::bring_up_to_date(&self.runner.data, &t, now_ms)?;
        Ok(usage::view(
            &t.id,
            usage::of(&t, p.as_ref(), &cache, now_ms),
        ))
    }

    #[allow(clippy::too_many_lines)] // one arm per request kind
    fn answer(&mut self, body: &Body, now_ms: u64) -> Result<Reply> {
        Ok(match body {
            Body::Status => Reply::Status(status(&self.runner)?),
            Body::Ticket { id } => {
                let t = self.runner.load_ticket(id)?;
                let p = self.runner.pipeline_of(&t).ok();
                let mut view = TicketView {
                    paths: ticket_paths(&t, p.as_ref()),
                    ..self.view(&t)
                };
                if let Some(p) = p {
                    for l in &mut view.lanes {
                        if let Some(lane) = p.lanes.iter().find(|x| x.name == l.name) {
                            l.clone = Some(self.runner.lane_clone(&p, lane));
                        }
                    }
                }
                Reply::Ticket(view)
            }
            Body::Usage { ticket } => Reply::Usage(self.usage(ticket, now_ms)?),
            Body::Events { ticket, since } => Reply::Events(ticket_events(
                &events::log_path(&self.runner.data),
                ticket,
                *since,
            )?),
            Body::Artifact { ticket, path } => self.artifact(ticket, path)?,
            Body::Decide {
                ticket,
                decision,
                answer,
                note,
                by,
            } => {
                let d = self.as_by(by.as_deref(), |r| {
                    r.decide(ticket, decision, answer, note.as_deref(), now_ms)
                })?;
                let t = self.runner.load_ticket(ticket)?;
                let p = self.runner.pipeline_of(&t).ok();
                Reply::Decided(decision_view(&t, p.as_ref(), &d))
            }
            Body::Queue { project, order } => {
                let ps = if order.is_empty() {
                    self.runner.load_project(project)?
                } else {
                    let order: Vec<&str> = order.iter().map(String::as_str).collect();
                    self.runner.reorder_queue(project, &order)?
                };
                Reply::Queue { order: ps.queue }
            }
            Body::Worktrees { path, migrate } => {
                Reply::Worktrees(self.runner.set_worktrees(path.clone(), *migrate, now_ms)?)
            }
            Body::Resume { ticket } => {
                let t = self.runner.resume(ticket, now_ms)?.ticket;
                Reply::Ticket(self.view(&t))
            }
            Body::Close { ticket, reason, by } => {
                let t = self.as_by(by.as_deref(), |r| {
                    r.request_close(ticket, reason.as_deref(), false, now_ms)
                })?;
                Reply::Ticket(self.view(&t))
            }
            Body::Park { ticket, reason, by } => {
                let t = self.as_by(by.as_deref(), |r| {
                    r.request_park(ticket, reason.as_deref(), now_ms)
                })?;
                Reply::Ticket(self.view(&t))
            }
            Body::Brief { project } => Reply::Brief(crate::brief::build(
                &self.runner,
                project,
                "dispatch decide",
                now_ms,
            )?),
            Body::SupervisorAsk {
                project,
                text,
                by,
                device,
            } => {
                agent_by(by)?;
                let ask =
                    self.runner
                        .supervisor_ask(project, text, by, device.as_deref(), now_ms)?;
                Reply::Ask(crate::brief::ask_view(project, &ask))
            }
            Body::SupervisorAskStatus {
                project,
                id,
                device,
            } => {
                let ask = self.runner.ask_status(project, id, device.as_deref())?;
                Reply::Ask(crate::brief::ask_view(project, &ask))
            }
            Body::SupervisorAskWithdraw {
                project,
                id,
                device,
            } => {
                let ask = self.runner.withdraw_ask(project, id, device, now_ms)?;
                Reply::Ask(crate::brief::ask_view(project, &ask))
            }
            Body::Report { ticket } => {
                let t = self.runner.load_ticket(ticket)?;
                let r = crate::brief::report_of(&self.runner, &t, now_ms);
                Reply::Report(serde_json::to_value(&r)?)
            }
            Body::Take {
                project,
                issue,
                base,
            } => {
                let t = take_issue(
                    &mut self.runner,
                    &*self.issues,
                    project,
                    issue,
                    base,
                    now_ms,
                )?;
                Reply::Taken(self.view(&t))
            }
            Body::SupervisorFresh { project } => {
                self.runner.request_supervisor_fresh(project)?;
                Reply::Status(status(&self.runner)?)
            }
        })
    }

    /// The text of a file under a ticket's directory, bounded.
    fn artifact(&self, ticket: &str, path: &Path) -> Result<Reply> {
        let dir = self.runner.data.ticket_dir(ticket);
        let (dir, file) = (
            dir.canonicalize().unwrap_or(dir),
            path.canonicalize().unwrap_or_else(|_| path.to_path_buf()),
        );
        if !file.starts_with(&dir) {
            bail!("{} is not a file of ticket {ticket}", path.display());
        }
        let t = self.runner.load_ticket(ticket)?;
        if let Some(name) = t.secret_at(&file) {
            bail!("{name} is secret; Dispatch never reads it");
        }
        // An agent fills its directories with whatever it likes,
        // so every file is read only up to the bound, and no more
        // than one byte past it is ever held. `Read::take(&f, ..)`
        // borrows the file, so `f` is still ours to ask its length.
        let f = fs::File::open(&file).with_context(|| format!("read {}", file.display()))?;
        let mut buf = Vec::new();
        Read::take(&f, FILE_TEXT_MAX + 1)
            .read_to_end(&mut buf)
            .with_context(|| format!("read {}", file.display()))?;
        let read = buf.len() as u64;
        if read > FILE_TEXT_MAX {
            // Report the real size; the file may have grown since the read.
            let len = f.metadata().map_or(read, |m| m.len().max(read));
            bail!("{}", too_large_reason(path, len));
        }
        // The length is checked first, so a character cut at the
        // bound never reaches this conversion.
        let text = String::from_utf8(buf).with_context(|| format!("read {}", file.display()))?;
        Ok(Reply::Artifact { text })
    }

    /// Run `f` with the runner stamping `by` as who acted, when one is
    /// given; the runner's own actor is back afterwards whatever `f`
    /// returned. Only an agent's name is taken: anything else would let
    /// a caller pass for the supervisor.
    fn as_by<T>(
        &mut self,
        by: Option<&str>,
        f: impl FnOnce(&mut Runner) -> Result<T>,
    ) -> Result<T> {
        let Some(by) = by else {
            return f(&mut self.runner);
        };
        agent_by(by)?;
        let before = self.runner.actor.replace(by.to_owned());
        let out = f(&mut self.runner);
        self.runner.actor = before;
        out
    }

    fn view(&self, t: &Ticket) -> TicketView {
        let p = self.runner.pipeline_of(t).ok();
        TicketView {
            slot_wait: slot_words(&self.runner, t, p.as_ref()),
            ..ticket_view(t, p.as_ref())
        }
    }
}

/// A `by` the port takes: an agent's `mcp:<name>` with a name.
fn agent_by(by: &str) -> Result<()> {
    match by.strip_prefix(crate::scheduler::BY_AGENT_PREFIX) {
        Some(name) if !name.trim().is_empty() => Ok(()),
        _ => bail!(
            "by must name an agent as {}<name>",
            crate::scheduler::BY_AGENT_PREFIX
        ),
    }
}

/// Make a ticket from the project's source, as `dispatch take` does,
/// on the bases `--base` named (`bases`, empty for the pipeline's).
pub fn take_issue(
    runner: &mut Runner,
    issues: &dyn Issues,
    project: &str,
    issue: &str,
    bases: &[String],
    now_ms: u64,
) -> Result<Ticket> {
    let path = runner.data.pipeline(project);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("no pipeline for {project} at {}", path.display()))?;
    let pipeline = Pipeline::parse(&text)?;
    let Source::Github { repo, .. } = &pipeline.source else {
        bail!("only a GitHub source is taken by number");
    };
    let number: u64 = issue
        .trim_start_matches('#')
        .parse()
        .context("an issue number")?;
    let bases = parse_bases(runner, &pipeline, bases)?;
    let source = issues.fetch(repo, number, now_ms)?;
    runner.take_on(project, &text, source, bases, now_ms)
}

/// `take --base` values, read against the pipeline; the `pr` form reads
/// its pull request from the provider.
fn parse_bases(
    runner: &Runner,
    pipeline: &Pipeline,
    bases: &[String],
) -> Result<std::collections::BTreeMap<String, crate::ticket::TicketBase>> {
    let lanes: Vec<&str> = pipeline.lanes.iter().map(|l| l.name.as_str()).collect();
    crate::base::parse(pipeline, bases, |spec| {
        pull_request_source(runner, pipeline, &lanes, spec)
    })
}

/// What `take --title` was given: a title and body, the tracker key the
/// ticket is known by (`ABC-123`), and the lanes it names, each kept as
/// a `lane:<name>` label the `lanes` decision reads as a hint.
#[derive(Debug, Clone, Copy)]
pub struct ManualTicket<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub key: Option<&'a str>,
    pub lanes: &'a [&'a str],
}

/// The snapshot of a ticket typed on the command line, for a project
/// whose pipeline takes from `[source] kind = "manual"`. Without a key
/// its identity is left for take to fill with the ticket's own id.
pub fn manual_source(
    pipeline: &Pipeline,
    ticket: &ManualTicket,
    now_ms: u64,
) -> Result<SourceSnapshot> {
    let ManualTicket {
        title,
        body,
        key,
        lanes,
    } = *ticket;
    let title = title.trim();
    if title.is_empty() {
        bail!("--title is empty");
    }
    if body.trim().is_empty() {
        bail!("the body is empty");
    }
    let key = key.map(str::trim);
    if let Some(key) = key {
        if key.is_empty() {
            bail!("--key is empty");
        }
        if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("--key {key:?} holds a space or a control character");
        }
    }
    let mut labels = Vec::new();
    for lane in lanes {
        if pipeline.lane(lane).is_none() {
            let names: Vec<&str> = pipeline.lanes.iter().map(|l| l.name.as_str()).collect();
            bail!(
                "--lane {lane}: the pipeline has no such lane; its lanes are {}",
                names.join(", ")
            );
        }
        let label = format!("{}{lane}", crate::ticket::MANUAL_LANE_LABEL);
        if labels.contains(&label) {
            bail!("lane {lane} is named twice");
        }
        labels.push(label);
    }
    Ok(SourceSnapshot {
        kind: "manual".into(),
        identity: key.unwrap_or_default().to_owned(),
        number: None,
        title: title.to_owned(),
        body: body.to_owned(),
        url: None,
        labels,
        taken_at_ms: now_ms,
        pull_requests: Vec::new(),
        taken_by: None,
        key: key.map(str::to_owned),
    })
}

/// Make a ticket typed on the command line, as `dispatch take <project>
/// --title ...` does, on a project whose pipeline has a manual source.
/// Nothing is fetched: the ticket is what `manual_source` builds.
pub fn take_manual(
    runner: &mut Runner,
    project: &str,
    ticket: &ManualTicket,
    bases: &[String],
    now_ms: u64,
) -> Result<Ticket> {
    let path = runner.data.pipeline(project);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("no pipeline for {project} at {}", path.display()))?;
    let pipeline = Pipeline::parse(&text)?;
    if pipeline.source != Source::Manual {
        let kind = pipeline.source.kind_name();
        bail!(
            "{project}'s pipeline takes from kind = \"{kind}\", not \"manual\": a ticket is typed in only for a manual source"
        );
    }
    let source = manual_source(&pipeline, ticket, now_ms)?;
    let bases = parse_bases(runner, &pipeline, bases)?;
    runner.take_on(project, &text, source, bases, now_ms)
}

/// Make a ticket from someone else's pull requests, one per lane, on
/// the project's pull-request pipeline. A spec is `<lane>/<number>`,
/// or `<number>` alone where the pipeline has one lane.
pub fn take_pull_requests(
    runner: &mut Runner,
    project: &str,
    specs: &[&str],
    now_ms: u64,
) -> Result<Ticket> {
    let path = runner.data.pr_pipeline(project);
    let text = fs::read_to_string(&path).with_context(|| {
        format!(
            "no pull-request pipeline for {project} at {}",
            path.display()
        )
    })?;
    let pipeline = Pipeline::parse(&text)?;
    if pipeline.source != Source::PullRequest {
        bail!(
            "{} is not a pull-request pipeline: its source is not kind = \"pull-request\"",
            path.display()
        );
    }
    let lanes: Vec<&str> = pipeline.lanes.iter().map(|l| l.name.as_str()).collect();
    let mut prs: Vec<PullRequestSource> = Vec::new();
    for spec in specs {
        let pr = pull_request_source(runner, &pipeline, &lanes, spec)?;
        if prs.iter().any(|x| x.lane == pr.lane) {
            bail!("lane {} is named twice", pr.lane);
        }
        if pipeline.lane(&pr.lane).is_some_and(|l| l.repo.is_none())
            && let Some(other) = prs
                .iter()
                .find(|x| pipeline.lane(&x.lane).is_some_and(|l| l.repo.is_none()))
        {
            bail!(
                "lanes {} and {} share the project's repository, so one pull request covers both",
                other.lane,
                pr.lane
            );
        }
        prs.push(pr);
    }
    let Some(first) = prs.first() else {
        bail!("name at least one pull request as <lane>/<number>");
    };
    let identity = prs
        .iter()
        .map(|pr| format!("{}:{}!{}", pr.provider, pr.repo, pr.number))
        .collect::<Vec<_>>()
        .join("+");
    let body = prs
        .iter()
        .map(|pr| format!("{}: PR #{} {} ({})", pr.lane, pr.number, pr.title, pr.url))
        .collect::<Vec<_>>()
        .join("\n");
    let source = SourceSnapshot {
        kind: "pull-request".into(),
        identity,
        number: Some(first.number),
        title: first.title.clone(),
        body,
        url: Some(first.url.clone()),
        labels: Vec::new(),
        taken_at_ms: now_ms,
        taken_by: None,
        key: None,
        pull_requests: prs,
    };
    runner.take(project, &text, source, now_ms)
}

/// One `<remote>:<lane>/<n>` (or `<lane>/<n>`, or `<n>` with one lane)
/// read from its provider.
fn pull_request_source(
    runner: &Runner,
    pipeline: &Pipeline,
    lanes: &[&str],
    spec: &str,
) -> Result<PullRequestSource> {
    // `<remote>:<lane>/<n>` takes the PR from a named mirror.
    let (remote_name, spec_rest) = match spec.split_once(':') {
        Some((remote, rest)) => (Some(remote), rest),
        None => (None, spec),
    };
    let (lane, number) = match spec_rest.split_once('/') {
        Some((lane, number)) => (lane.to_owned(), number),
        None if lanes.len() == 1 => (lanes[0].to_owned(), spec_rest),
        None => bail!(
            "name the lane as <lane>/<number>; the lanes are {}",
            lanes.join(", ")
        ),
    };
    let number: u64 = number
        .trim_start_matches('#')
        .parse()
        .with_context(|| format!("a pull request number in {spec:?}"))?;
    let def = pipeline
        .lane(&lane)
        .with_context(|| format!("no lane {lane:?}; the lanes are {}", lanes.join(", ")))?;
    let default_remote = if def.repo.is_some() {
        pipeline.lane_remote(def)
    } else {
        pipeline.project.remote.as_str()
    };
    let remote_name = remote_name.unwrap_or(default_remote).to_owned();
    let remote = pipeline
        .remote_url(Some(def), &remote_name)
        .with_context(|| {
            format!("lane {lane} has no remote {remote_name:?} to read a pull request from")
        })?;
    let (provider, repo) = crate::scheduler::provider_repo(&remote)
        .with_context(|| format!("lane {lane}: {remote:?} is not on a provider Dispatch reads"))?;
    let pr = runner.prs_for(provider).by_number(&repo, number)?;
    if pr.state != "open" {
        bail!("PR #{number} in {repo} is {}", pr.state);
    }
    // GitHub serves every PR's head as a pull ref, from whichever
    // fork; Bitbucket has the branch itself.
    let local = if provider == "github" {
        format!("pr/{number}")
    } else {
        pr.branch.clone()
    };
    Ok(PullRequestSource {
        lane,
        provider: provider.to_owned(),
        repo,
        number,
        url: pr.url,
        branch: pr.branch,
        base: pr.base,
        remote: remote_name,
        local,
        head: pr.head,
        title: pr.title,
        seen: None,
        reported: None,
        moves: Vec::new(),
    })
}

/// A code review attempt's rounds, for the page.
fn round_views(t: &Ticket, a: &crate::ticket::Attempt) -> Vec<dispatch_control::ReviewRoundView> {
    a.rounds
        .iter()
        .map(|r| {
            let (fix_note, fix_selection) = crate::review::round_fix(t, a, r).unzip();
            dispatch_control::ReviewRoundView {
                n: r.n,
                base: r.base.clone(),
                head: r.head.clone(),
                state: match &r.state {
                    crate::ticket::RoundState::Reviewing => "reviewing".to_owned(),
                    crate::ticket::RoundState::Converged => "converged".to_owned(),
                    crate::ticket::RoundState::Findings => "findings".to_owned(),
                    crate::ticket::RoundState::Fixing => "fixing".to_owned(),
                    crate::ticket::RoundState::Fixed => "fixed".to_owned(),
                    crate::ticket::RoundState::Accepted => "accepted".to_owned(),
                    crate::ticket::RoundState::Failed { reason } => {
                        format!("failed: {reason}")
                    }
                },
                open_points: r.open_points,
                head_after: r.head_after.clone(),
                feedback: r.feedback.clone(),
                response: r.response.clone(),
                nudges: r.nudges.clone(),
                fix_note,
                fix_selection,
                fix_skipped: crate::review::skipped_lines(r),
                reviewers: r
                    .reviewers
                    .iter()
                    .map(|x| {
                        (
                            x.name.clone(),
                            match &x.result {
                                None if x.session.is_some() || x.launched => "running".to_owned(),
                                None => "starting".to_owned(),
                                Some(crate::ticket::ReviewerResult::Clean) => "clean".to_owned(),
                                Some(crate::ticket::ReviewerResult::Findings) => {
                                    "findings".to_owned()
                                }
                                Some(crate::ticket::ReviewerResult::Failed { reason }) => {
                                    format!("failed: {reason}")
                                }
                            },
                        )
                    })
                    .collect(),
            }
        })
        .collect()
}

/// Every project's queue and every ticket.
pub fn status(runner: &Runner) -> Result<Status> {
    let records = runner.tickets()?;
    let copies: Vec<Option<Pipeline>> =
        records.iter().map(|t| runner.pipeline_of(t).ok()).collect();
    let mut projects = Vec::new();
    for name in runner.projects()? {
        let ps = runner.load_project(&name)?;
        let mine = records
            .iter()
            .zip(&copies)
            .map(|(t, p)| (t, p.as_ref()))
            .filter(|(t, _)| t.project == name);
        projects.push(project_view(runner, &ps, mine));
    }
    let mut tickets = Vec::new();
    for (t, p) in records.iter().zip(&copies) {
        let mut view = ticket_view(t, p.as_ref());
        view.waiting_for = p
            .as_ref()
            .and_then(|p| waiting_for(&runner.data, t, p, &records));
        // `slot_words`, without reading every ticket a second time.
        view.slot_wait = slot_clause(t).filter(|_| view.waiting_for.is_none());
        tickets.push(view);
    }
    tickets.sort_by_key(|t| std::cmp::Reverse(t.updated_ms));
    Ok(Status {
        data_dir: runner.data.root.clone(),
        worktrees: runner.data.worktrees_dir(),
        projects,
        tickets,
        runner: runner.build.clone(),
    })
}

/// A project against its limits. `mine` is its tickets, each with its
/// pipeline copy when that can be read. The limits come from the
/// project's live pipeline file; the counts are the scheduler's.
pub fn project_view<'a>(
    runner: &Runner,
    ps: &crate::ticket::ProjectState,
    mine: impl Iterator<Item = (&'a Ticket, Option<&'a Pipeline>)>,
) -> ProjectView {
    let live = fs::read_to_string(runner.data.pipeline(&ps.name))
        .ok()
        .and_then(|text| Pipeline::parse(&text).ok());
    let supervisor = live
        .as_ref()
        .and_then(|p| p.supervisor.as_ref())
        .map(|table| supervisor_view(&ps.name, &ps.supervisor, table));
    let policy = live.map(|p| p.policy).unwrap_or_default();
    let (mut running, mut outside, mut pending) = (0u32, 0u32, 0usize);
    for (t, p) in mine {
        running += u32::from(crate::scheduler::ticket_costs_slot(t, p));
        outside +=
            u32::from(t.active() && p.is_some_and(|p| crate::scheduler::outside_limit(t, p)));
        pending += t.waiting_on_you().len();
    }
    ProjectView {
        name: ps.name.clone(),
        queue: ps.queue.clone(),
        slots: policy.slots,
        waiting_on_me: policy.waiting_on_me,
        running,
        waiting_outside: outside,
        pending: u32::try_from(pending).unwrap_or(u32::MAX),
        min_free_gb: policy.min_free_gb,
        free_gb: runner.free_gb(),
        supervisor,
    }
}

/// What an active ticket waits for besides a slot: a repository's first
/// clone, named first since the cut comes before any stage, or a
/// resource and who holds it. `all` is every ticket on disk.
#[must_use]
pub fn waiting_for(data: &DataDir, t: &Ticket, p: &Pipeline, all: &[Ticket]) -> Option<String> {
    crate::clone::waiting_for(data, t, p).or_else(|| crate::services::waiting_for(t, p, all))
}

/// `slot_clause`, unless the ticket waits for a clone or a resource,
/// which is named instead. The other tickets are read only for one
/// marked as waiting.
#[must_use]
pub fn slot_words(runner: &Runner, t: &Ticket, p: Option<&Pipeline>) -> Option<String> {
    let words = slot_clause(t)?;
    let all = runner.tickets().unwrap_or_default();
    p.and_then(|p| waiting_for(&runner.data, t, p, &all))
        .is_none()
        .then_some(words)
}

/// That the ticket waits for a slot: `waiting for a slot`, with
/// `answered, ` before it when someone's answer is newer than every
/// attempt that took one, so an answer that seems to do nothing says
/// why. A gate-only attempt does not hide the answer: `lanes` and a
/// deploy's gate write one after it. `None` while a question is open.
fn slot_clause(t: &Ticket) -> Option<String> {
    if !t.active() || t.slot_wait.is_none() || !t.pending_decisions().is_empty() {
        return None;
    }
    let last_start = t
        .attempts
        .iter()
        .filter(|a| a.kind != AttemptKind::GateOnly)
        .map(|a| a.started_ms)
        .max()
        .unwrap_or(0);
    let answered = t.decisions.iter().any(|d| {
        matches!(&d.state, DecisionState::Answered { answer, by, at_ms, .. }
            if by != crate::scheduler::BY_DISPATCH && answer != "park" && *at_ms >= last_start)
    });
    let answered = if answered { "answered, " } else { "" };
    Some(format!("{answered}waiting for a slot"))
}

/// A project's supervisor as the page shows it.
fn supervisor_view(
    project: &str,
    s: &crate::ticket::Supervision,
    table: &crate::pipeline::Supervisor,
) -> dispatch_control::SupervisorView {
    dispatch_control::SupervisorView {
        session: s.current.as_ref().map(|c| c.session.clone()),
        created_ms: s.current.as_ref().map_or(0, |c| c.created_ms),
        seed_stale: s.seed_stale(project, table),
        replaced: u32::try_from(s.past.len()).unwrap_or(u32::MAX),
        fresh_pending: s.intent.is_some(),
        error: s.error.clone(),
        decides: Some(table.decides.clone()),
    }
}

/// An attempt's state as a word, and the reason a failed or cancelled
/// one gave.
#[must_use]
pub fn attempt_state(state: &AttemptState) -> (&'static str, Option<String>) {
    match state {
        AttemptState::Starting => ("starting", None),
        AttemptState::Running => ("running", None),
        AttemptState::Complete => ("complete", None),
        AttemptState::Failed { reason } => ("failed", Some(reason.clone())),
        AttemptState::Cancelled { reason } => ("cancelled", Some(reason.clone())),
    }
}

/// `ticket`'s events after `since`, with the seqs its voids in the same
/// batch withdraw. No writer lock: `read_since` skips a torn tail.
fn ticket_events(log: &Path, ticket: &str, since: u64) -> Result<EventsView> {
    let batch = events::read_since(log, since)?;
    let last = batch.iter().map(|e| e.seq).max().unwrap_or(since);
    let mine: Vec<&events::Event> = batch.iter().filter(|e| e.ticket == ticket).collect();
    let withdrawn: Vec<u64> = mine
        .iter()
        .filter(|e| e.kind == events::Kind::Void)
        .flat_map(|e| e.voids.iter().copied())
        .collect();
    let events = mine
        .into_iter()
        .filter(|e| e.kind != events::Kind::Void && !withdrawn.contains(&e.seq))
        .map(|e| EventView {
            seq: e.seq,
            at_ms: e.at_ms,
            stage: e.stage.clone(),
            kind: e.kind.as_str().to_owned(),
            text: e.text.clone(),
            attempt: e.attempt.clone(),
            decision: e.decision.clone(),
            head: e.head.clone(),
            url: e.url.clone(),
        })
        .collect();
    Ok(EventsView {
        events,
        last,
        withdrawn,
    })
}

/// Every plan review round beside the workflow attempt's reviewed copy
/// whose feedback exists, with its response when that exists too, and
/// who opened it when it was the owner's objection. A round with no
/// file (one from the app's notes box) is skipped and keeps its number.
fn plan_rounds(a: &Attempt) -> Vec<PlanRoundView> {
    let Some(subject) = a.artifacts.values().next() else {
        return Vec::new();
    };
    crate::report::plan_round_numbers(subject)
        .into_iter()
        .map(|n| PlanRoundView {
            n,
            feedback: crate::report::round_file(subject, n),
            response: Some(crate::report::response_file(subject, n)).filter(|r| r.exists()),
            by: a
                .revisions
                .iter()
                .find(|x| x.round == n)
                .map(|x| x.by.clone()),
        })
        .collect()
}

/// The newest round of the plan review `a` is, from its feedback files
/// or a `revise` answer, since a round opened from the app's box has no
/// feedback file; none for an attempt that is not a review.
fn review_round(a: &Attempt) -> Option<u32> {
    if a.kind != AttemptKind::Workflow {
        return None;
    }
    let file = plan_rounds(a).last().map(|r| r.n);
    let revised = a.revisions.iter().map(|r| r.round).max();
    file.max(revised)
}

/// Where a ticket's documents are, for `show` and the port's
/// single-ticket reply; the one part of a view that touches files.
#[must_use]
pub fn ticket_paths(t: &Ticket, p: Option<&Pipeline>) -> PathsView {
    let plan_files = shown_lane_files(t, p, "plan")
        .into_iter()
        .map(|(lane, a, path)| LaneFile {
            lane: lane.map(str::to_owned),
            stage: a.stage.clone(),
            path: path.clone(),
            reviewing: a.kind == AttemptKind::Workflow && a.is_open(),
            round: review_round(a),
        })
        .collect();
    let notes_files = lane_files(t, p, "notes")
        .into_iter()
        .map(|(lane, stage, path)| LaneFile {
            lane: lane.map(str::to_owned),
            stage: stage.to_owned(),
            path: path.clone(),
            ..LaneFile::default()
        })
        .collect();
    let last_round = t
        .attempts
        .iter()
        .rev()
        .flat_map(|a| a.rounds.iter().rev())
        .find_map(|r| r.feedback.clone());
    let shown = t.shown("plan");
    // A revised failed copy shown is the review whose rounds it holds,
    // whatever review was started since.
    let revised_shown = shown
        .map(|(a, _)| a)
        .filter(|a| t.revised_copy(a, &DiskFiles).is_some());
    let review = revised_shown.or_else(|| {
        t.attempts
            .iter()
            .rev()
            .filter(|a| a.kind == AttemptKind::Workflow)
            .find(|a| !a.artifacts.is_empty())
    });
    let reviewed = shown.filter(|(a, _)| a.kind == AttemptKind::Workflow);
    let plan_rounds = review.map_or_else(Vec::new, plan_rounds);
    let round_file = last_round.or_else(|| plan_rounds.last().map(|r| r.feedback.clone()));
    let pr = t.attempts.iter().rev().find_map(|a| a.pr.as_ref());
    PathsView {
        plan: shown.map(|(_, path)| path.clone()),
        plan_stage: shown.map(|(a, _)| a.stage.clone()),
        plan_reviewed: reviewed.is_some(),
        plan_reviewing: reviewed.is_some_and(|(a, _)| a.is_open()),
        plan_round: reviewed.and_then(|(a, _)| review_round(a)),
        round_file,
        review_summary: t
            .attempts
            .iter()
            .rev()
            .find_map(|a| a.artifacts.get("summary").cloned()),
        notes: t.input("notes").cloned(),
        pr_url: pr.map(|pr| pr.url.clone()),
        pr_head: pr.map(|pr| pr.head.clone()),
        plan_rounds,
        plan_files,
        notes_files,
        plan_revised: shown.and_then(|(a, _)| plan_revision(t, a)),
    }
}

/// The copy the owner revised that the plan review attempt `a` is, or
/// a rerun of it carried, so `show` names where the owner's revision
/// is. A copy carried for its planner's rounds alone is no owner's
/// revision and is not named.
fn plan_revision(t: &Ticket, a: &Attempt) -> Option<PlanRevision> {
    if a.kind != AttemptKind::Workflow {
        return None;
    }
    if let Some((r, owner)) = t
        .revised_copy(a, &DiskFiles)
        .filter(|r| r.from == a.n)
        .and_then(|r| r.owner.clone().map(|owner| (r, owner)))
    {
        return Some(PlanRevision {
            attempt: r.from,
            by: owner.by,
            path: r.copy,
        });
    }
    // A rerun whose round file is gone is not a `revised_copy`, but it
    // still names the copy it was started from, when that one holds the
    // owner's revise.
    let (stage, from) = a.carried_from.as_ref()?;
    let earlier = t
        .attempts
        .iter()
        .find(|x| &x.stage == stage && x.n == *from)?;
    t.owner_text(earlier, &DiskFiles)?;
    Some(PlanRevision {
        attempt: *from,
        by: a.round_one_by(),
        path: earlier.artifacts.values().next()?.clone(),
    })
}

/// The latest head an attempt in the lane recorded: the record has no
/// head of its own for a lane, and `show` reads no git.
fn lane_head(t: &Ticket, lane: &str) -> Option<String> {
    t.attempts
        .iter()
        .filter(|a| a.context == lane && a.head.is_some())
        .max_by_key(|a| a.started_ms)
        .and_then(|a| a.head.clone())
}

fn lane_view(t: &Ticket, p: Option<&Pipeline>, l: &crate::ticket::LaneRecord) -> LaneView {
    let spec = p.and_then(|p| p.lane(&l.name));
    let pr = t.source.pull_requests.iter().find(|pr| pr.lane == l.name);
    LaneView {
        name: l.name.clone(),
        worktree: l.worktree.clone(),
        branch: l.branch.clone(),
        chosen: l.chosen,
        setup_done: l.setup_done,
        removed: l.removed,
        base_sha: l.base_sha.clone(),
        head: lane_head(t, &l.name),
        pushed_head: l.pushed.as_ref().map(|p| p.head.clone()),
        rebase_conflicts: l
            .refreshed
            .as_ref()
            .and_then(|r| r.conflict.as_ref())
            .map(|c| u32::try_from(c.commits.len()).unwrap_or(u32::MAX)),
        resolution: l
            .refreshed
            .as_ref()
            .filter(|r| r.conflict.is_some())
            .and_then(|r| crate::scheduler::resolution_of(t, &l.name, r))
            .map(|a| a.n),
        brought_up_by: l
            .refreshed
            .as_ref()
            .map(|r| crate::scheduler::brought_up_by(t, &l.name, r)),
        brought_up_commits: l.refreshed.as_ref().is_some_and(|r| r.commits),
        clone: None,
        merge_after: spec.map_or_else(Vec::new, |s| s.merge_after.clone()),
        merge_after_run: spec.is_some_and(|s| s.deploy_wait() == DeployWait::Run),
        merge_after_step: spec.and_then(|s| match s.deploy_wait() {
            DeployWait::Step(step) => Some(step.to_owned()),
            DeployWait::Merge | DeployWait::Run => None,
        }),
        base: spec
            .and_then(|s| crate::base::recorded(t, s))
            .map(crate::ticket::TicketBase::label),
        pr_ticket_head: pr.map(|pr| pr.ticket_head().to_owned()),
        pr_seen_head: pr.and_then(|pr| pr.seen.as_ref()).map(|r| r.head.clone()),
        pr_reported_head: pr
            .and_then(|pr| pr.reported.as_ref())
            .map(|r| r.head.clone()),
        pr_moves: pr.map_or_else(Vec::new, |pr| {
            pr.moves
                .iter()
                .map(|m| dispatch_control::HeadMoveView {
                    stage: m.stage.clone(),
                    from: m.from.clone(),
                    to: m.to.clone(),
                    at_ms: m.at_ms,
                })
                .collect()
        }),
    }
}

/// A ticket as a reader sees it, with what its frozen pipeline copy
/// says (stage names, the paths a close removes) when it can be read.
/// Its `paths` are left empty; `ticket_paths` fills them.
#[must_use]
pub fn ticket_view(t: &Ticket, p: Option<&Pipeline>) -> TicketView {
    let (state, reason) = match &t.state {
        TicketState::Active => ("active", None),
        TicketState::Parking { reason } => ("parking", Some(reason.clone())),
        TicketState::Parked { reason } => ("parked", Some(reason.clone())),
        TicketState::Closing { reason } => ("closing", Some(reason.clone())),
        TicketState::Closed { reason } => ("closed", Some(reason.clone())),
    };
    TicketView {
        id: t.id.clone(),
        project: t.project.clone(),
        kind: t.source.kind.clone(),
        number: t.source.number,
        key: t.source.manual_name().map(str::to_owned),
        title: t.source.title.clone(),
        body: t.source.body.clone(),
        url: t.source.url.clone(),
        labels: t.source.labels.clone(),
        state: state.into(),
        reason,
        stages: p.map_or_else(Vec::new, |p| {
            p.stages.iter().map(|s| s.name.clone()).collect()
        }),
        stage_checks: p.map_or_else(Vec::new, |p| {
            p.stages
                .iter()
                .map(|s| match &s.gate {
                    Some(crate::pipeline::Gate::External { check, .. }) => Some(check.clone()),
                    _ => None,
                })
                .collect()
        }),
        stage: t.stage,
        tree: t.tree.clone(),
        tree_removed: t.close.tree_removed,
        trees_kept: t.close.trees_kept.clone(),
        closable: t.closable(),
        trees_retryable: t.trees_retryable(),
        removes: p.map_or_else(Vec::new, |p| crate::scheduler::close_removes(t, p)),
        lanes: t.lanes.iter().map(|l| lane_view(t, p, l)).collect(),
        attempts: t
            .attempts
            .iter()
            .map(|a| AttemptView {
                made_at_head: t
                    .head_when(&a.context, a.ended_ms.unwrap_or(a.started_ms))
                    .map(str::to_owned),
                ..attempt_view(t, a)
            })
            .collect(),
        decisions: t.decisions.iter().map(|d| decision_view(t, p, d)).collect(),
        root_project: t.root_project.clone(),
        current_session: t.current_session().cloned(),
        holds: t.holds.iter().map(|h| h.resource.clone()).collect(),
        // Filled by `status`, which reads every ticket.
        waiting_for: None,
        outside_limit: t.active() && p.is_some_and(|p| crate::scheduler::outside_limit(t, p)),
        // Filled by whoever has the other tickets: `slot_words`.
        slot_wait: None,
        services: service_views(t),
        created_ms: t.created_ms,
        updated_ms: t.updated_ms,
        paths: PathsView::default(),
        restarts: t.restarts.iter().map(restart_view).collect(),
        park_command: t.park_command.as_ref().map(command_view),
        close_command: t.close.command.as_ref().map(command_view),
    }
}

/// An `[after]` command's run as the port shows it.
fn command_view(c: &crate::ticket::CommandRun) -> dispatch_control::CommandView {
    dispatch_control::CommandView {
        log: c.log.clone(),
        started_ms: c.started_ms,
        ended_ms: c.ended_ms,
        failed: c.failed.clone(),
    }
}

/// An evidence directory's recorded files, each with its absolute path.
fn evidence_views(ev: &crate::ticket::Evidence) -> Vec<dispatch_control::EvidenceView> {
    ev.files
        .iter()
        .map(|f| dispatch_control::EvidenceView {
            path: ev.dir.join(&f.rel),
            rel: f.rel.clone(),
            bytes: f.bytes,
            modified_ms: f.modified_ms,
        })
        .collect()
}

/// One attempt as the port shows it: secret artifacts by name only.
fn attempt_view(t: &Ticket, a: &crate::ticket::Attempt) -> AttemptView {
    let (state, reason) = attempt_state(&a.state);
    // An attempt ended by a send-back or a hand merge may keep a wait
    // that never released; it holds nothing once the attempt is over.
    let held = a.waits.as_ref().filter(|w| a.is_open() && w.holds());
    AttemptView {
        stage: a.stage.clone(),
        n: a.n,
        context: a.context.clone(),
        made_at_head: None,
        kind: match a.kind {
            AttemptKind::Agent => "agent",
            AttemptKind::Workflow => "workflow",
            AttemptKind::GateOnly => "gate-only",
            AttemptKind::Review => "review",
        }
        .into(),
        rounds: round_views(t, a),
        nudges: a.nudges.clone(),
        secret: a.secret.iter().cloned().collect(),
        forgotten: a.forgotten.keys().cloned().collect(),
        state: state.into(),
        reason,
        session: a.session.clone(),
        run: a.run.clone(),
        artifacts: a
            .artifacts
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        head: a.head.clone(),
        checks: a.gate.as_ref().map(|g| dispatch_control::ChecksView {
            head: g.head.clone(),
            exit: g.exit,
            log: g.log.clone(),
            env: g.env,
        }),
        pr: a.pr.as_ref().map(|pr| dispatch_control::PullRequestView {
            provider: pr.provider.clone(),
            repo: pr.repo.clone(),
            number: pr.number,
            url: pr.url.clone(),
            head: pr.head.clone(),
            checks: pr.checks.clone(),
            merge_commit: pr.merge_commit.clone(),
            checks_read: pr
                .checks_read
                .iter()
                .map(|c| dispatch_control::CheckReadView {
                    name: c.name.clone(),
                    workflow: c.workflow.clone(),
                    event: c.event.clone(),
                    run: c.run,
                    conclusion: c.conclusion.clone(),
                })
                .collect(),
        }),
        waits: held.map(crate::ticket::MergeWait::describe),
        waits_since_ms: held.map(|w| w.since_ms),
        held: a
            .held
            .iter()
            .filter(|_| a.is_open())
            .map(|(session, h)| dispatch_control::HeldView {
                session: session.clone(),
                pending: h.pending.clone(),
                wakeup_at_ms: h.wakeup_at_ms,
                until_ms: h.until_ms,
            })
            .collect(),
        evidence: a.evidence.iter().flat_map(evidence_views).collect(),
        evidence_over_cap: a
            .evidence
            .as_ref()
            .map(|e| e.over_cap.clone())
            .unwrap_or_default(),
        evidence_swept_ms: a
            .evidence
            .as_ref()
            .and_then(|e| e.swept.as_ref())
            .map(|s| s.at_ms),
        rewrite: a.rewrite.as_ref().map(|r| dispatch_control::RewriteView {
            mode: r.mode.as_str().to_owned(),
            before: r.before.clone(),
            after: r.after.clone(),
            from: r.from,
            to: r.to,
            skipped: r.skipped.clone(),
            stale: r.stale_names(),
            message: r.message_outcome(),
            message_head: r.message.as_ref().and_then(|m| m.to.clone()),
            message_failed: r.message.as_ref().is_some_and(|m| m.failed.is_some()),
            message_session: r.message.as_ref().and_then(|m| m.session.clone()),
        }),
        started_ms: a.started_ms,
        ended_ms: a.ended_ms,
    }
}

fn restart_view(r: &crate::ticket::Restart) -> dispatch_control::RestartView {
    dispatch_control::RestartView {
        at_ms: r.at_ms,
        from: r.from.clone(),
        to: r.to.clone(),
        before: r.before.clone(),
        after: r.after.clone(),
        discarded: r
            .discarded
            .iter()
            .map(|(s, n)| format!("{s}/{n}"))
            .collect(),
        reset: r.reset.iter().map(ToString::to_string).collect(),
        setup_again: r.setup_again.clone(),
    }
}

/// The ticket's services not yet stopped.
fn service_views(t: &Ticket) -> Vec<dispatch_control::ServiceView> {
    t.services
        .iter()
        .filter(|s| s.state != crate::ticket::ServiceState::Stopped)
        .map(|s| dispatch_control::ServiceView {
            lane: s.label(),
            url: s.url.clone(),
            state: s.state.label(),
            session: s.session.clone(),
        })
        .collect()
}

/// The head an answered decision was given at, when the lane of the
/// attempt it is about moved since.
#[must_use]
pub fn decision_made_at(t: &Ticket, d: &Decision) -> Option<String> {
    let DecisionState::Answered { at_ms, .. } = &d.state else {
        return None;
    };
    let (stage, n) = d.attempt.as_ref()?;
    let a = t.attempts.iter().find(|a| &a.stage == stage && a.n == *n)?;
    t.head_when(&a.context, *at_ms).map(str::to_owned)
}

/// A pending decision the ticket no longer waits on (it is closing)
/// reads as `cancelling`, so no view offers to answer it or counts it.
fn decision_view(t: &Ticket, p: Option<&Pipeline>, d: &Decision) -> DecisionView {
    let waiting = t.waiting_on_you().iter().any(|w| w.id == d.id);
    let (state, answer, note) = match &d.state {
        DecisionState::Pending if waiting => ("pending", None, None),
        DecisionState::Pending => ("cancelling", None, None),
        DecisionState::Answered {
            answer,
            note,
            acted,
            ..
        } => (
            if *acted { "acted" } else { "answered" },
            Some(answer.clone()),
            note.clone(),
        ),
        DecisionState::Cancelled => ("cancelled", None, None),
    };
    let (answered_by, answered_ms) = match &d.state {
        DecisionState::Answered { by, at_ms, .. } => (Some(by.clone()), Some(*at_ms)),
        _ => (None, None),
    };
    DecisionView {
        id: d.id.clone(),
        ticket: t.id.clone(),
        stage: d.stage.clone(),
        name: d.name.clone(),
        question: d.question.clone(),
        options: d.options.clone(),
        recommendation: d.recommendation.clone(),
        multiple: d.name == "lanes",
        state: state.into(),
        answer,
        note,
        made_ms: d.made_ms,
        answered_by,
        answered_ms,
        needs_note: d
            .options
            .iter()
            .filter(|o| crate::needs_note(&d.name, o))
            .cloned()
            .collect(),
        made_at_head: decision_made_at(t, d),
        note_routes: note_routes(p, d, waiting),
        head: decision_head(t, d),
        fix_selection: crate::review::answered_fix(t, d),
    }
}

/// The head of the attempt a decision is about, once that attempt
/// recorded one: many gates have no attempt, or one with no head yet.
fn decision_head(t: &Ticket, d: &Decision) -> Option<String> {
    let (stage, n) = d.attempt.as_ref()?;
    t.attempts
        .iter()
        .find(|a| &a.stage == stage && a.n == *n)?
        .head
        .clone()
}

/// Where a note would go with each option of a decision the ticket
/// waits on, or went with the answer of an answered one. Empty for a
/// cancelling or cancelled decision or an unreadable pipeline copy. An
/// answered decision never reads as refused: its note was accepted, so
/// only where it went is told.
fn note_routes(p: Option<&Pipeline>, d: &Decision, waiting: bool) -> Vec<NoteRouteView> {
    let Some(p) = p else {
        return Vec::new();
    };
    match &d.state {
        DecisionState::Pending if waiting => d
            .options
            .iter()
            .map(|a| p.note_route(&d.stage, &d.name, a, &d.options).view(a))
            .collect(),
        // A refusal under today's rules says nothing about a note the
        // runner accepted earlier, so an answered decision then carries
        // no route rather than a claim the record cannot back.
        DecisionState::Answered { answer, .. } => {
            match p.note_route(&d.stage, &d.name, answer, &d.options) {
                NoteRoute::Goes(goes_to) => vec![NoteRouteView {
                    answer: answer.clone(),
                    goes_to,
                    refusal: None,
                }],
                NoteRoute::Refused(_) => Vec::new(),
            }
        }
        DecisionState::Pending | DecisionState::Cancelled => Vec::new(),
    }
}

/// The socket, owner-only, with one thread accepting and one per
/// connection; each request is answered under the handler's lock.
/// Dropping it closes the socket and removes the file.
pub struct Server {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    pub fn bind(data: &DataDir, handler: Handler) -> io::Result<Self> {
        fs::create_dir_all(&data.root)?;
        let path = data.root.join(SOCKET_FILE);
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "socket path {} is longer than {MAX_SOCKET_PATH} bytes; use a shorter data directory",
                    path.display()
                ),
            ));
        }
        // Only the runner that holds `runner.lock` gets here, so a file
        // left by a dead runner is stale.
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(Mutex::new(handler));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("dispatch-port".into())
                .spawn(move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let Ok(stream) = stream else { continue };
                        let handler = Arc::clone(&handler);
                        let _ = std::thread::Builder::new()
                            .name("dispatch-port-conn".into())
                            .spawn(move || serve_connection(stream, &handler));
                    }
                })?
        };
        Ok(Self {
            path,
            stop,
            thread: Some(thread),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

fn serve_connection(stream: UnixStream, handler: &Mutex<Handler>) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let reader = BufReader::new(stream);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match Request::parse(&line) {
            Err(e) => Reply::failed(format!("bad request: {e}")),
            Ok(request) => {
                let now = epoch_ms(std::time::SystemTime::now());
                match handler.lock() {
                    Ok(mut h) => h.handle(&request, now),
                    Err(_) => Reply::failed("the runner's handler is poisoned"),
                }
            }
        };
        if writer.write_all(reply.to_line().as_bytes()).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use dispatch_control::Client;

    use super::*;
    use crate::git::FakeRepo;
    use crate::github::FakeIssues;
    use crate::port::Port;

    struct NoPort;
    impl Port for NoPort {
        fn call(
            &mut self,
            _: &switchboard_control::Request,
        ) -> io::Result<switchboard_control::Reply> {
            Err(io::Error::other("no Switchboard in this test"))
        }
    }

    const PIPELINE: &str = r#"
version = 1
[project]
name = "P"
root = "/tmp/p"
space = "S"
[source]
kind = "github"
repo = "o/r"
label = "dispatch"
[[lanes]]
name = "repo"
path = "."
[operators.a]
kind = "claude"
[[stages]]
name = "investigate"
operator = "a"
context = "root"
writes = ["notes"]
prompt = "go {notes}"
[policy]
slots = 1
"#;

    fn handler(dir: &Path) -> Handler {
        let data = DataDir::new(dir.join("d"));
        fs::create_dir_all(data.root.join("pipelines")).unwrap();
        fs::write(data.pipeline("P"), PIPELINE).unwrap();
        Handler {
            runner: Runner::new(data, Box::new(NoPort), Box::new(FakeRepo::default())),
            issues: Box::new(FakeIssues {
                issues: vec![("o/r".into(), 7, "Seven".into(), "body".into())],
            }),
        }
    }

    const MANUAL_SOURCE: &str = "[source]\nkind = \"manual\"\n";

    fn manual_pipeline() -> Pipeline {
        Pipeline::parse(&PIPELINE.replace(
            "[source]\nkind = \"github\"\nrepo = \"o/r\"\nlabel = \"dispatch\"\n",
            MANUAL_SOURCE,
        ))
        .unwrap()
    }

    fn typed<'a>(title: &'a str, key: Option<&'a str>) -> ManualTicket<'a> {
        ManualTicket {
            title,
            body: "b",
            key,
            lanes: &[],
        }
    }

    #[test]
    fn a_manual_source_refuses_what_cannot_name_a_ticket() {
        let p = manual_pipeline();
        let refused = |title: &str, body: &str, key: Option<&str>, lanes: &[&str], why: &str| {
            let ticket = ManualTicket {
                title,
                body,
                key,
                lanes,
            };
            let e = manual_source(&p, &ticket, 5).unwrap_err();
            assert!(e.to_string().contains(why), "{e}");
        };
        refused(" ", "b", None, &[], "--title is empty");
        refused("t", "\n", None, &[], "the body is empty");
        refused("t", "b", Some("  "), &[], "--key is empty");
        refused("t", "b", Some("ABC 1"), &[], "a space or a control");
        refused("t", "b", Some("ABC\u{1}1"), &[], "a space or a control");
        refused("t", "b", None, &["web"], "no such lane; its lanes are repo");
        refused("t", "b", None, &["repo", "repo"], "named twice");
    }

    #[test]
    fn a_manual_source_keeps_its_key_and_its_lanes_as_labels() {
        let p = manual_pipeline();
        let s = manual_source(
            &p,
            &ManualTicket {
                title: " Fix it ",
                body: "why",
                key: Some(" ABC-123 "),
                lanes: &["repo"],
            },
            5,
        )
        .unwrap();
        assert_eq!(s.kind, "manual");
        assert_eq!((s.number, s.url.as_deref()), (None, None));
        assert_eq!(s.title, "Fix it");
        assert_eq!(s.key.as_deref(), Some("ABC-123"));
        assert_eq!(s.identity, "ABC-123");
        assert_eq!(s.labels, ["lane:repo"]);
        assert_eq!(s.taken_at_ms, 5);
        let s = manual_source(&p, &typed("Fix it", None), 5).unwrap();
        assert_eq!(s.key, None);
        assert!(s.labels.is_empty());
    }

    #[test]
    fn a_manual_take_is_refused_on_a_github_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let e = take_manual(&mut h.runner, "P", &typed("t", None), &[], 5).unwrap_err();
        assert!(e.to_string().contains("kind = \"github\""), "{e}");
    }

    #[test]
    fn a_manual_ticket_shows_its_key_or_its_id_and_status_carries_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let manual = PIPELINE.replace(
            "[source]\nkind = \"github\"\nrepo = \"o/r\"\nlabel = \"dispatch\"\n",
            MANUAL_SOURCE,
        );
        fs::write(h.runner.data.pipeline("P"), manual).unwrap();
        let keyed = take_manual(
            &mut h.runner,
            "P",
            &typed("Fix it", Some("ABC-123")),
            &[],
            5,
        )
        .unwrap();
        assert_eq!(ticket_view(&keyed, None).key.as_deref(), Some("ABC-123"));
        let keyless = take_manual(&mut h.runner, "P", &typed("Other", None), &[], 6).unwrap();
        assert_eq!(keyless.source.identity, keyless.id);
        assert_eq!(
            ticket_view(&keyless, None).key.as_deref(),
            Some(keyless.id.as_str())
        );
        let json = serde_json::to_value(status(&h.runner).unwrap()).unwrap();
        let keys: BTreeSet<String> = json["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["key"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            keys,
            BTreeSet::from(["ABC-123".to_owned(), keyless.id.clone()])
        );
        let mut issue = crate::ticket::blank();
        issue.source.kind = "github".into();
        issue.source.number = Some(7);
        assert_eq!(ticket_view(&issue, None).key, None);
    }

    #[test]
    fn the_port_takes_reads_and_decides_like_the_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let taken = h.handle(
            &Request::new(
                "1",
                Body::Take {
                    project: "P".into(),
                    issue: "#7".into(),
                    base: Vec::new(),
                },
            ),
            1_000,
        );
        let Reply::Taken(t) = taken else {
            panic!("{taken:?}")
        };
        assert_eq!(
            (t.number, t.stages.len(), t.state.as_str()),
            (Some(7), 1, "active")
        );
        let Reply::Status(status) = h.handle(&Request::new("2", Body::Status), 2_000) else {
            panic!("a status")
        };
        assert_eq!(status.projects[0].queue, vec![t.id.clone()]);
        assert_eq!(
            (status.projects[0].slots, status.projects[0].running),
            (1, 0),
            "the pipeline's limit and nothing running yet"
        );
        assert_eq!(status.tickets[0].title, "Seven");
        assert_eq!(status.data_dir, h.runner.data.root);
        // A file outside the ticket's directory is refused by path.
        let outside = h.handle(
            &Request::new(
                "3",
                Body::Artifact {
                    ticket: t.id.clone(),
                    path: h.runner.data.pipeline("P"),
                },
            ),
            3_000,
        );
        assert!(matches!(outside, Reply::Failed { .. }), "{outside:?}");
        let file = h.runner.data.ticket_dir(&t.id).join("notes.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "# notes").unwrap();
        assert_eq!(
            h.handle(
                &Request::new(
                    "4",
                    Body::Artifact {
                        ticket: t.id.clone(),
                        path: file,
                    },
                ),
                4_000,
            ),
            Reply::Artifact {
                text: "# notes".into()
            }
        );
        let no_such = h.handle(
            &Request::new(
                "5",
                Body::Decide {
                    ticket: t.id.clone(),
                    decision: "d9".into(),
                    answer: "yes".into(),
                    note: None,
                    by: None,
                },
            ),
            5_000,
        );
        assert!(matches!(no_such, Reply::Failed { .. }));
    }

    /// A ticket taken through the port with one attempt keeping an
    /// evidence directory, and a reader of a path through `Artifact`.
    fn with_evidence(h: &mut Handler) -> (String, PathBuf) {
        let Reply::Taken(t) = h.handle(
            &Request::new(
                "1",
                Body::Take {
                    project: "P".into(),
                    issue: "#7".into(),
                    base: Vec::new(),
                },
            ),
            1_000,
        ) else {
            panic!("taken")
        };
        let dir = h
            .runner
            .data
            .ticket_dir(&t.id)
            .join("investigate/1/root/evidence");
        fs::create_dir_all(dir.join("shots")).unwrap();
        let mut ticket = h.runner.load_ticket(&t.id).unwrap();
        let mut a = crate::scheduler::new_attempt(
            "investigate",
            1,
            "root",
            AttemptKind::Agent,
            crate::ticket::AttemptState::Complete,
            std::collections::BTreeMap::new(),
            1_000,
        );
        a.evidence = Some(crate::ticket::Evidence {
            name: "evidence".into(),
            dir: dir.clone(),
            files: vec![crate::ticket::EvidenceFile {
                rel: "shots/home.png".into(),
                bytes: 3,
                modified_ms: 900,
            }],
            ..Default::default()
        });
        ticket.attempts.push(a);
        h.runner.save_ticket(&mut ticket, 1_000).unwrap();
        (t.id, dir)
    }

    fn read(h: &mut Handler, ticket: &str, path: PathBuf) -> Reply {
        h.handle(
            &Request::new(
                "r",
                Body::Artifact {
                    ticket: ticket.into(),
                    path,
                },
            ),
            2_000,
        )
    }

    #[test]
    fn an_attempts_evidence_is_listed_by_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let (id, ev) = with_evidence(&mut h);
        let t = h.runner.load_ticket(&id).unwrap();
        let view = attempt_view(&t, &t.attempts[0]);
        assert_eq!(view.evidence.len(), 1);
        assert_eq!(view.evidence[0].path, ev.join("shots/home.png"));
        assert!(view.evidence[0].path.is_absolute());
        assert_eq!(view.evidence[0].rel, "shots/home.png");
        assert_eq!(view.evidence_swept_ms, None);
    }

    #[test]
    fn evidence_reads_inline_up_to_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let (id, ev) = with_evidence(&mut h);
        fs::write(ev.join("steps.md"), "# steps").unwrap();
        assert_eq!(
            read(&mut h, &id, ev.join("steps.md")),
            Reply::Artifact {
                text: "# steps".into()
            }
        );
        let big = usize::try_from(FILE_TEXT_MAX).unwrap() + 1;
        fs::write(ev.join("big.txt"), "x".repeat(big)).unwrap();
        let refused = read(&mut h, &id, ev.join("big.txt"));
        assert!(
            matches!(&refused, Reply::Failed { reason } if reason.contains("open it instead")),
            "{refused:?}"
        );
        // A link out of the ticket's directory is refused by where it
        // leads.
        let outside = dir.path().join("outside.md");
        fs::write(&outside, "elsewhere").unwrap();
        std::os::unix::fs::symlink(&outside, ev.join("out.md")).unwrap();
        assert!(matches!(
            read(&mut h, &id, ev.join("out.md")),
            Reply::Failed { .. }
        ));
    }

    /// A close through the port: only the intent in the reply, the
    /// ticket `closing`; the runner's pass removes the tree and closes
    /// it; a second close refused with the reason.
    #[test]
    fn the_port_closes_a_ticket_and_refuses_a_second_close() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        // A pipeline that cuts its own trees, with the tree cut by hand:
        // stepping would need a Switchboard this test does not have.
        let text = PIPELINE.replace("root = \"/tmp/p\"", "repo = \"git@example.com:o/r.git\"");
        fs::write(h.runner.data.pipeline("P"), text).unwrap();
        let Reply::Taken(view) = h.handle(
            &Request::new(
                "1",
                Body::Take {
                    project: "P".into(),
                    issue: "7".into(),
                    base: Vec::new(),
                },
            ),
            1_000,
        ) else {
            panic!("taken")
        };
        let tree = dir.path().join("wt").join(&view.id);
        fs::create_dir_all(&tree).unwrap();
        let mut t = h.runner.load_ticket(&view.id).unwrap();
        t.tree = Some(tree.clone());
        h.runner.save_ticket(&mut t, 1_500).unwrap();
        let close = Body::Close {
            ticket: view.id.clone(),
            reason: Some("done elsewhere".into()),
            by: None,
        };
        let reply = h.handle(&Request::new("2", close.clone()), 2_000);
        let Reply::Ticket(closing) = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(
            (closing.state.as_str(), closing.reason.as_deref()),
            ("closing", Some("done elsewhere"))
        );
        assert!(tree.exists(), "the port leaves the rest to the runner");
        let mut t = h.runner.load_ticket(&view.id).unwrap();
        let mut ps = h.runner.load_project("P").unwrap();
        h.runner.finish_closing(&mut t, &mut ps, 2_500).unwrap();
        let closed = h.view(&h.runner.load_ticket(&view.id).unwrap());
        assert_eq!(
            (closed.state.as_str(), closed.reason.as_deref()),
            ("closed", Some("done elsewhere"))
        );
        assert!(closed.tree_removed && closed.trees_kept.is_none());
        assert!(!closed.closable && !closed.trees_retryable);
        assert!(!tree.exists());
        let again = h.handle(&Request::new("3", close), 3_000);
        assert!(
            matches!(&again, Reply::Failed { reason } if reason.contains("already closed")),
            "{again:?}"
        );
    }

    fn ask(h: &mut Handler, by: &str) -> Reply {
        h.handle(
            &Request::new(
                "a",
                Body::SupervisorAsk {
                    project: "P".into(),
                    text: "Where does #7 stand?".into(),
                    by: by.into(),
                    device: Some("dev-1".into()),
                },
            ),
            2_000,
        )
    }

    #[test]
    fn a_projects_view_lists_what_its_supervisor_decides() {
        let dir = tempfile::tempdir().unwrap();
        let h = handler(dir.path());
        let ps = h.runner.load_project("P").unwrap();
        let decides = || {
            project_view(&h.runner, &ps, std::iter::empty())
                .supervisor
                .map(|s| s.decides)
        };
        assert_eq!(decides(), None, "no supervisor");
        for (list, want) in [("[]", vec![]), ("[\"rerun\"]", vec!["rerun".to_owned()])] {
            let table = format!(
                "{PIPELINE}[supervisor]\nguidance = \"Keep it moving.\"\ndecides = {list}\n"
            );
            fs::write(h.runner.data.pipeline("P"), table).unwrap();
            assert_eq!(decides(), Some(Some(want)));
        }
    }

    #[test]
    fn an_ask_with_no_supervisor_is_refused_and_with_one_is_queued_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        take(&mut h);
        let refused = ask(&mut h, "mcp:laptop");
        assert!(
            matches!(&refused, Reply::Failed { reason } if reason.starts_with(dispatch_control::NO_SUPERVISOR)),
            "{refused:?}"
        );
        let mut ps = h.runner.load_project("P").unwrap();
        ps.supervisor.current = Some(crate::ticket::SupervisorRecord {
            session: "s-1".into(),
            seed_hash: "h".into(),
            created_ms: 1,
            model: None,
        });
        h.runner.save_project(&ps).unwrap();
        let not_agent = ask(&mut h, "supervisor");
        assert!(matches!(not_agent, Reply::Failed { .. }), "{not_agent:?}");
        let Reply::Ask(a) = ask(&mut h, "mcp:laptop") else {
            panic!("an ask")
        };
        assert!(a.id.starts_with("ask-") && a.id.len() == 16, "{}", a.id);
        assert_eq!((a.state.as_str(), a.by.as_str()), ("queued", "mcp:laptop"));
        // Saved before anything is typed: this test has no Switchboard.
        let saved = h.runner.load_project("P").unwrap().supervisor.asks;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].state, crate::ticket::AskState::Queued);
        let status = h.handle(
            &Request::new(
                "s",
                Body::SupervisorAskStatus {
                    project: "P".into(),
                    id: a.id.clone(),
                    device: Some("dev-1".into()),
                },
            ),
            3_000,
        );
        assert_eq!(status, Reply::Ask(a.clone()));
        assert_eq!(a.to.as_deref(), Some("s-1"));
        let other = h.handle(
            &Request::new(
                "s2",
                Body::SupervisorAskStatus {
                    project: "P".into(),
                    id: a.id.clone(),
                    device: Some("dev-2".into()),
                },
            ),
            3_000,
        );
        assert!(
            matches!(&other, Reply::Failed { reason } if reason.starts_with(dispatch_control::NO_SUCH_MESSAGE)),
            "{other:?}"
        );
        let Reply::Brief(b) = h.handle(
            &Request::new(
                "b",
                Body::Brief {
                    project: "P".into(),
                },
            ),
            3_000,
        ) else {
            panic!("a brief")
        };
        assert_eq!(b.asks.len(), 1);
        assert_eq!(b.supervisor_session.as_deref(), Some("s-1"));
        let text = crate::brief::render(&b);
        assert!(text.contains("owner messages not delivered yet:"), "{text}");
        assert!(
            text.contains(&format!("{} [queued] from mcp:laptop", a.id)),
            "{text}"
        );
        let withdraw = |h: &mut Handler, device: &str| {
            h.handle(
                &Request::new(
                    "w",
                    Body::SupervisorAskWithdraw {
                        project: "P".into(),
                        id: a.id.clone(),
                        device: device.into(),
                    },
                ),
                4_000,
            )
        };
        let refused = withdraw(&mut h, "dev-2");
        assert!(
            matches!(&refused, Reply::Failed { reason } if reason.starts_with(dispatch_control::NO_SUCH_MESSAGE)),
            "{refused:?}"
        );
        let Reply::Ask(w) = withdraw(&mut h, "dev-1") else {
            panic!("withdrawn")
        };
        assert_eq!(w.state, "withdrawn");
    }

    #[test]
    fn a_brief_reads_unknown_when_the_app_cannot_be_asked() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = dispatch_control::BriefView {
            supervisor: "supervisor: session s-1".into(),
            supervisor_session: Some("s-1".into()),
            ..Default::default()
        };
        let mut port = crate::port::SocketPort::new(&dir.path().join("no-app"));
        let unasked = b.clone();
        crate::brief::add_standing(&mut b, Some(&mut port));
        assert_eq!(b.supervisor, "supervisor: session s-1; unknown");
        // With no port to ask at all, the same word.
        let mut none = unasked;
        crate::brief::add_standing(&mut none, None);
        assert_eq!(none.supervisor, b.supervisor);
    }

    #[test]
    fn the_port_parks_a_ticket_as_the_agent_and_reports_like_the_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let t = take(&mut h);
        let reply = h.handle(
            &Request::new(
                "p",
                Body::Park {
                    ticket: t.id.clone(),
                    reason: Some("waits on a release".into()),
                    by: Some("mcp:laptop".into()),
                },
            ),
            2_000,
        );
        let Reply::Ticket(parked) = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(parked.state, "parking");
        let rec = h.runner.load_ticket(&t.id).unwrap();
        assert_eq!(rec.state_by.as_deref(), Some("mcp:laptop"));
        assert_eq!(h.runner.actor, None, "the runner's own actor is back");
        let Reply::Report(json) = h.handle(
            &Request::new(
                "r",
                Body::Report {
                    ticket: t.id.clone(),
                },
            ),
            3_000,
        ) else {
            panic!("a report")
        };
        let want = crate::brief::report_of(&h.runner, &rec, 3_000);
        assert_eq!(json, serde_json::to_value(&want).unwrap());
    }

    #[test]
    fn the_brief_renders_as_the_command_line_printed_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let t = take(&mut h);
        let b = crate::brief::build(&h.runner, "P", "dispatch decide", 5_000).unwrap();
        let handoff = h.runner.data.supervisor_dir("P").join("handoff.md");
        assert_eq!(b.events.len(), 1);
        let want = format!(
            "supervisor: none (no [supervisor] table in pipelines/P.toml)\n{}\n\
             0 of 1 slots in use\n\n\
             tickets:\n  {id} #7 Seven · stage investigate · active\n\n\
             waiting on you:\n  nothing\n\n\
             last events:\n  {}\n  follow from seq 1\n\n\
             subscriptions (the runner types these into your pane when you are idle):\n  \
             {id} from seq 1: 0 undelivered\n\n\
             open worktrees:\n  none\n\n\
             hand-off ({}):\n(no hand-off yet)",
            b.build,
            b.events[0],
            handoff.display(),
            id = t.id,
        );
        assert_eq!(crate::brief::render(&b), want);
        assert!(b.events[0].ends_with("investigate  taken  #7 Seven"));
    }

    fn take(h: &mut Handler) -> TicketView {
        let reply = h.handle(
            &Request::new(
                "t",
                Body::Take {
                    project: "P".into(),
                    issue: "7".into(),
                    base: Vec::new(),
                },
            ),
            1_000,
        );
        let Reply::Taken(t) = reply else {
            panic!("{reply:?}")
        };
        t
    }

    fn event(seq: u64, ticket: &str, kind: events::Kind, text: &str) -> events::Event {
        events::Event {
            v: events::EVENT_VERSION,
            seq,
            at_ms: seq * 1_000,
            ticket: ticket.into(),
            project: "P".into(),
            stage: "investigate".into(),
            kind,
            text: text.into(),
            attempt: Some(("investigate".into(), 1)),
            decision: None,
            head: None,
            url: None,
            voids: Vec::new(),
            by: None,
            conflicts: None,
            actor: None,
        }
    }

    #[test]
    fn the_port_reads_a_tickets_events_after_a_cursor_without_the_withdrawn() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let log = events::log_path(&h.runner.data);
        let mut batch = [
            event(0, "t1", events::Kind::AttemptStarted, "started"),
            event(0, "t2", events::Kind::AttemptStarted, "other ticket"),
            event(0, "t1", events::Kind::AttemptEnded, "ended"),
        ];
        events::append(&log, &mut batch).unwrap();
        events::append_void(&log, &batch[2], vec![batch[2].seq], "disk full").unwrap();
        let ask = |h: &mut Handler, since: u64| {
            let body = Body::Events {
                ticket: "t1".into(),
                since,
            };
            match h.handle(&Request::new("e", body), 9_000) {
                Reply::Events(v) => v,
                other => panic!("{other:?}"),
            }
        };
        let v = ask(&mut h, 0);
        assert_eq!(
            v.events
                .iter()
                .map(|e| (e.seq, e.kind.as_str(), e.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "attempt-started", "started")]
        );
        assert_eq!(v.events[0].attempt, Some(("investigate".into(), 1)));
        assert_eq!((v.last, v.withdrawn), (4, vec![3]));
        let again = ask(&mut h, v.last);
        assert!(again.events.is_empty() && again.withdrawn.is_empty());
        assert_eq!(again.last, 4);
    }

    #[test]
    fn the_paths_list_a_per_lane_plan_once_per_lane() {
        let text = PIPELINE.replace(
            "[operators.a]",
            "[[lanes]]\nname = \"docs\"\npath = \"docs\"\n[operators.a]",
        ) + "[[stages]]\nname = \"outline\"\noperator = \"a\"\ncontext = \"root\"\nwrites = [\"plan\"]\nprompt = \"go {plan}\"\n[[stages]]\nname = \"plan\"\noperator = \"a\"\ncontext = \"each\"\nwrites = [\"plan\"]\nprompt = \"go {plan}\"\n";
        let p = Pipeline::parse(&text).unwrap();
        let attempt = |stage: &str, n: u32, ctx: &str, path: &str| {
            crate::scheduler::new_attempt(
                stage,
                n,
                ctx,
                AttemptKind::Agent,
                AttemptState::Complete,
                std::collections::BTreeMap::from([("plan".to_owned(), PathBuf::from(path))]),
                0,
            )
        };
        let mut t = crate::ticket::blank();
        t.attempts.push(attempt("outline", 1, "root", "/plan.md"));
        let paths = ticket_paths(&t, Some(&p));
        assert_eq!(
            paths.plan_files,
            [LaneFile {
                lane: None,
                stage: "outline".into(),
                path: "/plan.md".into(),
                ..LaneFile::default()
            }]
        );
        assert_eq!(paths.plan, Some(PathBuf::from("/plan.md")));
        for lane in ["repo", "docs"] {
            t.lanes.push(crate::ticket::chosen_lane(lane));
        }
        t.attempts.push(attempt("plan", 1, "repo", "/repo.md"));
        t.attempts.push(attempt("plan", 1, "docs", "/docs.md"));
        let paths = ticket_paths(&t, Some(&p));
        let file = |lane: &str, path: &str| LaneFile {
            lane: Some(lane.into()),
            stage: "plan".into(),
            path: path.into(),
            ..LaneFile::default()
        };
        assert_eq!(
            paths.plan_files,
            [file("repo", "/repo.md"), file("docs", "/docs.md")]
        );
        // The single field is the newest plan, as older clients read it.
        assert_eq!(paths.plan, Some(PathBuf::from("/docs.md")));
        assert!(paths.notes_files.is_empty());
    }

    #[test]
    fn the_paths_name_an_open_review_copy_with_its_round() {
        let dir = tempfile::tempdir().unwrap();
        let p = Pipeline::parse(PIPELINE).unwrap();
        let copy = dir.path().join("review/1/plan.md");
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        let attempt = |stage: &str, kind: AttemptKind, state: AttemptState, path: &Path| {
            crate::scheduler::new_attempt(
                stage,
                1,
                "root",
                kind,
                state,
                std::collections::BTreeMap::from([("plan".to_owned(), path.to_path_buf())]),
                0,
            )
        };
        let mut t = crate::ticket::blank();
        t.attempts.push(attempt(
            "plan",
            AttemptKind::Agent,
            AttemptState::Complete,
            Path::new("/plan/1/plan.md"),
        ));
        let paths = ticket_paths(&t, Some(&p));
        assert_eq!(paths.plan, Some(PathBuf::from("/plan/1/plan.md")));
        assert_eq!(paths.plan_stage.as_deref(), Some("plan"));
        assert!(!paths.plan_reviewed && !paths.plan_reviewing);
        assert_eq!(paths.plan_round, None);

        t.attempts.push(attempt(
            "review-plan",
            AttemptKind::Workflow,
            AttemptState::Running,
            &copy,
        ));
        // Round 1 before the reviewer writes its first file.
        let paths = ticket_paths(&t, Some(&p));
        assert_eq!(paths.plan, Some(copy.clone()));
        assert_eq!(
            paths.plan_files,
            [LaneFile {
                lane: None,
                stage: "review-plan".into(),
                path: copy.clone(),
                reviewing: true,
                round: None,
            }]
        );
        assert_eq!(paths.plan_stage.as_deref(), Some("review-plan"));
        assert!(paths.plan_reviewed && paths.plan_reviewing);
        assert_eq!(paths.plan_round, None);

        fs::write(crate::report::round_file(&copy, 1), "x").unwrap();
        assert_eq!(ticket_paths(&t, Some(&p)).plan_round, Some(1));
        // A round from the app's box writes no file; its revision counts.
        t.attempts[1].revisions.push(crate::ticket::Revision {
            round: 2,
            by: "you".into(),
            at_ms: 5,
        });
        let paths = ticket_paths(&t, Some(&p));
        assert_eq!(paths.plan_round, Some(2));
        assert_eq!(paths.plan_files[0].round, Some(2));

        t.attempts[1].revisions.clear();
        fs::remove_file(crate::report::round_file(&copy, 1)).unwrap();
        t.attempts[1].state = AttemptState::Complete;
        let paths = ticket_paths(&t, Some(&p));
        assert!(paths.plan_reviewed && !paths.plan_reviewing);
        assert_eq!(paths.plan_round, None);
    }

    /// A failed review the owner revised is the plan shown, with its
    /// rounds, until its rerun opens; the rerun names where it came from.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn the_paths_name_a_revised_failed_copy_and_the_rerun_that_carries_it() {
        use crate::ticket::Revision;
        let dir = tempfile::tempdir().unwrap();
        let p = Pipeline::parse(PIPELINE).unwrap();
        let failed = dir.path().join("review/1/plan.md");
        let rerun = dir.path().join("review/2/plan.md");
        for copy in [&failed, &rerun] {
            fs::create_dir_all(copy.parent().unwrap()).unwrap();
            fs::write(copy, "plan").unwrap();
        }
        let attempt = |stage: &str, n: u32, kind: AttemptKind, state: AttemptState, path: &Path| {
            crate::scheduler::new_attempt(
                stage,
                n,
                "root",
                kind,
                state,
                std::collections::BTreeMap::from([("plan".to_owned(), path.to_path_buf())]),
                0,
            )
        };
        let mut t = crate::ticket::blank();
        t.attempts.push(attempt(
            "plan",
            1,
            AttemptKind::Agent,
            AttemptState::Complete,
            Path::new("/plan/1/plan.md"),
        ));
        let review = attempt(
            "review-plan",
            1,
            AttemptKind::Workflow,
            AttemptState::Failed {
                reason: "review run gone: the app logged starting run r-1 and no longer has \
                         it (the run or its project was removed, or the workspace was loaded \
                         from an older file)"
                    .into(),
            },
            &failed,
        );
        t.attempts.push(review);
        fs::write(crate::report::round_file(&failed, 1), "feedback").unwrap();
        fs::write(crate::report::round_file(&failed, 2), "objection").unwrap();
        // No `revise` recorded: the plan stage's file.
        let paths = ticket_paths(&t, Some(&p));
        assert_eq!(paths.plan, Some(PathBuf::from("/plan/1/plan.md")));
        assert_eq!(paths.plan_revised, None);
        t.attempts.last_mut().unwrap().revisions.push(Revision {
            round: 2,
            by: "you".into(),
            at_ms: 5,
        });
        let paths = ticket_paths(&t, Some(&p));
        assert_eq!(paths.plan, Some(failed.clone()));
        assert!(paths.plan_reviewed && !paths.plan_reviewing);
        assert_eq!(
            paths.plan_revised,
            Some(PlanRevision {
                attempt: 1,
                by: "you".into(),
                path: failed.clone(),
            })
        );
        assert_eq!(
            paths.plan_rounds.iter().map(|r| r.n).collect::<Vec<_>>(),
            [1, 2]
        );
        // The rerun opens with the owner's round, carried from attempt 1.
        let mut second = attempt(
            "review-plan",
            2,
            AttemptKind::Workflow,
            AttemptState::Running,
            &rerun,
        );
        second.carried_from = Some(("review-plan".into(), 1));
        second.revisions.push(Revision {
            round: 1,
            by: "you".into(),
            at_ms: 6,
        });
        t.attempts.push(second);
        fs::write(crate::report::round_file(&rerun, 1), "objection").unwrap();
        let paths = ticket_paths(&t, Some(&p));
        assert_eq!(paths.plan, Some(rerun.clone()));
        assert!(paths.plan_reviewing);
        assert_eq!(
            paths.plan_revised.map(|r| (r.attempt, r.path)),
            Some((1, failed))
        );
        assert_eq!(
            paths
                .plan_rounds
                .iter()
                .map(|r| (r.n, r.by.clone()))
                .collect::<Vec<_>>(),
            [(1, Some("you".into()))]
        );
    }

    #[test]
    fn a_lanes_open_review_copy_stands_in_for_that_lane_only() {
        let text = PIPELINE.replace(
            "[operators.a]",
            "[[lanes]]\nname = \"docs\"\npath = \"docs\"\n[operators.a]",
        ) + "[[stages]]\nname = \"plan\"\noperator = \"a\"\ncontext = \"each\"\nwrites = [\"plan\"]\nprompt = \"go {plan}\"\n[[stages]]\nname = \"review-plan\"\noperator = \"a\"\ncontext = \"each\"\nwrites = [\"plan\"]\nprompt = \"go {plan}\"\n";
        let p = Pipeline::parse(&text).unwrap();
        let attempt =
            |stage: &str, ctx: &str, kind: AttemptKind, state: AttemptState, path: &str| {
                crate::scheduler::new_attempt(
                    stage,
                    1,
                    ctx,
                    kind,
                    state,
                    std::collections::BTreeMap::from([("plan".to_owned(), PathBuf::from(path))]),
                    0,
                )
            };
        let mut t = crate::ticket::blank();
        for lane in ["repo", "docs"] {
            t.lanes.push(crate::ticket::chosen_lane(lane));
        }
        for lane in ["repo", "docs"] {
            t.attempts.push(attempt(
                "plan",
                lane,
                AttemptKind::Agent,
                AttemptState::Complete,
                &format!("/plan/1/{lane}/plan.md"),
            ));
        }
        t.attempts.push(attempt(
            "review-plan",
            "repo",
            AttemptKind::Workflow,
            AttemptState::Running,
            "/review/1/repo/plan.md",
        ));
        let file = |lane: &str, stage: &str, path: &str, reviewing: bool| LaneFile {
            lane: Some(lane.into()),
            stage: stage.into(),
            path: path.into(),
            reviewing,
            round: None,
        };
        assert_eq!(
            ticket_paths(&t, Some(&p)).plan_files,
            [
                file("repo", "review-plan", "/review/1/repo/plan.md", true),
                file("docs", "plan", "/plan/1/docs/plan.md", false),
            ]
        );
        // A later lane's finished review leaves the open one marked in
        // its own lane, whatever the newest attempt says.
        t.attempts.push(attempt(
            "review-plan",
            "docs",
            AttemptKind::Workflow,
            AttemptState::Complete,
            "/review/1/docs/plan.md",
        ));
        let paths = ticket_paths(&t, Some(&p));
        assert!(!paths.plan_reviewing);
        assert_eq!(
            paths.plan_files,
            [
                file("repo", "review-plan", "/review/1/repo/plan.md", true),
                file("docs", "review-plan", "/review/1/docs/plan.md", false),
            ]
        );
        // A lane's reader is still handed only a complete plan.
        assert_eq!(
            crate::scheduler::lane_plans(&t, &p, None)
                .into_iter()
                .map(|(_, plan)| plan.clone())
                .collect::<Vec<_>>(),
            [
                PathBuf::from("/plan/1/repo/plan.md"),
                PathBuf::from("/review/1/docs/plan.md"),
            ]
        );
    }

    #[test]
    fn a_single_ticket_names_its_plan_rounds_and_its_lanes_clone() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let view = take(&mut h);
        let tdir = h.runner.data.ticket_dir(&view.id);
        fs::create_dir_all(&tdir).unwrap();
        let plan = tdir.join("plan.md");
        for f in [
            "plan.md",
            "plan.feedback-1.md",
            "plan.response-1.md",
            "plan.feedback-2.md",
        ] {
            fs::write(tdir.join(f), "x").unwrap();
        }
        let mut t = h.runner.load_ticket(&view.id).unwrap();
        t.attempts.push(crate::scheduler::new_attempt(
            "review-plan",
            1,
            "root",
            AttemptKind::Workflow,
            AttemptState::Complete,
            [("plan".to_owned(), plan)].into(),
            1_100,
        ));
        t.lanes.push(crate::ticket::LaneRecord {
            name: "repo".into(),
            worktree: dir.path().join("wt"),
            branch: "dispatch/7-seven".into(),
            project: None,
            chosen: true,
            setup_done: true,
            base_sha: Some("base0000".into()),
            refreshed: None,
            pushed: None,
            conflict: None,
            removed: true,
        });
        t.decisions.push(Decision {
            id: "d1".into(),
            stage: "investigate".into(),
            name: "finalize".into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: "Finalize it?".into(),
            options: vec!["finalize".into()],
            recommendation: None,
            attempt: None,
            state: DecisionState::Answered {
                answer: "finalize".into(),
                note: None,
                by: "user".into(),
                at_ms: 1_234,
                acted: false,
            },
            made_ms: 1_200,
            refusals: Vec::new(),
        });
        h.runner.save_ticket(&mut t, 1_500).unwrap();
        let reply = h.handle(&Request::new("1", Body::Ticket { id: view.id }), 2_000);
        let Reply::Ticket(t) = reply else {
            panic!("{reply:?}")
        };
        let rounds: Vec<_> = t
            .paths
            .plan_rounds
            .iter()
            .map(|r| (r.n, r.feedback.clone(), r.response.clone()))
            .collect();
        assert_eq!(
            rounds,
            vec![
                (
                    1,
                    tdir.join("plan.feedback-1.md"),
                    Some(tdir.join("plan.response-1.md"))
                ),
                (2, tdir.join("plan.feedback-2.md"), None),
            ]
        );
        assert_eq!(t.lanes[0].clone, Some(h.runner.data.repo_dir("P")));
        assert_eq!(
            (
                t.decisions[0].answered_by.as_deref(),
                t.decisions[0].answered_ms
            ),
            (Some("user"), Some(1_234))
        );
        let Reply::Status(status) = h.handle(&Request::new("2", Body::Status), 3_000) else {
            panic!("a status")
        };
        assert_eq!(
            status.tickets[0].lanes[0].clone, None,
            "a status reads no pipeline paths"
        );
    }

    /// A round with no file (from the app's notes box) is skipped and
    /// keeps its number; the owner's round names who sent it.
    #[test]
    fn plan_rounds_skip_a_missing_round_and_name_the_owners() {
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join("plan.md");
        for f in [
            "plan.md",
            "plan.feedback-1.md",
            "plan.feedback-3.md",
            "plan.response-3.md",
            "plan.feedback-4.md",
        ] {
            fs::write(dir.path().join(f), "x").unwrap();
        }
        let mut a = crate::scheduler::new_attempt(
            "review-plan",
            1,
            "root",
            AttemptKind::Workflow,
            AttemptState::Complete,
            [("plan".to_owned(), plan)].into(),
            1_100,
        );
        a.revisions.push(crate::ticket::Revision {
            round: 3,
            by: "supervisor".into(),
            at_ms: 1_200,
        });
        let rounds = plan_rounds(&a);
        let seen: Vec<_> = rounds
            .iter()
            .map(|r| (r.n, r.response.is_some(), r.by.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [
                (1, false, None),
                (3, true, Some("supervisor")),
                (4, false, None)
            ]
        );
    }

    /// A ticket taken through the port, waiting on decision `d1`, a
    /// gate's question at the last stage, `investigate`.
    fn waiting_on_a_gate(h: &mut Handler) -> String {
        let Reply::Taken(t) = h.handle(
            &Request::new(
                "1",
                Body::Take {
                    project: "P".into(),
                    issue: "#7".into(),
                    base: Vec::new(),
                },
            ),
            1_000,
        ) else {
            panic!("taken")
        };
        let mut ticket = h.runner.load_ticket(&t.id).unwrap();
        ticket.decisions.push(Decision {
            id: "d1".into(),
            stage: "investigate".into(),
            name: "inspect".into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: "Go?".into(),
            options: vec!["proceed".into(), "rerun".into(), "park".into()],
            recommendation: None,
            attempt: None,
            state: DecisionState::Pending,
            made_ms: 1_000,
            refusals: Vec::new(),
        });
        h.runner.save_ticket(&mut ticket, 1_000).unwrap();
        t.id
    }

    fn decide(h: &mut Handler, ticket: &str, answer: &str, note: Option<&str>) -> Reply {
        h.handle(
            &Request::new(
                "2",
                Body::Decide {
                    ticket: ticket.to_owned(),
                    decision: "d1".into(),
                    answer: answer.into(),
                    note: note.map(str::to_owned),
                    by: None,
                },
            ),
            2_000,
        )
    }

    #[test]
    fn a_note_no_agent_reads_is_refused_and_the_decision_still_waits() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let id = waiting_on_a_gate(&mut h);
        let Reply::Ticket(view) =
            h.handle(&Request::new("t", Body::Ticket { id: id.clone() }), 1_500)
        else {
            panic!("ticket")
        };
        let routes = &view.decisions[0].note_routes;
        assert_eq!(
            routes.iter().map(|r| r.answer.as_str()).collect::<Vec<_>>(),
            ["proceed", "rerun", "park"]
        );
        assert!(routes[0].refusal.is_some(), "{routes:?}");
        assert_eq!(
            routes[2].clause().as_deref(),
            Some("no agent reads this note")
        );
        let refused = decide(&mut h, &id, "proceed", Some("also add X"));
        assert!(
            matches!(&refused, Reply::Failed { reason }
                if reason.contains("no stage after `investigate` reads this note")
                    && reason.contains("`rerun --note` instead (sends it back to `investigate`)")),
            "{refused:?}"
        );
        assert!(h.runner.load_ticket(&id).unwrap().decisions[0].pending());
        // A blank note is no note. An answered decision is never shown
        // as refused, whatever today's rules would say of a note on it:
        // it carries no route at all.
        let Reply::Decided(d) = decide(&mut h, &id, "proceed", Some("  ")) else {
            panic!("a blank note is accepted")
        };
        assert!(d.note_routes.is_empty(), "{:?}", d.note_routes);
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let id = waiting_on_a_gate(&mut h);
        let Reply::Decided(d) = decide(&mut h, &id, "park", Some("not now")) else {
            panic!("a note on park is accepted")
        };
        assert_eq!(d.note_routes.len(), 1);
        assert_eq!(
            d.note_routes[0].clause().as_deref(),
            Some("no agent reads this note")
        );
    }

    /// `accept` at a review question says in its route that it takes no
    /// note, and refuses one; a ticket that already holds such a note
    /// keeps it and claims no route for it.
    #[test]
    fn a_note_on_a_reviews_accept_is_refused_and_an_old_one_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = handler(dir.path());
        let id = waiting_on_a_gate(&mut h);
        let mut t = h.runner.load_ticket(&id).unwrap();
        t.decisions[0].name = "review-code".into();
        t.decisions[0].options = vec!["fix".into(), "accept".into(), "park".into()];
        h.runner.save_ticket(&mut t, 1_100).unwrap();
        let shown = |h: &mut Handler| {
            let Reply::Ticket(view) =
                h.handle(&Request::new("t", Body::Ticket { id: id.clone() }), 1_500)
            else {
                panic!("ticket")
            };
            view.decisions[0].clone()
        };
        let routes = shown(&mut h).note_routes;
        assert_eq!(routes[0].answer, "fix");
        assert!(routes[0].refusal.is_none(), "{routes:?}");
        assert_eq!(routes[1].answer, "accept");
        let why = routes[1].refusal.clone().expect("accept takes no note");
        assert!(why.contains("accept without one, or answer `fix`"), "{why}");
        let refused = decide(&mut h, &id, "accept", Some("take points 1 and 3"));
        assert!(
            matches!(&refused, Reply::Failed { reason } if reason.contains(&why)),
            "{refused:?}"
        );
        let mut t = h.runner.load_ticket(&id).unwrap();
        assert!(t.decisions[0].pending());
        assert!(t.decisions[0].refusals.is_empty());

        t.decisions[0].state = DecisionState::Answered {
            answer: "accept".into(),
            note: Some("take points 1 and 3".into()),
            by: "you".into(),
            at_ms: 1_600,
            acted: true,
        };
        h.runner.save_ticket(&mut t, 1_600).unwrap();
        let old = shown(&mut h);
        assert!(old.note_routes.is_empty(), "{:?}", old.note_routes);
        assert!(
            serde_json::to_string(&old)
                .unwrap()
                .contains("take points 1 and 3"),
            "{old:?}"
        );
    }

    #[test]
    fn only_revise_on_finalize_needs_a_note() {
        let decision = |name: &str, options: &[&str]| Decision {
            id: "d1".into(),
            stage: "review-plan".into(),
            name: name.into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: "?".into(),
            options: options.iter().map(|o| (*o).to_owned()).collect(),
            recommendation: None,
            attempt: None,
            state: DecisionState::Pending,
            made_ms: 0,
            refusals: Vec::new(),
        };
        let t = crate::ticket::blank();
        let view = decision_view(
            &t,
            None,
            &decision("finalize", &["finalize", "revise", "park"]),
        );
        assert_eq!(view.needs_note, ["revise"]);
        let view = decision_view(
            &t,
            None,
            &decision("inspect", &["proceed", "rerun", "park"]),
        );
        assert!(view.needs_note.is_empty());
    }

    #[test]
    fn a_decision_names_its_attempts_head_when_there_is_one() {
        use crate::scheduler::new_attempt;
        use crate::ticket::{AttemptKind, AttemptState};
        let mut t = crate::ticket::blank();
        let mut done = new_attempt(
            "plan",
            1,
            "root",
            AttemptKind::Agent,
            AttemptState::Running,
            std::collections::BTreeMap::new(),
            0,
        );
        done.head = Some("1a2b3c4d5e6f7a8b".into());
        let open = new_attempt(
            "plan",
            2,
            "root",
            AttemptKind::Agent,
            AttemptState::Running,
            std::collections::BTreeMap::new(),
            0,
        );
        t.attempts = vec![done, open];
        let decision = |attempt: Option<(&str, u32)>| Decision {
            id: "d1".into(),
            stage: "plan".into(),
            name: "inspect".into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: "?".into(),
            options: vec!["proceed".into()],
            recommendation: None,
            attempt: attempt.map(|(s, n)| (s.to_owned(), n)),
            state: DecisionState::Pending,
            made_ms: 0,
            refusals: Vec::new(),
        };
        let head = |attempt| decision_view(&t, None, &decision(attempt)).head;
        assert_eq!(head(Some(("plan", 1))).as_deref(), Some("1a2b3c4d5e6f7a8b"));
        assert_eq!(head(Some(("plan", 2))), None);
        assert_eq!(head(Some(("plan", 9))), None);
        assert_eq!(head(None), None);
    }

    #[test]
    fn an_acted_fix_answer_reads_the_round_it_scoped() {
        use crate::scheduler::new_attempt;
        use crate::ticket::{AttemptKind, AttemptState, ReviewRound, RoundState};
        let round = |n: u32, started_ms: u64, open_points: u32, note: Option<&str>| ReviewRound {
            n,
            base: "base0000".into(),
            head: format!("head000{n}"),
            reviewers: vec![],
            state: RoundState::Fixed,
            feedback: None,
            open_points,
            fix_authorised: note.is_some(),
            implementer: None,
            response: None,
            head_after: None,
            stop_at_ms: None,
            polls_since_stop: 0,
            settle: None,
            dirty_polls: 0,
            dirty_since_ms: None,
            nudges: Vec::new(),
            fix_note: note.map(str::to_owned),
            out_of_scope: Vec::new(),
            started_ms,
            ended_ms: None,
        };
        let mut t = crate::ticket::blank();
        let mut a = new_attempt(
            "review-code",
            1,
            "root",
            AttemptKind::Review,
            AttemptState::Running,
            std::collections::BTreeMap::new(),
            0,
        );
        a.rounds = vec![
            round(1, 10, 5, Some("take points 1 and 3")),
            round(2, 30, 4, None),
        ];
        a.rounds[1].state = RoundState::Findings;
        t.attempts = vec![a];
        let answered = |note: &str, at_ms: u64| Decision {
            id: "d1".into(),
            stage: "review-code".into(),
            name: "review-code".into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: "?".into(),
            options: vec!["fix".into(), "accept".into()],
            recommendation: None,
            attempt: Some(("review-code".into(), 1)),
            state: DecisionState::Answered {
                answer: "fix".into(),
                note: Some(note.into()),
                by: "you".into(),
                at_ms,
                acted: true,
            },
            made_ms: 0,
            refusals: Vec::new(),
        };
        let view = decision_view(&t, None, &answered("take points 1 and 3", 20));
        assert_eq!(
            view.fix_selection.as_deref(),
            Some("fix note selects points 1, 3 of 5")
        );
        // The round that was last when it was answered took no note: the
        // runner ignored the answer, so nothing was selected.
        let view = decision_view(&t, None, &answered("take point 2", 40));
        assert_eq!(view.fix_selection, None);
        // The round view says it too, from the note the round took.
        let rounds = round_views(&t, &t.attempts[0]);
        assert_eq!(rounds[0].fix_note.as_deref(), Some("take points 1 and 3"));
        assert_eq!(
            rounds[0].fix_selection.as_deref(),
            Some("fix note selects points 1, 3 of 5")
        );
        assert_eq!(rounds[1].fix_selection, None);
    }

    #[test]
    fn the_socket_answers_a_client_and_leaves_no_file_behind() {
        let dir = std::env::temp_dir().join(format!("dsv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let h = handler(&dir);
        let data = DataDir::new(h.runner.data.root.clone());
        let server = Server::bind(&data, h).unwrap();
        let mut client = Client::connect(server.path()).unwrap();
        let reply = client.call(&Request::new("s", Body::Status)).unwrap();
        assert!(matches!(reply, Reply::Status(_)), "{reply:?}");
        let path = server.path().to_path_buf();
        drop(server);
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
