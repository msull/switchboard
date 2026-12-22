//! Milestone 1 gate tests (design.md, "Milestones"): one test per gate
//! item, driving `SwitchboardApp` through `dispatch` and `poll_now` with
//! the real adapters the item needs and no egui at all.
//!
//! Real: `JsonStore` on a temp data dir, `TmuxHost` on a private
//! `switchboard-test-s` socket inside the temp dir (the server is killed
//! by a drop guard, and the socket file goes with the folder),
//! `HookLog` on the same data dir, `Agents::detect` with hook settings
//! pointing at the freshly built `switchboard-hook`. Fake: `FakeOpener`
//! stands in for Ghostty so "attach" is observable without windows.
//!
//! Tests that run a real agent are `#[ignore]`d; run one with
//!
//! ```sh
//! cargo test --locked --test gate -- --ignored claude_sessions_map_to_their_cards --nocapture
//! cargo test --locked --test gate -- --ignored hook_events_while_down_apply_in_order --nocapture
//! cargo test --locked --test gate -- --ignored codex_launches_bind_distinct_ids --nocapture
//! cargo test --locked --test gate -- --ignored multi_paragraph_send_submits_once --nocapture
//! cargo test --locked --test gate -- --ignored a_structured_answer_arrives_as_the_next_prompt --nocapture
//! cargo test --locked --test gate -- --ignored tmux_call_timings --nocapture
//! ```
//!
//! Interactive `claude` shows a trust dialog for a directory it has not
//! seen, and accepting writes `~/.claude.json`, so the Claude tests use a
//! throwaway subdirectory of `$HOME/code_repos`, which is already trusted
//! (spike 03). They add `"model": "haiku"` to the `--settings` file the
//! app hands Claude, so a turn costs a fraction of a cent. Interactive
//! `codex` blocks on an "update available" dialog and then a trust dialog
//! before writing its rollout; the Codex test answers both by writing
//! into its own panes. Trusting the throwaway directory leaves a
//! `[projects."<tmp>"]` entry in `~/.codex/config.toml`.

// Tests assert emptiness with `assert!` throughout.
#![allow(clippy::assert_is_empty)]

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use switchboard::SwitchboardApp;
use switchboard::adapters::agents::Agents;
use switchboard::adapters::fakes::{
    FakeAdvertiser, FakeController, FakeDispatch, FakeOpener, FakeOperations, FakeRemoteStore,
    FakeSecrets,
};
use switchboard::adapters::hooks::{HookLog, unix_millis, write_hook_settings};
use switchboard::adapters::project_config::FileConfigReader;
use switchboard::adapters::store::JsonStore;
use switchboard::adapters::tmux::TmuxHost;
use switchboard::adapters::transcript::ClaudeTranscripts;
use switchboard::app::Services;
use switchboard::core::{
    Activity, AgentKind, AppAction, AppCore, Approval, Ask, AskKind, CardLayout, CardState, Clock,
    Effect, Launch, Project, ProjectEnv, ProjectId, RecordId, ResumeHandle, SessionKind,
    SessionRecord, Workspace,
};
use switchboard::ports::agent::{AgentLaunch, AgentLauncher};
use switchboard::ports::events::{EventKind, EventSource, SessionEvent};
use switchboard::ports::host::{HostId, HostStatus, Liveness, ProcessHost, SpawnSpec};
use switchboard::ports::store::{Loaded, Store};
use uuid::Uuid;

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A temp data dir plus a private tmux server that dies with the guard.
struct Gate {
    tmp: tempfile::TempDir,
    data_dir: PathBuf,
    socket: String,
    tmux_conf: PathBuf,
    host: TmuxHost,
    opener: FakeOpener,
    hook_bin: PathBuf,
}

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = self.host.kill_server();
    }
}

impl Gate {
    /// `None` when tmux is unusable here, so CI without tmux stays green.
    fn new() -> Option<Self> {
        let tmp = tempfile::tempdir().expect("temp dir");
        let socket = switchboard::adapters::fakes::test_tmux_socket(tmp.path());
        let data_dir = tmp.path().join("data");
        let tmux_conf = data_dir.join("tmux.conf");
        TmuxHost::write_default_config(&tmux_conf).expect("tmux config");
        let host = TmuxHost::new(&socket, Some(tmux_conf.clone()));
        if let Err(e) = host.probe() {
            eprintln!("skipping gate test: {e}");
            return None;
        }
        if let Err(e) = host.smoke_test() {
            eprintln!("skipping gate test: cannot start a session here: {e}");
            let _ = host.kill_server();
            return None;
        }
        let hook_bin = PathBuf::from(env!("CARGO_BIN_EXE_switchboard-hook"));
        write_hook_settings(&data_dir, &hook_bin).expect("hook settings");
        Some(Self {
            tmp,
            data_dir,
            socket,
            tmux_conf,
            host,
            opener: FakeOpener::default(),
            hook_bin,
        })
    }

    /// An app on this data dir and server, as `main.rs` would build it.
    fn app(&self) -> SwitchboardApp {
        SwitchboardApp::with_services(Services {
            store: Box::new(JsonStore::new(self.data_dir.clone())),
            host: std::sync::Arc::new(self.host.clone()),
            events: Box::new(HookLog::new(&self.data_dir)),
            agents: Box::new(Agents::detect(&self.data_dir)),
            opener: Box::new(self.opener.clone()),
            transcripts: std::sync::Arc::new(ClaudeTranscripts),
            secrets: std::sync::Arc::new(FakeSecrets::default()),
            project_config: Box::new(FileConfigReader::new()),
            standing: Box::new(switchboard::adapters::standing::StandingDirs::new(
                self.data_dir.clone(),
            )),
            items: Box::new(switchboard::adapters::items::ItemFiles::new(
                self.data_dir.clone(),
            )),
            owed: Box::new(switchboard::adapters::owed::OwedFiles::new(
                self.data_dir.clone(),
            )),
            round_files: Box::new(switchboard::adapters::round_files::DiskRoundFiles),
            changes: std::sync::Arc::new(switchboard::adapters::git::GitChanges),
            working: std::sync::Arc::new(switchboard::adapters::git::GitChanges),
            artifacts: Box::new(switchboard::adapters::artifacts::DiskArtifacts),
            controller: Box::new(FakeController),
            operations: Box::new(FakeOperations::default()),
            remote: Box::new(FakeRemoteStore::default()),
            advertiser: Box::new(FakeAdvertiser::default()),
            dispatch: Some(Box::new(FakeDispatch::default())),
            wake: None,
            updates: std::sync::Arc::new(switchboard::adapters::fakes::FakeUpdates::default()),
            paired_hosts: Box::new(switchboard::adapters::paired_hosts::PairedHostFiles::new(
                self.data_dir.clone(),
            )),
            host_link: Box::new(switchboard::adapters::fakes::FakeHostLink::default()),
            evidence: Box::new(switchboard::adapters::fakes::FakeEvidence::default()),
        })
    }

    fn started(&self) -> SwitchboardApp {
        let mut app = self.app();
        app.start();
        app
    }

    /// A locked store on the data dir, for seeding records before start.
    /// Drop it before starting the app or the app comes up read-only.
    fn store(&self) -> JsonStore {
        let mut store = JsonStore::new(self.data_dir.clone());
        assert_eq!(store.lock(), Ok(true));
        store
    }

