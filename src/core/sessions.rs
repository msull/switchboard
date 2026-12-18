//! Launching, returning to, and resuming sessions. "Return" is
//! idempotent: a record with a flight in progress ignores further
//! returns, so two clicks never make two processes for one record.

use std::path::PathBuf;
use std::time::SystemTime;

use crate::core::action::{AppCore, Clock, Effect, Flight, FlightKind, HOST_RESTARTING, Out, View};
use crate::core::dialog::AUTO_MODE_DIALOG_TITLE;
use crate::core::items::{HeldSend, ItemsThen};
use crate::core::model::{
    Activity, AgentKind, Ask, AskKind, CardLayout, CardState, Discarded, DispatchRole, Launch,
    ProjectId, RecordId, ResumeHandle, SessionKind, SessionRecord, Workspace,
};
use crate::core::reconcile::env_with_record_id;
use crate::ports::agent::AgentLaunch;
use crate::ports::host::{HostId, HostStatus, Liveness, SpawnSpec};

/// Where a queued delivery was taken from, to put it back if its write
/// is refused at a dialog.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Unsent {
    /// The owner's answer to this ask.
    Answer(Ask),
    /// The owner's held item answers and messages.
    Held(HeldSend),
    /// A fired ticket wait's line, by the standing agent's items key and
    /// the item's key.
    TicketLine { agent: String, key: String },
}

/// `launch` without its Remote Control flag, for a copy Dispatch makes:
/// the flag can carry the source's name, under which the copy would show
/// in the Claude apps. The word after a bare flag is its name unless it
/// is a flag itself.
pub(super) fn without_remote_control(launch: Launch) -> Launch {
    let Launch::Argv(argv) = launch else {
        return launch;
    };
    let mut kept = Vec::with_capacity(argv.len());
    let mut words = argv.into_iter().peekable();
    while let Some(word) = words.next() {
        if word == "--remote-control" || word == "--rc" {
            words.next_if(|next| !next.starts_with('-'));
        } else if !word.starts_with("--remote-control=") && !word.starts_with("--rc=") {
            kept.push(word);
        }
    }
    Launch::Argv(kept)
}

impl AppCore {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_session(
        &mut self,
        project: ProjectId,
        name: String,
        kind: SessionKind,
        cwd: PathBuf,
        launch: Launch,
        outputs: Vec<String>,
        now: Clock,
        out: &mut Out,
    ) {
        if let Some(text) = self.host_unavailable("start", &name) {
            self.error(text);
            return;
        }
        if let Some(id) = self.add_record(project, name, kind, cwd, launch, now, out) {
            self.edit_session(id, out, |s| s.outputs = outputs);
            self.launch_fresh(id, now, out);
        }
    }

