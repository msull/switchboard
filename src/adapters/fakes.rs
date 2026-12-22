//! Test doubles for every port, for the UI and integration tests (core
//! tests need none: the core does no I/O). `FakeSecrets` is also the
//! secret store off macOS. Each is a plain struct with public fields so
//! tests can script results.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::app::Services;
use crate::core::{
    AgentKind, ProjectId, RECORD_ID_ENV, RecordId, ResumeHandle, Settings, Views, Workspace,
};
use crate::ports::agent::{AgentLaunch, AgentLauncher};
use crate::ports::changes::{
    BaseKind, BranchChanges, Changes, FileDiff, FileStat, WorkBase, WorkingChanges,
};
use crate::ports::control::{OpLine, Operations};
use crate::ports::controller::{Controller, ControllerEvent};
use crate::ports::dispatch::{
    Body as DispatchBody, DispatchPort, EventView, EventsView, PathsView, Reply as DispatchReply,
    Status,
};
use crate::ports::events::{EventSource, SessionEvent};
use crate::ports::host::{
    HostId, HostInfo, HostList, HostStatus, PipeStart, ProcessHost, SpawnSpec,
};
use crate::ports::opener::Opener;
use crate::ports::project_config::{ProjectConfig, ProjectConfigReader};
use crate::ports::remote::{Advertisement, Advertiser, Identity, PairedDevice, RemoteStore};
use crate::ports::store::{Loaded, Store, StoreError};
use crate::ports::transcript::{Conversation, TranscriptReader, TranscriptVersion};

/// The tmux socket path for a test whose temp folder is `dir`:
/// `dir/switchboard-test-s`. The socket lives in the folder so the
/// folder's removal takes the file with it (tmux never unlinks its socket
/// when the server exits). The folder is already unique, so the name needs
/// no pid or counter.
///
/// # Panics
///
/// When the path is over 103 bytes, the macOS limit for a socket path. A
/// path that long makes tmux's smoke test fail, which the harnesses treat
/// as "tmux unusable here" and skip; failing here keeps a long `TMPDIR`
/// from silently hiding tests.
#[must_use]
pub fn test_tmux_socket(dir: &Path) -> String {
    let path = dir
        .join("switchboard-test-s")
        .to_string_lossy()
        .into_owned();
    assert!(
        path.len() <= 103,
        "test tmux socket path is {} bytes, over the 103-byte limit: {path}",
        path.len()
    );
    path
}

/// Every port as its fake's default, Dispatch included, and no wake
/// socket. Tests name the fields they script and take the rest from
/// here with struct update syntax.
#[must_use]
pub fn services() -> Services {
    Services {
        store: Box::new(MemoryStore::default()),
        host: Arc::new(FakeHost::default()),
        events: Box::new(FakeEvents),
        agents: Box::new(FakeAgents),
        opener: Box::new(FakeOpener::default()),
        remote: Box::new(FakeRemoteStore::default()),
        advertiser: Box::new(FakeAdvertiser::default()),
        transcripts: Arc::new(FakeTranscripts::default()),
        secrets: std::sync::Arc::new(FakeSecrets::default()),
        project_config: Box::new(FakeProjectConfig),
        standing: Box::new(FakeStanding::default()),
        items: Box::new(FakeItems::default()),
        owed: Box::new(FakeOwed::default()),
        round_files: Box::new(FakeRoundFiles),
        changes: Arc::new(FakeChanges::default()),
        working: Arc::new(FakeWorking::default()),
        artifacts: Box::new(FakeArtifacts),
        controller: Box::new(FakeController),
        operations: Box::new(FakeOperations::default()),
        dispatch: Some(Box::new(FakeDispatch::default())),
        wake: None,
        updates: Arc::new(FakeUpdates::default()),
        paired_hosts: Box::new(FakePairedHosts::default()),
        host_link: Box::new(FakeHostLink::default()),
        evidence: Box::new(FakeEvidence::default()),
    }
}

/// `paired-hosts.json` in memory, shared so a test can read back what
/// was saved or pre-fill what loads.
#[derive(Debug, Clone, Default)]
pub struct FakePairedHosts(pub Arc<Mutex<FakePairedHostsState>>);

#[derive(Debug, Default)]
pub struct FakePairedHostsState {
    pub hosts: Vec<crate::ports::paired_hosts::PairedHost>,
    /// Every load and save fails with this message.
    pub fail: Option<String>,
    pub saves: usize,
}

impl FakePairedHosts {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakePairedHostsState> {
        self.0.lock().expect("fake paired hosts lock")
    }
}

impl crate::ports::paired_hosts::HostStore for FakePairedHosts {
    fn load(&self) -> Result<Vec<crate::ports::paired_hosts::PairedHost>, String> {
        let state = self.state();
        state.fail.clone().map_or(Ok(state.hosts.clone()), Err)
    }
    fn save(&self, hosts: &[crate::ports::paired_hosts::PairedHost]) -> Result<(), String> {
        let mut state = self.state();
        if let Some(e) = &state.fail {
            return Err(e.clone());
        }
        state.hosts = hosts.to_vec();
        state.saves += 1;
        Ok(())
    }
}

/// A picture reader that answers with what the test put under a path;
/// one it has nothing for stays unanswered.
#[derive(Debug, Clone, Default)]
pub struct FakeEvidence(pub Arc<Mutex<FakeEvidenceState>>);

#[derive(Debug, Default)]
pub struct FakeEvidenceState {
    pub files: HashMap<PathBuf, Result<crate::ports::evidence::FileBody, String>>,
    /// Every read asked for, oldest first.
    pub asked: Vec<crate::ports::evidence::EvidenceRequest>,
    /// What the next `poll` hands over.
    pub done: Vec<crate::ports::evidence::EvidenceRead>,
}

impl FakeEvidence {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakeEvidenceState> {
        self.0.lock().expect("fake evidence lock")
    }
}

impl crate::ports::evidence::EvidenceReader for FakeEvidence {
    fn read(&self, request: crate::ports::evidence::EvidenceRequest) {
        let mut s = self.state();
        if let Some(result) = s.files.get(&request.path).cloned() {
            s.done.push(crate::ports::evidence::EvidenceRead {
                ticket: request.ticket.clone(),
                key: request.key.clone(),
                result,
            });
        }
        s.asked.push(request);
    }
    fn poll(&self) -> Vec<crate::ports::evidence::EvidenceRead> {
        std::mem::take(&mut self.state().done)
    }
}

/// A host link that records what it was asked and reports what the
/// test queued. A lookup or a pairing answers at once with `found` or
/// `paired` when set.
#[derive(Debug, Clone, Default)]
pub struct FakeHostLink(pub Arc<Mutex<FakeHostLinkState>>);