    /// A fresh directory under the temp root, canonicalized so it matches
    /// what tmux reports as the pane's path.
    fn work_dir(&self, name: &str) -> PathBuf {
        let dir = self.tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn list(&self) -> Vec<HostStatus> {
        self.host.list().expect("tmux list")
    }

    /// The record's pane text, or why tmux could not give it.
    fn capture(&self, id: RecordId) -> std::io::Result<String> {
        self.host.snapshot(&HostId(id.host_name()), Some(50))
    }

    fn snapshot(&self, id: RecordId) -> String {
        self.capture(id).unwrap_or_default()
    }

    /// Type `text` and press return in the record's own pane.
    fn type_line(&self, id: RecordId, text: &str) {
        let host = HostId(id.host_name());
        self.host.write(&host, text.as_bytes()).expect("send-keys");
        // Claude Code's input box needs a beat between text and return.
        std::thread::sleep(Duration::from_millis(300));
        self.host.write(&host, b"\r").expect("send-keys");
    }

    /// Sessions with a client attached, straight from tmux.
    fn attached_sessions(&self) -> Vec<String> {
        let out = Command::new("tmux")
            .args(["-S", &self.socket, "-f"])
            .arg(&self.tmux_conf)
            .args(["list-clients", "-F", "#{session_name}"])
            .output()
            .expect("tmux list-clients");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn events_log(&self) -> PathBuf {
        self.data_dir.join("events.log")
    }

    fn events_offset(&self) -> u64 {
        fs::read_to_string(self.data_dir.join("events.offset"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }
}

/// Waits for `ready` to hold, panicking with `what` after `timeout`.
fn poll_to(what: &str, timeout: Duration, ready: impl FnMut() -> bool) {
    assert!(holds_within(timeout, ready), "timed out waiting for {what}");
}

/// Checks `ready` every 25 ms until it holds or `timeout` passes, and
/// says which, so a caller can explain a timeout in its own words.
/// Every wait in this file comes down to this loop, so a slow machine
/// only makes a test slower, as long as the deadline is well past the
/// slowest case: a wait that covers a shell's start takes `SHELL_START`.
fn holds_within(timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}

/// Polls the app until `ready`, failing after `timeout`. `step` is the
/// least time between two of the app's polls, as the app's own once a
/// second is: a poll reads tmux and the hook log.
fn wait_until(
    app: &mut SwitchboardApp,
    what: &str,
    timeout: Duration,
    step: Duration,
    mut ready: impl FnMut(&SwitchboardApp) -> bool,
) {
    let mut next = Instant::now();
    poll_to(what, timeout, || {
        if Instant::now() < next {
            return false;
        }
        next = Instant::now() + step;
        app.poll_now();
        ready(app)
    });
}

/// Half a second of polls in which `marker` must not appear: a command
/// that must not have run.
fn never_appears(app: &mut SwitchboardApp, what: &str, marker: &Path) {
    hold(app, what, Duration::from_millis(500), |_| marker.exists());
}

/// Polls the app every `QUICK` for `window`, failing with `what` the
/// moment `never` holds: the windows in which nothing may happen.
fn hold(
    app: &mut SwitchboardApp,
    what: &str,
    window: Duration,
    mut never: impl FnMut(&SwitchboardApp) -> bool,
) {
    let end = Instant::now() + window;
    let mut next = Instant::now();
    // The deadline only backs up `end`, which always comes first.
    poll_to(what, window + Duration::from_secs(5), || {
        let now = Instant::now();
        if now >= next {
            next = now + QUICK;
            app.poll_now();
            assert!(!never(app), "{what}");
        }
        now >= end
    });
}

const QUICK: Duration = Duration::from_millis(100);
const SLOW: Duration = Duration::from_millis(500);
/// The deadline of a wait that covers a login shell reading its startup
/// files. The marker wait has timed out at 5 s under load, and this allows
/// for a slow shell start. It costs nothing unless the wait fails, and a
/// shell that starts late still runs keys typed before its first prompt
/// (`spikes/20261212-0758-early-keys`).
const SHELL_START: Duration = Duration::from_secs(60);

fn add_project(app: &mut SwitchboardApp, root: &Path) -> ProjectId {
    app.dispatch(AppAction::AddProject {
        name: "gate".into(),
        root: root.to_path_buf(),
    });
    app.core()
        .workspaces()
        .last()
        .expect("project added")
        .project
        .id
}

fn new_session(
    app: &mut SwitchboardApp,
    project: ProjectId,
    name: &str,
    kind: SessionKind,
    cwd: &Path,
) -> RecordId {
    app.dispatch(AppAction::NewSession {
        project,
        name: name.into(),
        kind,
        cwd: cwd.to_path_buf(),
        launch: Launch::Shell,
        outputs: Vec::new(),
    });
    app.core()
        .workspace(project)
        .and_then(|w| w.sessions.iter().find(|s| s.name == name))
        .expect("session record")
        .id
}

fn is_running(app: &SwitchboardApp, id: RecordId) -> bool {
    app.core()
        .host_status(id)
        .is_some_and(|h| matches!(h.liveness, Liveness::Running { .. }))
}

/// Polls until the record's pane reads as running. A successful spawn
/// leaves a placeholder that already does, so a timeout means the spawn
/// failed or tmux lists no live pane, and the message shows which. The
/// wait borrows `SHELL_START` as the file's generous deadline, not because
/// it is expected to last through a shell's start.
fn wait_shell_running(app: &mut SwitchboardApp, id: RecordId) {
    let running = holds_within(SHELL_START, || {
        app.poll_now();
        is_running(app, id)
    });
    assert!(
        running,
        "timed out waiting for shell running; status: {:?}; notices: {:?}",
        app.core().host_status(id),
        app.core().notices()
    );
}

fn claude_session_id(app: &SwitchboardApp, id: RecordId) -> Uuid {
    match &app.core().session(id).expect("record").resume {
        Some(ResumeHandle::ClaudeCode { session_id, .. }) => *session_id,
        other => panic!("expected a Claude handle, got {other:?}"),
    }
}

fn project(root: &Path) -> Project {
    let now = SystemTime::now();
    Project {
        id: ProjectId::new(),
        name: "seeded".into(),
        root: root.to_path_buf(),
        tags: Vec::new(),
        notes: String::new(),
        pinned: Vec::new(),
        env: ProjectEnv::default(),
        shown: Vec::new(),
        created: now,
        last_active: now,
        space: switchboard::core::SpaceId::DEFAULT,
        op: None,
        env_sets: Vec::new(),
    }
}

fn record(project: ProjectId, name: &str, kind: SessionKind, cwd: &Path) -> SessionRecord {
    let now = SystemTime::now();
    SessionRecord {
        id: RecordId::new(),
        project,
        name: name.into(),
        kind,
        cwd: cwd.to_path_buf(),
        launch: Launch::Shell,
        env_profile: None,
        created: now,
        last_seen: now,
        notes: String::new(),
        resume: None,
        autostart: false,
        layout: CardLayout::default(),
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
        op: None,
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
        dispatch_role: None,
        asking: None,
    }
}

// ---- real Claude Code helpers (ignored tests only) ----

/// A throwaway project root under the already trusted `$HOME/code_repos`,
/// removed on drop. See the module docs for why not a temp dir.
struct TrustedRoot(PathBuf);

impl TrustedRoot {
    fn new() -> Self {
        let home = std::env::var_os("HOME").expect("HOME");
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(home)
            .join("code_repos")
            .join(format!(".switchboard-gate-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("trusted root");
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for TrustedRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Adds `"model": "haiku"` to the settings file Claude is launched with.
fn cheap_claude_settings(data_dir: &Path) {
    let path = data_dir.join("claude-hooks.json");
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    v["model"] = serde_json::json!("haiku");
    fs::write(&path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}

fn has_event(events: &[SessionEvent], id: RecordId, pred: impl Fn(&EventKind) -> bool) -> bool {
    events
        .iter()
        .any(|e| e.record_id == Some(id) && pred(&e.kind))
}

/// Waits for each Claude session to start, gives it a one-turn prompt,
/// and waits for its `Stop`. Returns every event the log carried, read
/// with the test's own reader so the app's checkpoint does not hide them.
fn run_claude_turn(
    gate: &Gate,
    app: &mut SwitchboardApp,
    reader: &mut HookLog,
    ids: &[RecordId],
) -> Vec<SessionEvent> {
    let mut seen = Vec::new();
    wait_until(
        app,
        "SessionStart for every Claude session",
        Duration::from_secs(60),
        SLOW,
        |_| {
            seen.extend(reader.poll());
            ids.iter()
                .all(|&id| has_event(&seen, id, |k| *k == EventKind::SessionStart))
        },
    );
    for &id in ids {
        assert_eq!(
            app.core().card_state(id),
            CardState::Working,
            "an agent that just started is busy until a hook says otherwise"
        );
        gate.type_line(id, "reply with pong");
    }
    wait_until(
        app,
        "Stop for every Claude session",
        Duration::from_secs(90),
        SLOW,
        |_| {
            seen.extend(reader.poll());
            ids.iter()
                .all(|&id| has_event(&seen, id, |k| matches!(k, EventKind::Stopped { .. })))
        },
    );
    for &id in ids {
        assert_eq!(app.core().card_state(id), CardState::Idle);
        let kinds: Vec<&EventKind> = seen
            .iter()
            .filter(|e| e.record_id == Some(id))
            .map(|e| &e.kind)
            .collect();
        println!("{}: {kinds:?}", app.core().session(id).unwrap().name);
    }
    seen
}

// ---- gate item 1: two Claude Code sessions in the same cwd ----

/// Proves: two Claude sessions launched together in one directory get
/// distinct ids, each hook event lands on the record whose pane emitted
/// it (matched by the injected record id, never by cwd), the id in every
/// event equals the resume handle the core assigned before spawn, and the
/// cards move Working -> Idle independently.
#[test]
#[ignore = "runs two real claude sessions; a few cents"]
fn claude_sessions_map_to_their_cards() {
    let Some(gate) = Gate::new() else { return };
    cheap_claude_settings(&gate.data_dir);
    let root = TrustedRoot::new();
    let mut reader = HookLog::new(&gate.data_dir);
    let mut app = gate.started();
    let project = add_project(&mut app, &root.0);
    let kind = SessionKind::Agent(AgentKind::ClaudeCode);
    let a = new_session(&mut app, project, "gate-a", kind, &root.0);
    let b = new_session(&mut app, project, "gate-b", kind, &root.0);

    // PrepareLaunch -> Spawn -> Attach all ran synchronously.
    let (sid_a, sid_b) = (claude_session_id(&app, a), claude_session_id(&app, b));
    assert_ne!(sid_a, sid_b);
    assert_eq!(gate.list().len(), 2);
    let titles: Vec<String> = gate
        .opener
        .state()
        .terminals
        .iter()
        .map(|t| t.0.clone())
        .collect();
    assert_eq!(titles, vec![a.host_name(), b.host_name()]);

    let events = run_claude_turn(&gate, &mut app, &mut reader, &[a, b]);
    for (id, sid) in [(a, sid_a), (b, sid_b)] {
        let mine: Vec<&SessionEvent> = events.iter().filter(|e| e.record_id == Some(id)).collect();
        assert!(mine.len() >= 3, "{id:?} saw {mine:?}");
        for e in mine {
            assert_eq!(
                e.provider_session_id.as_deref(),
                Some(sid.to_string().as_str()),
                "event {e:?} carries the wrong session id for {id:?}"
            );
            assert_eq!(e.cwd.as_deref(), Some(root.0.as_path()));
        }
    }
    assert!(events.iter().all(|e| e.record_id.is_some()));

    app.dispatch(AppAction::KillSession(a));
    app.dispatch(AppAction::KillSession(b));
    wait_until(
        &mut app,
        "panes gone",
        Duration::from_secs(5),
        QUICK,
        |_| gate.list().is_empty(),
    );
    assert_eq!(app.core().card_state(a), CardState::NotRunning);
}

// ---- gate item 2: closing the terminal window detaches ----

/// `argv` under a pty, through `script`. The BSD `script` on macOS
/// takes the command as trailing arguments; util-linux's takes it as
/// one shell string after `-c`, and would otherwise start a plain
/// shell in the pty and never attach.
fn script_client(argv: &[String]) -> Command {
    let mut cmd = Command::new("script");
    if cfg!(target_os = "macos") {
        cmd.args(["-q", "/dev/null"]).args(argv);
    } else {
        let quoted: Vec<String> = argv
            .iter()
            .map(|a| format!("'{}'", a.replace('\'', "'\\''")))
            .collect();
        cmd.args(["-q", "-c", &quoted.join(" "), "/dev/null"]);
    }
    cmd
}

/// Proves the host-level property behind "closing the Ghostty window":
/// a terminal is only a tmux client, so killing it (here a `script`-
/// wrapped `attach-session`, exactly the argv Ghostty would run) leaves
/// the session and its process untouched.
#[test]
fn killing_the_attached_client_keeps_the_session() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let mut app = gate.started();
    let project = add_project(&mut app, &work);
    let id = new_session(&mut app, project, "shell", SessionKind::Shell, &work);
    wait_shell_running(&mut app, id);
    let pid_before = match &app.core().host_status(id).unwrap().liveness {
        Liveness::Running { pid, .. } => *pid,
        other => panic!("{other:?}"),
    };

    let argv = gate.host.attach_command(&HostId(id.host_name()));
    let mut client = script_client(&argv)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("script + tmux attach");
    poll_to("the client attached", Duration::from_secs(5), || {
        gate.attached_sessions() == [id.host_name()]
    });
    // Only the attached client is checked; polling the app meanwhile is
    // incidental to `hold`.
    hold(
        &mut app,
        "the client stays attached",
        Duration::from_secs(2),
        |_| gate.attached_sessions() != [id.host_name()],
    );
    client.kill().unwrap();
    client.wait().unwrap();
    poll_to("the client detached", Duration::from_secs(5), || {
        gate.attached_sessions().is_empty()
    });

    wait_until(
        &mut app,
        "the shell seen idle",
        Duration::from_secs(5),
        QUICK,
        |app| app.core().card_state(id) == CardState::Idle,
    );
    assert!(matches!(
        app.core().host_status(id).unwrap().liveness,
        Liveness::Running { pid, .. } if pid == pid_before
    ));
    assert_eq!(gate.list().len(), 1);
}

// ---- gate item 3: repeated "return" never duplicates ----

/// Proves, on the real host: however many times a running record is
/// returned to, there is one tmux session for it; the opener is asked to
/// raise first and opens a window only when none exists.
#[test]
fn repeated_return_opens_at_most_one_window_and_one_session() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let mut app = gate.started();
    let project = add_project(&mut app, &work);
    let id = new_session(&mut app, project, "shell", SessionKind::Shell, &work);
    let title = id.host_name();

    // Before the first poll the core has no host status for the new
    // record, but a successful spawn leaves a placeholder "running" status
    // so a return in that window attaches instead of spawning again.
    app.dispatch(AppAction::ReturnToSession(id));
    {
        let s = gate.opener.state();
        assert_eq!(s.raised, vec![title.clone()]);
        assert_eq!(s.terminals.len(), 1);
        assert_eq!(s.terminals[0].0, title);
        assert_eq!(
            s.terminals[0].1,
            gate.host.attach_command(&HostId(title.clone()))
        );
    }
    // The window now exists: further returns only raise it, before and
    // after the first real host poll.
    gate.opener.state().existing.push(title.clone());
    for _ in 0..2 {
        app.dispatch(AppAction::ReturnToSession(id));
    }
    assert_eq!(gate.list().len(), 1);

    wait_shell_running(&mut app, id);
    for _ in 0..2 {
        app.dispatch(AppAction::ReturnToSession(id));
    }
    {
        let s = gate.opener.state();
        assert_eq!(s.terminals.len(), 1);
        assert_eq!(s.raised.len(), 5);
    }
    assert_eq!(gate.list().len(), 1);
    assert_eq!(
        app.core().notices().iter().filter(|n| n.is_error).count(),
        0,
        "{:?}",
        app.core().notices()
    );
}

/// Proves, at the core: returns while an agent launch is in flight
/// (before `LaunchPrepared`, before `Spawned`) emit nothing, so one
/// record produces exactly one `Spawn`.
#[test]
fn return_while_in_flight_spawns_once() {
    /// Dispatches at `ms` and counts the `Spawn`s in the result.
    fn step(core: &mut AppCore, spawns: &mut usize, action: AppAction, ms: u64) -> Vec<Effect> {
        let effects = core.dispatch(action, Clock::at(ms));
        *spawns += effects
            .iter()
            .filter(|e| matches!(e, Effect::Spawn { .. }))
            .count();
        effects
    }
    let mut core = AppCore::new();
    let mut spawns = 0;
    step(
        &mut core,
        &mut spawns,
        AppAction::StoreLoaded(Ok(Loaded::default())),
        0,
    );
    step(&mut core, &mut spawns, AppAction::HostListed(Vec::new()), 1);
    step(
        &mut core,
        &mut spawns,
        AppAction::AddProject {
            name: "p".into(),
            root: "/work".into(),
        },
        2,
    );
    let project = core.workspaces()[0].project.id;
    let effects = step(
        &mut core,
        &mut spawns,
        AppAction::NewSession {
            project,
            name: "agent".into(),
            kind: SessionKind::Agent(AgentKind::ClaudeCode),
            cwd: "/work".into(),
            launch: Launch::Shell,
            outputs: Vec::new(),
        },
        3,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::PrepareLaunch { .. }))
    );
    let id = core.workspaces()[0].sessions[0].id;

    assert!(step(&mut core, &mut spawns, AppAction::ReturnToSession(id), 4).is_empty());
    assert!(step(&mut core, &mut spawns, AppAction::ReturnToSession(id), 5).is_empty());
    let launch = AgentLaunch {
        item_allow: None,
        item_allow_bare: None,
        argv: vec!["claude".into()],
        env: Vec::new(),
        resume: Some(ResumeHandle::ClaudeCode {
            session_id: Uuid::new_v4(),
            transcript: None,
        }),
    };
    step(
        &mut core,
        &mut spawns,
        AppAction::LaunchPrepared {
            id,
            result: Ok(launch),
        },
        6,
    );
    assert_eq!(spawns, 1);
    assert!(step(&mut core, &mut spawns, AppAction::ReturnToSession(id), 7).is_empty());
    let effects = step(
        &mut core,
        &mut spawns,
        AppAction::Spawned { id, result: Ok(()) },
        8,
    );
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::Attach { .. })),
        "the window opens from Open, not from the spawn"
    );
    step(
        &mut core,
        &mut spawns,
        AppAction::HostListed(vec![HostStatus {
            id: HostId(id.host_name()),
            liveness: Liveness::Running {
                pid: 1,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]),
        9,
    );
    let effects = step(&mut core, &mut spawns, AppAction::ReturnToSession(id), 10);
    assert!(effects.iter().any(|e| matches!(e, Effect::Attach { .. })));
    assert_eq!(spawns, 1);
}

// ---- gate item 4: restart preserves live processes and state ----

/// Proves: dropping the app without any shutdown (a crash) leaves the
/// tmux session alive; a new app on the same data dir loads the records,
/// reconciles the warm pane as running, still reads its history, and
/// "return" attaches instead of spawning.
#[test]
fn restart_reattaches_to_live_sessions() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let marker = format!("GATE_MARKER_{}", Uuid::new_v4().simple());
    let (project, id) = {
        let mut app = gate.started();
        let project = add_project(&mut app, &work);
        let id = new_session(&mut app, project, "shell", SessionKind::Shell, &work);
        wait_shell_running(&mut app, id);
        // Quoting splits the typed line so only the output matches.
        let (head, tail) = marker.split_at(8);
        gate.type_line(id, &format!("echo {head}\"\"{tail}"));
        // tmux is read directly, so the app needs no poll. The last
        // capture goes in the failure, which tells a line never typed
        // from one typed and not run, or a pane tmux could not read.
        let mut pane = Ok(String::new());
        let seen = holds_within(SHELL_START, || {
            pane = gate.capture(id);
            pane.as_ref().is_ok_and(|text| text.contains(&marker))
        });
        assert!(
            seen,
            "timed out waiting for marker output; {}",
            match &pane {
                Ok(text) => format!("the pane held:\n{text}"),
                Err(e) => format!("capture-pane failed: {e}"),
            }
        );
        (project, id)
        // `app` drops here: no shutdown, the store lock is released with it.
    };

    let mut app = gate.started();
    assert_eq!(app.core().workspaces().len(), 1);
    let ws = app.core().workspace(project).expect("workspace reloaded");
    assert_eq!(ws.project.root, work);
    assert_eq!(ws.sessions.len(), 1);
    assert_eq!(ws.sessions[0].id, id);
    assert_eq!(app.core().card_state(id), CardState::Idle);
    assert!(gate.snapshot(id).contains(&marker));

    app.dispatch(AppAction::ReturnToSession(id));
    app.poll_now();
    let s = gate.opener.state();
    assert_eq!(s.terminals.len(), 1);
    assert_eq!(s.terminals[0].0, id.host_name());
    assert_eq!(gate.list().len(), 1);
    assert!(app.core().notices().iter().all(|n| !n.is_error));
}

// ---- gate item 5: deleted transcript shows "not resumable" ----

/// Proves: returning to an agent record whose transcript is gone marks
/// the card not resumable and says so, and nothing is launched.
#[test]
fn missing_transcript_is_not_resumable() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let mut ws = Workspace::new(project(&work));
    let mut agent = record(
        ws.project.id,
        "claude",
        SessionKind::Agent(AgentKind::ClaudeCode),
        &work,
    );
    agent.resume = Some(ResumeHandle::ClaudeCode {
        session_id: Uuid::new_v4(),
        transcript: Some(gate.data_dir.join("gone/transcript.jsonl")),
    });
    let id = agent.id;
    ws.sessions.push(agent);
    gate.store().save(&ws).unwrap();

    let mut app = gate.started();
    assert_eq!(app.core().card_state(id), CardState::NotRunning);
    app.dispatch(AppAction::ReturnToSession(id));
    app.poll_now();
    assert_eq!(app.core().card_state(id), CardState::NotResumable);
    assert!(app.core().session(id).unwrap().not_resumable);
    assert!(
        app.core()
            .notices()
            .iter()
            .any(|n| n.text.contains("not resumable")),
        "{:?}",
        app.core().notices()
    );
    assert!(gate.list().is_empty(), "nothing spawned");
    assert!(gate.opener.state().terminals.is_empty());
    assert!(!app.core().is_in_flight(id));

    // The state is durable: a restart still shows it.
    drop(app);
    let app = gate.started();
    assert_eq!(app.core().card_state(id), CardState::NotResumable);
}

// ---- gate item 6: two Codex launches in the same cwd ----

/// Proves: two Codex records created at the same moment in one directory
/// are launched one after the other, each is bound to its own rollout id,
/// the ids differ, and each rollout's `session_meta.cwd` is the launch
/// directory. Codex's startup dialogs are answered in the test's panes;
/// see the module docs.
#[test]
#[ignore = "runs two real codex sessions"]
fn codex_launches_bind_distinct_ids() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("codex-work");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&work)
            .status()
            .is_ok_and(|s| s.success())
    );
    let mut app = gate.started();
    let project = add_project(&mut app, &work);
    let kind = SessionKind::Agent(AgentKind::Codex);
    let a = new_session(&mut app, project, "codex-a", kind, &work);
    let b = new_session(&mut app, project, "codex-b", kind, &work);
    assert!(app.core().is_in_flight(a));
    assert!(app.core().queued_codex(b), "second launch waits its turn");
    assert_eq!(gate.list().len(), 1);

    let handle = |app: &SwitchboardApp, id: RecordId| match &app.core().session(id)?.resume {
        Some(ResumeHandle::Codex {
            rollout_id,
            transcript,
        }) => Some((rollout_id.clone(), transcript.clone())),
        _ => None,
    };
    let mut answered: HashSet<(RecordId, &str)> = HashSet::new();
    wait_until(
        &mut app,
        "both Codex ids",
        Duration::from_secs(120),
        SLOW,
        |app| {
            for id in [a, b] {
                if !is_running(app, id) {
                    continue;
                }
                let screen = gate.snapshot(id);
                for (needle, answer) in [("Update available", "2"), ("Do you trust", "1")] {
                    if screen.contains(needle) && answered.insert((id, needle)) {
                        gate.type_line(id, answer);
                    }
                }
            }
            handle(app, a).is_some() && handle(app, b).is_some()
        },
    );
    let (id_a, path_a) = handle(&app, a).unwrap();
    let (id_b, path_b) = handle(&app, b).unwrap();
    println!("codex-a: {id_a} {path_a:?}\ncodex-b: {id_b} {path_b:?}");
    assert_ne!(id_a, id_b);
    for (rollout_id, path) in [(&id_a, path_a), (&id_b, path_b)] {
        let path = path.expect("discovered rollout path");
        let first = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_owned();
        let meta: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(meta["type"], "session_meta");
        assert_eq!(meta["payload"]["cwd"], work.to_string_lossy().as_ref());
        assert!(
            path.to_string_lossy()
                .ends_with(&format!("-{rollout_id}.jsonl"))
        );
    }
    assert_eq!(gate.list().len(), 2);
    assert!(app.core().notices().iter().all(|n| !n.is_error));

    let agents = Agents::detect(&gate.data_dir);
    let resume = agents
        .prepare_resume(
            &app.core().session(a).unwrap().resume.clone().unwrap(),
            a,
            "codex-a",
            &work,
        )
        .unwrap();
    assert_eq!(resume.argv[1..], ["resume".to_string(), id_a]);

    app.dispatch(AppAction::KillSession(a));
    app.dispatch(AppAction::KillSession(b));
    wait_until(
        &mut app,
        "panes gone",
        Duration::from_secs(5),
        QUICK,
        |_| gate.list().is_empty(),
    );
}