    /// A new cold record at the end of the project's board. `None` for
    /// an unknown project.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn add_record(
        &mut self,
        project: ProjectId,
        name: String,
        kind: SessionKind,
        cwd: PathBuf,
        launch: Launch,
        now: Clock,
        out: &mut Out,
    ) -> Option<RecordId> {
        let Some(workspace) = self.workspaces.iter_mut().find(|w| w.project.id == project) else {
            self.error("cannot start a session: unknown project");
            return None;
        };
        let order = next_order(workspace);
        let id = RecordId::new();
        workspace.sessions.push(SessionRecord {
            id,
            project,
            name,
            kind,
            cwd,
            launch,
            env_profile: None,
            created: now.wall,
            last_seen: now.wall,
            notes: String::new(),
            resume: None,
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
            op: self.quiet_op.clone(),
            waiting_on: None,
            pending_launch: false,
            last_stop_at: None,
            last_prompt_at: None,
            pending_at_stop: None,
            env: Vec::new(),
            env_sets: Vec::new(),
            token_hash: None,
            standing: None,
            replaced: Vec::new(),
            asking: None,
            dispatch_role: None,
        });
        out.touch(project);
        Some(id)
    }

    /// Starts a record from scratch: agents get a composed launch (Codex
    /// waits its turn), everything else spawns its own `Launch`.
    pub(super) fn launch_fresh(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        if self.refused_while_restarting(id, "start") {
            return;
        }
        let Some(record) = self.session(id) else {
            return;
        };
        // A defined record runs only the exact definition the user saw and
        // approved; the file may have been edited since.
        if !record.runnable() {
            let name = record.name.clone();
            self.error_about(record.id, format!(
                "{name} comes from .switchboard/project.json and is not approved; approve it in the Run tab"
            ));
            return;
        }
        // A fresh agent is a new conversation: a handle left from the old
        // one would stop Codex discovery from binding the new rollout.
        if matches!(record.kind, SessionKind::Agent(_)) && record.resume.is_some() {
            self.edit_session(id, out, |s| s.replace_resume(None));
        }
        // A record the control port owns is marked before its launch is
        // asked for, and saved with the mark, so a restart in between
        // reads as interrupted rather than as never launched.
        if self.session(id).is_some_and(|s| s.op.is_some()) {
            self.edit_session(id, out, |s| s.pending_launch = true);
        }
        let Some(record) = self.session(id) else {
            return;
        };
        match record.kind {
            SessionKind::Agent(AgentKind::Codex) if self.codex_busy() => {
                self.start_flight(id, FlightKind::Launch, now);
                self.codex_queue.push(id);
            }
            SessionKind::Agent(kind) => {
                let (name, cwd) = (record.name.clone(), record.cwd.clone());
                self.start_flight(id, FlightKind::Launch, now);
                out.push(Effect::PrepareLaunch {
                    id,
                    kind,
                    name,
                    cwd,
                });
            }
            SessionKind::Command | SessionKind::Service | SessionKind::Shell => {
                self.spawn_record(id, FlightKind::Launch, now, out);
            }
        }
    }

    /// The launch reported back (well or badly): the interrupted mark
    /// comes off. Only a marked record is touched, so a plain launch's
    /// failure saves nothing.
    pub(super) fn clear_pending_launch(&mut self, id: RecordId, out: &mut Out) {
        if self.session(id).is_some_and(|s| s.pending_launch) {
            self.edit_session(id, out, |s| s.pending_launch = false);
        }
    }

    /// Codex ids are discovered from the rollout file a launch creates,
    /// so only one Codex launch may be unbound at a time.
    fn codex_busy(&self) -> bool {
        self.codex_pending.is_some()
            || self.in_flight.iter().any(|f| {
                f.kind == FlightKind::Launch
                    && !self.codex_queue.contains(&f.id)
                    && self
                        .session(f.id)
                        .is_some_and(|s| s.kind == SessionKind::Agent(AgentKind::Codex))
            })
    }

    /// Lets the next queued Codex record launch once the previous one is
    /// bound (or has failed).
    pub(super) fn advance_codex_queue(&mut self, now: Clock, out: &mut Out) {
        if self.codex_busy() || self.codex_queue.is_empty() {
            return;
        }
        let id = self.codex_queue.remove(0);
        let Some(record) = self.session(id) else {
            return;
        };
        out.push(Effect::PrepareLaunch {
            id,
            kind: AgentKind::Codex,
            name: record.name.clone(),
            cwd: record.cwd.clone(),
        });
        // Discovery looks for rollouts newer than the launch, which is now,
        // not when the record was queued.
        self.start_flight(id, FlightKind::Launch, now);
    }

    pub(super) fn start_flight(&mut self, id: RecordId, kind: FlightKind, now: Clock) {
        self.in_flight.retain(|f| f.id != id);
        self.in_flight.push(Flight {
            id,
            kind,
            started: now.wall,
        });
    }

    pub(super) fn end_flight(&mut self, id: RecordId) -> Option<Flight> {
        let pos = self.in_flight.iter().position(|f| f.id == id)?;
        Some(self.in_flight.remove(pos))
    }

    fn flight(&self, id: RecordId) -> Option<Flight> {
        self.in_flight.iter().copied().find(|f| f.id == id)
    }

    pub(super) fn return_to_session(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        if self.is_in_flight(id) {
            return;
        }
        let Some(record) = self.session(id).cloned() else {
            return;
        };
        if let Some(text) = self.host_unavailable("return to", &record.name) {
            self.error_about(record.id, text);
            return;
        }
        let liveness = self.host_status(id).map(|h| h.liveness.clone());
        if let Some(Liveness::Exited { .. }) = liveness {
            // A dead pane kept by the host is cold: clear it so the
            // resume or relaunch below can reuse the name.
            self.kill_and_forget(id, out);
        }
        match liveness {
            Some(Liveness::Running { .. }) => {
                out.push(attach(&record));
            }
            Some(Liveness::Exited { .. } | Liveness::Missing) | None => {
                match (record.kind, &record.resume) {
                    (SessionKind::Agent(_), Some(handle)) if !record.not_resumable => {
                        let handle = handle.clone();
                        // The old conversation has read its files; no
                        // launch prompt is owed to it.
                        if record.standing.is_some() {
                            self.set_brief_pending(id, false, out);
                        }
                        self.start_flight(id, FlightKind::Preflight, now);
                        out.push(Effect::CheckTranscript { id, handle });
                    }
                    _ => {
                        // No conversation to resume: a fresh agent in the same
                        // directory, or a shell/command/service run again.
                        if record.not_resumable {
                            self.edit_session(id, out, |s| s.not_resumable = false);
                        }
                        if record.standing.is_some() {
                            self.launch_standing(id, false, now, out);
                        } else {
                            self.launch_fresh(id, now, out);
                        }
                    }
                }
            }
        }
    }

    /// The control port's resume: a running pane is left as it is (the
    /// port never opens a terminal), an agent with a conversation to
    /// resume goes through the same preflight as a return, and anything
    /// else is refused. It never launches fresh, which would start the
    /// agent's first prompt again.
    pub(super) fn control_resume(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        let Some(record) = self.session(id) else {
            self.error("no such session");
            return;
        };
        if self.is_running(id) {
            return;
        }
        if !record.resumable() {
            let name = record.name.clone();
            self.error(format!(
                "{name} is not resumable; `dispatch supervisor --fresh` starts a new one"
            ));
            return;
        }
        self.return_to_session(id, now, out);
    }

    /// A new run of a command record through the control port: refused
    /// unless it is a runnable command whose pane is not running, so a
    /// device can start only what the owner made or approved, and never
    /// a second copy of a run in progress.
    pub(super) fn control_run(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        let Some(record) = self.session(id) else {
            self.error("no such session");
            return;
        };
        if !matches!(record.kind, SessionKind::Command) {
            self.error("not a command; only a command session is run");
            return;
        }
        if !record.runnable() {
            let name = record.name.clone();
            self.error(format!(
                "{name} comes from .switchboard/project.json and is not approved; approve it in the Run tab"
            ));
            return;
        }
        if self.is_running(id) || self.is_in_flight(id) {
            self.error("running; wait for the run to end");
            return;
        }
        self.restart_session(id, now, out);
    }

    /// Kill the pane if there is one, then launch the record fresh.
    /// Agents are not restarted this way (a restart would lose the
    /// conversation); for them it is a plain return. A standing agent is
    /// the exception: its memory is its directory, so a restart is a
    /// fresh session there with its launch prompt.
    pub(super) fn restart_session(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        if self.is_in_flight(id) {
            return;
        }
        let Some(record) = self.session(id) else {
            return;
        };
        let standing = record.standing.is_some();
        if matches!(record.kind, SessionKind::Agent(_)) && !standing {
            self.return_to_session(id, now, out);
            return;
        }
        if let Some(text) = self.host_unavailable("restart", &record.name) {
            self.error_about(id, text);
            return;
        }
        self.kill_and_forget(id, out);
        if standing {
            self.launch_standing(id, true, now, out);
        } else {
            self.launch_fresh(id, now, out);
        }
    }

    /// Whether the host process for this record is alive.
    #[must_use]
    pub fn is_running(&self, id: RecordId) -> bool {
        self.running_status(id).is_some()
    }

    /// The host id of this record's live pane, if it has one.
    #[must_use]
    pub fn running_host(&self, id: RecordId) -> Option<HostId> {
        self.running_status(id).map(|h| h.id.clone())
    }

    pub(super) fn running_status(&self, id: RecordId) -> Option<&HostStatus> {
        self.host_status(id)
            .filter(|h| matches!(h.liveness, Liveness::Running { .. }))
    }

    /// The most urgent state among a project's sessions, or `None` when
    /// it has none: the rail's dot and the switchboard's project order.
    #[must_use]
    pub fn project_state(&self, project: ProjectId) -> Option<CardState> {
        self.workspace(project)?
            .sessions
            .iter()
            .map(|s| self.card_state(s.id))
            .min_by_key(CardState::rank)
    }

    /// Why a session waiting on the user waits: Claude's folder trust
    /// question when the pane shows it, otherwise the reason its last
    /// event gave, otherwise what the session asked, otherwise what
    /// Dispatch marked it waiting on, if any. The event's reason comes
    /// before the ask because every activity change replaces it, so it
    /// is what blocks the pane now; Dispatch's mark is last because it
    /// is not the session's own. The cards and the port's
    /// `SessionView.waiting_reason` both read this.
    #[must_use]
    pub fn waiting_reason(&self, id: RecordId) -> Option<String> {
        if self.at_trust_prompt(id) {
            Some(TRUST_PROMPT_REASON.to_owned())
        } else if let Some(reason) = self.codex_reason(id) {
            Some(reason.to_owned())
        } else {
            self.session(id).and_then(|s| {
                s.activity_reason
                    .clone()
                    .or_else(|| s.asking.as_ref().map(|a| a.message.clone()))
                    .or_else(|| s.waiting_on.clone())
            })
        }
    }

    /// What the session asked the owner, while its pane runs: the whole
    /// message, for the surfaces that show it beside `waiting_reason`,
    /// which may name a permission prompt instead.
    #[must_use]
    pub fn standing_ask(&self, id: RecordId) -> Option<&str> {
        if !self.is_running(id) {
            return None;
        }
        self.session(id)?
            .asking
            .as_ref()
            .map(|a| a.message.as_str())
    }

    /// The standing ask for a surface that shows `waiting_reason` while
    /// the card waits on you: `None` when that reason already is the ask,
    /// so the question shows once, and the ask when the reason names
    /// something else (a permission prompt) that blocks the pane on top
    /// of it.
    #[must_use]
    pub fn ask_beside_reason(&self, id: RecordId) -> Option<&str> {
        let ask = self.standing_ask(id)?;
        let reason = (self.card_state(id) == CardState::WaitingOnYou)
            .then(|| self.waiting_reason(id))
            .flatten();
        (reason.as_deref() != Some(ask)).then_some(ask)
    }

    /// The standing ask whole, with its kind and any pending answer,
    /// while its pane runs.
    #[must_use]
    pub fn standing_ask_detail(&self, id: RecordId) -> Option<&Ask> {
        if !self.is_running(id) {
            return None;
        }
        self.session(id)?.asking.as_ref()
    }

    /// The standing ask the owner can answer on a card: a confirm, a
    /// choice or text, which `session_ask` takes only from Claude Code.
    #[must_use]
    pub fn answerable_ask(&self, id: RecordId) -> Option<&Ask> {
        self.standing_ask_detail(id)
            .filter(|a| a.kind != AskKind::Note)
    }

    /// Whether the pane sits at its prompt between turns, where a line
    /// typed into it starts the next turn. A permission prompt or a
    /// failed stop is not: keys there would answer the dialog.
    pub(super) fn between_turns(&self, id: RecordId) -> bool {
        self.host_restarting.is_none()
            && self.is_running(id)
            && !self.at_auto_mode_dialog(id)
            && self.session(id).is_some_and(|s| self.turn_is_over(s))
    }

    /// Whether what `session` last reported leaves it at its prompt: its
    /// turn ended, or it started and no prompt has come since.
    fn turn_is_over(&self, session: &SessionRecord) -> bool {
        match session.activity {
            Activity::Idle => true,
            Activity::Working => self.started.contains(&session.id),
            _ => false,
        }
    }

    /// The owner answers the standing ask taken at `at`: sent into the
    /// pane now if it is between turns, otherwise kept on the record for
    /// `deliver_answer` at the turn's end. The ask clears in the step
    /// that sends, so an answer goes out at most once.
    pub(super) fn answer_ask(
        &mut self,
        id: RecordId,
        at: std::time::SystemTime,
        answer: &str,
        now: Clock,
        out: &mut Out,
    ) {
        if self.refused_while_restarting(id, "answer") {
            return;
        }
        if !self.is_running(id) {
            let name = self.session_name(id);
            self.error_about(id, format!("{name} is not running; return to it first"));
            return;
        }
        let Some(ask) = self.answerable_ask(id).filter(|a| a.at == at) else {
            self.info_about(id, "the question was already answered or withdrawn", now);
            return;
        };
        let Some(answer) = valid_answer(&ask.kind, answer) else {
            self.error_about(id, "that answer does not fit the question");
            return;
        };
        self.edit_session(id, out, |s| {
            if let Some(ask) = &mut s.asking {
                ask.answer = Some(answer);
            }
        });
        self.deliver_answer(id, out);
    }

    /// Sends a pending answer as the pane's next prompt once it is
    /// between turns, clearing the ask in the same step; otherwise
    /// nothing. Called at a `Stop` and on every host poll, so an answer
    /// left by a restart still goes out.
    pub(super) fn deliver_answer(&mut self, id: RecordId, out: &mut Out) -> bool {
        // Something typed already opens the next turn; this one waits
        // for that turn's end.
        if !self.between_turns(id) || self.answer_typed.contains(&id) {
            return false;
        }
        let Some((ask, text)) = self
            .session(id)
            .and_then(|s| s.asking.clone())
            .and_then(|a| {
                let text = ask_answer_text(&a, a.answer.as_deref()?);
                Some((a, text))
            })
        else {
            return false;
        };
        self.hold_in_hand(id, &text, Unsent::Answer(ask));
        // Clearing `discard` follows the rule in `send_to_pane`.
        self.edit_session(id, out, |s| {
            s.asking = None;
            s.discard = None;
        });
        self.aim_at_pane(id, out, |host| Effect::SendAnswer { host, text });
        if !self.answer_typed.contains(&id) {
            self.answer_typed.push(id);
        }
        true
    }

    /// Kill the record's pane and drop its status, so a launch right
    /// after can reuse the name before the next host poll.
    pub(super) fn kill_and_forget(&mut self, id: RecordId, out: &mut Out) {
        self.kill_pane(id, out);
        let host = HostId(id.host_name());
        self.host.retain(|h| h.id != host);
    }

    /// The notice for an action that needs the host while it is
    /// unavailable: `cannot <verb> <name>: <reason>`.
    pub(super) fn host_unavailable(&self, verb: &str, name: &str) -> Option<String> {
        let reason = if self.host_restarting.is_some() {
            HOST_RESTARTING
        } else {
            self.host_error.as_deref()?
        };
        Some(format!("cannot {verb} {name}: {reason}"))
    }

    /// While the server restarts the old panes still read as running, so
    /// whatever would launch a record or type at its pane asks this
    /// first. Whether it refused, with `host_unavailable`'s notice.
    pub(super) fn refused_while_restarting(&mut self, id: RecordId, verb: &str) -> bool {
        if self.host_restarting.is_none() {
            return false;
        }
        if let Some(text) = self.host_unavailable(verb, &self.session_name(id)) {
            self.error_about(id, text);
        }
        true
    }

    pub(super) fn transcript_checked(
        &mut self,
        id: RecordId,
        exists: bool,
        now: Clock,
        out: &mut Out,
    ) {
        if self.flight(id).map(|f| f.kind) != Some(FlightKind::Preflight) {
            return;
        }
        let Some(record) = self.session(id) else {
            self.end_flight(id);
            return;
        };
        let (name, cwd) = (record.name.clone(), record.cwd.clone());
        match record.resume.clone() {
            Some(handle) if exists => {
                self.start_flight(id, FlightKind::Resume, now);
                out.push(Effect::PrepareResume {
                    id,
                    handle,
                    name,
                    cwd,
                });
            }
            _ => {
                self.end_flight(id);
                self.mark_not_resumable(id, now, out);
            }
        }
    }

    /// Ask the shell for a provider-side copy of the conversation up to
    /// turn `before`. Only Claude Code sessions with a transcript can be
    /// cloned; anything else is a notice, not a record.
    pub(super) fn clone_session(
        &mut self,
        id: RecordId,
        before: usize,
        prompt: String,
        out: &mut Out,
    ) {
        if let Some(handle) = self.forkable(id, before, "clone") {
            out.push(Effect::CloneTranscript {
                source: id,
                handle,
                before,
                prompt,
            });
        }
    }

    /// The handle a copy up to `before` can be made from, or a notice
    /// saying why not (`verb` names the operation in it).
    fn forkable(&mut self, id: RecordId, before: usize, verb: &str) -> Option<ResumeHandle> {
        let record = self.session(id)?;
        let name = record.name.clone();
        match (&record.kind, record.resume.clone()) {
            (_, Some(handle)) if can_fork(record) && before >= 1 => Some(handle),
            (SessionKind::Agent(AgentKind::ClaudeCode), _) => {
                self.error_about(
                    id,
                    format!("cannot {verb} {name}: it has no transcript yet"),
                );
                None
            }
            _ => {
                self.error_about(
                    id,
                    format!("cannot {verb} {name}: only Claude Code sessions can be {verb}d"),
                );
                None
            }
        }
    }

    /// The in-place counterpart of `clone_session`: the same copy, to
    /// become this record's own conversation.
    pub(super) fn discard_to(
        &mut self,
        id: RecordId,
        before: usize,
        prompt: String,
        out: &mut Out,
    ) {
        if let Some(handle) = self.forkable(id, before, "discard") {
            out.push(Effect::DiscardTranscript {
                id,
                handle,
                before,
                prompt,
            });
        }
    }

    /// The copy exists: the record resumes through it from now on and
    /// remembers the handle it replaced. A running agent is on the old
    /// conversation, so it is stopped; the session is cold until the user
    /// returns to it, with the chosen prompt primed.
    pub(super) fn transcript_discarded(
        &mut self,
        id: RecordId,
        before: usize,
        prompt: String,
        result: Result<ResumeHandle, String>,
        now: Clock,
        out: &mut Out,
    ) {
        let Some(record) = self.session(id).cloned() else {
            return;
        };
        let handle = match result {
            Ok(handle) => handle,
            Err(e) => {
                self.error_about(
                    record.id,
                    format!("could not discard in {}: {e}", record.name),
                );
                return;
            }
        };
        let Some(previous) = record.resume else {
            return;
        };
        self.kill_pane(id, out);
        self.edit_session(id, out, |s| {
            s.replace_resume(Some(handle));
            s.not_resumable = false;
            s.discard = Some(Discarded {
                previous,
                before,
                prompt: prompt.clone(),
            });
        });
        self.primed.push((id, prompt));
        self.info_about(
            record.id,
            format!(
                "{}: conversation cut back to before turn {before}; Undo discard puts it back",
                record.name
            ),
            now,
        );
    }

    /// Back to the handle the discard replaced. Its file was never
    /// touched, so nothing is copied; the copy stays on disk unused.
    pub(super) fn undo_discard(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        let Some(record) = self.session(id).cloned() else {
            return;
        };
        let Some(discarded) = record.discard else {
            self.error_about(record.id, format!("{}: nothing to undo", record.name));
            return;
        };
        self.kill_pane(id, out);
        self.edit_session(id, out, |s| {
            s.replace_resume(Some(discarded.previous));
            s.not_resumable = false;
            s.discard = None;
        });
        self.info_about(record.id, format!("{}: discard undone", record.name), now);
    }

    /// The copy exists: a new cold record beside the source, resumable
    /// through the new handle, shown with the chosen prompt primed.
    pub(super) fn transcript_cloned(
        &mut self,
        source: RecordId,
        prompt: String,
        result: Result<ResumeHandle, String>,
        now: Clock,
        out: &mut Out,
    ) {
        let Some(record) = self.session(source).cloned() else {
            return;
        };
        let handle = match result {
            Ok(handle) => handle,
            Err(e) => {
                self.error_about(record.id, format!("could not clone {}: {e}", record.name));
                return;
            }
        };
        let Some(workspace) = self
            .workspaces
            .iter_mut()
            .find(|w| w.project.id == record.project)
        else {
            return;
        };
        let order = next_order(workspace);
        let id = RecordId::new();
        workspace.sessions.push(SessionRecord {
            id,
            name: format!("{} clone", record.name),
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
            // The copy gets its own token at its own launch.
            token_hash: None,
            standing: None,
            asking: None,
            // The copy's own launches fill it; the source's are no
            // conversation this record was ever on.
            replaced: Vec::new(),
            // The owner's copy is not Dispatch's, whatever made the
            // source.
            dispatch_role: None,
            // `env_sets` comes from the source on purpose: the owner asked
            // for this copy of the same conversation, which keeps the
            // source's `env` the same way.
            ..record
        });
        out.touch(record.project);
        self.primed.push((id, prompt));
        self.show(View::Session(id), now, out);
    }

    /// The control port's clone: the record is made now, so the asker
    /// gets its id at once and recovery can find it by its operation,
    /// and it launches once the transcript copy exists. In the source's
    /// project and cwd, with the source's launch flags but Remote Control's.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn clone_into(
        &mut self,
        source: RecordId,
        name: String,
        prompt: String,
        notes: String,
        env_sets: Vec<String>,
        dispatch_role: Option<DispatchRole>,
        now: Clock,
        out: &mut Out,
    ) -> Option<RecordId> {
        let handle = self.forkable(source, usize::MAX, "clone")?;
        let record = self.session(source).cloned()?;
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|w| w.project.id == record.project)?;
        let order = next_order(workspace);
        let id = RecordId::new();
        workspace.sessions.push(SessionRecord {
            id,
            name,
            notes,
            created: now.wall,
            last_seen: now.wall,
            resume: None,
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
            op: self.quiet_op.clone(),
            waiting_on: None,
            pending_launch: true,
            last_stop_at: None,
            last_prompt_at: None,
            pending_at_stop: None,
            // A clone is a new Dispatch attempt and is sent its own, and
            // may be a different operator, so it is granted only the sets
            // the asker names.
            env: Vec::new(),
            env_sets,
            token_hash: None,
            standing: None,
            asking: None,
            replaced: Vec::new(),
            // What the asker says this copy is for, never the source's.
            dispatch_role,
            launch: without_remote_control(record.launch),
            ..record
        });
        out.touch(record.project);
        out.push(Effect::CloneTranscriptInto {
            target: id,
            handle,
            prompt,
        });
        Some(id)
    }

    /// The copy for `clone_into`'s record: it resumes through the new
    /// handle with the prompt as its first turn, or, with no copy, is
    /// marked not resumable so a watcher sees it never ran.
    pub(super) fn transcript_cloned_into(
        &mut self,
        target: RecordId,
        prompt: String,
        result: Result<ResumeHandle, String>,
        now: Clock,
        out: &mut Out,
    ) {
        if self.session(target).is_none() {
            return;
        }
        match result {
            Ok(handle) => {
                self.edit_session(target, out, |s| s.resume = Some(handle));
                self.first_prompts.retain(|(r, _)| *r != target);
                self.first_prompts.push((target, prompt));
                self.return_to_session(target, now, out);
            }
            Err(e) => {
                let name = self.session_name(target);
                self.error_about(target, format!("could not clone into {name}: {e}"));
                self.edit_session(target, out, |s| {
                    s.pending_launch = false;
                    s.not_resumable = true;
                });
            }
        }
    }

    /// The text queued as `id`'s first prompt, if any.
    fn take_first_prompt(&mut self, id: RecordId) -> Option<String> {
        let i = self.first_prompts.iter().position(|(r, _)| *r == id)?;
        Some(self.first_prompts.remove(i).1)
    }

    fn mark_not_resumable(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        self.edit_session(id, out, |s| s.not_resumable = true);
        let name = self.session_name(id);
        self.info_about(
            id,
            format!("{name} is not resumable; start a fresh session"),
            now,
        );
    }

    pub(super) fn launch_prepared(
        &mut self,
        id: RecordId,
        result: Result<AgentLaunch, String>,
        now: Clock,
        out: &mut Out,
    ) {
        if !self.is_in_flight(id) {
            return;
        }
        let first_prompt = self.take_first_prompt(id);
        match result {
            Ok(mut launch) => {
                let Some(record) = self.session_mut(id) else {
                    self.end_flight(id);
                    return;
                };
                // An agent's command is composed by the adapter; the
                // record's own argv is extra flags for it (a model, say),
                // ahead of the prompt.
                if let Launch::Argv(extra) = &record.launch {
                    launch.argv.extend(extra.iter().cloned());
                }
                // A standing Claude Code agent asks for Remote Control
                // under its own name. One word with `=`: a bare flag
                // takes the next word as its name unless it starts with
                // `-`, and a standing name may. After the record's flags,
                // so this name wins over a `--remote-control` in them.
                if record.kind == SessionKind::Agent(AgentKind::ClaudeCode)
                    && let Some(standing) = &mut record.standing
                {
                    let asked = standing.remote_control;
                    if asked {
                        launch
                            .argv
                            .push(format!("--remote-control={}", record.name));
                    }
                    if standing.remote_control_launched != asked {
                        standing.remote_control_launched = asked;
                        out.touch(record.project);
                    }
                }
                // A standing agent may run its items helper unprompted:
                // the rule is its own flag after the owner's, never
                // merged into theirs, and repeated flags accumulate
                // (spike `20261204-0135-item-helper-allow`).
                if record.standing.is_some()
                    && record.kind == SessionKind::Agent(AgentKind::ClaudeCode)
                    && let Some(rule) = launch.item_allow.take()
                {
                    launch.argv.push("--allowedTools".into());
                    launch.argv.push(rule);
                }
                // A prompt on the command line is submitted as soon as the
                // agent is up, which no key sent into the pane could time.
                // Claude Code's flags that take several values would read
                // the prompt as one more, so `--` closes them first.
                if let Some(prompt) = first_prompt {
                    if record.kind == SessionKind::Agent(AgentKind::ClaudeCode) {
                        launch.argv.push("--".into());
                    }
                    launch.argv.push(prompt);
                }
                if let Some(handle) = launch.resume {
                    record.replace_resume(Some(handle));
                    let project = record.project;
                    out.touch(project);
                }
                let spec = SpawnSpec {
                    id: HostId(id.host_name()),
                    cwd: record.cwd.clone(),
                    command: Some(launch.argv),
                    env: env_with_record_id(launch.env, id),
                    hidden: Vec::new(),
                    scrollback: None,
                };
                out.push(Effect::Spawn { id, spec });
            }
            Err(e) => {
                let name = self.session_name(id);
                self.error_about(id, format!("could not prepare {name}: {e}"));
                self.end_flight(id);
                self.clear_pending_launch(id, out);
                self.advance_codex_queue(now, out);
            }
        }
    }

    pub(super) fn spawned(
        &mut self,
        id: RecordId,
        result: Result<(), String>,
        now: Clock,
        out: &mut Out,
    ) {
        let Some(flight) = self.flight(id) else {
            return;
        };
        match result {
            Ok(()) => {
                self.codex_status.remove(&id);
                self.edit_session(id, out, |s| {
                    s.last_seen = now.wall;
                    s.activity = Activity::Unknown;
                    s.activity_reason = None;
                    // A new process has asked nothing yet.
                    s.asking = None;
                    // Nor left anything in flight.
                    s.pending_at_stop = None;
                    s.last_exit = None;
                    s.pending_launch = false;
                    // Nor stayed silent: a run belongs to one session.
                    if let Some(standing) = &mut s.standing {
                        standing.silent = None;
                    }
                });
                // Nor been sent anything for an ask it no longer has.
                self.relayed.retain(|r| *r != id);
                self.turns.retain(|(r, _)| *r != id);
                // Nor shown a dialog yet.
                self.dialogs.retain(|(r, _)| *r != id);
                self.in_hand.retain(|(r, ..)| *r != id);
                self.spawned_at.retain(|(r, _)| *r != id);
                self.spawned_at.push((id, now.wall));
                // Until the next host poll, treat the session as running so
                // a "return" in that window attaches instead of spawning
                // again. The poll replaces this placeholder.
                let host_id = HostId(id.host_name());
                if !self.host.iter().any(|h| h.id == host_id) {
                    self.host.push(HostStatus {
                        id: host_id,
                        liveness: Liveness::Running {
                            pid: 0,
                            command: String::new(),
                        },
                        cwd: None,
                        last_activity: Some(now.wall),
                        title: None,
                    });
                }
                let Some(record) = self.session(id) else {
                    self.end_flight(id);
                    return;
                };
                let needs_discovery =
                    record.kind == SessionKind::Agent(AgentKind::Codex) && record.resume.is_none();
                if let SessionKind::Agent(kind) = record.kind {
                    // The window is the user's to open: most of the time
                    // the session is driven from here, so it stays closed
                    // unless asked for. A session another process asked
                    // for never opens one.
                    if self.settings.open_terminal_on_launch && record.op.is_none() {
                        out.push(attach(record));
                    }
                    if needs_discovery {
                        out.push(Effect::Discover {
                            id,
                            kind,
                            cwd: record.cwd.clone(),
                            since: flight.started,
                        });
                        self.codex_pending = Some(id);
                        return;
                    }
                }
                self.end_flight(id);
                self.advance_codex_queue(now, out);
            }
            Err(e) => {
                let name = self.session_name(id);
                self.error_about(id, format!("could not start {name}: {e}"));
                self.end_flight(id);
                self.clear_pending_launch(id, out);
                if flight.kind == FlightKind::Resume {
                    self.edit_session(id, out, |s| s.not_resumable = true);
                }
                self.advance_codex_queue(now, out);
            }
        }
    }

    pub(super) fn discovered(
        &mut self,
        id: RecordId,
        result: Result<Option<ResumeHandle>, String>,
        now: Clock,
        out: &mut Out,
    ) {
        if self.codex_pending == Some(id) {
            self.codex_pending = None;
        }
        self.end_flight(id);
        match result {
            // One rollout belongs to one record; binding it twice would
            // resume the wrong conversation, so refuse and say so.
            Ok(Some(handle)) if self.bound_elsewhere(id, &handle) => {
                let name = self.session_name(id);
                self.error_about(id, format!(
                    "Codex session id unknown for {name}: the only new rollout belongs to another card"
                ));
            }
            Ok(Some(handle)) => {
                self.edit_session(id, out, |s| s.resume = Some(handle));
                // A rollout exists only once the first prompt reached
                // Codex, so a standing agent's brief has been delivered.
                self.codex_brief_delivered(id, out);
            }
            Ok(None) => {
                let name = self.session_name(id);
                self.error_about(id, format!("Codex session id unknown for {name}"));
            }
            Err(e) => {
                let name = self.session_name(id);
                self.error_about(
                    id,
                    format!("could not discover Codex session for {name}: {e}"),
                );
            }
        }
        self.advance_codex_queue(now, out);
    }

    /// Another record already resumes with this handle's provider id.
    fn bound_elsewhere(&self, id: RecordId, handle: &ResumeHandle) -> bool {
        let provider = handle.provider_id();
        self.workspaces.iter().flat_map(|w| &w.sessions).any(|s| {
            s.id != id
                && s.resume
                    .as_ref()
                    .is_some_and(|h| h.provider_id() == provider)
        })
    }
}

