//! Workflow runs: the plan review loop as a state machine over records.
//! A run launches its reviewer, clones its planner, and then only ever
//! waits for a file, prompts an agent, or stops. Nothing here retries.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::core::action::{AppAction, AppCore, Clock, Effect, Out, View};
use crate::core::model::{
    Activity, AgentKind, CardLayout, DISPATCH_WORKFLOW_PREFIX, DispatchRole, HandoffMode, Launch,
    OwnerNotes, RecordId, ResumeHandle, Round, RunState, SessionKind, SessionRecord, Settings,
    Verdict, WorkflowDefinition, WorkflowId, WorkflowRun,
};
use crate::core::sessions::{next_order, without_remote_control};
use crate::ports::host::Liveness;
use crate::ports::round_files::{FileStamp, Probed};

/// Probes in a row that must find the file unchanged before it counts
/// as written. The poll is once a second.
pub const SETTLE_PROBES: u8 = 3;
/// A waiting round's agent that has printed nothing for this long is
/// most likely at an approval prompt: the run is marked stalled and the
/// user told once.
pub const STALL_AFTER: Duration = Duration::from_secs(120);
/// How long a Claude Code agent must have read idle after its Stop,
/// with its round file still missing, before the run fails. Claude Code
/// can end a turn with background work that writes later, so a Stop
/// alone is not enough. Dispatch's `STOP_IDLE_POLLS` is the same wait
/// for a stage agent.
pub const STOP_GRACE: Duration = Duration::from_secs(30);
/// How long a Claude Code agent's ask may go without a prompt starting
/// a turn before the run fails: a dialog in the pane can swallow the
/// prompt, and nothing else would ever end the wait. It covers launch
/// time and the hook's 5 s timeout, not a turn.
pub const LOST_PROMPT_AFTER: Duration = Duration::from_secs(180);

/// How long a run's awaited file has looked the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub run: WorkflowId,
    pub stamp: FileStamp,
    pub streak: u8,
}

/// Whose words a workflow sends into an agent. Only the owner answers a
/// question the agent asked, so the workflow's own prompts are marked
/// relayed and leave the ask on the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Voice {
    /// A round prompt, a respond after a Changes verdict, a Continue
    /// re-prompt or the hand-off `/compact`.
    Machinery,
    /// The owner's feedback, objection or first round, passed through.
    Owner,
}

/// Where a round's copies go: `<data dir>/workflows/<run>/round-<n>/`.
#[must_use]
pub fn snapshot_dir(data_dir: &Path, run: WorkflowId, n: u32) -> PathBuf {
    data_dir
        .join("workflows")
        .join(run.0.to_string())
        .join(format!("round-{n}"))
}

/// Drops every `Dispatch: ` definition no unfinished run names, except
/// `keep`. Dispatch installs one per reviewer version and never deletes
/// any, so without this the list only grows.
pub(super) fn prune_dispatch(settings: &mut Settings, live: &HashSet<String>, keep: Option<&str>) {
    settings.workflows.retain(|d| {
        !d.name.starts_with(DISPATCH_WORKFLOW_PREFIX)
            || live.contains(&d.name)
            || keep == Some(d.name.as_str())
    });
}

fn round_count(run: &WorkflowRun) -> u32 {
    u32::try_from(run.rounds.len()).unwrap_or(u32::MAX)
}

/// Whether the reviewer was asked for a round before round `n`: every
/// round that is not the owner's is one it wrote.
fn reviewer_asked_before(run: &WorkflowRun, n: u32) -> bool {
    run.rounds
        .iter()
        .any(|r| r.n < n && r.user_feedback.is_none())
}

/// Round file names beside the plan: `<stem>.feedback-<n>.md` and
/// `<stem>.response-<n>.md`.
#[must_use]
pub fn round_paths(plan: &Path, n: u32) -> (PathBuf, PathBuf) {
    let stem = plan_stem(plan);
    let dir = plan.parent().unwrap_or_else(|| Path::new("/"));
    (
        dir.join(format!("{stem}.feedback-{n}.md")),
        dir.join(format!("{stem}.response-{n}.md")),
    )
}

/// The plan's file name without its extension, which names the round
/// files and the reviewer.
fn plan_stem(plan: &Path) -> &str {
    plan.file_stem().and_then(|s| s.to_str()).unwrap_or("plan")
}

/// Round `n` with nothing in it yet, its files beside the plan.
fn fresh_round(plan: &Path, n: u32) -> Round {
    let (feedback, response) = round_paths(plan, n);
    Round {
        n,
        feedback,
        response,
        verdict: None,
        user_feedback: None,
        responded: false,
        snapshot: false,
        feedback_asked: None,
        response_asked: None,
        objection: false,
    }
}

impl Round {
    /// When the agent `state` waits on was last asked for this round's
    /// file.
    fn asked(&self, state: &RunState) -> Option<SystemTime> {
        match state {
            RunState::AwaitingFeedback => self.feedback_asked,
            RunState::AwaitingResponse => self.response_asked,
            _ => None,
        }
    }

    /// Record that the agent `state` waits on was asked at `at`.
    fn set_asked(&mut self, state: &RunState, at: SystemTime) {
        match state {
            RunState::AwaitingFeedback => self.feedback_asked = Some(at),
            RunState::AwaitingResponse => self.response_asked = Some(at),
            _ => {}
        }
    }
}

/// When the run's awaited agent was asked for the current round's file.
fn asked_at(run: &WorkflowRun) -> Option<SystemTime> {
    run.current()?.asked(&run.state)
}

