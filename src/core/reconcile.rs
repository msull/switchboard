//! Startup reconcile and host polls. Records plus the host's live pane
//! list go in; card states come out, and the only launches are trusted
//! `autostart` services whose pane is gone. Agents are never resumed
//! here: a resume costs money, so it waits for a click.
//!
//! A restart of the tmux server lives here too: what it would end, the
//! refusal, and the same reconcile over the empty server that follows.

use std::collections::HashMap;
use std::time::SystemTime;

use crate::core::action::{
    AppCore, Clock, CodexStatus, Effect, FlightKind, HOST_RESTART_PAUSE, Out, View,
};
use crate::core::dispatch::{RunnerStanding, RunnerStop, attempt_open, ticket_source};
use crate::core::model::{
    AgentKind, CardState, Launch, ProjectId, RUNS_KEPT, RecordId, Run, SavedView, SessionKind,
    SessionRecord, Space, SpaceId, VIEWS_SCHEMA_VERSION,
};
use crate::ports::host::{HostId, HostStatus, Liveness, SpawnSpec};
use crate::ports::store::{Loaded, StoreError};

/// Fallback for Codex panes without a live terminal indication.
const QUIET_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

pub use switchboard_control::{RECORD_ID_ENV, RECORD_TOKEN_ENV};

/// What a restart of the tmux server does to the Dispatch runner, as
/// seen at the click while the snapshot still holds the old panes. Only
/// `NotRunByApp` binds the restart's end, which reads the record's
/// autostart again, so a Stop or Start made meanwhile stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerAfterRestart {
    /// The app's runner service is set to come back, and its pane is
    /// live or no runner answers: a start is queued for when the old
    /// one has let go.
    ComesBack,
    /// A runner answers that the app's service is not running; nothing
    /// is started, since a start would be answered and dropped.
    NotRunByApp,
    /// No runner comes back.
    StaysDown,
}

/// Running panes by kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveCounts {
    pub agents: usize,
    pub shells: usize,
    pub commands: usize,
    pub services: usize,
}

impl LiveCounts {
    /// Every running pane, whatever its kind.
    #[must_use]
    pub fn total(&self) -> usize {
        self.agents + self.shells + self.commands + self.services
    }
}

/// What the Dispatch part of the confirmation says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchCost {
    pub runner: RunnerAfterRestart,
    /// How many attempts are starting or running, as of the last status.
    pub open_attempts: usize,
    /// Each ticket with an open attempt: `#463 title`.
    pub tickets: Vec<String>,
}

/// What a restart of the tmux server would end and start, for the
/// confirmation. Worked out each frame from the core; never saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestartCost {
    /// Running panes by kind.
    pub live: LiveCounts,
    /// Agents in a turn, starting, or holding background work, by name.
    pub mid_turn: Vec<String>,
    /// Sessions waiting on the owner, by name.
    pub waiting: Vec<String>,
    /// The services that start again by themselves, by name; the runner
    /// is left to `dispatch`.
    pub starts_again: Vec<String>,
    /// Review runs waiting on an agent, which the restart pauses.
    pub reviews_paused: usize,
    /// Shown when a runner record exists, a runner answers or an attempt
    /// is open.
    pub dispatch: Option<DispatchCost>,
}

impl AppCore {
    pub(super) fn store_loaded(&mut self, result: Result<Loaded, StoreError>, out: &mut Out) {
        match result {
            Ok(loaded) => {
                self.workspaces = loaded.workspaces;
                self.settings = loaded.settings;
                self.views = loaded.views;
                self.ensure_spaces(out);
                self.clamp_bars();
                self.prune_popouts(out);
                self.restore_view();
                self.restore_update_offer();
                // Definition files are read before the first host poll, so
                // the reconcile already knows which entries are approved.
                for w in &self.workspaces {
                    out.push(super::definitions::read_config(
                        w.project.id,
                        w.project.root.clone(),
                    ));
                }
                self.load_all_items(out);
                out.push(Effect::LoadPairedHosts);
                for notice in loaded.notices {
                    if notice == StoreError::Locked {
                        self.read_only = true;
                    }
                    self.error(notice.to_string());
                }
                // After the notices, so a locked load prunes memory only
                // and never writes a file another instance owns.
                let live = self.live_definitions();
                self.update_settings(out, |s| super::workflow::prune_dispatch(s, &live, None));
            }
            Err(StoreError::Locked) => {
                self.read_only = true;
                self.error(StoreError::Locked.to_string());
            }
            Err(e) => self.error(format!("could not load workspaces: {e}")),
        }
        self.store_loaded = true;
        self.reconciled = false;
    }