fn attach(record: &SessionRecord) -> Effect {
    Effect::Attach {
        id: record.id,
        host: HostId(record.id.host_name()),
        title: record.id.host_name(),
        cwd: record.cwd.clone(),
    }
}

/// The waiting reason for a pane at Claude's folder trust question.
const TRUST_PROMPT_REASON: &str = "Claude asks whether to trust this folder";

/// The `layout.order` that puts a new card at the end of the board.
pub(super) fn next_order(workspace: &Workspace) -> u32 {
    workspace
        .sessions
        .iter()
        .map(|s| s.layout.order + 1)
        .max()
        .unwrap_or(0)
}

/// Whether a copy of the record's conversation can be made: a Claude
/// Code session with a transcript.
#[must_use]
pub fn can_fork(record: &SessionRecord) -> bool {
    record.kind == SessionKind::Agent(AgentKind::ClaudeCode)
        && record
            .resume
            .as_ref()
            .is_some_and(|h| h.transcript().is_some())
}

/// The prompt an answer goes into the pane as: one line, so it is typed
/// rather than pasted.
fn ask_answer_text(ask: &Ask, answer: &str) -> String {
    format!("Owner answered \"{}\": {answer}", ask.message)
}

/// The answer as it is sent, if it fits the kind: `yes` or `no` for a
/// confirm, one of the options exactly for a choice, a non-blank line
/// for text; never for a plain ask.
fn valid_answer(kind: &AskKind, answer: &str) -> Option<String> {
    match kind {
        AskKind::Note => None,
        AskKind::Confirm => matches!(answer, "yes" | "no").then(|| answer.to_owned()),
        AskKind::Choice(options) => options
            .iter()
            .any(|o| o == answer)
            .then(|| answer.to_owned()),
        AskKind::Text => super::control::ask_message(answer),
    }
}