/// The planner's prompt for `round`: the user's own feedback is sent in
/// it, the reviewer's is a file to read.
fn respond_prompt(def: &WorkflowDefinition, round: &Round, plan: &Path, cap: u32) -> String {
    match &round.user_feedback {
        Some(text) => def
            .render(&def.respond_to_user, round, plan, cap)
            .replace("{text}", text),
        None => def.render(&def.respond, round, plan, cap),
    }
}

/// A reviewer's prompt: `template` rendered, then the owner's notes the
/// run carries for it (`first` when the template is `review_first`,
/// `round` otherwise). Appended after rendering, so braces in a note stay as typed.
fn reviewer_prompt(
    run: &WorkflowRun,
    def: &WorkflowDefinition,
    first: bool,
    template: &str,
    round: &Round,
    cap: u32,
) -> String {
    let mut prompt = def.render(template, round, &run.plan, cap);
    if let Some(notes) = &run.owner_notes {
        let text = if first { &notes.first } else { &notes.round };
        prompt.push_str("\n\n");
        prompt.push_str(text);
    }
    prompt
}

/// What the planner's prompt for a reviewer's round adds on a run that
/// gave the reviewer the owner's notes: a held round's file may open
/// with the no-feedback line and still ask for changes.
const NOT_DONE_SENTENCE: &str = "Any point marked `not done` under `## Owner's notes` in that file is one to answer, whatever its first line says.";

/// The planner's prompt for a reviewer's round on `run`.
fn planner_prompt(run: &WorkflowRun, def: &WorkflowDefinition, round: &Round) -> String {
    let mut prompt = respond_prompt(def, round, &run.plan, run.cap);
    if run.owner_notes.is_some() && round.user_feedback.is_none() {
        prompt.push_str("\n\n");
        prompt.push_str(NOT_DONE_SENTENCE);
    }
    prompt
}

/// The word a round goes by in the rounds list: who is at work on it,
/// or what came of it.
#[must_use]
pub fn round_status(run: &WorkflowRun, round: &Round) -> &'static str {
    let at_work = run.current().map(|r| r.n) == Some(round.n) && run.awaiting().is_some();
    match (round.user_feedback.is_some(), round.verdict, &run.state) {
        (_, _, RunState::AwaitingResponse) if at_work => "answering",
        (true, _, _) if round.objection => "owner's objection",
        (true, _, _) => "your feedback",
        (false, Some(Verdict::Nothing), _) => "nothing further",
        (false, Some(Verdict::Changes), _) if round.responded => "answered",
        (false, Some(Verdict::Changes), _) => "changes asked",
        (false, None, RunState::Starting) => "starting",
        (false, None, _) => "reviewing",
    }
}

impl AppCore {
    /// The workflows' transitions, split out of `dispatch` for length.
    pub(super) fn workflow_action(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        // Each of these prompts an agent, or sets the run waiting on one.
        let prompts = matches!(
            action,
            AppAction::ContinueWorkflow(_)
                | AppAction::RaiseWorkflowCap { .. }
                | AppAction::HandOffWorkflow { .. }
                | AppAction::UserFeedback { .. }
                | AppAction::ObjectWorkflow { .. }
        );
        if prompts
            && self.host_restarting()
            && let Some(text) = self.host_unavailable("continue", "a review")
        {
            self.error(text);
            return;
        }
        match action {
            AppAction::StartWorkflow {
                source,
                plan,
                definition,
            } => self.start_workflow(
                source,
                &plan,
                &definition,
                None,
                Vec::new(),
                None,
                None,
                None,
                now,
                out,
            ),
            AppAction::ShowWorkflow(id) => {
                if self.workflow(id).is_some() {
                    self.show(View::Workflow(id), now, out);
                }
            }
            AppAction::PauseWorkflow(id) => self.pause_workflow(id, "paused by you", now, out),
            AppAction::ContinueWorkflow(id) => self.continue_workflow(id, now, out),
            AppAction::RaiseWorkflowCap { run, cap } => self.raise_cap(run, cap, now, out),
            AppAction::FinalizeWorkflow(id) => {
                if self.workflow(id).is_some_and(|r| !r.state.waiting()) {
                    self.edit_run(id, now, out, |r| r.state = RunState::Finalized);
                }
            }
            AppAction::CleanUpWorkflow(id) => self.clean_up(id, out),
            AppAction::HandOffWorkflow { run, mode } => self.hand_off(run, mode, now, out),
            AppAction::UserFeedback { run, text } => self.user_feedback(run, &text, now, out),
            AppAction::ObjectWorkflow { run, round, text } => {
                self.object_workflow(run, round, &text, now, out);
            }
            AppAction::RemoveWorkflow(id) => self.remove_workflow(id, out),
            AppAction::SetWorkflowRoundCap(cap) => {
                self.update_settings(out, |s| s.workflow_round_cap = cap.max(1));
            }
            AppAction::SetWorkflowDefinitions(defs) => {
                self.update_settings(out, |s| s.workflows = defs);
            }
            AppAction::WorkflowCloned { run, result } => {
                self.workflow_cloned(run, result, now, out);
            }
            AppAction::RoundFileProbed { run, path, found } => {
                self.round_file_probed(run, &path, found, now, out);
            }
            AppAction::RoundSnapshotted { run, n, result } => match result {
                Ok(()) => self.edit_run(run, now, out, |r| {
                    if let Some(round) = r.rounds.iter_mut().find(|x| x.n == n) {
                        round.snapshot = true;
                    }
                }),
                Err(e) => self.error(format!("could not snapshot round {n}: {e}")),
            },
            AppAction::RoundFilesRemoved { run, result } => match result {
                Ok(()) => {
                    self.edit_run(run, now, out, |r| r.cleaned = true);
                    self.info("round files deleted", now);
                }
                Err(e) => self.error(format!("could not delete the round files: {e}")),
            },
            _ => unreachable!("not a workflow action"),
        }
    }