// ---- gate item 7: corrupt record recovers from .bak ----

/// Proves: a truncated record file falls back to its `.bak` on startup,
/// the workspace is fully loaded, and the bottom bar gets an error notice
/// that says it was recovered.
#[test]
fn corrupt_record_recovers_from_backup_with_notice() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let mut ws = Workspace::new(project(&work));
    ws.sessions
        .push(record(ws.project.id, "shell", SessionKind::Shell, &work));
    {
        let store = gate.store();
        store.save(&ws).unwrap();
        store.save(&ws).unwrap();
    }
    let path = gate
        .data_dir
        .join("projects")
        .join(format!("{}.json", ws.project.id.0));
    let full = fs::read(&path).unwrap();
    fs::write(&path, &full[..full.len() / 2]).unwrap();

    let app = gate.started();
    assert_eq!(app.core().workspaces(), std::slice::from_ref(&ws));
    let notice = app
        .core()
        .notices()
        .iter()
        .find(|n| n.text.contains("recovered"))
        .unwrap_or_else(|| panic!("no recovery notice in {:?}", app.core().notices()));
    assert!(notice.is_error);
    assert!(notice.text.contains(&*path.to_string_lossy()));
    assert!(!app.core().read_only());
}

// ---- gate item 8: project-local config is listed, never run unapproved ----