impl AppCore {
    // --- Claude Code's auto mode setup dialog (#589)

    /// The shell read the pane: set the mark when the dialog shows,
    /// keeping its first stamp, and drop it when it has gone.
    pub(super) fn pane_dialog_seen(&mut self, id: RecordId, seen: bool, now: Clock) {
        let marked = self.dialog_seen_at(id).is_some();
        if seen && !marked && self.session(id).is_some() {
            self.dialogs.push((id, now.wall));
        } else if !seen && marked {
            self.dialogs.retain(|(r, _)| *r != id);
        }
    }

    /// The running Claude Code panes worth reading for the dialog: those
    /// a line could be typed into now (between turns, by the rule
    /// without the mark), those a waiting run awaits, and those marked,
    /// so the mark drops once the dialog is gone.
    #[must_use]
    pub fn dialog_watch(&self) -> Vec<RecordId> {
        let awaited: Vec<RecordId> = self
            .workflows()
            .filter(|r| r.state.waiting())
            .filter_map(super::model::WorkflowRun::awaiting)
            .collect();
        self.workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| s.kind == SessionKind::Agent(AgentKind::ClaudeCode))
            .filter(|s| self.is_running(s.id))
            .filter(|s| {
                self.turn_is_over(s) || awaited.contains(&s.id) || self.at_auto_mode_dialog(s.id)
            })
            .map(|s| s.id)
            .collect()
    }

    /// When the dialog was first seen in the pane, or a write last
    /// refused for it.
    pub(super) fn dialog_seen_at(&self, id: RecordId) -> Option<SystemTime> {
        self.dialogs
            .iter()
            .find(|(r, _)| *r == id)
            .map(|(_, at)| *at)
    }

    /// The reason a prompt is not typed while the dialog shows.
    pub(super) fn dialog_reason() -> String {
        format!("at Claude Code's \"{AUTO_MODE_DIALOG_TITLE}\" dialog")
    }

    /// Refuse a send into a pane at the dialog, with a notice saying
    /// how to clear it. Whether it refused.
    pub(super) fn refused_at_dialog(&mut self, id: RecordId) -> bool {
        if !self.at_auto_mode_dialog(id) {
            return false;
        }
        let name = self.session_name(id);
        let reason = Self::dialog_reason();
        self.error_about(
            id,
            format!("{name} is {reason}; cancel it in the pane (Esc), then send again"),
        );
        true
    }

    /// Note what a queued delivery typed, replacing the record's last:
    /// `answer_typed` lets one through per turn, so one is enough.
    pub(super) fn hold_in_hand(&mut self, id: RecordId, text: &str, unsent: Unsent) {
        self.in_hand.retain(|(r, ..)| *r != id);
        self.in_hand.push((id, text.to_owned(), unsent));
    }

    /// The write lane read the pane before typing `text` and found the
    /// dialog, so nothing went in. The mark is stamped anew (a waiting
    /// run's prompt was refused after it was asked), the marks that
    /// stood for the typing are dropped, and a `queued` delivery is put
    /// back to go once the dialog is gone. Any other write leaves
    /// `in_hand` alone: a delivery that went through may have typed the
    /// same text.
    pub(super) fn send_blocked(
        &mut self,
        id: RecordId,
        text: &str,
        queued: bool,
        now: Clock,
        out: &mut Out,
    ) {
        if self.session(id).is_none() {
            return;
        }
        self.dialogs.retain(|(r, _)| *r != id);
        self.dialogs.push((id, now.wall));
        self.typed.retain(|(r, ..)| *r != id);
        self.relayed.retain(|r| *r != id);
        self.answer_typed.retain(|r| *r != id);
        self.injected_writes.retain(|(r, _)| *r != id);
        let unsent = self
            .in_hand
            .iter()
            .position(|(r, t, _)| queued && *r == id && t == text)
            .map(|at| self.in_hand.remove(at).2);
        let put_back = unsent.is_some();
        match unsent {
            Some(Unsent::Answer(ask)) => self.edit_session(id, out, |s| {
                if s.asking.as_ref().is_none_or(|a| a.at <= ask.at) {
                    s.asking = Some(ask);
                }
            }),
            Some(Unsent::Held(mut held)) => {
                if let Some(at) = self.held_items.iter().position(|(h, _)| *h == id) {
                    let (_, newer) = self.held_items.remove(at);
                    held.join(newer);
                }
                self.held_items.push((id, held));
            }
            Some(Unsent::TicketLine { agent, key }) => self.ticket_line_unsent(agent, &key, out),
            None => {}
        }
        let name = self.session_name(id);
        let reason = Self::dialog_reason();
        let then = if put_back {
            "it goes once the dialog is gone"
        } else {
            "send again once it is gone"
        };
        self.error_about(
            id,
            format!(
                "{name} is {reason}, so nothing was typed; cancel it in the pane (Esc); {then}"
            ),
        );
    }

    /// A fired ticket line was not typed after all: mark it unsent so
    /// the host list types it again.
    fn ticket_line_unsent(&mut self, agent: String, key: &str, out: &mut Out) {
        let Some(mut store) = self.items.get(&agent).cloned() else {
            return;
        };
        let Some(fired) = store
            .items
            .iter_mut()
            .find(|i| i.key == key)
            .and_then(|i| i.waits_on.as_mut())
            .and_then(|w| w.ticket.as_mut())
            .and_then(|t| t.fired.as_mut())
        else {
            return;
        };
        fired.sent = None;
        out.push(Effect::SaveItems {
            agent,
            store,
            then: ItemsThen::Nothing,
        });
    }
}