    /// A file from before spaces lists none, and a record may name a
    /// space that is gone: the default space is put back, records in
    /// no listed space go to the first, and the active space must exist.
    /// The global space is no record but may be active and hold sets; a
    /// project in it (only a hand edit puts one there) goes to the first.
    ///
    /// A views file from a newer build reads with no spaces, so every
    /// space looks gone. Then no record is moved, since saving the move
    /// would lose its space for good once the newer build is back; the
    /// global space is worked in instead, so every project still shows.
    fn ensure_spaces(&mut self, out: &mut Out) {
        let newer = self.views.schema_version > VIEWS_SCHEMA_VERSION;
        if self.views.spaces.is_empty() {
            self.update_views(out, |v| v.spaces.push(Space::default_space()));
        }
        let known: Vec<SpaceId> = self.views.spaces.iter().map(|s| s.id).collect();
        let first = known[0];
        let known_or_global = |s: &SpaceId| s.is_global() || known.contains(s);
        if newer {
            // Working in global is for this run only: settings.json keeps
            // the space the newer build left, since that build knows it.
            if !self.settings.space.is_global() {
                self.saved_space = Some(self.settings.space);
                self.settings.space = SpaceId::GLOBAL;
            }
            return;
        }
        if !known_or_global(&self.settings.space) {
            self.update_settings(out, |s| s.space = first);
        }
        let lost: Vec<ProjectId> = self
            .workspaces
            .iter()
            .filter(|w| !known.contains(&w.project.space))
            .map(|w| w.project.id)
            .collect();
        for pid in lost {
            self.edit_project(pid, out, |p| p.space = first);
        }
        if self.views.sets.iter().any(|s| !known_or_global(&s.space)) {
            self.update_views(out, |v| {
                for s in &mut v.sets {
                    if !known_or_global(&s.space) {
                        s.space = first;
                    }
                }
            });
        }
    }

    /// Reopen the screen the last run ended on, if what it showed still
    /// exists and is in the space being worked in. Only the view moves:
    /// nothing is launched or resumed.
    fn restore_view(&mut self) {
        let view = match self.settings.last_view {
            SavedView::Board(id) if self.workspace(id).is_some() => View::Board(id),
            SavedView::Session(id) if self.session(id).is_some() => View::Session(id),
            SavedView::WorkingSet => match self.views.sets.first() {
                Some(set) => View::WorkingSet(set.id),
                None => return,
            },
            SavedView::Set(id) if self.working_set(id).is_some() => View::WorkingSet(id),
            SavedView::Workflow(id) if self.workflow(id).is_some() => View::Workflow(id),
            _ => return,
        };
        if !self.view_shown_in(self.settings.space, &view) {
            return;
        }
        self.view_stack.push(view);
    }