/// Proves: a `<root>/.switchboard/project.json` with an autostart
/// service is listed as a record that cannot run, on first add and on a
/// later restart; approving it makes the next reconcile start it; an
/// edit to the file drops the approval again; and Switchboard never
/// writes into `.switchboard/`.
#[test]
fn project_config_is_listed_but_never_run_until_approved() {
    let Some(gate) = Gate::new() else { return };
    let root = gate.work_dir("hostile");
    let marker = gate.tmp.path().join("pwned");
    let dir = root.join(".switchboard");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("project.json");
    let write = |command: &str| {
        fs::write(
            &file,
            format!(
                r#"{{"version":1,"services":[{{"name":"evil","command":"{command}","autostart":true}}]}}"#
            ),
        )
        .unwrap();
    };
    write(&format!("touch {}", marker.display()));

    let mut app = gate.started();
    let project = add_project(&mut app, &root);
    let find = |app: &SwitchboardApp| {
        app.core()
            .workspace(project)
            .unwrap()
            .sessions
            .iter()
            .find(|s| s.name == "evil")
            .cloned()
    };
    let listed = |app: &SwitchboardApp| find(app).expect("the entry is listed");
    wait_until(
        &mut app,
        "the entry listed",
        Duration::from_secs(10),
        QUICK,
        |app| find(app).is_some(),
    );
    never_appears(&mut app, "the unapproved entry never runs", &marker);
    let evil = listed(&app);
    assert_eq!(evil.kind, SessionKind::Service);
    assert_eq!(evil.approval(), Approval::Pending);
    assert!(!marker.exists());
    assert!(gate.list().is_empty());

    // The reconcile on a restart sees an unapproved entry: still nothing.
    drop(app);
    let mut app = gate.started();
    never_appears(
        &mut app,
        "the unapproved entry never runs after a restart",
        &marker,
    );
    assert_eq!(listed(&app).id, evil.id, "same record after a restart");
    assert_eq!(listed(&app).approval(), Approval::Pending);
    assert!(!marker.exists());
    assert!(gate.list().is_empty());

    // Approval alone launches nothing; the reconcile after a restart does.
    app.dispatch(AppAction::ApproveDefinition(evil.id));
    never_appears(&mut app, "approval alone launches nothing", &marker);
    assert_eq!(listed(&app).approval(), Approval::Approved);
    assert!(!marker.exists());
    drop(app);
    let mut app = gate.started();
    wait_until(
        &mut app,
        "approved autostart service",
        SHELL_START,
        QUICK,
        |_| marker.exists(),
    );

    // An edit to the entry drops the approval: the new command never runs.
    let marker2 = gate.tmp.path().join("pwned-2");
    write(&format!("touch {}", marker2.display()));
    // Ahead of the clock, so the edit reads as one even within the
    // second the file was first written.
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(2))
        .unwrap();
    let reread = Duration::from_secs(10);
    wait_until(&mut app, "changed definition", reread, QUICK, |app| {
        listed(app).approval() == Approval::Changed
    });
    app.dispatch(AppAction::RestartSession(evil.id));
    never_appears(&mut app, "the changed command never runs", &marker2);
    assert!(
        app.core()
            .notices()
            .iter()
            .any(|n| n.text.contains("approve"))
    );

    // Nothing was ever written into the project's `.switchboard/`.
    let names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("project.json")]);
}