    // --- read model

    /// Every run of every project.
    pub fn workflows(&self) -> impl Iterator<Item = &WorkflowRun> {
        self.workspaces.iter().flat_map(|w| &w.workflows)
    }

    #[must_use]
    pub fn workflow(&self, id: WorkflowId) -> Option<&WorkflowRun> {
        self.workflows().find(|r| r.id == id)
    }

    /// The definition a run uses, falling back to the built-in when the
    /// user's copy is gone.
    #[must_use]
    pub fn definition_of(&self, run: &WorkflowRun) -> WorkflowDefinition {
        self.settings.workflow(&run.definition).unwrap_or_default()
    }

    /// The definition of a run about to take a note or a handoff. A
    /// finished Dispatch run's definition may have been pruned; such a
    /// run refuses with an error, since the built-in's prompts would not
    /// name its worktree. Any other run falls back to the built-in.
    fn usable_definition_of(&mut self, run: &WorkflowRun) -> Option<WorkflowDefinition> {
        if run.definition.starts_with(DISPATCH_WORKFLOW_PREFIX)
            && self.settings.workflow(&run.definition).is_none()
        {
            self.error(format!(
                "the definition {} this review used is gone; start a fresh review",
                run.definition
            ));
            return None;
        }
        Some(self.definition_of(run))
    }

    /// Definition names an unfinished run still reads: a failed or
    /// paused run can be continued, so only finalized and handed-off
    /// runs let theirs go.
    pub(super) fn live_definitions(&self) -> HashSet<String> {
        self.workflows()
            .filter(|r| !matches!(r.state, RunState::Finalized | RunState::HandedOff))
            .map(|r| r.definition.clone())
            .collect()
    }

    fn workflow_mut(&mut self, id: WorkflowId) -> Option<&mut WorkflowRun> {
        self.workspaces
            .iter_mut()
            .flat_map(|w| &mut w.workflows)
            .find(|r| r.id == id)
    }

    fn edit_run(
        &mut self,
        id: WorkflowId,
        now: Clock,
        out: &mut Out,
        edit: impl FnOnce(&mut WorkflowRun),
    ) {
        if let Some(run) = self.workflow_mut(id) {
            let project = run.project;
            edit(run);
            run.updated = now.wall;
            out.touch(project);
        }
    }

    // --- start