#[derive(Debug, Default)]
pub struct FakeHostLinkState {
    pub lookups: Vec<Vec<String>>,
    pub pairs: Vec<crate::ports::paired_hosts::PairRequest>,
    pub reads: Vec<(uuid::Uuid, String)>,
    /// The hosts whose listing was asked for once.
    pub lists: Vec<uuid::Uuid>,
    /// The projects asked for once, by host.
    pub projects: Vec<(uuid::Uuid, Vec<String>)>,
    /// The files asked for: host, ticket and key.
    pub fetches: Vec<(uuid::Uuid, String, String)>,
    /// Every follow set it was given, oldest first.
    pub follows: Vec<Vec<crate::ports::paired_hosts::HostWatch>>,
    pub found: Option<Result<crate::ports::paired_hosts::FoundHost, String>>,
    pub paired: Option<Result<crate::ports::paired_hosts::PairedHost, String>>,
    /// What the next `poll` hands over.
    pub events: Vec<crate::ports::paired_hosts::HostEvent>,
}

impl FakeHostLink {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakeHostLinkState> {
        self.0.lock().expect("fake host link lock")
    }
}

impl crate::ports::paired_hosts::HostLink for FakeHostLink {
    fn lookup(&self, addresses: Vec<String>) {
        let mut s = self.state();
        s.lookups.push(addresses);
        if let Some(found) = s.found.clone() {
            s.events
                .push(crate::ports::paired_hosts::HostEvent::Found(found));
        }
    }
    fn pair(&self, request: crate::ports::paired_hosts::PairRequest) {
        let mut s = self.state();
        s.pairs.push(request);
        if let Some(paired) = s.paired.clone() {
            s.events
                .push(crate::ports::paired_hosts::HostEvent::Paired(paired));
        }
    }
    fn read(&self, host: crate::ports::paired_hosts::PairedHost, ticket: String) {
        self.state().reads.push((host.server_id, ticket));
    }
    fn list(&self, host: crate::ports::paired_hosts::PairedHost) {
        self.state().lists.push(host.server_id);
    }
    fn read_projects(&self, host: crate::ports::paired_hosts::PairedHost, projects: Vec<String>) {
        self.state().projects.push((host.server_id, projects));
    }
    fn fetch(&self, host: crate::ports::paired_hosts::PairedHost, ticket: String, key: String) {
        self.state().fetches.push((host.server_id, ticket, key));
    }
    fn follow(&self, watches: Vec<crate::ports::paired_hosts::HostWatch>) {
        self.state().follows.push(watches);
    }
    fn poll(&self) -> Vec<crate::ports::paired_hosts::HostEvent> {
        std::mem::take(&mut self.state().events)
    }
}

/// A release source that answers what the test put in it and records
/// what was fetched and installed.
#[derive(Debug)]
pub struct FakeUpdates {
    pub latest: Mutex<Result<Option<crate::ports::updates::Release>, String>>,
    /// What `download` answers; the release fetched is recorded.
    pub staged: Mutex<Result<PathBuf, String>>,
    pub downloaded: Mutex<Vec<crate::ports::updates::Release>>,
    pub installed: Mutex<Vec<PathBuf>>,
}

impl Default for FakeUpdates {
    fn default() -> Self {
        Self {
            latest: Mutex::new(Ok(None)),
            staged: Mutex::new(Ok(PathBuf::from("/tmp/staged/Switchboard.app"))),
            downloaded: Mutex::new(Vec::new()),
            installed: Mutex::new(Vec::new()),
        }
    }
}

impl crate::ports::updates::UpdateSource for FakeUpdates {
    fn latest(&self) -> Result<Option<crate::ports::updates::Release>, String> {
        self.latest.lock().unwrap().clone()
    }

    fn download(&self, release: &crate::ports::updates::Release) -> Result<PathBuf, String> {
        self.downloaded.lock().unwrap().push(release.clone());
        self.staged.lock().unwrap().clone()
    }

    fn install(&self, staged: &Path) -> Result<(), String> {
        self.installed.lock().unwrap().push(staged.to_path_buf());
        Ok(())
    }
}

/// In-memory store. Saves are not recorded: the core's `Effect::Save`
/// is what tests assert on, so a save here only succeeds or fails.
#[derive(Debug, Default)]
pub struct MemoryStore {
    pub initial: Loaded,
    pub lock_result: Option<bool>,
}

impl Store for MemoryStore {
    fn lock(&mut self) -> Result<bool, StoreError> {
        Ok(self.lock_result.unwrap_or(true))
    }
    fn load_all(&self) -> Result<Loaded, StoreError> {
        Ok(self.initial.clone())
    }
    fn save(&self, _workspace: &Workspace) -> Result<(), StoreError> {
        Ok(())
    }
    fn delete(&self, _id: ProjectId) -> Result<(), StoreError> {
        Ok(())
    }
    fn save_settings(&self, _settings: &Settings) -> Result<(), StoreError> {
        Ok(())
    }
    fn save_views(&self, _views: &Views) -> Result<(), StoreError> {
        Ok(())
    }
    fn data_dir(&self) -> PathBuf {
        std::env::temp_dir().join("switchboard-fake")
    }
}

/// Scripted host: `statuses` is what `list` returns. Shared handles so
/// tests keep a reference.
#[derive(Debug, Default)]
pub struct FakeHostState {
    pub statuses: Vec<HostStatus>,
    pub pipes: HashMap<HostId, PipeStart>,
    /// Every write fails with this message (a pane that died).
    pub fail_write: Option<String>,
    /// What `snapshot` returns per pane; unknown panes read as empty.
    pub snapshots: HashMap<HostId, String>,
    /// Every spec `spawn` was given, oldest first.
    pub spawned: Vec<SpawnSpec>,
    /// Every line `write_line` put in a pane, oldest first.
    pub written: Vec<(HostId, String)>,
    /// Every text `send_typed` put in a pane, oldest first, apart from
    /// `written`.
    pub typed: Vec<(HostId, String)>,
    /// Every raw `write` into a pane, oldest first: keys as well as
    /// the bytes of each line.
    pub keys: Vec<(HostId, Vec<u8>)>,
    /// The next `snapshot` panics, once: a read that blows up.
    pub panic_snapshot: bool,
    /// How long `list`, `snapshot` and each `write` take: a slow tmux.
    /// A line is two writes, so it takes twice this.
    pub delay: Duration,
    /// What `server_pid` answers: the running server's pid, or `None`
    /// for no server.
    pub server_pid: Option<u32>,
    /// `server_pid` fails with this message instead.
    pub fail_server_pid: Option<String>,
    /// How many times `server_pid` was asked.
    pub server_pid_asked: usize,
    /// How many times `shut_down` was called.
    pub shutdowns: usize,
    /// `shut_down` fails with this message (a server that would not exit).
    pub fail_shutdown: Option<String>,
    /// Every `hide_env` call, oldest first: the session, the names to
    /// remove and the names to keep.
    pub hide_env_calls: Vec<(HostId, Vec<String>, Vec<String>)>,
}