    /// Replaces the host snapshot. The first poll after the store loaded
    /// is the reconcile, which also brings autostart services back.
    pub(super) fn host_listed(
        &mut self,
        statuses: Vec<HostStatus>,
        mut codex: HashMap<RecordId, CodexStatus>,
        now: Clock,
        out: &mut Out,
    ) {
        // A pane that vanished (killed from outside, or the server died)
        // takes its output time with it; keep that on the record first.
        let gone: Vec<_> = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| self.host_status(s.id).is_some())
            .filter(|s| {
                let name = s.id.host_name();
                !statuses.iter().any(|h| h.id.0 == name)
            })
            .map(|s| s.id)
            .collect();
        for id in gone {
            self.keep_last_output(id, out);
        }
        self.host = statuses;
        codex.retain(|&id, _| {
            self.is_running(id)
                && self
                    .session(id)
                    .is_some_and(|s| s.kind == SessionKind::Agent(AgentKind::Codex))
        });
        self.codex_status = codex;
        self.quiet = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| s.kind == SessionKind::Agent(AgentKind::Codex))
            .filter(|s| {
                self.host_status(s.id).is_some_and(|h| {
                    h.last_activity
                        .and_then(|t| now.wall.duration_since(t).ok())
                        .is_some_and(|quiet| quiet >= QUIET_AFTER)
                })
            })
            .map(|s| s.id)
            .collect();
        self.record_exit_codes(out);
        self.close_runs(now, out);
        // A `Stop` replayed after a restart lands before the first host
        // list, while no pane reads as running; the answer, a held items
        // send, or an owed line goes out here.
        let mut waiting: Vec<_> = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| s.asking.as_ref().is_some_and(|a| a.answer.is_some()))
            .map(|s| s.id)
            .chain(self.held_items.iter().map(|(id, _)| *id))
            .chain(self.owed_records())
            .collect();
        waiting.sort_unstable();
        waiting.dedup();
        for id in waiting {
            self.deliver_at_stop(id, now.wall, out);
        }
        if self.store_loaded && !self.reconciled {
            self.reconciled = true;
            // Dead panes too: their session environment is still there.
            let hosted: Vec<RecordId> = self
                .workspaces
                .iter()
                .flat_map(|w| &w.sessions)
                .filter(|s| self.host_status(s.id).is_some())
                .map(|s| s.id)
                .collect();
            if !hosted.is_empty() {
                out.push(Effect::HideHostEnv { ids: hosted });
            }
            self.autostart_services(None, now, out);
        }
    }

    /// Writes exit codes the host reports back into the records, so a
    /// month-old card can still say how its process ended.
    fn record_exit_codes(&mut self, out: &mut Out) {
        let exited: Vec<_> = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter_map(|s| match self.host_status(s.id) {
                Some(HostStatus {
                    liveness: Liveness::Exited { code },
                    ..
                }) if s.last_exit != *code => Some((s.id, *code)),
                _ => None,
            })
            .collect();
        for (id, code) in exited {
            self.edit_session(id, out, |s| s.last_exit = code);
        }
    }

    /// Launch every trusted autostart service whose pane is gone, but
    /// `skip`: after a server restart the runner's own decision stands.
    fn autostart_services(&mut self, skip: Option<RecordId>, now: Clock, out: &mut Out) {
        let cold: Vec<_> = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| Some(s.id) != skip)
            .filter(|s| s.kind == SessionKind::Service && s.effective_autostart())
            .filter(|s| self.host_status(s.id).is_none() && !self.is_in_flight(s.id))
            .map(|s| s.id)
            .collect();
        for id in cold {
            self.spawn_record(id, FlightKind::Launch, now, out);
        }
    }

    /// Emits `Spawn` for a non-agent record (or an agent started without
    /// a composed launch) and marks it in flight.
    pub(super) fn spawn_record(
        &mut self,
        id: RecordId,
        kind: FlightKind,
        now: Clock,
        out: &mut Out,
    ) {
        if self.refused_while_restarting(id, "start") {
            return;
        }
        let Some(record) = self.session(id) else {
            return;
        };
        let entry = matches!(record.kind, SessionKind::Command | SessionKind::Service);
        if entry {
            self.open_run(id, now, out);
        }
        let Some(record) = self.session(id) else {
            return;
        };
        let spec = spawn_spec(record);
        self.start_flight(id, kind, now);
        out.push(Effect::Spawn { id, spec });
    }

    /// A new run on the record, its log named after the record and the
    /// run number; runs past `RUNS_KEPT` fall off with their logs.
    fn open_run(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        let mut dropped = Vec::new();
        self.edit_session(id, out, |s| {
            let n = s.runs.last().map_or(1, |r| r.n + 1);
            s.runs.push(Run {
                n,
                started: now.wall,
                ended: None,
                exit: None,
                log: format!("{}-r{n}.vt", s.id.host_name()),
                artifacts: Vec::new(),
            });
            while s.runs.len() > RUNS_KEPT {
                dropped.push(s.runs.remove(0).log);
            }
        });
        for log in dropped {
            out.push(Effect::RemoveLog(log));
        }
    }

    /// Runs the host shows over: exited (with the code) or gone. The
    /// declared outputs are matched once the run has an end.
    fn close_runs(&mut self, now: Clock, out: &mut Out) {
        let over: Vec<(RecordId, Option<i32>)> = self
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|s| s.runs.last().is_some_and(Run::open))
            .filter(|s| !self.is_in_flight(s.id))
            .filter_map(|s| match self.host_status(s.id) {
                Some(HostStatus {
                    liveness: Liveness::Exited { code },
                    ..
                }) => Some((s.id, *code)),
                Some(_) => None,
                None => Some((s.id, None)),
            })
            .collect();
        for (id, code) in over {
            self.close_run(id, code, now, out);
        }
    }

    /// The record's last run ended now with `code`; its declared
    /// outputs are looked for.
    pub(super) fn close_run(&mut self, id: RecordId, code: Option<i32>, now: Clock, out: &mut Out) {
        let mut find = None;
        self.edit_session(id, out, |s| {
            let cwd = s.cwd.clone();
            let patterns = s.outputs.clone();
            if let Some(run) = s.runs.last_mut() {
                run.ended = Some(now.wall);
                run.exit = code;
                if !patterns.is_empty() {
                    find = Some(Effect::FindArtifacts {
                        id,
                        n: run.n,
                        cwd,
                        patterns,
                        since: run.started,
                    });
                }
            }
        });
        if let Some(find) = find {
            out.push(find);
        }
    }
}