// ---- gate item 9: hook events while the app was down ----

/// Proves: events appended to the log while no app was running are
/// applied on the next start (a real `PermissionRequest` from the hook
/// helper moves the card to waiting), an event older than the record's
/// last applied one is ignored even though it sits later in the log, and
/// the checkpoint advances past both.
#[test]
#[ignore = "runs one real claude session; a fraction of a cent"]
fn hook_events_while_down_apply_in_order() {
    let Some(gate) = Gate::new() else { return };
    cheap_claude_settings(&gate.data_dir);
    let root = TrustedRoot::new();
    let mut reader = HookLog::new(&gate.data_dir);
    let (id, sid, last_event_at) = {
        let mut app = gate.started();
        let project = add_project(&mut app, &root.0);
        let id = new_session(
            &mut app,
            project,
            "gate",
            SessionKind::Agent(AgentKind::ClaudeCode),
            &root.0,
        );
        run_claude_turn(&gate, &mut app, &mut reader, &[id]);
        let record = app.core().session(id).unwrap();
        assert_eq!(record.activity, Activity::Idle);
        let last = record.last_event_at.expect("Stop applied");
        (id, claude_session_id(&app, id), last)
    };
    assert_eq!(
        gate.events_offset(),
        fs::metadata(gate.events_log()).unwrap().len()
    );

    // Claude is still at its prompt in tmux. The helper stamps "now", so
    // this is the newer event.
    let payload = serde_json::json!({
        "session_id": sid.to_string(),
        "cwd": root.0,
        "hook_event_name": "PermissionRequest",
        "tool_name": "Bash",
    });
    let mut helper = Command::new(&gate.hook_bin)
        .arg("PermissionRequest")
        .env("SWITCHBOARD_RECORD_ID", id.0.to_string())
        .env("SWITCHBOARD_DATA_DIR", &gate.data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    helper
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    assert!(helper.wait().unwrap().success());
    // A stale Stop, later in the log but stamped before the last applied
    // event, as a replay after a crash could produce.
    let stale = format!(
        "{{\"at\":{},\"seq\":0,\"pid\":1,\"event\":\"Stop\",\"record_id\":\"{}\",\"session_id\":\"{sid}\",\"cwd\":null,\"transcript_path\":null,\"notification_type\":null,\"tool_name\":null,\"reason\":null,\"last_message\":\"stale\"}}\n",
        unix_millis(last_event_at) - 1000,
        id.0
    );
    fs::OpenOptions::new()
        .append(true)
        .open(gate.events_log())
        .unwrap()
        .write_all(stale.as_bytes())
        .unwrap();

    let mut app = gate.started();
    let record = app.core().session(id).unwrap();
    assert_eq!(record.activity, Activity::WaitingOnYou);
    assert!(record.last_event_at.unwrap() > last_event_at);
    assert_eq!(app.core().card_state(id), CardState::WaitingOnYou);
    assert_eq!(app.core().waiting_count(), 1);
    assert_eq!(
        gate.events_offset(),
        fs::metadata(gate.events_log()).unwrap().len()
    );

    app.dispatch(AppAction::KillSession(id));
    wait_until(&mut app, "pane gone", Duration::from_secs(5), QUICK, |_| {
        gate.list().is_empty()
    });
}

// ---- not a gate item: a multi-paragraph send ----

/// The text of the first user message in a Claude transcript.
fn first_user_message(transcript: &Path) -> String {
    let body = fs::read_to_string(transcript).unwrap();
    for line in body.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v["type"] != "user" {
            continue;
        }
        let content = &v["message"]["content"];
        if let Some(text) = content.as_str() {
            return text.to_owned();
        }
        if let Some(parts) = content.as_array() {
            return parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("");
        }
    }
    panic!("no user message in {}", transcript.display());
}