#[derive(Debug, Clone, Default)]
pub struct FakeHost(pub Arc<Mutex<FakeHostState>>);

impl FakeHost {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakeHostState> {
        self.0.lock().expect("fake host lock")
    }

    /// Sleeps outside the lock, so a test can read the state meanwhile.
    fn take_time(&self) {
        let delay = self.state().delay;
        std::thread::sleep(delay);
    }
}

impl ProcessHost for FakeHost {
    fn probe(&self) -> Result<HostInfo, String> {
        Ok(HostInfo {
            description: "fake host".into(),
            persistent: true,
        })
    }
    fn list(&self) -> std::io::Result<Vec<HostStatus>> {
        self.take_time();
        Ok(self.state().statuses.clone())
    }
    fn list_with_pipes(&self) -> std::io::Result<HostList> {
        Ok(HostList {
            statuses: self.list()?,
            pipes: self.state().pipes.clone(),
        })
    }
    fn spawn(&self, spec: &SpawnSpec) -> std::io::Result<()> {
        self.state().spawned.push(spec.clone());
        Ok(())
    }
    fn hide_env(&self, id: &HostId, hidden: &[String], keep: &[String]) -> std::io::Result<()> {
        self.state()
            .hide_env_calls
            .push((id.clone(), hidden.to_vec(), keep.to_vec()));
        Ok(())
    }
    fn status(&self, id: &HostId) -> std::io::Result<HostStatus> {
        self.state()
            .statuses
            .iter()
            .find(|s| &s.id == id)
            .cloned()
            .ok_or_else(|| std::io::Error::other("no such session"))
    }
    fn snapshot(&self, id: &HostId, _lines: Option<usize>) -> std::io::Result<String> {
        self.take_time();
        // Taken in its own statement so the guard is dropped before the
        // panic, which would otherwise poison the fake for the test.
        let boom = std::mem::take(&mut self.state().panic_snapshot);
        assert!(!boom, "snapshot panicked on purpose");
        Ok(self.state().snapshots.get(id).cloned().unwrap_or_default())
    }
    fn write(&self, id: &HostId, bytes: &[u8]) -> std::io::Result<()> {
        self.take_time();
        if let Some(e) = &self.state().fail_write {
            return Err(std::io::Error::other(e.clone()));
        }
        self.state().keys.push((id.clone(), bytes.to_vec()));
        Ok(())
    }
    fn write_line(&self, id: &HostId, text: &str) -> std::io::Result<()> {
        self.write(id, text.as_bytes())?;
        self.write(id, b"\r")?;
        self.state().written.push((id.clone(), text.to_owned()));
        Ok(())
    }
    fn send_typed(&self, id: &HostId, text: &str) -> std::io::Result<()> {
        self.write(id, text.as_bytes())?;
        self.write(id, b"\r")?;
        self.state().typed.push((id.clone(), text.to_owned()));
        Ok(())
    }
    fn server_pid(&self) -> std::io::Result<Option<u32>> {
        let mut state = self.state();
        state.server_pid_asked += 1;
        match &state.fail_server_pid {
            Some(e) => Err(std::io::Error::other(e.clone())),
            None => Ok(state.server_pid),
        }
    }
    fn kill(&self, _id: &HostId) -> std::io::Result<()> {
        Ok(())
    }
    fn shut_down(&self) -> std::io::Result<()> {
        let mut state = self.state();
        state.shutdowns += 1;
        if let Some(e) = &state.fail_shutdown {
            return Err(std::io::Error::other(e.clone()));
        }
        state.statuses.clear();
        Ok(())
    }
    fn attach_command(&self, id: &HostId) -> Vec<String> {
        vec!["fake-attach".into(), id.0.clone()]
    }
}

/// No hook events, ever.
#[derive(Debug, Default)]
pub struct FakeEvents;

impl EventSource for FakeEvents {
    fn poll(&mut self) -> Vec<SessionEvent> {
        Vec::new()
    }
    fn checkpoint(&mut self) {}
}

/// A branch's changes as a test sets them, whatever is asked.
#[derive(Debug, Default, Clone)]
pub struct FakeChanges {
    pub changes: Changes,
    /// Each file's diff by path; a missing path answers `Err("no diff")`.
    pub diffs: HashMap<String, FileDiff>,
}

impl BranchChanges for FakeChanges {
    fn read(&self, _dir: &Path, _base: &str, _head: &str) -> Result<Changes, String> {
        Ok(self.changes.clone())
    }
    fn diff(
        &self,
        _dir: &Path,
        _base: &str,
        _head: &str,
        path: &str,
        _old_path: Option<&str>,
    ) -> Result<FileDiff, String> {
        self.diffs
            .get(path)
            .cloned()
            .ok_or_else(|| "no diff".to_owned())
    }
}

/// A working copy as a test sets it: the base answered for any
/// directory, the counts of the asked paths it holds, and each file's
/// diff by path. The paths asked for are recorded.
#[derive(Debug)]
pub struct FakeWorking {
    pub base: Result<WorkBase, String>,
    pub stats: Vec<FileStat>,
    pub diffs: HashMap<String, FileDiff>,
    pub asked: Mutex<Vec<Vec<String>>>,
}