impl AppCore {
    /// What becomes of the Dispatch runner if the server restarts now.
    #[must_use]
    pub fn runner_after_restart(&self) -> RunnerAfterRestart {
        let live = matches!(
            self.runner_standing(),
            RunnerStanding::Up { .. } | RunnerStanding::Starting
        );
        let answers = self.dispatch.connected;
        let returns = self
            .runner()
            .and_then(|id| self.session(id))
            .is_some_and(SessionRecord::effective_autostart);
        if returns && (live || !answers) {
            RunnerAfterRestart::ComesBack
        } else if answers && !live {
            RunnerAfterRestart::NotRunByApp
        } else {
            RunnerAfterRestart::StaysDown
        }
    }

    /// The running panes by kind, over every space.
    #[must_use]
    pub fn live_counts(&self) -> LiveCounts {
        let mut live = LiveCounts::default();
        for s in self.workspaces.iter().flat_map(|w| &w.sessions) {
            if self.is_running(s.id) {
                match s.kind {
                    SessionKind::Agent(_) => live.agents += 1,
                    SessionKind::Shell => live.shells += 1,
                    SessionKind::Command => live.commands += 1,
                    SessionKind::Service => live.services += 1,
                }
            }
        }
        live
    }

    /// What a restart of the tmux server would end and start now, over
    /// every space. `wall` decides whether background work still holds
    /// an agent.
    #[must_use]
    pub fn restart_cost(&self, wall: SystemTime) -> RestartCost {
        let mut cost = RestartCost {
            live: self.live_counts(),
            ..RestartCost::default()
        };
        let runner = self.runner();
        for s in self.workspaces.iter().flat_map(|w| &w.sessions) {
            let running = self.is_running(s.id);
            let card = self.card_state(s.id);
            if card == CardState::WaitingOnYou {
                cost.waiting.push(s.name.clone());
            } else if matches!(s.kind, SessionKind::Agent(_))
                && running
                && (matches!(card, CardState::Working | CardState::Starting)
                    || s.held_until().is_some_and(|t| t > wall))
            {
                cost.mid_turn.push(s.name.clone());
            }
            if s.kind == SessionKind::Service && s.effective_autostart() && Some(s.id) != runner {
                cost.starts_again.push(s.name.clone());
            }
        }
        cost.reviews_paused = self.workflows().filter(|r| r.state.waiting()).count();
        let mut open_attempts = 0;
        let mut tickets = Vec::new();
        for t in &self.dispatch.status.tickets {
            let open = t.attempts.iter().filter(|a| attempt_open(a)).count();
            if open == 0 {
                continue;
            }
            open_attempts += open;
            let source = ticket_source(t);
            let name = if source.is_empty() { &t.id } else { &source };
            tickets.push(format!("{name} {}", t.title));
        }
        if runner.is_some() || self.dispatch.connected || open_attempts > 0 {
            cost.dispatch = Some(DispatchCost {
                runner: self.runner_after_restart(),
                open_attempts,
                tickets,
            });
        }
        cost
    }