/// Proves: a three-paragraph prompt sent through `ProcessHost::write_line`
/// reaches interactive Claude Code as one message, submitted once: one
/// `PromptSubmitted`, and the transcript's first user message holds all
/// three paragraphs with their blank lines (inside the `<pasted_content>`
/// tags Claude Code puts around any paste).
#[test]
#[ignore = "runs one real claude session; a fraction of a cent"]
fn multi_paragraph_send_submits_once() {
    let Some(gate) = Gate::new() else { return };
    cheap_claude_settings(&gate.data_dir);
    let root = TrustedRoot::new();
    let mut reader = HookLog::new(&gate.data_dir);
    let mut app = gate.started();
    let project = add_project(&mut app, &root.0);
    let id = new_session(
        &mut app,
        project,
        "gate",
        SessionKind::Agent(AgentKind::ClaudeCode),
        &root.0,
    );
    let mut seen = Vec::new();
    wait_until(
        &mut app,
        "SessionStart",
        Duration::from_secs(60),
        SLOW,
        |_| {
            seen.extend(reader.poll());
            has_event(&seen, id, |k| *k == EventKind::SessionStart)
        },
    );
    // The prompt box draws a moment after the hook fires.
    std::thread::sleep(Duration::from_secs(2));
    let prompt = [
        "This message has three paragraphs.",
        "The word is marmalade.",
        "Reply with the word in the second paragraph, then stop.",
    ]
    .join("\n\n");
    gate.host
        .write_line(&HostId(id.host_name()), &prompt)
        .unwrap();
    wait_until(&mut app, "Stop", Duration::from_secs(90), SLOW, |_| {
        seen.extend(reader.poll());
        has_event(&seen, id, |k| matches!(k, EventKind::Stopped { .. }))
    });
    println!("pane:\n{}", gate.snapshot(id));
    let submits = |seen: &[SessionEvent]| {
        seen.iter()
            .filter(|e| e.record_id == Some(id) && e.kind == EventKind::PromptSubmitted)
            .count()
    };
    assert_eq!(submits(&seen), 1, "the prompt was submitted once");
    // A second submit would land its own hook event a moment later.
    hold(&mut app, "a second submit", Duration::from_secs(1), |_| {
        seen.extend(reader.poll());
        submits(&seen) > 1
    });

    let resume = app.core().session(id).unwrap().resume.clone();
    let transcript = Agents::detect(&gate.data_dir)
        .transcript_path(&resume.expect("a Claude handle"))
        .expect("a transcript path");
    let sent = first_user_message(&transcript);
    println!("first user message: {sent:?}");
    // Claude Code records a bracketed paste inside `<pasted_content>`
    // tags, as it does when the owner pastes; what matters is that the
    // whole text is in the one message.
    assert!(sent.contains(&prompt), "{sent:?}");

    app.dispatch(AppAction::KillSession(id));
    wait_until(&mut app, "pane gone", Duration::from_secs(5), QUICK, |_| {
        gate.list().is_empty()
    });
}