impl Default for FakeWorking {
    fn default() -> Self {
        Self {
            base: Err("not a git repository".to_owned()),
            stats: Vec::new(),
            diffs: HashMap::new(),
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl FakeWorking {
    /// A working copy at `top` on a branch split from `origin/main`.
    #[must_use]
    pub fn at(top: &Path, sha: &str) -> Self {
        Self {
            base: Ok(WorkBase {
                sha: sha.to_owned(),
                kind: BaseKind::Branch("origin/main".to_owned()),
                top: top.to_path_buf(),
            }),
            ..Self::default()
        }
    }
}

impl WorkingChanges for FakeWorking {
    fn work_base(&self, _dir: &Path, _since: Option<SystemTime>) -> Result<WorkBase, String> {
        self.base.clone()
    }
    fn work_stats(
        &self,
        _top: &Path,
        _base: &str,
        paths: &[String],
    ) -> Result<Vec<FileStat>, String> {
        self.asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(paths.to_vec());
        Ok(self
            .stats
            .iter()
            .filter(|f| paths.contains(&f.path))
            .cloned()
            .collect())
    }
    fn work_diff(&self, _top: &Path, _base: &str, path: &str) -> Result<FileDiff, String> {
        self.diffs
            .get(path)
            .cloned()
            .ok_or_else(|| "no diff".to_owned())
    }
}

/// Dispatch as a test sets it: a status to answer with (none means no
/// runner).
#[derive(Debug, Default, Clone)]
pub struct FakeDispatch {
    pub status: Option<Status>,
    /// Answer from the app's port thread, as the real socket does.
    pub blocks: bool,
    /// The log `events` reads, every ticket's.
    pub events: Vec<EventView>,
    /// The paths a single-ticket reply carries.
    pub paths: PathsView,
    /// The text an artifact read answers, by path; any other path is
    /// `no such file`, and a text over `FILE_TEXT_MAX` is refused with
    /// its size, as Dispatch refuses it.
    pub artifacts: HashMap<PathBuf, String>,
    /// What a usage read answers, by ticket; any other ticket is
    /// answered as a runner from before usage was served.
    pub usage: HashMap<String, dispatch_control::UsageView>,
    /// What `build_on_disk` answers.
    pub on_disk: Option<dispatch_control::BuildId>,
    /// What a brief answers, by project; any other is `no such project`.
    pub briefs: HashMap<String, dispatch_control::BriefView>,
    /// The owner-channel messages, shared so a test can mark one typed.
    /// An ask to a project whose status shows no supervisor session is
    /// refused as the runner refuses it.
    pub asks: Arc<Mutex<Vec<dispatch_control::AskView>>>,
    /// The device each message was sent from, by id: a status read or a
    /// withdraw with another device answers as an unknown id does.
    pub ask_devices: Arc<Mutex<HashMap<String, Option<String>>>>,
    /// Every call made, in order, shared so a test can read it back.
    pub calls: Arc<Mutex<Vec<DispatchBody>>>,
    /// Hold the answer to each ticket command (decide, resume, close,
    /// park) until the test sends one `()`; a dropped sender holds
    /// nothing. Set `blocks` too, or the app waits with it.
    pub hold: Option<Arc<Mutex<std::sync::mpsc::Receiver<()>>>>,
    /// The reasons the next calls fail with, oldest first, one per call
    /// that is not a status.
    pub fail_calls: Arc<Mutex<Vec<String>>>,
    /// Ticket commands break the connection instead of being answered,
    /// after they were recorded.
    pub lose_commands: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeDispatch {
    /// The reply the test scripted for a call, if any; blocks a ticket
    /// command until the test releases it.
    fn scripted_reply(&self, body: &DispatchBody) -> Option<std::io::Result<DispatchReply>> {
        let command = matches!(
            body,
            DispatchBody::Decide { .. }
                | DispatchBody::Resume { .. }
                | DispatchBody::Close { .. }
                | DispatchBody::Park { .. }
        );
        if command && let Some(hold) = &self.hold {
            let _ = hold.lock().unwrap().recv();
        }
        if command && self.lose_commands.load(std::sync::atomic::Ordering::SeqCst) {
            return Some(Err(std::io::Error::other("connection reset")));
        }
        let mut fails = self.fail_calls.lock().unwrap();
        (!matches!(body, DispatchBody::Status) && !fails.is_empty())
            .then(|| Ok(DispatchReply::failed(fails.remove(0))))
    }

    /// The text held for `path`, refused with its size past the bound
    /// as Dispatch refuses it, else `no such file`.
    fn artifact_reply(&self, path: &Path) -> DispatchReply {
        match self.artifacts.get(path) {
            None => DispatchReply::failed("no such file"),
            Some(text) if text.len() as u64 > dispatch_control::FILE_TEXT_MAX => {
                DispatchReply::failed(dispatch_control::too_large_reason(path, text.len() as u64))
            }
            Some(text) => DispatchReply::Artifact { text: text.clone() },
        }
    }

    /// The answer to a brief, an owner-channel call, a park or a
    /// report; `None` for any other body.
    fn owner_channel_reply(&self, status: &Status, body: &DispatchBody) -> Option<DispatchReply> {
        let ticket = |id: &str| status.tickets.iter().find(|t| t.id == id).cloned();
        Some(match body {
            DispatchBody::Brief { project } => self.briefs.get(project).cloned().map_or_else(
                || DispatchReply::failed("no such project"),
                DispatchReply::Brief,
            ),
            DispatchBody::SupervisorAsk {
                project,
                text,
                by,
                device,
            } => {
                let seated = status
                    .projects
                    .iter()
                    .find(|p| &p.name == project)
                    .and_then(|p| p.supervisor.as_ref())
                    .is_some_and(|s| s.session.is_some());
                if !seated {
                    return Some(DispatchReply::failed(format!(
                        "{}: {project} has no supervisor session",
                        dispatch_control::NO_SUPERVISOR
                    )));
                }
                let mut asks = self.asks.lock().unwrap();
                let view = dispatch_control::AskView {
                    id: format!("ask-{:012x}", asks.len() + 1),
                    project: project.clone(),
                    text: text.clone(),
                    by: by.clone(),
                    state: "queued".into(),
                    to: status
                        .projects
                        .iter()
                        .find(|p| &p.name == project)
                        .and_then(|p| p.supervisor.as_ref())
                        .and_then(|s| s.session.clone()),
                    ..Default::default()
                };
                asks.push(view.clone());
                self.ask_devices
                    .lock()
                    .unwrap()
                    .insert(view.id.clone(), device.clone());
                DispatchReply::Ask(view)
            }
            DispatchBody::SupervisorAskStatus {
                project,
                id,
                device,
            } => self.ask_of(project, id, device.as_deref()).map_or_else(
                || DispatchReply::failed("no such message: none of that id"),
                DispatchReply::Ask,
            ),
            DispatchBody::SupervisorAskWithdraw {
                project,
                id,
                device,
            } => match self.ask_of(project, id, Some(device)) {
                None => DispatchReply::failed("no such message: none of that id"),
                Some(a) if a.state == "withdrawn" => DispatchReply::Ask(a),
                Some(a) if a.state != "queued" => DispatchReply::failed(format!(
                    "{}: message {id} is {}",
                    dispatch_control::NOT_QUEUED,
                    a.state
                )),
                Some(_) => {
                    let mut asks = self.asks.lock().unwrap();
                    let a = asks.iter_mut().find(|a| &a.id == id).unwrap();
                    a.state = "withdrawn".into();
                    a.text.clear();
                    DispatchReply::Ask(a.clone())
                }
            },
            DispatchBody::Park { ticket: id, .. } => ticket(id).map_or_else(
                || DispatchReply::failed("no such ticket"),
                |mut t| {
                    t.state = "parking".into();
                    DispatchReply::Ticket(t)
                },
            ),
            DispatchBody::Report { ticket: id } => ticket(id).map_or_else(
                || DispatchReply::failed("no such ticket"),
                |t| DispatchReply::Report(serde_json::json!({ "id": t.id, "title": t.title })),
            ),
            _ => return None,
        })
    }

    /// Owner-channel message `id` of `project`, as the device `device`
    /// may see it: with a device, only one that device sent.
    fn ask_of(
        &self,
        project: &str,
        id: &str,
        device: Option<&str>,
    ) -> Option<dispatch_control::AskView> {
        let sent_by = self.ask_devices.lock().unwrap().get(id).cloned().flatten();
        if device.is_some_and(|d| sent_by.as_deref() != Some(d)) {
            return None;
        }
        self.asks
            .lock()
            .unwrap()
            .iter()
            .find(|a| a.project == project && a.id == id)
            .cloned()
    }

    /// The usage set for `ticket`, else the answer of a runner from
    /// before usage was served.
    fn usage_reply(&self, ticket: &str) -> DispatchReply {
        self.usage.get(ticket).cloned().map_or_else(
            || DispatchReply::failed("bad request: unknown variant `usage`"),
            DispatchReply::Usage,
        )
    }
}

impl DispatchPort for FakeDispatch {
    fn command(&self) -> PathBuf {
        PathBuf::from("/opt/sb/dispatch")
    }
    fn data_dir(&self) -> PathBuf {
        PathBuf::from("/dispatch")
    }
    fn may_block(&self) -> bool {
        self.blocks
    }
    fn build_on_disk(&self) -> Option<dispatch_control::BuildId> {
        self.on_disk.clone()
    }
    #[allow(clippy::too_many_lines)] // one arm per body
    fn call(&mut self, body: &DispatchBody) -> std::io::Result<DispatchReply> {
        let Some(status) = &self.status else {
            return Err(std::io::Error::other("no runner"));
        };
        self.calls.lock().unwrap().push(body.clone());
        if let Some(reply) = self.scripted_reply(body) {
            return reply;
        }
        if let Some(reply) = self.owner_channel_reply(status, body) {
            return Ok(reply);
        }
        Ok(match body {
            DispatchBody::Status => DispatchReply::Status(status.clone()),
            DispatchBody::Ticket { id } => status
                .tickets
                .iter()
                .find(|t| &t.id == id)
                .cloned()
                .map_or_else(
                    || DispatchReply::failed("no such ticket"),
                    |mut t| {
                        t.paths = self.paths.clone();
                        for l in &mut t.lanes {
                            l.clone = Some(l.worktree.clone());
                        }
                        DispatchReply::Ticket(t)
                    },
                ),
            // The fake's events carry no ticket of their own: each is
            // every ticket's.
            DispatchBody::Events { since, .. } => {
                let events: Vec<EventView> = self
                    .events
                    .iter()
                    .filter(|e| e.seq > *since)
                    .cloned()
                    .collect();
                let last = events.iter().map(|e| e.seq).max().unwrap_or(*since);
                DispatchReply::Events(EventsView {
                    events,
                    last,
                    withdrawn: Vec::new(),
                })
            }
            DispatchBody::Usage { ticket } => self.usage_reply(ticket),
            DispatchBody::Artifact { path, .. } => self.artifact_reply(path),
            DispatchBody::Decide {
                ticket, decision, ..
            } => status
                .tickets
                .iter()
                .find(|t| &t.id == ticket)
                .and_then(|t| t.decisions.iter().find(|d| &d.id == decision))
                .cloned()
                .map_or_else(
                    || DispatchReply::failed("no such decision"),
                    DispatchReply::Decided,
                ),
            DispatchBody::Queue { order, .. } => DispatchReply::Queue {
                order: order.clone(),
            },
            DispatchBody::Take { .. } => DispatchReply::failed("takes are not faked"),
            DispatchBody::Worktrees { path, .. } => {
                DispatchReply::Worktrees(dispatch_control::WorktreesView {
                    root: path.clone().unwrap_or_else(|| status.worktrees.clone()),
                    ..Default::default()
                })
            }
            DispatchBody::Resume { ticket } => status
                .tickets
                .iter()
                .find(|t| &t.id == ticket)
                .cloned()
                .map_or_else(
                    || DispatchReply::failed("no such ticket"),
                    DispatchReply::Ticket,
                ),
            DispatchBody::Close { ticket, reason, .. } => status
                .tickets
                .iter()
                .find(|t| &t.id == ticket)
                .cloned()
                .map_or_else(
                    || DispatchReply::failed("no such ticket"),
                    |mut t| {
                        // As the runner answers: the intent written, the
                        // rest left to its next pass. A closed ticket
                        // whose trees were kept stays closed.
                        if t.state != "closed" {
                            t.state = "closing".into();
                            t.reason =
                                Some(reason.clone().unwrap_or_else(|| "closed by hand".into()));
                        }
                        t.closable = false;
                        DispatchReply::Ticket(t)
                    },
                ),
            DispatchBody::Brief { .. }
            | DispatchBody::SupervisorAsk { .. }
            | DispatchBody::SupervisorAskStatus { .. }
            | DispatchBody::SupervisorAskWithdraw { .. }
            | DispatchBody::Park { .. }
            | DispatchBody::Report { .. } => DispatchReply::failed("answered above"),
            // As the runner answers: the intent saved, the status at once.
            DispatchBody::SupervisorFresh { project } => {
                let mut status = status.clone();
                if let Some(s) = status
                    .projects
                    .iter_mut()
                    .find(|p| &p.name == project)
                    .and_then(|p| p.supervisor.as_mut())
                {
                    s.fresh_pending = true;
                }
                DispatchReply::Status(status)
            }
        })
    }
}

/// The operations log in memory, shared so a test can read it back.
#[derive(Debug, Default, Clone)]
pub struct FakeOperations {
    pub lines: Arc<Mutex<Vec<OpLine>>>,
    /// Every reply line fails to append (the disk went away between a
    /// command's run and its reply), request lines still land.
    pub fail_replies: Arc<std::sync::atomic::AtomicBool>,
}

impl Operations for FakeOperations {
    fn append(&mut self, line: &OpLine) -> std::io::Result<()> {
        if matches!(line, OpLine::Replied { .. })
            && self.fail_replies.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(std::io::Error::other("the log is not writable"));
        }
        self.lines.lock().unwrap().push(line.clone());
        Ok(())
    }
    fn find(&self, op: &str) -> Vec<OpLine> {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.op() == op)
            .cloned()
            .collect()
    }
}

/// No controller attached: no input, and the waiting count goes
/// nowhere.
#[derive(Debug, Default)]
pub struct FakeController;

impl Controller for FakeController {
    fn poll(&mut self) -> Vec<ControllerEvent> {
        Vec::new()
    }
    fn set_waiting(&mut self, _count: usize) {}
}

/// Composes deterministic command lines; never runs anything.
#[derive(Debug, Default)]
pub struct FakeAgents;

impl AgentLauncher for FakeAgents {
    fn available(&self, _kind: AgentKind) -> bool {
        true
    }
    fn prepare_launch(
        &self,
        kind: AgentKind,
        record: RecordId,
        name: &str,
        _cwd: &Path,
    ) -> Result<AgentLaunch, String> {
        let resume = match kind {
            AgentKind::ClaudeCode => Some(ResumeHandle::ClaudeCode {
                session_id: uuid::Uuid::new_v4(),
                transcript: None,
            }),
            AgentKind::Codex => None,
        };
        Ok(AgentLaunch {
            item_allow: None,
            item_allow_bare: None,
            argv: vec!["fake-agent".into(), kind.label().into(), name.into()],
            env: vec![(RECORD_ID_ENV.into(), record.0.to_string())],
            resume,
        })
    }
    fn prepare_resume(
        &self,
        handle: &ResumeHandle,
        record: RecordId,
        _name: &str,
        _cwd: &Path,
    ) -> Result<AgentLaunch, String> {
        Ok(AgentLaunch {
            item_allow: None,
            item_allow_bare: None,
            argv: vec!["fake-agent".into(), "resume".into(), handle.provider_id()],
            env: vec![(RECORD_ID_ENV.into(), record.0.to_string())],
            resume: Some(handle.clone()),
        })
    }
    fn transcript_exists(&self, _handle: &ResumeHandle) -> bool {
        true
    }
    fn discover(
        &self,
        _kind: AgentKind,
        _cwd: &Path,
        _since: SystemTime,
    ) -> Result<Option<ResumeHandle>, String> {
        Ok(None)
    }
    fn transcript_path(&self, handle: &ResumeHandle) -> Option<PathBuf> {
        handle.transcript().cloned()
    }
}

/// Records every hand-off instead of performing it.
#[derive(Debug, Default)]
pub struct FakeOpenerState {
    pub opened: Vec<PathBuf>,
    pub revealed: Vec<PathBuf>,
    pub edited: Vec<(String, PathBuf)>,
    pub terminals: Vec<(String, Vec<String>, PathBuf)>,
    pub raised: Vec<String>,
    /// Titles `raise_terminal` reports as existing.
    pub existing: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FakeOpener(pub Arc<Mutex<FakeOpenerState>>);

impl FakeOpener {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakeOpenerState> {
        self.0.lock().expect("fake opener lock")
    }
}

impl Opener for FakeOpener {
    fn open_default(&self, path: &Path) -> Result<(), String> {
        self.state().opened.push(path.to_path_buf());
        Ok(())
    }
    fn reveal(&self, path: &Path) -> Result<(), String> {
        self.state().revealed.push(path.to_path_buf());
        Ok(())
    }
    fn open_editor(&self, editor: &str, path: &Path) -> Result<(), String> {
        self.state()
            .edited
            .push((editor.into(), path.to_path_buf()));
        Ok(())
    }
    fn open_terminal(&self, title: &str, argv: &[String], cwd: &Path) -> Result<(), String> {
        self.state()
            .terminals
            .push((title.into(), argv.to_vec(), cwd.to_path_buf()));
        Ok(())
    }
    fn raise_terminal(&self, title: &str) -> Result<bool, String> {
        let mut s = self.state();
        s.raised.push(title.into());
        Ok(s.existing.iter().any(|t| t == title))
    }
}

/// The identity and device files in memory, shared so a test can read
/// back what the app saved or pre-fill what it loads.
#[derive(Debug, Clone, Default)]
pub struct FakeRemoteStore(pub Arc<Mutex<FakeRemoteState>>);

#[derive(Debug, Default)]
pub struct FakeRemoteState {
    pub identity: Option<Identity>,
    pub devices: Vec<PairedDevice>,
    /// Every load and save fails with this message.
    pub fail: Option<String>,
    /// Saving the identity alone fails with this message.
    pub fail_save_identity: Option<String>,
    /// Saving the devices alone fails with this message.
    pub fail_save_devices: Option<String>,
}

impl FakeRemoteStore {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakeRemoteState> {
        self.0.lock().expect("fake remote store lock")
    }
}

impl RemoteStore for FakeRemoteStore {
    fn load_identity(&self) -> Result<Option<Identity>, String> {
        let state = self.state();
        state.fail.clone().map_or(Ok(state.identity.clone()), Err)
    }
    fn save_identity(&self, identity: &Identity) -> Result<(), String> {
        let mut state = self.state();
        if let Some(e) = state.fail.as_ref().or(state.fail_save_identity.as_ref()) {
            return Err(e.clone());
        }
        state.identity = Some(identity.clone());
        Ok(())
    }
    fn load_devices(&self) -> Result<Vec<PairedDevice>, String> {
        let state = self.state();
        state.fail.clone().map_or(Ok(state.devices.clone()), Err)
    }
    fn save_devices(&self, devices: &[PairedDevice]) -> Result<(), String> {
        let mut state = self.state();
        if let Some(e) = state.fail.as_ref().or(state.fail_save_devices.as_ref()) {
            return Err(e.clone());
        }
        state.devices = devices.to_vec();
        Ok(())
    }
}

/// Secrets in memory, shared so a test can read back what the app stored.
#[derive(Debug, Clone, Default)]
pub struct FakeSecrets {
    values: Arc<Mutex<HashMap<String, String>>>,
    /// Every read fails while set, as a locked Keychain would.
    pub failing: Arc<std::sync::atomic::AtomicBool>,
    /// Every write fails while set, and reads go on.
    pub failing_writes: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeSecrets {
    pub fn state(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.values.lock().expect("fake secrets lock")
    }

    pub fn set_failing(&self, failing: bool) {
        self.failing
            .store(failing, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make writes fail while reads go on.
    pub fn set_failing_writes(&self, failing: bool) {
        self.failing_writes
            .store(failing, std::sync::atomic::Ordering::SeqCst);
    }
}

impl crate::ports::secrets::SecretStore for FakeSecrets {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the store is locked".into());
        }
        Ok(self.state().get(account).cloned())
    }
    fn set(&self, account: &str, value: &str) -> Result<(), String> {
        if self
            .failing_writes
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("the store refused the write".into());
        }
        self.state().insert(account.into(), value.into());
        Ok(())
    }
    fn delete(&self, account: &str) -> Result<(), String> {
        self.state().remove(account);
        Ok(())
    }
}

/// Serves one scripted conversation for every handle; `None` reads as
/// a missing transcript. Shared handles so a test can replace the
/// conversation under a running app, which moves the version.
#[derive(Debug, Default, Clone)]
pub struct FakeTranscripts {
    state: Arc<Mutex<FakeTranscriptState>>,
    /// While true, `read` waits, so a test can look at a read in flight.
    gate: Arc<Gate>,
}

/// A flag reads wait on while it is set.
#[derive(Debug, Default)]
struct Gate {
    closed: Mutex<bool>,
    opened: std::sync::Condvar,
}

#[derive(Debug, Default)]
pub struct FakeTranscriptState {
    pub conversation: Option<Conversation>,
    /// What `read_standing` serves when set, so a test can tell which
    /// read a caller asked for; otherwise it serves `conversation`.
    pub folded: Option<Conversation>,
    /// What a handle naming one of these files reads instead of
    /// `conversation`: a conversation the session has since left.
    pub at_path: HashMap<PathBuf, Conversation>,
    /// Bumped by every `set`, so a version names each conversation.
    pub version: u64,
}

impl FakeTranscripts {
    #[must_use]
    pub fn with(conversation: Conversation) -> Self {
        let fake = Self::default();
        fake.set(Some(conversation));
        fake
    }

    /// Replace the conversation every handle reads; the version moves.
    pub fn set(&self, conversation: Option<Conversation>) {
        let mut state = self.state.lock().expect("fake transcripts");
        state.conversation = conversation;
        state.version += 1;
    }

    /// What a handle naming `path` reads, instead of the conversation
    /// every other handle reads. The version does not move: a session's
    /// own conversation is unchanged.
    pub fn set_at(&self, path: PathBuf, conversation: Conversation) {
        let mut state = self.state.lock().expect("fake transcripts");
        state.at_path.insert(path, conversation);
    }

    /// Replace what a standing agent's read serves; the version moves.
    pub fn set_folded(&self, conversation: Option<Conversation>) {
        let mut state = self.state.lock().expect("fake transcripts");
        state.folded = conversation;
        state.version += 1;
    }

    /// Reads wait from here until `release`.
    pub fn hold(&self) {
        *self.gate.closed.lock().expect("fake transcripts") = true;
    }

    /// Let the reads waiting since `hold` go on.
    pub fn release(&self) {
        *self.gate.closed.lock().expect("fake transcripts") = false;
        self.gate.opened.notify_all();
    }
}

impl TranscriptReader for FakeTranscripts {
    fn read(&self, handle: &ResumeHandle) -> Result<Conversation, String> {
        if let Some(c) = handle.transcript().and_then(|p| {
            self.state
                .lock()
                .expect("fake transcripts")
                .at_path
                .get(p)
                .cloned()
        }) {
            return Ok(c);
        }
        {
            let closed = self.gate.closed.lock().expect("fake transcripts");
            let _open = self
                .gate
                .opened
                .wait_while(closed, |closed| *closed)
                .expect("fake transcripts");
        }
        self.state
            .lock()
            .expect("fake transcripts")
            .conversation
            .clone()
            .ok_or_else(|| "no transcript".to_owned())
    }
    fn read_standing(&self, handle: &ResumeHandle) -> Result<Conversation, String> {
        let folded = self.state.lock().expect("fake transcripts").folded.clone();
        match folded {
            Some(c) => Ok(c),
            None => self.read(handle),
        }
    }
    fn read_standing_masked(
        &self,
        handle: &ResumeHandle,
        mask: &dyn Fn(&str) -> String,
    ) -> Result<Conversation, String> {
        self.read_standing(handle).map(|c| c.masked(mask))
    }
    fn modified(&self, handle: &ResumeHandle) -> Option<SystemTime> {
        self.version(handle)?.modified
    }
    fn version(&self, _handle: &ResumeHandle) -> Option<TranscriptVersion> {
        let state = self.state.lock().expect("fake transcripts");
        // The set count as the size and the file time: the app reads a
        // conversation once per `set`.
        state.conversation.as_ref().map(|_| TranscriptVersion {
            size: state.version,
            modified: Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(state.version)),
        })
    }
    fn clone_all(&self, handle: &ResumeHandle) -> Result<ResumeHandle, String> {
        self.clone_before(handle, 0)
    }
    fn clone_before(&self, handle: &ResumeHandle, _before: usize) -> Result<ResumeHandle, String> {
        match handle {
            ResumeHandle::ClaudeCode { transcript, .. } => Ok(ResumeHandle::ClaudeCode {
                session_id: uuid::Uuid::new_v4(),
                transcript: transcript.clone(),
            }),
            ResumeHandle::Codex { .. } => Err("Codex sessions cannot be cloned".into()),
        }
    }
}

/// No project has a definition file; writes succeed and are dropped.
#[derive(Debug, Default)]
pub struct FakeProjectConfig;

impl ProjectConfigReader for FakeProjectConfig {
    fn read(&self, _root: &Path) -> Result<Option<ProjectConfig>, String> {
        Ok(None)
    }
    fn read_text(&self, _root: &Path) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn write_text(&self, _root: &Path, _text: &str) -> Result<(), String> {
        Ok(())
    }
    fn modified(&self, _root: &Path) -> Option<SystemTime> {
        None
    }
}

/// Standing directories in memory: the instructions text per
/// directory, and the writes made. Shared handles, so a test keeps a
/// clone to read and change it under a running app.
#[derive(Debug, Default, Clone)]
pub struct FakeStanding {
    pub files: Arc<Mutex<HashMap<PathBuf, String>>>,
    pub writes: Arc<Mutex<Vec<(PathBuf, String)>>>,
}

impl FakeStanding {
    /// Where the fake keeps its standing agents.
    pub const ROOT: &'static str = "/tmp/switchboard-fake/standing";

    fn hash(text: &str) -> String {
        format!("hash-{}", text.len())
    }
}

impl crate::ports::standing::StandingFiles for FakeStanding {
    fn prepare(
        &self,
        name: &str,
        _agent: crate::core::AgentKind,
        instructions: Option<&str>,
    ) -> Result<crate::ports::standing::PreparedStanding, String> {
        if !crate::core::standing::valid_standing_name(name) {
            return Err(format!("{name:?} is not a standing agent's name"));
        }
        let root = PathBuf::from(Self::ROOT);
        let dir = root.join(name);
        let mut files = self.files.lock().expect("fake standing");
        let text = match instructions {
            Some(text) => text.to_owned(),
            None => files.get(&dir).cloned().unwrap_or_default(),
        };
        files.insert(dir.clone(), text.clone());
        Ok(crate::ports::standing::PreparedStanding {
            dir,
            root,
            hash: Self::hash(&text),
        })
    }
    fn inspect(
        &self,
        dir: &Path,
        _agent: crate::core::AgentKind,
    ) -> crate::ports::standing::StandingState {
        crate::ports::standing::StandingState {
            hash: self
                .files
                .lock()
                .expect("fake standing")
                .get(dir)
                .map(|t| Self::hash(t)),
            handoff_at: None,
        }
    }
    fn read_instructions(
        &self,
        dir: &Path,
        _agent: crate::core::AgentKind,
    ) -> Result<Option<String>, String> {
        Ok(self.files.lock().expect("fake standing").get(dir).cloned())
    }
    fn write_instructions(
        &self,
        dir: &Path,
        _agent: crate::core::AgentKind,
        text: &str,
    ) -> Result<String, String> {
        self.files
            .lock()
            .expect("fake standing")
            .insert(dir.to_path_buf(), text.to_owned());
        self.writes
            .lock()
            .expect("fake standing")
            .push((dir.to_path_buf(), text.to_owned()));
        Ok(Self::hash(text))
    }
    fn refresh_base(
        &self,
        dir: &Path,
        _agent: crate::core::AgentKind,
    ) -> Result<Option<String>, String> {
        // The fake keeps only the owner's text, so there is no base to
        // change: the file stands as it was.
        Ok(self
            .files
            .lock()
            .expect("fake standing")
            .get(dir)
            .map(|t| Self::hash(t)))
    }
}

/// No round file is ever there; snapshots and removals succeed.
#[derive(Debug, Default, Clone)]
pub struct FakeRoundFiles;

impl crate::ports::round_files::RoundFiles for FakeRoundFiles {
    fn probe(&self, _path: &Path) -> Option<crate::ports::round_files::Probed> {
        None
    }
    fn snapshot(&self, _files: &[PathBuf], _dir: &Path, _note: Option<&str>) -> Result<(), String> {
        Ok(())
    }
    fn remove(&self, _files: &[PathBuf]) -> Result<(), String> {
        Ok(())
    }
    fn names(&self, _dir: &Path) -> Vec<String> {
        Vec::new()
    }
}

/// No declared output is ever found.
#[derive(Debug, Default, Clone)]
pub struct FakeArtifacts;

impl crate::ports::artifacts::ArtifactFinder for FakeArtifacts {
    fn find(&self, _cwd: &Path, _patterns: &[String], _since: SystemTime) -> Vec<PathBuf> {
        Vec::new()
    }
}

/// Bonjour as a log: `Some` for each advertisement, `None` for each
/// withdrawal, in order.
#[derive(Debug, Clone, Default)]
pub struct FakeAdvertiser(pub Arc<Mutex<Vec<Option<Advertisement>>>>);

impl FakeAdvertiser {
    pub fn log(&self) -> std::sync::MutexGuard<'_, Vec<Option<Advertisement>>> {
        self.0.lock().expect("fake advertiser lock")
    }

    /// The advertisement in force, if the last call was not a withdrawal.
    #[must_use]
    pub fn current(&self) -> Option<Advertisement> {
        self.log().last().cloned().flatten()
    }
}

impl Advertiser for FakeAdvertiser {
    fn advertise(&mut self, ad: &Advertisement) -> Result<(), String> {
        self.log().push(Some(ad.clone()));
        Ok(())
    }
    fn withdraw(&mut self) {
        self.log().push(None);
    }
}

/// Offer files in memory: what is offered, what a helper claimed, and
/// every offer written, in order. Shared handles, so a test plays the
/// hook helper beside a running app or core.
#[derive(Debug, Default, Clone)]
pub struct FakeOwed(pub Arc<Mutex<FakeOwedState>>);

/// What a `FakeOwed` holds.
#[derive(Debug, Default)]
pub struct FakeOwedState {
    /// The unclaimed offer standing for each record.
    pub offers: HashMap<RecordId, crate::ports::owed::OwedOffer>,
    /// The offer the helper claimed; none is written over it.
    pub taken: HashMap<RecordId, crate::ports::owed::OwedOffer>,
    /// Every offer that was put in `offers`, in order, kept after it goes.
    pub written: Vec<crate::ports::owed::OwedOffer>,
}

impl FakeOwed {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakeOwedState> {
        self.0.lock().expect("fake owed lock")
    }