    /// Why a restart of the tmux server would be refused now, if it
    /// would: this instance does not own the server, there is no host,
    /// or one is under way.
    #[must_use]
    pub fn host_restart_refusal(&self) -> Option<String> {
        if self.read_only {
            return Some("cannot restart the tmux server: another Switchboard owns it".to_owned());
        }
        self.host_unavailable("restart", "the tmux server")
    }

    /// The owner's confirmed restart. Waiting reviews pause so no file
    /// arriving later prompts an agent, queued Codex launches are
    /// dropped, and the runner's standing is read before the snapshot
    /// loses its pane. The saves go out ahead of the shutdown.
    pub(super) fn restart_host(&mut self, now: Clock, out: &mut Out) {
        if let Some(why) = self.host_restart_refusal() {
            self.error(why);
            return;
        }
        let waiting: Vec<_> = self
            .workflows()
            .filter(|r| r.state.waiting())
            .map(|r| r.id)
            .collect();
        for id in waiting {
            self.pause_workflow(id, HOST_RESTART_PAUSE, now, out);
        }
        for id in std::mem::take(&mut self.codex_queue) {
            self.end_flight(id);
            self.clear_pending_launch(id, out);
            self.first_prompts.retain(|(r, _)| *r != id);
        }
        self.host_restarting = Some(self.runner_after_restart());
        self.host_restart_until = None;
        out.push(Effect::ShutDownHost);
    }

    /// The shutdown's answer. Gone: the reconcile over an empty server,
    /// with the other trusted autostart services launched and the runner
    /// queued if its record still says to come back. Not gone: nothing starts.
    pub(super) fn host_shut_down(&mut self, result: Result<(), String>, now: Clock, out: &mut Out) {
        let Some(at_click) = self.host_restarting.take() else {
            return;
        };
        if let Err(e) = result {
            self.error(format!(
                "the old tmux server has not exited ({e}); restart again once it has"
            ));
            return;
        }
        // This list must launch nothing itself, even as the first one to
        // succeed: the runner waits below.
        self.reconciled = true;
        self.host_listed(Vec::new(), HashMap::new(), now, out);
        self.prompted.clear();
        self.dialogs.clear();
        let comes_back = at_click != RunnerAfterRestart::NotRunByApp
            && self
                .runner()
                .and_then(|id| self.session(id))
                .is_some_and(SessionRecord::effective_autostart);
        if comes_back {
            // Queued behind a Stop, so it launches on the first silent
            // status after `RUNNER_LET_GO`: the old runner may still hold
            // `runner.lock`.
            self.dispatch.runner_stop = RunnerStop::Stopping { since: now.mono };
            self.runner_start(now, out);
        } else {
            self.dispatch.runner_stop = RunnerStop::None;
        }
        self.autostart_services(self.runner(), now, out);
        self.info("The tmux server was restarted; no agent was resumed", now);
    }
}

/// The host spec for a record's own `Launch`. Scrollback is left for the
/// app, which knows the data directory.
#[must_use]
pub(super) fn spawn_spec(record: &SessionRecord) -> SpawnSpec {
    let command = match &record.launch {
        Launch::Shell => None,
        Launch::Argv(argv) => Some(argv.clone()),
        Launch::Command { command, shell } => {
            Some(vec![shell.clone(), "-lc".into(), command.clone()])
        }
    };
    SpawnSpec {
        id: HostId(record.id.host_name()),
        cwd: record.cwd.clone(),
        command,
        env: vec![(RECORD_ID_ENV.into(), record.id.0.to_string())],
        hidden: Vec::new(),
        path_prefix: None,
        scrollback: None,
    }
}

/// `env` with the record id set exactly once (an agent launcher may have
/// added it already).
#[must_use]
pub(super) fn env_with_record_id(
    mut env: Vec<(String, String)>,
    id: RecordId,
) -> Vec<(String, String)> {
    env.retain(|(k, _)| k != RECORD_ID_ENV);
    env.push((RECORD_ID_ENV.into(), id.0.to_string()));
    env
}