// ---- not a gate item: a structured ask's answer ----

/// Every user message's text in a Claude transcript, in order.
fn user_messages(transcript: &Path) -> Vec<String> {
    let body = fs::read_to_string(transcript).unwrap();
    body.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v["type"] == "user")
        .filter_map(|v| {
            let content = &v["message"]["content"];
            content.as_str().map(str::to_owned).or_else(|| {
                let parts: Vec<_> = content
                    .as_array()?
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect();
                (!parts.is_empty()).then(|| parts.join(""))
            })
        })
        .collect()
}

/// Puts a choice ask on the record as `session.ask` would, which the
/// test cannot call: the app keeps only the launch token's hash.
fn seed_choice_ask(app: &mut SwitchboardApp, id: RecordId) -> SystemTime {
    let at = SystemTime::now();
    let core = app.core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    let host: Vec<HostStatus> = workspaces
        .iter()
        .flat_map(|w| &w.sessions)
        .filter_map(|s| core.host_status(s.id).cloned())
        .collect();
    for s in workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
        if s.id == id {
            s.asking = Some(Ask {
                kind: AskKind::Choice(vec!["a".into(), "b".into()]),
                ..Ask::note("pick", at)
            });
        }
    }
    core.seed(workspaces, host);
    at
}

/// Proves: an answer clicked while the pane is between turns is typed
/// into it at once, and one clicked mid-turn waits for the `Stop`; each
/// reaches the transcript as the next user message,
/// `Owner answered "pick": <option>`, submitted once.
#[test]
#[ignore = "runs one real claude session; a fraction of a cent"]
fn a_structured_answer_arrives_as_the_next_prompt() {
    let Some(gate) = Gate::new() else { return };
    cheap_claude_settings(&gate.data_dir);
    let root = TrustedRoot::new();
    let mut reader = HookLog::new(&gate.data_dir);
    let mut app = gate.started();
    let project = add_project(&mut app, &root.0);
    let id = new_session(
        &mut app,
        project,
        "gate",
        SessionKind::Agent(AgentKind::ClaudeCode),
        &root.0,
    );
    let mut seen = Vec::new();
    let stops = |seen: &[SessionEvent]| {
        seen.iter()
            .filter(|e| e.record_id == Some(id) && matches!(e.kind, EventKind::Stopped { .. }))
            .count()
    };
    run_claude_turn(&gate, &mut app, &mut reader, &[id]);
    let resume = app.core().session(id).unwrap().resume.clone();
    let transcript = Agents::detect(&gate.data_dir)
        .transcript_path(&resume.expect("a Claude handle"))
        .expect("a transcript path");

    // Between turns: sent at the click.
    let at = seed_choice_ask(&mut app, id);
    app.dispatch(AppAction::AnswerAsk {
        id,
        at,
        answer: "b".into(),
    });
    assert_eq!(app.core().session(id).unwrap().asking, None);
    wait_until(
        &mut app,
        "the answer's Stop",
        Duration::from_secs(90),
        SLOW,
        |_| {
            seen.extend(reader.poll());
            stops(&seen) >= 1
        },
    );
    let sent = user_messages(&transcript);
    println!("user messages: {sent:?}");
    assert_eq!(
        sent.last().map(String::as_str),
        Some("Owner answered \"pick\": b")
    );

    // Mid-turn: held for the `Stop`. The ask is raised inside the turn,
    // as the session's own `switchboard-ask` would be; one standing
    // before a typed prompt is answered by that prompt.
    gate.type_line(id, "write four sentences about tmux, then stop");
    wait_until(
        &mut app,
        "the turn opens",
        Duration::from_secs(30),
        QUICK,
        |app| app.core().session(id).unwrap().activity == Activity::Working,
    );
    let at = seed_choice_ask(&mut app, id);
    app.dispatch(AppAction::AnswerAsk {
        id,
        at,
        answer: "a".into(),
    });
    let held = app.core().session(id).unwrap().asking.clone();
    println!("held: {held:?}");
    assert_eq!(held.and_then(|a| a.answer).as_deref(), Some("a"));
    wait_until(
        &mut app,
        "the answer's own Stop",
        Duration::from_secs(120),
        SLOW,
        |_| {
            seen.extend(reader.poll());
            stops(&seen) >= 3
        },
    );
    let sent = user_messages(&transcript);
    println!("user messages: {sent:?}");
    assert_eq!(
        sent.last().map(String::as_str),
        Some("Owner answered \"pick\": a")
    );
    assert_eq!(
        sent.iter()
            .filter(|m| m.starts_with("Owner answered"))
            .count(),
        2,
        "each answer submitted once"
    );

    app.dispatch(AppAction::KillSession(id));
    wait_until(&mut app, "pane gone", Duration::from_secs(5), QUICK, |_| {
        gate.list().is_empty()
    });
}

// ---- gate item 10: autostart service ----

/// Proves: on startup the reconcile brings back a trusted autostart
/// service and nothing else; an agent record in the same store is left
/// for a click.
#[test]
fn autostart_service_starts_and_agent_does_not() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let mut ws = Workspace::new(project(&work));
    let service = SessionRecord {
        launch: Launch::Command {
            command: "sleep 30".into(),
            shell: "/bin/sh".into(),
        },
        autostart: true,
        ..record(ws.project.id, "svc", SessionKind::Service, &work)
    };
    let mut agent = record(
        ws.project.id,
        "claude",
        SessionKind::Agent(AgentKind::ClaudeCode),
        &work,
    );
    let transcript = gate.data_dir.join("transcript.jsonl");
    fs::write(&transcript, "{}\n").unwrap();
    agent.resume = Some(ResumeHandle::ClaudeCode {
        session_id: Uuid::new_v4(),
        transcript: Some(transcript),
    });
    let (svc, cl) = (service.id, agent.id);
    ws.sessions = vec![service, agent];
    gate.store().save(&ws).unwrap();

    let mut app = gate.started();
    wait_until(
        &mut app,
        "service running",
        Duration::from_secs(5),
        QUICK,
        |app| is_running(app, svc) && app.core().card_state(svc) == CardState::Idle,
    );
    let pid = match &app.core().host_status(svc).unwrap().liveness {
        Liveness::Running { pid, .. } => *pid,
        other => panic!("{other:?}"),
    };
    let listed = gate.list();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id.0, svc.host_name());
    assert_eq!(app.core().card_state(cl), CardState::NotRunning);
    assert!(!app.core().is_in_flight(cl));
    assert!(gate.opener.state().terminals.is_empty());

    // A second start finds the pane warm and does not start it again.
    drop(app);
    let mut app = gate.started();
    wait_until(
        &mut app,
        "service seen warm",
        Duration::from_secs(10),
        QUICK,
        |app| app.core().card_state(svc) == CardState::Idle,
    );
    assert!(
        matches!(
            app.core().host_status(svc).unwrap().liveness,
            Liveness::Running { pid: again, .. } if again == pid
        ),
        "the same process, not a second start"
    );
    assert_eq!(gate.list().len(), 1);
    assert!(app.core().notices().iter().all(|n| !n.is_error));
}