    /// Claim `id`'s offer as the hook helper does.
    #[must_use = "`None` when there was nothing to claim"]
    pub fn claim(&self, id: RecordId) -> Option<crate::ports::owed::OwedOffer> {
        let mut state = self.state();
        let offer = state.offers.remove(&id)?;
        state.taken.insert(id, offer.clone());
        Some(offer)
    }
}

impl crate::ports::owed::OwedOffers for FakeOwed {
    fn offer(&self, id: RecordId, offer: Option<&crate::ports::owed::OwedOffer>) {
        let mut state = self.state();
        state.offers.remove(&id);
        if let Some(offer) = offer
            && !state.taken.contains_key(&id)
        {
            state.offers.insert(id, offer.clone());
            state.written.push(offer.clone());
        }
    }

    fn take_back(&self, id: RecordId) -> bool {
        let mut state = self.state();
        state.offers.remove(&id);
        state.taken.contains_key(&id)
    }

    fn drop_claim(&self, id: RecordId) {
        self.state().taken.remove(&id);
    }
}

/// Standing agents' items in memory, by lower-case name. `fail` makes
/// every save fail with its text. Shared handles, so a test keeps a
/// clone to read and change it under a running app.
#[derive(Debug, Default, Clone)]
pub struct FakeItems {
    pub stores: Arc<Mutex<HashMap<String, crate::core::items::ItemStore>>>,
    pub fail: Arc<Mutex<Option<String>>>,
}

impl crate::ports::items::StandingItems for FakeItems {
    fn load(&self, name: &str) -> Result<Option<crate::core::items::ItemStore>, String> {
        Ok(self
            .stores
            .lock()
            .expect("fake items")
            .get(&crate::core::items::agent_key(name))
            .cloned())
    }

    fn save(&self, name: &str, store: &crate::core::items::ItemStore) -> Result<(), String> {
        if let Some(e) = self.fail.lock().expect("fake items").clone() {
            return Err(e);
        }
        self.stores
            .lock()
            .expect("fake items")
            .insert(crate::core::items::agent_key(name), store.clone());
        Ok(())
    }
}