    /// `reviewer_cwd` is where the reviewer runs when it is not the
    /// source's directory: Codex writes only inside its own, and a
    /// review whose files live elsewhere names that place.
    /// `reviewer_args` are extra flags for the reviewer's command line.
    /// `owner_round` is the owner's objection the run opens with: round
    /// 1 is then the owner's, the planner answers it first, and the
    /// reviewer launches idle and reads the plan only after that answer,
    /// since it would otherwise review a plan about to change.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_workflow(
        &mut self,
        source: RecordId,
        plan: &Path,
        definition: &str,
        reviewer_cwd: Option<PathBuf>,
        reviewer_args: Vec<String>,
        owner_round: Option<String>,
        dispatch_role: Option<DispatchRole>,
        owner_notes: Option<OwnerNotes>,
        now: Clock,
        out: &mut Out,
    ) {
        let Some(def) = self.settings.workflow(definition) else {
            self.error(format!("no workflow definition called {definition}"));
            return;
        };
        let Some(record) = self.session(source).cloned() else {
            return;
        };
        let (
            SessionKind::Agent(AgentKind::ClaudeCode),
            Some(handle @ ResumeHandle::ClaudeCode { .. }),
        ) = (&record.kind, &record.resume)
        else {
            self.error(format!(
                "{} cannot be the planner: only a Claude Code session with a transcript can be cloned",
                record.name
            ));
            return;
        };
        let handle = handle.clone();
        if !plan.is_absolute() {
            self.error("the plan path must be absolute");
            return;
        }
        if let Some(text) = self.host_unavailable("start", "a review") {
            self.error(text);
            return;
        }
        let stem = plan_stem(plan).to_owned();
        let Some(reviewer) = self.add_record(
            record.project,
            format!("{stem} review"),
            SessionKind::Agent(def.reviewer),
            reviewer_cwd.unwrap_or_else(|| record.cwd.clone()),
            if reviewer_args.is_empty() {
                Launch::Shell
            } else {
                Launch::Argv(reviewer_args)
            },
            now,
            out,
        ) else {
            return;
        };
        self.edit_session(reviewer, out, |s| s.dispatch_role = dispatch_role);
        let cap = def.cap.unwrap_or(self.settings.workflow_round_cap).max(1);
        let owner_round = owner_round
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        let round = match &owner_round {
            Some(text) => Round {
                verdict: Some(Verdict::Changes),
                user_feedback: Some(text.clone()),
                objection: true,
                ..fresh_round(plan, 1)
            },
            None => Round {
                feedback_asked: Some(now.wall),
                ..fresh_round(plan, 1)
            },
        };
        let id = WorkflowId::new();
        let run = WorkflowRun {
            id,
            project: record.project,
            definition: def.name.clone(),
            source,
            plan: plan.to_path_buf(),
            planner: None,
            reviewer,
            rounds: vec![round.clone()],
            state: RunState::Starting,
            cap,
            cleaned: false,
            created: now.wall,
            updated: now.wall,
            op: self.quiet_op.clone(),
            dispatch_role,
            owner_notes,
        };
        let first_prompt = owner_round
            .is_none()
            .then(|| reviewer_prompt(&run, &def, true, &def.review_first, &round, cap));
        if let Some(w) = self
            .workspaces
            .iter_mut()
            .find(|w| w.project.id == record.project)
        {
            w.workflows.push(run);
        }
        if let Some(prompt) = first_prompt {
            self.first_prompts.push((reviewer, prompt));
        }
        self.launch_fresh(reviewer, now, out);
        out.push(Effect::CloneAllTranscript { run: id, handle });
        self.show(View::Workflow(id), now, out);
    }

    fn workflow_cloned(
        &mut self,
        id: WorkflowId,
        result: Result<ResumeHandle, String>,
        now: Clock,
        out: &mut Out,
    ) {
        let Some(run) = self.workflow(id).cloned() else {
            return;
        };
        let handle = match result {
            Ok(h) => h,
            Err(e) => {
                self.pause_workflow(
                    id,
                    &format!("could not clone the planning session: {e}"),
                    now,
                    out,
                );
                return;
            }
        };
        let Some(source) = self.session(run.source).cloned() else {
            return;
        };
        let Some(workspace) = self
            .workspaces
            .iter_mut()
            .find(|w| w.project.id == run.project)
        else {
            return;
        };
        let order = next_order(workspace);
        let planner = RecordId::new();
        workspace.sessions.push(SessionRecord {
            id: planner,
            name: format!("{} planner", source.name),
            created: now.wall,
            last_seen: now.wall,
            resume: Some(handle),
            autostart: false,
            layout: CardLayout { order, group: None },
            activity: Activity::Unknown,
            activity_reason: None,
            last_event_at: None,
            last_exit: None,
            not_resumable: false,
            scrollback: None,
            source: None,
            approved_hash: None,
            discard: None,
            runs: Vec::new(),
            outputs: Vec::new(),
            // The clone belongs to the run's operation, not the source's.
            op: run.op.clone(),
            waiting_on: None,
            pending_launch: false,
            last_stop_at: None,
            last_prompt_at: None,
            pending_at_stop: None,
            env: Vec::new(),
            // A planner is no Dispatch stage and is granted nothing.
            env_sets: Vec::new(),
            token_hash: None,
            standing: None,
            asking: None,
            replaced: Vec::new(),
            // The run's mark, never the source's: an owner's run makes
            // an unmarked planner even from a Dispatch session.
            dispatch_role: run.dispatch_role,
            launch: if run.dispatch_role.is_some() {
                without_remote_control(source.launch)
            } else {
                source.launch
            },
            ..source
        });
        // A run that opens with the owner's round waits on the planner's
        // answer to it, not on the reviewer.
        let owner_first = run.state == RunState::Starting
            && run
                .current()
                .is_some_and(|r| r.objection && r.user_feedback.is_some() && !r.responded);
        self.edit_run(id, now, out, |r| {
            r.planner = Some(planner);
            if r.state == RunState::Starting {
                r.state = if owner_first {
                    RunState::AwaitingResponse
                } else {
                    RunState::AwaitingFeedback
                };
            }
        });
        if owner_first && let Some(round) = run.current() {
            let def = self.definition_of(&run);
            let prompt = respond_prompt(&def, round, &run.plan, run.cap);
            self.prompt_planner(id, &prompt, Voice::Owner, now, out);
        }
    }

    // --- waiting

    /// The agents of stalled runs: quiet mid-round, most likely at a
    /// prompt of their own.
    pub(super) fn stalled_agents(&self) -> impl Iterator<Item = RecordId> + '_ {
        self.stalled
            .iter()
            .filter_map(|id| self.workflow(*id).and_then(WorkflowRun::awaiting))
    }

    /// Whether the run's agent has been quiet for [`STALL_AFTER`] while
    /// the round waits on it.
    #[must_use]
    pub fn stalled(&self, id: WorkflowId) -> bool {
        self.stalled.contains(&id)
    }

    /// Once a second: probe each waiting run's file, and notice an
    /// awaited agent whose pane has exited without writing it.
    pub(super) fn workflow_tick(&mut self, now: Clock, out: &mut Out) {
        let waiting: Vec<_> = self
            .workflows()
            .filter(|r| r.state.waiting())
            .filter_map(|r| Some((r.id, r.awaited_file()?.clone(), r.awaiting()?)))
            .collect();
        self.stalled
            .retain(|id| waiting.iter().any(|(run, _, _)| run == id));
        for (run, path, agent) in waiting {
            self.watch_for_stall(run, agent, &path, now);
            let exited = self
                .host_status(agent)
                .is_some_and(|h| matches!(h.liveness, Liveness::Exited { .. }));
            if exited {
                let name = self.session_name(agent);
                let file = path.display().to_string();
                self.fail_workflow(
                    run,
                    &format!("{name} exited before writing {file}"),
                    now,
                    out,
                );
                continue;
            }
            out.push(Effect::ProbeRoundFile { run, path });
        }
    }

    /// An agent that has printed nothing for [`STALL_AFTER`] while its
    /// file is awaited is most likely at an approval prompt Switchboard
    /// cannot see (Codex has no hooks). Say so once; a pane that moves
    /// again, or a hold that starts, clears the mark, so a later stall
    /// is noticed again.
    fn watch_for_stall(&mut self, run: WorkflowId, agent: RecordId, path: &Path, now: Clock) {
        let quiet = self
            .running_status(agent)
            .and_then(|h| h.last_activity)
            .and_then(|t| now.wall.duration_since(t).ok());
        // An agent waiting at its prompt on a wakeup or background work
        // is quiet by design, not at an approval prompt.
        let stalled = quiet.is_some_and(|q| q >= STALL_AFTER) && !self.held_now(agent, now);
        let marked = self.stalled.contains(&run);
        if stalled && !marked {
            self.stalled.push(run);
            let name = self.session_name(agent);
            let file = path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mins = quiet.map_or(0, |q| q.as_secs() / 60);
            self.info_about(
                agent,
                format!(
                    "{name} has been quiet for {mins} min while the review waits on {file}; \
                     it may be waiting on an approval"
                ),
                now,
            );
        } else if !stalled && marked {
            self.stalled.retain(|id| *id != run);
        }
    }

    fn round_file_probed(
        &mut self,
        id: WorkflowId,
        path: &Path,
        found: Option<Probed>,
        now: Clock,
        out: &mut Out,
    ) {
        let Some(run) = self.workflow(id) else {
            return;
        };
        if !run.state.waiting() || run.awaited_file().map(PathBuf::as_path) != Some(path) {
            return;
        }
        let Some(found) = found else {
            self.probes.retain(|p| p.run != id);
            self.fail_if_stopped(id, path, now, out);
            self.fail_if_unprompted(id, path, now, out);
            return;
        };
        let streak = match self.probes.iter_mut().find(|p| p.run == id) {
            Some(p) if p.stamp == found.stamp => {
                p.streak = p.streak.saturating_add(1);
                p.streak
            }
            Some(p) => {
                p.stamp = found.stamp;
                p.streak = 1;
                1
            }
            None => {
                self.probes.push(Probe {
                    run: id,
                    stamp: found.stamp,
                    streak: 1,
                });
                1
            }
        };
        if streak >= SETTLE_PROBES {
            self.probes.retain(|p| p.run != id);
            self.settled(id, &found, now, out);
        }
    }

    /// The awaited file is missing: fail the run when its agent stopped
    /// after it was asked, has read idle for [`STOP_GRACE`], and is not
    /// held by what that Stop listed (`held_now`). A round
    /// with no asked time (saved before it was kept) never fails here,
    /// since a recorded stop may be the previous round's.
    fn fail_if_stopped(&mut self, id: WorkflowId, path: &Path, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id) else {
            return;
        };
        let (Some(agent), Some(asked)) = (run.awaiting(), asked_at(run)) else {
            return;
        };
        let Some(stop) = self.stopped_since(agent, asked) else {
            return;
        };
        if now
            .wall
            .duration_since(stop)
            .is_ok_and(|idle| idle >= STOP_GRACE)
            && !self.held_now(agent, now)
        {
            let name = self.session_name(agent);
            let file = path.display().to_string();
            self.fail_workflow(
                id,
                &format!("{name} stopped without writing {file}"),
                now,
                out,
            );
        }
    }

    /// The awaited file is missing: fail the run when its Claude Code
    /// agent has started no turn since it was asked, for
    /// [`LOST_PROMPT_AFTER`] (`prompt_missing`). Like the stop check, a
    /// round with no asked time never fails here.
    fn fail_if_unprompted(&mut self, id: WorkflowId, path: &Path, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id) else {
            return;
        };
        if !run.state.waiting() {
            return;
        }
        let (Some(agent), Some(asked)) = (run.awaiting(), asked_at(run)) else {
            return;
        };
        if self.prompt_held_by_dialog(agent, asked) {
            let name = self.session_name(agent);
            let file = path.display().to_string();
            let reason = Self::dialog_reason();
            self.fail_workflow(
                id,
                &format!(
                    "{name} is {reason} and started no turn on the round's prompt; the file {file} was not written. Cancel it in the pane (Esc), then Continue"
                ),
                now,
                out,
            );
            return;
        }
        let overdue = now
            .wall
            .duration_since(asked)
            .is_ok_and(|waited| waited >= LOST_PROMPT_AFTER);
        if overdue && self.prompt_missing(agent, asked) {
            let name = self.session_name(agent);
            let file = path.display().to_string();
            let state = self.session_state(agent, now);
            self.fail_workflow(
                id,
                &format!(
                    "{name} never started a turn on the round's prompt; the file {file} was not written (session: {state})"
                ),
                now,
                out,
            );
        }
    }

    /// The Claude Code `agent`'s pane was seen at the auto mode setup
    /// dialog, or a write was refused for it, after it was asked, and no
    /// prompt has begun a turn since the ask. The dialog takes the
    /// prompt, so the run fails at once rather than after
    /// [`LOST_PROMPT_AFTER`]; a prompt taken before the dialog came is
    /// the turn's, and the file may still come.
    fn prompt_held_by_dialog(&self, agent: RecordId, asked: SystemTime) -> bool {
        let Some(session) = self.session(agent) else {
            return false;
        };
        session.kind == SessionKind::Agent(AgentKind::ClaudeCode)
            && self.is_running(agent)
            && self.dialog_seen_at(agent).is_some_and(|at| at >= asked)
            && session.last_prompt_at.is_none_or(|at| at <= asked)
    }

    /// What a lost prompt's failure says of the `agent`'s session: when
    /// it last reported and its card then, what it waits on, and when
    /// its pane started. No hook name is kept, and `activity_reason` is
    /// free text from a hook, so neither is quoted. "Nothing" is all it
    /// can wait on here: `prompt_missing` passes only without a wait.
    fn session_state(&self, agent: RecordId, now: Clock) -> String {
        let ago = |at: SystemTime| {
            let secs = now.wall.duration_since(at).map_or(0, |d| d.as_secs());
            format!("{secs} s ago")
        };
        let session = self.session(agent);
        let hook = session.and_then(|s| s.last_event_at).map_or_else(
            || "no hook yet".to_owned(),
            |at| format!("last hook {}", ago(at)),
        );
        let card = match session.map(|s| s.activity).unwrap_or_default() {
            Activity::Unknown => "unknown",
            Activity::Working => "working",
            Activity::WaitingOnYou => "waiting on you",
            Activity::Idle => "idle",
            Activity::Ended => "ended",
        };
        let pane = self
            .spawned_at
            .iter()
            .find(|(r, _)| *r == agent)
            .map_or_else(
                || "pane adopted, start time unknown".to_owned(),
                |(_, at)| format!("pane started {}", ago(*at)),
            );
        format!("{hook}, card {card}; waiting on nothing; {pane}")
    }

    /// No prompt began a turn in the Claude Code `agent` since `asked`,
    /// although its hooks report and its pane runs (a dead pane is the
    /// re-prompt path's, not a lost prompt). A `Working` card may hold
    /// the prompt queued (its hook can fire late); `started` marks a
    /// card `SessionStart` set `Working` rather than a prompt, which is
    /// why `Working` is not trusted there. A permission dialog
    /// (`WaitingOnYou`) may likewise hold it queued behind the open
    /// turn. Claude's trust question or an outside wait is the owner's
    /// to clear first; the agent's own ask is not, since a round prompt
    /// that was taken stamps `last_prompt_at` whether or not it
    /// answered. `waiting_on` and `activity` are read directly: the
    /// card state also reads the stall mark, which a lost prompt itself
    /// sets. The agent must have reported since its pane
    /// was spawned: a relaunched pane keeps the previous process's
    /// stamps until the new one reports, and a pane still starting up
    /// has not been given the prompt yet.
    fn prompt_missing(&self, agent: RecordId, asked: SystemTime) -> bool {
        let Some(session) = self.session(agent) else {
            return false;
        };
        session.kind == SessionKind::Agent(AgentKind::ClaudeCode)
            && self.is_running(agent)
            && self.reported_since_spawn(agent)
            && session.last_prompt_at.is_none_or(|at| at <= asked)
            && session.activity != Activity::WaitingOnYou
            && (session.activity != Activity::Working || self.started.contains(&agent))
            && !self.prompted.contains(&agent)
            && session.waiting_on.is_none()
    }

    /// False before any event. When this process spawned the pane, the
    /// event must also be later than the spawn; an adopted pane has no
    /// spawn time, so any event counts.
    fn reported_since_spawn(&self, agent: RecordId) -> bool {
        let Some(last) = self.session(agent).and_then(|s| s.last_event_at) else {
            return false;
        };
        self.spawned_at
            .iter()
            .find(|(r, _)| *r == agent)
            .is_none_or(|(_, at)| last > *at)
    }

    /// The agent's pane runs and its last Stop listed background work or
    /// a wakeup that still holds it (`SessionRecord::held_until`). A pane
    /// that is gone has nothing left to finish, so it is never held.
    fn held_now(&self, agent: RecordId, now: Clock) -> bool {
        let Some(session) = self.session(agent) else {
            return false;
        };
        self.is_running(agent) && session.held_until().is_some_and(|until| now.wall < until)
    }

    /// The agent's last Stop, when it came strictly after `asked` (one
    /// at or before is the previous turn's) and its card reads idle. A
    /// queued prompt reads `Working` and a permission prompt or a
    /// question `WaitingOnYou`, neither of which is done. A Codex card
    /// never reads idle (it has no hooks), so it never matches.
    fn stopped_since(&self, agent: RecordId, asked: SystemTime) -> Option<SystemTime> {
        let session = self.session(agent)?;
        let stop = session.last_stop_at?;
        (stop > asked && session.activity == Activity::Idle).then_some(stop)
    }

    /// The awaited file stopped changing: record what it says and move
    /// the run along. A reviewer's round asks for changes when its first
    /// line is not the no-feedback line, or, on a run that gave it the
    /// owner's notes, when it reports one `not done` (the round is held
    /// open whatever its first line says).
    fn settled(&mut self, id: WorkflowId, found: &Probed, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id).cloned() else {
            return;
        };
        let def = self.definition_of(&run);
        let Some(round) = run.current().cloned() else {
            return;
        };
        match run.state {
            RunState::AwaitingFeedback => {
                let held = run.owner_notes.is_some() && found.notes_not_done;
                let verdict = if found.first_line.trim() == def.no_feedback.trim() && !held {
                    Verdict::Nothing
                } else {
                    Verdict::Changes
                };
                self.edit_run(id, now, out, |r| {
                    if let Some(x) = r.rounds.last_mut() {
                        x.verdict = Some(verdict);
                    }
                    r.state = match verdict {
                        Verdict::Nothing => RunState::Converged,
                        Verdict::Changes => RunState::AwaitingResponse,
                    };
                });
                Self::snapshot(&run, &round, out);
                if verdict == Verdict::Changes {
                    let prompt = planner_prompt(&run, &def, &round);
                    self.prompt_planner(id, &prompt, Voice::Machinery, now, out);
                }
            }
            RunState::AwaitingResponse => {
                self.edit_run(id, now, out, |r| {
                    if let Some(x) = r.rounds.last_mut() {
                        x.responded = true;
                    }
                });
                Self::snapshot(&run, &round, out);
                if round.objection {
                    // The owner objected to a finished review: the
                    // reviewer reads the answer, whatever the cap.
                    self.next_review_round(id, now, out);
                } else if round.user_feedback.is_some() {
                    self.edit_run(id, now, out, |r| r.state = RunState::Converged);
                } else if round.n >= run.cap {
                    self.edit_run(id, now, out, |r| r.state = RunState::AtCap);
                } else {
                    self.next_review_round(id, now, out);
                }
            }
            _ => {}
        }
    }

    fn snapshot(run: &WorkflowRun, round: &Round, out: &mut Out) {
        out.push(Effect::SnapshotRound {
            run: run.id,
            n: round.n,
            files: vec![
                run.plan.clone(),
                round.feedback.clone(),
                round.response.clone(),
            ],
            note: round.user_feedback.clone(),
        });
    }

    /// Open round n+1 and ask the reviewer again.
    fn next_review_round(&mut self, id: WorkflowId, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id).cloned() else {
            return;
        };
        let def = self.definition_of(&run);
        let n = round_count(&run) + 1;
        let round = Round {
            feedback_asked: Some(now.wall),
            ..fresh_round(&run.plan, n)
        };
        // `{response}` in the reviewer's round prompt is the previous
        // round's, the one it is asked to read; `{feedback}` is the new
        // file to write. A reviewer that has only seen owner rounds has
        // never read the plan, so it gets the first round's prompt.
        let first = !reviewer_asked_before(&run, n);
        let template = match run.current() {
            _ if first => def.review_first.clone(),
            Some(prev) => def
                .review_round
                .replace("{response}", &prev.response.display().to_string()),
            None => def.review_round.clone(),
        };
        let prompt = reviewer_prompt(&run, &def, first, &template, &round, run.cap.max(n));
        self.edit_run(id, now, out, |r| {
            r.rounds.push(round);
            r.cap = r.cap.max(n);
            r.state = RunState::AwaitingFeedback;
        });
        self.prompt_agent(run.reviewer, &prompt, Voice::Machinery, now, out);
    }

    fn prompt_planner(
        &mut self,
        id: WorkflowId,
        prompt: &str,
        voice: Voice,
        now: Clock,
        out: &mut Out,
    ) {
        let Some(planner) = self.workflow(id).and_then(|r| r.planner) else {
            self.pause_workflow(id, "the planner clone does not exist yet", now, out);
            return;
        };
        self.edit_run(id, now, out, |r| {
            if let Some(round) = r.rounds.last_mut() {
                round.response_asked = Some(now.wall);
            }
        });
        self.prompt_agent(planner, prompt, voice, now, out);
    }

    /// Send text into a running agent, or make it the first prompt of
    /// a launch when the pane is gone. The launch clears the ask either
    /// way, so only a send into a running pane carries the voice.
    fn prompt_agent(
        &mut self,
        agent: RecordId,
        prompt: &str,
        voice: Voice,
        now: Clock,
        out: &mut Out,
    ) {
        if let Some(host) = self.running_host(agent) {
            if voice == Voice::Machinery {
                self.mark_relayed(agent);
            }
            out.push(Effect::SendInput {
                host,
                text: prompt.to_owned(),
            });
        } else {
            self.first_prompts.retain(|(r, _)| *r != agent);
            self.first_prompts.push((agent, prompt.to_owned()));
            self.return_to_session(agent, now, out);
        }
    }

    // --- user controls

    pub(super) fn pause_workflow(
        &mut self,
        id: WorkflowId,
        reason: &str,
        now: Clock,
        out: &mut Out,
    ) {
        self.halt_workflow(id, RunState::Paused(reason.to_owned()), now, out);
    }

    /// Like a pause, but the awaited agent let the round down rather
    /// than the user stopping it; Dispatch reruns a failed review.
    fn fail_workflow(&mut self, id: WorkflowId, reason: &str, now: Clock, out: &mut Out) {
        self.halt_workflow(id, RunState::Failed(reason.to_owned()), now, out);
    }

    /// Stop waiting: no more probes, and the run rests in `state`. A
    /// finished run stays finished: its definition may already be
    /// pruned, and a pause would offer Continue on it.
    fn halt_workflow(&mut self, id: WorkflowId, state: RunState, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id) else {
            return;
        };
        if matches!(run.state, RunState::Finalized | RunState::HandedOff) {
            return;
        }
        self.probes.retain(|p| p.run != id);
        self.edit_run(id, now, out, |r| r.state = state);
    }

    /// From `Paused` or `Failed`, take the interrupted step again: wait
    /// for the same file, and re-prompt the agent if its pane is gone
    /// or it stopped since it was asked (for a round saved without an
    /// asked time, any recorded stop with its card idle). A running
    /// agent that has not stopped is still working, and the probe tells
    /// when it is done. From `AtCap` or `Converged`, one more round.
    fn continue_workflow(&mut self, id: WorkflowId, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id).cloned() else {
            return;
        };
        let def = self.definition_of(&run);
        match run.state {
            RunState::Paused(_) | RunState::Failed(_) => {
                let Some(round) = run.current().cloned() else {
                    return;
                };
                if run.planner.is_none() {
                    let Some(handle) = self.session(run.source).and_then(|s| s.resume.clone())
                    else {
                        return;
                    };
                    self.edit_run(id, now, out, |r| r.state = RunState::Starting);
                    out.push(Effect::CloneAllTranscript { run: id, handle });
                    return;
                }
                let (state, agent, prompt) = match round.verdict {
                    None => {
                        let first = !reviewer_asked_before(&run, round.n);
                        let template = if first {
                            &def.review_first
                        } else {
                            &def.review_round
                        };
                        (
                            RunState::AwaitingFeedback,
                            run.reviewer,
                            reviewer_prompt(&run, &def, first, template, &round, run.cap),
                        )
                    }
                    Some(Verdict::Changes) if !round.responded => (
                        RunState::AwaitingResponse,
                        run.planner.unwrap_or(run.reviewer),
                        planner_prompt(&run, &def, &round),
                    ),
                    Some(_) => {
                        self.next_review_round(id, now, out);
                        return;
                    }
                };
                let asked = round.asked(&state).unwrap_or(SystemTime::UNIX_EPOCH);
                let reprompt = !self.is_running(agent)
                    || self.stopped_since(agent, asked).is_some()
                    || self.prompt_missing(agent, asked);
                self.edit_run(id, now, out, |r| {
                    if reprompt && let Some(round) = r.rounds.last_mut() {
                        round.set_asked(&state, now.wall);
                    }
                    r.state = state;
                });
                if reprompt {
                    self.prompt_agent(agent, &prompt, Voice::Machinery, now, out);
                }
            }
            RunState::AtCap | RunState::Converged => self.next_review_round(id, now, out),
            _ => {}
        }
    }

    fn raise_cap(&mut self, id: WorkflowId, cap: u32, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id).cloned() else {
            return;
        };
        let cap = cap.max(1);
        self.edit_run(id, now, out, |r| r.cap = cap);
        if run.state == RunState::AtCap && cap > round_count(&run) {
            self.next_review_round(id, now, out);
        }
    }

    fn clean_up(&mut self, id: WorkflowId, out: &mut Out) {
        let Some(run) = self.workflow(id) else {
            return;
        };
        if run.state.waiting() {
            self.error("pause the review before deleting its files");
            return;
        }
        out.push(Effect::RemoveRoundFiles {
            run: id,
            files: run.round_files(),
        });
    }

    fn hand_off(&mut self, id: WorkflowId, mode: HandoffMode, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id).cloned() else {
            return;
        };
        if run.state.waiting() {
            self.error("the review is still running");
            return;
        }
        let Some(def) = self.usable_definition_of(&run) else {
            return;
        };
        let Some(round) = run.current().cloned() else {
            return;
        };
        let prompt = def.render(&def.handoff, &round, &run.plan, run.cap);
        let Some(source) = self.session(run.source).cloned() else {
            self.error("the planning session no longer exists");
            return;
        };
        // The prompt is never sent: it is primed as the message box's
        // draft of the session it goes to, so the user reads and edits
        // it before pressing send. Only `/compact` goes straight in.
        let shown = match mode {
            HandoffMode::AsIs => {
                self.return_to_session(run.source, now, out);
                run.source
            }
            HandoffMode::Compact => {
                let Some(host) = self.running_host(run.source) else {
                    self.error(format!(
                        "{} is not running; return to it first, or hand off as is",
                        source.name
                    ));
                    return;
                };
                self.mark_relayed(run.source);
                out.push(Effect::SendInput {
                    host,
                    text: "/compact".into(),
                });
                run.source
            }
            HandoffMode::Fresh => {
                let Some(fresh) = self.add_record(
                    run.project,
                    format!("{} implement", source.name),
                    source.kind,
                    source.cwd.clone(),
                    Launch::Shell,
                    now,
                    out,
                ) else {
                    return;
                };
                self.launch_fresh(fresh, now, out);
                fresh
            }
        };
        self.primed.push((shown, prompt));
        self.edit_run(id, now, out, |r| r.state = RunState::HandedOff);
        self.show(View::Session(shown), now, out);
    }

    fn user_feedback(&mut self, id: WorkflowId, text: &str, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id).cloned() else {
            return;
        };
        if run.state.waiting() || run.planner.is_none() {
            self.error("the review must be stopped, with a planner, before your own round");
            return;
        }
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let Some(def) = self.usable_definition_of(&run) else {
            return;
        };
        let n = round_count(&run) + 1;
        let round = Round {
            verdict: Some(Verdict::Changes),
            user_feedback: Some(text.to_owned()),
            ..fresh_round(&run.plan, n)
        };
        let prompt = respond_prompt(&def, &round, &run.plan, run.cap);
        self.edit_run(id, now, out, |r| {
            r.rounds.push(round);
            r.state = RunState::AwaitingResponse;
        });
        self.prompt_planner(id, &prompt, Voice::Owner, now, out);
    }

    /// The owner's objection to a converged or capped review, sent over
    /// the control port: round `n` carries `text` to the planner, and
    /// the reviewer re-reads once it answers. `n` must be the next
    /// round, so the feedback file the sender wrote and the round
    /// opened here have the same number.
    fn object_workflow(&mut self, id: WorkflowId, n: u32, text: &str, now: Clock, out: &mut Out) {
        let Some(run) = self.workflow(id).cloned() else {
            self.error("no such review");
            return;
        };
        if !matches!(run.state, RunState::Converged | RunState::AtCap) {
            self.error("the review must have converged or reached its cap before an objection");
            return;
        }
        if run.planner.is_none() {
            self.error("the review has no planner to answer an objection");
            return;
        }
        let text = text.trim();
        if text.is_empty() {
            self.error("an objection needs text");
            return;
        }
        let next = round_count(&run) + 1;
        if n != next {
            self.error(format!(
                "the objection names round {n}, but the next round is {next}"
            ));
            return;
        }
        let def = self.definition_of(&run);
        let round = Round {
            verdict: Some(Verdict::Changes),
            user_feedback: Some(text.to_owned()),
            objection: true,
            ..fresh_round(&run.plan, n)
        };
        let prompt = respond_prompt(&def, &round, &run.plan, run.cap);
        self.edit_run(id, now, out, |r| {
            r.rounds.push(round);
            r.state = RunState::AwaitingResponse;
        });
        self.prompt_planner(id, &prompt, Voice::Owner, now, out);
    }

    fn remove_workflow(&mut self, id: WorkflowId, out: &mut Out) {
        let Some(run) = self.workflow(id).cloned() else {
            return;
        };
        if run.state.waiting() {
            self.error("pause the review before removing it");
            return;
        }
        self.probes.retain(|p| p.run != id);
        if let Some(w) = self
            .workspaces
            .iter_mut()
            .find(|w| w.project.id == run.project)
        {
            w.workflows.retain(|r| r.id != id);
            out.touch(run.project);
        }
        if self.view() == View::Workflow(id) {
            self.view_stack.pop();
        }
    }
}