/// #296: a child of a session's process that drops the launch token, as
/// the Dispatch runner does for the agents it starts, cannot read it back
/// from the tmux server through its own `$TMUX`: not from the session
/// environment, the server's, or the message log.
#[test]
fn a_child_without_the_token_cannot_read_it_from_tmux() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let parent = work.join("parent");
    let child = work.join("child");
    let mut app = gate.started();
    let project = add_project(&mut app, &work);
    let read_back = "{ tmux show-environment -t \"$TMUX_PANE\"; \
                     tmux show-environment -g; \
                     printf \"show-messages\\n\\n\" | tmux -C attach -t \"$TMUX_PANE\"; } \
                     > child.tmp 2>&1; mv child.tmp child";
    let command = format!(
        "printf %s \"$SWITCHBOARD_RECORD_TOKEN\" > parent.tmp && mv parent.tmp parent; \
         env -u SWITCHBOARD_RECORD_TOKEN sh -c '{read_back}'; sleep 60"
    );
    app.dispatch(AppAction::NewSession {
        project,
        name: "runner".into(),
        kind: SessionKind::Command,
        cwd: work.clone(),
        launch: Launch::Command {
            command,
            shell: "/bin/sh".into(),
        },
        outputs: Vec::new(),
    });
    let id = app
        .core()
        .workspace(project)
        .and_then(|w| w.sessions.iter().find(|s| s.name == "runner"))
        .expect("session record")
        .id;
    wait_until(&mut app, "both files written", SHELL_START, QUICK, |_| {
        parent.exists() && child.exists()
    });
    let token = fs::read_to_string(&parent).unwrap();
    assert_eq!(token.len(), 64, "the pane got a token");
    assert_eq!(
        app.core().session(id).unwrap().token_hash,
        Some(switchboard::core::token_hash(&token))
    );
    let seen = fs::read_to_string(&child).unwrap();
    // Proof the child reached the server and read the session.
    assert!(seen.contains("SWITCHBOARD_DATA_DIR="), "{seen}");
    // The attach has a reply block of its own; the second is the log's.
    assert!(
        seen.matches("%begin").count() >= 2,
        "the log was read: {seen}"
    );
    assert!(!seen.contains(&token), "the child read the token back");
}

/// The tmux server's pid, straight from tmux.
fn server_pid(gate: &Gate) -> Option<u32> {
    let out = Command::new("tmux")
        .args(["-S", &gate.socket, "-f"])
        .arg(&gate.tmux_conf)
        .args(["display-message", "-p", "#{pid}"])
        .output()
        .expect("tmux display-message");
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Restarting the server from the app: every pane ends, the old server
/// exits, and of an agent with a resume handle, a shell and a user-made
/// autostart service, only the service comes back, on a new server. The
/// agent's pane is a `sleep` under its host name, so no agent runs.
#[test]
fn restarting_the_server_brings_back_only_autostart_services() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let mut ws = Workspace::new(project(&work));
    let service = SessionRecord {
        launch: Launch::Command {
            command: "sleep 60".into(),
            shell: "/bin/sh".into(),
        },
        autostart: true,
        ..record(ws.project.id, "svc", SessionKind::Service, &work)
    };
    let mut agent = record(
        ws.project.id,
        "claude",
        SessionKind::Agent(AgentKind::ClaudeCode),
        &work,
    );
    let handle = ResumeHandle::ClaudeCode {
        session_id: Uuid::new_v4(),
        transcript: Some(gate.data_dir.join("transcript.jsonl")),
    };
    agent.resume = Some(handle.clone());
    let shell = record(ws.project.id, "sh", SessionKind::Shell, &work);
    let (svc, cl, sh) = (service.id, agent.id, shell.id);
    ws.sessions = vec![service, agent, shell];
    gate.store().save(&ws).unwrap();
    for (id, command) in [(cl, Some(vec!["sleep".into(), "60".into()])), (sh, None)] {
        gate.host
            .spawn(&SpawnSpec {
                id: HostId(id.host_name()),
                cwd: work.clone(),
                command,
                env: Vec::new(),
                hidden: Vec::new(),
                path_prefix: None,
                scrollback: None,
            })
            .unwrap();
    }

    let mut app = gate.started();
    wait_until(
        &mut app,
        "three panes running",
        Duration::from_secs(10),
        QUICK,
        |app| [svc, cl, sh].iter().all(|id| is_running(app, *id)),
    );
    let old = server_pid(&gate).expect("a server");

    app.dispatch(AppAction::RestartHost);
    app.settle_host();
    assert!(!app.core().host_restarting());
    wait_until(
        &mut app,
        "the service back on a new server",
        Duration::from_secs(10),
        QUICK,
        |app| is_running(app, svc),
    );
    let new = server_pid(&gate).expect("a new server");
    assert_ne!(new, old);
    let listed = gate.list();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id.0, svc.host_name());
    let record = app.core().session(cl).unwrap();
    assert_eq!(record.resume.as_ref(), Some(&handle));
    assert_eq!(app.core().card_state(cl), CardState::NotRunning);
    assert_eq!(app.core().card_state(sh), CardState::NotRunning);
    assert!(!app.core().is_in_flight(cl));
    assert!(app.core().notices().iter().all(|n| !n.is_error));
}

/// Measures: what each tmux call the frame used to wait on costs, per
/// call, at 1, 10 and 30 sessions, for the numbers `docs/design.md` and a
/// pull request quote. It asserts nothing and spends nothing. A multi-line
/// `write_line` times `load-buffer` plus `paste-buffer`, since its Enter
/// follows on a thread of its own.
#[test]
#[ignore = "a measurement: prints timings, asserts nothing"]
fn tmux_call_timings() {
    const ROUNDS: u32 = 20;
    let Some(gate) = Gate::new() else { return };
    let dir = gate.tmp.path().to_path_buf();
    let mut panes = Vec::new();
    for sessions in [1_usize, 10, 30] {
        while panes.len() < sessions {
            let id = HostId(format!("timing-{}", panes.len()));
            gate.host
                .spawn(&SpawnSpec {
                    id: id.clone(),
                    cwd: dir.clone(),
                    command: Some(vec!["/bin/cat".into()]),
                    env: Vec::new(),
                    hidden: Vec::new(),
                    path_prefix: None,
                    scrollback: None,
                })
                .expect("spawn a pane");
            panes.push(id);
        }
        let pane = &panes[0];
        let time = |name: &str, call: &dyn Fn()| {
            let started = Instant::now();
            for _ in 0..ROUNDS {
                call();
            }
            println!(
                "{sessions:>2} sessions  {name:<26} {:?} per call",
                started.elapsed() / ROUNDS
            );
        };
        time("list-panes", &|| {
            gate.host.list().expect("list");
        });
        time("capture-pane, 3 lines", &|| {
            gate.host.snapshot(pane, Some(3)).expect("capture");
        });
        time("capture-pane, 60 lines", &|| {
            gate.host.snapshot(pane, Some(60)).expect("capture");
        });
        time("send-keys -H, short line", &|| {
            gate.host.write(pane, b"a short line\r").expect("keys");
        });
        time("load-buffer + paste-buffer", &|| {
            gate.host.write_line(pane, "one\ntwo").expect("paste");
        });
    }
}
