//! UI tests: the real `eframe::App` headlessly via `egui_kittest` with
//! fake adapters. State is seeded directly (the core's `dispatch` is
//! exercised by the core tests), the widgets are found by label, and the
//! assertions are on what is drawn and which actions a click dispatched.

// Tests assert emptiness with `assert!` throughout.
#![allow(clippy::assert_is_empty)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use switchboard::SwitchboardApp;
use switchboard::adapters::fakes::{
    self, FakeChanges, FakeDispatch, FakeHost, FakeOpener, FakeSecrets, FakeTranscripts,
    MemoryStore,
};
use switchboard::app::Services;
use switchboard::core::{
    Activity, AgentKind, AppAction, Approval, Ask, AskKind, BUILTIN_WORKFLOW, CardLayout,
    CardState, Composer, ControlAction, Definition, HandoffMode, Launch, Notice, PinTarget,
    Project, ProjectEnv, ProjectId, RecordId, ResumeHandle, Round, RunState, SessionKind,
    SessionRecord, SideTab, SpaceId, StopPending, ThemeMode, Verdict, View, VoiceSettings, Wakeup,
    WindowFrame, WorkflowDefinition, WorkflowId, WorkflowRun, Workspace, round_paths,
};
use switchboard::ports::changes::{Changes, Commit, FileStat};
use switchboard::ports::events::{EventKind, SessionEvent};
use switchboard::ports::host::{HostId, HostStatus, Liveness};
use switchboard::ports::store::Store;
use switchboard::ports::transcript::{
    Activity as TranscriptActivity, ActivityKind, Conversation, ToolDetail, TranscriptReader, Turn,
    Usage,
};
use switchboard::ui::working_set;

/// Ids of the seeded records, so tests can name them in assertions.
struct Seeded {
    alpha: ProjectId,
    beta: ProjectId,
    build: RecordId,
    server: RecordId,
    deploy: RecordId,
    agent: RecordId,
    /// A command defined in alpha's `.switchboard/project.json`, unapproved.
    lint: RecordId,
}

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs)
}

fn project(name: &str, last_active: SystemTime) -> Project {
    Project {
        id: ProjectId::new(),
        name: name.into(),
        root: PathBuf::from(format!("/work/{name}")),
        tags: Vec::new(),
        notes: format!("notes for {name}"),
        pinned: vec![PathBuf::from("README.md")],
        env: ProjectEnv::default(),
        shown: Vec::new(),
        created: at(0),
        last_active,
        space: SpaceId::DEFAULT,
        op: None,
        env_sets: Vec::new(),
    }
}

fn record(project: ProjectId, name: &str, kind: SessionKind, order: u32) -> SessionRecord {
    SessionRecord {
        id: RecordId::new(),
        project,
        name: name.into(),
        kind,
        cwd: PathBuf::from(format!("/work/{name}")),
        launch: Launch::Shell,
        env_profile: None,
        created: at(0),
        last_seen: at(0),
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

/// Two projects. `alpha` (most recent) has a session that is not running,
/// one running, and one exited; `beta` has one agent session.
fn seed(app: &mut SwitchboardApp) -> Seeded {
    let alpha = project("alpha", at(100));
    let beta = project("beta", at(50));
    let build = record(alpha.id, "build", SessionKind::Command, 0);
    let mut server = record(alpha.id, "server", SessionKind::Shell, 1);
    server.activity = Activity::WaitingOnYou;
    server.activity_reason = Some("permission for Bash".into());
    let deploy = record(alpha.id, "deploy", SessionKind::Service, 2);
    let mut lint = record(alpha.id, "lint", SessionKind::Command, 3);
    lint.launch = Launch::Command {
        command: "cargo clippy".into(),
        shell: "/bin/zsh".into(),
    };
    lint.source = Some(Definition {
        name: "lint".into(),
        hash: "h1".into(),
        env: vec!["RUSTFLAGS".into()],
        autostart: false,
        orphaned: false,
    });
    let agent = record(
        beta.id,
        "codex-agent",
        SessionKind::Agent(AgentKind::Codex),
        0,
    );
    let ids = Seeded {
        alpha: alpha.id,
        beta: beta.id,
        build: build.id,
        server: server.id,
        deploy: deploy.id,
        agent: agent.id,
        lint: lint.id,
    };
    let host = vec![
        HostStatus {
            id: HostId(server.id.host_name()),
            liveness: Liveness::Running {
                pid: 42,
                command: "zsh".into(),
            },
            cwd: None,
            last_activity: None,
            title: Some("make: all".into()),
        },
        HostStatus {
            id: HostId(deploy.id.host_name()),
            liveness: Liveness::Exited { code: Some(1) },
            cwd: None,
            last_activity: None,
            title: None,
        },
    ];
    let mut alpha_ws = Workspace::new(alpha);
    alpha_ws.sessions = vec![build, server, deploy, lint];
    let mut beta_ws = Workspace::new(beta);
    beta_ws.sessions = vec![agent];
    app.core_mut_for_seeding()
        .seed(vec![alpha_ws, beta_ws], host);
    ids
}

fn harness() -> (Harness<'static, SwitchboardApp>, Seeded) {
    harness_with(FakeOpener::default())
}

/// A harness whose opener the test keeps a handle to.
fn harness_with(opener: FakeOpener) -> (Harness<'static, SwitchboardApp>, Seeded) {
    harness_build(opener, FakeSecrets::default(), FakeHost::default())
}

/// A harness on these fakes, which the test keeps handles to.
fn harness_build(
    opener: FakeOpener,
    secrets: FakeSecrets,
    host: FakeHost,
) -> (Harness<'static, SwitchboardApp>, Seeded) {
    harness_on(fake_services(opener, secrets, host))
}

/// A seeded harness on these services.
fn harness_on(services: Services) -> (Harness<'static, SwitchboardApp>, Seeded) {
    harness_sized(services, egui::vec2(1200.0, 900.0))
}

/// `harness_on` with a window of `size`.
fn harness_sized(
    services: Services,
    size: egui::Vec2,
) -> (Harness<'static, SwitchboardApp>, Seeded) {
    let mut harness = Harness::builder().with_size(size).build_eframe(move |cc| {
        switchboard::ui::theme::install(&cc.egui_ctx);
        test_app(services)
    });
    let ids = seed(harness.state_mut());
    harness.run_steps(2);
    (harness, ids)
}

fn fake_services(opener: FakeOpener, secrets: FakeSecrets, host: FakeHost) -> Services {
    Services {
        host: std::sync::Arc::new(host),
        opener: Box::new(opener),
        secrets: std::sync::Arc::new(secrets),
        ..fakes::services()
    }
}

/// The app as every harness drives it: actions recorded, no embedded
/// terminals, no native prompt box, no speech model.
fn test_app(services: Services) -> SwitchboardApp {
    let mut app = SwitchboardApp::with_services(services);
    app.record_actions = true;
    app.ui_state.embed_terminals = false;
    app.ui_state.prompt_boxes.native = false;
    // No speech model in tests: the demo stands in for the
    // microphone. A real model on the developer's machine would
    // otherwise be loaded onto the GPU by every listening test at
    // once, and whisper's Metal setup aborts on that race.
    app.ui_state.prompt_boxes.voice =
        promptbox::Voice::new(std::path::PathBuf::from("/nonexistent/ggml-none.bin"));
    app
}

/// Turns the Prompt Box editor off so the plain message box is drawn.
fn plain_message_box(harness: &mut Harness<'static, SwitchboardApp>) {
    harness.state_mut().dispatch(AppAction::SetPromptBox(false));
    harness.state_mut().dispatched.clear();
}

fn showing(harness: &mut Harness<'static, SwitchboardApp>, view: View) {
    harness.state_mut().core_mut_for_seeding().seed_view(view);
    harness.run_steps(2);
}

/// Every action a test's clicks dispatched, without the per-frame ticks
/// and the width measurements of session views and session windows.
fn actions(harness: &Harness<'static, SwitchboardApp>) -> Vec<AppAction> {
    harness
        .state()
        .dispatched
        .iter()
        .filter(|a| {
            !matches!(
                a,
                AppAction::Tick
                    | AppAction::SessionPanesWidth(_)
                    | AppAction::PopoutPanesWidth { .. }
            )
        })
        .cloned()
        .collect()
}

/// Runs frames until `ready`, for state that lands from a thread;
/// panics naming `what` after ten seconds.
fn frames_until(
    harness: &mut Harness<'static, SwitchboardApp>,
    what: &str,
    mut ready: impl FnMut(&Harness<'static, SwitchboardApp>) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        harness.run_steps(2);
        if ready(harness) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn click(harness: &mut Harness<'static, SwitchboardApp>, label: &str) {
    harness.get_by_label(label).click();
    harness.run_steps(2);
}

#[test]
fn settings_menu_sets_the_theme() {
    let (mut harness, _) = harness();
    click(&mut harness, "Settings");
    click(&mut harness, "Dark");
    assert!(actions(&harness).contains(&AppAction::SetTheme(ThemeMode::Dark)));
    assert_eq!(harness.state().core().settings().theme, ThemeMode::Dark);
}

#[test]
fn settings_reveals_the_log_file_only_when_there_is_one() {
    let (mut harness, _) = harness();
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    assert_eq!(harness.query_all_by_label("Reveal log").count(), 0);

    let opener = FakeOpener::default();
    let (mut harness, _) = harness_with(opener.clone());
    let log = std::path::PathBuf::from("/tmp/sb-test/Switchboard.log");
    harness.state_mut().ui_state.log_file = Some(log.clone());
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    click(&mut harness, "Reveal log");
    assert!(actions(&harness).contains(&AppAction::RevealDocument(log.clone())));
    assert_eq!(opener.state().revealed, vec![log]);
}

#[test]
fn the_rail_offers_a_newer_release_and_the_settings_menu_names_the_version() {
    let (mut harness, _) = harness();
    assert_eq!(harness.query_all_by_label("Update ↑").count(), 0);
    let release = switchboard::ports::updates::Release {
        version: "9.9.9".into(),
        notes: String::new(),
        asset_url: "https://x/Switchboard.zip".into(),
        asset_name: "Switchboard.zip".into(),
        digest_url: None,
        published_at: None,
    };
    harness
        .state_mut()
        .dispatch(AppAction::UpdateChecked(Ok(Some(release))));
    harness.run_steps(2);
    click(&mut harness, "Update ↑");
    assert!(actions(&harness).contains(&AppAction::DownloadUpdate));
    // The fake's download runs on a thread, so by now the release is
    // either still downloading or already staged.
    assert!(matches!(
        harness.state().core().update(),
        switchboard::core::updates::UpdateState::Downloading(r)
        | switchboard::core::updates::UpdateState::Ready { release: r, .. } if r.version == "9.9.9"
    ));
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    harness.get_by_label(format!("Switchboard {}", env!("CARGO_PKG_VERSION")).as_str());
}

#[test]
fn a_new_workspace_shows_nothing_of_the_others_until_the_selector_opens() {
    let (mut harness, _) = harness();
    assert!(harness.query_all_by_label("beta").count() > 0);
    // The rail's head names the active workspace and opens the selector.
    click(&mut harness, "Default ▾");
    click(&mut harness, "New workspace…");
    harness.get_by_label("New workspace");
    type_into(&mut harness, "Name", "Client");
    click(&mut harness, "Create");
    assert!(
        actions(&harness).contains(&AppAction::NewSpace("Client".into())),
        "{:?}",
        actions(&harness)
    );
    harness.get_by_label("Client ▾");
    // Nothing of the default workspace is on screen: no project names,
    // no rows, and the quick switcher finds none of them.
    assert_eq!(harness.query_all_by_label("alpha").count(), 0);
    assert_eq!(harness.query_all_by_label("beta").count(), 0);
    assert_eq!(harness.query_all_by_label("Default").count(), 0);
    click(&mut harness, "Go to ⌘K");
    assert_eq!(harness.query_all_by_label_contains("alpha").count(), 0);
    click(&mut harness, "All workspaces");
    harness.get_by_label("Default · alpha");
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    // A notice about the default workspace's session says only that
    // something needs attention.
    harness.state_mut().core_mut_for_seeding().seed_status(
        Some(Notice {
            text: "cannot start server: gone".into(),
            is_error: true,
            expires_at: None,
            space: Some(SpaceId::DEFAULT),
            undo: None,
        }),
        None,
        false,
    );
    harness.run_steps(2);
    harness.get_by_label(Notice::ELSEWHERE);
    assert_eq!(harness.query_all_by_label_contains("server").count(), 0);
    // The selector lists every workspace; picking one steps into it.
    click(&mut harness, "Client ▾");
    // The row carries the workspace's waiting count: a number only.
    harness.get_by_label_contains("Default 1").click();
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::ShowSpace(SpaceId::DEFAULT)));
    harness.get_by_label("Default ▾");
    assert!(harness.query_all_by_label("alpha").count() > 0);
    harness.get_by_label("cannot start server: gone");
}

/// The seed split over two workspaces: `alpha` stays in Default, `beta`
/// moves to "Client", and beta's agent runs waiting on the user, so each
/// workspace has one waiting session. Nothing is made active here.
fn two_workspaces(harness: &mut Harness<'static, SwitchboardApp>, ids: &Seeded) -> SpaceId {
    let clock = switchboard::core::Clock::at(1);
    let core = harness.state_mut().core_mut_for_seeding();
    core.dispatch(AppAction::NewSpace("Client".into()), clock);
    let client = core.spaces()[1].id;
    core.dispatch(AppAction::MoveProjectToSpace(ids.beta, client), clock);
    core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), clock);
    let mut workspaces = core.workspaces().to_vec();
    let mut host: Vec<HostStatus> = workspaces
        .iter()
        .flat_map(|w| &w.sessions)
        .filter_map(|s| core.host_status(s.id).cloned())
        .collect();
    for w in &mut workspaces {
        for s in &mut w.sessions {
            if s.id == ids.agent {
                s.activity = Activity::WaitingOnYou;
            }
        }
    }
    host.push(HostStatus {
        id: HostId(ids.agent.host_name()),
        liveness: Liveness::Running {
            pid: 43,
            command: "codex".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    core.seed(workspaces, host);
    harness.run_steps(2);
    client
}

fn show_global(harness: &mut Harness<'static, SwitchboardApp>) {
    harness.state_mut().core_mut_for_seeding().dispatch(
        AppAction::ShowSpace(SpaceId::GLOBAL),
        switchboard::core::Clock::at(2),
    );
    harness.run_steps(2);
}

#[test]
fn the_selector_offers_everywhere_without_rename_or_delete() {
    let (mut harness, ids) = harness();
    // One workspace: "everywhere" is that one, and the row is not drawn.
    click(&mut harness, "Default ▾");
    assert_eq!(harness.query_all_by_label_contains("◇").count(), 0);
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    two_workspaces(&mut harness, &ids);
    click(&mut harness, "Default ▾");
    // First, above the real workspaces, with every workspace's count.
    let everywhere = harness.get_by_label_contains("◇ Everywhere").rect();
    assert!(everywhere.top() < harness.get_by_label_contains("✓ Default").rect().top());
    harness.get_by_label("   ◇ Everywhere 2");
    click(&mut harness, "   ◇ Everywhere 2");
    assert!(actions(&harness).contains(&AppAction::ShowSpace(SpaceId::GLOBAL)));
    assert_eq!(harness.state().core().active_space(), SpaceId::GLOBAL);
    click(&mut harness, "Everywhere ▾");
    harness.get_by_label_contains("✓ ◇ Everywhere");
    harness.get_by_label("New workspace…");
    assert_eq!(harness.query_all_by_label("Rename…").count(), 0);
    assert_eq!(harness.query_all_by_label("Delete").count(), 0);
}

#[test]
fn the_selector_marks_everywhere_while_it_is_active_with_one_workspace() {
    let (mut harness, _) = harness();
    show_global(&mut harness);
    click(&mut harness, "Everywhere ▾");
    harness.get_by_label_contains("✓ ◇ Everywhere");
}

#[test]
fn the_rail_groups_projects_by_workspace_in_global() {
    let (mut harness, ids) = harness();
    two_workspaces(&mut harness, &ids);
    show_global(&mut harness);
    // Both workspaces' projects, each under its workspace's name, in the
    // user's order of workspaces.
    // The rail's row, not the switchboard's heading: the leftmost.
    let in_rail = |label: &str| {
        harness
            .query_all_by_label(label)
            .map(|n| n.rect())
            .min_by(|a, b| a.left().total_cmp(&b.left()))
            .unwrap()
    };
    let default = harness.get_by_label("DEFAULT").rect();
    let alpha = in_rail("alpha");
    let client = harness.get_by_label("CLIENT").rect();
    let beta = in_rail("beta");
    assert!(default.top() < alpha.top());
    assert!(alpha.top() < client.top());
    assert!(client.top() < beta.top());
    assert_eq!(harness.query_all_by_label("PROJECTS").count(), 0);
    // "All sessions" lists both, each heading naming its workspace.
    assert_eq!(harness.state().core().view(), View::Switchboard);
    harness.get_by_label_contains("across 2 projects");
    harness.get_by_label("Client");
}

#[test]
fn the_rail_counts_sessions_and_decisions_apart_in_global() {
    let (mut harness, ids) = harness();
    two_workspaces(&mut harness, &ids);
    let mut status = dispatch_status();
    status.tickets.truncate(1);
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    show_global(&mut harness);
    assert_eq!(
        harness.state().core().waiting_count(),
        3,
        "the Dock badge counts both"
    );
    // What the rail paints: both workspaces' waiting sessions on "All
    // sessions", not the Dock's total, and the decision on its own row.
    let painted = |h: &Harness<'_, SwitchboardApp>, label: &str| {
        h.get_by_role_and_label(Role::Button, label).value()
    };
    assert_eq!(painted(&harness, "All sessions").as_deref(), Some("2"));
    assert_eq!(painted(&harness, "Dispatch").as_deref(), Some("1"));
}

#[test]
fn pins_two_sessions_from_two_workspaces_into_one_global_set() {
    let (mut harness, ids) = harness();
    two_workspaces(&mut harness, &ids);
    show_global(&mut harness);
    click(&mut harness, "+ New working set");
    let set = first_set(&harness);
    assert!(harness.state().core().working_sets()[0].space.is_global());
    harness.state_mut().dispatched.clear();
    for id in [ids.server, ids.agent] {
        showing(&mut harness, View::Session(id));
        click(&mut harness, "Working sets");
        click(&mut harness, "   Working Set");
        assert!(
            actions(&harness).iter().any(|a| matches!(
                a,
                AppAction::AddToWorkingSet { set: s, target: PinTarget::Session(t), .. }
                    if *s == set && *t == id
            )),
            "{:?}",
            actions(&harness)
        );
    }
    let items: Vec<_> = harness.state().core().working_sets()[0]
        .items
        .iter()
        .map(|i| i.target.clone())
        .collect();
    assert_eq!(
        items,
        vec![
            PinTarget::Session(ids.server),
            PinTarget::Session(ids.agent)
        ]
    );
    assert_eq!(harness.state().core().active_space(), SpaceId::GLOBAL);
}

#[test]
fn a_notice_is_named_in_global() {
    let (mut harness, ids) = harness();
    let client = two_workspaces(&mut harness, &ids);
    show_global(&mut harness);
    harness.state_mut().core_mut_for_seeding().seed_status(
        Some(Notice {
            text: "cannot start codex-agent: gone".into(),
            is_error: true,
            expires_at: None,
            space: Some(client),
            undo: None,
        }),
        None,
        false,
    );
    harness.run_steps(2);
    harness.get_by_label("cannot start codex-agent: gone");
    assert_eq!(harness.query_all_by_label(Notice::ELSEWHERE).count(), 0);
}

#[test]
fn the_switcher_has_no_checkbox_in_global() {
    let (mut harness, ids) = harness();
    two_workspaces(&mut harness, &ids);
    show_global(&mut harness);
    click(&mut harness, "Go to ⌘K");
    assert_eq!(harness.query_all_by_label("All workspaces").count(), 0);
    harness.get_by_label("Default · alpha");
    harness.get_by_label("Client · beta");
}

#[test]
fn adding_a_project_in_global_asks_for_its_workspace() {
    let (mut harness, ids) = harness();
    let client = two_workspaces(&mut harness, &ids);
    show_global(&mut harness);
    // A board names no workspace, so the combo's lines are the only ones.
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "+ Add project");
    type_into(&mut harness, "Name", "gamma");
    type_into(&mut harness, "Root path", "/tmp/gamma");
    // The combo is named by its label and starts on the first workspace.
    let combo = harness.get_by_role_and_label(Role::ComboBox, "Workspace");
    assert_eq!(combo.value().as_deref(), Some("Default"));
    combo.click();
    harness.run_steps(2);
    click(&mut harness, "Client");
    click(&mut harness, "Add");
    assert!(
        actions(&harness).contains(&AppAction::AddProjectTo {
            name: "gamma".into(),
            root: "/tmp/gamma".into(),
            space: client,
        }),
        "{:?}",
        actions(&harness)
    );
}

#[test]
fn a_real_workspace_named_everywhere_keeps_its_script_name() {
    let (mut harness, ids) = harness();
    switchboard::script::run(
        harness.state_mut(),
        "new-workspace Everywhere\nworkspace Default\nmove-project alpha Everywhere\nworkspace Everywhere",
    );
    let core = harness.state().core();
    let everywhere = core.spaces()[1].id;
    assert!(!everywhere.is_global());
    assert_eq!(core.space(everywhere).unwrap().name, SpaceId::GLOBAL_NAME);
    assert_eq!(core.active_space(), everywhere);
    assert_eq!(core.project_space(ids.alpha), Some(everywhere));
    switchboard::script::run(harness.state_mut(), "workspace-global");
    assert_eq!(harness.state().core().active_space(), SpaceId::GLOBAL);
    harness.run_steps(2);
    // The real one's row has no diamond; global's does.
    click(&mut harness, "Everywhere ▾");
    harness.get_by_label_contains("✓ ◇ Everywhere");
    harness.get_by_label_contains("   Everywhere");
}

#[test]
fn a_project_moves_to_another_workspace_from_its_board() {
    let (mut harness, ids) = harness();
    let clock = switchboard::core::Clock::at(1);
    harness
        .state_mut()
        .core_mut_for_seeding()
        .dispatch(AppAction::NewSpace("Client".into()), clock);
    harness
        .state_mut()
        .core_mut_for_seeding()
        .dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), clock);
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "Move to");
    click(&mut harness, "Client");
    let client = harness.state().core().spaces()[1].id;
    assert!(
        actions(&harness).contains(&AppAction::MoveProjectToSpace(ids.alpha, client)),
        "{:?}",
        actions(&harness)
    );
    // The project is gone from this workspace's rail and the board gave
    // way to the switchboard.
    assert_eq!(harness.query_all_by_label("alpha").count(), 0);
    assert!(harness.query_all_by_label("beta").count() > 0);
}

#[test]
fn the_settings_menu_turns_the_scheduled_update_check_off() {
    let (mut harness, _) = harness();
    assert!(harness.state().core().settings().check_for_updates);
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    harness.get_by_label("What's new");
    click(&mut harness, "Check for updates automatically");
    assert!(actions(&harness).contains(&AppAction::SetCheckForUpdates(false)));
    assert!(!harness.state().core().settings().check_for_updates);
}

/// A harness tall enough that the Settings menu's last row is on screen.
fn tall_harness() -> Harness<'static, SwitchboardApp> {
    let services = fake_services(
        FakeOpener::default(),
        FakeSecrets::default(),
        FakeHost::default(),
    );
    harness_sized(services, egui::vec2(1200.0, 1400.0)).0
}

/// The running version's heading as the dialog writes it.
fn running_heading() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let sections =
        switchboard::core::changelog::parse_changelog(switchboard::core::changelog::BUILT_IN);
    let date = sections
        .iter()
        .find(|s| s.version == version)
        .and_then(|s| s.date.clone())
        .expect("the running version has a dated section");
    format!("{version} · {date}")
}

#[test]
fn whats_new_shows_a_found_release_above_the_running_version() {
    let mut harness = tall_harness();
    let release = switchboard::ports::updates::Release {
        version: "99.0.0".into(),
        notes: "### Fixed\n\n- A found fix.\n\nBuilt from abc. Install by hand:\n".into(),
        asset_url: "https://x/Switchboard.zip".into(),
        asset_name: "Switchboard.zip".into(),
        digest_url: None,
        published_at: Some("2099-01-02T03:04:05Z".into()),
    };
    harness
        .state_mut()
        .dispatch(AppAction::UpdateChecked(Ok(Some(release))));
    harness.run_steps(2);
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    click(&mut harness, "What's new");
    let found = harness.get_by_label("99.0.0 · 2099-01-02").rect().top();
    harness.get_by_label("NOT INSTALLED");
    harness.get_by_label("•  A found fix.");
    assert_eq!(harness.query_all_by_label_contains("Built from").count(), 0);
    let running = harness
        .get_by_label(running_heading().as_str())
        .rect()
        .top();
    assert!(found < running, "the found release comes first");
    harness.get_by_label("RUNNING");
    let mut fixed: Vec<f32> = harness
        .query_all_by_label("FIXED")
        .map(|n| n.rect().top())
        .collect();
    fixed.sort_by(f32::total_cmp);
    assert!(fixed.len() >= 2, "{fixed:?}");
    assert!(found < fixed[0] && fixed[0] < running && running < fixed[1]);
    // A window just shown takes a pointer click only once it has
    // settled, a few frames on.
    harness.run_steps(10);
    click(&mut harness, "Close");
    assert!(!harness.state().ui_state.whats_new_dialog);
    assert_eq!(harness.query_all_by_label("RUNNING").count(), 0);
}

#[test]
fn whats_new_with_nothing_found_shows_only_the_built_in_changelog() {
    let mut harness = tall_harness();
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    click(&mut harness, "What's new");
    harness.get_by_label(running_heading().as_str());
    harness.get_by_label("RUNNING");
    assert_eq!(harness.query_all_by_label("NOT INSTALLED").count(), 0);
    assert_eq!(
        harness
            .query_all_by_label_contains("Earlier changes since your version")
            .count(),
        0
    );
}

#[test]
fn the_settings_menu_toggles_opening_the_terminal_on_launch() {
    let (mut harness, _) = harness();
    assert!(!harness.state().core().settings().open_terminal_on_launch);
    click(&mut harness, "Settings");
    click(&mut harness, "Open the terminal when an agent starts");
    assert!(actions(&harness).contains(&AppAction::SetOpenTerminalOnLaunch(true)));
    assert!(harness.state().core().settings().open_terminal_on_launch);
}

/// The trigger field in Voice & input.
fn trigger_field<'h>(h: &'h mut Harness<'static, SwitchboardApp>) -> egui_kittest::Node<'h> {
    h.get_by_label("Trigger word")
}

#[test]
fn clicking_into_a_settings_field_keeps_the_menu_open() {
    let (mut harness, _) = harness();
    click(&mut harness, "Settings");
    click(&mut harness, "Voice & input");
    harness.get_by_label("Captions while listening");
    trigger_field(&mut harness).click();
    harness.run_steps(2);
    harness.get_by_label("Captions while listening");
    let field = trigger_field(&mut harness);
    field.focus();
    field.type_text("Jarvis");
    harness.run_steps(2);
    // Leaving the field commits the trigger word.
    harness.get_by_label("Captions while listening").focus();
    harness.run_steps(2);
    assert_eq!(harness.state().core().settings().voice.trigger, "Jarvis");
    harness.get_by_label("Captions while listening");
}

fn type_into(harness: &mut Harness<'static, SwitchboardApp>, label: &str, text: &str) {
    let field = harness.get_by_label(label);
    field.focus();
    field.type_text(text);
    harness.run_steps(2);
}

#[test]
fn the_rail_lists_projects_most_recent_first() {
    let (harness, _) = harness();
    let alpha = harness.get_by_role_and_label(Role::Button, "alpha").rect();
    let beta = harness.get_by_role_and_label(Role::Button, "beta").rect();
    assert!(
        alpha.min.y < beta.min.y,
        "alpha was active last, so it comes first in the rail"
    );
}

#[test]
fn clicking_a_project_dispatches_show_board() {
    let (mut harness, ids) = harness();
    harness.get_by_role_and_label(Role::Button, "beta").click();
    harness.run_steps(2);
    assert_eq!(actions(&harness), vec![AppAction::ShowBoard(ids.beta)]);
}

/// Frames for an animated scroll to arrive: egui eases `scroll_to_me`
/// over several frames rather than jumping.
const SCROLLED: usize = 8;

/// Thirty projects `p00`..`p29`, most recent first, and on `p00` thirty
/// shells and five commands, in a window too short for the rail's list.
fn crowded_rail(harness: &mut Harness<'static, SwitchboardApp>) -> Vec<Workspace> {
    let mut spaces: Vec<Workspace> = (0..30u64)
        .map(|n| Workspace::new(project(&format!("p{n:02}"), at(1000 - n))))
        .collect();
    let pid = spaces[0].project.id;
    spaces[0].sessions = (0..35u32)
        .map(|n| {
            if n < 30 {
                record(pid, &format!("shell{n:02}"), SessionKind::Shell, n)
            } else {
                record(pid, &format!("cmd{n:02}"), SessionKind::Command, n)
            }
        })
        .collect();
    harness
        .state_mut()
        .core_mut_for_seeding()
        .seed(spaces.clone(), Vec::new());
    harness.set_size(egui::vec2(1200.0, 420.0));
    harness.run_steps(2);
    spaces
}

/// The rail's node for `label`: the leftmost of those so named.
fn rail_node<'h>(
    harness: &'h Harness<'static, SwitchboardApp>,
    label: &'h str,
) -> egui_kittest::Node<'h> {
    harness
        .query_all_by_label(label)
        .min_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
        .unwrap_or_else(|| panic!("no {label} in the rail"))
}

#[test]
fn the_rail_scrolls_its_list_between_a_fixed_head_and_bottom() {
    let (mut harness, _) = harness();
    let spaces = crowded_rail(&mut harness);
    let window = 420.0;
    let go_to = harness.get_by_label("Go to ⌘K").rect();
    assert!(go_to.bottom() <= window, "Go to is on screen: {go_to:?}");
    let settings = harness.get_by_label("Settings").rect();
    assert!(settings.bottom() <= window, "Settings is on screen");
    // The head stays put above the list.
    let all = rail_node(&harness, "All sessions").rect();
    assert!(all.bottom() < go_to.top());
    // The list stops at Go to: p29 starts below Go to's top, off the
    // list until it is scrolled to.
    let p29 = rail_node(&harness, "p29").rect();
    assert!(p29.top() > go_to.top(), "p29 starts off the list");
    rail_node(&harness, "p29").scroll_to_me();
    harness.run_steps(SCROLLED);
    let p29 = rail_node(&harness, "p29").rect();
    assert!(
        p29.bottom() <= go_to.top(),
        "p29 scrolled above Go to: {p29:?} vs {go_to:?}"
    );
    assert_eq!(
        harness.get_by_label("Go to ⌘K").rect(),
        go_to,
        "Go to stays"
    );
    harness.state_mut().dispatched.clear();
    rail_node(&harness, "p29").click();
    harness.run_steps(2);
    assert_eq!(
        actions(&harness),
        vec![AppAction::ShowBoard(spaces[29].project.id)]
    );
    click(&mut harness, "Go to ⌘K");
    assert!(harness.state().ui_state.palette.is_some());
}

#[test]
fn the_rail_scrolls_a_sessions_neighbours() {
    let (mut harness, _) = harness();
    let spaces = crowded_rail(&mut harness);
    let first = spaces[0].sessions[0].id;
    showing(&mut harness, View::Session(first));
    let window = 420.0;
    for label in ["Terminal ⌘T", "Files ⌘B", "Notes ⌘N", "Go to ⌘K"] {
        let rect = rail_node(&harness, label).rect();
        assert!(rect.bottom() <= window, "{label} is on screen: {rect:?}");
    }
    let terminal = rail_node(&harness, "Terminal ⌘T").rect();
    let last = rail_node(&harness, "cmd34").rect();
    assert!(
        last.top() > terminal.top(),
        "the last command starts off the list"
    );
    rail_node(&harness, "cmd34").scroll_to_me();
    harness.run_steps(SCROLLED);
    let last = rail_node(&harness, "cmd34").rect();
    assert!(
        last.bottom() <= terminal.top(),
        "cmd34 scrolled above Terminal: {last:?} vs {terminal:?}"
    );
    harness.state_mut().dispatched.clear();
    rail_node(&harness, "cmd34").click();
    harness.run_steps(2);
    assert_eq!(
        actions(&harness),
        vec![AppAction::ShowSession(spaces[0].sessions[34].id)]
    );
    showing(&mut harness, View::Session(first));
    harness.state_mut().dispatched.clear();
    rail_node(&harness, "Files ⌘B").click();
    harness.run_steps(2);
    assert!(
        actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::SetFilesOpen(_)))
    );
}

#[test]
fn the_rail_does_not_scroll_when_it_fits() {
    let (mut harness, _) = harness();
    let alpha = rail_node(&harness, "alpha").rect();
    rail_node(&harness, "alpha").scroll_down();
    harness.run_steps(SCROLLED);
    assert_eq!(rail_node(&harness, "alpha").rect(), alpha);
}

#[test]
fn the_rail_follows_a_new_selection_once() {
    let (mut harness, _) = harness();
    let spaces = crowded_rail(&mut harness);
    let go_to = harness.get_by_label("Go to ⌘K").rect();
    let p00 = rail_node(&harness, "p00").rect();
    showing(&mut harness, View::Board(spaces[29].project.id));
    harness.run_steps(SCROLLED);
    let p29 = rail_node(&harness, "p29").rect();
    assert!(
        p29.top() >= p00.top() - 1.0 && p29.bottom() <= go_to.top(),
        "the selected row is followed into sight: {p29:?}"
    );
    // A manual scroll back up is left alone.
    for _ in 0..10 {
        rail_node(&harness, "p29").scroll_up();
        harness.run_steps(1);
    }
    harness.run_steps(SCROLLED);
    let back = rail_node(&harness, "p00").rect();
    assert_eq!(back, p00, "the first rows are back");
    // Long enough for any late follow to have pulled the list down.
    harness.run_steps(SCROLLED);
    assert_eq!(rail_node(&harness, "p00").rect(), p00, "and stay");
}

#[test]
fn switchboard_lists_sessions_from_both_projects() {
    let (harness, _) = harness();
    // Once in the rail, once as the page title.
    assert_eq!(harness.query_all_by_label("All sessions").count(), 2);
    // Agents and shells only; commands and services stay on the board.
    for name in ["server", "codex-agent"] {
        harness.get_by_label(name);
    }
    assert!(harness.query_by_label("build").is_none());
    assert!(harness.query_by_label("deploy").is_none());
}

#[test]
fn board_lists_the_projects_sessions_and_notes() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    for name in ["build", "server", "deploy"] {
        harness.get_by_label(name);
    }
    assert!(harness.query_by_label("codex-agent").is_none());
    harness.get_by_label("notes for alpha");
    harness.get_by_label("README.md");
    // The waiting session's card says why it waits; the pane title
    // would only get in the way of that.
    harness.get_by_label("permission for Bash");
    assert!(harness.query_by_label("make: all").is_none());
}

#[test]
fn clicking_a_card_dispatches_show_session() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "server");
    assert_eq!(actions(&harness), vec![AppAction::ShowSession(ids.server)]);
}

#[test]
fn board_separates_commands_and_services_from_sessions() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    harness.get_by_label("AGENTS AND SHELLS");
    harness.get_by_label("COMMANDS AND SERVICES");
    // The shell is a card with Open and Kill; a command's card has Open
    // too (its page), and ▶ Run is the only thing that runs it.
    assert!(harness.get_all_by_label("Open").count() >= 2);
    harness.get_all_by_label("▶ Run").next().unwrap();
    harness.get_all_by_label("Open").nth(1).unwrap().click();
    harness.run_steps(2);
    let dispatched = actions(&harness);
    assert!(matches!(
        dispatched[0],
        AppAction::ShowSession(id) if id == ids.build || id == ids.deploy || id == ids.lint
    ));
}

/// Click `item` in the session header's More, under "Commands and
/// services".
fn more_entry(harness: &mut Harness<'static, SwitchboardApp>, item: &str) {
    if harness.query_by_label("Commands and services").is_none() {
        click(harness, "More");
    }
    click(harness, "Commands and services");
    click(harness, item);
}

#[test]
fn run_bar_runs_commands_and_toggles_services() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.server));
    // A session page has no run bar: the entries are under More.
    assert!(harness.query_by_label("Open build").is_none());
    more_entry(&mut harness, "Run build");
    more_entry(&mut harness, "Start deploy");
    more_entry(&mut harness, "Open lint");
    let dispatched = actions(&harness);
    assert!(dispatched.contains(&AppAction::RestartSession(ids.build)));
    assert!(dispatched.contains(&AppAction::RestartSession(ids.deploy)));
    // Unapproved: Open shows the Run tab instead of the page, opening
    // the side, and its Run is not offered.
    assert!(!dispatched.contains(&AppAction::RestartSession(ids.lint)));
    assert!(!dispatched.contains(&AppAction::ShowSession(ids.lint)));
    assert!(dispatched.contains(&AppAction::SetSideTab(SideTab::Run)));
    assert!(dispatched.contains(&AppAction::SetFilesOpen(true)));
    harness.get_by_label("cargo clippy");
    harness.state_mut().dispatched.clear();
    more_entry(&mut harness, "Run lint");
    assert!(actions(&harness).is_empty());
    more_entry(&mut harness, "Open build");
    assert_eq!(actions(&harness), vec![AppAction::ShowSession(ids.build)]);
    // The bar is on the board, without opening anything; build is
    // running since the click, so its glyph now stops it.
    showing(&mut harness, View::Board(ids.alpha));
    harness.get_by_label("Open build");
    harness.get_by_label("Stop build");
}

#[test]
fn more_opens_the_run_tab_and_the_side() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.server));
    more_entry(&mut harness, "Open Run tab (Cmd+R)");
    assert_eq!(
        actions(&harness),
        vec![
            AppAction::SetSideTab(SideTab::Run),
            AppAction::SetFilesOpen(true)
        ]
    );
}

#[test]
fn run_bar_shows_a_running_commands_last_line_and_hover_after() {
    let (mut harness, ids) = harness();
    harness
        .state_mut()
        .ui_state
        .captions
        .insert(ids.build, "compiled 12 files".into());
    showing(&mut harness, View::Board(ids.alpha));
    // Finished: the line is on the hover only.
    assert!(harness.query_by_label("compiled 12 files").is_none());
    harness
        .ctx
        .all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
    harness.get_by_label("Open build").hover();
    harness.run_steps(3);
    harness.get_by_label_contains("never run");
    harness.get_by_label_contains("Open: runs and output");
    // Running: the line sits next to the button with a spinner.
    let mut host = harness
        .state()
        .core()
        .host_status(ids.server)
        .unwrap()
        .clone();
    host.id = HostId(ids.build.host_name());
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![host]));
    harness.run_steps(2);
    harness.get_by_label("compiled 12 files");
}

#[test]
fn card_buttons_kill_running_and_remove_stopped_sessions() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    // Only `server` is running, so it alone offers Kill; its Open (the
    // first on the board, in the sessions grid) goes last: it leaves the
    // board for the session.
    click(&mut harness, "Kill");
    harness.get_all_by_label("Remove").next().unwrap().click();
    harness.run_steps(2);
    harness.get_all_by_label("Open").next().unwrap().click();
    harness.run_steps(2);
    let dispatched = actions(&harness);
    assert_eq!(dispatched[0], AppAction::KillSession(ids.server));
    assert!(matches!(
        dispatched[1],
        AppAction::RemoveSession(id) if id == ids.build || id == ids.deploy
    ));
    assert_eq!(dispatched[2], AppAction::ReturnToSession(ids.server));
}

#[test]
fn new_session_dialog_dispatches_new_session() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "New session");
    harness.get_by_label("Create a session");
    type_into(&mut harness, "Name", "review");
    click(&mut harness, "Codex");
    click(&mut harness, "Create");
    assert_eq!(
        actions(&harness),
        vec![AppAction::NewSession {
            project: ids.alpha,
            name: "review".into(),
            kind: SessionKind::Agent(AgentKind::Codex),
            cwd: PathBuf::from("/work/alpha"),
            launch: Launch::Shell,
            outputs: Vec::new(),
        }]
    );
    assert!(harness.query_by_label("Create a session").is_none());
}

#[test]
fn new_command_session_carries_the_command() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "New session");
    type_into(&mut harness, "Name", "tests");
    click(&mut harness, "Command");
    type_into(&mut harness, "Command line", "make test");
    click(&mut harness, "Create");
    let dispatched = actions(&harness);
    assert_eq!(dispatched.len(), 1);
    match &dispatched[0] {
        AppAction::NewSession {
            name,
            kind,
            launch: Launch::Command { command, shell },
            ..
        } => {
            assert_eq!(name, "tests");
            assert_eq!(*kind, SessionKind::Command);
            assert_eq!(command, "make test");
            assert!(!shell.is_empty());
        }
        other => panic!("expected a command launch, got {other:?}"),
    }
}

#[test]
fn cancelling_the_session_dialog_dispatches_nothing() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "New session");
    click(&mut harness, "Cancel");
    assert!(actions(&harness).is_empty());
    assert!(harness.query_by_label("Create a session").is_none());
}

#[test]
fn add_project_dialog_dispatches_add_project() {
    let (mut harness, _) = harness();
    click(&mut harness, "+ Add project");
    type_into(&mut harness, "Name", "gamma");
    type_into(&mut harness, "Root path", "/work/gamma");
    click(&mut harness, "Add");
    assert_eq!(
        actions(&harness),
        vec![AppAction::AddProject {
            name: "gamma".into(),
            root: PathBuf::from("/work/gamma"),
        }]
    );
}

#[test]
fn notice_bar_shows_the_notice_and_dismisses_it() {
    let (mut harness, _) = harness();
    harness.state_mut().core_mut_for_seeding().seed_status(
        Some(Notice {
            text: "Recovered alpha from backup".into(),
            is_error: true,
            expires_at: None,
            space: None,
            undo: None,
        }),
        None,
        false,
    );
    harness.run_steps(2);
    harness.get_by_label("Recovered alpha from backup");
    click(&mut harness, "Dismiss");
    assert_eq!(actions(&harness), vec![AppAction::DismissNotice]);
}

#[test]
fn a_removal_notice_offers_undo() {
    let (mut harness, ids) = harness();
    harness.state_mut().core_mut_for_seeding().seed_status(
        Some(Notice {
            text: "Removed build".into(),
            is_error: false,
            expires_at: None,
            space: None,
            undo: Some(ids.build),
        }),
        None,
        false,
    );
    harness.run_steps(2);
    click(&mut harness, "Undo");
    assert_eq!(actions(&harness), vec![AppAction::UndoRemove(ids.build)]);
}

#[test]
fn host_error_and_read_only_tag_are_shown() {
    let (mut harness, _) = harness();
    harness.state_mut().core_mut_for_seeding().seed_status(
        None,
        Some("tmux 3.2 or newer is required".into()),
        true,
    );
    harness.run_steps(2);
    harness.get_by_label("tmux 3.2 or newer is required");
    harness.get_by_label("read-only");
}

/// A project rooted in a real temp directory, for the file side, with one
/// agent session so the side can be toggled next to its message box.
fn file_project(
    harness: &mut Harness<'static, SwitchboardApp>,
) -> (tempfile::TempDir, ProjectId, RecordId) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("docs")).unwrap();
    std::fs::create_dir_all(dir.path().join("target")).unwrap();
    std::fs::write(dir.path().join("README.md"), "# Hello\n\nfrom the readme").unwrap();
    std::fs::write(dir.path().join("docs/design.md"), "# Design").unwrap();
    std::fs::write(dir.path().join("target/out.bin"), "x").unwrap();
    std::fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
    let mut p = project("files", at(200));
    p.root = dir.path().to_path_buf();
    let pid = p.id;
    let shell = record(pid, "sh", SessionKind::Agent(AgentKind::ClaudeCode), 0);
    let sid = shell.id;
    let mut ws = Workspace::new(p);
    ws.sessions = vec![shell];
    harness
        .state_mut()
        .core_mut_for_seeding()
        .seed(vec![ws], Vec::new());
    showing(harness, View::Board(pid));
    (dir, pid, sid)
}

#[test]
fn a_wide_table_in_a_document_scrolls_sideways_while_prose_wraps() {
    let (mut harness, _) = harness();
    let (dir, pid, _) = file_project(&mut harness);
    let prose = "words that wrap ".repeat(60);
    let cell = "cell text ".repeat(40);
    let unbreakable = "x".repeat(400);
    std::fs::write(
        dir.path().join("README.md"),
        format!(
            "# T\n\n{prose}\n\n| a | b |\n|---|---|\n| {cell} | last |\n\n\
             | c | d |\n|---|---|\n| {unbreakable} | far |\n"
        ),
    )
    .unwrap();
    showing(
        &mut harness,
        View::Document(pid, dir.path().join("README.md")),
    );
    // The side panel begins where the document view ends.
    let viewport = harness.get_by_label("Find").rect().left();
    let prose_rect = harness.get_by_label_contains("words that wrap").rect();
    assert!(
        prose_rect.right() <= viewport + 1.0,
        "prose wraps at the view: {prose_rect:?} vs {viewport}"
    );
    assert!(prose_rect.height() > 40.0, "prose takes several lines");
    // A cell of words wraps inside its column, so the table fits.
    let cell_rect = harness.get_by_label_contains("cell text").rect();
    assert!(cell_rect.height() > 40.0, "the cell wraps: {cell_rect:?}");
    let last = harness.get_by_label("last").rect();
    assert!(last.right() <= viewport, "the table fits: {last:?}");
    assert!(last.left() >= cell_rect.right(), "columns apart");
    // A word that cannot break makes its table wider than the view;
    // the document scrolls sideways to reach the far cell.
    let before = harness.get_by_label("far").rect().left();
    assert!(before > viewport, "the far cell starts off screen");
    harness.event(egui::Event::PointerMoved(prose_rect.center()));
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(-400.0, 0.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
        source: egui::MouseWheelSource::Wheel,
    });
    harness.run_steps(3);
    let after = harness.get_by_label("far").rect().left();
    assert!(after < before - 100.0, "{before} -> {after}");
}

#[test]
fn file_tree_previews_a_file_and_hands_off_to_the_editor() {
    let opener = FakeOpener::default();
    let (mut harness, _) = harness_with(opener.clone());
    let (dir, pid, _) = file_project(&mut harness);
    // Ignored directories stay out of the tree; folders open on click.
    assert!(harness.query_by_label("⏵ target").is_none());
    click(&mut harness, "⏵ docs");
    harness.get_by_label("  design.md");
    harness.get_by_label("Select a file to preview it here.");
    // A click previews in the side's bottom half and stays on the board;
    // Expand opens the full view.
    click(&mut harness, "  README.md");
    let readme = dir.path().join("README.md");
    harness.get_by_label("from the readme");
    assert_eq!(harness.state().core().view(), View::Board(pid));
    assert!(!actions(&harness).contains(&AppAction::ShowDocument(pid, readme.clone())));
    click(&mut harness, "Expand");
    assert!(actions(&harness).contains(&AppAction::ShowDocument(pid, readme.clone())));
    assert_eq!(
        harness.state().core().view(),
        View::Document(pid, readme.clone())
    );
    harness.get_by_label("from the readme");
    click(&mut harness, "Open in editor");
    click(&mut harness, "Reveal");
    // The seeded project already pins README.md, so the button unpins first.
    click(&mut harness, "Unpin");
    click(&mut harness, "Pin");
    assert_eq!(opener.state().edited, vec![(String::new(), readme.clone())]);
    assert_eq!(opener.state().revealed, vec![readme.clone()]);
    assert!(actions(&harness).contains(&AppAction::UnpinDocument(pid, "README.md".into())));
    assert!(actions(&harness).contains(&AppAction::PinDocument(pid, "README.md".into())));
    harness.get_by_label("Unpin");
    harness
        .get_all_by_role_and_label(Role::Button, "Back")
        .next()
        .unwrap()
        .click();
    harness.run_steps(2);
    assert_eq!(harness.state().core().view(), View::Board(pid));
}

#[test]
fn finder_matches_across_the_project() {
    let (mut harness, _) = harness();
    let (_dir, pid, _) = file_project(&mut harness);
    type_into(&mut harness, "Find", "dsgn");
    // The index is built on a thread.
    frames_until(&mut harness, "the finder's match", |h| {
        h.query_by_label("docs/design.md").is_some()
    });
    click(&mut harness, "docs/design.md");
    harness.get_by_label("Design");
    assert_eq!(harness.state().core().view(), View::Board(pid));
    assert!(harness.query_by_label("target/out.bin").is_none());
}

#[test]
fn session_view_toggles_the_file_side_with_a_preview() {
    let (mut harness, _) = harness();
    let (_dir, pid, sid) = file_project(&mut harness);
    showing(&mut harness, View::Session(sid));
    assert!(harness.query_by_label("Find").is_none());
    let toggle = |harness: &mut Harness<'static, SwitchboardApp>| {
        harness.get_by_role_and_label(Role::Button, "Side").click();
        harness.run_steps(2);
    };
    toggle(&mut harness);
    harness.get_by_label("Find");
    click(&mut harness, "  README.md");
    harness.get_by_label("from the readme");
    // The preview lives in the side; the session stays on screen.
    assert_eq!(harness.state().core().view(), View::Session(sid));
    // The pane's × clears the selection.
    click(&mut harness, "×");
    harness.get_by_label("Select a file to preview it here.");
    assert!(harness.query_by_label("from the readme").is_none());
    toggle(&mut harness);
    assert!(harness.query_by_label("Find").is_none());
    // The rail's Files item flips the same state.
    click(&mut harness, "Files ⌘B");
    harness.get_by_label("Find");
    click(&mut harness, "Files ⌘B");
    assert!(harness.query_by_label("Find").is_none());
    // Only sessions have the toggle; boards always show the side, where
    // "Files" is the tab.
    showing(&mut harness, View::Board(pid));
    assert!(harness.query_by_label("Find").is_some());
}

#[test]
fn pinned_card_previews_and_opens() {
    let opener = FakeOpener::default();
    let (mut harness, _) = harness_with(opener.clone());
    let (dir, _pid, _) = file_project(&mut harness);
    // README.md is pinned by the seed.
    click(&mut harness, "Open in app");
    assert_eq!(opener.state().opened, vec![dir.path().join("README.md")]);
}

#[test]
fn the_boards_config_button_edits_project_json_and_save_writes_it() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "Config");
    // No file: the template, and a note that Save creates it.
    harness.get_by_label("No file yet; Save creates it.");
    harness.get_by_label_contains("Valid: 0 commands");
    {
        let draft = harness.state_mut().ui_state.config_dialog.as_mut().unwrap();
        draft.text = "{\"version\":1,\"show\":[\"manager\", \"../up\"]".into();
    }
    harness.run_steps(2);
    harness.get_by_label_contains("Not valid:");
    {
        let draft = harness.state_mut().ui_state.config_dialog.as_mut().unwrap();
        draft.text = "{\"version\":1,\"show\":[\"manager\", \"../up\"]}".into();
    }
    harness.run_steps(2);
    harness.get_by_label_contains("1 shown folders");
    harness.get_by_label_contains("show: \"../up\" skipped");
    click(&mut harness, "Save");
    assert!(harness.state().ui_state.config_dialog.is_none());
    assert!(actions(&harness).iter().any(|a| matches!(
        a,
        AppAction::SaveProjectConfig { project, text } if *project == ids.alpha && text.contains("manager")
    )));
}

#[test]
fn environment_dialog_saves_variables_and_stores_secrets() {
    let secrets = FakeSecrets::default();
    let (mut harness, ids) =
        harness_build(FakeOpener::default(), secrets.clone(), FakeHost::default());
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "Environment");
    click(&mut harness, "Add variable");
    type_into(&mut harness, "Name 1", "TOKEN");
    type_into(&mut harness, "Value 1", "s3cret");
    click(&mut harness, "Secret 1");
    click(&mut harness, "Save");
    let dispatched = actions(&harness);
    assert!(dispatched.iter().any(|a| matches!(
        a,
        AppAction::SetProjectEnv(pid, env)
            if *pid == ids.alpha && env.vars.len() == 1 && env.vars[0].secret && env.vars[0].value.is_empty()
    )));
    let account = format!("project/{}/TOKEN", ids.alpha.0);
    assert_eq!(
        secrets.state().get(&account).map(String::as_str),
        Some("s3cret")
    );
    assert!(harness.state().ui_state.env_dialog.is_none());
}

#[test]
fn quick_switcher_opens_the_best_match_on_enter() {
    let (mut harness, ids) = harness();
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    harness.run_steps(2);
    type_into(&mut harness, "Search", "srv");
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::ShowSession(ids.server)));
    assert_eq!(harness.state().core().view(), View::Session(ids.server));
    assert!(harness.state().ui_state.palette.is_none());
}

#[test]
fn run_tab_lists_definitions_and_approves() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    // The board's command card shows the command line; the Run tab
    // shows it again with the definition.
    assert_eq!(harness.query_all_by_label("cargo clippy").count(), 1);
    click(&mut harness, "Run");
    assert!(actions(&harness).contains(&AppAction::SetSideTab(SideTab::Run)));
    assert_eq!(harness.query_all_by_label("cargo clippy").count(), 2);
    harness.get_by_label_contains("RUSTFLAGS (not defined)");
    harness.get_by_label("needs approval");
    // The user's own service is listed too (also on the board's cards).
    assert!(harness.query_all_by_label("deploy").next().is_some());
    click(&mut harness, "Approve");
    assert!(actions(&harness).contains(&AppAction::ApproveDefinition(ids.lint)));
    let lint = harness.state().core().session(ids.lint).unwrap().clone();
    assert_eq!(lint.approved_hash.as_deref(), Some("h1"));
    assert_eq!(lint.approval(), Approval::Approved);
    harness.get_by_label("approved");
    click(&mut harness, "Revoke");
    assert!(actions(&harness).contains(&AppAction::RevokeApproval(ids.lint)));
    harness.get_by_label("needs approval");
    // Back to the files.
    click(&mut harness, "Files");
    harness.get_by_label("Find");
}

#[test]
fn cmd_r_opens_the_run_tab_beside_a_session() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.server));
    assert!(harness.query_by_label("cargo clippy").is_none());
    let press = |harness: &mut Harness<'static, SwitchboardApp>, key| {
        harness.key_press_modifiers(egui::Modifiers::COMMAND, key);
        harness.run_steps(2);
    };
    press(&mut harness, egui::Key::R);
    let dispatched = actions(&harness);
    assert!(dispatched.contains(&AppAction::SetSideTab(SideTab::Run)));
    assert!(dispatched.contains(&AppAction::SetFilesOpen(true)));
    harness.get_by_label("cargo clippy");
    // Cmd+B switches the open side to Files; a second Cmd+B closes it,
    // and Cmd+R then reopens it straight on Run.
    press(&mut harness, egui::Key::B);
    harness.get_by_label("Find");
    assert!(harness.query_by_label("cargo clippy").is_none());
    press(&mut harness, egui::Key::B);
    assert!(harness.query_by_label("Find").is_none());
    assert!(!harness.state().core().settings().files_open);
    press(&mut harness, egui::Key::R);
    harness.get_by_label("cargo clippy");
    press(&mut harness, egui::Key::R);
    assert!(harness.query_by_label("cargo clippy").is_none());
    // An unapproved command is refused even if something asks for it.
    harness
        .state_mut()
        .dispatch(AppAction::RestartSession(ids.lint));
    harness.run_steps(2);
    harness.get_by_label_contains("not approved");
}

#[test]
fn exited_command_shows_its_last_output() {
    let (mut harness, ids) = harness();
    let dir = MemoryStore::default().data_dir().join("scrollback");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}.vt", ids.deploy.host_name()));
    std::fs::write(&path, "npm ERR! deploy failed\n").unwrap();
    showing(&mut harness, View::Session(ids.deploy));
    harness.state_mut().poll_now();
    harness.run_steps(2);
    harness.get_by_label_contains("last output kept on disk");
    assert!(
        harness
            .query_all_by_value("npm ERR! deploy failed")
            .next()
            .is_some()
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn service_header_offers_restart_and_autostart() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.deploy));
    click(&mut harness, "▶ Start");
    click(&mut harness, "Autostart");
    let dispatched = actions(&harness);
    assert!(dispatched.contains(&AppAction::RestartSession(ids.deploy)));
    assert!(dispatched.contains(&AppAction::SetAutostart(ids.deploy, true)));
    // Agents cannot be restarted from the header.
    showing(&mut harness, View::Session(ids.agent));
    assert!(harness.query_by_label("Restart").is_none());
}

#[test]
fn session_view_renames_on_enter() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.server));
    click(&mut harness, "Rename");
    type_into(&mut harness, "Session name", " v2");
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    assert!(
        actions(&harness).contains(&AppAction::RenameSession(ids.server, "server v2".into())),
        "{:?}",
        actions(&harness)
    );
    // The title and the rail row both carry the new name.
    assert_eq!(harness.query_all_by_label("server v2").count(), 2);
}

#[test]
fn escape_cancels_a_session_rename() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(claude));
    click(&mut harness, "Rename");
    type_into(&mut harness, "Session name", " v2");
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(harness.query_by_label("Session name").is_none());
    assert!(harness.state().ui_state.rename_draft.is_none());
    let core = harness.state().core();
    assert_eq!(core.view(), View::Session(claude));
    assert_eq!(core.session(claude).unwrap().name, "claude-agent");
    let acts = actions(&harness);
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, AppAction::RenameSession(..) | AppAction::Back)),
        "{acts:?}"
    );
}

#[test]
fn escape_cancels_a_working_set_rename() {
    let (mut harness, ids) = harness();
    working_set_of_two(&mut harness, &ids);
    let set = first_set(&harness);
    let name = harness.state().core().working_sets()[0].name.clone();
    click(&mut harness, "Rename");
    type_into(&mut harness, "Working set name", " (hotfix)");
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(harness.query_by_label("Working set name").is_none());
    assert!(harness.state().ui_state.set_rename.is_none());
    let core = harness.state().core();
    assert_eq!(core.view(), View::WorkingSet(set));
    assert_eq!(core.working_sets()[0].name, name);
    let acts = actions(&harness);
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, AppAction::RenameWorkingSet { .. } | AppAction::Back)),
        "{acts:?}"
    );
}

/// With no terminal pane to take the focus, the frame that cancels a
/// rename leaves nothing focused, so an Escape in the very next frame is
/// Back rather than a second blur.
#[test]
fn the_escape_after_a_cancelled_rename_goes_back() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(claude));
    click(&mut harness, "Rename");
    harness.get_by_label("Session name").focus();
    harness.run_steps(2);
    // kittest runs one frame per queued event: the second press lands
    // in the frame right after the cancel.
    harness.key_down(egui::Key::Escape);
    harness.key_down(egui::Key::Escape);
    harness.step();
    harness.key_up(egui::Key::Escape);
    harness.run_steps(2);
    let backs = actions(&harness)
        .into_iter()
        .filter(|a| *a == AppAction::Back)
        .count();
    assert_eq!(backs, 1, "{:?}", actions(&harness));
}

/// The gate spends the Escape before anything is drawn, so a live pane
/// beside the field never sees it. The harness has no live pane; the
/// key being gone from the frame's input stands in for one.
#[test]
fn the_escape_that_cancels_a_rename_reaches_nothing_else() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.server));
    click(&mut harness, "Rename");
    harness.get_by_label("Session name").focus();
    harness.run_steps(2);
    harness.key_down(egui::Key::Escape);
    harness.step();
    assert!(harness.state().ui_state.rename_draft.is_none());
    assert!(!harness.ctx.input(|i| i.key_pressed(egui::Key::Escape)));
}

#[test]
fn session_view_header_buttons_dispatch() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.server));
    // The title, and the rail row for the same session.
    assert_eq!(harness.query_all_by_label("server").count(), 2);
    harness.get_by_label("shell");
    harness.get_by_label("/work/server");
    harness.get_by_label("Embedded terminal disabled.");
    click(&mut harness, "Open in terminal");
    click(&mut harness, "Kill");
    // Back lives in the session header; the rail offers the board.
    assert_eq!(
        harness
            .get_all_by_role_and_label(Role::Button, "Back")
            .count(),
        1
    );
    harness.get_by_role_and_label(Role::Button, "← Board");
    // The rail keeps agents and shells apart from commands and services,
    // in that order, as the board does.
    let shell = harness.get_all_by_label("server").last().unwrap().rect();
    let label = harness.get_by_label("COMMANDS AND SERVICES").rect();
    let command = harness.get_by_role_and_label(Role::Button, "build").rect();
    assert!(shell.bottom() <= label.top() && label.bottom() <= command.top());
    assert_eq!(
        actions(&harness),
        vec![
            AppAction::ReturnToSession(ids.server),
            AppAction::KillSession(ids.server),
        ]
    );
}

#[test]
fn agent_session_runs_in_ghostty_and_shows_its_snapshot() {
    let (mut harness, ids) = harness();
    harness
        .state_mut()
        .ui_state
        .snapshots
        .insert(ids.agent, "⏺ pong".into());
    showing(&mut harness, View::Session(ids.agent));
    harness.get_by_label_contains("runs in Ghostty");
    assert!(harness.query_all_by_value("⏺ pong").next().is_some());
    harness.get_by_label("Return");
}

#[test]
fn editing_notes_dispatches_set_session_notes() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.build));
    assert!(
        harness.query_by_label("Session notes").is_none(),
        "notes live in the side"
    );
    // The rail item opens the side on the Notes tab.
    click(&mut harness, "Notes ⌘N");
    harness.get_by_label("Session notes");
    type_into(&mut harness, "Session notes", "flaky on CI");
    let dispatched = actions(&harness);
    assert!(
        dispatched
            .iter()
            .any(|a| matches!(a, AppAction::SetSessionNotes(id, text) if *id == ids.build && text.ends_with("flaky on CI"))),
        "got {dispatched:?}"
    );
    // The same item closes the side again.
    click(&mut harness, "Notes ⌘N");
    assert!(!harness.state().core().settings().files_open);
}

#[test]
fn the_notes_tab_is_only_offered_beside_a_session() {
    let (mut harness, ids) = harness();
    harness
        .state_mut()
        .dispatch(AppAction::SetSideTab(SideTab::Notes));
    harness.state_mut().dispatch(AppAction::SetFilesOpen(true));
    showing(&mut harness, View::Session(ids.build));
    harness.get_by_label("Session notes");
    // A board keeps the choice but shows Files.
    showing(&mut harness, View::Board(ids.alpha));
    assert!(harness.query_by_label("Notes").is_none());
    harness.get_by_label("Find");
    assert_eq!(harness.state().core().settings().side_tab, SideTab::Notes);
}

#[test]
fn escape_goes_back() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert_eq!(actions(&harness), vec![AppAction::Back]);
}

#[test]
fn command_digits_switch_projects() {
    let (mut harness, ids) = harness();
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num2);
    harness.run_steps(2);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num0);
    harness.run_steps(2);
    assert_eq!(
        actions(&harness),
        vec![AppAction::ShowBoard(ids.beta), AppAction::ShowSwitchboard]
    );
}

#[test]
fn waiting_badge_counts_waiting_sessions() {
    let (harness, _) = harness();
    // The summary line of the all-sessions view.
    harness.get_by_label("1 waiting on you");
    // The card's kicker names the state; its body says why.
    harness.get_by_label_contains("WAITING ON YOU");
    harness.get_by_label("permission for Bash");
}

#[test]
fn waiting_reason_is_shown_in_the_session_header() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Session(ids.server));
    harness.get_by_label("waiting on you: permission for Bash");
}

/// An idle agent whose last Stop left work in flight says how much, and
/// still reads idle rather than waiting on you.
#[test]
fn an_idle_agent_with_pending_work_says_so_in_the_header() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    let host: Vec<HostStatus> = workspaces
        .iter()
        .flat_map(|w| &w.sessions)
        .filter_map(|s| core.host_status(s.id).cloned())
        .collect();
    let record = workspaces
        .iter_mut()
        .flat_map(|w| &mut w.sessions)
        .find(|s| s.id == id)
        .unwrap();
    record.activity = Activity::Idle;
    record.last_stop_at = Some(SystemTime::now());
    record.pending_at_stop = Some(StopPending {
        tasks: vec!["shell".into()],
        wakeups: vec![Wakeup {
            fire_at: None,
            recurring: true,
        }],
    });
    core.seed(workspaces, host);
    showing(&mut harness, View::Session(id));
    harness.get_by_label("idle: 2 pending");
    assert_eq!(harness.state().core().card_state(id), CardState::Idle);
}

/// A Claude Code session, running, with a resume handle: the shape the
/// conversation view needs. Added on top of the standard seed.
fn seed_claude(harness: &mut Harness<'static, SwitchboardApp>, ids: &Seeded) -> RecordId {
    seed_claude_at(harness, ids, None)
}

/// [`seed_claude`], working in `cwd` when one is given.
fn seed_claude_at(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
    cwd: Option<PathBuf>,
) -> RecordId {
    let mut claude = record(
        ids.beta,
        "claude-agent",
        SessionKind::Agent(AgentKind::ClaudeCode),
        1,
    );
    claude.resume = Some(ResumeHandle::ClaudeCode {
        session_id: uuid::Uuid::nil(),
        transcript: Some(PathBuf::from("/nowhere/x.jsonl")),
    });
    if let Some(cwd) = cwd {
        claude.cwd = cwd;
    }
    let id = claude.id;
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    workspaces
        .iter_mut()
        .find(|w| w.project.id == ids.beta)
        .unwrap()
        .sessions
        .push(claude);
    let host = vec![HostStatus {
        id: HostId(id.host_name()),
        liveness: Liveness::Running {
            pid: 43,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    }];
    core.seed(workspaces, host);
    id
}

/// Mark `id` as asking the owner `message`, as `switchboard-ask` would,
/// keeping every pane's status as it was.
fn seed_ask(harness: &mut Harness<'static, SwitchboardApp>, id: RecordId, message: &str) {
    seed_ask_with(harness, id, message, |_| {});
}

/// An ask that a permission prompt blocks the pane on top of.
fn seed_blocked_ask(harness: &mut Harness<'static, SwitchboardApp>, id: RecordId, message: &str) {
    seed_ask_with(harness, id, message, |s| {
        s.activity = Activity::WaitingOnYou;
        s.activity_reason = Some("permission for Bash".into());
    });
}

fn seed_ask_with(
    harness: &mut Harness<'static, SwitchboardApp>,
    id: RecordId,
    message: &str,
    edit: impl FnOnce(&mut SessionRecord),
) {
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    let host: Vec<HostStatus> = workspaces
        .iter()
        .flat_map(|w| &w.sessions)
        .filter_map(|s| core.host_status(s.id).cloned())
        .collect();
    workspaces
        .iter_mut()
        .flat_map(|w| &mut w.sessions)
        .find(|s| s.id == id)
        .map(|s| {
            s.asking = Some(Ask::note(message, SystemTime::now()));
            edit(s);
        })
        .unwrap();
    core.seed(workspaces, host);
    harness.run_steps(2);
}

/// A board card whose session asked the owner shows the question and
/// offers to dismiss it.
#[test]
fn a_board_card_shows_a_sessions_question_and_dismisses_it() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_ask(&mut harness, id, "merge now or run the checks first?");
    showing(&mut harness, View::Board(ids.beta));
    harness.get_by_label("merge now or run the checks first?");
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Dismiss question");
    assert_eq!(actions(&harness), [AppAction::DismissAsk(id)]);
    assert_eq!(harness.state().core().session(id).unwrap().asking, None);
}

/// A permission prompt on top of a question: the card names both.
#[test]
fn a_board_card_shows_a_question_beside_a_permission_prompt() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_blocked_ask(&mut harness, id, "merge now?");
    showing(&mut harness, View::Board(ids.beta));
    harness.get_by_label("permission for Bash");
    harness.get_by_label("merge now?");
}

/// The session page shows the whole question with its dismiss, which
/// the title row's state text has no room for.
#[test]
fn the_session_page_shows_a_sessions_question_and_dismisses_it() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    let message = "merge now, or run the full checks first and wait for the base pipeline?";
    seed_ask(&mut harness, id, message);
    showing(&mut harness, View::Session(id));
    harness.get_by_label(message);
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Dismiss question");
    assert!(
        actions(&harness).contains(&AppAction::DismissAsk(id)),
        "{:?}",
        actions(&harness)
    );
    assert!(harness.query_by_label(message).is_none());
}

/// A choice ask on the board card: one button per option, and a click
/// answers with that option for the ask it was drawn for.
#[test]
fn a_board_card_answers_a_choice_ask() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_ask_with(&mut harness, id, "which first?", |s| {
        s.asking.as_mut().unwrap().kind =
            AskKind::Choice(vec!["rerun lane two".into(), "merge lane one".into()]);
    });
    showing(&mut harness, View::Board(ids.beta));
    harness.get_by_label("rerun lane two");
    harness.state_mut().dispatched.clear();
    click(&mut harness, "merge lane one");
    let at = ask_at(&harness, id);
    assert_eq!(
        actions(&harness),
        [AppAction::AnswerAsk {
            id,
            at,
            answer: "merge lane one".into()
        }]
    );
}

fn ask_at(harness: &Harness<'static, SwitchboardApp>, id: RecordId) -> SystemTime {
    harness
        .state()
        .core()
        .session(id)
        .unwrap()
        .asking
        .as_ref()
        .unwrap()
        .at
}

/// A text ask on the session page: a line and "Send answer".
#[test]
fn the_session_page_answers_a_text_ask() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_ask_with(&mut harness, id, "which branch?", |s| {
        s.asking.as_mut().unwrap().kind = AskKind::Text;
    });
    showing(&mut harness, View::Session(id));
    let at = ask_at(&harness, id);
    harness.state_mut().dispatched.clear();
    let field = harness
        .query_all_by_role(Role::TextInput)
        .find(|n| n.accesskit_node().placeholder() == Some("Your answer"))
        .expect("the answer field");
    field.focus();
    field.type_text("main");
    harness.run_steps(2);
    click(&mut harness, "Send answer");
    assert_eq!(
        actions(&harness),
        [AppAction::AnswerAsk {
            id,
            at,
            answer: "main".into()
        }]
    );
    assert!(!harness.state().ui_state.ask_drafts.contains_key(&id));
}

/// Mark the core mid-restart without running the shutdown, so the
/// state holds for the frames a test needs.
fn hold_restarting(harness: &mut Harness<'static, SwitchboardApp>) {
    harness
        .state_mut()
        .core_mut_for_seeding()
        .dispatch(AppAction::RestartHost, switchboard::core::Clock::at(3));
    assert!(harness.state().core().host_restarting());
    harness.run_steps(2);
}

/// While the tmux server restarts the core refuses an answer, so Send
/// is off and what was typed stays.
#[test]
fn a_typed_answer_is_kept_while_the_tmux_server_restarts() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_ask_with(&mut harness, id, "which branch?", |s| {
        s.asking.as_mut().unwrap().kind = AskKind::Text;
    });
    showing(&mut harness, View::Session(id));
    let field = harness
        .query_all_by_role(Role::TextInput)
        .find(|n| n.accesskit_node().placeholder() == Some("Your answer"))
        .expect("the answer field");
    field.focus();
    field.type_text("main");
    harness.run_steps(2);
    hold_restarting(&mut harness);
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Send answer");
    assert!(actions(&harness).is_empty(), "{:?}", actions(&harness));
    assert_eq!(
        harness
            .state()
            .ui_state
            .ask_drafts
            .get(&id)
            .map(|(_, t)| t.as_str()),
        Some("main")
    );
}

/// Text typed for one ask never answers the next: a new ask starts
/// with an empty field.
#[test]
fn a_draft_for_an_earlier_text_ask_is_dropped() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_ask_with(&mut harness, id, "which branch?", |s| {
        s.asking.as_mut().unwrap().kind = AskKind::Text;
    });
    showing(&mut harness, View::Session(id));
    let field = harness
        .query_all_by_role(Role::TextInput)
        .find(|n| n.accesskit_node().placeholder() == Some("Your answer"))
        .expect("the answer field");
    field.focus();
    field.type_text("main");
    harness.run_steps(2);
    let draft = |h: &Harness<'static, SwitchboardApp>| {
        h.state()
            .ui_state
            .ask_drafts
            .get(&id)
            .map(|(_, t)| t.clone())
    };
    assert_eq!(draft(&harness).as_deref(), Some("main"));
    seed_ask_with(&mut harness, id, "which remote?", |s| {
        let ask = s.asking.as_mut().unwrap();
        ask.kind = AskKind::Text;
        ask.at += Duration::from_secs(1);
    });
    harness.run_steps(2);
    assert_eq!(draft(&harness).as_deref(), Some(""));
}

/// An answer sent by itself between turns leaves alone a prompt the
/// owner is composing for the same session.
#[test]
fn a_delivered_answer_keeps_the_owners_prompt_draft() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_ask_with(&mut harness, id, "merge now?", |s| {
        s.asking.as_mut().unwrap().kind = AskKind::Confirm;
        s.activity = Activity::Idle;
    });
    harness
        .state_mut()
        .ui_state
        .input_drafts
        .insert(id, "half a prompt".into());
    showing(&mut harness, View::Board(ids.beta));
    click(&mut harness, "Yes");
    assert_eq!(harness.state().core().session(id).unwrap().asking, None);
    assert_eq!(
        harness
            .state()
            .ui_state
            .input_drafts
            .get(&id)
            .map(String::as_str),
        Some("half a prompt")
    );
}

/// An answer waiting for the turn to end shows in place of the buttons.
#[test]
fn a_pending_answer_shows_instead_of_the_buttons() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_ask_with(&mut harness, id, "merge now?", |s| {
        let ask = s.asking.as_mut().unwrap();
        ask.kind = AskKind::Confirm;
        ask.answer = Some("yes".into());
    });
    showing(&mut harness, View::Board(ids.beta));
    harness.get_by_label("Answered: yes · sent when the turn ends");
    assert!(harness.query_by_label("Yes").is_none());
    assert!(harness.query_by_label("No").is_none());
}

fn two_turns() -> Conversation {
    let tool = TranscriptActivity {
        kind: ActivityKind::Tool,
        line: "Bash: Read crate name from Cargo.toml".into(),
        at: Some(at(10)),
        error: false,
        detail: Some(ToolDetail {
            name: "Bash".into(),
            input: "{\"command\": \"grep name Cargo.toml\"}".into(),
            result: "name = \"switchboard\"".into(),
            path: None,
        }),
        text: None,
    };
    Conversation {
        title: Some("explain-repo".into()),
        model: Some("claude-fable-5-1".into()),
        version: Some("2.1.263".into()),
        branch: Some("main".into()),
        start: Some(at(0)),
        end: Some(at(70)),
        turns: vec![
            Turn {
                n: 1,
                at: Some(at(0)),
                end: Some(at(2)),
                user: "reply with the single word pong".into(),
                final_text: "pong".into(),
                assistant_msgs: 1,
                ..Turn::default()
            },
            Turn {
                n: 2,
                at: Some(at(5)),
                end: Some(at(70)),
                user: "What is the crate called?".into(),
                activity: vec![tool],
                final_text: "The crate is called switchboard.".into(),
                assistant_msgs: 2,
                tools: 1,
                ..Turn::default()
            },
        ],
        usage: Usage {
            output: 18,
            ..Usage::default()
        },
        models: BTreeMap::from([(
            "claude-fable-5-1".into(),
            Usage {
                output: 18,
                ..Usage::default()
            },
        )]),
        context_limit: None,
        last_usage: Some(Usage {
            input: 4_000,
            output: 12,
            cache_read: 80_000,
            cache_create: 0,
        }),
    }
}

#[test]
fn session_meta_names_each_model_when_there_are_several() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Session(id));
    // One model: the line has no split.
    assert!(harness.query_by_label_contains(" tok (").is_none());

    let output = |n| Usage {
        output: n,
        ..Usage::default()
    };
    let mut conversation = two_turns();
    conversation.models = BTreeMap::from([
        ("claude-fable-5-1".into(), output(15_000)),
        ("claude-haiku-4-5".into(), output(3_000)),
    ]);
    conversation.usage = output(18_000);
    harness.state_mut().conversations.seed(id, conversation);
    harness.run_steps(2);
    harness.get_by_label_contains("out 18.0k tok (fable-5-1 15.0k, haiku-4-5 3.0k)");
}

#[test]
fn a_turn_shows_its_run_of_silent_replies_under_the_answer() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Session(id));
    assert!(harness.query_by_label_contains("no update").is_none());

    let last = at(600);
    let mut conversation = two_turns();
    conversation.turns[1].silent = Some(switchboard::core::SilentRun {
        count: 4,
        last: Some(last),
    });
    harness.state_mut().conversations.seed(id, conversation);
    harness.run_steps(2);
    let time = chrono::DateTime::<chrono::Local>::from(last).format("%H:%M");
    harness.get_by_label(&format!("no update ×4, last {time}"));
}

#[test]
fn claude_session_shows_the_conversation_and_message_box() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Session(id));
    // Claude's own name for the conversation is shown only while it
    // differs from the record's name.
    harness.get_by_label("Claude: explain-repo");
    harness
        .state_mut()
        .dispatch(AppAction::RenameSession(id, "explain-repo".into()));
    harness.run_steps(2);
    assert!(harness.query_by_label_contains("Claude: ").is_none());
    harness
        .state_mut()
        .dispatch(AppAction::RenameSession(id, "claude-agent".into()));
    harness.run_steps(2);
    harness.get_by_label("reply with the single word pong");
    harness.get_by_label("What is the crate called?");
    harness.get_by_label("pong");
    harness.get_by_label("The crate is called switchboard.");
    harness.get_by_label("2 msgs · 1 tools · 2m");
    harness.get_by_label_contains("ctx 84k / 1000k (8%)");
    harness.get_by_label("Message");
    harness.get_by_role_and_label(Role::Button, "Send");
    harness.get_by_role_and_label(Role::Button, "Stop");
    harness.get_by_label("Terminal");
    // Activity is folded by default; the toggle opens every turn's list.
    assert!(
        harness
            .query_by_label_contains("Bash: Read crate name")
            .is_none()
    );
    click(&mut harness, "Expand activity");
    harness.get_by_label_contains("Bash: Read crate name");
}

#[test]
fn terminal_panel_toggles_from_the_header() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    harness
        .state_mut()
        .ui_state
        .snapshots
        .insert(id, "$ raw pane text".into());
    showing(&mut harness, View::Session(id));
    assert!(
        harness
            .query_all_by_value("$ raw pane text")
            .next()
            .is_none()
    );
    click(&mut harness, "Terminal");
    assert!(
        harness
            .query_all_by_value("$ raw pane text")
            .next()
            .is_some()
    );
    click(&mut harness, "Hide");
    assert!(
        harness
            .query_all_by_value("$ raw pane text")
            .next()
            .is_none()
    );
    assert!(!harness.state().ui_state.terminal_open);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::T);
    harness.run_steps(2);
    assert!(harness.state().ui_state.terminal_open);
}

/// Seeds a Claude session with a pane snapshot, shows it and opens the
/// terminal panel from the header.
fn open_terminal_panel(harness: &mut Harness<'static, SwitchboardApp>, ids: &Seeded) {
    let id = seed_claude(harness, ids);
    harness.state_mut().conversations.seed(id, two_turns());
    harness
        .state_mut()
        .ui_state
        .snapshots
        .insert(id, "$ raw pane text".into());
    showing(harness, View::Session(id));
    click(harness, "Terminal");
}

fn snapshot_rect(harness: &Harness<'static, SwitchboardApp>) -> egui::Rect {
    harness
        .query_all_by_value("$ raw pane text")
        .next()
        .expect("the snapshot is shown")
        .rect()
}

#[test]
fn terminal_panel_sits_under_the_message_box() {
    let (mut harness, ids) = harness();
    open_terminal_panel(&mut harness, &ids);
    let snapshot = snapshot_rect(&harness);
    assert!(snapshot.top() >= prompt_field(&mut harness).rect().bottom());
    assert!(snapshot.top() >= harness.get_by_label("Send →").rect().bottom());
    // Hide floats over the text rather than taking a row of its own.
    let hide = harness.get_by_label("Hide").rect();
    assert!(
        (hide.top() - snapshot.top()).abs() <= 6.0,
        "Hide at {hide:?}, snapshot at {snapshot:?}"
    );

    plain_message_box(&mut harness);
    harness.run_steps(2);
    let snapshot = snapshot_rect(&harness);
    assert!(snapshot.top() >= harness.get_by_label("Message").rect().bottom());
}

#[test]
fn open_terminal_panel_has_no_kicker() {
    let (mut harness, ids) = harness();
    open_terminal_panel(&mut harness, &ids);
    assert!(harness.query_by_label("TERMINAL").is_none());
    assert_eq!(harness.query_all_by_label("Terminal").count(), 1);
}

#[test]
fn messages_before_the_answer_are_their_own_blocks_with_the_tools_between() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    let mut conversation = two_turns();
    let tool = conversation.turns[1].activity[0].clone();
    let mut later = tool.clone();
    later.line = "Edit: src/lib.rs".into();
    let message = "Findings so far: the crate is named switchboard.".to_owned();
    conversation.turns[1].activity = vec![
        tool,
        TranscriptActivity {
            kind: ActivityKind::Text,
            line: "Findings so far: …".into(),
            at: Some(at(11)),
            error: false,
            detail: None,
            text: Some(message.clone()),
        },
        later,
    ];
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    // The message reads in full without expanding anything; the tools
    // around it stay folded in two groups.
    harness.get_by_label(message.as_str());
    assert!(harness.query_by_label("Findings so far: …").is_none());
    assert!(
        harness
            .query_by_label_contains("Bash: Read crate name")
            .is_none()
    );
    assert!(
        harness
            .query_by_label_contains("Edit: src/lib.rs")
            .is_none()
    );
    assert_eq!(harness.query_all_by_label_contains("1 tools").count(), 2);
    click(&mut harness, "Expand activity");
    harness.get_by_label_contains("Bash: Read crate name");
    harness.get_by_label_contains("Edit: src/lib.rs");
}

#[test]
fn a_file_an_agent_names_is_a_link_that_opens_it_at_the_line() {
    let (mut harness, ids) = harness();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src/core")).unwrap();
    std::fs::write(dir.path().join("src/core/action.rs"), "fn main() {}\n").unwrap();
    // The beta project's root does not hold the file: only the cwd does.
    let id = seed_claude_at(&mut harness, &ids, Some(dir.path().to_path_buf()));
    let mut conversation = two_turns();
    let mut tool = conversation.turns[1].activity[0].clone();
    tool.line = "Read: src/core/action.rs:1629".into();
    conversation.turns[1].activity = vec![
        TranscriptActivity {
            kind: ActivityKind::Text,
            line: "See …".into(),
            at: None,
            error: false,
            detail: None,
            text: Some("See `src/core/action.rs:1629` and /nonexistent/x.rs.".into()),
        },
        tool,
    ];
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Expand activity");
    // Only the message's path links: not the missing one, not the tool row.
    let links = || {
        harness
            .query_all_by_role(Role::Link)
            .filter_map(|n| n.accesskit_node().label())
            .collect::<Vec<_>>()
    };
    assert_eq!(links(), vec!["src/core/action.rs:1629".to_owned()]);
    harness.state_mut().dispatched.clear();
    harness
        .query_all_by_role(Role::Link)
        .find(|n| n.accesskit_node().label().as_deref() == Some("src/core/action.rs:1629"))
        .unwrap()
        .click();
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::OpenSessionFileLink {
        holder: id,
        from: id,
        path: dir.path().join("src/core/action.rs"),
        line: Some(1629),
    }));
    // The session view's right pane opens with it at the line.
    let right = harness
        .state()
        .core()
        .views()
        .session_panes_of(id)
        .unwrap()
        .right
        .clone();
    assert!(right.open);
    assert_eq!(right.line, Some(1629));
    // With both panes taken, the document view opens it and names the
    // line under the title.
    for (slot, content) in [
        (
            switchboard::core::PaneSlot::Left,
            switchboard::core::PaneContent::Session(ids.agent),
        ),
        (
            switchboard::core::PaneSlot::Right,
            switchboard::core::PaneContent::Edited,
        ),
    ] {
        harness
            .state_mut()
            .dispatch(AppAction::SetSessionPaneContent {
                record: id,
                slot,
                content: Some(content),
            });
    }
    harness.run_steps(2);
    harness
        .query_all_by_role(Role::Link)
        .find(|n| n.accesskit_node().label().as_deref() == Some("src/core/action.rs:1629"))
        .unwrap()
        .click();
    harness.run_steps(2);
    harness.get_by_label(&format!(
        "{}:1629",
        dir.path().join("src/core/action.rs").display()
    ));
}

#[test]
fn a_file_shown_again_after_a_link_comes_up_at_the_top() {
    let (mut harness, _) = harness();
    let (dir, pid, sid) = file_project(&mut harness);
    let path = dir.path().join("a.rs");
    std::fs::write(&path, format!("// first line\n{}", "// row\n".repeat(600))).unwrap();
    showing(&mut harness, View::Document(pid, path.clone()));
    let top =
        |h: &Harness<'static, SwitchboardApp>| h.get_by_label_contains("first line").rect().top();
    let at_top = top(&harness);
    harness.state_mut().dispatch(AppAction::ShowFileRef {
        record: sid,
        path: path.clone(),
        line: Some(400),
    });
    harness.run_steps(SCROLLED);
    let scrolled = top(&harness);
    assert!(scrolled < at_top - 1000.0, "{at_top} -> {scrolled}");
    // The same file from the tree drops the line, and its scroll.
    harness
        .state_mut()
        .dispatch(AppAction::ShowDocument(pid, path.clone()));
    harness.run_steps(SCROLLED);
    let back = top(&harness);
    assert!((back - at_top).abs() < 1.0, "{at_top} -> {back}");
}

#[test]
fn long_activity_lines_wrap_instead_of_being_cut() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    let long = "word ".repeat(80).trim_end().to_owned();
    let mut conversation = two_turns();
    conversation.turns[1].activity.push(TranscriptActivity {
        kind: ActivityKind::Text,
        line: long.clone(),
        at: None,
        error: false,
        detail: None,
        text: Some(long.clone()),
    });
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Expand activity");
    let row = harness.get_by_label(long.as_str());
    let one_line = 14.0 * 2.0;
    assert!(
        row.rect().height() > one_line,
        "a 400-character line should take several rows, got {}",
        row.rect().height()
    );
}

#[test]
fn stop_button_and_cmd_period_interrupt() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Stop");
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Period);
    harness.run_steps(2);
    let interrupts = actions(&harness)
        .iter()
        .filter(|a| **a == AppAction::Interrupt(id))
        .count();
    assert_eq!(interrupts, 2);
}

#[test]
fn message_box_is_multiline_and_enter_sends() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    type_into(&mut harness, "Message", "first line");
    harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Enter);
    harness.run_steps(2);
    harness.get_by_label("Message").type_text("second line");
    harness.run_steps(2);
    // Nothing has been sent yet; the draft survives a trip to the board.
    assert!(actions(&harness).is_empty());
    showing(&mut harness, View::Board(ids.beta));
    showing(&mut harness, View::Session(id));
    assert_eq!(
        harness
            .state()
            .ui_state
            .input_drafts
            .get(&id)
            .map(String::as_str),
        Some("first line\nsecond line")
    );
    harness.get_by_label("Message").focus();
    harness.run_steps(2);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::SendMessage {
        id,
        text: "first line\nsecond line".into(),
        from: Composer::Line,
    }));
    harness.state_mut().settle_host();
    // The fake pane took it, so the draft is gone (the box re-creates an
    // empty one on the next frame).
    assert_eq!(
        harness
            .state()
            .ui_state
            .input_drafts
            .get(&id)
            .map_or("", String::as_str),
        ""
    );
}

#[test]
fn a_failed_send_keeps_the_draft() {
    let host = FakeHost::default();
    host.state().fail_write = Some("pane is dead".into());
    let (mut harness, ids) = harness_build(FakeOpener::default(), FakeSecrets::default(), host);
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    type_into(&mut harness, "Message", "do not lose me");
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::SendMessage {
        id,
        text: "do not lose me".into(),
        from: Composer::Line,
    }));
    harness.state_mut().settle_host();
    harness.run_steps(2);
    assert_eq!(
        harness
            .state()
            .ui_state
            .input_drafts
            .get(&id)
            .map(String::as_str),
        Some("do not lose me")
    );
    harness.get_by_label_contains("send a message to");
    assert_eq!(
        harness.get_by_label("Message").value().as_deref(),
        Some("do not lose me")
    );
}

/// The issue's acceptance: tmux taking its time costs the frame nothing.
/// A line is two writes, so a frame that waited on it would take at least
/// twice the delay; the bound is one delay, which is generous for a frame.
#[test]
fn a_send_on_a_slow_host_does_not_stall_the_frame() {
    let host = FakeHost::default();
    let (mut harness, ids) =
        harness_build(FakeOpener::default(), FakeSecrets::default(), host.clone());
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    type_into(&mut harness, "Message", "while tmux thinks");
    let delay = Duration::from_millis(300);
    host.state().delay = delay;
    let started = std::time::Instant::now();
    harness.get_by_label("Send").click();
    harness.run_steps(2);
    assert!(started.elapsed() < delay, "{:?}", started.elapsed());
    // On its way: the draft stays until the pane has it.
    assert!(harness.state().ui_state.sending.contains(&id));
    assert_eq!(draft(&harness, id).as_deref(), Some("while tmux thinks"));
    harness.state_mut().settle_host();
    assert_eq!(written(&host), vec!["while tmux thinks"]);
    assert_eq!(draft(&harness, id), None);
    assert!(harness.state().ui_state.sending.is_empty());
}

#[test]
fn a_failed_send_on_a_slow_host_keeps_the_draft_and_says_so() {
    let host = FakeHost::default();
    let (mut harness, ids) =
        harness_build(FakeOpener::default(), FakeSecrets::default(), host.clone());
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    type_into(&mut harness, "Message", "do not lose me");
    let delay = Duration::from_millis(300);
    {
        let mut state = host.state();
        state.delay = delay;
        state.fail_write = Some("pane is dead".into());
    }
    let started = std::time::Instant::now();
    harness.get_by_label("Send").click();
    harness.run_steps(2);
    assert!(started.elapsed() < delay, "{:?}", started.elapsed());
    harness.state_mut().settle_host();
    harness.run_steps(2);
    assert_eq!(draft(&harness, id).as_deref(), Some("do not lose me"));
    assert!(harness.state().ui_state.sending.is_empty());
    harness.get_by_label_contains("send a message to");
}

/// The draft stays in the box while the write is out, so a second press
/// would send it twice.
#[test]
fn send_is_inert_while_the_last_message_is_on_its_way() {
    let host = FakeHost::default();
    let (mut harness, ids) =
        harness_build(FakeOpener::default(), FakeSecrets::default(), host.clone());
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    type_into(&mut harness, "Message", "only once");
    host.state().delay = Duration::from_millis(200);
    harness.get_by_label("Send").click();
    harness.run_steps(2);
    harness.get_by_label("Send").click();
    harness.run_steps(2);
    harness.get_by_label("Message").focus();
    harness.run_steps(2);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    let sends = actions(&harness)
        .iter()
        .filter(|a| matches!(a, AppAction::SendMessage { .. }))
        .count();
    assert_eq!(sends, 1);
    harness.state_mut().settle_host();
    assert_eq!(written(&host), vec!["only once"]);
}

/// The card's line box holds its draft the same way.
#[test]
fn the_card_line_is_inert_while_its_message_is_on_its_way() {
    let host = FakeHost::default();
    let (mut harness, ids) =
        harness_build(FakeOpener::default(), FakeSecrets::default(), host.clone());
    let (id, _) = working_set_of_two(&mut harness, &ids);
    harness.get_by_label("Line to send").focus();
    harness.run_steps(2);
    harness.get_by_label("Line to send").type_text("ls -la");
    harness.step();
    harness.state_mut().ui_state.sending.insert(id);
    harness.state_mut().dispatched.clear();
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::SendMessage { .. })),
        "{:?}",
        actions(&harness)
    );
}

/// What the fake pane was typed, oldest first.
fn written(host: &FakeHost) -> Vec<String> {
    host.state()
        .written
        .iter()
        .map(|(_, text)| text.clone())
        .collect()
}

/// Delivers a `session.prompt` to `id` as Dispatch's runner would.
fn deliver(harness: &mut Harness<'static, SwitchboardApp>, id: RecordId) {
    harness.state_mut().dispatch(AppAction::Control {
        op: "deliver".into(),
        action: ControlAction::Prompt {
            id,
            text: "Dispatch subscription: events".into(),
        },
    });
    harness.run_steps(2);
}

fn draft(harness: &Harness<'static, SwitchboardApp>, id: RecordId) -> Option<String> {
    harness.state().ui_state.input_drafts.get(&id).cloned()
}

#[test]
fn a_delivery_leaves_the_message_box_draft() {
    let host = FakeHost::default();
    let (mut harness, ids) =
        harness_build(FakeOpener::default(), FakeSecrets::default(), host.clone());
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    type_into(&mut harness, "Message", "half typed");
    // Between turns, so the delivery is accepted.
    harness
        .state_mut()
        .dispatch(AppAction::Events(vec![SessionEvent {
            source: None,
            at: SystemTime::now(),
            seq: 0,
            record_id: Some(id),
            provider_session_id: None,
            cwd: None,
            transcript_path: None,
            kind: EventKind::Stopped {
                last_message: None,
                pending: None,
            },
        }]));
    let view = harness
        .state()
        .core()
        .session_view(id, SystemTime::now())
        .unwrap();
    assert_eq!(view.prompt_refusal, None);
    deliver(&mut harness, id);
    harness.state_mut().settle_host();
    assert_eq!(written(&host), vec!["Dispatch subscription: events"]);
    assert_eq!(draft(&harness, id).as_deref(), Some("half typed"));
    assert_eq!(
        harness.get_by_label("Message").value().as_deref(),
        Some("half typed")
    );
    // The box's own Send still clears it.
    harness.get_by_label("Message").focus();
    harness.run_steps(2);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    harness.state_mut().settle_host();
    assert_eq!(
        written(&host).last().map(String::as_str),
        Some("half typed")
    );
    assert_eq!(draft(&harness, id).as_deref().unwrap_or(""), "");
}

#[test]
fn a_session_send_leaves_the_card_line_draft() {
    let host = FakeHost::default();
    let (mut harness, ids) =
        harness_build(FakeOpener::default(), FakeSecrets::default(), host.clone());
    let (id, _) = working_set_of_two(&mut harness, &ids);
    type_into(&mut harness, "Line to send", "not yet");
    harness.state_mut().dispatch(AppAction::Control {
        op: "send".into(),
        action: ControlAction::SendInput {
            id,
            text: "from the port".into(),
        },
    });
    harness.run_steps(2);
    harness.state_mut().settle_host();
    assert_eq!(written(&host), vec!["from the port"]);
    assert_eq!(draft(&harness, id).as_deref(), Some("not yet"));
}

#[test]
fn a_file_row_dragged_onto_the_message_box_adds_its_path() {
    let (mut harness, _) = harness();
    plain_message_box(&mut harness);
    let (dir, _pid, sid) = file_project(&mut harness);
    showing(&mut harness, View::Session(sid));
    harness.get_by_role_and_label(Role::Button, "Side").click();
    harness.run_steps(2);
    let from = harness.get_by_label("  README.md").rect().center();
    let to = harness.get_by_label("Message").rect().center();
    // Press on the row, move well past the drag threshold, release over
    // the message panel.
    harness.event(egui::Event::PointerMoved(from));
    harness.event(egui::Event::PointerButton {
        pos: from,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run_steps(2);
    for k in 1..=4u8 {
        harness.event(egui::Event::PointerMoved(from.lerp(to, f32::from(k) / 4.0)));
        harness.run_steps(2);
    }
    harness.event(egui::Event::PointerButton {
        pos: to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run_steps(2);
    assert_eq!(
        harness
            .state()
            .ui_state
            .input_drafts
            .get(&sid)
            .map(String::as_str),
        Some(dir.path().join("README.md").display().to_string().as_str())
    );
}

#[test]
fn a_directory_can_become_the_file_sides_top_and_the_project_root_comes_back() {
    let (mut harness, _) = harness();
    let (dir, pid, _) = file_project(&mut harness);
    harness.get_by_label("⏵ docs").click_secondary();
    harness.run_steps(2);
    click(&mut harness, "Show as top level");
    assert!(actions(&harness).contains(&AppAction::SetFileRoot(pid, Some(PathBuf::from("docs")))));
    assert_eq!(
        harness.state().core().file_root(pid),
        Some(&PathBuf::from("docs"))
    );
    harness.run_steps(2);
    // The tell names the directory, the tree starts inside it, and the
    // finder searches only there.
    harness.get_by_label("⏵ docs");
    harness.get_by_label("  design.md");
    assert!(harness.query_by_label("  README.md").is_none());
    let find = harness.get_by_label("Find");
    find.focus();
    find.type_text("md");
    // The index is built on a thread.
    frames_until(&mut harness, "the finder's match", |h| {
        h.query_by_label("docs/design.md").is_some()
    });
    harness.get_by_label("docs/design.md");
    // The board's pinned README card is the one "README.md" on screen;
    // the finder adds none while narrowed, one once the root is back.
    assert_eq!(harness.query_all_by_label("README.md").count(), 1);
    click(&mut harness, "Project root");
    assert!(actions(&harness).contains(&AppAction::SetFileRoot(pid, None)));
    assert!(harness.state().core().file_root(pid).is_none());
    harness.run_steps(2);
    assert_eq!(harness.query_all_by_label("README.md").count(), 2);
    assert!(harness.query_by_label("Project root").is_none());
    drop(dir);
}

#[test]
fn shift_click_the_menu_and_the_pane_put_a_path_in_the_message() {
    let (mut harness, _) = harness();
    plain_message_box(&mut harness);
    let (dir, pid, sid) = file_project(&mut harness);
    let readme = dir.path().join("README.md").display().to_string();
    // On a board there is no message box, so none of the ways show up.
    click(&mut harness, "  README.md");
    assert!(harness.query_by_label("To message").is_none());
    harness.get_by_label("  README.md").click_secondary();
    harness.run_steps(2);
    assert!(harness.query_by_label("Add path to message").is_none());
    harness.get_by_label("Preview").click();
    harness.run_steps(2);
    assert_eq!(
        harness.state().core().view(),
        View::Document(pid, dir.path().join("README.md"))
    );

    showing(&mut harness, View::Session(sid));
    harness.get_by_role_and_label(Role::Button, "Side").click();
    harness.run_steps(2);
    harness
        .get_by_label("  README.md")
        .click_modifiers(egui::Modifiers::SHIFT);
    harness.run_steps(2);
    harness.get_by_label("  README.md").click_secondary();
    harness.run_steps(2);
    click(&mut harness, "Add path to message");
    click(&mut harness, "  README.md");
    click(&mut harness, "To message");
    assert_eq!(
        harness
            .state()
            .ui_state
            .input_drafts
            .get(&sid)
            .map(String::as_str),
        Some(format!("{readme} {readme} {readme}").as_str())
    );
}

#[test]
fn saving_from_the_prompt_box_refreshes_the_projects_file_tree() {
    let (mut harness, _) = harness();
    let (dir, pid, sid) = file_project(&mut harness);
    let target = dir.path().join("notes.md");
    harness.state_mut().ui_state.prompt_boxes.test_save_path = Some(target);
    showing(&mut harness, View::Session(sid));
    harness.get_by_role_and_label(Role::Button, "Side").click();
    harness.run_steps(2);
    harness.get_by_label("  README.md");
    let field = prompt_field(&mut harness);
    field.focus();
    field.type_text("a note");
    harness.run_steps(2);
    assert!(
        !harness.state().ui_state.files[&pid].children.is_empty(),
        "the tree was read"
    );
    // The fake saver does not write; the file appears as a real save
    // would leave it, and the cached tree does not know it yet.
    std::fs::write(dir.path().join("notes.md"), "a note").unwrap();
    harness.run_steps(2);
    assert!(harness.query_by_label("  notes.md").is_none());
    // Save… is under the compact row's More.
    prompt_more(&mut harness);
    click(&mut harness, "Save…");
    harness.get_by_label("  notes.md");
    harness.get_by_label("  README.md");
}

#[test]
fn the_file_side_hands_a_path_to_the_prompt_box_editor() {
    let (mut harness, _) = harness();
    let (dir, _, sid) = file_project(&mut harness);
    let readme = dir.path().join("README.md").display().to_string();
    showing(&mut harness, View::Session(sid));
    harness.get_by_role_and_label(Role::Button, "Side").click();
    harness.run_steps(2);
    click(&mut harness, "  README.md");
    click(&mut harness, "To message");
    assert_eq!(
        prompt_field(&mut harness).value().as_deref(),
        Some(readme.as_str())
    );
    assert!(
        !harness.state().ui_state.input_drafts.contains_key(&sid),
        "nothing left in the plain draft"
    );
}

#[test]
fn messages_have_a_context_menu_with_copy() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Session(id));
    assert!(harness.query_by_label("Copy").is_none());
    // The prompt and the answer each get the menu.
    harness
        .get_by_label("What is the crate called?")
        .click_secondary();
    harness.run_steps(2);
    harness.get_by_label("Copy").click();
    harness.step();
    let copied = harness
        .output()
        .platform_output
        .commands
        .iter()
        .any(|c| *c == egui::OutputCommand::CopyText("What is the crate called?".into()));
    assert!(copied, "{:?}", harness.output().platform_output.commands);
    harness.run_steps(2);
    assert!(harness.query_by_label("Copy").is_none());
    harness.get_by_label("pong").click_secondary();
    harness.run_steps(2);
    harness.get_by_role_and_label(Role::Button, "Copy");
}

#[test]
fn discard_to_a_prompt_cuts_in_place_and_the_header_offers_undo() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Session(id));
    assert!(harness.query_by_label("Undo discard").is_none());
    let original = harness.state().core().session(id).unwrap().resume.clone();
    harness
        .get_by_label("What is the crate called?")
        .click_secondary();
    harness.run_steps(2);
    click(&mut harness, "Discard to here");
    assert_eq!(
        actions(&harness),
        vec![AppAction::DiscardTo {
            id,
            before: 2,
            prompt: "What is the crate called?".into(),
        }]
    );
    {
        let app = harness.state();
        let record = app.core().session(id).unwrap();
        assert_ne!(record.resume, original, "resumes through the cut copy");
        assert_eq!(record.discard.as_ref().map(|d| d.before), Some(2));
        assert_eq!(app.core().view(), View::Session(id), "same session");
        assert!(!app.conversations.contains(id), "cache dropped");
    }
    // The cut conversation, as the next read would load it.
    let mut cut = two_turns();
    cut.turns.truncate(1);
    harness.state_mut().conversations.seed(id, cut);
    harness.run_steps(2);
    assert_eq!(
        prompt_field(&mut harness).value().as_deref(),
        Some("What is the crate called?"),
        "the prompt is ready to send again"
    );
    // The discard's toast sits over the header's right end, where the
    // button now is; a real user waits it out or dismisses it.
    harness.state_mut().dispatch(AppAction::DismissNotice);
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Undo discard");
    assert_eq!(actions(&harness), vec![AppAction::UndoDiscard(id)]);
    let app = harness.state();
    let record = app.core().session(id).unwrap();
    assert_eq!(record.resume, original);
    assert!(record.discard.is_none());
    harness.run_steps(2);
    assert!(harness.query_by_label("Undo discard").is_none());
}

#[test]
fn clone_session_on_a_prompt_makes_a_new_session_with_that_prompt_primed() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Session(id));
    // The agent's answers only copy or show raw; the user's prompts fork.
    harness.get_by_label("pong").click_secondary();
    harness.run_steps(2);
    assert!(harness.query_by_label("Clone session").is_none());
    harness.get_by_label("View raw").click();
    harness.run_steps(2);
    harness.state_mut().ui_state.raw_message = None;
    harness.run_steps(2);
    harness
        .get_by_label("What is the crate called?")
        .click_secondary();
    harness.run_steps(2);
    click(&mut harness, "Clone session");
    let prompt = "What is the crate called?".to_owned();
    assert_eq!(
        actions(&harness),
        vec![AppAction::CloneSession {
            id,
            before: 2,
            prompt: prompt.clone(),
        }]
    );
    let app = harness.state();
    let clone = app
        .core()
        .workspaces()
        .iter()
        .flat_map(|w| &w.sessions)
        .find(|s| s.name == "claude-agent clone")
        .expect("the clone record");
    assert_eq!(app.core().view(), View::Session(clone.id));
    assert_ne!(clone.resume, app.core().session(id).unwrap().resume);
    let clone_id = clone.id;
    harness.run_steps(2);
    assert!(
        harness.query_all_by_value(prompt.as_str()).next().is_some(),
        "the message box shows the primed prompt"
    );
    // The Prompt Box editor took the primed draft as its text.
    let boxes = &harness.state().ui_state.prompt_boxes;
    assert_eq!(boxes.editors[&clone_id].core().doc().committed(), prompt);
}

#[test]
fn view_links_lists_a_messages_urls_in_a_dialog() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[0].final_text =
        "Read https://docs.rs/egui and [the repo](https://github.com/emilk/egui).".into();
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    // A message without a link does not offer the item.
    harness
        .get_by_label("The crate is called switchboard.")
        .click_secondary();
    harness.run_steps(2);
    assert!(harness.query_by_label("View links").is_none());
    harness.get_by_label("Copy").click();
    harness.run_steps(2);
    harness
        .query_all_by_label_contains("docs.rs/egui")
        .next()
        .expect("the answer")
        .click_secondary();
    harness.run_steps(2);
    harness.get_by_label("View links").click();
    harness.run_steps(2);
    harness.get_by_label("Links in message");
    assert_eq!(
        harness.state().ui_state.message_links.as_deref(),
        Some(
            &[
                "https://docs.rs/egui".to_owned(),
                "https://github.com/emilk/egui".to_owned()
            ][..]
        )
    );
    harness.get_by_role_and_label(Role::Link, "https://docs.rs/egui");
    harness.get_by_label("Copy all").click();
    harness.step();
    let copied = harness.output().platform_output.commands.iter().any(|c| {
        *c == egui::OutputCommand::CopyText(
            "https://docs.rs/egui\nhttps://github.com/emilk/egui".into(),
        )
    });
    assert!(copied);
    harness.run_steps(2);
    harness.get_by_label("Close").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("Links in message").is_none());
    assert!(harness.state().ui_state.message_links.is_none());
}

#[test]
fn view_raw_shows_the_message_unformatted_in_a_dialog() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Session(id));
    assert!(harness.query_by_label("Full message").is_none());
    harness.get_by_label("pong").click_secondary();
    harness.run_steps(2);
    harness.get_by_label("View raw").click();
    harness.run_steps(2);
    harness.get_by_label("Full message");
    assert_eq!(
        harness.state().ui_state.raw_message.as_deref(),
        Some("pong")
    );
    // Rendered shows the Markdown drawn; Raw the text as it is. The
    // choice is kept for the next message.
    assert_eq!(
        harness.state().ui_state.message_view,
        switchboard::ui::dialogs::MessageView::Rendered,
        "rendered by default"
    );
    click(&mut harness, "Raw");
    assert_eq!(
        harness.state().ui_state.message_view,
        switchboard::ui::dialogs::MessageView::Raw
    );
    click(&mut harness, "Rendered");
    assert_eq!(
        harness.state().ui_state.message_view,
        switchboard::ui::dialogs::MessageView::Rendered
    );
    // The dialog's Copy puts the same text on the clipboard.
    harness.get_by_role_and_label(Role::Button, "Copy").click();
    harness.step();
    let copied = harness
        .output()
        .platform_output
        .commands
        .iter()
        .any(|c| *c == egui::OutputCommand::CopyText("pong".into()));
    assert!(copied);
    harness.run_steps(2);
    harness.get_by_label("Close").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("Full message").is_none());
    assert!(harness.state().ui_state.raw_message.is_none());
}

#[test]
fn claude_session_without_a_conversation_falls_back_to_the_snapshot() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    harness
        .state_mut()
        .conversations
        .fail(id, "no transcript".into());
    harness
        .state_mut()
        .ui_state
        .snapshots
        .insert(id, "⏺ working".into());
    showing(&mut harness, View::Session(id));
    harness.get_by_label_contains("runs in Ghostty");
    harness.get_by_label_contains("no transcript");
    assert!(harness.query_all_by_value("⏺ working").next().is_some());
    harness.get_by_label("Message");
}

#[test]
fn polling_reads_the_transcript_into_the_ui_state() {
    let services = Services {
        transcripts: Arc::new(FakeTranscripts::with(two_turns())),
        ..fakes::services()
    };
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1200.0, 900.0))
        .build_eframe(move |cc| {
            switchboard::ui::theme::install(&cc.egui_ctx);
            test_app(services)
        });
    let ids = seed(harness.state_mut());
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    harness.state_mut().poll_now();
    let app = harness.state();
    assert_eq!(app.conversations.get(id).expect("read").turns.len(), 2);
    assert!(app.conversations.error(id).is_none());
    // A board reads the transcripts of its agent cards too: the card
    // excerpts the last answer, never the pane's own chrome.
    harness.state_mut().conversations.clear();
    harness
        .state_mut()
        .ui_state
        .captions
        .insert(id, "new task? /clear to save 465.5k tokens".into());
    showing(&mut harness, View::Board(ids.beta));
    harness.state_mut().poll_now();
    harness.run_steps(2);
    harness.get_by_label("The crate is called switchboard.");
    assert!(harness.query_by_label_contains("/clear to save").is_none());
}

/// `count` turns, `prompt n` and `answer n`, far taller than the harness
/// of [`long_session`].
fn long_conversation(count: usize) -> Conversation {
    Conversation {
        turns: (1..=count)
            .map(|n| Turn {
                n,
                user: format!("prompt {n}"),
                final_text: format!("answer {n}"),
                ..Turn::default()
            })
            .collect(),
        ..Conversation::default()
    }
}

/// A running agent session reading `transcripts`, not yet shown, with the
/// plain message box, in a window short enough that the turns scroll.
fn long_session(
    transcripts: &FakeTranscripts,
) -> (Harness<'static, SwitchboardApp>, Seeded, RecordId) {
    let services = Services {
        transcripts: Arc::new(transcripts.clone()),
        ..fakes::services()
    };
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1200.0, 900.0))
        .build_eframe(move |cc| {
            switchboard::ui::theme::install(&cc.egui_ctx);
            test_app(services)
        });
    let ids = seed(harness.state_mut());
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    (harness, ids, id)
}

/// Whether the answer of turn `n` is on screen in the conversation: a
/// label scrolled away keeps its node, at a rect outside the area, which
/// runs from the meta line down to the message box.
fn answer_in_view(harness: &Harness<'static, SwitchboardApp>, n: usize) -> bool {
    let top = harness.get_by_label_contains(" turns").rect().bottom();
    let bottom = harness.get_by_label("Message").rect().top();
    harness
        .query_by_label(&format!("answer {n}"))
        .is_some_and(|node| node.rect().bottom() > top && node.rect().top() < bottom)
}

/// The session's pane as running again, after a poll of the fake host,
/// which lists none, marked it gone: the message box takes input only
/// while it runs.
fn mark_running(harness: &mut Harness<'static, SwitchboardApp>, id: RecordId) {
    let core = harness.state_mut().core_mut_for_seeding();
    let workspaces = core.workspaces().to_vec();
    core.seed(
        workspaces,
        vec![HostStatus {
            id: HostId(id.host_name()),
            liveness: Liveness::Running {
                pid: 43,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }],
    );
    harness.run_steps(2);
}

/// Whether the answer of turn `n` is on screen in the `nth` conversation
/// from the left: [`answer_in_view`] for a window that shows several,
/// where every label repeats. Each has one meta line and one message box,
/// so the two lists, sorted by x, pair up. An answer is the
/// conversation's own when it starts at the meta line's left edge, give
/// or take the turn's frame: a board behind a session's window repeats
/// the last one on its cards.
fn answer_in_view_of(harness: &Harness<'static, SwitchboardApp>, nth: usize, n: usize) -> bool {
    let mut metas: Vec<egui::Rect> = harness
        .query_all_by_label_contains(" turns")
        .map(|node| node.rect())
        .collect();
    metas.sort_by(|a, b| a.left().total_cmp(&b.left()));
    let boxes = message_fields_by_x(harness);
    assert_eq!(metas.len(), boxes.len(), "a meta line for each box");
    let (top, bottom) = (metas[nth].bottom(), boxes[nth].top());
    harness
        .query_all_by_label(&format!("answer {n}"))
        .map(|node| node.rect())
        .any(|r| {
            (r.left() - metas[nth].left()).abs() < 30.0 && r.bottom() > top && r.top() < bottom
        })
}

/// The answers of `1..=40` on screen in the `nth` conversation from the
/// left: where it is scrolled, as a value to compare.
fn answers_in_view_of(harness: &Harness<'static, SwitchboardApp>, nth: usize) -> Vec<usize> {
    (1..=40)
        .filter(|n| answer_in_view_of(harness, nth, *n))
        .collect()
}

fn message_fields_by_x(harness: &Harness<'static, SwitchboardApp>) -> Vec<egui::Rect> {
    let mut boxes = message_fields(harness);
    boxes.sort_by(|a, b| a.left().total_cmp(&b.left()));
    boxes
}

/// Roll the wheel up over the `nth` conversation from the left.
fn scroll_up_over(harness: &mut Harness<'static, SwitchboardApp>, nth: usize) {
    let over = message_fields_by_x(harness)[nth].center_top();
    wheel_up_at(harness, over - egui::vec2(0.0, 100.0));
}

/// Roll the wheel up over the conversation, by more than a screen.
fn scroll_up(harness: &mut Harness<'static, SwitchboardApp>) {
    let over = harness.get_by_label("Message").rect().center_top();
    wheel_up_at(harness, over - egui::vec2(0.0, 100.0));
}

fn wheel_up_at(harness: &mut Harness<'static, SwitchboardApp>, at: egui::Pos2) {
    harness.event(egui::Event::PointerMoved(at));
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, 1000.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
        source: egui::MouseWheelSource::Wheel,
    });
    harness.run_steps(SCROLLED);
}

/// Open the session and wait for its transcript.
fn open_at_end(harness: &mut Harness<'static, SwitchboardApp>, id: RecordId, last: usize) {
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    harness.state_mut().poll_now();
    harness.run_steps(2);
    assert!(answer_in_view(harness, last), "opens at the end");
    assert!(!answer_in_view(harness, 1), "not at the start");
}

/// Steps after which a read held since before the first says "Updating…":
/// a step is 0.25 s of input time and the word waits for one second.
const READ_LONG: usize = 6;

#[test]
fn returning_to_a_session_whose_transcript_changed_while_away_shows_the_new_end() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    let (mut harness, ids, id) = long_session(&transcripts);
    open_at_end(&mut harness, id, 30);
    harness.state_mut().dispatch(AppAction::ShowBoard(ids.beta));
    harness.run_steps(2);
    transcripts.hold();
    transcripts.set(Some(long_conversation(31)));
    // Only a return, no poll: coming back is what starts the read.
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    harness.run_steps(READ_LONG);
    harness.get_by_label("Updating…");
    assert!(answer_in_view(&harness, 30), "the old copy stays up");
    assert!(harness.query_by_label("answer 31").is_none());
    transcripts.release();
    harness.state_mut().poll_now();
    harness.run_steps(2);
    assert!(answer_in_view(&harness, 31), "the new end");
    assert!(!answer_in_view(&harness, 1));
    assert!(harness.query_by_label("Updating…").is_none());
}

#[test]
fn the_first_frame_after_a_return_is_already_at_the_end() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    let (mut harness, ids, id) = long_session(&transcripts);
    open_at_end(&mut harness, id, 30);
    harness.state_mut().dispatch(AppAction::ShowBoard(ids.beta));
    harness.run_steps(2);
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    // One frame only: a jump measured far from the origin would leave
    // this one with every turn below the view and the area blank.
    harness.run_steps(1);
    assert!(answer_in_view(&harness, 30), "not blank, and at the end");
    assert!(!answer_in_view(&harness, 1));
    // And it stays stuck, so a wheel now is a scroll from the end.
    transcripts.set(Some(long_conversation(31)));
    harness.state_mut().poll_now();
    harness.run_steps(2);
    assert!(answer_in_view(&harness, 31), "follows what arrives");
}

#[test]
fn an_unchanged_transcript_is_not_read_again_on_return() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    let (mut harness, ids, id) = long_session(&transcripts);
    open_at_end(&mut harness, id, 30);
    harness.state_mut().dispatch(AppAction::ShowBoard(ids.beta));
    harness.run_steps(2);
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    harness.run_steps(2);
    assert!(!harness.state().conversations.is_reading(id));
    assert!(harness.query_by_label("Updating…").is_none());
    assert!(answer_in_view(&harness, 30));
}

#[test]
fn a_conversation_that_arrives_after_the_first_frame_opens_at_its_end() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    transcripts.hold();
    let (mut harness, _, id) = long_session(&transcripts);
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    // A snapshot taller than the view, so the wheel below has something
    // to move and unsticks the area.
    harness
        .state_mut()
        .ui_state
        .snapshots
        .insert(id, "a line of output\n".repeat(200));
    harness.run_steps(2);
    harness.get_by_label("Loading the conversation…");
    assert!(harness.query_by_label_contains("runs in Ghostty").is_none());
    // Scrolling the loading view does not cost the jump to the end.
    scroll_up(&mut harness);
    transcripts.release();
    harness.state_mut().poll_now();
    harness.run_steps(2);
    assert!(
        harness
            .query_by_label("Loading the conversation…")
            .is_none()
    );
    assert!(answer_in_view(&harness, 30), "the end");
    assert!(!answer_in_view(&harness, 1));
}

#[test]
fn a_session_with_a_failed_read_keeps_the_pointer_and_says_why() {
    let transcripts = FakeTranscripts::default();
    let (mut harness, _, id) = long_session(&transcripts);
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    harness.state_mut().poll_now();
    harness.run_steps(2);
    assert!(
        harness
            .query_by_label("Loading the conversation…")
            .is_none()
    );
    harness.get_by_label_contains("runs in Ghostty");
    harness.get_by_label_contains("no transcript");
}

#[test]
fn scrolling_during_a_load_is_kept() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    let (mut harness, ids, id) = long_session(&transcripts);
    open_at_end(&mut harness, id, 30);
    harness.state_mut().dispatch(AppAction::ShowBoard(ids.beta));
    harness.run_steps(2);
    transcripts.hold();
    transcripts.set(Some(long_conversation(32)));
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    harness.run_steps(READ_LONG);
    harness.get_by_label("Updating…");
    assert!(answer_in_view(&harness, 30));
    scroll_up(&mut harness);
    assert!(!answer_in_view(&harness, 30), "scrolled away from the end");
    transcripts.release();
    harness.state_mut().poll_now();
    harness.run_steps(2);
    assert!(harness.query_by_label("Updating…").is_none(), "landed");
    assert!(!answer_in_view(&harness, 32), "not pulled back to the end");
}

// --- the conversation's meta row

/// Turns that wrap, under counts long enough to truncate in a window 1100
/// wide, with Claude's own `title`.
fn wrapping_conversation(title: Option<&str>) -> Conversation {
    let long = "a sentence long enough to wrap in any column of the view, said again. ";
    let mut c = long_conversation(6);
    for turn in &mut c.turns {
        turn.user = format!("prompt {}: {}", turn.n, long.repeat(3));
        turn.final_text = format!("answer {}: {}", turn.n, long.repeat(4));
    }
    let usage = Usage {
        input: 81_000,
        output: 123_456,
        cache_read: 45_600_000,
        ..Usage::default()
    };
    Conversation {
        title: title.map(str::to_owned),
        model: Some("claude-fable-5-1".into()),
        version: Some("2.1.263".into()),
        branch: Some("a-feature-branch-with-a-rather-long-name".into()),
        start: Some(at(0)),
        end: Some(at(7000)),
        usage,
        models: BTreeMap::from([
            ("claude-fable-5-1".to_owned(), usage),
            ("claude-haiku-5-5".to_owned(), usage),
        ]),
        context_limit: None,
        last_usage: Some(Usage {
            input: 81_000,
            ..Usage::default()
        }),
        ..c
    }
}

const CLAUDES_TITLE: &str =
    "a title of Claude's own that runs on for far longer than the column beside the counts";

/// The titles the meta row is checked with: none, a short one, a long one.
const TITLES: [Option<&str>; 3] = [None, Some("tidy-up"), Some(CLAUDES_TITLE)];

/// Where the turns and the meta row's standing parts are, each with the
/// text it was found by.
fn conversation_rects(
    harness: &Harness<'static, SwitchboardApp>,
) -> Vec<(&'static str, egui::Rect)> {
    let rects: Vec<_> = ["prompt ", "answer ", " turns", "Claude: "]
        .into_iter()
        .flat_map(|part| {
            harness
                .query_all_by_label_contains(part)
                .map(move |n| (part, n.rect()))
        })
        .collect();
    let count = |part: &str| rects.iter().filter(|(p, _)| *p == part).count();
    assert_eq!((count("prompt "), count("answer ")), (6, 6), "{rects:?}");
    rects
}

/// The right edge of the conversation's column: the bar of the pane
/// beside it, or the window's edge less the page's margin, which is the
/// one between the rail's handle and the page on its left.
fn column_right(harness: &Harness<'static, SwitchboardApp>) -> f32 {
    let left = harness.get_by_label_contains(" turns").rect().left();
    let bars: Vec<egui::Rect> = harness
        .query_all_by_role(Role::Splitter)
        .map(|n| n.rect())
        .filter(|r| r.height() > r.width())
        .collect();
    let beside = bars.iter().map(egui::Rect::left).filter(|x| *x > left);
    let rail = bars
        .iter()
        .map(|r| r.center().x)
        .reduce(f32::min)
        .expect("the rail's handle");
    beside
        .reduce(f32::min)
        .unwrap_or(harness.ctx.content_rect().right() - (left - rail))
}

/// Every part of the meta row that is drawn ends inside the column.
fn assert_meta_inside(harness: &Harness<'static, SwitchboardApp>, at: &str) {
    let edge = column_right(harness);
    for part in [" turns", "Claude: ", "Updating…"] {
        for node in harness.query_all_by_label_contains(part) {
            let rect = node.rect();
            assert!(
                rect.right() <= edge + 0.5,
                "{at}: {part:?} at {rect:?} passes {edge}"
            );
        }
    }
}

/// Hold a read of the session on screen, let it run past the delay and
/// land: nothing moves on the way. Whether "Updating…" showed.
fn hold_a_read(harness: &mut Harness<'static, SwitchboardApp>, id: RecordId, at: &str) -> bool {
    let rest = conversation_rects(harness);
    assert_meta_inside(harness, at);
    assert!(harness.state_mut().conversations.begin_read(id));
    harness.run_steps(2);
    assert!(harness.query_by_label("Updating…").is_none(), "{at}");
    assert_eq!(conversation_rects(harness), rest, "{at}: held");
    harness.run_steps(READ_LONG);
    let shown = harness.query_by_label("Updating…").is_some();
    assert_eq!(conversation_rects(harness), rest, "{at}: held long");
    assert_meta_inside(harness, at);
    harness.state_mut().conversations.finish_read(id);
    harness.run_steps(2);
    assert!(harness.query_by_label("Updating…").is_none(), "{at}");
    assert_eq!(conversation_rects(harness), rest, "{at}: landed");
    shown
}

/// Show `title`'s conversation: the new version is read, and settles.
fn load_titled(
    harness: &mut Harness<'static, SwitchboardApp>,
    transcripts: &FakeTranscripts,
    title: Option<&str>,
) {
    // Any read of the version before is out of the way first.
    harness.state_mut().poll_now();
    transcripts.set(Some(wrapping_conversation(title)));
    harness.state_mut().poll_now();
    harness.run_steps(4);
}

/// The first prompt's left edge and width, which the column decides.
fn prompt_span(harness: &Harness<'static, SwitchboardApp>) -> (f32, f32) {
    let rect = harness.get_by_label_contains("prompt 1:").rect();
    (rect.left(), rect.width())
}

#[test]
fn a_held_read_moves_nothing_and_its_word_stays_in_the_column() {
    let transcripts = FakeTranscripts::default();
    let (mut harness, _, id) = long_session(&transcripts);
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    for width in [760.0, 900.0, 1000.0, 1100.0] {
        harness.set_size(egui::vec2(width, 900.0));
        let mut untitled = None;
        for title in TITLES {
            load_titled(&mut harness, &transcripts, title);
            let at = format!("{width} wide, title {title:?}");
            assert!(hold_a_read(&mut harness, id, &at), "{at}: no word");
            // Nor does a title change the column.
            let span = prompt_span(&harness);
            assert_eq!(*untitled.get_or_insert(span), span, "{at}");
            assert_eq!(
                harness.query_by_label_contains("Claude: ").is_some(),
                title.is_some(),
                "{at}"
            );
        }
    }
}

#[test]
fn a_held_read_moves_nothing_beside_a_side_pane() {
    let transcripts = FakeTranscripts::default();
    let (mut harness, _, id) = long_session(&transcripts);
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    session_pane_with(
        &mut harness,
        id,
        switchboard::core::PaneSlot::Right,
        switchboard::core::PaneContent::Edited,
    );
    for width in [1000.0, 1100.0] {
        harness.set_size(egui::vec2(width, 900.0));
        let mut untitled = None;
        for title in TITLES {
            load_titled(&mut harness, &transcripts, title);
            let at = format!("{width} wide, title {title:?}");
            let bar = harness.get_by_label("Resize right pane").rect();
            assert!(column_right(&harness) <= bar.right(), "{at}");
            assert!(hold_a_read(&mut harness, id, &at), "{at}: no word");
            let span = prompt_span(&harness);
            assert_eq!(*untitled.get_or_insert(span), span, "{at}");
        }
    }
}

#[test]
fn a_held_read_moves_nothing_in_the_narrowest_carousel_card() {
    use switchboard::core::PaneSlot;
    let transcripts = FakeTranscripts::default();
    let (mut harness, ids, _) = long_session(&transcripts);
    let (set, id, _) = carousel_of_two(&mut harness, &ids);
    for slot in [PaneSlot::Left, PaneSlot::Right] {
        harness
            .state_mut()
            .dispatch(AppAction::TogglePane { set, slot });
        harness.state_mut().dispatch(AppAction::SetCarouselBar {
            set,
            slot,
            permille: 500,
        });
    }
    harness.run_steps(2);
    let mut untitled = None;
    for title in TITLES {
        load_titled(&mut harness, &transcripts, title);
        let left = harness.get_by_label("Resize left pane").rect();
        let right = harness.get_by_label("Resize right pane").rect();
        let card = right.center().x - left.center().x - switchboard::core::carousel::BAR;
        assert!(
            (card - switchboard::core::carousel::MIN_CARD).abs() < 1.0,
            "{card}"
        );
        let at = format!("a card of {card}, title {title:?}");
        assert!(hold_a_read(&mut harness, id, &at), "{at}: no word");
        let span = prompt_span(&harness);
        assert_eq!(*untitled.get_or_insert(span), span, "{at}");
    }
}

#[test]
fn a_held_read_moves_nothing_in_the_narrowest_pane() {
    let transcripts = FakeTranscripts::default();
    let (mut harness, ids, id) = long_session(&transcripts);
    let slot = switchboard::core::PaneSlot::Left;
    harness
        .state_mut()
        .dispatch(AppAction::ShowSession(ids.agent));
    session_pane_with(
        &mut harness,
        ids.agent,
        slot,
        switchboard::core::PaneContent::Session(id),
    );
    harness
        .state_mut()
        .dispatch(AppAction::SetSessionBar { slot, permille: 0 });
    let mut untitled = None;
    for title in TITLES {
        load_titled(&mut harness, &transcripts, title);
        let at = format!("the narrowest pane, title {title:?}");
        assert!(!hold_a_read(&mut harness, id, &at), "{at}: no room");
        assert!(
            harness.query_by_label_contains("Claude: ").is_none(),
            "{at}"
        );
        let span = prompt_span(&harness);
        assert!(
            span.1 <= switchboard::core::carousel::MIN_PANE,
            "{at}: {span:?}"
        );
        assert_eq!(*untitled.get_or_insert(span), span, "{at}");
    }
}

#[test]
fn updating_shows_only_for_a_read_that_lasts() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    let (mut harness, ids, id) = long_session(&transcripts);
    open_at_end(&mut harness, id, 30);
    let shown =
        |harness: &Harness<'static, SwitchboardApp>| harness.query_by_label("Updating…").is_some();
    harness.state_mut().conversations.begin_read(id);
    harness.run_steps(2);
    assert!(!shown(&harness), "half a second");
    harness.run_steps(READ_LONG - 2);
    assert!(shown(&harness), "past a second");
    // A read that lands and starts again between two frames is one spell.
    harness.state_mut().conversations.finish_read(id);
    harness.state_mut().conversations.begin_read(id);
    harness.run_steps(1);
    assert!(shown(&harness), "the same spell");
    harness.state_mut().conversations.finish_read(id);
    harness.run_steps(1);
    assert!(!shown(&harness));
    harness.state_mut().conversations.begin_read(id);
    harness.run_steps(2);
    assert!(!shown(&harness), "a spell of its own");
    harness.state_mut().conversations.finish_read(id);
    // Timed from the read's start, not from when its session was shown.
    harness.state_mut().dispatch(AppAction::ShowBoard(ids.beta));
    harness.run_steps(2);
    harness.state_mut().conversations.begin_read(id);
    harness.run_steps(READ_LONG);
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    harness.run_steps(2);
    assert!(shown(&harness), "held while the board was up");
    harness.state_mut().conversations.finish_read(id);
}

/// Whether a host worker's reply is among the repaint requests egui lists.
/// `repaint_causes()` lags one pass, so a reply made in the latest pass
/// shows only after the next.
fn host_replied(harness: &Harness<'static, SwitchboardApp>) -> bool {
    harness
        .ctx
        .repaint_causes()
        .iter()
        .any(|cause| cause.file.ends_with("hostwork.rs"))
}

/// The area's offset moves to a new end only after the frame that drew
/// it, so that frame has to ask for the next.
///
/// The host is polled once a second of real time, and the reply asks for
/// a frame too. On a slow machine one can reach the landing's frame,
/// which then proves nothing: such a landing is done again, with a longer
/// conversation, because the same turn count would not move the offset to
/// a new end.
#[test]
fn a_landing_asks_for_the_frame_that_scrolls_to_the_new_end() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    let (mut harness, ids, id) = long_session(&transcripts);
    open_at_end(&mut harness, id, 30);
    let delay = |harness: &Harness<'static, SwitchboardApp>| {
        harness.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    // Five tries: a reply needs a poll to fall due inside the landing's one
    // frame, so even two in a row is rare.
    for turns in [32, 34, 36, 38, 40] {
        harness.state_mut().dispatch(AppAction::ShowBoard(ids.beta));
        harness.run_steps(2);
        transcripts.hold();
        transcripts.set(Some(long_conversation(turns)));
        harness.state_mut().dispatch(AppAction::ShowSession(id));
        // Long enough for what coming back animates to end, which asks for
        // frames of its own. A host reply in the last of these steps asks
        // for one as well, and egui answers one request with two frames;
        // after them only the held read's own, later, requests are left.
        harness.run_steps(READ_LONG);
        while delay(&harness) == Duration::ZERO {
            assert!(
                Instant::now() < deadline,
                "never settled before {turns} turns: {:?}",
                harness.ctx.repaint_causes()
            );
            std::thread::yield_now();
            harness.run_steps(1);
        }
        assert!(harness.state().conversations.is_reading(id));
        transcripts.release();
        // The frames take the answer, as in the app: `poll_now` would also
        // queue host work, whose reply asks for a frame of its own.
        while harness.state().conversations.is_reading(id) {
            assert!(
                Instant::now() < deadline,
                "the read of {turns} turns never answered"
            );
            std::thread::yield_now();
            harness.run_steps(1);
        }
        let landing = delay(&harness);
        // A reply in the frame before the landing's carries over into it,
        // and is listed now; one in the landing's own is listed after the
        // next.
        let before = host_replied(&harness);
        harness.run_steps(1);
        if before || host_replied(&harness) {
            continue;
        }
        assert_eq!(landing, Duration::ZERO);
        assert!(answer_in_view(&harness, turns), "at the new end");
        return;
    }
    panic!("a host reply disturbed every landing, so none was checked");
}

#[test]
fn each_session_keeps_its_own_scroll() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    let (mut harness, ids, a) = long_session(&transcripts);
    open_at_end(&mut harness, a, 30);
    scroll_up(&mut harness);
    assert!(!answer_in_view(&harness, 30), "A is off its end");
    let count = |harness: &Harness<'static, SwitchboardApp>| {
        harness
            .ctx
            .data(egui::util::IdTypeMap::count::<egui::scroll_area::State>)
    };
    let before = count(&harness);
    let b = seed_claude(&mut harness, &ids);
    open_at_end(&mut harness, b, 30);
    // B's message box and B's conversation: a shared conversation area
    // would add only the first.
    assert_eq!(count(&harness), before + 2, "B has an area of its own");
    open_at_end(&mut harness, a, 30);
    assert_eq!(count(&harness), before + 2, "A's is still the one it had");
}

#[test]
fn sending_goes_to_the_end_and_follows_the_reply() {
    let transcripts = FakeTranscripts::with(long_conversation(30));
    let (mut harness, _, id) = long_session(&transcripts);
    open_at_end(&mut harness, id, 30);
    scroll_up(&mut harness);
    assert!(!answer_in_view(&harness, 30), "scrolled up");
    mark_running(&mut harness, id);
    type_into(&mut harness, "Message", "go on");
    harness.get_by_role_and_label(Role::Button, "Send").click();
    harness.run_steps(2);
    assert!(actions(&harness).iter().any(|a| matches!(
        a,
        AppAction::SendMessage { text, .. } if text == "go on"
    )));
    assert!(answer_in_view(&harness, 30), "at the end after the send");
    transcripts.set(Some(long_conversation(31)));
    harness.state_mut().poll_now();
    harness.run_steps(2);
    assert!(answer_in_view(&harness, 31), "follows the reply");
    scroll_up(&mut harness);
    transcripts.set(Some(long_conversation(32)));
    harness.state_mut().poll_now();
    harness.run_steps(2);
    assert!(!answer_in_view(&harness, 32), "scrolled up stays up");
}

// --- two conversations in one window

/// The session view of one agent with another agent's session in its
/// right pane, each a conversation of 40 turns; the view's record, then
/// the pane's.
fn view_and_pane() -> (Harness<'static, SwitchboardApp>, RecordId, RecordId) {
    let (mut harness, ids, other) = long_session(&FakeTranscripts::default());
    harness.set_size(egui::vec2(1600.0, 900.0));
    let view = ids.agent;
    seed_long(&mut harness, &[view, other]);
    harness.state_mut().dispatch(AppAction::ShowSession(view));
    session_pane_with(
        &mut harness,
        view,
        switchboard::core::PaneSlot::Right,
        switchboard::core::PaneContent::Session(other),
    );
    harness.run_steps(3);
    (harness, view, other)
}

fn seed_long(harness: &mut Harness<'static, SwitchboardApp>, records: &[RecordId]) {
    for id in records {
        harness
            .state_mut()
            .conversations
            .seed(*id, long_conversation(40));
    }
}

/// Both conversations on screen open at their end, and each stays where
/// the wheel puts it while the other is scrolled and frames pass.
fn both_open_at_the_end_and_stay_where_scrolled(harness: &mut Harness<'static, SwitchboardApp>) {
    for nth in [0, 1] {
        let seen = answers_in_view_of(harness, nth);
        assert!(seen.contains(&40), "{nth} opens at its end: {seen:?}");
        assert!(!seen.contains(&1), "{nth} not at its start: {seen:?}");
    }
    scroll_up_over(harness, 0);
    let first = answers_in_view_of(harness, 0);
    assert!(!first.is_empty() && !first.contains(&40), "{first:?}");
    assert!(answer_in_view_of(harness, 1, 40), "the second did not move");
    harness.run_steps(10);
    assert_eq!(answers_in_view_of(harness, 0), first, "the first stays");
    scroll_up_over(harness, 1);
    let second = answers_in_view_of(harness, 1);
    assert!(!second.is_empty() && !second.contains(&40), "{second:?}");
    harness.run_steps(10);
    assert_eq!(answers_in_view_of(harness, 1), second, "the second stays");
    assert_eq!(answers_in_view_of(harness, 0), first, "and the first");
}

#[test]
fn a_session_view_and_a_side_pane_both_keep_where_they_are_scrolled() {
    let (mut harness, _, _) = view_and_pane();
    both_open_at_the_end_and_stay_where_scrolled(&mut harness);
}

#[test]
fn a_session_windows_conversation_and_its_side_pane_both_keep_where_they_are_scrolled() {
    let (mut harness, ids) = harness();
    let (window, other) = popout_with_panes(&mut harness, &ids, None);
    seed_long(&mut harness, &[window, other]);
    session_pane_with(
        &mut harness,
        window,
        switchboard::core::PaneSlot::Right,
        switchboard::core::PaneContent::Session(other),
    );
    harness.run_steps(3);
    both_open_at_the_end_and_stay_where_scrolled(&mut harness);
}

#[test]
fn sending_brings_only_its_own_conversation_to_the_end_with_two_on_screen() {
    let (mut harness, view, other) = view_and_pane();
    let send = |harness: &mut Harness<'static, SwitchboardApp>, id: RecordId| {
        harness.state_mut().dispatch(AppAction::SendMessage {
            id,
            text: "go on".into(),
            from: Composer::Line,
        });
        harness.run_steps(2);
    };
    scroll_up_over(&mut harness, 0);
    scroll_up_over(&mut harness, 1);
    let first = answers_in_view_of(&harness, 0);
    assert!(!first.contains(&40), "the view is scrolled up: {first:?}");
    assert!(!answer_in_view_of(&harness, 1, 40), "and so is the pane");
    send(&mut harness, other);
    assert!(answer_in_view_of(&harness, 1, 40), "the pane's, at its end");
    assert_eq!(answers_in_view_of(&harness, 0), first, "the view's stays");
    scroll_up_over(&mut harness, 1);
    let second = answers_in_view_of(&harness, 1);
    assert!(!second.contains(&40), "scrolled up again: {second:?}");
    send(&mut harness, view);
    assert!(answer_in_view_of(&harness, 0, 40), "the view's, at its end");
    assert_eq!(answers_in_view_of(&harness, 1), second, "the pane's stays");
}

#[test]
fn a_conversation_that_leaves_a_window_and_returns_opens_at_its_end_again() {
    let (mut harness, view, _) = view_and_pane();
    let toggle = AppAction::ToggleSessionPane {
        record: view,
        slot: switchboard::core::PaneSlot::Right,
    };
    // Scrolled up before it goes, so the end is not where it was left.
    scroll_up_over(&mut harness, 1);
    let left_at = answers_in_view_of(&harness, 1);
    assert!(!left_at.contains(&40), "the pane is scrolled: {left_at:?}");
    harness.state_mut().dispatch(toggle.clone());
    harness.run_steps(2);
    assert_eq!(message_fields(&harness).len(), 1, "the pane is closed");
    scroll_up_over(&mut harness, 0);
    harness.run_steps(3);
    assert!(
        !answer_in_view_of(&harness, 0, 40),
        "the view is scrolled up"
    );
    harness.state_mut().dispatch(toggle);
    harness.run_steps(3);
    assert!(answer_in_view_of(&harness, 1, 40), "the pane, at its end");
    let first = answers_in_view_of(&harness, 0);
    assert!(!first.contains(&40), "the view was not pulled: {first:?}");
    harness.run_steps(10);
    assert_eq!(answers_in_view_of(&harness, 0), first, "and stays");
}

#[test]
fn a_read_answering_for_a_handle_the_session_left_is_dropped() {
    let transcripts = FakeTranscripts::with(long_conversation(3));
    transcripts.hold();
    let (mut harness, _, id) = long_session(&transcripts);
    harness.state_mut().dispatch(AppAction::ShowSession(id));
    assert!(harness.state().conversations.is_reading(id));
    // A `/clear` moves the handle while the old file is being read.
    let moved = ResumeHandle::ClaudeCode {
        session_id: uuid::Uuid::new_v4(),
        transcript: Some(PathBuf::from("/nowhere/y.jsonl")),
    };
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    let session = workspaces
        .iter_mut()
        .flat_map(|w| w.sessions.iter_mut())
        .find(|s| s.id == id)
        .unwrap();
    let old = session.resume.replace(moved.clone()).unwrap();
    core.seed(workspaces, Vec::new());
    transcripts.release();
    harness.state_mut().poll_now();
    let app = harness.state();
    let modified = transcripts.version(&moved).and_then(|v| v.modified);
    assert!(
        app.conversations.is_current(id, &moved, modified),
        "read again"
    );
    assert!(!app.conversations.is_current(id, &old, modified));
    assert!(!app.conversations.is_reading(id));
}

#[test]
fn a_session_in_its_own_window_is_read_whatever_the_main_window_shows() {
    let transcripts = FakeTranscripts::with(long_conversation(3));
    let (mut harness, _, id) = long_session(&transcripts);
    harness.state_mut().dispatch(AppAction::PopOut(id));
    let app = harness.state_mut();
    app.core_mut_for_seeding().seed_view(View::Dispatch);
    app.poll_now();
    assert!(app.conversations.contains(id));
}

#[test]
fn run_tab_beside_a_session_keeps_the_sides_width() {
    let (mut harness, ids) = harness();
    harness
        .state_mut()
        .ui_state
        .snapshots
        .insert(ids.lint, "a line of output\n".repeat(5));
    showing(&mut harness, View::Session(ids.server));
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::R);
    harness.run_steps(2);
    let before = harness.get_by_label("Run").rect().left();
    harness.run_steps(6);
    let after = harness.get_by_label("Run").rect().left();
    assert!(
        (before - after).abs() < 0.5,
        "the side grew from {before} to {after}"
    );
}

#[test]
fn rail_item_and_side_tab_open_and_close_the_side_and_the_text_reflows() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[0].final_text = "word ".repeat(120).trim_end().to_owned();
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    let long_right = |h: &Harness<'static, SwitchboardApp>| {
        h.query_all_by_label_contains("word word")
            .map(|n| n.rect().right())
            .fold(0.0_f32, f32::max)
    };
    let is_open = |h: &Harness<'static, SwitchboardApp>| h.state().core().settings().files_open;
    let wide = long_right(&harness);
    // The rail's Files item opens the side and the answer wraps to it.
    click(&mut harness, "Files ⌘B");
    assert!(is_open(&harness));
    let side = harness.get_by_label("Find").rect().left();
    assert!(long_right(&harness) < side);
    let answer = harness
        .get_by_label("The crate is called switchboard.")
        .rect();
    assert!(
        answer.right() < side,
        "{answer:?} runs under the side at {side}"
    );
    // The same item closes it and the answer takes the width back.
    click(&mut harness, "Files ⌘B");
    assert!(!is_open(&harness));
    assert!((long_right(&harness) - wide).abs() < 1.0);
    // A click on the tab already showing closes the side too; a click on
    // the other tab only switches.
    click(&mut harness, "Files ⌘B");
    click(&mut harness, "Run");
    assert!(is_open(&harness));
    assert_eq!(harness.state().core().settings().side_tab, SideTab::Run);
    click(&mut harness, "Run");
    assert!(!is_open(&harness));
}

#[test]
fn a_word_that_cannot_break_does_not_widen_the_turns_after_it() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    let mut conversation = two_turns();
    // Roughly 1400 px of one word in the first turn, prose in the second.
    conversation.turns[0].final_text = "x".repeat(200);
    conversation.turns[1].final_text = "word ".repeat(120).trim_end().to_owned();
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    let left = harness.get_by_label("Message").rect().left();
    let prose = harness
        .query_all_by_label_contains("word word")
        .map(|n| n.rect().right())
        .fold(0.0_f32, f32::max);
    assert!(prose > 0.0, "the second answer is not on screen");
    assert!(
        prose <= left + 860.0 + 40.0,
        "the second answer wraps at {} from {left}: the first turn's word widened it",
        prose - left
    );
    // And beside a wide side it wraps to what is visible.
    click(&mut harness, "Files ⌘B");
    widen_side(&mut harness, 500.0);
    let edge = harness.get_by_label("Find").rect().left() - 8.0;
    let prose = harness
        .query_all_by_label_contains("word word")
        .map(|n| n.rect().right())
        .fold(0.0_f32, f32::max);
    assert!(
        prose <= edge,
        "the second answer reaches {prose}, past the side at {edge}"
    );
}

/// Drag the side panel's edge so the panel starts at `left`. The panel
/// keeps its width under an id salted by the `Ui` it is shown in, so a
/// test cannot write that state directly; it drags the rightmost
/// vertical handle (the rail has one too) as a user would.
fn widen_side(harness: &mut Harness<'static, SwitchboardApp>, left: f32) {
    let handle = harness
        .query_all_by_role_and_label(Role::Splitter, "Resize panel")
        .map(|n| n.rect())
        .filter(|r| r.height() > r.width())
        .max_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("the side's resize handle");
    // Press near the top: mid-height the conversation beside the side
    // takes the press first.
    let from = egui::pos2(handle.center().x, handle.top() + 10.0);
    drag(harness, from, egui::pos2(left, from.y));
    harness.run_steps(4);
}

#[test]
fn a_session_shrinks_to_the_width_a_wide_side_leaves_it() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[0].final_text = "word ".repeat(120).trim_end().to_owned();
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Files ⌘B");
    click(&mut harness, "Expand activity");
    widen_side(&mut harness, 500.0);
    let edge = harness.get_by_label("Find").rect().left() - 8.0;
    assert!(edge < 520.0, "the side did not widen: edge at {edge}");
    // Nothing in the session view may reach under the side: neither the
    // header rows, nor the conversation, nor the message box.
    for label in ["Message", "Send", "Side", "More"] {
        let right = harness.get_by_label(label).rect().right();
        assert!(
            right <= edge,
            "{label} reaches {right}, past the side at {edge}"
        );
    }
    for needle in ["word word", "ctx 84k", "Bash: Read crate name"] {
        let right = harness
            .query_all_by_label_contains(needle)
            .map(|n| n.rect().right())
            .fold(0.0_f32, f32::max);
        assert!(right > 0.0, "{needle} is not on screen");
        assert!(
            right <= edge,
            "{needle} reaches {right}, past the side at {edge}"
        );
    }
    // And it takes the room back when the side narrows again.
    widen_side(&mut harness, 840.0);
    let wide = harness.get_by_label("Message").rect().right();
    assert!(wide > 700.0, "the message box stayed narrow at {wide}");
    // A smaller window squeezes the same way: nothing may reach past it.
    harness.set_size(egui::vec2(900.0, 600.0));
    harness.run_steps(4);
    let edge = harness.get_by_label("Find").rect().left() - 8.0;
    assert!(edge < 900.0, "the side is off screen at {edge}");
    for label in ["Message", "Send", "More"] {
        let right = harness.get_by_label(label).rect().right();
        assert!(
            right <= edge,
            "{label} reaches {right}, past the side at {edge} in a 900 px window"
        );
    }
    let answer = harness
        .query_all_by_label_contains("word word")
        .map(|n| n.rect().right())
        .fold(0.0_f32, f32::max);
    assert!(
        answer <= edge,
        "the answer reaches {answer}, past the side at {edge} in a 900 px window"
    );
    // The directory is under More, whole.
    click(&mut harness, "More");
    harness.get_by_label("/work/claude-agent");
}

#[test]
fn a_long_excerpt_is_clamped_above_the_card_buttons() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[1].final_text = "The answer is long ".repeat(20).trim_end().to_owned();
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Board(ids.beta));
    let excerpt = harness.get_by_label_contains("The answer is long").rect();
    assert!(
        harness.query_by_label_contains("…").is_some(),
        "the excerpt was not clamped"
    );
    let open = harness.get_by_role_and_label(Role::Button, "Open").rect();
    assert!(
        excerpt.bottom() <= open.top(),
        "the excerpt ({excerpt:?}) runs into the buttons ({open:?})"
    );
    // Two lines of 13 px italic, not three.
    assert!(
        excerpt.height() < 3.0 * 13.0,
        "{} px tall",
        excerpt.height()
    );
}

#[test]
fn a_long_file_name_is_cut_before_the_document_buttons() {
    let (mut harness, ids) = harness();
    let root = harness
        .state()
        .core()
        .workspace(ids.beta)
        .unwrap()
        .project
        .root
        .clone();
    let path = root.join(
        "a-really-long-file-name-that-nobody-would-ever-choose-for-a-document-but-here-we-are.md",
    );
    showing(&mut harness, View::Document(ids.beta, path));
    // Wide: the title is cut and every button sits to its right.
    harness.set_size(egui::vec2(1400.0, 600.0));
    harness.run_steps(4);
    let title = harness
        .query_all_by_label_contains("a-really-long")
        .map(|n| n.rect())
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .unwrap();
    let side = harness.get_by_label("Find").rect().left();
    assert!(
        title.right() < side,
        "title {title:?} runs under the side at {side}"
    );
    let mut lefts = Vec::new();
    for label in [
        "Open",
        "Open in editor",
        "Reveal",
        "Copy path",
        "Pin",
        "Back",
    ] {
        let r = harness.get_by_label(label).rect();
        assert!(
            r.left() >= title.right(),
            "{label} at {r:?} is under the title {title:?}"
        );
        assert!(r.right() <= side, "{label} at {r:?} is under the side");
        lefts.push(r.left());
    }
    assert!(lefts.windows(2).all(|w| w[0] < w[1]), "order {lefts:?}");
    // Narrow: the buttons take a row of their own, in the same order.
    harness.set_size(egui::vec2(900.0, 600.0));
    harness.run_steps(4);
    let title = harness
        .query_all_by_label_contains("a-really-long")
        .map(|n| n.rect())
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .unwrap();
    let side = harness.get_by_label("Find").rect().left();
    assert!(title.right() < side);
    let open = harness.get_by_label("Open").rect();
    let back = harness.get_by_label("Back").rect();
    assert!(
        open.top() >= title.bottom(),
        "Open {open:?} beside the title {title:?}"
    );
    assert!(back.right() <= side);
    assert!(
        open.top() < back.top() || open.left() < back.left(),
        "Open before Back"
    );
}

#[test]
fn a_markdown_table_keeps_its_columns_apart_and_inside_the_answer() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[0].final_text = "Here is a table:\n\n\
| Key | Description | N |\n\
|---|---|---|\n\
| `alpha` | A description that is long enough to need wrapping when the column is squeezed by its neighbours in the row | 1 |\n\
| beta | Short | 22 |\n\
\nAnd a line after it."
        .to_owned();
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Expand activity");
    harness.set_size(egui::vec2(900.0, 700.0));
    harness.run_steps(4);
    let rect = |h: &Harness<'static, SwitchboardApp>, text: &str| {
        h.query_all_by_label_contains(text)
            .map(|n| n.rect())
            .reduce(egui::Rect::union)
            .unwrap_or_else(|| panic!("{text} is not on screen"))
    };
    let answer_left = rect(&harness, "Here is a table").left();
    let limit = (answer_left + 860.0).min(900.0 - 16.0);
    for text in [
        "Key",
        "Description",
        "alpha",
        "wrapping when",
        "beta",
        "Short",
        "22",
    ] {
        let r = rect(&harness, text);
        assert!(r.right() <= limit, "{text} at {r:?} is past {limit}");
    }
    // Columns do not overlap: each cell starts after the one before it.
    let alpha = rect(&harness, "alpha");
    let desc = rect(&harness, "A description");
    let one = rect(&harness, "wrapping when");
    // The exact cell: a looser match can pick a row-wide node.
    let n = harness
        .query_all_by_label("22")
        .map(|n| n.rect())
        .find(|r| r.top() > alpha.top())
        .unwrap();
    assert!(
        desc.left() >= alpha.right(),
        "description {desc:?} over key {alpha:?}"
    );
    assert!(
        n.left() >= one.right(),
        "number {n:?} over description {one:?}"
    );
    // The long cell wrapped instead of taking the row; the short
    // columns stayed narrow.
    assert!(
        desc.height() > 30.0,
        "the description did not wrap: {desc:?}"
    );
    assert!(
        alpha.width() < 120.0,
        "the key column is too wide: {alpha:?}"
    );
}

/// The first working set's id.
fn first_set(h: &Harness<'static, SwitchboardApp>) -> switchboard::core::SetId {
    h.state().core().working_sets()[0].id
}

#[test]
fn the_working_set_takes_a_session_from_its_header_and_a_file_from_the_tree() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.set_size(egui::vec2(1200.0, 800.0));
    harness.run_steps(2);
    // None at first; the rail makes one and shows it, empty.
    harness.get_by_label("WORKING SETS");
    click(&mut harness, "+ New working set");
    let set = first_set(&harness);
    assert_eq!(harness.state().core().view(), View::WorkingSet(set));
    harness.get_by_label("Nothing here yet.");
    // The session header's menu lists the set; choosing it adds the
    // session, and the card appears at the working set's size.
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Working sets");
    click(&mut harness, "   Working Set");
    assert_eq!(
        harness.state().core().sets_holding(&PinTarget::Session(id)),
        vec![set]
    );
    showing(&mut harness, View::WorkingSet(set));
    harness.get_by_label("1 card");
    let card = harness.get_by_label("claude-agent").rect();
    let open = harness.get_by_label("Open").rect();
    assert!(
        open.top() > card.bottom() + 150.0,
        "the card is tall: {card:?} {open:?}"
    );
    // The card's menu shows the set checked; choosing it takes the
    // session off again.
    harness.get_by_label("claude-agent").click_secondary();
    harness.run_steps(2);
    click(&mut harness, "✓ Working Set");
    harness.get_by_label("Nothing here yet.");
    // A file joins from the tree's submenu and shows as a file card.
    let (_dir, pid, _) = file_project(&mut harness);
    harness.get_by_label("  README.md").click_secondary();
    harness.run_steps(2);
    // The tree's menu holds the sets as a submenu.
    harness.get_by_label("Working sets").hover();
    harness.run_steps(2);
    click(&mut harness, "   Working Set");
    assert_eq!(
        harness
            .state()
            .core()
            .sets_holding(&PinTarget::File(pid, "README.md".into())),
        vec![set]
    );
    showing(&mut harness, View::WorkingSet(set));
    harness.get_by_label("README.md");
    click(&mut harness, "Take off");
    harness.get_by_label("Nothing here yet.");
}

#[test]
fn working_sets_are_renamed_cloned_and_deleted_from_the_header() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    let set = first_set(&harness);
    // "New working set with this" from a card menu makes a second set.
    harness.get_by_label("claude-agent").click_secondary();
    harness.run_steps(2);
    click(&mut harness, "New working set with this");
    let sets = harness.state().core().working_sets().to_vec();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[1].name, "Working Set 2");
    assert_eq!(harness.state().core().view(), View::WorkingSet(sets[1].id));
    assert_eq!(
        harness.state().core().sets_holding(&PinTarget::Session(id)),
        vec![set, sets[1].id]
    );
    // Rename in the header: Enter commits.
    click(&mut harness, "Rename");
    let field = harness.get_by_label("Working set name");
    field.focus();
    harness.run_steps(1);
    harness
        .get_by_label("Working set name")
        .type_text(" (hotfix)");
    harness.step();
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    assert_eq!(
        harness.state().core().working_sets()[1].name,
        "Working Set 2 (hotfix)"
    );
    assert!(harness.query_all_by_label("Working Set 2 (hotfix)").count() >= 1);
    // Clone copies the cards and shows the copy.
    click(&mut harness, "Clone");
    let sets = harness.state().core().working_sets().to_vec();
    assert_eq!(sets.len(), 3);
    assert_eq!(sets[2].name, "Working Set 2 (hotfix) copy");
    assert_eq!(sets[2].items.len(), 1);
    assert_eq!(harness.state().core().view(), View::WorkingSet(sets[2].id));
    // Delete asks first; Cancel keeps it, Delete drops it and goes back.
    click(&mut harness, "Delete");
    harness.get_by_label("Delete working set");
    click(&mut harness, "Cancel");
    assert_eq!(harness.state().core().working_sets().len(), 3);
    click(&mut harness, "Delete");
    click(&mut harness, "Delete set");
    assert_eq!(harness.state().core().working_sets().len(), 2);
    assert_eq!(harness.state().core().view(), View::WorkingSet(sets[1].id));
}

/// The claude agent, printing just now, on a 24-hour rule set that is
/// showing in a large window; the ticks of the frames make it a member.
fn recent_set_of_one(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
) -> (switchboard::core::SetId, RecordId) {
    let id = seed_claude(harness, ids);
    let core = harness.state_mut().core_mut_for_seeding();
    let workspaces = core.workspaces().to_vec();
    core.seed(
        workspaces,
        vec![HostStatus {
            id: HostId(id.host_name()),
            liveness: Liveness::Running {
                pid: 43,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: Some(SystemTime::now()),
            title: None,
        }],
    );
    core.dispatch(
        AppAction::NewRuleSet {
            name: None,
            rule: switchboard::core::SetRule::recent(24),
        },
        switchboard::core::Clock::at(1),
    );
    let set = first_set(harness);
    harness.set_size(egui::vec2(1400.0, 900.0));
    showing(harness, View::WorkingSet(set));
    (set, id)
}

#[test]
fn a_rule_set_card_is_dismissed_from_its_corner() {
    let (mut harness, ids) = harness();
    let (set, id) = recent_set_of_one(&mut harness, &ids);
    assert_eq!(harness.state().core().rule_members(set), &[id]);
    harness.get_by_label("claude-agent");
    harness.get_by_label("×").click();
    harness.run_steps(2);
    // The press also selects the card, as a press anywhere on one does.
    assert_eq!(
        actions(&harness).last(),
        Some(&AppAction::DismissFromSet { set, record: id })
    );
    assert!(harness.state().core().rule_members(set).is_empty());
    harness.get_by_label("No session active in the last 24 h");
}

/// The rectangles of `labels` on screen, panicking on any that is missing.
fn rects_of(
    harness: &Harness<'static, SwitchboardApp>,
    labels: &[&str],
) -> Vec<(String, egui::Rect)> {
    labels
        .iter()
        .map(|label| ((*label).to_owned(), harness.get_by_label(label).rect()))
        .collect()
}

/// Panics if any two of `rects` overlap; touching edges are allowed.
fn assert_apart(rects: &[(String, egui::Rect)], what: &str) {
    for (i, (a, ra)) in rects.iter().enumerate() {
        for (b, rb) in &rects[i + 1..] {
            assert!(
                !ra.shrink(0.5).intersects(rb.shrink(0.5)),
                "{what}: {a} {ra:?} overlaps {b} {rb:?}"
            );
        }
    }
}

#[test]
fn a_narrow_working_set_card_wraps_its_action_row() {
    for answered in [true, false] {
        // The single row at 12 units, where every narrower card's last
        // row has to end: the rows grow upward, into the body.
        let mut single_bottom = None;
        for units in (5u32..=12).rev() {
            let (mut harness, ids) = harness();
            let id = seed_claude(&mut harness, &ids);
            harness.state_mut().core_mut_for_seeding().dispatch(
                AppAction::NewWorkingSet {
                    name: None,
                    clone_of: None,
                    with: Some(PinTarget::Session(id)),
                    columns: 40,
                },
                switchboard::core::Clock::at(1),
            );
            let set = first_set(&harness);
            harness.state_mut().core_mut_for_seeding().dispatch(
                AppAction::PlacePin {
                    set,
                    target: PinTarget::Session(id),
                    rect: switchboard::core::GridRect {
                        x: 0,
                        y: 0,
                        w: units,
                        h: 11,
                    },
                },
                switchboard::core::Clock::at(2),
            );
            harness.set_size(egui::vec2(1512.0, 944.0));
            showing(&mut harness, View::WorkingSet(set));
            if answered {
                harness.state_mut().conversations.seed(id, two_turns());
            }
            seed_ask(&mut harness, id, "which schema should the migration use?");
            harness.run_steps(4);
            let what = format!("{units} units, answered {answered}");
            let mut labels = vec!["Open", "Kill", "Dismiss question"];
            if answered {
                labels.push("View");
            }
            labels.push("Terminal");
            let rects = rects_of(&harness, &labels);
            assert_apart(&rects, &what);
            let open = rects[0].1;
            // `UNIT` is 34 with 8 between cards; the card's margin is 14.
            #[allow(clippy::cast_precision_loss)]
            let width = units as f32 * 34.0 - 8.0;
            let left = open.left() - 14.0;
            let right = left + width;
            let send = harness.get_by_label("Line to send").rect();
            for (label, r) in &rects {
                assert!(
                    r.left() >= left - 0.5 && r.right() <= right + 0.5,
                    "{what}: {label} {r:?} is outside the card {left}..{right}"
                );
                assert!(
                    r.top() >= send.bottom(),
                    "{what}: {label} {r:?} is not below the send line {send:?}"
                );
            }
            let bottom = rects
                .iter()
                .map(|(_, r)| r.bottom())
                .fold(f32::MIN, f32::max);
            let single = *single_bottom.get_or_insert(bottom);
            assert!(
                (bottom - single).abs() <= 3.0,
                "{what}: the last row ends at {bottom}, the single row at {single}"
            );
            let terminal = rects.last().unwrap().1;
            if units == 12 {
                assert!(
                    (terminal.top() - open.top()).abs() < 1.0,
                    "{what}: Terminal {terminal:?} is not on Open's row {open:?}"
                );
                assert!(
                    (terminal.right() - (right - 14.0)).abs() <= 1.0,
                    "{what}: Terminal {terminal:?} does not end at the content's edge {}",
                    right - 14.0
                );
            }
            // "Terminal" wraps at 9 units and narrower with a rendered
            // answer's "View", at 8 and narrower without.
            let wraps_below = if answered { 10 } else { 9 };
            if units < wraps_below {
                assert!(
                    terminal.top() >= open.bottom(),
                    "{what}: Terminal {terminal:?} is on Open's row {open:?}"
                );
            } else {
                assert!(
                    (terminal.top() - open.top()).abs() < 1.0,
                    "{what}: Terminal {terminal:?} is not on Open's row {open:?}"
                );
            }
        }
    }
}

#[test]
fn a_short_narrow_working_set_card_keeps_its_send_line_under_the_header() {
    for (w, h) in [(3u32, 6u32), (4, 6), (5, 6), (6, 5)] {
        let (mut harness, ids) = harness();
        let id = seed_claude(&mut harness, &ids);
        harness.state_mut().core_mut_for_seeding().dispatch(
            AppAction::NewWorkingSet {
                name: None,
                clone_of: None,
                with: Some(PinTarget::Session(id)),
                columns: 40,
            },
            switchboard::core::Clock::at(1),
        );
        let set = first_set(&harness);
        harness.state_mut().core_mut_for_seeding().dispatch(
            AppAction::PlacePin {
                set,
                target: PinTarget::Session(id),
                rect: switchboard::core::GridRect { x: 0, y: 0, w, h },
            },
            switchboard::core::Clock::at(2),
        );
        harness.set_size(egui::vec2(1512.0, 944.0));
        showing(&mut harness, View::WorkingSet(set));
        harness.state_mut().conversations.seed(id, two_turns());
        seed_ask(&mut harness, id, "which schema should the migration use?");
        harness.run_steps(4);
        let send = harness.get_by_label("Line to send").rect();
        let meta = harness.get_by_label_contains("Claude Code · ").rect();
        assert!(
            send.top() >= meta.bottom() - 0.5,
            "{w}x{h}: the send line {send:?} is over the header line {meta:?}"
        );
    }
}

#[test]
fn a_stopped_rule_set_card_wraps_its_action_row() {
    for scale in [90u32, 100] {
        let (mut harness, ids) = harness();
        let (set, id) = recent_set_of_one(&mut harness, &ids);
        harness.state_mut().conversations.seed(id, two_turns());
        let core = harness.state_mut().core_mut_for_seeding();
        let workspaces = core.workspaces().to_vec();
        core.seed(
            workspaces,
            vec![HostStatus {
                id: HostId(id.host_name()),
                liveness: Liveness::Exited { code: Some(0) },
                cwd: None,
                last_activity: Some(SystemTime::now()),
                title: None,
            }],
        );
        core.dispatch(
            AppAction::SetRuleCardScale { set, scale },
            switchboard::core::Clock::at(2),
        );
        harness.run_steps(4);
        let rects = rects_of(
            &harness,
            &["Return", "Remove", "Dismiss", "View", "Terminal"],
        );
        assert_apart(&rects, &format!("scale {scale}"));
    }
}

/// A kind's pill hides that kind; the set then says the filters hid
/// everything, and the pill stays to bring it back.
#[test]
fn a_rule_sets_kind_pill_hides_its_kind_and_stays_to_bring_it_back() {
    use switchboard::core::{KindGroup, SetRule};
    let (mut harness, ids) = harness();
    let (set, id) = recent_set_of_one(&mut harness, &ids);
    harness.get_by_label("Agents 1").click();
    harness.run_steps(2);
    assert_eq!(
        actions(&harness),
        vec![AppAction::SetRuleKindShown {
            set,
            kind: KindGroup::Agents,
            show: false,
        }]
    );
    assert!(harness.state().core().rule_members(set).is_empty());
    let Some(SetRule::Recent { hidden, .. }) =
        harness.state().core().working_set(set).unwrap().rule
    else {
        panic!("a rule set");
    };
    assert!(hidden.hides(KindGroup::Agents));
    harness.get_by_label("The filters hide every session active in the last 24 h");
    harness.get_by_label("Agents 1").click();
    harness.run_steps(2);
    assert_eq!(
        actions(&harness).last(),
        Some(&AppAction::SetRuleKindShown {
            set,
            kind: KindGroup::Agents,
            show: true,
        })
    );
    assert_eq!(harness.state().core().rule_members(set), &[id]);
}

/// A session Dispatch marked unattended is hidden until the Hide pill
/// is turned off.
#[test]
fn the_hide_pill_lets_dispatchs_unattended_sessions_back_in() {
    let (mut harness, ids) = harness();
    let (set, id) = recent_set_of_one(&mut harness, &ids);
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    for s in workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
        if s.id == id {
            s.dispatch_role = Some(switchboard::core::DispatchRole::Unattended);
        }
    }
    let host = core.host_status(id).cloned().into_iter().collect();
    core.seed(workspaces, host);
    core.dispatch(AppAction::Tick, switchboard::core::Clock::at(2));
    harness.run_steps(2);
    assert!(harness.state().core().rule_members(set).is_empty());
    harness.get_by_label("The filters hide every session active in the last 24 h");
    harness.get_by_label("Hide Dispatch's unattended").click();
    harness.run_steps(2);
    assert_eq!(
        actions(&harness),
        vec![AppAction::SetRuleShowUnattended { set, show: true }]
    );
    assert_eq!(harness.state().core().rule_members(set), &[id]);
    harness.get_by_label("claude-agent");
}

/// A set card blocked at a permission prompt still shows the question.
#[test]
fn a_working_set_card_shows_a_question_beside_a_permission_prompt() {
    let (mut harness, ids) = harness();
    let (_, id) = recent_set_of_one(&mut harness, &ids);
    seed_blocked_ask(&mut harness, id, "merge now?");
    harness.get_by_label("permission for Bash");
    harness.get_by_label("merge now?");
}

/// A running set card whose session asked shows the question and its
/// own dismiss, not the rule set's.
#[test]
fn a_working_set_card_shows_a_sessions_question_and_dismisses_it() {
    let (mut harness, ids) = harness();
    let (_, id) = recent_set_of_one(&mut harness, &ids);
    seed_ask(&mut harness, id, "merge now?");
    harness.get_by_label("merge now?");
    assert!(harness.query_by_label("Dismiss").is_none());
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Dismiss question");
    assert!(
        actions(&harness).contains(&AppAction::DismissAsk(id)),
        "{:?}",
        actions(&harness)
    );
}

#[test]
fn a_running_rule_set_card_is_killed_and_dismissed_from_its_menu() {
    let (mut harness, ids) = harness();
    let (set, id) = recent_set_of_one(&mut harness, &ids);
    harness.get_by_label("claude-agent").click_secondary();
    harness.run_steps(2);
    // Nothing can be pinned into a rule set, so its menu does not list it.
    assert!(harness.query_by_label("   Recent sessions").is_none());
    click(&mut harness, "Kill and dismiss");
    assert_eq!(
        actions(&harness),
        vec![AppAction::KillAndDismiss { set, record: id }]
    );
}

#[test]
fn a_rule_sets_hours_are_typed_in_its_header_and_it_cannot_be_arranged() {
    let (mut harness, ids) = harness();
    let (set, _) = recent_set_of_one(&mut harness, &ids);
    assert!(harness.query_by_label("Arrange").is_none());
    harness.get_by_label("Sessions active in the last").focus();
    harness.run_steps(1);
    harness.key_press(egui::Key::Backspace);
    harness.key_press(egui::Key::Backspace);
    harness
        .get_by_label("Sessions active in the last")
        .type_text("48");
    harness.step();
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    assert_eq!(
        actions(&harness),
        vec![AppAction::SetRuleHours { set, hours: 48 }]
    );
    assert_eq!(
        harness.state().core().working_set(set).unwrap().rule,
        Some(switchboard::core::SetRule::recent(48))
    );
}

/// Types "48" over the hours in a rule set's header and leaves the
/// field focused, with nothing dispatched yet.
fn type_hours_over(harness: &mut Harness<'static, SwitchboardApp>) {
    harness.get_by_label("Sessions active in the last").focus();
    harness.run_steps(1);
    harness.key_press(egui::Key::Backspace);
    harness.key_press(egui::Key::Backspace);
    harness
        .get_by_label("Sessions active in the last")
        .type_text("48");
    harness.step();
    let field = harness.get_by_label("Sessions active in the last");
    assert_eq!(field.value().as_deref(), Some("48"));
    assert!(field.is_focused());
}

/// The hours a rule set has stored, as its header field shows them.
fn stored_hours(harness: &Harness<'static, SwitchboardApp>, set: switchboard::core::SetId) -> u32 {
    let Some(switchboard::core::SetRule::Recent { hours, .. }) =
        harness.state().core().working_set(set).unwrap().rule
    else {
        panic!("not a rule set");
    };
    hours
}

#[test]
fn escape_in_a_rule_sets_hours_field_puts_the_old_hours_back() {
    let (mut harness, ids) = harness();
    let (set, _) = recent_set_of_one(&mut harness, &ids);
    let old = stored_hours(&harness, set);
    type_hours_over(&mut harness);
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    let acts = actions(&harness);
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, AppAction::SetRuleHours { .. } | AppAction::Back)),
        "{acts:?}"
    );
    assert_eq!(stored_hours(&harness, set), old);
    assert_eq!(
        harness
            .get_by_label("Sessions active in the last")
            .value()
            .as_deref(),
        Some(old.to_string().as_str())
    );
    assert_eq!(harness.state().core().view(), View::WorkingSet(set));
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(
        actions(&harness).contains(&AppAction::Back),
        "the next Escape is Back"
    );
}

/// With a dialog open the key gate leaves the Escape to the dialog, so
/// the field has to read the key itself. The terminal dialog has no
/// field of its own and leaves this one focused.
#[test]
fn escape_under_a_dialog_puts_a_rule_sets_old_hours_back() {
    let (mut harness, ids) = harness();
    let (set, id) = recent_set_of_one(&mut harness, &ids);
    let old = stored_hours(&harness, set);
    type_hours_over(&mut harness);
    harness.state_mut().ui_state.pane_dialog = Some(id);
    harness.run_steps(2);
    assert!(
        harness
            .get_by_label("Sessions active in the last")
            .is_focused()
    );
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(harness.state().ui_state.pane_dialog.is_none());
    assert_eq!(actions(&harness), vec![]);
    assert_eq!(stored_hours(&harness, set), old);
    assert_eq!(
        harness
            .get_by_label("Sessions active in the last")
            .value()
            .as_deref(),
        Some(old.to_string().as_str())
    );
}

#[test]
fn a_rule_sets_running_only_and_card_size_are_set_in_its_header() {
    let (mut harness, ids) = harness();
    let (set, id) = recent_set_of_one(&mut harness, &ids);
    harness.get_by_label("Running only").click();
    harness.run_steps(2);
    assert_eq!(
        actions(&harness),
        vec![AppAction::SetRuleRunningOnly { set, on: true }]
    );
    assert!(
        harness
            .state()
            .core()
            .working_set(set)
            .unwrap()
            .running_only
    );
    assert_eq!(harness.state().core().rule_members(set), &[id]);
    harness.get_by_label("Card size").focus();
    harness.run_steps(1);
    harness.key_press(egui::Key::ArrowRight);
    harness.run_steps(2);
    assert_eq!(
        actions(&harness).last(),
        Some(&AppAction::SetRuleCardScale { set, scale: 110 })
    );
    assert_eq!(
        harness.state().core().working_set(set).unwrap().card_scale,
        110
    );
}

#[test]
fn an_off_grid_card_size_is_not_saved_by_showing_its_set() {
    // A hand-edited `views.json` can hold a scale the slider would snap.
    let ws = switchboard::core::WorkingSet {
        rule: Some(switchboard::core::SetRule::recent(24)),
        card_scale: 95,
        ..switchboard::core::WorkingSet::named("Recent")
    };
    let set = ws.id;
    let mut initial = switchboard::ports::store::Loaded::default();
    initial.views.sets.push(ws);
    let services = Services {
        store: Box::new(MemoryStore {
            initial,
            lock_result: None,
        }),
        ..fakes::services()
    };
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1400.0, 900.0))
        .build_eframe(move |cc| {
            switchboard::ui::theme::install(&cc.egui_ctx);
            let mut app = test_app(services);
            app.start();
            app
        });
    showing(&mut harness, View::WorkingSet(set));
    harness.get_by_label("Card size");
    harness.run_steps(2);
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::SetRuleCardScale { .. }))
    );
    assert_eq!(
        harness.state().core().working_set(set).unwrap().card_scale,
        95
    );
}

#[test]
fn the_rail_makes_a_recent_sessions_set() {
    let (mut harness, _) = harness();
    harness.set_size(egui::vec2(1200.0, 800.0));
    harness.run_steps(2);
    click(&mut harness, "+ Recent sessions");
    harness.run_steps(2);
    let set = first_set(&harness);
    let made = harness.state().core().working_set(set).unwrap().clone();
    assert_eq!(made.name, "Recent sessions");
    assert_eq!(made.rule, Some(switchboard::core::SetRule::recent(24)));
    assert_eq!(harness.state().core().view(), View::WorkingSet(set));
}

#[test]
fn the_rail_lists_rule_sets_above_hand_sets() {
    let (mut harness, _) = harness();
    harness.set_size(egui::vec2(1200.0, 800.0));
    let core = harness.state_mut().core_mut_for_seeding();
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: None,
            columns: 30,
        },
        switchboard::core::Clock::at(1),
    );
    core.dispatch(
        AppAction::NewRuleSet {
            name: None,
            rule: switchboard::core::SetRule::DEFAULT,
        },
        switchboard::core::Clock::at(2),
    );
    harness.run_steps(2);
    // The open set's page title carries the same label as its rail row,
    // and the rail is the leftmost of the two, so take the leftmost match.
    let in_rail = |label: &str| {
        harness
            .query_all_by_label(label)
            .map(|n| n.rect())
            .min_by(|a, b| a.left().total_cmp(&b.left()))
            .unwrap()
    };
    assert!(in_rail("Recent sessions").top() < in_rail("Working Set").top());
}

/// Press, move, release with the primary button, a few frames apart.
fn drag(harness: &mut Harness<'static, SwitchboardApp>, from: egui::Pos2, to: egui::Pos2) {
    harness.event(egui::Event::PointerMoved(from));
    harness.step();
    harness.event(egui::Event::PointerButton {
        pos: from,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    harness.step();
    let mid = from.lerp(to, 0.5);
    harness.event(egui::Event::PointerMoved(mid));
    harness.step();
    harness.event(egui::Event::PointerMoved(to));
    harness.run_steps(2);
    harness.event(egui::Event::PointerButton {
        pos: to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run_steps(3);
}

/// The claude agent and alpha's command on the working set, at 30
/// columns, the view showing in a large window.
fn working_set_of_two(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
) -> (RecordId, RecordId) {
    let id = seed_claude(harness, ids);
    let shell = harness
        .state()
        .core()
        .workspace(ids.alpha)
        .unwrap()
        .sessions[0]
        .id;
    harness.state_mut().core_mut_for_seeding().dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::Session(id)),
            columns: 30,
        },
        switchboard::core::Clock::at(1),
    );
    let set = first_set(harness);
    harness.state_mut().core_mut_for_seeding().dispatch(
        AppAction::AddToWorkingSet {
            set,
            target: PinTarget::Session(shell),
            columns: 30,
        },
        switchboard::core::Clock::at(1),
    );
    harness.set_size(egui::vec2(1400.0, 900.0));
    showing(harness, View::WorkingSet(set));
    (id, shell)
}

fn rect_of(
    h: &Harness<'static, SwitchboardApp>,
    target: &PinTarget,
) -> switchboard::core::GridRect {
    h.state().core().working_sets()[0]
        .items
        .iter()
        .find(|i| i.target == *target)
        .unwrap()
        .rect
}

#[test]
fn arranging_moves_and_resizes_cards_in_units_and_refuses_an_overlap() {
    use switchboard::core::GridRect;
    use switchboard::ui::working_set::UNIT;
    let (mut harness, ids) = harness();
    let (id, shell) = working_set_of_two(&mut harness, &ids);
    let me = PinTarget::Session(id);
    assert_eq!(
        rect_of(&harness, &me),
        GridRect {
            x: 0,
            y: 0,
            w: 10,
            h: 8
        }
    );
    assert_eq!(
        rect_of(&harness, &PinTarget::Session(shell)),
        GridRect {
            x: 10,
            y: 0,
            w: 10,
            h: 7
        },
        "a command card is shorter: it shows output, not a conversation"
    );
    // Outside arrange mode a drag does nothing.
    let title = harness.get_by_label("claude-agent").rect();
    drag(
        &mut harness,
        title.center(),
        title.center() + egui::vec2(UNIT * 12.0, 0.0),
    );
    assert_eq!(rect_of(&harness, &me).x, 0);
    click(&mut harness, "Arrange");
    harness.get_by_label("Done");
    // Twelve units right lands on the shell's card: refused, back home.
    let title = harness.get_by_label("claude-agent").rect();
    drag(
        &mut harness,
        title.center(),
        title.center() + egui::vec2(UNIT * 12.0, 0.0),
    );
    assert_eq!(
        rect_of(&harness, &me),
        GridRect {
            x: 0,
            y: 0,
            w: 10,
            h: 8
        }
    );
    // Twenty units right is free.
    let title = harness.get_by_label("claude-agent").rect();
    drag(
        &mut harness,
        title.center(),
        title.center() + egui::vec2(UNIT * 20.0, 0.0),
    );
    assert_eq!(
        rect_of(&harness, &me),
        GridRect {
            x: 20,
            y: 0,
            w: 10,
            h: 8
        }
    );
    // The corner handle resizes: the card is 10 by 8 units and its
    // title sits 14 px in from the left and about 30 px under the top.
    let title = harness.get_by_label("claude-agent").rect();
    let open = harness
        .query_all_by_label("Open")
        .map(|n| n.rect())
        .find(|r| r.left() >= title.left() - 1.0 && r.left() < title.left() + 40.0)
        .expect("the card's Open button");
    let right = title.left() - 14.0 + 10.0 * UNIT - 8.0;
    let bottom = open.bottom() + 12.0;
    let corner = egui::pos2(right - 6.0, bottom - 6.0);
    drag(
        &mut harness,
        corner,
        corner + egui::vec2(-UNIT * 3.0, UNIT * 2.0),
    );
    assert_eq!(
        rect_of(&harness, &me),
        GridRect {
            x: 20,
            y: 0,
            w: 7,
            h: 10
        }
    );
    click(&mut harness, "Done");
    harness.get_by_label("Arrange");
}

#[test]
fn the_microphone_on_a_working_set_card_binds_listening_to_that_session() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    harness.run_steps(2);
    assert!(
        !harness
            .state()
            .ui_state
            .prompt_boxes
            .editors
            .contains_key(&id),
        "the session was never opened"
    );
    click(&mut harness, "Listen here");
    {
        let boxes = &harness.state().ui_state.prompt_boxes;
        assert_eq!(boxes.bound, Some(id), "bound without opening the session");
        assert!(boxes.editors.contains_key(&id), "its editor was made");
    }
    // No speech model in tests: the demo stands in for the microphone.
    {
        let boxes = &mut harness.state_mut().ui_state.prompt_boxes;
        let started = boxes.voice.start_demo(false);
        boxes.editors.get_mut(&id).unwrap().apply(started);
    }
    harness.run_steps(2);
    harness.get_by_label_contains("Listening · ");
    click(&mut harness, "Listening here");
    assert!(harness.state().ui_state.prompt_boxes.listening().is_none());
    assert!(harness.query_by_label_contains("Listening · ").is_none());
}

#[test]
fn hovering_terminal_on_an_agent_card_shows_the_panes_tail() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    harness.run_steps(2);
    harness
        .ctx
        .all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
    harness.get_by_label("Terminal").hover();
    harness.run_steps(3);
    harness.get_by_label("No terminal output yet");
    harness
        .state_mut()
        .ui_state
        .snapshots
        .insert(id, "⏺ Reading Cargo.toml\n\n❯ █\n\n".into());
    harness.run_steps(2);
    harness.get_by_label("Terminal").hover();
    harness.run_steps(3);
    assert!(
        harness
            .query_all_by_value("⏺ Reading Cargo.toml\n\n❯ █")
            .next()
            .is_some(),
        "the peek shows the pane's tail without its trailing blank lines"
    );
}

#[test]
fn a_rendered_answer_on_a_working_set_card_opens_in_the_message_dialog() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[1].final_text = "A full answer **that is** the agent's latest.".into();
    harness.state_mut().conversations.seed(id, conversation);
    harness.run_steps(2);
    // View opens it in the message dialog, where Raw shows the source.
    click(&mut harness, "View");
    harness.get_by_label("Full message");
    assert_eq!(
        harness.state().ui_state.raw_message.as_deref(),
        Some("A full answer **that is** the agent's latest.")
    );
    click(&mut harness, "Raw");
    assert_eq!(
        harness.state().ui_state.message_view,
        switchboard::ui::dialogs::MessageView::Raw
    );
    click(&mut harness, "Rendered");
    click(&mut harness, "Close");
    assert!(harness.query_by_label("Full message").is_none());
}

#[test]
fn working_set_cards_show_the_last_exchange_and_send_a_line() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[1].user = "second question, please".into();
    conversation.turns[1].final_text = "A full answer that is the agent's latest.".into();
    harness.state_mut().conversations.seed(id, conversation);
    harness.run_steps(2);
    harness.get_by_label("You: second question, please");
    harness.get_by_label("A full answer that is the agent's latest.");
    // A long answer is cut at the body, not allowed to push the send
    // box and the actions out of the card.
    let card_top = harness.get_by_label("claude-agent").rect().top();
    let field_top = harness.get_by_label("Line to send").rect().top();
    let long = "A long answer that goes on and on. ".repeat(60);
    harness.state_mut().conversations.get_mut(id).unwrap().turns[1].final_text = long;
    harness.run_steps(2);
    let after = harness.get_by_label("Line to send").rect().top();
    assert!(
        (after - field_top).abs() < 0.5,
        "the send box moved: {field_top} -> {after}"
    );
    let card_bottom = card_top + 8.0 * switchboard::ui::working_set::UNIT;
    let open = harness
        .query_all_by_label("Open")
        .map(|n| n.rect())
        .find(|r| r.top() > card_top && r.top() < card_bottom)
        .expect("the card's Open button is inside the card");
    assert!(open.bottom() <= card_bottom, "{open:?} past {card_bottom}");
    harness.state_mut().conversations.get_mut(id).unwrap().turns[1].final_text =
        "A full answer **that is** the agent's latest.".into();
    harness.run_steps(2);
    // The final answer is rendered: the emphasis marks are gone.
    harness.get_by_label_contains("that is");
    assert!(
        harness.query_by_label_contains("**that is**").is_none(),
        "the answer is Markdown, not its source"
    );
    // The one-line box sends on Enter and asks for nothing else.
    harness.get_by_label("Line to send").focus();
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    harness.get_by_label("Line to send").type_text("ls -la");
    harness.step();
    harness.key_press(egui::Key::Enter);
    harness.run_steps(2);
    assert!(
        harness.state().dispatched.iter().any(|a| matches!(
            a,
            AppAction::SendMessage { id: sid, text, from: Composer::Line }
                if *sid == id && text == "ls -la"
        )),
        "{:?}",
        harness.state().dispatched
    );
    // An agent still working shows its activity line, which opens
    // unformatted on click.
    let conversation = harness.state_mut().conversations.get_mut(id).unwrap();
    conversation.turns[1].final_text.clear();
    conversation.turns[1].activity.push(TranscriptActivity {
        kind: ActivityKind::Text,
        line: "Reading the tests".into(),
        at: Some(at(12)),
        error: false,
        detail: None,
        text: None,
    });
    harness.run_steps(2);
    harness
        .get_by_role_and_label(Role::Label, "Reading the tests")
        .click();
    harness.run_steps(2);
    harness.get_by_label("Full message");
}

#[test]
fn a_file_card_previews_the_file_rendered_or_raw() {
    let (mut harness, _) = harness();
    let (_dir, pid, _) = file_project(&mut harness);
    harness.state_mut().core_mut_for_seeding().dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::File(pid, "README.md".into())),
            columns: 30,
        },
        switchboard::core::Clock::at(1),
    );
    let set = first_set(&harness);
    harness.set_size(egui::vec2(1400.0, 900.0));
    showing(&mut harness, View::WorkingSet(set));
    harness.run_steps(2);
    // Rendered: the heading is text without its mark.
    harness.get_by_label("Hello");
    harness.get_by_label("from the readme");
    click(&mut harness, "Raw");
    harness.get_by_label_contains("# Hello");
    harness.get_by_label("Rendered");
    // Raw text wraps by default and can be set to scroll sideways.
    click(&mut harness, "Sideways");
    harness.get_by_label("Wrap");
    click(&mut harness, "Rendered");
    harness.get_by_label("Hello");
}

// ---- the Prompt Box editor -----------------------------------------------

/// The embedded editor's prompt field.
fn prompt_field<'h>(harness: &'h mut Harness<'static, SwitchboardApp>) -> egui_kittest::Node<'h> {
    harness.get_by_role_and_label(Role::MultilineTextInput, "Prompt")
}

#[test]
fn agent_sessions_get_the_prompt_box_and_send_goes_to_the_pane() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    assert!(harness.query_by_label("Message").is_none(), "no plain box");
    harness.get_by_label("Send →");
    harness.get_by_label("Undo");
    harness.get_by_label("Stop agent");
    assert!(
        harness.query_by_label("⚙").is_none(),
        "embedded: no settings gear"
    );
    let field = prompt_field(&mut harness);
    field.focus();
    field.type_text("fix the failing test");
    harness.run_steps(2);
    harness.get_by_label("Send →").click();
    harness.run_steps(3);
    assert!(actions(&harness).contains(&AppAction::SendMessage {
        id,
        text: "fix the failing test".into(),
        from: Composer::Editor,
    }));
    let editor = &harness.state().ui_state.prompt_boxes.editors[&id];
    assert_eq!(
        editor.core().doc().committed(),
        "",
        "cleared after the send"
    );
    // Sending never touched the clipboard: nothing was copied.
    harness.get_by_label("Prompt sent");
}

#[test]
fn a_failed_editor_write_gives_the_prompt_back() {
    let host = FakeHost::default();
    host.state().fail_write = Some("pane is dead".into());
    let (mut harness, ids) = harness_build(FakeOpener::default(), FakeSecrets::default(), host);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    let field = prompt_field(&mut harness);
    field.focus();
    field.type_text("keep this prompt");
    harness.run_steps(2);
    harness.get_by_label("Send →").click();
    harness.run_steps(3);
    harness.state_mut().settle_host();
    harness.run_steps(2);
    let notice = harness.state().core().notice().map(|n| n.text.clone());
    assert!(
        notice
            .as_deref()
            .is_some_and(|n| n.contains("send a message to")),
        "{notice:?}"
    );
    let editor = &harness.state().ui_state.prompt_boxes.editors[&id];
    assert_eq!(editor.core().doc().committed(), "keep this prompt");
    // A known gap: promptbox settles a delivery when the text is queued,
    // so its toast says sent. This fails once a host can settle later.
    assert_eq!(
        editor.core().toast().map(|t| t.text.as_str()),
        Some("Prompt sent")
    );
}

/// Lock `m` on a thread, push `item`, and panic with the guard held.
fn poison_with<T: Send + 'static>(m: &std::sync::Arc<std::sync::Mutex<Vec<T>>>, item: T) {
    let held = std::sync::Arc::clone(m);
    let _ = std::thread::spawn(move || {
        let mut guard = held.lock().unwrap();
        guard.push(item);
        panic!("poison the lock");
    })
    .join();
    assert!(m.is_poisoned());
}

#[test]
fn a_poisoned_outbox_still_sends_and_the_frame_survives() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    let boxes = &harness.state().ui_state.prompt_boxes;
    poison_with(&boxes.outbox, (id, "queued before the panic".to_owned()));
    poison_with(
        &boxes.saved,
        std::env::temp_dir().join("switchboard-poisoned"),
    );
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::SendMessage {
        id,
        text: "queued before the panic".into(),
        from: Composer::Editor,
    }));
    let boxes = &harness.state().ui_state.prompt_boxes;
    assert!(!boxes.outbox.is_poisoned() && !boxes.saved.is_poisoned());
    // The editor's own send goes through the recovered lock too.
    let field = prompt_field(&mut harness);
    field.focus();
    field.type_text("and after it");
    harness.run_steps(2);
    harness.get_by_label("Send →").click();
    harness.run_steps(3);
    assert!(actions(&harness).contains(&AppAction::SendMessage {
        id,
        text: "and after it".into(),
        from: Composer::Editor,
    }));
}

#[test]
fn an_editor_send_leaves_the_card_line_draft() {
    let host = FakeHost::default();
    let (mut harness, ids) =
        harness_build(FakeOpener::default(), FakeSecrets::default(), host.clone());
    let id = seed_claude(&mut harness, &ids);
    harness
        .state_mut()
        .ui_state
        .input_drafts
        .insert(id, "card line".into());
    showing(&mut harness, View::Session(id));
    let field = prompt_field(&mut harness);
    field.focus();
    field.type_text("from the editor");
    harness.run_steps(2);
    harness.get_by_label("Send →").click();
    harness.run_steps(3);
    harness.state_mut().settle_host();
    assert_eq!(written(&host), vec!["from the editor"]);
    assert_eq!(draft(&harness, id).as_deref(), Some("card line"));
}

#[test]
fn a_send_into_a_cold_session_fails_and_keeps_the_prompt() {
    let (mut harness, ids) = harness();
    // codex-agent is seeded without a running pane.
    showing(&mut harness, View::Session(ids.agent));
    let field = prompt_field(&mut harness);
    field.focus();
    field.type_text("hello");
    harness.run_steps(2);
    harness.get_by_label("Send →").click();
    harness.run_steps(3);
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::SendMessage { .. }))
    );
    harness.get_by_label("Send failed: the session is not running. Prompt kept.");
    let editor = &harness.state().ui_state.prompt_boxes.editors[&ids.agent];
    assert_eq!(editor.core().doc().committed(), "hello");
}

#[test]
fn each_session_keeps_its_own_prompt() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(claude));
    let field = prompt_field(&mut harness);
    field.focus();
    field.type_text("for claude");
    harness.run_steps(2);
    showing(&mut harness, View::Session(ids.agent));
    let field = prompt_field(&mut harness);
    field.focus();
    field.type_text("for codex");
    harness.run_steps(2);
    // A card's quick-send line leaves an empty draft behind; it is not
    // the editor's.
    harness
        .state_mut()
        .ui_state
        .input_drafts
        .insert(claude, String::new());
    showing(&mut harness, View::Session(claude));
    let boxes = &harness.state().ui_state.prompt_boxes;
    assert_eq!(
        boxes.editors[&claude].core().doc().committed(),
        "for claude"
    );
    assert_eq!(
        boxes.editors[&ids.agent].core().doc().committed(),
        "for codex"
    );
    // Removing the session drops its editor on the next frame.
    harness
        .state_mut()
        .dispatch(AppAction::RemoveSession(ids.agent));
    harness.run_steps(2);
    assert!(
        !harness
            .state()
            .ui_state
            .prompt_boxes
            .editors
            .contains_key(&ids.agent)
    );
}

#[test]
fn listening_is_bound_to_one_session_and_shown_in_the_rail() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(claude));
    assert!(harness.query_by_label_contains("Listening ·").is_none());
    // The row is there before listening starts, so nothing shifts later.
    let idle = harness.get_by_label("Not listening").rect();
    // No speech model in tests: the demo stands in for the microphone.
    {
        let boxes = &mut harness.state_mut().ui_state.prompt_boxes;
        boxes.bound = Some(claude);
        let started = boxes.voice.start_demo(false);
        boxes.editors.get_mut(&claude).unwrap().apply(started);
    }
    harness.run_steps(2);
    let live = harness
        .get_by_label_contains("Listening · claude-agent")
        .rect();
    assert!(
        (live.top() - idle.top()).abs() < 1.0,
        "the row stays put: idle {idle:?}, live {live:?}"
    );
    assert!(
        harness
            .query_by_label("Settings")
            .is_some_and(|n| n.rect().bottom() <= live.top())
    );
    // Still listening while another view is up, and the rail still says so.
    showing(&mut harness, View::Session(ids.agent));
    harness.get_by_label_contains("Listening · claude-agent");
    harness.get_by_label("Start listening");
    // Stop from the rail ends it wherever we are.
    click(&mut harness, "Stop listening");
    assert!(harness.query_by_label_contains("Listening ·").is_none());
    assert!(
        !harness
            .state()
            .ui_state
            .prompt_boxes
            .voice
            .is_demo_running()
    );
}

#[test]
fn the_cc_button_turns_captions_off_and_the_setting_follows() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    assert!(harness.state().core().settings().voice.captions);
    click(&mut harness, "CC");
    assert!(
        !harness.state().core().settings().voice.captions,
        "written back"
    );
    harness.run_steps(2);
    assert!(
        !harness
            .state()
            .ui_state
            .prompt_boxes
            .voice
            .captions_enabled(),
        "and not overwritten by the next frame"
    );
    click(&mut harness, "CC");
    assert!(harness.state().core().settings().voice.captions);
}

#[test]
fn the_settings_menu_picks_the_screen_for_the_overlays_and_the_editor_follows() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Settings");
    click(&mut harness, "Voice & input");
    harness.get_by_label("Overlays on");
    // Headless there is no screen list, so the choice arrives as a
    // setting; the menu shows an unplugged choice as not connected.
    assert!(
        harness
            .query_all_by_value("Same screen as Switchboard")
            .next()
            .is_some()
    );
    harness
        .state_mut()
        .dispatch(AppAction::SetVoiceSettings(VoiceSettings {
            overlay_screen: "DELL U3415W".into(),
            ..VoiceSettings::default()
        }));
    harness.run_steps(2);
    assert!(
        harness
            .query_all_by_value("DELL U3415W (not connected)")
            .next()
            .is_some()
    );
    let editor = &harness.state().ui_state.prompt_boxes.editors[&id];
    assert_eq!(editor.settings().overlay_screen, "DELL U3415W");
}

#[test]
fn the_id_menu_copies_the_session_id_or_its_transcript_path() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    let handle = harness
        .state()
        .core()
        .session(id)
        .unwrap()
        .resume
        .clone()
        .unwrap();
    // The id is on the clipboard, not on the screen.
    assert!(
        harness
            .query_by_label_contains(&handle.provider_id())
            .is_none()
    );
    click(&mut harness, "More");
    harness.get_by_label("Copy session id").click();
    harness.step();
    let copied = |h: &Harness<'static, SwitchboardApp>, text: String| {
        h.output()
            .platform_output
            .commands
            .iter()
            .any(|c| *c == egui::OutputCommand::CopyText(text.clone()))
    };
    assert!(copied(&harness, handle.provider_id()));
    harness.run_steps(2);
    click(&mut harness, "More");
    harness.get_by_label("Copy transcript path").click();
    harness.step();
    assert!(copied(
        &harness,
        handle.transcript().unwrap().display().to_string()
    ));
}

#[test]
fn pop_out_moves_the_session_page_into_its_own_window() {
    let (mut harness, ids) = harness();
    plain_message_box(&mut harness);
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Board(ids.beta));
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Pop out");
    assert!(actions(&harness).contains(&AppAction::PopOut(id)));
    let app = harness.state();
    assert!(app.core().popped_out(id));
    assert_eq!(
        app.core().view(),
        View::Board(ids.beta),
        "the main window stepped back"
    );
    harness.run_steps(2);
    // Headless egui embeds the window in the main one: the page is
    // there, with Close window in place of Back, and the conversation.
    harness.get_by_label("Close window");
    harness.get_by_label("pong");
    assert!(harness.query_by_label("Pop out").is_none());
    // The main window's page for it only points at the window.
    showing(&mut harness, View::Session(id));
    harness.get_by_label("This session is open in its own window.");
    click(&mut harness, "Close window");
    assert!(actions(&harness).contains(&AppAction::ClosePopout(id)));
    assert!(!harness.state().core().popped_out(id));
    harness.run_steps(2);
    harness.get_by_label("Back");
    assert!(harness.query_by_label("Close window").is_none());
}

#[test]
fn the_main_window_draws_at_the_zoom_saved_for_its_display() {
    let (mut harness, _ids) = harness();
    harness.run_steps(2);
    assert!((harness.ctx.zoom_factor() - 1.0).abs() < f32::EPSILON);
    // The harness lists no displays, so its window is on "main".
    harness
        .state_mut()
        .dispatch(AppAction::SetMonitorZoom("main".into(), 150));
    harness.run_steps(3);
    assert!(
        (harness.ctx.zoom_factor() - 1.5).abs() < f32::EPSILON,
        "zoom follows the setting"
    );
    assert!(
        !harness.ctx.options(|o| o.zoom_with_keyboard),
        "egui's zoom keys are off; the app handles them per window"
    );
}

#[test]
fn the_settings_menu_moves_the_side_panel_to_the_left() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    let right_of = |h: &Harness<'static, SwitchboardApp>| {
        let files = h.get_by_label("Files").rect().left();
        let all = h.get_by_label("All sessions").rect().left();
        files > all
    };
    assert!(
        right_of(&harness),
        "the side starts on the right of the rail"
    );
    click(&mut harness, "Settings");
    click(&mut harness, "Side panel on the left");
    assert!(actions(&harness).contains(&AppAction::SetSideLeft(true)));
    harness.run_steps(2);
    let files = harness.get_by_label("Files").rect();
    let rail = harness.get_by_label("All sessions").rect();
    assert!(files.left() > rail.left(), "still right of the rail");
    let page_x = harness
        .get_by_role_and_label(Role::Button, "Config")
        .rect()
        .left();
    assert!(files.left() < page_x, "and left of the board's content");
}

/// `switchboard-env`'s setup commands are accepted only while the owner
/// has unlocked them here; the button says which way it goes.
#[test]
fn the_settings_menu_unlocks_and_locks_environment_setup() {
    let (mut harness, ids) = harness();
    showing(&mut harness, View::Board(ids.alpha));
    click(&mut harness, "Settings");
    click(&mut harness, "Connections");
    click(&mut harness, "Unlock environment setup (5 min)");
    assert!(actions(&harness).contains(&AppAction::SetEnvSetup { open: true }));
    assert!(harness.state().core().env_setup_until().is_some());
    click(&mut harness, "Lock environment setup");
    assert!(actions(&harness).contains(&AppAction::SetEnvSetup { open: false }));
    assert!(harness.state().core().env_setup_until().is_none());
}

/// The first line of the restart confirmation; its title is no node.
const RESTART_BODY: &str =
    "Every session, shell, command and service Switchboard runs on this Mac ends.";

/// The restart's confirmation says what ends, who waits, and what
/// Dispatch does before anything happens; Cancel does nothing and the
/// button dispatches the restart.
#[test]
fn the_settings_menu_restarts_the_tmux_server_after_saying_what_ends() {
    use switchboard::ports::dispatch::AttemptView;
    let (mut harness, ids) = harness();
    let mut status = dispatch_status();
    status.tickets[1].attempts.push(AttemptView {
        stage: "investigate".into(),
        n: 1,
        kind: "agent".into(),
        state: "running".into(),
        ..AttemptView::default()
    });
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    showing(&mut harness, View::Board(ids.alpha));
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    click(&mut harness, "Restart tmux server…");
    for line in [
        "Every session, shell, command and service Switchboard runs on this Mac ends.",
        "Running now: 1 shell.",
        "Waiting on you",
        "· server",
        "No agent is resumed.",
        "A runner is up that the app's runner service is not running. The restart does not \
         start it again; one in a session here ends with it.",
        "1 open attempt on:",
        "· #9 Roster import",
    ] {
        harness.get_by_label(line);
    }
    click(&mut harness, "Cancel");
    assert!(harness.query_by_label(RESTART_BODY).is_none());
    assert!(!actions(&harness).contains(&AppAction::RestartHost));
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    click(&mut harness, "Restart tmux server…");
    click(&mut harness, "Restart tmux server");
    assert!(actions(&harness).contains(&AppAction::RestartHost));
    assert!(harness.query_by_label(RESTART_BODY).is_none());
}

#[test]
fn the_settings_menu_turns_the_prompt_box_off_and_on() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Settings");
    click(&mut harness, "Voice & input");
    click(&mut harness, "Prompt Box editor for agent sessions");
    assert!(actions(&harness).contains(&AppAction::SetPromptBox(false)));
    harness.get_by_label("Message");
    assert!(harness.query_by_label("Send →").is_none());
}

// --- plan review

/// A converged one-round review on beta, driven by the seeded Claude
/// session, with its reviewer and planner records.
fn seed_review(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
    source: RecordId,
) -> WorkflowId {
    let reviewer = record(
        ids.beta,
        "plan review",
        SessionKind::Agent(AgentKind::Codex),
        2,
    );
    let mut planner = record(
        ids.beta,
        "claude-agent planner",
        SessionKind::Agent(AgentKind::ClaudeCode),
        3,
    );
    planner.resume = Some(ResumeHandle::ClaudeCode {
        session_id: uuid::Uuid::new_v4(),
        transcript: Some(PathBuf::from("/nowhere/y.jsonl")),
    });
    let (feedback, response) = round_paths(Path::new("/nowhere/docs/plan.md"), 1);
    let run = WorkflowRun {
        id: WorkflowId::new(),
        project: ids.beta,
        definition: BUILTIN_WORKFLOW.into(),
        source,
        plan: PathBuf::from("/nowhere/docs/plan.md"),
        planner: Some(planner.id),
        reviewer: reviewer.id,
        rounds: vec![Round {
            n: 1,
            feedback,
            response,
            verdict: Some(Verdict::Nothing),
            user_feedback: None,
            responded: false,
            snapshot: false,
            feedback_asked: None,
            response_asked: None,
            objection: false,
        }],
        state: RunState::Converged,
        cap: 4,
        cleaned: false,
        created: at(200),
        updated: at(200),
        op: None,
        dispatch_role: None,
        owner_notes: None,
    };
    let id = run.id;
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    let beta = workspaces
        .iter_mut()
        .find(|w| w.project.id == ids.beta)
        .unwrap();
    beta.sessions.push(reviewer);
    beta.sessions.push(planner);
    beta.workflows.push(run);
    core.seed(workspaces, vec![]);
    id
}

#[test]
fn review_plan_starts_from_the_session_header_with_a_file_the_session_wrote() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[1].activity.push(TranscriptActivity {
        kind: ActivityKind::Tool,
        line: "Write docs/plan.md".into(),
        at: None,
        error: false,
        detail: Some(ToolDetail {
            name: "Write".into(),
            // A long `content` sorts before `file_path` in the printed
            // input and is cut at the cap; `path` was read before that.
            input: "{\n  \"content\": \"# Plan…\"".into(),
            result: "ok".into(),
            path: Some(PathBuf::from("/nowhere/docs/plan.md")),
        }),
        text: None,
    });
    harness.state_mut().conversations.seed(id, conversation);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Review plan");
    harness.get_by_label("Review a plan");
    // The session's cwd is /tmp/proj, so the path shows in full.
    click(&mut harness, "/nowhere/docs/plan.md");
    click(&mut harness, "Start review");
    assert!(actions(&harness).contains(&AppAction::StartWorkflow {
        source: id,
        plan: PathBuf::from("/nowhere/docs/plan.md"),
        definition: BUILTIN_WORKFLOW.into(),
    }));
    let core = harness.state().core();
    let run = core.workflows().next().expect("a run");
    assert_eq!(run.source, id);
    assert_eq!(core.view(), View::Workflow(run.id));
    assert!(core.session(run.reviewer).unwrap().name.ends_with("review"));
    harness.get_by_label("PLAN REVIEW");
    harness.get_by_label("Round 1");
}

/// A session transcript that wrote `count` plans, `plan-0.md` first, so
/// the highest number is the newest.
fn seed_written_plans(harness: &mut Harness<'static, SwitchboardApp>, id: RecordId, count: usize) {
    let mut conversation = two_turns();
    for n in 0..count {
        conversation.turns[1].activity.push(TranscriptActivity {
            kind: ActivityKind::Tool,
            line: format!("Write docs/plan-{n}.md"),
            at: None,
            error: false,
            detail: Some(ToolDetail {
                name: "Write".into(),
                input: "{\n  \"content\": \"# Plan…\"".into(),
                result: "ok".into(),
                path: Some(PathBuf::from(format!("/nowhere/docs/plan-{n}.md"))),
            }),
            text: None,
        });
    }
    harness.state_mut().conversations.seed(id, conversation);
}

/// The review dialog, opened in a 600 px window on a session that wrote
/// thirty plans.
fn review_dialog_on_a_long_session() -> (Harness<'static, SwitchboardApp>, RecordId) {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_written_plans(&mut harness, id, 30);
    harness.set_size(egui::vec2(1200.0, 600.0));
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Review plan");
    (harness, id)
}

#[test]
fn the_review_plan_dialog_keeps_its_buttons_on_screen_in_a_long_session() {
    let (mut harness, id) = review_dialog_on_a_long_session();
    for label in ["Start review", "Cancel"] {
        let bottom = harness.get_by_label(label).rect().bottom();
        assert!(
            bottom <= 600.0,
            "{label} ends at {bottom}, below the window"
        );
    }
    click(&mut harness, "Start review");
    assert!(actions(&harness).contains(&AppAction::StartWorkflow {
        source: id,
        plan: PathBuf::from("/nowhere/docs/plan-29.md"),
        definition: BUILTIN_WORKFLOW.into(),
    }));
}

/// The Review plan dialog on a session with `definitions` installed,
/// in a 1200×900 window.
fn review_dialog_with(definitions: &[String]) -> Harness<'static, SwitchboardApp> {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    seed_written_plans(&mut harness, id, 30);
    let defs = definitions
        .iter()
        .map(|name| WorkflowDefinition {
            name: name.clone(),
            ..WorkflowDefinition::default()
        })
        .collect();
    harness.state_mut().core_mut_for_seeding().dispatch(
        AppAction::SetWorkflowDefinitions(defs),
        switchboard::core::Clock::at(0),
    );
    harness.set_size(egui::vec2(1200.0, 900.0));
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Review plan");
    harness
}

#[test]
fn the_review_plan_dialog_hides_dispatch_definitions_and_keeps_its_height() {
    let plain = review_dialog_with(&[]);
    let unseeded = plain.get_by_label("Start review").rect();
    drop(plain);
    let many: Vec<String> = (0..100)
        .map(|i| format!("Dispatch: reviewer@{i}"))
        .collect();
    let harness = review_dialog_with(&many);
    for label in ["Start review", "Cancel"] {
        let bottom = harness.get_by_label(label).rect().bottom();
        assert!(
            bottom <= 900.0,
            "{label} ends at {bottom}, below the window"
        );
    }
    assert_eq!(harness.get_by_label("Start review").rect(), unseeded);
    assert!(harness.query_by_label("Dispatch: reviewer@0").is_none());
}

#[test]
fn the_review_plan_dialog_offers_many_owner_definitions_as_a_menu() {
    let seven: Vec<String> = (0..7).map(|i| format!("Mine {i}")).collect();
    let harness = review_dialog_with(&seven);
    harness.get_by_role_and_label(Role::ComboBox, "Definition");
    assert!(
        harness
            .query_by_role_and_label(Role::RadioButton, "Mine 0")
            .is_none()
    );
    drop(harness);
    let two: Vec<String> = (0..2).map(|i| format!("Mine {i}")).collect();
    let harness = review_dialog_with(&two);
    assert!(
        harness
            .query_by_role_and_label(Role::ComboBox, "Definition")
            .is_none()
    );
    harness.get_by_role_and_label(Role::RadioButton, "Mine 0");
    harness.get_by_role_and_label(Role::RadioButton, BUILTIN_WORKFLOW);
}

#[test]
fn the_review_plan_dialog_offers_only_the_newest_eight_files() {
    let (harness, _) = review_dialog_on_a_long_session();
    // Rows scrolled out of view stay in the tree, so this is the cap.
    harness.get_by_label("/nowhere/docs/plan-22.md");
    assert!(harness.query_by_label("/nowhere/docs/plan-21.md").is_none());
}

/// The review's own feedback is refused while the tmux server
/// restarts, so Send is off and the draft stays.
#[test]
fn review_feedback_is_kept_while_the_tmux_server_restarts() {
    let (mut harness, ids) = harness();
    let source = seed_claude(&mut harness, &ids);
    let run = seed_review(&mut harness, &ids, source);
    showing(&mut harness, View::Workflow(run));
    type_into(&mut harness, "Your feedback", "Split step 3");
    hold_restarting(&mut harness);
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Send my feedback");
    assert!(actions(&harness).is_empty(), "{:?}", actions(&harness));
    assert_eq!(
        harness.state().ui_state.review_views[&run].note,
        "Split step 3"
    );
}

#[test]
fn the_review_page_lists_rounds_and_its_controls_dispatch() {
    let (mut harness, ids) = harness();
    let source = seed_claude(&mut harness, &ids);
    let run = seed_review(&mut harness, &ids, source);
    showing(&mut harness, View::Workflow(run));
    harness.get_by_label("Round 1");
    harness.get_by_label("nothing further");
    harness.get_by_label("converged");
    // The user's own feedback becomes a round for the planner.
    type_into(&mut harness, "Your feedback", "Split step 3");
    click(&mut harness, "Send my feedback");
    assert!(actions(&harness).contains(&AppAction::UserFeedback {
        run,
        text: "Split step 3".into(),
    }));
    assert_eq!(
        harness.state().core().workflow(run).unwrap().state,
        RunState::AwaitingResponse
    );
    harness.get_by_label("Round 2");
    click(&mut harness, "Pause");
    assert!(actions(&harness).contains(&AppAction::PauseWorkflow(run)));
    click(&mut harness, "Finalize");
    assert!(actions(&harness).contains(&AppAction::FinalizeWorkflow(run)));
    assert_eq!(
        harness.state().core().workflow(run).unwrap().state,
        RunState::Finalized
    );
    click(&mut harness, "Hand off");
    click(&mut harness, "As is");
    assert!(actions(&harness).contains(&AppAction::HandOffWorkflow {
        run,
        mode: HandoffMode::AsIs,
    }));
    assert_eq!(harness.state().core().view(), View::Session(source));
    // The board lists the review.
    showing(&mut harness, View::Board(ids.beta));
    harness.get_by_label("Review: plan.md");
}

/// The note sits above the columns, so a short window with a long plan
/// still shows its button; Cmd+Enter sends, but never a blank box.
#[test]
fn the_review_note_stays_on_screen_and_cmd_enter_sends_it() {
    let (mut harness, ids) = harness_sized(
        fake_services(
            FakeOpener::default(),
            FakeSecrets::default(),
            FakeHost::default(),
        ),
        egui::vec2(1000.0, 420.0),
    );
    let source = seed_claude(&mut harness, &ids);
    let run = seed_review(&mut harness, &ids, source);
    let dir = tempfile::tempdir().unwrap();
    let plan = dir.path().join("plan.md");
    let body = "Step.\n\n".repeat(200);
    std::fs::write(&plan, body).unwrap();
    {
        let core = harness.state_mut().core_mut_for_seeding();
        let mut workspaces = core.workspaces().to_vec();
        let beta = workspaces
            .iter_mut()
            .find(|w| w.project.id == ids.beta)
            .unwrap();
        let wf = beta.workflows.iter_mut().find(|w| w.id == run).unwrap();
        wf.plan = plan;
        core.seed(workspaces, vec![]);
    }
    showing(&mut harness, View::Workflow(run));
    let button = harness.get_by_label("Send my feedback").rect();
    assert!(
        button.min.y >= 0.0 && button.max.y <= 420.0,
        "the button is on screen: {button:?}"
    );
    let sent = |h: &Harness<'static, SwitchboardApp>| {
        actions(h)
            .into_iter()
            .filter(|a| matches!(a, AppAction::UserFeedback { .. }))
            .collect::<Vec<_>>()
    };
    harness.get_by_label("Your feedback").focus();
    harness.run_steps(2);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    harness.run_steps(2);
    assert!(sent(&harness).is_empty(), "a blank box sends nothing");
    type_into(&mut harness, "Your feedback", "Split step 3");
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    harness.run_steps(2);
    assert_eq!(
        sent(&harness),
        vec![AppAction::UserFeedback {
            run,
            text: "Split step 3".into(),
        }]
    );
}

#[test]
fn a_failed_review_offers_continue() {
    let (mut harness, ids) = harness();
    let source = seed_claude(&mut harness, &ids);
    let run = seed_review(&mut harness, &ids, source);
    {
        let core = harness.state_mut().core_mut_for_seeding();
        let mut workspaces = core.workspaces().to_vec();
        let beta = workspaces
            .iter_mut()
            .find(|w| w.project.id == ids.beta)
            .unwrap();
        let wf = beta.workflows.iter_mut().find(|w| w.id == run).unwrap();
        wf.state =
            RunState::Failed("plan review stopped without writing plan.feedback-1.md".into());
        wf.rounds[0].verdict = None;
        core.seed(workspaces, vec![]);
    }
    showing(&mut harness, View::Workflow(run));
    harness.get_by_label("failed: plan review stopped without writing plan.feedback-1.md");
    harness.get_by_label("Finalize");
    click(&mut harness, "Continue");
    assert!(actions(&harness).contains(&AppAction::ContinueWorkflow(run)));
}

#[test]
fn a_round_in_progress_shows_the_working_agents_terminal_and_opens_its_session() {
    let (mut harness, ids) = harness();
    let source = seed_claude(&mut harness, &ids);
    let run = seed_review(&mut harness, &ids, source);
    // Back to the first round in progress: the reviewer is at work.
    let (reviewer, planner) = {
        let core = harness.state_mut().core_mut_for_seeding();
        let mut workspaces = core.workspaces().to_vec();
        let beta = workspaces
            .iter_mut()
            .find(|w| w.project.id == ids.beta)
            .unwrap();
        let wf = beta.workflows.iter_mut().find(|w| w.id == run).unwrap();
        wf.state = RunState::AwaitingFeedback;
        wf.rounds[0].verdict = None;
        let pair = (wf.reviewer, wf.planner.unwrap());
        core.seed(workspaces, vec![]);
        pair
    };
    showing(&mut harness, View::Workflow(run));
    harness.get_by_label("reviewing ↗");
    harness.get_by_label("plan review at work");
    // Terminals are off in the harness; the pane says so in their place.
    harness.get_by_label("Embedded terminal disabled.");
    click(&mut harness, "Open session");
    assert!(actions(&harness).contains(&AppAction::ShowSession(reviewer)));
    assert_eq!(harness.state().core().view(), View::Session(reviewer));
    // The planner's turn shows the planner instead, in the Response pane.
    {
        let core = harness.state_mut().core_mut_for_seeding();
        let mut workspaces = core.workspaces().to_vec();
        let beta = workspaces
            .iter_mut()
            .find(|w| w.project.id == ids.beta)
            .unwrap();
        let wf = beta.workflows.iter_mut().find(|w| w.id == run).unwrap();
        wf.state = RunState::AwaitingResponse;
        wf.rounds[0].verdict = Some(Verdict::Changes);
        core.seed(workspaces, vec![]);
    }
    showing(&mut harness, View::Workflow(run));
    click(&mut harness, "answering ↗");
    assert!(actions(&harness).contains(&AppAction::ShowSession(planner)));
}

#[test]
fn cleaning_up_asks_first_and_lists_the_files() {
    let (mut harness, ids) = harness();
    let source = seed_claude(&mut harness, &ids);
    let run = seed_review(&mut harness, &ids, source);
    showing(&mut harness, View::Workflow(run));
    click(&mut harness, "Clean up");
    harness.get_by_label("Delete the round files");
    harness.get_by_label("/nowhere/docs/plan.feedback-1.md");
    click(&mut harness, "Delete files");
    assert!(actions(&harness).contains(&AppAction::CleanUpWorkflow(run)));
    assert!(harness.state().core().workflow(run).unwrap().cleaned);
}

#[test]
fn a_press_on_a_working_set_card_selects_it_for_the_controller() {
    let (mut harness, ids) = harness();
    let (id, shell) = working_set_of_two(&mut harness, &ids);
    let set = first_set(&harness);
    assert_eq!(
        harness.state().core().active_card(set),
        Some(PinTarget::Session(id)),
        "the top-left card to begin with"
    );
    // Press on the shell card's title: the title's own click still
    // happens (it opens the session), and the card is selected.
    click(&mut harness, "build");
    let core = harness.state().core();
    assert_eq!(core.active_card(set), Some(PinTarget::Session(shell)));
    assert!(actions(&harness).iter().any(|a| matches!(
        a,
        AppAction::ActivateCard { set: s, target: PinTarget::Session(t) } if *s == set && *t == shell
    )));
    assert_eq!(core.view(), View::Session(shell));
}

#[test]
fn working_set_keys_move_the_selection_and_step_into_a_card() {
    let (mut harness, ids) = harness();
    let (id, shell) = working_set_of_two(&mut harness, &ids);
    let set = first_set(&harness);
    harness.key_press(egui::Key::L);
    harness.run_steps(2);
    assert_eq!(
        harness.state().core().active_card(set),
        Some(PinTarget::Session(shell))
    );
    harness.key_press(egui::Key::H);
    harness.run_steps(2);
    assert_eq!(
        harness.state().core().active_card(set),
        Some(PinTarget::Session(id))
    );
    // i puts the cursor in the selected card's field; the keys are
    // typing now, so l no longer moves; Esc gives the keys back.
    harness.key_press(egui::Key::I);
    harness.run_steps(2);
    let field = working_set::send_field_id(id);
    assert_eq!(harness.ctx.memory(egui::Memory::focused), Some(field));
    harness.key_press(egui::Key::L);
    harness.run_steps(2);
    assert_eq!(
        harness.state().core().active_card(set),
        Some(PinTarget::Session(id))
    );
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert_eq!(harness.ctx.memory(egui::Memory::focused), None);
    assert_eq!(
        harness.state().core().view(),
        View::WorkingSet(set),
        "that Escape left the field; it was not Back"
    );
    assert!(!actions(&harness).contains(&AppAction::Back));
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(
        actions(&harness).contains(&AppAction::Back),
        "the next Escape is Back"
    );
    showing(&mut harness, View::WorkingSet(set));
    harness.key_press(egui::Key::O);
    harness.run_steps(2);
    assert_eq!(harness.state().core().view(), View::Session(id));
}

fn controller(harness: &mut Harness<'static, SwitchboardApp>, lines: &[&str]) {
    for line in lines {
        let event = switchboard::ports::controller::ControllerEvent::parse(line).unwrap();
        harness.state_mut().dispatch(AppAction::Controller(event));
    }
    harness.run_steps(2);
}

#[test]
fn the_radial_menus_view_opens_the_message_dialog() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    let mut conversation = two_turns();
    conversation.turns[1].final_text = "The latest answer.".into();
    harness.state_mut().conversations.seed(id, conversation);
    // While Z is held the menu is on the card; letting go on View asks
    // the UI for the answer, which opens the message dialog.
    controller(&mut harness, &["Z1", "SU"]);
    assert_eq!(
        harness.state().core().radial_menu().map(|m| m.target),
        Some(id)
    );
    controller(&mut harness, &["Z0"]);
    harness.get_by_label("Full message");
    assert_eq!(
        harness.state().ui_state.raw_message.as_deref(),
        Some("The latest answer.")
    );
    click(&mut harness, "Close");
}

#[test]
fn the_radial_menus_terminal_opens_the_pane_dialog() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    harness
        .state_mut()
        .ui_state
        .snapshots
        .insert(id, "$ cargo test\nok\n".into());
    // Presses in one test are closer than a double press, so each
    // test presses Z once.
    controller(&mut harness, &["Z1", "SL", "Z0"]);
    assert_eq!(harness.state().ui_state.pane_dialog, Some(id));
    assert!(
        harness
            .query_all_by_value("$ cargo test\nok")
            .next()
            .is_some()
    );
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(harness.state().ui_state.pane_dialog.is_none());
}

#[test]
fn the_controllers_escape_closes_the_dialog_and_leaves_the_field() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    harness.state_mut().ui_state.pane_dialog = Some(id);
    harness.run_steps(2);
    harness
        .state_mut()
        .ui_state
        .requests
        .push(switchboard::core::UiRequest::Escape);
    harness.run_steps(2);
    assert!(harness.state().ui_state.pane_dialog.is_none());
    harness.key_press(egui::Key::I);
    harness.run_steps(2);
    assert!(harness.ctx.memory(egui::Memory::focused).is_some());
    harness
        .state_mut()
        .ui_state
        .requests
        .push(switchboard::core::UiRequest::Escape);
    harness.run_steps(2);
    assert_eq!(harness.ctx.memory(egui::Memory::focused), None);
}

#[test]
fn preview_while_listening_is_a_setting_that_reaches_the_editor() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    showing(&mut harness, View::Session(id));
    click(&mut harness, "Settings");
    click(&mut harness, "Voice & input");
    click(&mut harness, "Preview while listening");
    assert!(harness.state().core().settings().voice.auto_preview);
    harness.run_steps(2);
    let editor = &harness.state().ui_state.prompt_boxes.editors[&id];
    assert!(editor.settings().auto_preview);
}

#[test]
fn an_editor_made_from_a_cards_microphone_can_send_into_its_running_pane() {
    let (mut harness, ids) = harness();
    let (id, _) = working_set_of_two(&mut harness, &ids);
    harness.run_steps(2);
    click(&mut harness, "Listen here");
    // The session page was never shown, so nothing but the pump could
    // have told the editor's sink that the pane runs.
    {
        let editor = harness
            .state_mut()
            .ui_state
            .prompt_boxes
            .editors
            .get_mut(&id)
            .expect("its editor was made");
        editor.set_text("hello from the card");
        editor.dispatch(promptbox::core::AppAction::SendPrompt);
    }
    harness.run_steps(3);
    assert!(actions(&harness).iter().any(|a| matches!(
        a,
        AppAction::SendMessage { id: i, text, from: Composer::Editor }
            if *i == id && text == "hello from the card"
    )));
    assert!(
        harness
            .query_by_label("Send failed: the session is not running. Prompt kept.")
            .is_none()
    );
}

#[test]
fn a_flick_left_steps_back_through_the_users_messages_and_right_forward() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    showing(&mut harness, View::Session(id));
    let cursor = |h: &Harness<'static, SwitchboardApp>| h.state().ui_state.turn_cursor;
    assert_eq!(cursor(&harness), None);
    controller(&mut harness, &["SL", "S0"]);
    assert_eq!(
        cursor(&harness),
        Some((id, 1)),
        "from the end to the latest message"
    );
    controller(&mut harness, &["SL", "S0"]);
    assert_eq!(cursor(&harness), Some((id, 0)));
    controller(&mut harness, &["SL", "S0"]);
    assert_eq!(
        cursor(&harness),
        Some((id, 0)),
        "no further back than the first"
    );
    controller(&mut harness, &["SR", "S0", "SR", "S0", "SR", "S0"]);
    assert_eq!(cursor(&harness), Some((id, 2)), "past the last is the end");
    assert!(
        harness.state().ui_state.jump_to_turn.is_none(),
        "the draw took the jump"
    );
}

/// Two Dispatch projects, one with a pending lanes decision that takes
/// several lanes, the other held by its one slot.
fn dispatch_status() -> switchboard::ports::dispatch::Status {
    use switchboard::ports::dispatch::{BuildId, DecisionView, ProjectView, Status, TicketView};
    Status {
        data_dir: "/dispatch".into(),
        worktrees: "/wt".into(),
        projects: vec![
            ProjectView {
                name: "Orchard".into(),
                queue: vec!["t1".into()],
                slots: 2,
                waiting_on_me: 2,
                running: 2,
                waiting_outside: 0,
                pending: 1,
                min_free_gb: 0,
                free_gb: None,
                supervisor: None,
            },
            ProjectView {
                name: "PTA".into(),
                queue: vec!["t2".into()],
                slots: 1,
                waiting_on_me: 2,
                running: 0,
                waiting_outside: 0,
                pending: 0,
                min_free_gb: 0,
                free_gb: None,
                supervisor: None,
            },
        ],
        tickets: vec![
            TicketView {
                id: "t1".into(),
                project: "Orchard".into(),
                number: Some(104),
                title: "One file per entry".into(),
                state: "active".into(),
                stages: vec!["investigate".into(), "lanes".into()],
                stage: 1,
                decisions: vec![DecisionView {
                    id: "d1".into(),
                    ticket: "t1".into(),
                    stage: "lanes".into(),
                    name: "lanes".into(),
                    question: "Which lanes does #104 need?".into(),
                    options: vec!["backend".into(), "frontend".into()],
                    recommendation: Some("frontend".into()),
                    multiple: true,
                    state: "pending".into(),
                    ..DecisionView::default()
                }],
                ..TicketView::default()
            },
            TicketView {
                id: "t2".into(),
                project: "PTA".into(),
                number: Some(9),
                title: "Roster import".into(),
                state: "active".into(),
                stages: vec!["investigate".into()],
                ..TicketView::default()
            },
        ],
        runner: BuildId {
            version: env!("CARGO_PKG_VERSION").into(),
            ..BuildId::default()
        },
    }
}

/// The supervisor's controls stay above a long queue.
#[test]
fn dispatch_page_keeps_the_supervisor_above_a_long_queue() {
    let (mut harness, id) = supervised_page(|_| {});
    let mut status = dispatch_status();
    status.projects[0].supervisor = Some(switchboard::ports::dispatch::SupervisorView {
        session: Some(id.0.to_string()),
        created_ms: 1,
        ..Default::default()
    });
    let one = status.tickets[1].clone();
    status.tickets.extend((0..40).map(|n| {
        let mut t = one.clone();
        t.id = format!("many{n}");
        t
    }));
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.run_steps(2);
    let controls = harness.get_by_label("Open supervisor").rect();
    let first = harness
        .query_all_by_label("#9 Roster import")
        .map(|n| n.rect().top())
        .fold(f32::INFINITY, f32::min);
    assert!(first.is_finite(), "the queue is drawn");
    assert!(controls.bottom() <= first, "{controls:?} is above {first}");
}

/// A project's line has both numbers: its slots, and the tickets at
/// stages that hold none. A ticket waiting for a slot says so.
#[test]
fn dispatch_page_shows_the_slots_and_the_tickets_outside_the_limit() {
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    status.projects[0].waiting_outside = 3;
    status.tickets[1].slot_wait = Some("answered, waiting for a slot".into());
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    harness.run_steps(2);
    harness.get_by_label(
        "2 of 2 slots in use, 3 waiting outside the limit · 1 of 2 decisions waiting",
    );
    harness.get_by_label("0 of 1 slots in use · 0 of 2 decisions waiting");
    harness.get_by_label("answered, waiting for a slot");
}

/// The ticket table: one row per ticket with the title as its link,
/// state chips and a word filter that narrow it, a header that sorts,
/// and a parked row's Resume that is one action.
#[test]
fn dispatch_table_filters_sorts_and_resumes() {
    use switchboard::core::{TicketOnly, TicketSort};
    use switchboard::ports::dispatch::TicketView;
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    status.tickets.push(TicketView {
        id: "t3".into(),
        project: "PTA".into(),
        number: Some(12),
        title: "Night sync".into(),
        state: "parked".into(),
        reason: Some("by hand".into()),
        stages: vec!["investigate".into()],
        ..TicketView::default()
    });
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    // A title may also be on a decision card, so presence is counted.
    let shown = |h: &Harness<'static, SwitchboardApp>, label: &str| -> bool {
        h.query_all_by_label(label).next().is_some()
    };
    assert!(shown(&harness, "#104 One file per entry"));
    assert!(shown(&harness, "#9 Roster import"));
    assert!(shown(&harness, "#12 Night sync"));
    harness.get_by_label("parked: by hand");
    // The table's auto-sized columns settle over a sizing pass, during
    // which nothing is clickable.
    harness.run_steps(2);
    click(&mut harness, "Resume");
    assert!(actions(&harness).contains(&AppAction::DispatchResume("t3".into())));
    click(&mut harness, "Parked");
    assert!(!shown(&harness, "#9 Roster import"));
    assert!(shown(&harness, "#12 Night sync"));
    assert_eq!(
        harness.state().ui_state.dispatch_listing.only,
        TicketOnly::Parked
    );
    click(&mut harness, "Any state");
    assert!(shown(&harness, "#9 Roster import"));
    click(&mut harness, "Ticket");
    let listing = &harness.state().ui_state.dispatch_listing;
    assert_eq!(listing.sort, TicketSort::Source);
    assert!(listing.ascending);
    click(&mut harness, "Ticket ▲");
    assert!(!harness.state().ui_state.dispatch_listing.ascending);
    type_into(&mut harness, "Filter", "roster");
    assert!(shown(&harness, "#9 Roster import"));
    assert!(!shown(&harness, "#12 Night sync"));
    click(&mut harness, "Clear");
    assert!(shown(&harness, "#12 Night sync"));
}

/// The overview's runner toggle: Start with no runner, Stop once the
/// app's runner pane runs and answers.
#[test]
fn dispatch_runner_toggle_starts_and_stops() {
    let (mut harness, _) = harness();
    harness.state_mut().dispatch(AppAction::DispatchConfigured {
        command: "/opt/sb/dispatch".into(),
        data_dir: "/dispatch".into(),
        switchboard_data_dir: "/sb".into(),
    });
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    harness.get_by_label("runner stopped");
    click(&mut harness, "▶ Start");
    assert!(actions(&harness).contains(&AppAction::DispatchRunnerStart));
    let runner = harness.state().core().runner().expect("a runner was made");
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![HostStatus {
            id: HostId(runner.host_name()),
            liveness: Liveness::Running {
                pid: 77,
                command: "dispatch".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]));
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(dispatch_status())));
    harness.run_steps(2);
    let up = harness
        .query_all_by_label_contains("runner up")
        .next()
        .is_some();
    assert!(up, "the row says the runner is up");
    click(&mut harness, "Stop");
    assert!(actions(&harness).contains(&AppAction::DispatchRunnerStop));
    assert!(!harness.state().core().is_running(runner));
}

/// A runner older than the app, held from its automatic restart by an
/// open attempt: the row says so and offers Restart, which a working
/// gate disables. A runner on this build shows neither.
#[test]
fn an_older_runner_is_named_on_its_row_with_a_restart() {
    use switchboard::ports::dispatch::{AttemptView, BuildId};
    let up_with = |harness: &mut Harness<'static, SwitchboardApp>, status| {
        harness.state_mut().dispatch(AppAction::DispatchConfigured {
            command: "/opt/sb/dispatch".into(),
            data_dir: "/dispatch".into(),
            switchboard_data_dir: "/sb".into(),
        });
        harness.run_steps(2);
        click(harness, "Dispatch");
        click(harness, "▶ Start");
        let runner = harness.state().core().runner().expect("a runner was made");
        harness
            .state_mut()
            .dispatch(AppAction::HostListed(vec![HostStatus {
                id: HostId(runner.host_name()),
                liveness: Liveness::Running {
                    pid: 77,
                    command: "dispatch".into(),
                },
                cwd: None,
                last_activity: None,
                title: None,
            }]));
        harness
            .state_mut()
            .dispatch(AppAction::DispatchStatus(Some(status)));
        harness.state_mut().dispatched.clear();
        harness.run_steps(2);
    };
    let with_open = |kind: &str, stage: &str| {
        let mut st = dispatch_status();
        st.runner = BuildId {
            version: "0.0.1".into(),
            ..BuildId::default()
        };
        st.tickets[0].attempts.push(AttemptView {
            stage: stage.into(),
            n: 1,
            kind: kind.into(),
            state: "running".into(),
            ..AttemptView::default()
        });
        st
    };

    let (mut h, _) = harness();
    up_with(&mut h, dispatch_status());
    assert!(
        h.query_all_by_label_contains("older build")
            .next()
            .is_none()
    );
    assert!(h.query_by_label("Restart").is_none());

    let (mut h, _) = harness();
    up_with(&mut h, with_open("agent", "investigate"));
    assert!(
        h.query_all_by_label_contains("older build")
            .next()
            .is_some()
    );
    assert!(!h.get_by_label("Restart").accesskit_node().is_disabled());
    click(&mut h, "Restart");
    assert!(actions(&h).contains(&AppAction::DispatchRunnerRestart));

    let (mut h, _) = harness();
    up_with(&mut h, with_open("gate-only", "investigate"));
    assert!(h.get_by_label("Restart").accesskit_node().is_disabled());
}

/// A ticket's page with `edit` applied to Orchard's ticket first.
fn ticket_page(
    edit: impl FnOnce(&mut switchboard::ports::dispatch::TicketView),
) -> Harness<'static, SwitchboardApp> {
    ticket_page_on(FakeDispatch::default(), Changes::default(), edit)
}

/// `ticket_page_built` in the default 1200×900 window.
fn ticket_page_on(
    dispatch: FakeDispatch,
    changes: Changes,
    edit: impl FnOnce(&mut switchboard::ports::dispatch::TicketView),
) -> Harness<'static, SwitchboardApp> {
    ticket_page_built(
        dispatch,
        FakeChanges {
            changes,
            ..FakeChanges::default()
        },
        egui::vec2(1200.0, 900.0),
        edit,
    )
}

/// `ticket_page` in a window of `size`.
fn ticket_page_sized(
    size: egui::Vec2,
    edit: impl FnOnce(&mut switchboard::ports::dispatch::TicketView),
) -> Harness<'static, SwitchboardApp> {
    ticket_page_built(FakeDispatch::default(), FakeChanges::default(), size, edit)
}

/// `ticket_page` against a runner that answers with the same status,
/// with `dispatch`'s events and paths, and a branch with `changes`, in a
/// window of `size`. The page's first reads and their replies are
/// cleared before a test looks; it asks again only when the ticket's
/// `updated_ms` changes.
fn ticket_page_built(
    mut dispatch: FakeDispatch,
    changes: FakeChanges,
    size: egui::Vec2,
    edit: impl FnOnce(&mut switchboard::ports::dispatch::TicketView),
) -> Harness<'static, SwitchboardApp> {
    let mut status = dispatch_status();
    status.tickets[0].decisions.clear();
    status.tickets[0].tree = Some("/wt/t1".into());
    edit(&mut status.tickets[0]);
    dispatch.status = Some(status.clone());
    let services = Services {
        dispatch: Some(Box::new(dispatch)),
        changes: Arc::new(changes),
        working: Arc::new(switchboard::adapters::fakes::FakeWorking::default()),
        ..fake_services(
            FakeOpener::default(),
            FakeSecrets::default(),
            FakeHost::default(),
        )
    };
    let (mut harness, _) = harness_sized(services, size);
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    harness
}

/// The Dispatch page with a supervisor session `edit`ed into beta's
/// project: Orchard has a `[supervisor]` table whose session is that
/// record, PTA has none.
fn supervised_page(
    edit: impl FnOnce(&mut SessionRecord),
) -> (Harness<'static, SwitchboardApp>, RecordId) {
    let (mut harness, ids) = harness();
    let mut sup = record(
        ids.beta,
        "Supervisor · Orchard",
        SessionKind::Agent(AgentKind::ClaudeCode),
        1,
    );
    sup.resume = Some(ResumeHandle::ClaudeCode {
        session_id: uuid::Uuid::nil(),
        transcript: Some(PathBuf::from("/nowhere/x.jsonl")),
    });
    edit(&mut sup);
    let id = sup.id;
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    workspaces
        .iter_mut()
        .find(|w| w.project.id == ids.beta)
        .unwrap()
        .sessions
        .push(sup);
    core.seed(workspaces, vec![]);
    let mut status = dispatch_status();
    status.projects[0].supervisor = Some(switchboard::ports::dispatch::SupervisorView {
        session: Some(id.0.to_string()),
        created_ms: 1,
        ..Default::default()
    });
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.state_mut().dispatch(AppAction::ShowDispatch);
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    (harness, id)
}

/// One chip, on the project with the table: it says what the session
/// is doing, opens it, resumes it, and starts a new one only after a
/// confirmation, since that kills the current one.
#[test]
fn the_supervisor_chip_opens_resumes_and_freshens_after_a_confirmation() {
    let (mut harness, id) = supervised_page(|_| {});
    assert_eq!(
        harness.query_all_by_label("Fresh supervisor").count(),
        1,
        "one chip"
    );
    harness.get_by_label("Supervisor · cold");
    click(&mut harness, "Open supervisor");
    assert!(actions(&harness).contains(&AppAction::ShowSession(id)));
    harness.state_mut().dispatch(AppAction::ShowDispatch);
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Resume supervisor");
    assert_eq!(actions(&harness), [AppAction::ReturnToSession(id)]);
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Fresh supervisor");
    harness.get_by_label("Start a new supervisor");
    assert!(
        actions(&harness).is_empty(),
        "the button alone sends nothing"
    );
    click(&mut harness, "Cancel");
    assert!(harness.query_by_label("Start a new supervisor").is_none());
    assert!(actions(&harness).is_empty());
    click(&mut harness, "Fresh supervisor");
    click(&mut harness, "Start new");
    assert!(
        actions(&harness).contains(&AppAction::DispatchSupervisorFresh("Orchard".into())),
        "{:?}",
        actions(&harness)
    );
    assert!(harness.state().ui_state.confirm_supervisor_fresh.is_none());
}

/// A supervisor that asked the owner reads as waiting, with its
/// question beside the chip.
#[test]
fn the_supervisor_chip_shows_what_the_supervisor_asked() {
    let (mut harness, id) = supervised_page(|r| {
        r.asking = Some(Ask::note("merge #12 now?", SystemTime::now()));
    });
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![HostStatus {
            id: HostId(id.host_name()),
            liveness: Liveness::Running {
                pid: 9,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]));
    harness.run_steps(2);
    harness.get_by_label("Supervisor · waiting on you");
    harness.get_by_label("merge #12 now?");
}

/// The supervisor's confirm is answered from its line on the Dispatch
/// page.
#[test]
fn the_supervisor_ask_line_answers_a_confirm() {
    let (mut harness, id) = supervised_page(|r| {
        r.asking = Some(Ask {
            kind: AskKind::Confirm,
            ..Ask::note("merge #12 now?", SystemTime::now())
        });
    });
    harness.set_size(egui::vec2(700.0, 900.0));
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![HostStatus {
            id: HostId(id.host_name()),
            liveness: Liveness::Running {
                pid: 9,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]));
    harness.run_steps(2);
    let at = ask_at(&harness, id);
    click(&mut harness, "Yes");
    assert!(
        actions(&harness).contains(&AppAction::AnswerAsk {
            id,
            at,
            answer: "yes".into()
        }),
        "{:?}",
        actions(&harness)
    );
}

/// A long question is not cut to fit the chip's row: it has a line of
/// its own, with its dismiss.
#[test]
fn the_supervisor_ask_has_its_own_uncut_line() {
    let message = "the client project's pipeline failed on lane two; rerun it, merge lane one \
                   alone, or wait for the base pipeline to finish first?";
    let (mut harness, id) = supervised_page(|r| {
        r.asking = Some(Ask::note(message, SystemTime::now()));
    });
    harness.set_size(egui::vec2(700.0, 900.0));
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![HostStatus {
            id: HostId(id.host_name()),
            liveness: Liveness::Running {
                pid: 9,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]));
    harness.run_steps(2);
    harness.get_by_label(message);
    click(&mut harness, "Dismiss question");
    assert!(
        actions(&harness).contains(&AppAction::DismissAsk(id)),
        "{:?}",
        actions(&harness)
    );
}

/// Resume on a record that cannot resume would launch it fresh, with
/// its first prompt again; only Fresh is offered.
#[test]
fn a_supervisor_that_cannot_resume_offers_only_fresh() {
    for no_handle in [false, true] {
        let (harness, _) = supervised_page(|r| {
            if no_handle {
                r.resume = None;
            } else {
                r.not_resumable = true;
            }
        });
        harness.get_by_label("Fresh supervisor");
        harness.get_by_label("Open supervisor");
        assert!(
            harness.query_by_label("Resume supervisor").is_none(),
            "no handle: {no_handle}"
        );
    }
}

/// A decision a supervisor answered says so in the ticket's timeline.
#[test]
fn a_decision_answered_by_the_supervisor_says_so() {
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    status.tickets[0].decisions[0].state = "answered".into();
    status.tickets[0].decisions[0].answer = Some("frontend".into());
    status.tickets[0].decisions[0].answered_by = Some("supervisor".into());
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_label("→ frontend by supervisor");
}

/// An answered fix note's reading is drawn under the answer in the
/// ticket's timeline.
#[test]
fn an_answered_fix_note_says_what_it_selects_in_the_timeline() {
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    let d = &mut status.tickets[0].decisions[0];
    d.state = "answered".into();
    d.answer = Some("fix".into());
    d.answered_by = Some("user".into());
    d.note = Some("take points 1 and 3".into());
    d.fix_selection = Some("fix note selects points 1, 3 of 5".into());
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_label("→ fix by user — take points 1 and 3");
    harness.get_by_label("fix note selects points 1, 3 of 5");
}

/// Close is behind a confirmation that names the paths the runner says
/// it removes; only the dialog's button sends the call, and Cancel
/// sends nothing.
#[test]
fn dispatch_ticket_closes_after_a_confirmation_naming_its_tree() {
    use switchboard::ports::dispatch::LaneView;
    let mut harness = ticket_page(|t| {
        t.state = "parked".into();
        t.reason = Some("parked by hand".into());
        t.closable = true;
        t.lanes = vec![
            LaneView {
                name: "backend".into(),
                worktree: "/wt/t1/orchard-backend".into(),
                ..LaneView::default()
            },
            LaneView {
                name: "docs".into(),
                worktree: "/wt/t1/docs".into(),
                ..LaneView::default()
            },
        ];
        t.removes = vec!["/wt/t1/orchard-backend".into(), "/wt/t1".into()];
    });
    click(&mut harness, "Close");
    harness.get_by_label("Close this ticket");
    harness.get_by_label("/wt/t1/orchard-backend");
    assert!(
        harness.query_by_label("/wt/t1/docs").is_none(),
        "a lane inside the tree goes with it, as the runner says"
    );
    assert!(
        harness.query_all_by_label("/wt/t1").count() >= 2,
        "the meta line and the dialog"
    );
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::DispatchClose(_))),
        "the button alone sends nothing"
    );
    click(&mut harness, "Cancel");
    assert!(harness.query_by_label("Close this ticket").is_none());
    assert!(actions(&harness).is_empty(), "{:?}", actions(&harness));
    click(&mut harness, "Close");
    click(&mut harness, "Close ticket");
    assert!(actions(&harness).contains(&AppAction::DispatchClose("t1".into())));
    assert!(harness.query_by_label("Close this ticket").is_none());
}

/// Close and Remove trees show where the runner says it would take
/// them; a closed ticket says its tree is gone, or why it was kept.
#[test]
fn dispatch_ticket_offers_close_where_the_runner_says() {
    let harness = ticket_page(|_| {});
    assert!(harness.query_by_label("Close").is_none());
    let harness = ticket_page(|t| t.closable = true);
    harness.get_by_label("Close");
    let harness = ticket_page(|t| {
        t.state = "closing".into();
        t.reason = Some("closed by hand".into());
    });
    assert!(harness.query_by_label("Close").is_none());
    harness.get_by_label("closing: closed by hand");
    let harness = ticket_page(|t| {
        t.state = "closed".into();
        t.tree_removed = true;
    });
    assert!(harness.query_by_label("Close").is_none());
    assert!(harness.query_by_label("Remove trees").is_none());
    harness.get_by_label("/wt/t1 · removed");
    let harness = ticket_page(|t| {
        t.state = "closed".into();
        t.trees_kept = Some("/wt/t1 not removed: it has changes".into());
        t.trees_retryable = true;
    });
    harness.get_by_label("Remove trees");
    harness.get_by_label("tree kept: /wt/t1 not removed: it has changes");
}

/// A ticket gone from the status while its close dialog is open takes
/// the dialog with it, so the keyboard is not held on every view.
#[test]
fn a_ticket_leaving_the_status_drops_its_close_dialog() {
    let mut harness = ticket_page(|t| t.closable = true);
    click(&mut harness, "Close");
    harness.get_by_label("Close this ticket");
    let mut status = dispatch_status();
    status.tickets.retain(|t| t.id != "t1");
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.run_steps(2);
    harness.get_by_label("This ticket is not in Dispatch's last status.");
    assert!(harness.query_by_label("Close this ticket").is_none());
    assert!(harness.state().ui_state.confirm_close_ticket.is_none());
}

/// A close dialog lives only while its ticket's page is drawn: leaving
/// the page, or closing the Dispatch window under it, drops it, so it
/// neither holds the keyboard nor comes back by itself.
#[test]
fn a_close_dialog_goes_with_its_page() {
    let mut harness = ticket_page(|t| t.closable = true);
    click(&mut harness, "Close");
    harness.get_by_label("Close this ticket");
    harness.state_mut().dispatch(AppAction::ShowDispatch);
    harness.run_steps(2);
    assert!(harness.state().ui_state.confirm_close_ticket.is_none());

    let mut harness = ticket_page(|t| t.closable = true);
    harness.state_mut().dispatch(AppAction::PopOutDispatch);
    harness.state_mut().ui_state.dispatch_window_ticket = Some("t1".into());
    harness.state_mut().ui_state.confirm_close_ticket = Some("t1".into());
    harness.run_steps(2);
    assert_eq!(
        harness.state().ui_state.confirm_close_ticket.as_deref(),
        Some("t1"),
        "shown in the Dispatch window"
    );
    harness.state_mut().dispatch(AppAction::CloseDispatchWindow);
    harness.run_steps(2);
    assert!(harness.state().ui_state.confirm_close_ticket.is_none());
}

fn event(seq: u64, stage: &str, kind: &str, text: &str) -> switchboard::ports::dispatch::EventView {
    switchboard::ports::dispatch::EventView {
        seq,
        at_ms: seq * 60_000,
        stage: stage.into(),
        kind: kind.into(),
        text: text.into(),
        ..Default::default()
    }
}

/// The y of the widget labelled `label`, to compare what is above what.
fn top_of(harness: &Harness<'static, SwitchboardApp>, label: &str) -> f32 {
    harness.get_by_label(label).rect().min.y
}

/// The timeline is the runner's event log, newest first, each run of a
/// stage under its heading.
#[test]
fn the_ticket_timeline_lists_events_newest_first_under_stage_headings() {
    let dispatch = FakeDispatch {
        events: vec![
            event(1, "investigate", "attempt-started", "investigate/1 started"),
            event(2, "investigate", "attempt-ended", "investigate/1 complete"),
            event(3, "lanes", "stage", "on to lanes"),
        ],
        ..FakeDispatch::default()
    };
    let harness = ticket_page_on(dispatch, Changes::default(), |_| {});
    let rows = [
        "on to lanes",
        "investigate/1 complete",
        "investigate/1 started",
    ];
    let tops: Vec<f32> = rows.iter().map(|r| top_of(&harness, r)).collect();
    assert!(tops.windows(2).all(|w| w[0] < w[1]), "{tops:?}");
    assert!(top_of(&harness, "LANES") < tops[0]);
    let investigate = top_of(&harness, "INVESTIGATE");
    assert!(tops[0] < investigate && investigate < tops[1]);
}

/// A ticket with a plan, notes and a code review summary on record.
fn ticket_with_documents() -> (
    FakeDispatch,
    impl FnOnce(&mut switchboard::ports::dispatch::TicketView),
) {
    use switchboard::ports::dispatch::{AttemptView, PathsView, PlanRoundView};
    let dispatch = FakeDispatch {
        paths: PathsView {
            plan: Some("/dispatch/tickets/t1/plan/1/plan.md".into()),
            plan_rounds: vec![
                PlanRoundView {
                    n: 1,
                    feedback: "/dispatch/tickets/t1/plan/1/plan.feedback-1.md".into(),
                    response: None,
                    by: None,
                },
                PlanRoundView {
                    n: 2,
                    feedback: "/dispatch/tickets/t1/plan/1/plan.feedback-2.md".into(),
                    response: None,
                    by: Some("you".into()),
                },
            ],
            ..PathsView::default()
        },
        ..FakeDispatch::default()
    };
    let edit = |t: &mut switchboard::ports::dispatch::TicketView| {
        t.attempts = vec![
            AttemptView {
                stage: "investigate".into(),
                n: 1,
                context: "root".into(),
                state: "complete".into(),
                artifacts: vec![("notes".into(), "/dispatch/tickets/t1/notes.md".into())],
                ..AttemptView::default()
            },
            AttemptView {
                stage: "review-code".into(),
                n: 1,
                context: "repo".into(),
                kind: "review".into(),
                state: "complete".into(),
                artifacts: vec![("summary".into(), "/dispatch/tickets/t1/summary.md".into())],
                ..AttemptView::default()
            },
        ];
    };
    (dispatch, edit)
}

/// A tab click changes only the page: Timeline, Issue and Changes send
/// nothing, and Plan, Notes and Review only read the documents they
/// draw.
#[test]
fn a_ticket_tab_click_dispatches_nothing_but_the_reads_it_draws() {
    let (dispatch, edit) = ticket_with_documents();
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    for tab in ["Issue", "Changes", "Timeline"] {
        click(&mut harness, tab);
        assert!(
            actions(&harness).is_empty(),
            "{tab}: {:?}",
            actions(&harness)
        );
    }
    for tab in ["Plan", "Notes", "Review"] {
        harness.state_mut().dispatched.clear();
        click(&mut harness, tab);
        let sent = actions(&harness);
        assert!(
            sent.iter()
                .any(|a| matches!(a, AppAction::DispatchReadArtifact { .. })),
            "{tab}: {sent:?}"
        );
        assert!(
            sent.iter().all(|a| matches!(
                a,
                AppAction::DispatchReadArtifact { .. } | AppAction::DispatchReplied { .. }
            )),
            "{tab}: {sent:?}"
        );
    }
    // Usage reads the ticket's usage and nothing else.
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Usage");
    let sent = actions(&harness);
    assert!(
        sent.iter()
            .any(|a| matches!(a, AppAction::DispatchReadUsage { ticket, .. } if ticket == "t1")),
        "Usage: {sent:?}"
    );
    assert!(
        sent.iter().all(|a| matches!(
            a,
            AppAction::DispatchReadUsage { .. } | AppAction::DispatchReplied { .. }
        )),
        "Usage: {sent:?}"
    );
    // The fake answers as a runner from before usage was served.
    harness.run_steps(2);
    harness.get_by_label("This runner does not report usage.");
}

/// The Usage tab draws the ticket's tokens by model, then each
/// attempt's sessions, naming the ones not counted and not found.
#[test]
fn the_usage_tab_draws_models_sessions_and_what_was_not_counted() {
    use switchboard::ports::dispatch::{SessionUsage, Tokens, UsageSource, UsageView};
    let (mut dispatch, edit) = ticket_with_documents();
    let opus = std::collections::BTreeMap::from([(
        "claude-opus-5-5".to_owned(),
        Tokens {
            input: 12,
            output: 34_500,
            cache_write: 2_000,
            cache_write_1h: 1_500,
            cache_read: 1_200_000,
            messages: 9,
        },
    )]);
    dispatch.usage.insert(
        "t1".into(),
        UsageView {
            ticket: "t1".into(),
            models: opus.clone(),
            attempts: vec![switchboard::ports::dispatch::AttemptUsage {
                stage: "review-code".into(),
                n: 1,
                context: "repo".into(),
                models: opus.clone(),
                sessions: vec![
                    SessionUsage {
                        role: "round 1 fixer".into(),
                        kind: "claude".into(),
                        session: Some("s1".into()),
                        models: opus,
                        span_ms: 600_000,
                        active_ms: 300_000,
                        asking_ms: 60_000,
                        idle_ms: 240_000,
                        ..SessionUsage::default()
                    },
                    SessionUsage {
                        role: "round 1 reviewer lint".into(),
                        kind: "command".into(),
                        source: UsageSource::NotCounted,
                        span_ms: 45_000,
                        ..SessionUsage::default()
                    },
                    SessionUsage {
                        role: "round 1 reviewer style".into(),
                        kind: "claude".into(),
                        source: UsageSource::NotFound,
                        ..SessionUsage::default()
                    },
                ],
            }],
            not_counted: 1,
            not_found: 1,
            ..UsageView::default()
        },
    );
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    click(&mut harness, "Usage");
    harness.run_steps(2);
    assert_eq!(harness.query_all_by_label("claude-opus-5-5").count(), 2);
    assert_eq!(harness.query_all_by_label("1.2M").count(), 2);
    harness.get_by_label("round 1 fixer");
    harness.get_by_label("5 min");
    harness.get_by_label_contains("not counted, 45 s");
    harness.get_by_label("not found · claude");
    harness.get_by_label_contains("dispatch report t1 --refresh");
}

/// The plan review's rounds are listed under the plan, folded.
#[test]
fn the_plan_tab_lists_its_review_rounds() {
    let (dispatch, edit) = ticket_with_documents();
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    click(&mut harness, "Plan");
    harness.get_by_label("Round 1");
    harness.get_by_label("/dispatch/tickets/t1/plan/1/plan.md");
}

/// The plan says where it came from: an open review's copy with its
/// round, a finished review's copy, or the stage that wrote it.
#[test]
fn the_plan_tab_labels_a_reviewed_copy() {
    use switchboard::ports::dispatch::PathsView;
    let cases = [
        (true, true, Some(2), "Reviewed copy, round 2: review open"),
        (true, true, None, "Reviewed copy: review open"),
        (true, false, None, "Reviewed copy"),
        (false, false, None, "From stage plan"),
    ];
    for (reviewed, reviewing, round, said) in cases {
        let (mut dispatch, edit) = ticket_with_documents();
        dispatch.paths = PathsView {
            plan_stage: Some(if reviewed { "review-plan" } else { "plan" }.into()),
            plan_reviewed: reviewed,
            plan_reviewing: reviewing,
            plan_round: round,
            ..dispatch.paths
        };
        let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
        click(&mut harness, "Plan");
        harness.get_by_label(said);
    }
}

/// A copy the owner revised, failed or rerun, says whose revision it is.
#[test]
fn the_plan_tab_names_the_owners_revised_copy() {
    use switchboard::ports::dispatch::{PathsView, PlanRevision};
    let cases = [
        (
            false,
            None,
            "Reviewed copy. Revised copy from attempt 1 (you)",
        ),
        (
            true,
            Some(3),
            "Reviewed copy, round 3: review open. Revised copy from attempt 1 (you)",
        ),
    ];
    for (reviewing, round, said) in cases {
        let (mut dispatch, edit) = ticket_with_documents();
        dispatch.paths = PathsView {
            plan_stage: Some("review-plan".into()),
            plan_reviewed: true,
            plan_reviewing: reviewing,
            plan_round: round,
            plan_revised: Some(PlanRevision {
                attempt: 1,
                by: "you".into(),
                path: "/dispatch/tickets/t1/review-plan/1/repo/plan.md".into(),
            }),
            ..dispatch.paths
        };
        let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
        click(&mut harness, "Plan");
        harness.get_by_label(said);
    }
}

/// A plan already read is read again once the ticket moves, and stays
/// drawn while it is: a review edits its copy under the same path.
#[test]
fn the_plan_is_read_again_once_the_ticket_moves() {
    use switchboard::ports::dispatch::{Body, Reply};
    let (dispatch, edit) = ticket_with_documents();
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    click(&mut harness, "Plan");
    let path = PathBuf::from("/dispatch/tickets/t1/plan/1/plan.md");
    harness.state_mut().dispatch(AppAction::DispatchReplied {
        body: Body::Artifact {
            ticket: "t1".into(),
            path: path.clone(),
        },
        result: Ok(Reply::Artifact {
            text: "Step one of the plan.".into(),
        }),
    });
    harness.run_steps(2);
    harness.get_by_label("Step one of the plan.");
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    let reads = |harness: &Harness<'static, SwitchboardApp>| {
        actions(harness)
            .iter()
            .filter(|a| matches!(a, AppAction::DispatchReadArtifact { path: p, .. } if *p == path))
            .count()
    };
    assert_eq!(reads(&harness), 0, "read at this updated_ms");
    let mut status = harness.state().core().dispatch_state().status.clone();
    status.tickets[0].updated_ms += 1;
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.run_steps(2);
    assert_eq!(reads(&harness), 1, "{:?}", actions(&harness));
    harness.get_by_label("Step one of the plan.");
}

/// A plan past what Dispatch reads is refused on the page with its
/// size, as the runner words it.
#[test]
fn a_plan_refused_as_too_large_says_so_with_its_size() {
    let (mut dispatch, edit) = ticket_with_documents();
    let path = PathBuf::from("/dispatch/tickets/t1/plan/1/plan.md");
    dispatch.artifacts.insert(path.clone(), "p".repeat(900_000));
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    click(&mut harness, "Plan");
    harness.run_steps(2);
    let reason = dispatch_control::too_large_reason(&path, 900_000);
    assert!(reason.contains("900000 bytes"), "{reason}");
    harness.get_by_label(&format!("Not read: {reason}"));
}

/// A round the owner opened with an objection says so in its title.
#[test]
fn the_plan_tab_marks_the_owners_round() {
    let (dispatch, edit) = ticket_with_documents();
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    click(&mut harness, "Plan");
    harness.get_by_label("Round 2 · owner");
}

/// A decision pending on the ticket stays above the tabs, whichever is
/// chosen.
#[test]
fn a_pending_decision_is_pinned_on_every_tab() {
    let mut harness = ticket_page(|t| t.decisions = dispatch_status().tickets[0].decisions.clone());
    for tab in ["Timeline", "Issue", "Plan", "Notes", "Review", "Changes"] {
        click(&mut harness, tab);
        harness.get_by_label("Which lanes does #104 need?");
    }
}

/// A ticket page whose one pending decision asks `question`.
fn ticket_page_asking(question: String) -> Harness<'static, SwitchboardApp> {
    ticket_page(|t| {
        let mut d = dispatch_status().tickets[0].decisions[0].clone();
        d.question = question;
        t.decisions = vec![d];
    })
}

/// A question longer than eight lines past its first paragraph folds,
/// so the tabs and the tab's body stay in the window; the toggle
/// shows the rest.
#[test]
fn a_long_question_folds_and_keeps_the_tabs_in_view() {
    let rows: Vec<String> = (1..=60).map(|i| format!("row {i:02}")).collect();
    let mut harness = ticket_page_asking(format!(
        "inspect (repo): branch dispatch/104-x at abcd1234 over origin/main.\n\n{}",
        rows.join("\n")
    ));
    harness.get_by_label("inspect (repo): branch dispatch/104-x at abcd1234 over origin/main.");
    assert!(harness.query_by_label_contains("row 20").is_none());
    harness.get_by_label("\u{2026} 60 more lines");
    assert!(harness.get_by_label("Changes").rect().max.y < 900.0);
    click(&mut harness, "Changes");
    assert!(harness.get_by_label("No branch.").rect().min.y < 900.0);
    click(&mut harness, "\u{2026} 60 more lines");
    harness.get_by_label_contains("row 20");
    harness.get_by_label_contains("row 60");
    harness.get_by_label("Show less");
}

/// A question with eight lines or fewer past its first paragraph
/// draws whole, with no toggle.
#[test]
fn a_short_question_draws_unfolded() {
    let rows: Vec<String> = (1..=5).map(|i| format!("row {i}")).collect();
    let harness = ticket_page_asking(format!("inspect (repo): ready.\n\n{}", rows.join("\n")));
    harness.get_by_label_contains("row 5");
    assert!(harness.query_by_label_contains("more lines").is_none());
}

/// The Changes tab reads the lane's commits and files over its base
/// on a thread; a file opens from the lane's tree.
#[test]
fn the_changes_tab_lists_the_branchs_commits_and_files() {
    use switchboard::ports::dispatch::LaneView;
    let changes = Changes {
        commits: vec![Commit {
            sha: "abcdef1234567890".into(),
            subject: "Add the importer".into(),
            at_ms: 0,
        }],
        files: vec![FileStat {
            path: "src/import.rs".into(),
            added: 3,
            removed: 1,
            ..FileStat::default()
        }],
    };
    let mut harness = ticket_page_on(FakeDispatch::default(), changes, |t| {
        t.lanes = vec![LaneView {
            name: "repo".into(),
            worktree: "/wt/t1".into(),
            branch: "dispatch/104-one-file".into(),
            base_sha: Some("base0000".into()),
            head: Some("head1111".into()),
            ..LaneView::default()
        }];
    });
    click(&mut harness, "Changes");
    let deadline = Instant::now() + Duration::from_secs(10);
    while harness.query_by_label("Add the importer").is_none() {
        assert!(Instant::now() < deadline, "the read never arrived");
        std::thread::sleep(Duration::from_millis(10));
        harness.run_steps(1);
    }
    harness.get_by_label("abcdef12");
    harness.get_by_label("+3 −1");
    click(&mut harness, "Open");
    assert!(actions(&harness).contains(&AppAction::OpenDocument("/wt/t1/src/import.rs".into())));
    click(&mut harness, "Reveal");
    assert!(actions(&harness).contains(&AppAction::RevealDocument("/wt/t1/src/import.rs".into())));
}

/// `src/import.rs` over its base as `git diff --unified=5000` gives it:
/// the whole file, one line changed, and a run of unchanged lines long
/// enough to fold.
const IMPORT_DIFF: &str = r"diff --git a/src/import.rs b/src/import.rs
index 1111111..2222222 100644
--- a/src/import.rs
+++ b/src/import.rs
@@ -1,13 +1,13 @@
 use std::io;
 // line 2
-fn import() {}
+fn import_all() {}
 // line 4
 // line 5
 // line 6
 // line 7
 // line 8
 // line 9
 // line 10
 // line 11
 // line 12
 // line 13
";

/// A click on a changed file reads its diff on the app's thread and
/// shows it under the row: unchanged lines folded until clicked, and a
/// new-side line number opening the tree's file at that line.
#[test]
fn clicking_a_changed_file_shows_its_diff() {
    use switchboard::core::diff::DiffRange;
    use switchboard::ports::dispatch::LaneView;
    let changes = Changes {
        commits: Vec::new(),
        files: vec![FileStat {
            path: "src/import.rs".into(),
            added: 1,
            removed: 1,
            ..FileStat::default()
        }],
    };
    let diff = switchboard::adapters::diff::parse(IMPORT_DIFF, 5000);
    let fake = FakeChanges {
        changes,
        diffs: [("src/import.rs".to_owned(), diff)].into(),
    };
    let mut updated_ms = 0;
    let mut harness = ticket_page_built(
        FakeDispatch::default(),
        fake,
        egui::vec2(1200.0, 900.0),
        |t| {
            t.lanes = vec![LaneView {
                name: "repo".into(),
                worktree: "/wt/t1".into(),
                branch: "dispatch/104-one-file".into(),
                base_sha: Some("base0000".into()),
                head: Some("head1111".into()),
                ..LaneView::default()
            }];
            updated_ms = t.updated_ms;
        },
    );
    click(&mut harness, "Changes");
    let wait_for = |harness: &mut Harness<'static, SwitchboardApp>, text: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while harness.query_by_label_contains(text).is_none() {
            assert!(Instant::now() < deadline, "{text} never showed");
            std::thread::sleep(Duration::from_millis(10));
            harness.run_steps(1);
        }
    };
    wait_for(&mut harness, "src/import.rs");
    click(&mut harness, "src/import.rs");
    let read = AppAction::ReadFileDiff {
        ticket: "t1".into(),
        lane: "repo".into(),
        path: "src/import.rs".into(),
        old_path: None,
        range: DiffRange {
            dir: "/wt/t1".into(),
            base: "base0000".into(),
            head: "head1111".into(),
            updated_ms,
        },
    };
    assert!(actions(&harness).contains(&read));
    wait_for(&mut harness, "fn import_all() {}");
    harness.get_by_label_contains("    1     1");
    harness.get_by_label_contains("          3 +");
    // Lines 7 to 13 are folded until clicked.
    assert!(harness.query_by_label_contains("// line 10").is_none());
    click(&mut harness, "⋯ 7 unchanged lines");
    harness.get_by_label_contains("// line 10");

    // The path closes the diff and opens it again, from what is held.
    click(&mut harness, "src/import.rs");
    assert!(
        harness
            .query_by_label_contains("fn import_all() {}")
            .is_none()
    );
    click(&mut harness, "src/import.rs");
    harness.get_by_label_contains("fn import_all() {}");
    let reads = actions(&harness)
        .iter()
        .filter(|a| matches!(a, AppAction::ReadFileDiff { .. }))
        .count();
    assert_eq!(reads, 1);

    // The gutter's middle row of the first block is the added line 3.
    harness.get_by_label_contains("    1     1").click();
    harness.run_steps(2);
    assert!(actions(&harness).iter().any(|a| matches!(
        a,
        AppAction::ShowFileAt { path, line: 3, .. } if path == Path::new("/wt/t1/src/import.rs")
    )));
}

/// The `ticket-diff` script line opens the ticket's Changes tab with
/// that lane's file open.
#[test]
fn the_ticket_diff_script_line_opens_a_files_diff() {
    let mut status = dispatch_status();
    status.tickets[0].decisions.clear();
    let harness = scripted_harness(status, false, "ticket-diff t1 repo src/import.rs");
    assert_eq!(harness.state().core().view(), View::Ticket("t1".into()));
    assert_eq!(
        harness.state().ui_state.dispatch_ticket_tabs.get("t1"),
        Some(&switchboard::ui::ticket::TicketTab::Changes)
    );
    assert_eq!(
        harness
            .state()
            .ui_state
            .ticket_diff_open
            .get(&("t1".to_owned(), "repo".to_owned())),
        Some(&"src/import.rs".to_owned())
    );
}

/// The `ticket-tab` script line opens the ticket's page on that tab,
/// though nothing had asked Dispatch for its status yet.
#[test]
fn the_ticket_tab_script_line_opens_the_tab() {
    let mut status = dispatch_status();
    status.tickets[0].decisions.clear();
    let harness = scripted_harness(status, false, "ticket-tab t1 changes");
    assert_eq!(harness.state().core().view(), View::Ticket("t1".into()));
    assert_eq!(
        harness.state().ui_state.dispatch_ticket_tabs.get("t1"),
        Some(&switchboard::ui::ticket::TicketTab::Changes)
    );
    harness.get_by_label("No branch.");
}

/// `ticket-tab <id> usage` opens the Usage tab.
#[test]
fn the_ticket_tab_script_line_opens_the_usage_tab() {
    let mut status = dispatch_status();
    status.tickets[0].decisions.clear();
    let harness = scripted_harness(status, false, "ticket-tab t1 usage");
    assert_eq!(
        harness.state().ui_state.dispatch_ticket_tabs.get("t1"),
        Some(&switchboard::ui::ticket::TicketTab::Usage)
    );
}

/// A harness whose app ran `script` at startup, before any frame, as
/// `SWITCHBOARD_SCRIPT` does, against a Dispatch that answers from the
/// port's thread like the real socket; with `window`, the Dispatch
/// window was open when the app started.
fn scripted_harness(
    status: switchboard::ports::dispatch::Status,
    window: bool,
    script: &'static str,
) -> Harness<'static, SwitchboardApp> {
    let services = Services {
        dispatch: Some(Box::new(FakeDispatch {
            status: Some(status),
            blocks: true,
            ..Default::default()
        })),
        ..fakes::services()
    };
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1200.0, 900.0))
        .build_eframe(move |cc| {
            switchboard::ui::theme::install(&cc.egui_ctx);
            let mut app = test_app(services);
            app.start();
            if window {
                app.dispatch(AppAction::PopOutDispatch);
            }
            switchboard::script::run(&mut app, script);
            app
        });
    harness.run_steps(2);
    harness
}

/// The `close-ticket` script line opens the dialog on the first frame,
/// though nothing had asked Dispatch for its status yet; with the
/// Dispatch window open, on that window's page.
#[test]
fn the_close_ticket_script_line_opens_the_dialog() {
    let mut status = dispatch_status();
    status.tickets[0].decisions.clear();
    status.tickets[0].closable = true;
    let harness = scripted_harness(status.clone(), false, "close-ticket t1");
    harness.get_by_label("Close this ticket");
    assert_eq!(
        harness.state().ui_state.confirm_close_ticket.as_deref(),
        Some("t1")
    );

    let harness = scripted_harness(status, true, "close-ticket t1");
    assert_eq!(
        harness.state().ui_state.dispatch_window_ticket.as_deref(),
        Some("t1")
    );
    assert_eq!(
        harness.state().ui_state.confirm_close_ticket.as_deref(),
        Some("t1"),
        "shown in the Dispatch window"
    );
}

/// The dialog's title and button follow the flag that showed the
/// button that opened it, not the ticket's state.
#[test]
fn the_close_dialog_reads_the_runners_flags() {
    let mut harness = ticket_page(|t| {
        t.state = "closed".into();
        t.trees_kept = Some("/wt/t1 not removed: it has changes".into());
        t.trees_retryable = true;
    });
    click(&mut harness, "Remove trees");
    harness.get_by_label("Remove the ticket's trees");
    harness.get_by_label("Try again");
    let mut harness = ticket_page(|t| {
        t.state = "closing".into();
        t.reason = Some("closed by hand".into());
    });
    harness.state_mut().ui_state.confirm_close_ticket = Some("t1".into());
    harness.run_steps(2);
    assert!(harness.query_by_label("Close this ticket").is_none());
    assert!(harness.state().ui_state.confirm_close_ticket.is_none());
}

/// A closing ticket's decisions are on their way out, and the runner
/// reports them `cancelling`: its row says it is closing, not that it
/// waits on the user, and the overview offers nothing to answer.
#[test]
fn a_closing_ticket_does_not_wait_on_you() {
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    status.tickets[0].state = "closing".into();
    status.tickets[0].reason = Some("closed by hand".into());
    status.tickets[0].decisions[0].state = "cancelling".into();
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.state_mut().dispatch(AppAction::ShowDispatch);
    harness.run_steps(2);
    harness.get_by_label("closing: closed by hand");
    assert!(harness.query_by_label("1 waiting on you").is_none());
    harness.get_by_label("Nothing waits on you.");
}

/// A ticket's agent at a prompt of its own is on the page: a card under
/// "Waiting on you" that opens the session, the ticket row's standing,
/// and the rail count.
#[test]
fn dispatch_page_shows_a_tickets_agent_waiting_for_itself() {
    use switchboard::ports::dispatch::AttemptView;
    let (mut harness, ids) = harness();
    let session = ids.agent;
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![HostStatus {
            id: HostId(session.host_name()),
            liveness: Liveness::Running {
                pid: 7,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]));
    let mut status = dispatch_status();
    status.tickets[1].attempts = vec![AttemptView {
        stage: "implement".into(),
        n: 1,
        context: "repo".into(),
        kind: "agent".into(),
        state: "running".into(),
        session: Some(session.0.to_string()),
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.state_mut().dispatch(AppAction::PromptSeen {
        id: session,
        seen: true,
    });
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    harness.get_by_label("implement (repo) agent");
    harness.get_by_label(
        "agent waiting on you: implement (repo) Claude asks whether to trust this folder",
    );
    harness.get_by_label("Open session");
    // Answering drops the card until the pane is read again.
    click(&mut harness, "Trust this folder");
    assert!(actions(&harness).contains(&AppAction::TrustFolder(session)));
    assert!(harness.query_by_label("implement (repo) agent").is_none());
    harness.state_mut().dispatch(AppAction::PromptSeen {
        id: session,
        seen: true,
    });
    harness.run_steps(2);
    click(&mut harness, "Open session");
    assert!(actions(&harness).contains(&AppAction::ShowSession(session)));
}

/// A lane agent that asked the owner is listed with its question, and
/// the question can be dismissed from its card.
#[test]
fn dispatch_page_shows_a_lane_agents_question_and_dismisses_it() {
    use switchboard::ports::dispatch::AttemptView;
    let (mut harness, ids) = harness();
    let session = ids.agent;
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![HostStatus {
            id: HostId(session.host_name()),
            liveness: Liveness::Running {
                pid: 7,
                command: "codex".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]));
    let mut status = dispatch_status();
    status.tickets[1].attempts = vec![AttemptView {
        stage: "implement".into(),
        n: 1,
        context: "repo".into(),
        kind: "agent".into(),
        state: "running".into(),
        session: Some(session.0.to_string()),
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    seed_ask(
        &mut harness,
        session,
        "which schema should the migration use?",
    );
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Dispatch");
    harness.get_by_label("implement (repo) agent");
    harness.get_by_label("which schema should the migration use?");
    click(&mut harness, "Dismiss question");
    assert!(actions(&harness).contains(&AppAction::DismissAsk(session)));
    assert!(harness.query_by_label("implement (repo) agent").is_none());
}

/// A lane agent at a permission prompt still shows what it asked.
#[test]
fn dispatch_page_shows_a_lane_agents_question_beside_a_permission_prompt() {
    use switchboard::ports::dispatch::AttemptView;
    let (mut harness, ids) = harness();
    let session = ids.agent;
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![HostStatus {
            id: HostId(session.host_name()),
            liveness: Liveness::Running {
                pid: 7,
                command: "codex".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]));
    let mut status = dispatch_status();
    status.tickets[1].attempts = vec![AttemptView {
        stage: "implement".into(),
        n: 1,
        context: "repo".into(),
        kind: "agent".into(),
        state: "running".into(),
        session: Some(session.0.to_string()),
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    seed_blocked_ask(&mut harness, session, "which schema?");
    click(&mut harness, "Dispatch");
    harness.get_by_label("implement (repo) agent");
    harness.get_by_label("permission for Bash");
    harness.get_by_label("which schema?");
    harness.get_by_label("Dismiss question");
}

/// The worktree root is shown, and a typed path goes to the port with
/// or without a migration.
/// A note typed under a decision goes with the answer, so a human gate
/// can be answered `rerun` with what to change from the page.
#[test]
fn dispatch_page_sends_a_note_with_an_answer() {
    use switchboard::ports::dispatch::DecisionView;
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    status.tickets[0].decisions = vec![DecisionView {
        id: "d9".into(),
        ticket: "t1".into(),
        stage: "inspect".into(),
        name: "inspect".into(),
        question: "inspect (repo): branch dispatch/104 at abc12345 over origin/main.".into(),
        options: vec!["proceed".into(), "rerun".into(), "park".into()],
        state: "pending".into(),
        ..DecisionView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    harness.get_by_label("inspect (repo): branch dispatch/104 at abc12345 over origin/main.");
    // The note is the page's one multi-line field.
    let field = harness
        .query_all_by_role(Role::MultilineTextInput)
        .next()
        .expect("the note field");
    field.focus();
    field.type_text("use a set, not a vec");
    harness.run_steps(2);
    click(&mut harness, "rerun");
    assert!(actions(&harness).contains(&AppAction::DispatchDecide {
        ticket: "t1".into(),
        decision: "d9".into(),
        answer: "rerun".into(),
        note: Some("use a set, not a vec".into()),
    }));
}

/// An answer that needs a note is disabled until one is typed, so the
/// card never sends what Dispatch would refuse; the others stay live.
#[test]
fn dispatch_page_holds_revise_until_a_note_is_written() {
    use switchboard::ports::dispatch::DecisionView;
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    status.tickets[0].decisions = vec![DecisionView {
        id: "d7".into(),
        ticket: "t1".into(),
        stage: "review-plan".into(),
        name: "finalize".into(),
        question: "The review of plan converged after 1 round(s).".into(),
        options: vec!["finalize".into(), "revise".into(), "park".into()],
        recommendation: Some("finalize".into()),
        state: "pending".into(),
        needs_note: vec!["revise".into()],
        ..DecisionView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    harness.get_by_label("The review of plan converged after 1 round(s).");
    let disabled =
        |h: &Harness<'_, _>, label: &str| h.get_by_label(label).accesskit_node().is_disabled();
    assert!(!disabled(&harness, "finalize"));
    assert!(disabled(&harness, "revise"));
    click(&mut harness, "revise");
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::DispatchDecide { .. })),
        "a bare revise is never sent"
    );
    let field = harness
        .query_all_by_role(Role::MultilineTextInput)
        .next()
        .expect("the note field");
    field.focus();
    field.type_text("Step 3 deletes data.");
    harness.run_steps(2);
    assert!(!disabled(&harness, "finalize"));
    assert!(!disabled(&harness, "revise"));
    click(&mut harness, "revise");
    assert!(actions(&harness).contains(&AppAction::DispatchDecide {
        ticket: "t1".into(),
        decision: "d7".into(),
        answer: "revise".into(),
        note: Some("Step 3 deletes data.".into()),
    }));
}

/// With a note typed, an answer whose note Dispatch would refuse is
/// disabled, and the card says where the note goes with the others.
#[test]
fn dispatch_page_holds_an_answer_whose_note_no_agent_reads() {
    use switchboard::ports::dispatch::{DecisionView, NoteRouteView};
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    let route = |answer: &str, goes_to: &[&str], refusal: Option<&str>| NoteRouteView {
        answer: answer.into(),
        goes_to: goes_to.iter().map(|s| (*s).to_owned()).collect(),
        refusal: refusal.map(str::to_owned),
    };
    status.tickets[0].decisions = vec![DecisionView {
        id: "d8".into(),
        ticket: "t1".into(),
        stage: "try".into(),
        name: "tried".into(),
        question: "Tried it?".into(),
        options: vec!["done".into(), "rerun".into(), "park".into()],
        state: "pending".into(),
        note_routes: vec![
            route("done", &[], Some("no stage after `try` reads this note")),
            route("rerun", &["the stage it acts on"], None),
            route("park", &[], None),
        ],
        ..DecisionView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    harness.get_by_label("Tried it?");
    let disabled =
        |h: &Harness<'_, _>, label: &str| h.get_by_label(label).accesskit_node().is_disabled();
    assert!(!disabled(&harness, "done"), "no note, nothing refused");
    assert!(
        harness
            .query_by_label("No agent reads a note on park")
            .is_none()
    );
    let field = harness
        .query_all_by_role(Role::MultilineTextInput)
        .next()
        .expect("the note field");
    field.focus();
    field.type_text("the tap works");
    harness.run_steps(2);
    assert!(disabled(&harness, "done"));
    assert!(!disabled(&harness, "rerun"));
    harness.get_by_label("A note with rerun goes to: the stage it acts on");
    harness.get_by_label("No agent reads a note on park");
    click(&mut harness, "done");
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::DispatchDecide { .. })),
        "a refused note is never sent"
    );
    click(&mut harness, "park");
    assert!(actions(&harness).contains(&AppAction::DispatchDecide {
        ticket: "t1".into(),
        decision: "d8".into(),
        answer: "park".into(),
        note: Some("the tap works".into()),
    }));
}

/// `ticket_with_documents` with a plan review of `subject` on stage
/// `review-plan` and its `finalize` pending.
fn ticket_with_a_pending_finalize(
    subject: &'static str,
) -> (
    FakeDispatch,
    impl FnOnce(&mut switchboard::ports::dispatch::TicketView),
) {
    use switchboard::ports::dispatch::{AttemptView, DecisionView};
    let (dispatch, documents) = ticket_with_documents();
    let edit = move |t: &mut switchboard::ports::dispatch::TicketView| {
        documents(t);
        t.attempts.push(AttemptView {
            stage: "review-plan".into(),
            n: 1,
            context: "repo".into(),
            kind: "workflow".into(),
            state: "complete".into(),
            artifacts: vec![(
                subject.into(),
                format!("/dispatch/tickets/t1/review/1/{subject}.md").into(),
            )],
            ..AttemptView::default()
        });
        t.decisions = vec![DecisionView {
            id: "d7".into(),
            ticket: "t1".into(),
            stage: "review-plan".into(),
            name: "finalize".into(),
            question: "The review of plan converged after 2 round(s).".into(),
            options: vec!["finalize".into(), "revise".into(), "park".into()],
            recommendation: Some("finalize".into()),
            state: "pending".into(),
            needs_note: vec!["revise".into()],
            ..DecisionView::default()
        }];
    };
    (dispatch, edit)
}

fn decides(harness: &Harness<'static, SwitchboardApp>) -> Vec<AppAction> {
    actions(harness)
        .into_iter()
        .filter(|a| matches!(a, AppAction::DispatchDecide { .. }))
        .collect()
}

/// While a plan review's `finalize` is pending, the Plan tab pins the
/// owner's box above the plan; sending it answers `revise` with the
/// note, and a blank box sends nothing.
#[test]
fn the_plan_tab_takes_the_owners_feedback_on_a_pending_finalize() {
    let (dispatch, edit) = ticket_with_a_pending_finalize("plan");
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    click(&mut harness, "Plan");
    harness.get_by_label("Your feedback");
    harness.get_by_label("Send my feedback");
    harness.get_by_label("2 rounds so far");
    harness.get_by_label("Your feedback").focus();
    harness.run_steps(2);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    harness.run_steps(2);
    assert!(decides(&harness).is_empty(), "a blank box sends nothing");
    type_into(&mut harness, "Your feedback", "Step 3 deletes data.");
    click(&mut harness, "Send my feedback");
    assert_eq!(
        decides(&harness),
        vec![AppAction::DispatchDecide {
            ticket: "t1".into(),
            decision: "d7".into(),
            answer: "revise".into(),
            note: Some("Step 3 deletes data.".into()),
        }]
    );
}

/// A workflow stage reviewing another subject has no plan to pin the
/// box over, so its card keeps its own note box and a bare `revise`.
#[test]
fn a_finalize_on_another_subject_keeps_the_cards_note() {
    let (dispatch, edit) = ticket_with_a_pending_finalize("draft");
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    click(&mut harness, "Plan");
    assert!(harness.query_by_label("Your feedback").is_none());
    assert!(harness.query_by_label("Revise…").is_none());
    harness.get_by_label("revise");
}

/// On the ticket page the card's "Revise…" opens the Plan tab with its
/// box focused; once the decision is answered both are gone.
#[test]
fn revise_on_the_ticket_card_opens_the_plan_tab_and_focuses_the_box() {
    let (dispatch, edit) = ticket_with_a_pending_finalize("plan");
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    harness.get_by_label("Revise…");
    assert!(harness.query_by_label("Your feedback").is_none());
    click(&mut harness, "Revise…");
    assert!(harness.get_by_label("Your feedback").is_focused());
    let mut status = harness.state().core().dispatch_state().status.clone();
    status.tickets[0].decisions[0].state = "answered".into();
    status.tickets[0].decisions[0].answer = Some("finalize".into());
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.run_steps(2);
    assert!(harness.query_by_label("Revise…").is_none());
    assert!(harness.query_by_label("Your feedback").is_none());
}

/// A focus request for a box the page does not draw is dropped, so it
/// cannot take the focus when the Plan tab opens later.
#[test]
fn a_focus_request_for_an_undrawn_box_is_dropped() {
    let (dispatch, edit) = ticket_with_a_pending_finalize("plan");
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    harness.state_mut().ui_state.focus_feedback =
        Some(egui::Id::unique(("finalize-note", "t1", "d7")));
    harness.run_steps(2);
    assert_eq!(harness.state().ui_state.focus_feedback, None);
    click(&mut harness, "Plan");
    assert!(!harness.get_by_label("Your feedback").is_focused());
}

/// The card shows no box on the ticket page, so its `finalize` never
/// carries the objection drafted on the Plan tab.
#[test]
fn finalize_on_the_ticket_card_does_not_send_the_plan_tabs_draft() {
    let (dispatch, edit) = ticket_with_a_pending_finalize("plan");
    let mut harness = ticket_page_on(dispatch, Changes::default(), edit);
    click(&mut harness, "Plan");
    type_into(&mut harness, "Your feedback", "Step 3 deletes data.");
    click(&mut harness, "Timeline");
    click(&mut harness, "finalize");
    assert_eq!(
        decides(&harness),
        vec![AppAction::DispatchDecide {
            ticket: "t1".into(),
            decision: "d7".into(),
            answer: "finalize".into(),
            note: None,
        }]
    );
}

/// A `ready` attempt shows the pull request it is bound to and what
/// its checks said, so the page is enough to see why a ticket waits.
#[test]
fn ticket_page_shows_the_attempts_pull_request() {
    use switchboard::ports::dispatch::{AttemptView, PullRequestView};
    let (mut harness, _ids) = harness();
    let mut status = dispatch_status();
    status.tickets[0].attempts = vec![AttemptView {
        stage: "ready".into(),
        n: 1,
        context: "repo".into(),
        kind: "gate-only".into(),
        state: "running".into(),
        pr: Some(PullRequestView {
            provider: "github".into(),
            repo: "example-org/widgets".into(),
            number: 20,
            url: "https://github.com/example-org/widgets/pull/20".into(),
            head: "fa62f3f78577".into(),
            checks: "pending".into(),
            merge_commit: None,
            checks_read: Vec::new(),
        }),
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_label("PR #20");
    harness.get_by_label("pending at fa62f3f7");
}

/// A lane at `merge` whose question is held behind another lane's
/// merge says what it waits for; one that is not held says nothing.
#[test]
fn ticket_page_shows_what_a_held_merge_waits_for() {
    use switchboard::ports::dispatch::AttemptView;
    let (mut harness, _ids) = harness();
    let mut status = dispatch_status();
    let merge = |n: u32, context: &str, waits: Option<&str>| AttemptView {
        stage: "merge".into(),
        n,
        context: context.into(),
        kind: "gate-only".into(),
        state: "running".into(),
        waits: waits.map(str::to_owned),
        ..AttemptView::default()
    };
    status.tickets[0].attempts = vec![
        merge(1, "repo", None),
        merge(2, "docs", Some("repo's base pipeline")),
    ];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_label("waits for repo's base pipeline");
    assert_eq!(
        harness.query_all_by_label_contains("waits for").count(),
        1,
        "only the held lane says it waits"
    );
}

/// A secret artifact is listed by name with no button, so nothing on
/// the page can ask the runner to read it; once deleted it says so.
#[test]
fn a_secret_artifact_is_a_label_and_a_click_on_it_reads_nothing() {
    use switchboard::ports::dispatch::AttemptView;
    let (mut harness, _ids) = harness();
    let mut status = dispatch_status();
    status.tickets[0].attempts = vec![AttemptView {
        stage: "try-setup".into(),
        n: 1,
        context: "root".into(),
        kind: "gate-only".into(),
        state: "complete".into(),
        artifacts: vec![
            (
                "personas".into(),
                "/dispatch/t1/try-setup/1/root/personas.md".into(),
            ),
            (
                "seed".into(),
                "/dispatch/t1/try-setup/1/root/seed.md".into(),
            ),
        ],
        secret: vec!["personas".into()],
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status.clone())));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_role_and_label(Role::Button, "seed");
    assert!(
        harness
            .query_by_role_and_label(Role::Button, "personas")
            .is_none()
    );
    harness.state_mut().dispatched.clear();
    harness.get_by_label("personas").click();
    harness.run_steps(2);
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::DispatchReadArtifact { .. })),
        "{:?}",
        actions(&harness)
    );
    status.tickets[0].attempts[0].forgotten = vec!["personas".into()];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.run_steps(2);
    harness.get_by_label("personas (deleted)");
}

/// The status with one complete `try` attempt whose evidence directory
/// listed `files`.
fn evidence_status(files: &[&str]) -> switchboard::ports::dispatch::Status {
    use switchboard::ports::dispatch::{AttemptView, EvidenceView};
    let mut status = dispatch_status();
    status.tickets[0].attempts = vec![AttemptView {
        stage: "try".into(),
        n: 1,
        context: "joined".into(),
        kind: "agent".into(),
        state: "complete".into(),
        evidence: files
            .iter()
            .map(|rel| EvidenceView {
                path: format!("/dispatch/t1/try/1/joined/evidence/{rel}").into(),
                rel: (*rel).to_owned(),
                bytes: 2048,
                modified_ms: 0,
            })
            .collect(),
        ..AttemptView::default()
    }];
    status
}

fn show_ticket(
    harness: &mut Harness<'_, SwitchboardApp>,
    status: switchboard::ports::dispatch::Status,
) {
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
}

/// An attempt's evidence: a row per file, Open for an image and none
/// for a file that would run, Reveal for both.
#[test]
fn ticket_page_lists_evidence_and_opens_only_documents() {
    let (mut harness, _ids) = harness();
    show_ticket(
        &mut harness,
        evidence_status(&["shots/home.png", "run.command"]),
    );
    harness.get_by_label("Evidence · 2");
    harness.get_by_label("shots/home.png");
    harness.get_by_label("run.command");
    assert_eq!(
        harness
            .query_all_by_role_and_label(Role::Button, "Open")
            .count(),
        1,
        "the .command row has no Open"
    );
    assert_eq!(
        harness
            .query_all_by_role_and_label(Role::Button, "Reveal")
            .count(),
        2
    );
    harness.state_mut().dispatched.clear();
    harness.get_by_role_and_label(Role::Button, "Open").click();
    harness.run_steps(2);
    let shot = std::path::PathBuf::from("/dispatch/t1/try/1/joined/evidence/shots/home.png");
    assert!(
        actions(&harness).contains(&AppAction::OpenDocument(shot)),
        "{:?}",
        actions(&harness)
    );
}

/// A text file of the evidence is read through the runner when View is
/// clicked, as an artifact is.
#[test]
fn ticket_page_views_an_evidence_note_inline() {
    let (mut harness, _ids) = harness();
    show_ticket(&mut harness, evidence_status(&["steps.md"]));
    harness.state_mut().dispatched.clear();
    harness.get_by_role_and_label(Role::Button, "View").click();
    harness.run_steps(2);
    assert!(
        actions(&harness).iter().any(|a| matches!(
            a,
            AppAction::DispatchReadArtifact { path, .. }
                if path.ends_with("evidence/steps.md")
        )),
        "{:?}",
        actions(&harness)
    );
}

/// Swept evidence says so in place of its rows.
#[test]
fn ticket_page_shows_swept_evidence() {
    let (mut harness, _ids) = harness();
    let mut status = evidence_status(&["shots/home.png"]);
    status.tickets[0].attempts[0].evidence_swept_ms = Some(1_000);
    show_ticket(&mut harness, status);
    assert_eq!(harness.query_all_by_label_contains("swept ").count(), 1);
    assert!(harness.query_by_label("shots/home.png").is_none());
    assert!(
        harness
            .query_by_role_and_label(Role::Button, "Reveal")
            .is_none()
    );
}

/// An attempt and a review round that were nudged after a dirty stop
/// say how many times, with no clock that would depend on the zone.
#[test]
fn ticket_page_shows_an_attempts_nudges() {
    use switchboard::ports::dispatch::{AttemptView, ReviewRoundView};
    let (mut harness, _ids) = harness();
    let mut status = dispatch_status();
    status.tickets[0].attempts = vec![AttemptView {
        stage: "review-code".into(),
        n: 1,
        context: "repo".into(),
        kind: "review".into(),
        state: "running".into(),
        nudges: vec![1_000, 2_000],
        rounds: vec![ReviewRoundView {
            n: 1,
            head: "aaaaaaaa1111".into(),
            state: "fixing".into(),
            nudges: vec![1_500],
            ..ReviewRoundView::default()
        }],
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_label("nudged 2 times");
    harness.get_by_label("nudged once");
}

/// A resolution review's card says how many commits the bring-up it
/// read had conflicts in, and what the review made of it.
#[test]
fn ticket_page_shows_a_resolution_reviews_conflict() {
    use switchboard::ports::dispatch::{AttemptView, LaneView, ReviewRoundView};
    let (mut harness, _ids) = harness();
    let mut status = dispatch_status();
    status.tickets[0].lanes = vec![LaneView {
        name: "repo".into(),
        rebase_conflicts: Some(2),
        resolution: Some(1),
        ..LaneView::default()
    }];
    status.tickets[0].attempts = vec![AttemptView {
        stage: "resolution".into(),
        n: 1,
        context: "repo".into(),
        kind: "review".into(),
        state: "complete".into(),
        rounds: vec![ReviewRoundView {
            n: 1,
            head: "aaaaaaaa1111".into(),
            state: "converged".into(),
            ..ReviewRoundView::default()
        }],
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_label("rebased with conflicts in 2 commits, reviewed");
}

/// A ticket's page names what it holds and the lanes it serves, each
/// served lane a link to where it answers; what it waits for is said
/// once, by its standing.
#[test]
fn a_dispatch_ticket_shows_its_holds_and_services() {
    use switchboard::ports::dispatch::ServiceView;
    let mut harness = ticket_page(|t| {
        t.holds = vec!["my-dev".into()];
        t.services = vec![ServiceView {
            lane: "frontend".into(),
            url: Some("http://localhost:3100".into()),
            state: "ready".into(),
            session: Some("s-4".into()),
        }];
    });
    harness.run_steps(1);
    harness.get_by_label("Holds: my-dev");
    harness.get_by_label("frontend");
    harness.get_by_label("ready");
    let mut harness = ticket_page(|t| {
        t.waiting_for = Some("my-dev, held by t9 (#3)".into());
    });
    harness.run_steps(1);
    harness.get_by_label("waiting for my-dev, held by t9 (#3)");
    assert!(
        harness
            .query_by_label("Waiting for my-dev, held by t9 (#3)")
            .is_none()
    );
}

/// A completed code review that folded its fix rounds says so on its
/// attempt's row, with both heads.
#[test]
fn ticket_page_shows_how_a_review_rewrote_its_commits() {
    use switchboard::ports::dispatch::{AttemptView, RewriteView};
    let (mut harness, _ids) = harness();
    let mut status = dispatch_status();
    status.tickets[0].attempts = vec![AttemptView {
        stage: "review-code".into(),
        n: 1,
        context: "repo".into(),
        kind: "review".into(),
        state: "complete".into(),
        rewrite: Some(RewriteView {
            mode: "fold".into(),
            before: "aaaaaaaa1111".into(),
            after: Some("bbbbbbbb2222".into()),
            from: 4,
            to: 2,
            ..RewriteView::default()
        }),
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_label("commits folded 4 → 2: aaaaaaaa → bbbbbbbb");
}

/// A fold whose message named what the review removed says what became
/// of it: asked, being rewritten with the rewriter's session a click
/// away, kept as written, or rewritten.
#[test]
fn ticket_page_shows_what_became_of_a_stale_folded_message() {
    use switchboard::ports::dispatch::{AttemptView, RewriteView};
    let (mut harness, ids) = harness();
    // Six attempts on one timeline: tall enough that the one clicked is
    // on screen.
    harness.set_size(egui::vec2(1200.0, 1600.0));
    let mut status = dispatch_status();
    let attempt = |n: u32, state: &str, message: RewriteView| AttemptView {
        stage: "review-code".into(),
        n,
        context: "repo".into(),
        kind: "review".into(),
        state: state.into(),
        rewrite: Some(RewriteView {
            mode: "fold".into(),
            before: "aaaaaaaa1111".into(),
            after: Some("bbbbbbbb2222".into()),
            from: 4,
            to: 2,
            stale: vec!["old_name".into()],
            ..message
        }),
        ..AttemptView::default()
    };
    status.tickets[0].attempts = vec![
        attempt(1, "running", RewriteView::default()),
        attempt(
            2,
            "running",
            RewriteView {
                message: Some("being rewritten".into()),
                message_session: Some(ids.server.0.to_string()),
                ..RewriteView::default()
            },
        ),
        attempt(
            3,
            "complete",
            RewriteView {
                message: Some("kept as written".into()),
                ..RewriteView::default()
            },
        ),
        attempt(
            4,
            "complete",
            RewriteView {
                message: Some("rewritten, bbbbbbb → ccccccc".into()),
                message_head: Some("cccccccc3333".into()),
                ..RewriteView::default()
            },
        ),
        attempt(
            5,
            "running",
            RewriteView {
                message: Some("rewritten, bbbbbbb → ddddddd, but it still names `x`".into()),
                message_head: Some("dddddddd4444".into()),
                message_failed: true,
                ..RewriteView::default()
            },
        ),
        attempt(
            6,
            "complete",
            RewriteView {
                message: Some(
                    "rewritten, bbbbbbb → eeeeeee, but it still names `x`; kept as rewritten"
                        .into(),
                ),
                message_head: Some("eeeeeeee5555".into()),
                message_failed: true,
                ..RewriteView::default()
            },
        ),
    ];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    for outcome in [
        "message names `old_name` (asked)",
        "message names `old_name` (being rewritten)",
        "message names `old_name` (kept as written)",
        "message rewritten → cccccccc",
        "message names `old_name` (rewritten, bbbbbbb → ddddddd, but it still names `x`)",
        "message names `old_name` \
         (rewritten, bbbbbbb → eeeeeee, but it still names `x`; kept as rewritten)",
    ] {
        harness.get_by_label(&format!(
            "commits folded 4 → 2: aaaaaaaa → bbbbbbbb · {outcome}"
        ));
    }
    click(&mut harness, "Rewriter");
    assert!(actions(&harness).contains(&AppAction::ShowSession(ids.server)));
}

/// A review whose fold failed and that the user answered `keep` says
/// why its commits were left as they were.
#[test]
fn ticket_page_shows_commits_kept_by_hand() {
    use switchboard::ports::dispatch::{AttemptView, RewriteView};
    let (mut harness, _ids) = harness();
    let mut status = dispatch_status();
    status.tickets[0].attempts = vec![AttemptView {
        stage: "review-code".into(),
        n: 1,
        context: "repo".into(),
        kind: "review".into(),
        state: "complete".into(),
        rewrite: Some(RewriteView {
            mode: "fold".into(),
            before: "aaaaaaaa1111".into(),
            after: Some("aaaaaaaa1111".into()),
            from: 4,
            to: 2,
            skipped: Some("the user kept them after the rewrite failed".into()),
            ..RewriteView::default()
        }),
        ..AttemptView::default()
    }];
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness
        .state_mut()
        .dispatch(AppAction::ShowTicket("t1".into()));
    harness.run_steps(2);
    harness.get_by_label("commits kept: the user kept them after the rewrite failed");
}

/// A lane chip that does not fit at the end of a full meta row moves
/// whole to the next row instead of breaking letter by letter, so the
/// header stays short and the tabs stay in the window.
#[test]
fn ticket_page_lane_chip_wraps_whole_on_a_full_meta_row() {
    use switchboard::ports::dispatch::LaneView;
    let width = 520.0;
    let height = 900.0;
    let harness = ticket_page_sized(egui::vec2(width, height), |t| {
        t.stages = [
            "intake",
            "triage",
            "plan",
            "review",
            "finalize",
            "implement",
            "check",
            "audit",
            "rework",
            "verify",
            "publish",
            "merge",
            "close",
        ]
        .map(String::from)
        .to_vec();
        t.stage = 6;
        t.tree = Some("/Users/someone/.dispatch/worktrees/0123456789abcdef".into());
        t.lanes = vec![
            LaneView {
                name: "backend".into(),
                worktree: "/wt/t1/backend".into(),
                chosen: true,
                ..LaneView::default()
            },
            LaneView {
                name: "documentation".into(),
                worktree: "/wt/t1/documentation".into(),
                chosen: false,
                ..LaneView::default()
            },
        ];
    });
    let line = harness.get_by_label("intake").rect();
    let text = "documentation (not chosen)";
    let chip = harness.get_by_label(text).rect();
    let font = switchboard::ui::theme::meta().resolve(&harness.ctx.global_style());
    let one_line = harness.ctx.fonts_mut(|f| {
        f.layout_no_wrap(text.into(), font, egui::Color32::WHITE)
            .size()
    });
    assert!(
        chip.width() >= one_line.x - 0.5 && chip.height() <= one_line.y + 0.5,
        "the chip's label is on one line: {chip:?} against {one_line:?}"
    );
    assert!(chip.top() > line.bottom(), "it moved to a later row");
    assert!(chip.right() <= width, "it is inside the window: {chip:?}");
    for tab in ["Timeline", "Issue", "Plan", "Notes", "Review", "Changes"] {
        let rect = harness.get_by_label(tab).rect();
        assert!(
            rect.bottom() <= height,
            "the {tab} tab is in the window: {rect:?}"
        );
    }
}

#[test]
fn dispatch_page_sets_the_worktree_root() {
    let (mut harness, _) = harness();
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(dispatch_status())));
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    assert!(
        harness.query_by_label("/wt").is_none(),
        "the root is behind the settings button"
    );
    click(&mut harness, "Settings…");
    harness.get_by_label("/wt");
    let field = harness.get_by_label("Move to");
    field.focus();
    field.type_text("/tmp/wt2");
    harness.run_steps(2);
    click(&mut harness, "Set and migrate");
    assert!(actions(&harness).contains(&AppAction::DispatchWorktrees {
        path: Some(PathBuf::from("/tmp/wt2")),
        migrate: true,
    }));
}

/// The Dispatch page lists what waits on the user with its options as
/// buttons, and the rail row counts it; a click is one decide action.
#[test]
fn dispatch_page_answers_a_decision_with_a_click() {
    let (mut harness, _) = harness();
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(dispatch_status())));
    harness.state_mut().dispatched.clear();
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    assert!(actions(&harness).contains(&AppAction::ShowDispatch));
    harness.get_by_label("Which lanes does #104 need?");
    // Narrowed to another project, Orchard's decision and tickets go.
    // The chip comes before the project's own section heading.
    harness
        .query_all_by_label("PTA")
        .next()
        .expect("the PTA chip")
        .click();
    harness.run_steps(2);
    assert!(
        harness
            .query_by_label("Which lanes does #104 need?")
            .is_none()
    );
    assert!(harness.query_by_label("#104 One file per entry").is_none());
    harness.get_by_label("#9 Roster import");
    click(&mut harness, "All");
    // A decision that takes several lanes: ticks, then one Answer, with
    // the suggested lane ticked to begin with and nothing sent by a tick.
    click(&mut harness, "backend");
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::DispatchDecide { .. })),
        "a tick is not an answer"
    );
    click(&mut harness, "Answer: backend, frontend");
    assert!(actions(&harness).contains(&AppAction::DispatchDecide {
        ticket: "t1".into(),
        decision: "d1".into(),
        answer: "backend,frontend".into(),
        note: None,
    }));
    // The title is a link in the decision card and in the project's list.
    harness
        .query_all_by_label("#104 One file per entry")
        .next()
        .expect("the ticket's link")
        .click();
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::ShowTicket("t1".into())));
    assert_eq!(harness.state().core().view(), View::Ticket("t1".into()));
    harness.get_by_label("DISPATCH TICKET");
    // The page can leave for a window of its own; the main window then
    // goes back to what was under it.
    click(&mut harness, "Back");
    click(&mut harness, "Pop out");
    assert!(actions(&harness).contains(&AppAction::PopOutDispatch));
    assert!(harness.state().core().settings().dispatch_window.is_some());
    assert_ne!(harness.state().core().view(), View::Dispatch);
}

/// Decision ids repeat across tickets, so a question's fold is kept by
/// ticket and id: opening one ticket's `d1` leaves another's folded.
#[test]
fn dispatch_page_folds_each_tickets_question_apart() {
    let (mut harness, _) = harness();
    let mut status = dispatch_status();
    let first = status.tickets[0].decisions[0].clone();
    for (i, t) in status.tickets.iter_mut().enumerate() {
        let rows: Vec<String> = (1..=10).map(|r| format!("ticket {i} row {r}")).collect();
        t.decisions = vec![switchboard::ports::dispatch::DecisionView {
            ticket: t.id.clone(),
            question: format!("Question {i}?\n\n{}", rows.join("\n")),
            ..first.clone()
        }];
    }
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    assert_eq!(
        harness.query_all_by_label("\u{2026} 10 more lines").count(),
        2
    );
    harness
        .query_all_by_label("\u{2026} 10 more lines")
        .next()
        .expect("a fold toggle")
        .click();
    harness.run_steps(2);
    assert_eq!(
        harness.query_all_by_label("\u{2026} 10 more lines").count(),
        1
    );
    assert_eq!(harness.query_all_by_label("Show less").count(), 1);
}

#[test]
fn dispatch_page_folds_a_pile_of_questions_behind_their_count() {
    let (mut harness, _) = harness();
    // A narrow window shares vertical room with the queue.
    harness.set_size(egui::vec2(920.0, 900.0));
    let mut status = dispatch_status();
    let t = status
        .tickets
        .iter_mut()
        .find(|t| t.id == "t1")
        .expect("t1");
    let first = t.decisions[0].clone();
    for n in 2..=4 {
        t.decisions
            .push(switchboard::ports::dispatch::DecisionView {
                id: format!("d{n}"),
                question: format!("Question {n}?"),
                ..first.clone()
            });
    }
    harness
        .state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    harness.run_steps(2);
    click(&mut harness, "Dispatch");
    // Four questions fold; the heading carries the count and one click
    // opens them.
    assert!(
        harness
            .query_by_label("Which lanes does #104 need?")
            .is_none(),
        "four questions start folded"
    );
    click(&mut harness, "Waiting on you · 4");
    harness.get_by_label("Which lanes does #104 need?");
    harness.get_by_label("Question 4?");
}

/// The Remote devices dialog: opened from the settings menu, it shows
/// the host, opens a pairing window whose code it then shows, and
/// revokes a paired device; every change is an action.
#[test]
fn remote_devices_dialog_opens_pairing_and_revokes_a_device() {
    use switchboard::ports::remote::{Identity, Listen, PairedDevice, Scope};
    let (mut harness, _) = harness();
    let device = PairedDevice {
        id: uuid::Uuid::new_v4(),
        name: "Vision Pro".into(),
        scope: Scope::Read,
        token_sha256: "ab".repeat(32),
        created: at(0),
        last_seen: None,
        agent: true,
    };
    harness.state_mut().dispatch(AppAction::IdentityLoaded {
        identity: Identity {
            schema_version: 1,
            server_id: uuid::Uuid::new_v4(),
            server_name: "Studio".into(),
            certificate: "MIIB".into(),
            spki_sha256: "cd".repeat(32),
            created: at(0),
            listen: Listen::default(),
        },
        devices: vec![device.clone()],
        rotated: false,
    });
    harness.state_mut().dispatched.clear();
    click(&mut harness, "Settings");
    click(&mut harness, "Connections");
    click(&mut harness, "Remote devices…");
    harness.get_by_label("Remote devices");
    harness.get_by_label("Vision Pro");
    // Paired as an agent, the device carries the tag.
    harness.get_by_label("agent");
    assert!(harness.query_by_label("Stop pairing").is_none());
    click(
        &mut harness,
        "Agent (may message supervisors, decisions marked as an agent's)",
    );
    click(&mut harness, "Allow pairing for 5 minutes");
    let code = actions(&harness)
        .into_iter()
        .find_map(|a| match a {
            AppAction::OpenPairing { code, scope, agent } => {
                assert_eq!(scope, Scope::Read);
                assert!(agent, "the window pairs an agent");
                Some(code)
            }
            _ => None,
        })
        .expect("a pairing window was opened");
    assert_eq!(code.len(), 8);
    assert!(harness.state().core().pairing().is_some());
    // The code shows in two halves, as it is read aloud.
    let (a, b) = code.split_at(4);
    harness.get_by_label(format!("{a} {b}").as_str());
    // The window grew around the QR code; a frame settles its place
    // before the next click.
    harness.run_steps(2);
    // The clipboard command is in the click's own frame.
    harness.get_by_label("Copy invite").click();
    harness.step();
    let invite = harness
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|c| match c {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
        .expect("the invite went to the clipboard");
    // The invite is the page's URL, the code and key in its fragment;
    // the port is Mac-only here, so it names the loopback and says so.
    let identity = harness.state().core().identity().unwrap().clone();
    assert!(invite.starts_with("https://127.0.0.1:"), "{invite}");
    assert!(
        invite.ends_with(&format!(
            "/#code={code}&key={}&id={}",
            identity.spki_sha256, identity.server_id
        )),
        "{invite}"
    );
    harness.get_by_label(
        "The port answers this Mac only; allow devices on the local network to pair a phone",
    );
    harness.run_steps(2);
    click(&mut harness, "Stop pairing");
    assert!(actions(&harness).contains(&AppAction::ClosePairing));
    assert!(harness.state().core().pairing().is_none());
    harness.run_steps(2);
    click(&mut harness, "Revoke");
    assert!(actions(&harness).contains(&AppAction::RevokeDevice(device.id)));
    assert!(harness.state().core().devices().is_empty());
    harness.get_by_label("No device is paired.");
    click(&mut harness, "Close");
    assert!(harness.state().ui_state.remote_dialog.is_none());
}

/// The Remote devices dialog while the host's key is `problem`.
fn remote_dialog_with_key(
    problem: Option<switchboard::core::RemoteKeyProblem>,
) -> Harness<'static, SwitchboardApp> {
    use switchboard::ports::remote::{Identity, Listen};
    let (mut harness, _) = harness();
    harness.state_mut().dispatch(AppAction::IdentityLoaded {
        identity: Identity {
            schema_version: 1,
            server_id: uuid::Uuid::new_v4(),
            server_name: "Studio".into(),
            certificate: "MIIB".into(),
            spki_sha256: "cd".repeat(32),
            created: at(0),
            listen: Listen::default(),
        },
        devices: Vec::new(),
        rotated: false,
    });
    if let Some(problem) = problem {
        harness
            .state_mut()
            .dispatch(AppAction::RemoteKeyUnusable(problem));
    }
    click(&mut harness, "Settings");
    click(&mut harness, "Connections");
    click(&mut harness, "Remote devices…");
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    harness
}

const NEW_IDENTITY_COST: &str = "Every paired device will have to pair again";
const UNLOCK_FIRST: &str = "A locked Keychain may only need unlocking and a restart";

/// An unusable key says why the port is not listening for as long as it
/// is so, and its one way out asks before it ends every pairing.
#[test]
fn an_unusable_key_offers_a_new_identity_behind_a_confirmation() {
    use switchboard::core::RemoteKeyProblem;
    let problem = RemoteKeyProblem::Unparseable("key: odd".into());
    let line = "The remote port's key is in the Keychain but this build cannot read it (key: odd); the port is not listening, and no pairing was changed";
    let mut harness = remote_dialog_with_key(Some(problem));
    harness.get_by_label(line);
    assert!(harness.query_by_label_contains(NEW_IDENTITY_COST).is_none());

    click(&mut harness, "New identity…");
    harness.run_steps(2);
    harness.get_by_label_contains(NEW_IDENTITY_COST);
    assert!(harness.query_by_label_contains(UNLOCK_FIRST).is_none());
    assert!(!actions(&harness).contains(&AppAction::RemakeRemoteIdentity));

    click(&mut harness, "Cancel");
    harness.run_steps(2);
    assert!(harness.query_by_label_contains(NEW_IDENTITY_COST).is_none());
    harness.get_by_label(line);
    assert!(!actions(&harness).contains(&AppAction::RemakeRemoteIdentity));

    click(&mut harness, "New identity…");
    harness.run_steps(2);
    click(&mut harness, "Make a new identity");
    let remakes = actions(&harness)
        .into_iter()
        .filter(|a| *a == AppAction::RemakeRemoteIdentity)
        .count();
    assert_eq!(remakes, 1);
}

#[test]
fn a_key_the_keychain_would_not_give_suggests_unlocking_it_first() {
    use switchboard::core::RemoteKeyProblem;
    let mut harness =
        remote_dialog_with_key(Some(RemoteKeyProblem::Unreadable("it is locked".into())));
    click(&mut harness, "New identity…");
    harness.run_steps(2);
    harness.get_by_label_contains(UNLOCK_FIRST);
    harness.get_by_label_contains(NEW_IDENTITY_COST);
}

#[test]
fn a_good_key_offers_no_new_identity() {
    let harness = remote_dialog_with_key(None);
    harness.get_by_label("Remote devices");
    assert!(harness.query_by_label("New identity…").is_none());
    assert!(
        harness
            .query_by_label_contains("the port is not listening")
            .is_none()
    );
}

/// The Paired hosts dialog: opened from the settings menu, it looks a
/// host up, shows its key to compare, pairs with the code, and removes a
/// pairing after asking once; a host that granted `control` says this
/// Mac only reads. Every step is an action.
#[test]
#[allow(clippy::too_many_lines)] // the dialog's steps, read in order
fn paired_hosts_dialog_looks_up_pairs_and_removes_a_host() {
    use switchboard::adapters::fakes::{FakeHostLink, FakePairedHosts};
    use switchboard::core::paired_hosts::PairFlow;
    use switchboard::ports::paired_hosts::{FoundHost, PairedHost};
    use switchboard::ports::remote::Scope;
    let link = FakeHostLink::default();
    let files = FakePairedHosts::default();
    let old = PairedHost {
        server_id: uuid::Uuid::from_u128(1),
        name: "garage".into(),
        addresses: vec!["garage.local:43187".into()],
        scope: Scope::Control,
        paired: at(0),
        token_id: uuid::Uuid::from_u128(2),
        broken: None,
    };
    let found = FoundHost {
        addresses: vec!["studio.local:43187".into()],
        server_id: uuid::Uuid::from_u128(3),
        name: "studio".into(),
        spki_sha256: "ab12".repeat(16),
        pairing_open: true,
        tickets: true,
    };
    link.state().found = Some(Ok(found.clone()));
    link.state().paired = Some(Ok(PairedHost {
        server_id: found.server_id,
        name: "studio".into(),
        addresses: found.addresses.clone(),
        scope: Scope::Read,
        paired: at(0),
        token_id: uuid::Uuid::from_u128(4),
        broken: None,
    }));
    let services = Services {
        host_link: Box::new(link.clone()),
        paired_hosts: Box::new(files.clone()),
        ..fakes::services()
    };
    let (mut harness, _) = harness_sized(services, egui::vec2(1200.0, 1000.0));
    harness
        .state_mut()
        .dispatch(AppAction::PairedHostsLoaded(Ok(vec![old.clone()])));
    click(&mut harness, "Settings");
    click(&mut harness, "Connections");
    click(&mut harness, "Paired hosts…");
    harness.get_by_label(switchboard::ui::hosts::CONTROL_GRANT);
    let field = harness
        .query_all_by_role(Role::TextInput)
        .find(|n| {
            n.accesskit_node()
                .placeholder()
                .is_some_and(|p| p.starts_with("studio.local"))
        })
        .expect("the address field");
    field.focus();
    field.type_text("studio.local");
    harness.run_steps(2);
    click(&mut harness, "Look up");
    assert!(actions(&harness).contains(&AppAction::LookUpHost {
        addresses: "studio.local".into()
    }));
    assert_eq!(
        link.state().lookups,
        [vec!["studio.local:43187".to_owned()]]
    );
    harness.run_steps(2);
    // The key in groups of four, to compare with the other Mac's dialog.
    harness.get_by_label("studio — key ab12 ab12 ab12 ab12");
    let code = harness
        .query_all_by_role(Role::TextInput)
        .find(|n| n.accesskit_node().placeholder() == Some("the code it shows"))
        .expect("the code field");
    code.focus();
    code.type_text("ABCD2345");
    harness.run_steps(2);
    click(&mut harness, "Key matches, pair");
    assert!(actions(&harness).contains(&AppAction::PairHost {
        code: "ABCD2345".into()
    }));
    assert_eq!(link.state().pairs[0].spki_sha256, found.spki_sha256);
    harness.run_steps(2);
    assert_eq!(
        harness.state().core().pair_flow(),
        &PairFlow::Paired("studio".into())
    );
    harness.get_by_label("Paired with studio.");
    assert_eq!(files.state().hosts.len(), 2);
    // Remove asks once and says it ends the waits.
    let buttons: Vec<_> = harness.query_all_by_label("Remove pairing").collect();
    assert_eq!(buttons.len(), 2, "one per pairing");
    buttons[0].click();
    // The confirmation grows the window; a frame settles its place
    // before the next click.
    harness.run_steps(4);
    click(&mut harness, "Remove and end its waits");
    let removed = actions(&harness)
        .into_iter()
        .find_map(|a| match a {
            AppAction::RemoveHostPairing(id) => Some(id),
            _ => None,
        })
        .expect("a pairing removed");
    assert!([old.server_id, found.server_id].contains(&removed));
    assert_eq!(files.state().hosts.len(), 1);
    assert!(files.state().hosts.iter().all(|h| h.server_id != removed));
    harness.run_steps(4);
    click(&mut harness, "Close");
    assert!(harness.state().ui_state.hosts_dialog.is_none());
}

/// While pairing is open the dialog lists each address locked out of
/// it, and says what locks one out; with none locked, no such line.
#[test]
fn remote_devices_dialog_lists_the_addresses_locked_out_of_pairing() {
    use switchboard::ports::remote::{Identity, Listen, Scope};
    let (mut harness, _) = harness();
    harness.state_mut().dispatch(AppAction::IdentityLoaded {
        identity: Identity {
            schema_version: 1,
            server_id: uuid::Uuid::new_v4(),
            server_name: "Studio".into(),
            certificate: "MIIB".into(),
            spki_sha256: "cd".repeat(32),
            created: at(0),
            listen: Listen::default(),
        },
        devices: Vec::new(),
        rotated: false,
    });
    harness.state_mut().dispatch(AppAction::OpenPairing {
        code: "ABCD2345".into(),
        scope: Scope::Read,
        agent: false,
    });
    let locked = "Locked out: 192.168.1.9 (3 failed attempts)";
    click(&mut harness, "Settings");
    click(&mut harness, "Connections");
    click(&mut harness, "Remote devices…");
    harness.run_steps(2);
    harness.get_by_label(
        "Scan, or type the key and the code. Grants read scope. Open for five minutes. An address that sends 3 wrong codes is locked out until you reopen pairing.",
    );
    assert!(harness.query_by_label(locked).is_none(), "none locked yet");
    let ip: std::net::IpAddr = "192.168.1.9".parse().unwrap();
    for _ in 0..3 {
        harness
            .state_mut()
            .dispatch(AppAction::PairingFailedFrom(ip));
    }
    harness.state_mut().dispatch(AppAction::PairingFailedFrom(
        "192.168.1.20".parse().unwrap(),
    ));
    harness.run_steps(2);
    harness.get_by_label(locked);
    assert!(
        harness
            .query_by_label("Locked out: 192.168.1.20 (1 failed attempts)")
            .is_none(),
        "one failure is not a lockout"
    );
}

/// A harness showing one standing Claude Code agent, `ops`, whose
/// instructions file the fake holds as `text`, launched with
/// `seed_hash`.
fn standing_harness(
    text: &str,
    seed_hash: Option<&str>,
) -> (
    Harness<'static, SwitchboardApp>,
    RecordId,
    fakes::FakeStanding,
) {
    let standing = fakes::FakeStanding::default();
    let dir = PathBuf::from(fakes::FakeStanding::ROOT).join("ops");
    standing
        .files
        .lock()
        .unwrap()
        .insert(dir.clone(), text.to_owned());
    let services = Services {
        standing: Box::new(standing.clone()),
        ..fakes::services()
    };
    let (mut harness, _) = harness_on(services);
    let mut p = project("Standing agents", at(100));
    p.root = PathBuf::from(fakes::FakeStanding::ROOT);
    let mut r = record(p.id, "ops", SessionKind::Agent(AgentKind::ClaudeCode), 0);
    r.cwd = dir;
    r.standing = Some(switchboard::core::Standing {
        seed_hash: seed_hash.map(str::to_owned),
        restart_count: 2,
        handoff_at: None,
        brief_pending: false,
        ..Default::default()
    });
    let id = r.id;
    let mut ws = Workspace::new(p);
    ws.sessions = vec![r];
    harness
        .state_mut()
        .core_mut_for_seeding()
        .seed(vec![ws], Vec::new());
    showing(&mut harness, View::Session(id));
    harness.state_mut().dispatched.clear();
    (harness, id, standing)
}

#[test]
fn a_standing_agent_has_restart_and_its_restart_count() {
    let (mut harness, id, _) = standing_harness("Watch.", Some("hash-6"));
    // The count is under the header's More.
    header_more(&mut harness);
    harness.get_by_label_contains("restarted 2×");
    header_more(&mut harness);
    click(&mut harness, "Restart");
    assert!(actions(&harness).contains(&AppAction::RestartSession(id)));
}

#[test]
fn the_stale_chip_shows_only_when_the_instructions_changed() {
    let (mut harness, id, standing) = standing_harness("Watch.", Some("hash-6"));
    // The fake's hash is the text's length; the poll and the seen hash
    // agree, whenever the poll runs.
    harness.state_mut().dispatch(AppAction::StandingSeen {
        id,
        hash: Some("hash-6".into()),
        handoff_at: None,
    });
    harness.run_steps(2);
    assert!(harness.query_by_label("STALE").is_none());
    standing.files.lock().unwrap().insert(
        PathBuf::from(fakes::FakeStanding::ROOT).join("ops"),
        "Watch the builds.".into(),
    );
    harness.state_mut().dispatch(AppAction::StandingSeen {
        id,
        hash: Some("hash-17".into()),
        handoff_at: None,
    });
    harness.run_steps(2);
    harness.get_by_label("STALE");
}

#[test]
fn the_remote_control_chip_shows_only_when_it_is_requested() {
    let (mut harness, id, _) = standing_harness("Watch.", Some("hash-6"));
    harness.run_steps(2);
    assert!(harness.query_by_label("REMOTE CONTROL REQUESTED").is_none());
    harness
        .state_mut()
        .dispatch(AppAction::SetStandingRemoteControl { id, on: true });
    harness.run_steps(2);
    harness.get_by_label("REMOTE CONTROL REQUESTED");
}

#[test]
fn the_instructions_editor_saves_the_owners_text() {
    let (mut harness, id, _) = standing_harness("Watch.", Some("hash-6"));
    click(&mut harness, "Instructions");
    let field = harness.get_by_label("Your instructions");
    field.focus();
    field.type_text(" Then report.");
    harness.run_steps(2);
    click(&mut harness, "Save");
    assert!(harness.state().ui_state.standing_dialog.is_none());
    assert!(actions(&harness).iter().any(|a| matches!(
        a,
        AppAction::SaveStandingInstructions { id: i, text } if *i == id && text.contains("Then report.")
    )), "{:?}", actions(&harness));
}

// --- a standing agent's items card

/// A wait on a due time, authorized, as `wait <key> --due .. --then ..`.
fn due_wait(key: &str, due: &str, next: &str) -> switchboard_control::ItemCall {
    switchboard_control::ItemCall::Wait {
        key: key.into(),
        due: Some(due.into()),
        event: None,
        next: next.into(),
        authorized: true,
        note: None,
        ticket: None,
        host: None,
        what: None,
    }
}

/// A working set holding `ops`'s items card, `ops` a Claude Code
/// standing agent whose pane runs when `running`. Its items: two that
/// need the owner (a question, a to-do), one answered, one waiting past
/// its due time, and one closed today.
fn items_harness(running: bool) -> (Harness<'static, SwitchboardApp>, switchboard::core::SetId) {
    agent_items_harness(running, AgentKind::ClaudeCode)
}

fn agent_items_harness(
    running: bool,
    kind: AgentKind,
) -> (Harness<'static, SwitchboardApp>, switchboard::core::SetId) {
    use switchboard::core::items::{ItemStore, apply};
    use switchboard_control::{ItemCall, ItemOptionView};
    let (mut harness, _) = harness_sized(fakes::services(), egui::vec2(1400.0, 1100.0));
    let mut p = project("Standing agents", at(100));
    p.root = PathBuf::from(fakes::FakeStanding::ROOT);
    let mut r = record(p.id, "ops", SessionKind::Agent(kind), 0);
    r.cwd = PathBuf::from(fakes::FakeStanding::ROOT).join("ops");
    r.standing = Some(switchboard::core::Standing::default());
    r.activity = switchboard::core::Activity::Working;
    let id = r.id;
    let mut ws = Workspace::new(p);
    ws.sessions = vec![r];
    let host = if running {
        vec![HostStatus {
            id: HostId(id.host_name()),
            liveness: Liveness::Running {
                pid: 42,
                command: kind.label().into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]
    } else {
        Vec::new()
    };
    harness
        .state_mut()
        .core_mut_for_seeding()
        .seed(vec![ws], host);
    let now = SystemTime::now();
    let question = |title: &str| ItemCall::Open {
        parent: None,
        title: title.into(),
        body: String::new(),
        options: vec![
            ItemOptionView {
                word: "merge".into(),
                consequence: "it merges".into(),
                recommended: true,
            },
            ItemOptionView {
                word: "hold".into(),
                consequence: String::new(),
                recommended: false,
            },
        ],
        todo: false,
        links: vec![],
        detail: String::new(),
    };
    let calls = vec![
        question("Merge the branch?"),
        ItemCall::Open {
            parent: None,
            title: "Renew the domain".into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        },
        question("Deploy tonight?"),
        ItemCall::Answer {
            key: "D3".into(),
            words: "merge".into(),
        },
        question("Rotate the key?"),
        due_wait("D4", "2001-01-01T00:00:00Z", "rotate it"),
        question("Old question"),
        ItemCall::Drop {
            key: "D5".into(),
            note: None,
        },
    ];
    let mut store = ItemStore::default();
    for call in calls {
        store = apply(&store, call, now).expect("a valid call").0;
    }
    harness.state_mut().dispatch(AppAction::ItemsLoaded {
        agent: "ops".into(),
        result: Ok(Some(store)),
    });
    harness.state_mut().dispatch(AppAction::NewWorkingSet {
        name: Some("Desk".into()),
        clone_of: None,
        with: Some(PinTarget::StandingItems("ops".into())),
        columns: 24,
    });
    let set = harness.state().core().working_sets()[0].id;
    showing(&mut harness, View::WorkingSet(set));
    harness.state_mut().dispatched.clear();
    (harness, set)
}

#[test]
fn the_carousel_strip_marks_an_items_card_that_needs_the_owner() {
    let (mut harness, set) = items_harness(true);
    harness.state_mut().dispatch(AppAction::SetSetLayout {
        set,
        layout: switchboard::core::SetLayout::Carousel,
    });
    harness.run_steps(2);
    let chip = |harness: &Harness<'static, SwitchboardApp>, name: &str| {
        harness
            .query_all_by_role(Role::Button)
            .any(|n| n.accesskit_node().label().as_deref() == Some(name))
    };
    assert!(chip(&harness, "● Items · ops"));
    // Nothing for the owner: the chip loses its mark.
    harness.state_mut().dispatch(AppAction::ItemsLoaded {
        agent: "ops".into(),
        result: Ok(Some(switchboard::core::items::ItemStore::default())),
    });
    harness.run_steps(2);
    assert!(chip(&harness, "Items · ops"));
    assert!(!chip(&harness, "● Items · ops"));
}

#[test]
fn the_items_card_groups_counts_and_marks_what_is_due() {
    let (harness, _) = items_harness(true);
    harness.get_by_label("NEEDS YOU 2");
    harness.get_by_label("ANSWERED 1");
    harness.get_by_label("WAITING 1");
    harness.get_by_label("DONE TODAY 1");
    harness.get_by_label("Merge the branch?");
    harness.get_by_label("for you to do");
    harness.get_by_label("answered \"merge\", not yet carried out");
    harness.get_by_label("due");
    harness.get_by_label("then: rotate it");
    assert!(harness.query_by_label("Old question").is_none());
}

#[test]
fn the_items_card_shows_a_ticket_wait_armed_and_fired_and_a_note_that_never_fires() {
    use switchboard::core::items::{Fired, ItemState, ItemStore, TicketWait, TicketWhat, apply};
    use switchboard_control::ItemCall;
    let (mut harness, _) = items_harness(true);
    let now = SystemTime::now();
    let open = |title: &str| ItemCall::Open {
        parent: None,
        title: title.into(),
        body: String::new(),
        options: vec![],
        todo: true,
        links: vec![],
        detail: String::new(),
    };
    let noted = ItemCall::Wait {
        key: "D2".into(),
        due: None,
        event: Some("CI is green".into()),
        next: "merge".into(),
        authorized: false,
        note: None,
        ticket: None,
        host: None,
        what: None,
    };
    let mut store = ItemStore::default();
    for call in [open("Plan review"), open("Merge"), open("Deploy"), noted] {
        store = apply(&store, call, now).expect("a valid call").0;
    }
    let mut wait = |key: &str, fired: Option<Fired>| {
        let item = store.items.iter_mut().find(|i| i.key == key).unwrap();
        item.state = ItemState::Waiting;
        item.waits_on = Some(switchboard::core::items::WaitsOn {
            due: None,
            event: None,
            next: "read the plan".into(),
            authorized: false,
            ticket: Some(TicketWait {
                ticket: "8a0dd2c1".into(),
                host: None,
                what: TicketWhat::Decision,
                stage: 0,
                told: vec![],
                fired,
            }),
            due_fired: None,
            due_off: false,
        });
    };
    wait("D1", None);
    let line = "Switchboard ticket event, not the owner: D3 ticket 8a0dd2c1 parked: stuck. Then: read the plan";
    wait(
        "D3",
        Some(Fired {
            at: now,
            mark: "parked".into(),
            line: line.into(),
            sent: None,
        }),
    );
    harness.state_mut().dispatch(AppAction::ItemsLoaded {
        agent: "ops".into(),
        result: Ok(Some(store)),
    });
    harness.run_steps(2);
    harness.get_by_label("WAITING 2");
    harness.get_by_label("ANSWERED 1");
    harness.get_by_label("on ticket 8a0dd2c1 (decision)");
    // No status has answered in the harness.
    harness.get_by_label("runner not answering");
    harness.get_by_label("on CI is green (a note; does not fire)");
    harness.get_by_label(line);
    harness.get_by_label("waits to reach the agent");
}

/// A due item stays under Waiting and says whether its agent was told; a
/// ticket wait its due time ended is no longer drawn as armed.
#[test]
fn a_due_row_says_whether_its_line_reached_the_agent() {
    use switchboard::core::items::{Fired, ItemState, ItemStore, apply, apply_armed};
    use switchboard::core::items::{TicketWait, TicketWhat};
    use switchboard_control::ItemCall;
    let (mut harness, _) = items_harness(true);
    let now = SystemTime::now();
    let mut store = ItemStore::default();
    for (key, title) in [("D1", "Renew the domain"), ("D2", "Water the plants")] {
        let open = ItemCall::Open {
            parent: None,
            title: title.into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        };
        store = apply(&store, open, now).expect("a valid call").0;
        let wait = ItemCall::Wait {
            key: key.into(),
            due: Some("2026-01-05T09:00:00Z".into()),
            event: None,
            next: "tell the owner".into(),
            authorized: false,
            note: None,
            ticket: Some("8a0dd2c1".into()),
            host: None,
            what: None,
        };
        let armed = TicketWait {
            ticket: "8a0dd2c1".into(),
            host: None,
            what: TicketWhat::Decision,
            stage: 0,
            told: vec![],
            fired: None,
        };
        store = apply_armed(&store, wait, now, Some(armed)).unwrap().0;
        let item = store.items.iter_mut().find(|i| i.key == key).unwrap();
        assert_eq!(item.state, ItemState::Waiting);
        item.waits_on.as_mut().unwrap().due_fired = Some(Fired {
            at: now,
            mark: "due".into(),
            line: "a line".into(),
            sent: (key == "D2").then_some(now),
        });
    }
    harness.state_mut().dispatch(AppAction::ItemsLoaded {
        agent: "ops".into(),
        result: Ok(Some(store)),
    });
    harness.run_steps(2);
    harness.get_by_label("WAITING 2");
    assert_eq!(harness.query_all_by_label("due").count(), 2);
    harness.get_by_label("waits to reach the agent");
    harness.get_by_label("sent, not yet carried out");
    assert!(
        harness
            .query_by_label_contains("on ticket 8a0dd2c1")
            .is_none(),
        "the wait ended"
    );
}

/// A wait on a paired host names the host on the card, and says when
/// the host, or its runner, is not answering.
#[test]
fn the_items_card_names_a_paired_host_and_says_when_it_or_its_runner_is_silent() {
    use switchboard::core::items::{ItemState, ItemStore, TicketWait, TicketWhat, apply};
    use switchboard::ports::paired_hosts::{HostReport, HostTicket, PairedHost};
    use switchboard::ports::remote::Scope;
    use switchboard_control::ItemCall;
    let (mut harness, _) = items_harness(true);
    let studio = uuid::Uuid::from_u128(5);
    harness
        .state_mut()
        .dispatch(AppAction::PairedHostsLoaded(Ok(vec![PairedHost {
            server_id: studio,
            name: "studio".into(),
            addresses: vec!["studio.local:43187".into()],
            scope: Scope::Read,
            paired: at(0),
            token_id: uuid::Uuid::from_u128(6),
            broken: None,
        }])));
    let mut store = apply(
        &ItemStore::default(),
        ItemCall::Open {
            parent: None,
            title: "Plan review".into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        },
        SystemTime::now(),
    )
    .unwrap()
    .0;
    let item = &mut store.items[0];
    item.state = ItemState::Waiting;
    item.waits_on = Some(switchboard::core::items::WaitsOn {
        due: None,
        event: None,
        next: "read the plan".into(),
        authorized: false,
        ticket: Some(TicketWait {
            ticket: "8a0dd2c1".into(),
            host: Some(studio.to_string()),
            what: TicketWhat::Decision,
            stage: 0,
            told: vec![],
            fired: None,
        }),
        due_fired: None,
        due_off: false,
    });
    harness.state_mut().dispatch(AppAction::ItemsLoaded {
        agent: "ops".into(),
        result: Ok(Some(store)),
    });
    harness.run_steps(2);
    harness.get_by_label("on ticket 8a0dd2c1 on studio (decision)");
    assert!(
        harness.query_by_label("runner not answering").is_none(),
        "this Mac's runner is not the wait's"
    );
    harness.state_mut().dispatch(AppAction::HostReported {
        server_id: studio,
        report: HostReport::Silent("timed out".into()),
    });
    harness.run_steps(2);
    harness.get_by_label("host not answering");
    harness.state_mut().dispatch(AppAction::HostReported {
        server_id: studio,
        report: HostReport::Ticket {
            ticket: "8a0dd2c1".into(),
            read: HostTicket {
                connected: false,
                view: None,
            },
        },
    });
    harness.run_steps(2);
    harness.get_by_label("its runner not answering");
}

/// `calls` applied in order to an empty store, installed as `ops`'s
/// items in place of the harness's own.
fn install_items(
    harness: &mut Harness<'static, SwitchboardApp>,
    calls: Vec<switchboard_control::ItemCall>,
) {
    use switchboard::core::items::{ItemStore, apply};
    let now = SystemTime::now();
    let mut store = ItemStore::default();
    for call in calls {
        store = apply(&store, call, now).expect("a valid call").0;
    }
    harness.state_mut().dispatch(AppAction::ItemsLoaded {
        agent: "ops".into(),
        result: Ok(Some(store)),
    });
    harness.run_steps(2);
}

/// A click on a widget the card's list may have scrolled out of reach.
fn click_in_list(harness: &mut Harness<'static, SwitchboardApp>, label: &str) {
    harness.get_by_label(label).scroll_to_me();
    // The scroll animates; let it settle before clicking where it ends.
    harness.run_steps(30);
    click(harness, label);
}

/// Scrolls the card's list down until `label` is drawn in view.
fn scroll_list_to(harness: &mut Harness<'static, SwitchboardApp>, label: &str) {
    for _ in 0..300 {
        if harness.query_by_label(label).is_some() {
            return;
        }
        harness
            .query_all_by_label_contains("detail")
            .last()
            .expect("a row in view")
            .scroll_down();
        harness.run_steps(10);
    }
    panic!("{label} never came into view");
}

fn one_question(title: &str, detail: &str) -> switchboard_control::ItemCall {
    switchboard_control::ItemCall::Open {
        parent: None,
        title: title.into(),
        body: String::new(),
        options: vec![switchboard_control::ItemOptionView {
            word: "merge".into(),
            consequence: String::new(),
            recommended: false,
        }],
        todo: false,
        links: vec![],
        detail: detail.into(),
    }
}

fn amend_detail(key: &str, text: &str) -> switchboard_control::ItemCall {
    switchboard_control::ItemCall::Amend {
        key: key.into(),
        title: None,
        body: None,
        detail: Some(text.into()),
        options: vec![],
        recommend: None,
    }
}

#[test]
fn an_items_detail_and_history_open_in_place() {
    let (mut harness, _) = items_harness(true);
    let detail = format!("Why it matters\n\n{}", "lorem ipsum ".repeat(1300));
    install_items(&mut harness, vec![one_question("Merge it?", &detail)]);
    harness.get_by_label("merge");
    assert_eq!(
        harness
            .query_all_by_label_contains("Why it matters")
            .count(),
        0
    );
    click(&mut harness, "Show detail");
    harness.get_by_label("Why it matters");
    harness.get_by_label("HISTORY");
    harness.get_by_label_contains("opened: Merge it?");
    harness.get_by_label("merge");
    click(&mut harness, "Hide detail");
    assert_eq!(
        harness
            .query_all_by_label_contains("Why it matters")
            .count(),
        0
    );
    assert!(harness.query_by_label("HISTORY").is_none());
}

#[test]
fn an_answered_item_still_opens_its_history() {
    let (mut harness, _) = items_harness(true);
    install_items(
        &mut harness,
        vec![
            one_question("Merge it?", ""),
            switchboard_control::ItemCall::Answer {
                key: "D1".into(),
                words: "merge".into(),
            },
        ],
    );
    harness.get_by_label("answered \"merge\", not yet carried out");
    click(&mut harness, "Show detail");
    harness.get_by_label_contains("answered: typed \"merge\"");
}

#[test]
fn an_amended_item_is_marked_until_it_is_opened() {
    let (mut harness, _) = items_harness(true);
    install_items(
        &mut harness,
        vec![
            one_question("Merge it?", ""),
            amend_detail("D1", "New reasons"),
        ],
    );
    harness.get_by_label("amended since you last opened it");
    click(&mut harness, "Show detail");
    let seen: Vec<AppAction> = actions(&harness)
        .into_iter()
        .filter(|a| matches!(a, AppAction::ItemSeen { .. }))
        .collect();
    assert_eq!(
        seen,
        vec![AppAction::ItemSeen {
            agent: "ops".into(),
            key: "D1".into(),
        }]
    );
    harness.run_steps(2);
    assert!(
        harness
            .query_by_label("amended since you last opened it")
            .is_none()
    );
    harness.get_by_label_contains("amended: detail added");
}

#[test]
fn closed_items_are_listed_only_when_asked_and_read_only() {
    let (mut harness, _) = items_harness(true);
    assert!(harness.query_by_label("Old question").is_none());
    click_in_list(&mut harness, "Show closed (1)");
    scroll_list_to(&mut harness, "Old question");
    harness.get_by_label_contains("dropped ");
    // The open question's merge and hold, and none for the closed one.
    assert_eq!(harness.query_all_by_label("hold").count(), 1);
    let folds = harness.query_all_by_label("Show detail").count();
    harness
        .query_all_by_label("Show detail")
        .nth(folds - 1)
        .unwrap()
        .scroll_to_me();
    harness.run_steps(30);
    harness
        .query_all_by_label("Show detail")
        .nth(folds - 1)
        .unwrap()
        .click();
    harness.run_steps(2);
    harness.get_by_label_contains("opened: Old question");
    // The close line beside the state line.
    assert_eq!(harness.query_all_by_label_contains("dropped").count(), 2);
    click_in_list(&mut harness, "Hide closed");
    assert!(harness.query_by_label("Old question").is_none());
}

#[test]
fn the_closed_list_shows_more_on_request() {
    let (mut harness, _) = items_harness(true);
    let mut calls = Vec::new();
    for i in 1..=51 {
        calls.push(switchboard_control::ItemCall::Open {
            parent: None,
            title: format!("Chore {i}"),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        });
        calls.push(switchboard_control::ItemCall::Done {
            key: format!("D{i}"),
            note: None,
        });
    }
    install_items(&mut harness, calls);
    click_in_list(&mut harness, "Show closed (51)");
    scroll_list_to(&mut harness, "Chore 51");
    scroll_list_to(&mut harness, "Show more");
    assert!(harness.query_by_label("Chore 1").is_none());
    click_in_list(&mut harness, "Show more");
    scroll_list_to(&mut harness, "Chore 1");
    assert!(harness.query_by_label("Show more").is_none());
}

fn sent_items(harness: &Harness<'static, SwitchboardApp>) -> Vec<AppAction> {
    actions(harness)
        .into_iter()
        .filter(|a| {
            matches!(
                a,
                AppAction::ItemsSend { .. } | AppAction::ItemAnswer { .. }
            )
        })
        .collect()
}

/// The bounds of the one widget labelled `label`.
fn bounds_of(harness: &Harness<'static, SwitchboardApp>, label: &str) -> egui::accesskit::Rect {
    harness
        .get_by_label(label)
        .accesskit_node()
        .bounding_box()
        .expect("drawn")
}

#[test]
fn the_items_footer_starts_at_the_margin_under_the_message_box() {
    let (harness, _) = items_harness(true);
    let send = bounds_of(&harness, "Send 0 answers");
    let filter = bounds_of(&harness, "All items");
    assert!(
        (send.x0 - filter.x0).abs() < 0.5,
        "Send starts at {}, the filter at {}",
        send.x0,
        filter.x0
    );
    let message = bounds_of(&harness, "Message");
    assert!(message.y1 <= send.y0, "{message:?} runs into {send:?}");
}

#[test]
fn the_longest_send_label_wraps_inside_a_200_pt_pane() {
    use switchboard::core::{PaneContent, PaneSlot, SetLayout};
    let (mut harness, desk) = items_harness(true);
    let card = PinTarget::Session(harness.state().core().workspaces()[0].sessions[0].id);
    harness.state_mut().dispatch(AppAction::NewWorkingSet {
        name: Some("Pane".into()),
        clone_of: None,
        with: Some(card.clone()),
        columns: 24,
    });
    let sets = harness.state().core().working_sets();
    let set = sets.iter().find(|s| s.id != desk).expect("the new set").id;
    for action in [
        AppAction::SetSetLayout {
            set,
            layout: SetLayout::Carousel,
        },
        AppAction::SetPaneContent {
            set,
            card,
            slot: PaneSlot::Right,
            content: Some(PaneContent::Items("ops".into())),
        },
        AppAction::SetCarouselBar {
            set,
            slot: PaneSlot::Right,
            permille: 0,
        },
    ] {
        harness.state_mut().dispatch(action);
    }
    showing(&mut harness, View::WorkingSet(set));
    harness.run_steps(2);
    let short = bounds_of(&harness, "Send 0 answers");
    // The message box is as wide as the pane's content: 200 less the margins.
    let content = bounds_of(&harness, "Message");
    assert!((content.x1 - content.x0 - 172.0).abs() < 1.0, "{content:?}");

    let state = &mut harness.state_mut().ui_state;
    for (key, word) in [("D1", "merge"), ("D2", "done")] {
        state
            .item_staged
            .insert(("ops".into(), key.into()), word.into());
    }
    state.item_messages.insert("ops".into(), "thanks".into());
    // One frame to measure the row, one to draw it at that height.
    harness.run_steps(3);
    let long = bounds_of(&harness, "Send 2 answers + message");
    let message = bounds_of(&harness, "Message");
    assert!((long.x0 - content.x0).abs() < 0.5, "{long:?}");
    assert!(long.x1 <= content.x1 + 0.5, "{long:?} past {content:?}");
    assert!((message.x1 - content.x1).abs() < 0.5, "the card widened");
    assert!(long.y1 - long.y0 > short.y1 - short.y0, "not wrapped");
    assert!((long.y1 - short.y1).abs() < 0.5, "the row left its place");
    assert!(message.y1 <= long.y0, "{message:?} runs into {long:?}");
}

#[test]
fn chosen_options_are_sent_together_in_card_order() {
    let (mut harness, _) = items_harness(true);
    assert!(
        harness
            .get_by_label("Send 0 answers")
            .accesskit_node()
            .is_disabled()
    );
    // The to-do first, the question second: the card's order wins.
    click_in_list(&mut harness, "done");
    click_in_list(&mut harness, "merge (recommended)");
    assert!(sent_items(&harness).is_empty(), "{:?}", actions(&harness));
    let chosen = harness.get_by_label("merge (recommended)");
    assert_eq!(
        chosen.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    click(&mut harness, "Send 2 answers");
    assert_eq!(
        sent_items(&harness),
        vec![AppAction::ItemsSend {
            agent: "ops".into(),
            answers: vec![("D1".into(), "merge".into()), ("D2".into(), "done".into())],
            own: vec![],
            message: None,
        }]
    );
}

#[test]
fn a_chosen_option_is_taken_back_or_changed_by_another_tap() {
    let (mut harness, _) = items_harness(true);
    click(&mut harness, "merge (recommended)");
    harness.get_by_label("Send 1 answer");
    click(&mut harness, "merge (recommended)");
    assert!(
        harness
            .get_by_label("Send 0 answers")
            .accesskit_node()
            .is_disabled()
    );
    click(&mut harness, "merge (recommended)");
    click(&mut harness, "hold");
    click(&mut harness, "Send 1 answer");
    assert_eq!(
        sent_items(&harness),
        vec![AppAction::ItemsSend {
            agent: "ops".into(),
            answers: vec![("D1".into(), "hold".into())],
            own: vec![],
            message: None,
        }]
    );
}

#[test]
fn an_option_cannot_be_chosen_while_the_agent_is_not_running() {
    let (mut harness, _) = items_harness(false);
    let node = harness.get_by_label("merge (recommended)");
    assert!(node.accesskit_node().is_disabled());
    node.click();
    harness.run_steps(2);
    let send = harness.get_by_label("Send 0 answers");
    assert!(send.accesskit_node().is_disabled());
    send.click();
    harness.run_steps(2);
    assert!(sent_items(&harness).is_empty(), "{:?}", actions(&harness));
}

#[test]
fn a_chosen_option_waits_out_a_stop_and_is_sent_when_the_agent_runs_again() {
    let (mut harness, _) = items_harness(true);
    let ops = harness.state().core().workspaces()[0].sessions[0].id;
    let pane = |liveness| HostStatus {
        id: HostId(ops.host_name()),
        liveness,
        cwd: None,
        last_activity: None,
        title: None,
    };
    click(&mut harness, "merge (recommended)");
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![pane(Liveness::Exited {
            code: Some(0),
        })]));
    harness.run_steps(2);
    let chosen = harness.get_by_label("merge (recommended)");
    assert!(chosen.accesskit_node().is_disabled());
    assert_eq!(
        chosen.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    let send = harness.get_by_label("Send 1 answer");
    assert!(send.accesskit_node().is_disabled());
    send.click();
    harness.run_steps(2);
    assert!(sent_items(&harness).is_empty(), "{:?}", actions(&harness));

    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![pane(Liveness::Running {
            pid: 43,
            command: "claude".into(),
        })]));
    harness.run_steps(2);
    assert!(
        !harness
            .get_by_label("Send 1 answer")
            .accesskit_node()
            .is_disabled()
    );
    click(&mut harness, "Send 1 answer");
    assert_eq!(
        sent_items(&harness),
        vec![AppAction::ItemsSend {
            agent: "ops".into(),
            answers: vec![("D1".into(), "merge".into())],
            own: vec![],
            message: None,
        }]
    );
}

#[test]
fn a_to_do_is_chosen_done_and_cannot_be_while_the_agent_is_not_running() {
    let (mut harness, _) = items_harness(true);
    click_in_list(&mut harness, "done");
    click(&mut harness, "Send 1 answer");
    assert_eq!(
        sent_items(&harness),
        vec![AppAction::ItemsSend {
            agent: "ops".into(),
            answers: vec![("D2".into(), "done".into())],
            own: vec![],
            message: None,
        }]
    );

    let (mut harness, _) = items_harness(false);
    let node = harness.get_by_label("done");
    assert!(node.accesskit_node().is_disabled());
    node.click();
    harness.run_steps(2);
    assert!(sent_items(&harness).is_empty(), "{:?}", actions(&harness));
}

#[test]
fn other_opens_an_input_that_stays_chosen_while_empty_and_sends_its_text() {
    let (mut harness, _) = items_harness(true);
    assert!(harness.query_by_label("D1 in your words").is_none());
    click(&mut harness, "other");
    harness.get_by_label("D1 in your words");
    // Empty, it stays chosen and counts for nothing.
    harness.run_steps(3);
    assert_eq!(
        harness.get_by_label("other").accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    assert!(
        harness
            .get_by_label("Send 0 answers")
            .accesskit_node()
            .is_disabled()
    );
    harness.get_by_label("D1 in your words").focus();
    harness.run_steps(1);
    harness
        .get_by_label("D1 in your words")
        .type_text("ship it, but not on Friday");
    harness.run_steps(2);
    // The draft survives more frames and a host list.
    let ops = harness.state().core().workspaces()[0].sessions[0].id;
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(vec![HostStatus {
            id: HostId(ops.host_name()),
            liveness: Liveness::Running {
                pid: 42,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]));
    harness.run_steps(3);
    click(&mut harness, "Send 1 answer");
    assert_eq!(
        sent_items(&harness),
        vec![AppAction::ItemsSend {
            agent: "ops".into(),
            answers: vec![],
            own: vec![("D1".into(), "ship it, but not on Friday".into())],
            message: None,
        }]
    );
}

#[test]
fn an_own_words_field_keeps_focus_when_a_card_above_it_goes() {
    let (mut harness, _) = items_harness(true);
    install_items(
        &mut harness,
        vec![one_question("First?", ""), one_question("Second?", "")],
    );
    // The second card sits below the list's fold: scroll it in first.
    harness
        .query_all_by_label("other")
        .nth(1)
        .expect("the second item's other")
        .scroll_to_me();
    harness.run_steps(30);
    harness
        .query_all_by_label("other")
        .nth(1)
        .expect("the second item's other")
        .click();
    harness.run_steps(2);
    harness.get_by_label("D2 in your words").focus();
    harness.run_steps(1);
    harness
        .get_by_label("D2 in your words")
        .type_text("ship it");
    harness.run_steps(2);
    install_items(
        &mut harness,
        vec![
            one_question("First?", ""),
            one_question("Second?", ""),
            switchboard_control::ItemCall::Drop {
                key: "D1".into(),
                note: None,
            },
        ],
    );
    assert!(harness.query_by_label("First?").is_none());
    // No focus call here: the text lands only if the field kept it.
    harness
        .get_by_label("D2 in your words")
        .type_text(", on Monday");
    harness.run_steps(2);
    assert_eq!(
        harness
            .get_by_label("D2 in your words")
            .accesskit_node()
            .value()
            .as_deref(),
        Some("ship it, on Monday")
    );
}

#[test]
fn the_amended_mark_stays_inside_a_narrow_items_card() {
    let (mut harness, set) = items_harness(true);
    harness.state_mut().dispatch(AppAction::PlacePin {
        set,
        target: PinTarget::StandingItems("ops".into()),
        rect: switchboard::core::GridRect {
            x: 0,
            y: 0,
            w: 6,
            h: 22,
        },
    });
    harness.run_steps(2);
    let edge = message_fields(&harness)
        .first()
        .expect("the card's message field")
        .right();
    install_items(
        &mut harness,
        vec![
            one_question("Merge it?", "why"),
            amend_detail("D1", "why, again"),
        ],
    );
    let mark = harness
        .get_by_label("amended since you last opened it")
        .rect();
    assert!(
        mark.right() <= edge + 0.5,
        "the mark ends at {} past the card's field at {edge}",
        mark.right()
    );
}

#[test]
fn a_message_alone_is_sent_and_empties_the_box() {
    let (mut harness, _) = items_harness(true);
    harness.get_by_label("Message").focus();
    harness.run_steps(1);
    harness.get_by_label("Message").type_text("out after three");
    harness.run_steps(3);
    click_in_list(&mut harness, "done");
    click(&mut harness, "Send 1 answer + message");
    assert_eq!(
        sent_items(&harness),
        vec![AppAction::ItemsSend {
            agent: "ops".into(),
            answers: vec![("D2".into(), "done".into())],
            own: vec![],
            message: Some("out after three".into()),
        }]
    );
    assert!(
        harness
            .state()
            .ui_state
            .item_messages
            .get("ops")
            .is_none_or(String::is_empty)
    );

    let (mut harness, _) = items_harness(true);
    harness.get_by_label("Message").focus();
    harness.run_steps(1);
    harness.get_by_label("Message").type_text("just a note");
    harness.run_steps(2);
    click(&mut harness, "Send message");
    assert_eq!(
        sent_items(&harness),
        vec![AppAction::ItemsSend {
            agent: "ops".into(),
            answers: vec![],
            own: vec![],
            message: Some("just a note".into()),
        }]
    );
}

// --- local network

const OUTLIVED: &str = "Programs under the running tmux server may have lost local network access";

/// A server that outlived its app: a toast that opens a dialog naming
/// what a restart ends, with a button that opens the restart's own
/// confirmation, and a Dismiss that leaves the Settings button.
#[test]
fn an_outlived_server_shows_a_toast_a_dialog_with_the_cost_and_a_settings_button() {
    let (mut harness, _) = harness();
    harness
        .state_mut()
        .watch_local_network("switchboard-test-444");
    harness
        .state_mut()
        .dispatch(AppAction::HostServerOutlived(7));
    harness.run_steps(2);
    harness.get_by_label(OUTLIVED);
    click(&mut harness, "What to do…");
    harness.get_by_label_contains("already running when Switchboard started");
    // The seed runs one shell, which waits on the owner.
    harness.get_by_label_contains(
        "It ends 1 running session: 0 agents, 1 shell, 0 services, 0 commands; 0 mid-turn, 1 waiting on you.",
    );
    assert!(harness.query_by_label_contains("kill-server").is_none());
    harness.get_by_label_contains("Privacy & Security, Local Network");
    click(&mut harness, "Close");
    assert!(harness.query_by_label("Restart tmux server…").is_none());

    click(&mut harness, "Dismiss");
    assert!(actions(&harness).contains(&AppAction::DismissLanNotice));
    assert!(harness.query_by_label(OUTLIVED).is_none());
    click(&mut harness, "Settings");
    click(&mut harness, "Connections");
    click(&mut harness, "Local network…");
    harness.get_by_label_contains("already running when Switchboard started");
}

/// The Local network dialog's restart button opens the confirmation the
/// Settings menu opens, and never restarts anything itself.
#[test]
fn the_local_network_dialog_opens_the_restart_confirmation() {
    let (mut harness, _) = harness();
    harness
        .state_mut()
        .watch_local_network("switchboard-test-444");
    harness
        .state_mut()
        .dispatch(AppAction::HostServerOutlived(7));
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    click(&mut harness, "What to do…");
    click(&mut harness, "Restart tmux server…");
    assert!(!actions(&harness).contains(&AppAction::RestartHost));
    assert!(harness.state().ui_state.confirm_host_restart);
    // The confirmation is drawn before the Local network dialog, so it
    // opens a frame later, and a new window sits out its sizing frame.
    harness.run_steps(2);
    harness.get_by_label(
        "Every session, shell, command and service Switchboard runs on this Mac ends.",
    );
    assert!(
        harness
            .query_by_label_contains("already running when Switchboard started")
            .is_none(),
        "the Local network dialog gives way"
    );
    click(&mut harness, "Cancel");
    assert!(!actions(&harness).contains(&AppAction::RestartHost));
    assert!(harness.query_by_label(RESTART_BODY).is_none());
}

/// The notice and its dialog belong to the main window: popping
/// Dispatch out adds no second toast whose dialog would open elsewhere.
#[test]
fn a_popped_out_dispatch_window_shows_no_local_network_toast() {
    let (mut harness, _) = harness();
    harness
        .state_mut()
        .watch_local_network("switchboard-test-444");
    harness
        .state_mut()
        .dispatch(AppAction::HostServerOutlived(7));
    harness.state_mut().dispatch(AppAction::PopOutDispatch);
    harness.run_steps(2);
    // The headless harness embeds the second window in the first, where
    // a second toast shares the first's widget ids: only the paint list
    // shows both.
    let painted = harness
        .output()
        .shapes
        .iter()
        .filter(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == OUTLIVED))
        .count();
    assert_eq!(painted, 1);
}

/// A report without a surviving server says what was seen and nothing
/// of a restart, proven or not.
#[test]
fn a_reported_refusal_without_an_outlived_server_gives_no_cure() {
    for (control, toast, evidence) in [
        (
            false,
            "A session could not reach 192.0.2.1:43187",
            "could not reach it either",
        ),
        (
            true,
            "A session was refused the local network",
            "while /usr/bin/nc reached it",
        ),
    ] {
        let (mut harness, _) = harness();
        harness
            .state_mut()
            .watch_local_network("switchboard-test-444");
        harness.state_mut().dispatch(AppAction::LanRefused {
            target: "192.0.2.1:43187".into(),
            control,
        });
        harness.run_steps(2);
        harness.get_by_label(toast);
        click(&mut harness, "What to do…");
        harness.get_by_label_contains(evidence);
        assert!(harness.query_by_label_contains("Restarting").is_none());
        assert!(harness.query_by_label_contains("kill-server").is_none());
        assert!(harness.query_by_label_contains("It ends").is_none());
        assert!(harness.query_by_label("Restart tmux server…").is_none());
    }
}

/// While an update is ready and sessions run, the update flow says the
/// surviving server may lose local network access.
#[test]
fn a_ready_update_warns_that_running_sessions_may_lose_the_local_network() {
    let (mut harness, _) = harness();
    harness
        .state_mut()
        .watch_local_network("switchboard-test-444");
    let release = switchboard::ports::updates::Release {
        version: "9.9.9".into(),
        notes: String::new(),
        asset_url: "https://x/Switchboard.zip".into(),
        asset_name: "Switchboard.zip".into(),
        digest_url: None,
        published_at: None,
    };
    harness
        .state_mut()
        .dispatch(AppAction::UpdateChecked(Ok(Some(release))));
    harness.state_mut().dispatch(AppAction::DownloadUpdate);
    frames_until(&mut harness, "the update to be staged", |h| {
        matches!(
            h.state().core().update(),
            switchboard::core::updates::UpdateState::Ready { .. }
        )
    });
    click(&mut harness, "Settings");
    click(&mut harness, "System & updates");
    harness.get_by_label("9.9.9 is ready");
    harness.get_by_label(
        "Sessions keep running through the update, but may lose local network access until the tmux server is restarted, which ends 1 running session.",
    );
}

/// The labels of every link on screen.
fn link_labels(harness: &Harness<'static, SwitchboardApp>) -> Vec<String> {
    harness
        .query_all_by_role(Role::Link)
        .filter_map(|n| n.accesskit_node().label())
        .collect()
}

fn click_link(harness: &mut Harness<'static, SwitchboardApp>, label: &str) {
    harness
        .query_all_by_role(Role::Link)
        .find(|n| n.accesskit_node().label().as_deref() == Some(label))
        .unwrap_or_else(|| panic!("no link {label}"))
        .click();
    harness.run_steps(2);
}

/// A Claude session working in a temp directory that holds
/// `notes/plan.md` and `config/.env`, alone on a hand set, its answer
/// naming both.
fn answer_naming_files() -> (
    Harness<'static, SwitchboardApp>,
    tempfile::TempDir,
    RecordId,
    switchboard::core::SetId,
) {
    let (mut harness, ids) = harness();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("notes")).unwrap();
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    std::fs::write(dir.path().join("notes/plan.md"), "# The plan\n\nShip it.").unwrap();
    std::fs::write(dir.path().join("config/.env"), "TOKEN=x").unwrap();
    let id = seed_claude_at(&mut harness, &ids, Some(dir.path().to_path_buf()));
    let mut conversation = two_turns();
    conversation.turns[1].final_text = "See `notes/plan.md` and `config/.env`.".into();
    harness.state_mut().conversations.seed(id, conversation);
    harness.state_mut().core_mut_for_seeding().dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::Session(id)),
            columns: 30,
        },
        switchboard::core::Clock::at(1),
    );
    let set = first_set(&harness);
    harness.set_size(egui::vec2(1400.0, 900.0));
    showing(&mut harness, View::WorkingSet(set));
    harness.state_mut().dispatched.clear();
    (harness, dir, id, set)
}

#[test]
fn a_file_in_a_session_cards_answer_is_a_link_and_a_dotenv_file_is_not() {
    let (mut harness, dir, id, set) = answer_naming_files();
    assert_eq!(link_labels(&harness), vec!["notes/plan.md".to_owned()]);
    // While arranging, the card is disabled and the link takes no click.
    click(&mut harness, "Arrange");
    click_link(&mut harness, "notes/plan.md");
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::OpenFileLink { .. })),
        "{:?}",
        actions(&harness)
    );
    click(&mut harness, "Done");
    harness.state_mut().dispatched.clear();
    click_link(&mut harness, "notes/plan.md");
    let path = dir.path().join("notes/plan.md");
    assert!(
        actions(&harness).contains(&AppAction::OpenFileLink {
            set,
            from: PinTarget::Session(id),
            path: path.clone(),
            line: None,
        }),
        "{:?}",
        actions(&harness)
    );
    // With no document card on the set it opens the document view.
    assert!(matches!(
        harness.state().core().view(),
        View::Document(_, p) if p == path
    ));
}

#[test]
fn a_document_card_is_added_from_the_header_and_follows_a_link() {
    let (mut harness, dir, id, set) = answer_naming_files();
    click(&mut harness, "Add document card");
    assert!(actions(&harness).contains(&AppAction::AddToWorkingSet {
        set,
        target: PinTarget::ActiveDocument,
        columns: harness.state().ui_state.working_set_columns,
    }));
    // One per set: the button goes once the card is on.
    assert!(harness.query_by_label("Add document card").is_none());
    harness.get_by_label("Click a file path on another card to read it here.");

    click_link(&mut harness, "notes/plan.md");
    let path = dir.path().join("notes/plan.md");
    assert!(actions(&harness).contains(&AppAction::OpenFileLink {
        set,
        from: PinTarget::Session(id),
        path: path.clone(),
        line: None,
    }));
    // The set stays on screen and the card shows the file.
    assert_eq!(harness.state().core().view(), View::WorkingSet(set));
    harness.run_steps(2);
    harness.get_by_label("plan.md");
    harness.get_by_label_contains("Ship it.");

    // Open goes to the full document view. The session card has an
    // Open of its own; the document card is right of it.
    harness.state_mut().dispatched.clear();
    harness
        .query_all_by_label("Open")
        .max_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
        .unwrap()
        .click();
    harness.run_steps(2);
    assert!(
        actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::ShowDocument(_, p) if *p == path)),
        "{:?}",
        actions(&harness)
    );
    showing(&mut harness, View::WorkingSet(set));

    // A deleted file keeps its card and says it cannot be read.
    // The card rereads its file on the preview's half-second check.
    std::fs::remove_file(&path).unwrap();
    frames_until(&mut harness, "the missing file's note", |h| {
        h.query_by_label_contains("Cannot read this file").is_some()
    });
    assert!(
        harness.state().core().working_sets()[0]
            .items
            .iter()
            .any(|i| i.target == PinTarget::ActiveDocument)
    );
}

/// A standing agent `ops` whose project root is a temp directory, with
/// `plan.md` at the root and `todo.md` only in the agent's own
/// directory; one open item whose body names the first and whose detail
/// names the second; its items card alone on a set.
fn items_naming_files() -> (
    Harness<'static, SwitchboardApp>,
    tempfile::TempDir,
    switchboard::core::SetId,
) {
    use switchboard::core::items::{ItemStore, apply};
    use switchboard_control::ItemCall;
    let (mut harness, _) = harness_sized(fakes::services(), egui::vec2(1400.0, 1100.0));
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("ops")).unwrap();
    std::fs::write(dir.path().join("plan.md"), "# Plan").unwrap();
    std::fs::write(dir.path().join("ops/todo.md"), "# Todo").unwrap();
    let mut p = project("Standing agents", at(100));
    p.root = dir.path().to_path_buf();
    let mut r = record(p.id, "ops", SessionKind::Agent(AgentKind::ClaudeCode), 0);
    r.cwd = dir.path().join("ops");
    r.standing = Some(switchboard::core::Standing::default());
    let mut ws = Workspace::new(p);
    ws.sessions = vec![r];
    harness
        .state_mut()
        .core_mut_for_seeding()
        .seed(vec![ws], Vec::new());
    let call = ItemCall::Open {
        parent: None,
        title: "Read the plan".into(),
        body: "It is in plan.md now.".into(),
        options: vec![],
        todo: true,
        links: vec![],
        detail: "The steps are in `todo.md`.".into(),
    };
    let store = apply(&ItemStore::default(), call, SystemTime::now())
        .expect("a valid call")
        .0;
    harness.state_mut().dispatch(AppAction::ItemsLoaded {
        agent: "ops".into(),
        result: Ok(Some(store)),
    });
    harness.state_mut().dispatch(AppAction::NewWorkingSet {
        name: Some("Desk".into()),
        clone_of: None,
        with: Some(PinTarget::StandingItems("ops".into())),
        columns: 24,
    });
    let set = harness.state().core().working_sets()[0].id;
    showing(&mut harness, View::WorkingSet(set));
    harness.state_mut().dispatched.clear();
    (harness, dir, set)
}

#[test]
fn a_file_in_an_items_body_or_detail_is_a_link_resolved_under_the_root_then_the_agents_directory() {
    let (mut harness, dir, set) = items_naming_files();
    let from = PinTarget::StandingItems("ops".into());
    assert_eq!(link_labels(&harness), vec!["plan.md".to_owned()]);
    click_link(&mut harness, "plan.md");
    assert!(
        actions(&harness).contains(&AppAction::OpenFileLink {
            set,
            from: from.clone(),
            path: dir.path().join("plan.md"),
            line: None,
        }),
        "{:?}",
        actions(&harness)
    );
    showing(&mut harness, View::WorkingSet(set));
    click(&mut harness, "Show detail");
    harness.state_mut().dispatched.clear();
    click_link(&mut harness, "todo.md");
    assert!(
        actions(&harness).contains(&AppAction::OpenFileLink {
            set,
            from,
            path: dir.path().join("ops/todo.md"),
            line: None,
        }),
        "{:?}",
        actions(&harness)
    );
}

/// The claude agent and the codex agent on a working set drawn as a
/// carousel, the plain message box on, the claude agent shown; the
/// set's id, the claude agent's and the codex agent's.
fn carousel_of_two(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
) -> (switchboard::core::SetId, RecordId, RecordId) {
    carousel_of_two_at(harness, ids, None)
}

/// [`carousel_of_two`], the claude agent working in `cwd` when given.
fn carousel_of_two_at(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
    cwd: Option<PathBuf>,
) -> (switchboard::core::SetId, RecordId, RecordId) {
    plain_message_box(harness);
    let claude = seed_claude_at(harness, ids, cwd);
    let core = harness.state_mut().core_mut_for_seeding();
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::Session(claude)),
            columns: 30,
        },
        switchboard::core::Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    for action in [
        AppAction::AddToWorkingSet {
            set,
            target: PinTarget::Session(ids.agent),
            columns: 30,
        },
        AppAction::SetSetLayout {
            set,
            layout: switchboard::core::SetLayout::Carousel,
        },
    ] {
        core.dispatch(action, switchboard::core::Clock::at(2));
    }
    harness.set_size(egui::vec2(1600.0, 900.0));
    showing(harness, View::WorkingSet(set));
    harness.state_mut().dispatched.clear();
    (set, claude, ids.agent)
}

/// Open the shown card's pane `slot` with `content`, as the chooser does.
fn pane_with(
    harness: &mut Harness<'static, SwitchboardApp>,
    set: switchboard::core::SetId,
    slot: switchboard::core::PaneSlot,
    content: switchboard::core::PaneContent,
) {
    let card = harness.state().core().active_card(set).unwrap();
    harness.state_mut().dispatch(AppAction::SetPaneContent {
        set,
        card,
        slot,
        content: Some(content),
    });
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
}

fn message_fields(harness: &Harness<'static, SwitchboardApp>) -> Vec<egui::Rect> {
    harness
        .query_all_by_role_and_label(Role::MultilineTextInput, "Message")
        .map(|n| n.rect())
        .collect()
}

#[test]
fn the_header_switches_a_set_to_a_carousel_with_a_strip_that_marks_waiting() {
    let (mut harness, ids) = harness();
    let (id, shell) = working_set_of_two(&mut harness, &ids);
    let set = first_set(&harness);
    click(&mut harness, "Carousel");
    assert!(actions(&harness).contains(&AppAction::SetSetLayout {
        set,
        layout: switchboard::core::SetLayout::Carousel,
    }));
    // The shown card is the session's own page, not the grid's card.
    assert!(harness.query_by_label("Line to send").is_none());
    harness.get_by_label("Expand activity");
    harness.get_by_label("Grid");
    let chip = |harness: &Harness<'static, SwitchboardApp>, name: &str| {
        harness
            .query_all_by_role(Role::Button)
            .any(|n| n.accesskit_node().label().as_deref() == Some(name))
    };
    assert!(chip(&harness, "build") && chip(&harness, "claude-agent"));
    // A chip's click shows its card.
    harness
        .query_all_by_role(Role::Button)
        .find(|n| n.accesskit_node().label().as_deref() == Some("build"))
        .unwrap()
        .click();
    harness.run_steps(2);
    assert_eq!(
        harness.state().core().active_card(set),
        Some(PinTarget::Session(shell))
    );
    // A session waiting on the user is marked on its chip.
    harness
        .state_mut()
        .dispatch(AppAction::Events(vec![SessionEvent {
            at: at(5),
            seq: 0,
            record_id: Some(id),
            provider_session_id: None,
            cwd: None,
            transcript_path: None,
            kind: EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            source: None,
        }]));
    harness.run_steps(2);
    assert!(harness.state().core().counts_as_waiting(id));
    assert!(chip(&harness, "● claude-agent"));
    assert!(!chip(&harness, "● build"));
    click(&mut harness, "Next waiting · 1");
    assert_eq!(
        harness.state().core().active_card(set),
        Some(PinTarget::Session(id))
    );
}

#[test]
fn a_carousel_draws_a_session_in_the_card_and_another_in_a_pane() {
    let (mut harness, ids) = harness();
    let (set, claude, codex) = carousel_of_two(&mut harness, &ids);
    assert_eq!(message_fields(&harness).len(), 1);
    pane_with(
        &mut harness,
        set,
        switchboard::core::PaneSlot::Right,
        switchboard::core::PaneContent::Session(codex),
    );
    // Each region's session view is whole: two message boxes, the
    // pane's to the right of the card's.
    let fields = message_fields(&harness);
    assert_eq!(fields.len(), 2, "both message fields: {fields:?}");
    assert!(fields[0].right() < fields[1].left() || fields[1].right() < fields[0].left());
    // Only the card offers the raw pane.
    assert_eq!(harness.query_all_by_label("Terminal").count(), 1);
    // The chooser never offers the card's own session.
    pane_with(
        &mut harness,
        set,
        switchboard::core::PaneSlot::Right,
        switchboard::core::PaneContent::Edited,
    );
    click(&mut harness, "Change");
    harness.get_by_label("Files this session edited");
    let offered: Vec<String> = harness
        .query_all_by_role(Role::Button)
        .filter_map(|n| n.accesskit_node().label())
        .collect();
    assert!(offered.contains(&"codex-agent".to_owned()), "{offered:?}");
    // The strip's chip names the card; the chooser does not offer it.
    assert_eq!(
        offered.iter().filter(|l| *l == "claude-agent").count(),
        1,
        "{offered:?}"
    );
    assert_eq!(
        harness.state().core().active_card(set),
        Some(PinTarget::Session(claude))
    );
}

#[test]
fn a_path_in_a_carousel_session_goes_to_the_set() {
    let (mut harness, ids) = harness();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.md"), "# Notes\n").unwrap();
    let (set, claude, _) = carousel_of_two_at(&mut harness, &ids, Some(dir.path().to_path_buf()));
    let mut conversation = two_turns();
    conversation.turns[1].final_text = "See `notes.md` for it.".into();
    harness.state_mut().conversations.seed(claude, conversation);
    harness.run_steps(2);
    harness
        .query_all_by_role(Role::Link)
        .find(|n| n.accesskit_node().label().as_deref() == Some("notes.md"))
        .expect("the path is a link")
        .click();
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::OpenFileLink {
        set,
        from: PinTarget::Session(claude),
        path: dir.path().join("notes.md"),
        line: None,
    }));
    // It opened in the right pane, and the view stayed on the set.
    assert_eq!(harness.state().core().view(), View::WorkingSet(set));
    let panes = harness.state().core().working_set(set).unwrap().panes[0].clone();
    assert!(panes.right.open);
}

#[test]
fn carousel_chords_work_in_a_text_field_and_bare_keys_do_not() {
    let (mut harness, ids) = harness();
    let (set, _, codex) = carousel_of_two(&mut harness, &ids);
    harness
        .get_by_role_and_label(Role::MultilineTextInput, "Message")
        .focus();
    harness.run_steps(2);
    for key in [egui::Key::L, egui::Key::H, egui::Key::Y] {
        harness.key_press(key);
        harness.run_steps(2);
    }
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::StepCard(_) | AppAction::NextWaitingCard)),
        "bare keys are typing: {:?}",
        actions(&harness)
    );
    harness.key_press_modifiers(
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::L,
    );
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::TogglePane {
        set,
        slot: switchboard::core::PaneSlot::Right,
    }));
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::CloseBracket);
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::StepCard(
        switchboard::ports::controller::Direction::Right
    )));
    assert_eq!(
        harness.state().core().active_card(set),
        Some(PinTarget::Session(codex))
    );
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::OpenBracket);
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::StepCard(
        switchboard::ports::controller::Direction::Left
    )));
}

#[test]
fn i_in_a_carousel_focuses_the_cards_message_box_not_the_panes() {
    let (mut harness, ids) = harness();
    let (set, _, codex) = carousel_of_two(&mut harness, &ids);
    pane_with(
        &mut harness,
        set,
        switchboard::core::PaneSlot::Left,
        switchboard::core::PaneContent::Session(codex),
    );
    harness.key_press(egui::Key::I);
    harness.run_steps(3);
    let fields: Vec<(egui::Rect, bool)> = harness
        .query_all_by_role_and_label(Role::MultilineTextInput, "Message")
        .map(|n| (n.rect(), n.is_focused()))
        .collect();
    assert_eq!(fields.len(), 2);
    // The pane is on the left, so the card's field is the right one.
    let card = fields
        .iter()
        .max_by(|a, b| a.0.left().total_cmp(&b.0.left()))
        .unwrap();
    assert!(card.1, "the card's field has focus: {fields:?}");
    // Keys type now: L moves nothing.
    harness.key_press(egui::Key::L);
    harness.run_steps(2);
    assert!(
        !actions(&harness)
            .iter()
            .any(|a| matches!(a, AppAction::StepCard(_)))
    );
}

#[test]
fn dragging_a_carousel_bar_saves_its_place_once_on_release() {
    let (mut harness, ids) = harness();
    let (set, _, _) = carousel_of_two(&mut harness, &ids);
    harness.state_mut().dispatch(AppAction::TogglePane {
        set,
        slot: switchboard::core::PaneSlot::Left,
    });
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    let bar = harness
        .get_by_role_and_label(Role::Splitter, "Resize left pane")
        .rect();
    let from = bar.center();
    drag(&mut harness, from, egui::pos2(from.x + 150.0, from.y));
    let saved: Vec<u32> = actions(&harness)
        .iter()
        .filter_map(|a| match a {
            AppAction::SetCarouselBar { permille, .. } => Some(*permille),
            _ => None,
        })
        .collect();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let ws = harness.state().core().working_set(set).unwrap().clone();
    assert!(ws.left_permille > switchboard::core::WorkingSet::default_bar_permille());
    let moved = harness
        .get_by_role_and_label(Role::Splitter, "Resize left pane")
        .rect();
    assert!(moved.center().x > from.x + 100.0, "{moved:?}");
}

#[test]
fn a_narrow_carousel_folds_a_pane_and_keeps_it() {
    let (mut harness, ids) = harness();
    let (set, _, codex) = carousel_of_two(&mut harness, &ids);
    pane_with(
        &mut harness,
        set,
        switchboard::core::PaneSlot::Right,
        switchboard::core::PaneContent::Session(codex),
    );
    harness.state_mut().dispatch(AppAction::TogglePane {
        set,
        slot: switchboard::core::PaneSlot::Left,
    });
    harness.set_size(egui::vec2(900.0, 800.0));
    harness.run_steps(3);
    harness.get_by_label("The right pane is folded: widen the window to see it.");
    assert!(harness.query_by_label("Resize right pane").is_none());
    harness.get_by_label("Resize left pane");
    let ws = harness.state().core().working_set(set).unwrap().clone();
    let panes = ws
        .panes_of(&PinTarget::Session(ws_card(&harness, set)))
        .unwrap();
    assert!(panes.right.open);
    assert_eq!(
        panes.right.content,
        Some(switchboard::core::PaneContent::Session(codex))
    );
    harness.set_size(egui::vec2(1600.0, 800.0));
    harness.run_steps(3);
    harness.get_by_label("Resize right pane");
}

/// A pane's toggle on the strip: whether it is drawn selected (the
/// pane open; egui reports a selected button as toggled) and whether it
/// is disabled.
fn pane_toggle(harness: &Harness<'static, SwitchboardApp>, name: &str) -> (bool, bool) {
    let node = harness.get_by_role_and_label(Role::Button, name);
    let node = node.accesskit_node();
    (
        node.toggled() == Some(egui::accesskit::Toggled::True),
        node.is_disabled(),
    )
}

#[test]
fn a_pane_toggle_is_selected_while_its_pane_is_open() {
    let (mut harness, ids) = harness();
    let (set, _, codex) = carousel_of_two(&mut harness, &ids);
    harness.run_steps(2);
    assert_eq!(pane_toggle(&harness, "Left pane"), (false, false));
    pane_with(
        &mut harness,
        set,
        switchboard::core::PaneSlot::Left,
        switchboard::core::PaneContent::Session(codex),
    );
    assert_eq!(pane_toggle(&harness, "Left pane"), (true, false));
    assert_eq!(pane_toggle(&harness, "Right pane"), (false, false));
}

#[test]
fn a_pane_toggle_opens_and_closes_its_pane() {
    use switchboard::core::PaneSlot;
    let (mut harness, ids) = harness();
    let (set, _, _) = carousel_of_two(&mut harness, &ids);
    harness.run_steps(2);
    let open = |harness: &Harness<'static, SwitchboardApp>, slot: PaneSlot| {
        let ws = harness.state().core().working_set(set).unwrap().clone();
        ws.panes_of(&PinTarget::Session(ws_card(harness, set)))
            .is_some_and(|p| p.slot(slot).open)
    };
    for (name, slot) in [
        ("Left pane", PaneSlot::Left),
        ("Right pane", PaneSlot::Right),
    ] {
        assert!(!open(&harness, slot));
        harness.get_by_role_and_label(Role::Button, name).click();
        harness.run_steps(2);
        assert!(actions(&harness).contains(&AppAction::TogglePane { set, slot }));
        assert!(open(&harness, slot), "{name}");
        assert_eq!(pane_toggle(&harness, name), (true, false));
        harness.state_mut().dispatched.clear();
    }
    harness
        .get_by_role_and_label(Role::Button, "Left pane")
        .click();
    harness.run_steps(2);
    assert!(!open(&harness, PaneSlot::Left));
}

#[test]
fn a_folded_pane_toggle_is_selected_and_disabled() {
    use switchboard::core::PaneSlot;
    let (mut harness, ids) = harness();
    let (set, _, codex) = carousel_of_two(&mut harness, &ids);
    pane_with(
        &mut harness,
        set,
        PaneSlot::Right,
        switchboard::core::PaneContent::Session(codex),
    );
    harness.state_mut().dispatch(AppAction::TogglePane {
        set,
        slot: PaneSlot::Left,
    });
    harness.set_size(egui::vec2(900.0, 800.0));
    harness.run_steps(3);
    harness.get_by_label("The right pane is folded: widen the window to see it.");
    assert_eq!(pane_toggle(&harness, "Right pane"), (true, true));
    assert_eq!(pane_toggle(&harness, "Left pane"), (true, false));
    let before = harness.state().core().working_set(set).unwrap().clone();
    harness.state_mut().dispatched.clear();
    harness
        .get_by_role_and_label(Role::Button, "Right pane")
        .click();
    harness.run_steps(2);
    assert!(actions(&harness).is_empty(), "{:?}", actions(&harness));
    assert_eq!(*harness.state().core().working_set(set).unwrap(), before);
}

#[test]
fn a_refused_pane_toggle_is_disabled() {
    use switchboard::core::{PaneContent, PaneSlot};
    let (mut harness, ids) = harness();
    let (set, _, codex) = carousel_of_two(&mut harness, &ids);
    // The left pane keeps the codex session, closed; the right shows it.
    pane_with(
        &mut harness,
        set,
        PaneSlot::Left,
        PaneContent::Session(codex),
    );
    harness.state_mut().dispatch(AppAction::TogglePane {
        set,
        slot: PaneSlot::Left,
    });
    pane_with(
        &mut harness,
        set,
        PaneSlot::Right,
        PaneContent::Session(codex),
    );
    assert_eq!(pane_toggle(&harness, "Left pane"), (false, true));
    harness.state_mut().dispatched.clear();
    harness
        .get_by_role_and_label(Role::Button, "Left pane")
        .click();
    harness.run_steps(2);
    assert!(actions(&harness).is_empty(), "{:?}", actions(&harness));
}

#[test]
fn an_empty_carousel_has_no_pane_toggles() {
    let (mut harness, _) = harness();
    let core = harness.state_mut().core_mut_for_seeding();
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: None,
            columns: 30,
        },
        switchboard::core::Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    core.dispatch(
        AppAction::SetSetLayout {
            set,
            layout: switchboard::core::SetLayout::Carousel,
        },
        switchboard::core::Clock::at(2),
    );
    showing(&mut harness, View::WorkingSet(set));
    harness.run_steps(2);
    assert!(harness.query_by_label("Left pane").is_none());
    assert!(harness.query_by_label("Right pane").is_none());
}

fn ws_card(harness: &Harness<'static, SwitchboardApp>, set: switchboard::core::SetId) -> RecordId {
    match harness.state().core().active_card(set) {
        Some(PinTarget::Session(id)) => id,
        other => panic!("not a session: {other:?}"),
    }
}

#[test]
fn a_popped_out_card_in_a_carousel_points_to_its_window() {
    let (mut harness, ids) = harness();
    let (_, claude, _) = carousel_of_two(&mut harness, &ids);
    harness.state_mut().dispatch(AppAction::PopOut(claude));
    harness.run_steps(2);
    harness.get_by_label("This session is open in its own window.");
    harness.get_by_label("Show its window");
}

/// The main window is told once, on its first frame, to make its
/// `NSWindow` opaque, so newer macOS does not draw its title bar
/// see-through; later frames send nothing. The harness runs its first
/// frames while it is built, so that frame's output is gone by now and
/// the flag stands for it; the harness has no `NSWindow`, so the command
/// does nothing here.
#[test]
fn main_window_is_made_opaque_once_on_the_first_frame() {
    let (mut harness, _) = harness();
    let sent = |harness: &Harness<'static, SwitchboardApp>| {
        harness
            .output()
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(0, |out| {
                out.commands
                    .iter()
                    .filter(|c| **c == egui::ViewportCommand::Transparent(false))
                    .count()
            })
    };
    assert!(harness.state().ui_state.opaque_sent);
    for _ in 0..2 {
        harness.step();
        assert_eq!(sent(&harness), 0, "sent again on a later frame");
    }
    // Cleared, as on a fresh launch, the next frame sends it to the root.
    harness.state_mut().ui_state.opaque_sent = false;
    harness.step();
    assert_eq!(sent(&harness), 1);
    assert!(harness.state().ui_state.opaque_sent);
}

// ---- the window-size script line -----------------------------------------

/// A harness that has run `script` with no frame state and an empty
/// display list, so nothing depends on the machine's displays.
fn sized_harness(script: &str) -> Harness<'static, SwitchboardApp> {
    let (mut harness, _) = harness();
    let state = &mut harness.state_mut().ui_state;
    state.displays = Some(Vec::new());
    state.first_frame = None;
    state.main_frame = None;
    switchboard::script::run(harness.state_mut(), script);
    harness
}

/// One frame with the window at outer `(x, y)` and inner size `(w, h)`;
/// the viewport commands it sent to the root. The outer rect is a title
/// bar of 32 taller than the inner one.
fn sized_step(
    harness: &mut Harness<'static, SwitchboardApp>,
    (x, y, w, h): (f32, f32, f32, f32),
) -> Vec<egui::ViewportCommand> {
    let viewport = harness
        .input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default();
    viewport.outer_rect = Some(egui::Rect::from_min_size(
        egui::pos2(x, y),
        egui::vec2(w, h + 32.0),
    ));
    viewport.inner_rect = Some(egui::Rect::from_min_size(
        egui::pos2(x, y + 32.0),
        egui::vec2(w, h),
    ));
    harness.step();
    harness
        .output()
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|out| out.commands.clone())
        .unwrap_or_default()
}

fn inner_sizes(commands: &[egui::ViewportCommand]) -> Vec<egui::Vec2> {
    commands
        .iter()
        .filter_map(|c| match c {
            egui::ViewportCommand::InnerSize(v) => Some(*v),
            _ => None,
        })
        .collect()
}

fn outer_positions(commands: &[egui::ViewportCommand]) -> Vec<egui::Pos2> {
    commands
        .iter()
        .filter_map(|c| match c {
            egui::ViewportCommand::OuterPosition(p) => Some(*p),
            _ => None,
        })
        .collect()
}

#[test]
fn window_size_line_asks_for_the_inner_size_and_no_position_with_nothing_saved() {
    let mut harness = sized_harness("window-size 800 600");
    assert_eq!(harness.state().ui_state.window_size, Some((800, 600)));
    let commands = sized_step(&mut harness, (0.0, 25.0, 1000.0, 700.0));
    assert_eq!(inner_sizes(&commands), vec![egui::vec2(800.0, 568.0)]);
    assert!(outer_positions(&commands).is_empty());
    // At the size asked for, nothing more is sent.
    let commands = sized_step(&mut harness, (0.0, 25.0, 800.0, 568.0));
    assert!(inner_sizes(&commands).is_empty());
    assert!(harness.state().ui_state.main_frame.is_none());
    assert!(harness.state().core().settings().main_window.is_none());
}

#[test]
fn window_size_line_resizes_at_the_saved_position_and_leaves_the_record() {
    let saved = WindowFrame {
        x: 100,
        y: 50,
        w: 1000,
        h: 700,
        monitor: String::new(),
    };
    let mut harness = sized_harness("window-size 800 600");
    harness
        .state_mut()
        .dispatch(AppAction::MainWindowMoved(saved.clone()));
    let commands = sized_step(&mut harness, (300.0, 200.0, 1200.0, 800.0));
    assert_eq!(outer_positions(&commands), vec![egui::pos2(100.0, 50.0)]);
    assert_eq!(inner_sizes(&commands), vec![egui::vec2(800.0, 568.0)]);
    sized_step(&mut harness, (100.0, 50.0, 800.0, 568.0));
    assert_eq!(
        harness.state().core().settings().main_window.as_ref(),
        Some(&saved)
    );
    assert!(harness.state().ui_state.main_frame.is_none());
}

#[test]
fn window_size_line_stops_asking_after_the_launch_hold_and_saves_nothing() {
    let mut harness = sized_harness("window-size 800 600");
    harness.state_mut().ui_state.first_frame = Instant::now().checked_sub(Duration::from_secs(5));
    let commands = sized_step(&mut harness, (0.0, 25.0, 1000.0, 700.0));
    assert!(inner_sizes(&commands).is_empty());
    assert!(harness.state().ui_state.main_frame.is_none());
}

#[test]
fn window_size_line_refuses_sizes_that_are_not_positive_whole_numbers() {
    for line in ["window-size 0 600", "window-size a b", "window-size -5 600"] {
        let harness = sized_harness(line);
        assert_eq!(harness.state().ui_state.window_size, None, "{line}");
    }
}

// ---- the screenshot script line ------------------------------------------

/// A folder for a picture, resolved, so the line's checks pass.
fn shot_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

/// The screenshot callbacks the last frame sent to the root viewport;
/// the harness has no renderer, so they are left for the test.
fn screenshot_requests(
    harness: &Harness<'static, SwitchboardApp>,
) -> Vec<egui::ScreenshotCallback> {
    harness
        .output()
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|out| {
            out.commands
                .iter()
                .filter_map(|c| match c {
                    egui::ViewportCommand::Screenshot(cb) => Some(cb.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the last frame asked for the root window to be painted even
/// if hidden, without which a covered window never delivers its picture.
fn asks_paint_while_hidden(harness: &Harness<'static, SwitchboardApp>) -> bool {
    harness
        .output()
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .is_some_and(|out| {
            out.commands
                .contains(&egui::ViewportCommand::RequestPaintWhileHidden)
        })
}

fn ago(secs: u64) -> Option<Instant> {
    Instant::now().checked_sub(Duration::from_secs(secs))
}

#[test]
fn screenshot_line_asks_once_settled_and_writes_the_reply() {
    let (_dir, root) = shot_dir();
    let path = root.join("shot.png");
    let (mut harness, _) = harness();
    switchboard::script::run(
        harness.state_mut(),
        &format!("screenshot {}", path.display()),
    );
    // `logic` itself must report the drawn frame, or the app never asks.
    harness.run_steps(2);
    let pending = harness.state_mut().ui_state.screenshot.as_mut().unwrap();
    assert!(pending.drawn_since.is_some(), "a drawn frame was seen");
    assert!(pending.reply.is_none(), "not before it has settled");
    pending.drawn_since = ago(4);
    assert!(asks_paint_while_hidden(&harness), "while settling");
    harness.step();
    let requests = screenshot_requests(&harness);
    assert_eq!(requests.len(), 1);
    assert!(
        harness
            .state()
            .ui_state
            .screenshot
            .as_ref()
            .unwrap()
            .reply
            .is_some()
    );
    harness.step();
    assert!(screenshot_requests(&harness).is_empty(), "asked only once");
    assert!(
        asks_paint_while_hidden(&harness),
        "while awaiting the reply"
    );
    let image = egui::ColorImage::new([3, 2], vec![egui::Color32::DARK_GRAY; 6]);
    requests
        .into_iter()
        .next()
        .unwrap()
        .complete(Arc::new(image));
    harness.step();
    assert!(harness.state().ui_state.screenshot.is_none());
    let read = image::open(&path).unwrap().to_rgba8();
    assert_eq!(read.dimensions(), (3, 2));
}

#[test]
fn screenshot_line_gives_up_at_the_deadline_and_ignores_a_late_reply() {
    let (_dir, root) = shot_dir();
    let path = root.join("shot.png");
    let (mut harness, _) = harness();
    switchboard::script::run(
        harness.state_mut(),
        &format!("screenshot {}", path.display()),
    );
    harness
        .state_mut()
        .ui_state
        .screenshot
        .as_mut()
        .unwrap()
        .drawn_since = ago(4);
    harness.step();
    let requests = screenshot_requests(&harness);
    assert_eq!(requests.len(), 1);
    harness
        .state_mut()
        .ui_state
        .screenshot
        .as_mut()
        .unwrap()
        .started = ago(11);
    harness.step();
    assert!(harness.state().ui_state.screenshot.is_none());
    let image = egui::ColorImage::new([1, 1], vec![egui::Color32::RED]);
    requests
        .into_iter()
        .next()
        .unwrap()
        .complete(Arc::new(image));
    harness.run_steps(2);
    assert!(!path.exists());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn screenshot_line_refuses_bad_paths_and_a_second_line() {
    let (_dir, root) = shot_dir();
    std::fs::create_dir(root.join(".claude")).unwrap();
    for line in [
        "screenshot".to_owned(),
        "screenshot shot.png".to_owned(),
        format!("screenshot {}/missing/shot.png", root.display()),
        format!("screenshot {}/.claude/shot.png", root.display()),
        format!(
            "screenshot {}/a.png {}/b.png",
            root.display(),
            root.display()
        ),
    ] {
        let (mut harness, _) = harness();
        switchboard::script::run(harness.state_mut(), &line);
        assert!(harness.state().ui_state.screenshot.is_none(), "{line}");
    }
    let first = root.join("first.png");
    let (mut harness, _) = harness();
    switchboard::script::run(
        harness.state_mut(),
        &format!(
            "screenshot {}\nscreenshot {}/second.png",
            first.display(),
            root.display()
        ),
    );
    assert_eq!(
        harness
            .state()
            .ui_state
            .screenshot
            .as_ref()
            .map(|p| p.path.clone()),
        Some(first)
    );
}

// ---- the session view's height ------------------------------------------

/// Commands and services added to beta, enough that its run bar wraps
/// in a carousel card at 1512 points.
fn seed_entries(harness: &mut Harness<'static, SwitchboardApp>, ids: &Seeded) {
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    let beta = workspaces
        .iter_mut()
        .find(|w| w.project.id == ids.beta)
        .unwrap();
    for (i, name) in [
        "build-all-targets",
        "test-everything",
        "lint-and-format",
        "docs-site",
        "bundle-release",
        "integration-suite",
        "api-server",
        "web-frontend",
        "worker-queue",
        "storybook",
    ]
    .iter()
    .enumerate()
    {
        let kind = if i < 6 {
            SessionKind::Command
        } else {
            SessionKind::Service
        };
        #[allow(clippy::cast_possible_truncation)]
        let mut entry = record(ids.beta, name, kind, 10 + i as u32);
        entry.launch = Launch::Command {
            command: format!("make {name}"),
            shell: "/bin/zsh".into(),
        };
        beta.sessions.push(entry);
    }
    let host = workspaces
        .iter()
        .flat_map(|w| &w.sessions)
        .filter_map(|r| core.host_status(r.id).cloned())
        .collect();
    core.seed(workspaces, host);
}

/// The session view's rows top to bottom as `(row, top, height)` in
/// points, each read from a widget in that row; a row with no widget on
/// screen is left out. `set` names the working set around the view.
fn session_rows(
    h: &Harness<'static, SwitchboardApp>,
    session: &str,
    set: Option<&str>,
    other_card: Option<&str>,
) -> Vec<(&'static str, f32, f32)> {
    let label_is = |role: Role, text: &str| {
        h.query_all_by_label(text)
            .find(|n| (n.accesskit_node().role() == Role::Button) == (role == Role::Button))
            .map(|n| n.rect())
    };
    let label_has = |text: &str| h.query_all_by_label_contains(text).next().map(|n| n.rect());
    let mut rows: Vec<(&'static str, Option<egui::Rect>)> = vec![
        ("set name", set.and_then(|s| label_is(Role::Label, s))),
        ("count", label_has(" cards")),
        ("strip", other_card.and_then(|c| label_is(Role::Button, c))),
        ("session title", label_is(Role::Label, session)),
        ("actions", label_is(Role::Button, "Pop out")),
        ("toggles", label_is(Role::Button, "Side")),
        ("run bar", label_has("Open build-all-targets")),
        ("conversation meta", label_has(" turns · ")),
        ("crate model row", label_has("Download base.en")),
        (
            "crate editor",
            h.query_all_by_role_and_label(Role::MultilineTextInput, "Prompt")
                .next()
                .map(|n| n.rect()),
        ),
        ("crate compact row", label_is(Role::Button, "Send →")),
    ];
    // The conversation is what lies between its meta line and the
    // message panel's top edge (its resize handle).
    let meta = rows
        .iter()
        .find(|(n, _)| *n == "conversation meta")
        .and_then(|(_, r)| *r);
    let panel_top = h
        .query_all_by_role_and_label(Role::Splitter, "Resize panel")
        .map(|n| n.rect())
        .filter(|r| r.width() > r.height())
        .map(|r| r.center().y)
        .reduce(f32::max);
    if let (Some(meta), Some(top)) = (meta, panel_top) {
        rows.push((
            "conversation",
            Some(egui::Rect::from_min_max(
                egui::pos2(meta.left(), meta.bottom()),
                egui::pos2(meta.right(), top),
            )),
        ));
        rows.push((
            "message panel",
            Some(egui::Rect::from_min_max(
                egui::pos2(meta.left(), top),
                egui::pos2(meta.right(), h.ctx.content_rect().bottom()),
            )),
        ));
    }
    let mut out: Vec<(&'static str, f32, f32)> = rows
        .into_iter()
        .filter_map(|(n, r)| r.map(|r| (n, r.top(), r.height())))
        .collect();
    out.sort_by(|a, b| a.1.total_cmp(&b.1));
    out
}

/// One conversation line: the body font's row height (lines of a
/// wrapped paragraph sit this far apart).
fn conversation_line(h: &Harness<'static, SwitchboardApp>) -> f32 {
    h.ctx
        .fonts_mut(|f| f.row_height(&egui::FontId::proportional(14.0)))
}

/// The two scenes the session view is measured in: a carousel card at
/// 1512 x 944 with both panes closed and a wrapping run bar, and a
/// session page at 1728 x 1079 with no commands. Returns the rows and
/// the conversation's height in points.
fn measure_scene(carousel: bool, dark: bool) -> (Vec<(&'static str, f32, f32)>, f32, f32) {
    let (mut harness, ids) = harness();
    if dark {
        harness
            .state_mut()
            .dispatch(AppAction::SetTheme(ThemeMode::Dark));
    }
    let claude = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(claude, two_turns());
    let set_name = if carousel {
        seed_entries(&mut harness, &ids);
        let core = harness.state_mut().core_mut_for_seeding();
        core.dispatch(
            AppAction::NewWorkingSet {
                name: None,
                clone_of: None,
                with: Some(PinTarget::Session(claude)),
                columns: 30,
            },
            switchboard::core::Clock::at(1),
        );
        let set = core.working_sets()[0].id;
        for action in [
            AppAction::AddToWorkingSet {
                set,
                target: PinTarget::Session(ids.agent),
                columns: 30,
            },
            AppAction::SetSetLayout {
                set,
                layout: switchboard::core::SetLayout::Carousel,
            },
        ] {
            core.dispatch(action, switchboard::core::Clock::at(2));
        }
        let name = core.working_sets()[0].name.clone();
        harness.set_size(egui::vec2(1512.0, 944.0));
        showing(&mut harness, View::WorkingSet(set));
        Some(name)
    } else {
        harness.set_size(egui::vec2(1728.0, 1079.0));
        showing(&mut harness, View::Session(claude));
        None
    };
    harness.run_steps(4);
    let rows = session_rows(
        &harness,
        "claude-agent",
        set_name.as_deref(),
        carousel.then_some("codex-agent"),
    );
    let conversation = rows
        .iter()
        .find(|r| r.0 == "conversation")
        .map_or(0.0, |r| r.2);
    (rows, conversation, conversation_line(&harness))
}

/// Prints the session view's rows in both scenes and both themes, for
/// the report: `cargo test --test ui session_view_rows -- --nocapture`.
#[test]
fn session_view_rows() {
    for carousel in [true, false] {
        let mut light_rows = Vec::new();
        for dark in [false, true] {
            let (rows, conversation, line) = measure_scene(carousel, dark);
            eprintln!(
                "scene {} {}: line {line:.2} pt, conversation {conversation:.1} pt = {:.1} lines",
                if carousel {
                    "1512x944 carousel"
                } else {
                    "1728x1079 page"
                },
                if dark { "dark" } else { "light" },
                conversation / line
            );
            for (row, top, height) in &rows {
                eprintln!("  {row:<20} top {top:7.1}  height {height:6.1}");
            }
            if dark {
                assert_eq!(rows, light_rows, "the themes lay out alike");
            } else {
                light_rows = rows;
            }
        }
    }
}

#[test]
fn stop_agent_sits_with_the_header_actions_and_the_panel_has_no_host_row() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.set_size(egui::vec2(1800.0, 900.0));
    showing(&mut harness, View::Session(id));
    // One Stop agent, on the actions' row and not above the editor.
    let stop = harness.get_by_label("Stop agent").rect();
    let back = harness.get_by_label("Back").rect();
    assert!((stop.center().y - back.center().y).abs() < 4.0);
    assert!(stop.bottom() < prompt_field(&mut harness).rect().top() - 100.0);
    click(&mut harness, "Stop agent");
    assert_eq!(actions(&harness), vec![AppAction::Interrupt(id)]);
    // Not running: there is nothing to stop.
    harness
        .state_mut()
        .dispatch(AppAction::HostListed(Vec::new()));
    harness.run_steps(2);
    assert!(
        harness
            .get_by_label("Stop agent")
            .accesskit_node()
            .is_disabled()
    );
    // The plain message box keeps its own Stop, so the header has none.
    plain_message_box(&mut harness);
    harness.run_steps(2);
    assert_eq!(harness.query_all_by_label("Stop agent").count(), 0);
}

/// The session's title: the topmost label with its name (the rail may
/// name it too, further down).
fn session_title(h: &Harness<'static, SwitchboardApp>, name: &str) -> egui::Rect {
    h.query_all_by_label(name)
        .filter(|n| n.accesskit_node().role() != Role::Button)
        .map(|n| n.rect())
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .expect("the session's title")
}

#[test]
fn the_session_header_is_one_row_when_wide_and_two_when_narrow() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    harness.set_size(egui::vec2(1800.0, 900.0));
    showing(&mut harness, View::Session(id));
    let title = session_title(&harness, "claude-agent");
    // The topmost More is the header's; the Prompt Box has its own.
    let header_more_at = |h: &Harness<'static, SwitchboardApp>| {
        h.query_all_by_label("More")
            .map(|n| n.rect())
            .min_by(|a, b| a.top().total_cmp(&b.top()))
            .expect("the header's More")
    };
    for label in ["Back", "Side", "Expand activity"] {
        let at = harness.get_by_label(label).rect();
        assert!(
            (title.center().y - at.center().y).abs() < 4.0,
            "{label} at {at:?}, the title at {title:?}"
        );
    }
    let at = header_more_at(&harness);
    assert!(
        (title.center().y - at.center().y).abs() < 4.0,
        "More at {at:?}, the title at {title:?}"
    );
    // The 19 pt heading style, not the 36 pt page title.
    assert!(
        title.height() < 30.0,
        "the title is {} tall",
        title.height()
    );
    // An agent's meta line is its conversation's: the directory is
    // under More, not on a line of its own.
    assert!(harness.query_by_label("/work/claude-agent").is_none());
    harness.get_by_label_contains(" turns · ");
    // About 600 points of column: the title keeps its row, the toggles
    // and More take one more, and the actions are in More's Actions, so
    // the header is two rows however many actions the session has.
    harness.set_size(egui::vec2(848.0, 900.0));
    harness.run_steps(3);
    let title = session_title(&harness, "claude-agent");
    let more = header_more_at(&harness);
    for label in ["Side", "Terminal", "Expand activity"] {
        let at = harness.get_by_label(label).rect();
        assert!(at.top() >= title.bottom(), "{label} {at:?} under {title:?}");
        assert!(
            (at.center().y - more.center().y).abs() < 4.0,
            "{label} with More"
        );
    }
    assert!(more.top() >= title.bottom(), "{more:?} under {title:?}");
    assert!(harness.query_by_label("Back").is_none());
    header_more(&mut harness);
    harness.get_by_label("Actions").click();
    harness.run_steps(2);
    harness.get_by_label("Back");
}

/// The topmost node labelled `label` right of the rail, which may name
/// a session too.
fn header_node(h: &Harness<'static, SwitchboardApp>, label: &str) -> egui::Rect {
    h.query_all_by_label(label)
        .map(|n| n.rect())
        .filter(|r| r.left() > 200.0)
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .unwrap_or_else(|| panic!("{label} in the header"))
}

/// The session's title right of the rail: not a button, which a
/// carousel's strip names it with.
fn header_title(h: &Harness<'static, SwitchboardApp>, name: &str) -> egui::Rect {
    h.query_all_by_label(name)
        .filter(|n| n.accesskit_node().role() != Role::Button)
        .map(|n| n.rect())
        .filter(|r| r.left() > 200.0)
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .unwrap_or_else(|| panic!("{name} on the title row"))
}

/// Whether the session titled `name` has Back on its title's row.
fn back_beside_title(h: &Harness<'static, SwitchboardApp>, name: &str) -> bool {
    let title = header_title(h, name);
    let back = header_node(h, "Back");
    (title.center().y - back.center().y).abs() < 4.0
}

/// A Claude agent made standing, with a discard to undo: the longest
/// set of header actions.
fn seed_standing_with_undo(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
) -> RecordId {
    let claude = seed_claude(harness, ids);
    harness.state_mut().conversations.seed(claude, two_turns());
    let core = harness.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    for s in workspaces
        .iter_mut()
        .flat_map(|w| w.sessions.iter_mut())
        .filter(|s| s.id == claude)
    {
        s.standing = Some(switchboard::core::Standing::default());
        s.discard = Some(switchboard::core::Discarded {
            previous: s.resume.clone().unwrap(),
            before: 99,
            prompt: "p".into(),
        });
    }
    let host = vec![HostStatus {
        id: HostId(claude.host_name()),
        liveness: Liveness::Running {
            pid: 43,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    }];
    core.seed(workspaces, host);
    claude
}

#[test]
fn the_shown_set_decides_whether_the_header_is_one_row() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(claude, two_turns());
    // A 1052 pt header: a shell's few buttons fit beside its title, a
    // Claude agent's full set does not.
    harness.set_size(egui::vec2(1300.0, 900.0));
    showing(&mut harness, View::Session(ids.server));
    harness.run_steps(2);
    assert!(back_beside_title(&harness, "server"), "a shell is one row");
    showing(&mut harness, View::Session(claude));
    harness.run_steps(2);
    let title = header_title(&harness, "claude-agent");
    let back = header_node(&harness, "Back");
    assert!(back.top() >= title.bottom(), "{back:?} under {title:?}");
}

/// `id` waits on a permission whose reason is far longer than the state
/// text's floor.
fn wait_on_a_long_tool_name(harness: &mut Harness<'static, SwitchboardApp>, id: RecordId) {
    harness
        .state_mut()
        .dispatch(AppAction::Events(vec![SessionEvent {
            at: at(5),
            seq: 0,
            record_id: Some(id),
            provider_session_id: None,
            cwd: None,
            transcript_path: None,
            kind: EventKind::PermissionRequested {
                tool: Some("mcp__switchboard__ask_supervisor".into()),
            },
            source: None,
        }]));
    harness.run_steps(3);
}

/// The width of the header's "Session name" field, once focused.
fn name_field(harness: &mut Harness<'static, SwitchboardApp>) -> egui::Rect {
    harness.get_by_label("Session name").focus();
    harness.run_steps(2);
    harness
        .query_all_by_role(Role::TextInput)
        .map(|n| n.rect())
        .filter(|r| r.left() > 200.0)
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .expect("the name's field")
}

#[test]
fn a_waiting_reason_truncates_rather_than_moving_the_header_to_two_rows() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(claude, two_turns());
    harness.set_size(egui::vec2(1800.0, 982.0));
    showing(&mut harness, View::Session(claude));
    let whole = header_title(&harness, "claude-agent").width();
    harness.set_size(egui::vec2(1512.0, 982.0));
    wait_on_a_long_tool_name(&mut harness, claude);
    assert!(harness.state().core().counts_as_waiting(claude));
    assert!(back_beside_title(&harness, "claude-agent"));
    let title = header_title(&harness, "claude-agent");
    let state = harness
        .query_all_by_label_contains("ask_supervisor")
        .map(|n| n.rect())
        .filter(|r| r.left() > 240.0 && (r.center().y - title.center().y).abs() < 6.0)
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .expect("the state text on the title row");
    let first_action = header_node(&harness, "Open in terminal");
    assert!(
        state.right() <= first_action.left(),
        "the state {state:?} ends left of {first_action:?}"
    );
    assert!(
        title.width() >= whole.min(100.0) - 0.5,
        "the name keeps {} of {whole}",
        title.width()
    );
}

#[test]
fn the_longest_set_is_two_rows_at_1512_and_one_at_1728() {
    let (mut harness, ids) = harness();
    let claude = seed_standing_with_undo(&mut harness, &ids);
    harness.set_size(egui::vec2(1512.0, 982.0));
    showing(&mut harness, View::Session(claude));
    harness.run_steps(2);
    harness.get_by_label("Undo discard");
    harness.get_by_label("Review plan");
    let title = header_title(&harness, "claude-agent");
    let back = header_node(&harness, "Back");
    assert!(back.top() >= title.bottom(), "{back:?} under {title:?}");
    harness.set_size(egui::vec2(1728.0, 1117.0));
    harness.run_steps(3);
    assert!(back_beside_title(&harness, "claude-agent"));
}

#[test]
fn a_carousel_card_header_is_one_row_at_1512() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(claude, two_turns());
    let core = harness.state_mut().core_mut_for_seeding();
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::Session(claude)),
            columns: 30,
        },
        switchboard::core::Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    core.dispatch(
        AppAction::SetSetLayout {
            set,
            layout: switchboard::core::SetLayout::Carousel,
        },
        switchboard::core::Clock::at(2),
    );
    harness.set_size(egui::vec2(1512.0, 944.0));
    showing(&mut harness, View::WorkingSet(set));
    harness.run_steps(2);
    assert!(back_beside_title(&harness, "claude-agent"));
}

#[test]
fn renaming_near_the_threshold_takes_two_rows_until_it_ends() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(claude, two_turns());
    // A 1252 pt header: room for the name's 120 pt floor, not for the
    // editor's 320.
    harness.set_size(egui::vec2(1500.0, 982.0));
    showing(&mut harness, View::Session(claude));
    assert!(back_beside_title(&harness, "claude-agent"));
    click(&mut harness, "Rename");
    let field = name_field(&mut harness);
    assert!(
        field.width() >= 180.0,
        "the field is {} wide",
        field.width()
    );
    let back = header_node(&harness, "Back");
    assert!(back.top() >= field.bottom(), "{back:?} under {field:?}");
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(harness.query_by_label("Session name").is_none());
    assert!(back_beside_title(&harness, "claude-agent"));
}

#[test]
fn renaming_on_one_row_truncates_the_waiting_reason_not_the_editor() {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(claude, two_turns());
    harness.set_size(egui::vec2(1750.0, 982.0));
    showing(&mut harness, View::Session(claude));
    wait_on_a_long_tool_name(&mut harness, claude);
    click(&mut harness, "Rename");
    let field = name_field(&mut harness);
    assert!(
        field.width() >= 180.0,
        "the field is {} wide",
        field.width()
    );
    let back = header_node(&harness, "Back");
    assert!(back.top() < field.bottom(), "{back:?} beside {field:?}");
}

/// The working set's More, the topmost one: a carousel's card has a
/// session header with a More of its own.
fn set_more(harness: &mut Harness<'static, SwitchboardApp>) {
    harness
        .query_all_by_label("More")
        .min_by(|a, b| a.rect().top().total_cmp(&b.rect().top()))
        .expect("the set's More")
        .click();
    harness.run_steps(2);
}

/// The session header's More, the topmost one on a session page: the
/// Prompt Box's compact row has a More of its own under it.
fn header_more(harness: &mut Harness<'static, SwitchboardApp>) {
    set_more(harness);
}

/// The Prompt Box's More, the lowest one: the compact row is the
/// message panel's bottom edge.
fn prompt_more(harness: &mut Harness<'static, SwitchboardApp>) {
    harness
        .query_all_by_label("More")
        .max_by(|a, b| a.rect().top().total_cmp(&b.rect().top()))
        .expect("the Prompt Box's More")
        .click();
    harness.run_steps(2);
}

#[test]
fn a_carousel_puts_its_name_switch_count_and_strip_on_one_row() {
    let (mut harness, ids) = harness();
    let (set, _, _) = carousel_of_two(&mut harness, &ids);
    let name = harness
        .state()
        .core()
        .working_set(set)
        .unwrap()
        .name
        .clone();
    let title = session_title(&harness, &name);
    let chip = |h: &Harness<'static, SwitchboardApp>| {
        h.query_all_by_role(Role::Button)
            .find(|n| n.accesskit_node().label().as_deref() == Some("codex-agent"))
            .map(|n| n.rect())
            .expect("the strip's chip")
    };
    let mut row = vec![
        harness.get_by_label("Grid").rect(),
        harness.get_by_label("Carousel").rect(),
        harness.get_by_label("2 cards").rect(),
        chip(&harness),
    ];
    row.push(title);
    for at in &row {
        assert!(
            (title.center().y - at.center().y).abs() < 6.0,
            "{at:?} is off the row of {title:?}"
        );
    }
    assert!(
        title.height() < 30.0,
        "the set name is {} tall",
        title.height()
    );
    // A narrow card leaves the strip less than its room: it drops to a
    // row of its own.
    harness.set_size(egui::vec2(700.0, 900.0));
    harness.run_steps(3);
    let title = session_title(&harness, &name);
    assert!(chip(&harness).top() >= title.bottom());
    harness.set_size(egui::vec2(1600.0, 900.0));
    harness.run_steps(3);
    // The set's own actions are under its More.
    set_more(&mut harness);
    click(&mut harness, "Clone");
    assert!(actions(&harness).contains(&AppAction::NewWorkingSet {
        name: None,
        clone_of: Some(set),
        with: None,
        columns: harness.state().ui_state.working_set_columns,
    }));
    showing(&mut harness, View::WorkingSet(set));
    harness.state_mut().dispatched.clear();
    set_more(&mut harness);
    click(&mut harness, "Add document card");
    assert!(actions(&harness).contains(&AppAction::AddToWorkingSet {
        set,
        target: PinTarget::ActiveDocument,
        columns: harness.state().ui_state.working_set_columns,
    }));
    set_more(&mut harness);
    // The menu opens under More at the right; the card's session has a
    // Rename of its own beside its title.
    harness
        .query_all_by_label("Rename")
        .max_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
        .unwrap()
        .click();
    harness.run_steps(2);
    harness.get_by_label("Working set name");
    assert!(
        harness
            .state()
            .ui_state
            .set_rename
            .as_ref()
            .is_some_and(|(id, _)| *id == set)
    );
    harness.state_mut().ui_state.set_rename = None;
    harness.run_steps(2);
    set_more(&mut harness);
    click(&mut harness, "Delete");
    assert_eq!(harness.state().ui_state.delete_set, Some(set));
    harness.get_by_label("Delete working set");
}

/// Where the Prompt Box editor's scroll area ends above its compact
/// row's Undo: the prompt's frame and the row's margins, measured with
/// the editor whole.
const EDITOR_TO_ROW: f32 = 9.0;

/// How many lines of prompt the editor shows: its viewport, which ends
/// above whatever row is under it however tall the field inside it is,
/// less the field's own padding, in conversation lines. The anchor is
/// the compact row, which is always there, with nothing between.
fn editor_lines(harness: &mut Harness<'static, SwitchboardApp>) -> f32 {
    let editor = prompt_field(harness).rect();
    let undo = harness
        .query_all_by_label("Undo")
        .filter(|n| n.accesskit_node().role() == Role::Button)
        .map(|n| n.rect())
        .max_by(|a, b| a.top().total_cmp(&b.top()))
        .expect("the compact row's Undo");
    let padding = 2.0 * harness.ctx.global_style().spacing.button_padding.y;
    let viewport = editor.bottom().min(undo.top() - EDITOR_TO_ROW) - editor.top();
    (viewport - padding) / conversation_line(harness)
}

/// The message panel's default height is the least that shows three
/// lines of prompt above the Prompt Box's compact row, with the
/// speech-model row a fresh install shows. A rev of the crate that
/// changes those rows fails this until the height is measured again.
#[test]
fn the_message_panel_opens_with_three_lines_of_prompt() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.set_size(egui::vec2(1512.0, 944.0));
    showing(&mut harness, View::Session(id));
    harness.run_steps(2);
    harness.get_by_label_contains("Download base.en");
    let lines = editor_lines(&mut harness);
    assert!(
        (3.0..3.1).contains(&lines),
        "the editor shows {lines:.2} lines at its default height"
    );
}

/// The compact row holds the everyday controls; the rest is under its
/// More, apart from the session header's More above it.
#[test]
fn the_prompt_box_is_one_compact_row_with_the_rest_under_more() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.set_size(egui::vec2(1512.0, 944.0));
    showing(&mut harness, View::Session(id));
    harness.run_steps(2);
    let send = harness.get_by_label("Send →").rect();
    for label in ["Undo", "Clear", "Clean up", "Start listening", "CC"] {
        let at = harness
            .query_all_by_label(label)
            .filter(|n| n.accesskit_node().role() == Role::Button)
            .map(|n| n.rect())
            .max_by(|a, b| a.top().total_cmp(&b.top()))
            .unwrap_or_else(|| panic!("{label} in the row"));
        assert!(
            (at.center().y - send.center().y).abs() < 4.0,
            "{label} at {at:?}, Send at {send:?}"
        );
    }
    for label in ["Redo", "Delete sentence", "Copy", "Ask the AI", "Commands"] {
        assert!(harness.query_by_label(label).is_none(), "{label} is hidden");
    }
    assert!(harness.query_by_label("Ask").is_none(), "no AI row");
    prompt_more(&mut harness);
    for label in [
        "Redo",
        "Delete sentence",
        "Save…",
        "Copy",
        "Ask the AI",
        "Commands",
    ] {
        harness.get_by_label(label);
    }
}

/// The AI row, switched on, takes its height from the prompt and not
/// from the row of controls: it sits where the prompt's last line was.
/// (The field keeps its own height and is clipped, so the row is
/// compared with where the field ended, not with the field.)
#[test]
fn the_ai_row_takes_its_row_from_the_prompt() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.set_size(egui::vec2(1512.0, 944.0));
    showing(&mut harness, View::Session(id));
    harness.run_steps(2);
    let before = prompt_field(&mut harness).rect();
    let row = harness.get_by_label("Send →").rect();
    editor_of(&mut harness, id).show_ai_row = true;
    harness.run_steps(2);
    let ask = harness
        .query_all_by_label("Ask")
        .find(|n| n.accesskit_node().role() == Role::Button)
        .map(|n| n.rect())
        .expect("the AI row's Ask");
    assert_eq!(harness.get_by_label("Send →").rect(), row, "the row stays");
    assert!(ask.bottom() <= row.top(), "{ask:?} above {row:?}");
    assert!(
        ask.top() < before.bottom() - 10.0,
        "{ask:?} over the prompt's {before:?}"
    );
}

/// A session's Prompt Box editor, drawn at least once.
fn editor_of<'a>(
    harness: &'a mut Harness<'static, SwitchboardApp>,
    id: switchboard::core::RecordId,
) -> &'a mut promptbox::Editor {
    harness
        .state_mut()
        .ui_state
        .prompt_boxes
        .editors
        .get_mut(&id)
        .expect("the session's editor")
}

/// A toast takes a row from the prompt while it shows (the strip sits
/// where the prompt's last line was), and the prompt has it back once
/// the toast expires.
#[test]
fn a_toast_takes_a_row_from_the_prompt_until_it_goes() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.set_size(egui::vec2(1512.0, 944.0));
    showing(&mut harness, View::Session(id));
    harness.run_steps(2);
    let before = prompt_field(&mut harness).rect();
    editor_of(&mut harness, id).dispatch(promptbox::core::AppAction::CopyPrompt);
    harness.run_steps(2);
    let toast = harness.get_by_label_contains("Nothing to copy").rect();
    let row = harness.get_by_label("Send →").rect();
    assert!(toast.bottom() <= row.top(), "{toast:?} above {row:?}");
    assert!(
        toast.top() < before.bottom() - 10.0,
        "{toast:?} over the prompt's {before:?}"
    );
    editor_of(&mut harness, id).advance_time(Duration::from_secs(10));
    harness.run_steps(3);
    assert!(harness.query_by_label_contains("Nothing to copy").is_none());
    assert_eq!(prompt_field(&mut harness).rect(), before);
}

/// The conversation's room at the two window sizes: at least 30 lines
/// on a carousel card at 1512 x 944 with its panes closed, 41 on a
/// session page at 1728 x 1079 (31.6 and 43.0 with the compact Prompt
/// Box, less a margin).
#[test]
fn the_conversation_gets_its_lines_at_both_window_sizes() {
    let (_, carousel, line) = measure_scene(true, false);
    assert!(
        carousel / line >= 30.0,
        "{:.1} lines on the carousel",
        carousel / line
    );
    let (_, page, line) = measure_scene(false, false);
    assert!(page / line >= 41.0, "{:.1} lines on the page", page / line);
}

// --- a session view's own side panes

/// The claude agent's session view, alone, the plain message box on,
/// the window 1600 wide; the claude agent's id and the codex agent's,
/// which is of the same project.
fn session_with_panes(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
    cwd: Option<PathBuf>,
) -> (RecordId, RecordId) {
    plain_message_box(harness);
    let claude = seed_claude_at(harness, ids, cwd);
    harness.set_size(egui::vec2(1600.0, 900.0));
    showing(harness, View::Session(claude));
    harness.state_mut().dispatched.clear();
    (claude, ids.agent)
}

/// Put `content` in pane `slot` of `record`'s view, as the chooser does.
fn session_pane_with(
    harness: &mut Harness<'static, SwitchboardApp>,
    record: RecordId,
    slot: switchboard::core::PaneSlot,
    content: switchboard::core::PaneContent,
) {
    harness
        .state_mut()
        .dispatch(AppAction::SetSessionPaneContent {
            record,
            slot,
            content: Some(content),
        });
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
}

fn toggle_rect(harness: &Harness<'static, SwitchboardApp>, name: &str) -> egui::Rect {
    harness.get_by_role_and_label(Role::Button, name).rect()
}

#[test]
fn a_session_view_has_pane_toggles_at_its_header_ends_and_a_carousel_card_none() {
    let (mut harness, ids) = harness();
    let (_claude, _) = session_with_panes(&mut harness, &ids, None);
    for width in [1600.0, 1000.0, 700.0] {
        harness.set_size(egui::vec2(width, 900.0));
        harness.run_steps(3);
        let left = toggle_rect(&harness, "Left pane");
        let right = toggle_rect(&harness, "Right pane");
        // The rail names it too, further left.
        let title = harness
            .query_all_by_label("claude-agent")
            .map(|n| n.rect())
            .max_by(|a, b| a.left().total_cmp(&b.left()))
            .unwrap();
        // On one row, the left before the title, the right at the far
        // end.
        assert!(left.right() <= title.left(), "{width}: {left:?} {title:?}");
        assert!(right.left() > title.right(), "{width}: {right:?} {title:?}");
        assert!((left.center().y - right.center().y).abs() < 4.0, "{width}");
        assert!(right.right() > width - 120.0, "{width}: {right:?}");
    }
    // A card on a carousel draws none of its own: the strip has them.
    let (mut harness, ids) = harness_fresh();
    carousel_of_two(&mut harness, &ids);
    assert_eq!(
        harness
            .query_all_by_role_and_label(Role::Button, "Left pane")
            .count(),
        1
    );
}

fn harness_fresh() -> (Harness<'static, SwitchboardApp>, Seeded) {
    harness()
}

#[test]
fn a_session_pane_toggle_and_its_chords_toggle_and_bare_keys_do_not() {
    let (mut harness, ids) = harness();
    let (claude, _) = session_with_panes(&mut harness, &ids, None);
    harness
        .get_by_role_and_label(Role::Button, "Left pane")
        .click();
    harness.run_steps(2);
    assert!(actions(&harness).contains(&AppAction::ToggleSessionPane {
        record: claude,
        slot: switchboard::core::PaneSlot::Left,
    }));
    // The open pane draws its chooser.
    harness.get_by_label("Choose what this pane shows, or click a file path on the card.");
    harness.state_mut().dispatched.clear();
    harness
        .get_by_role_and_label(Role::MultilineTextInput, "Message")
        .focus();
    harness.run_steps(2);
    for key in [egui::Key::H, egui::Key::L, egui::Key::Y] {
        harness.key_press(key);
        harness.run_steps(2);
    }
    assert!(
        !actions(&harness).iter().any(|a| matches!(
            a,
            AppAction::ToggleSessionPane { .. }
                | AppAction::StepCard(_)
                | AppAction::NextWaitingCard
        )),
        "{:?}",
        actions(&harness)
    );
    for (key, slot) in [
        (egui::Key::H, switchboard::core::PaneSlot::Left),
        (egui::Key::L, switchboard::core::PaneSlot::Right),
    ] {
        harness.key_press_modifiers(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, key);
        harness.run_steps(2);
        assert!(
            actions(&harness).contains(&AppAction::ToggleSessionPane {
                record: claude,
                slot
            }),
            "{:?}",
            actions(&harness)
        );
    }
    // Cmd+Shift+Y is the carousel's alone.
    harness.state_mut().dispatched.clear();
    harness.key_press_modifiers(
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::Y,
    );
    harness.run_steps(2);
    assert!(!actions(&harness).contains(&AppAction::NextWaitingCard));
}

#[test]
fn a_session_in_a_session_pane_draws_whole_without_its_raw_pane_and_links_go_to_the_panes() {
    let (mut harness, ids) = harness();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.md"), "# Notes\n").unwrap();
    let (claude, codex) = session_with_panes(&mut harness, &ids, Some(dir.path().to_path_buf()));
    session_pane_with(
        &mut harness,
        claude,
        switchboard::core::PaneSlot::Left,
        switchboard::core::PaneContent::Session(codex),
    );
    harness.get_by_label("SESSION");
    assert_eq!(message_fields(&harness).len(), 2);
    // Only the session itself offers the raw pane, and only it has the
    // pane toggles.
    assert_eq!(harness.query_all_by_label("Terminal").count(), 1);
    assert_eq!(
        harness
            .query_all_by_role_and_label(Role::Button, "Right pane")
            .count(),
        1
    );
    let mut conversation = two_turns();
    conversation.turns[1].final_text = "See `notes.md` for it.".into();
    harness.state_mut().conversations.seed(claude, conversation);
    harness.run_steps(2);
    harness
        .query_all_by_role(Role::Link)
        .find(|n| n.accesskit_node().label().as_deref() == Some("notes.md"))
        .expect("the path is a link")
        .click();
    harness.run_steps(2);
    assert!(
        actions(&harness).contains(&AppAction::OpenSessionFileLink {
            holder: claude,
            from: claude,
            path: dir.path().join("notes.md"),
            line: None,
        }),
        "{:?}",
        actions(&harness)
    );
    // The right pane took it, and the view stayed on the session.
    assert_eq!(harness.state().core().view(), View::Session(claude));
    let panes = harness
        .state()
        .core()
        .views()
        .session_panes_of(claude)
        .cloned()
        .unwrap();
    assert!(panes.right.open);
    harness.get_by_label("DOCUMENT · BETA");
}

#[test]
fn dragging_a_session_bar_saves_its_place_once_on_release() {
    let (mut harness, ids) = harness();
    let (claude, _) = session_with_panes(&mut harness, &ids, None);
    harness.state_mut().dispatch(AppAction::ToggleSessionPane {
        record: claude,
        slot: switchboard::core::PaneSlot::Left,
    });
    harness.run_steps(2);
    harness.state_mut().dispatched.clear();
    let bar = harness
        .get_by_role_and_label(Role::Splitter, "Resize left pane")
        .rect();
    let from = bar.center();
    drag(&mut harness, from, egui::pos2(from.x + 150.0, from.y));
    let saved: Vec<u32> = actions(&harness)
        .iter()
        .filter_map(|a| match a {
            AppAction::SetSessionBar { permille, .. } => Some(*permille),
            _ => None,
        })
        .collect();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert!(
        harness.state().core().views().session_left_permille
            > switchboard::core::WorkingSet::default_bar_permille()
    );
}

/// The request each pane last scrolled for, as the UI keeps it.
fn scrolled(
    harness: &Harness<'static, SwitchboardApp>,
    claude: RecordId,
) -> Option<(PathBuf, Option<u32>, u64)> {
    harness
        .state()
        .ui_state
        .pane_lines
        .get(&(
            switchboard::core::PaneHolder::Session(claude),
            switchboard::core::PaneSlot::Right,
        ))
        .cloned()
}

#[test]
fn a_link_at_a_line_scrolls_its_pane_once_per_click() {
    let (mut harness, ids) = harness();
    let dir = tempfile::tempdir().unwrap();
    let text = (1..=300).fold(String::new(), |t, n| t + "line " + &n.to_string() + "\n");
    std::fs::write(dir.path().join("long.rs"), text).unwrap();
    let (claude, _) = session_with_panes(&mut harness, &ids, Some(dir.path().to_path_buf()));
    let path = dir.path().join("long.rs");
    let link = AppAction::OpenSessionFileLink {
        holder: claude,
        from: claude,
        path: path.clone(),
        line: Some(250),
    };
    harness.state_mut().dispatch(link.clone());
    harness.run_steps(3);
    let first = scrolled(&harness, claude).expect("scrolled once");
    assert_eq!((first.0.clone(), first.1), (path.clone(), Some(250)));
    // Later frames, a close and re-open, and leaving and coming back do
    // not ask again.
    harness.run_steps(3);
    let toggle = AppAction::ToggleSessionPane {
        record: claude,
        slot: switchboard::core::PaneSlot::Right,
    };
    harness.state_mut().dispatch(toggle.clone());
    harness.run_steps(2);
    harness.state_mut().dispatch(toggle);
    harness.run_steps(2);
    showing(&mut harness, View::Board(ids.beta));
    showing(&mut harness, View::Session(claude));
    harness.run_steps(2);
    assert_eq!(scrolled(&harness, claude), Some(first.clone()));
    // A second click on the same link is a new request.
    harness.state_mut().dispatch(link);
    harness.run_steps(3);
    let second = scrolled(&harness, claude).unwrap();
    assert_eq!(second.2, first.2 + 1);
}

#[test]
fn with_the_files_side_open_a_narrow_session_view_folds_a_pane_and_keeps_the_side() {
    let (mut harness, ids) = harness();
    let (claude, codex) = session_with_panes(&mut harness, &ids, None);
    harness.state_mut().dispatch(AppAction::SetFilesOpen(true));
    session_pane_with(
        &mut harness,
        claude,
        switchboard::core::PaneSlot::Left,
        switchboard::core::PaneContent::Edited,
    );
    session_pane_with(
        &mut harness,
        claude,
        switchboard::core::PaneSlot::Right,
        switchboard::core::PaneContent::Session(codex),
    );
    let measured = |harness: &Harness<'static, SwitchboardApp>| {
        harness
            .state()
            .core()
            .pane_width(switchboard::core::PaneHolder::Session(claude))
    };
    harness.run_steps(2);
    let window = 1600.0;
    let beside = window - measured(&harness);
    // Both open need the card's least width and two panes and bars.
    let fold = switchboard::core::carousel::MIN_CARD
        + 2.0 * (switchboard::core::carousel::MIN_PANE + switchboard::core::carousel::BAR);
    for (offset, drawn) in [(1.0, true), (-1.0, false)] {
        harness.set_size(egui::vec2(fold + beside + offset, 900.0));
        harness.run_steps(3);
        let carried = measured(&harness);
        assert_eq!(carried >= fold, drawn, "{carried} against {fold}");
        assert_eq!(
            harness.query_by_label("Resize right pane").is_some(),
            drawn,
            "at {carried}"
        );
        harness.get_by_label("Resize left pane");
        harness.get_by_label("Find");
    }
}

// --- the side panes in a session's own window

/// Puts the claude agent in a window of its own, which headless egui
/// embeds in the main one, with the Files side closed and the main
/// window on the beta board, which takes no pane chord.
///
/// Returns the claude agent's id and the codex agent's, which is of the
/// same project.
fn popout_with_panes(
    harness: &mut Harness<'static, SwitchboardApp>,
    ids: &Seeded,
    cwd: Option<PathBuf>,
) -> (RecordId, RecordId) {
    plain_message_box(harness);
    let claude = seed_claude_at(harness, ids, cwd);
    harness.set_size(egui::vec2(1600.0, 1000.0));
    harness.state_mut().dispatch(AppAction::SetFilesOpen(false));
    harness.state_mut().dispatch(AppAction::PopOut(claude));
    showing(harness, View::Board(ids.beta));
    harness.state_mut().dispatched.clear();
    (claude, ids.agent)
}

/// Whether `record`'s left and right panes are open.
fn panes_open(harness: &Harness<'static, SwitchboardApp>, record: RecordId) -> (bool, bool) {
    harness
        .state()
        .core()
        .views()
        .session_panes_of(record)
        .map_or((false, false), |p| (p.left.open, p.right.open))
}

#[test]
fn a_session_windows_toggles_and_chords_open_and_close_its_own_panes() {
    use switchboard::core::{PaneHolder, PaneSlot};
    const CHOOSER: &str = "Choose what this pane shows, or click a file path on the card.";
    let (mut harness, ids) = harness();
    let (claude, _) = popout_with_panes(&mut harness, &ids, None);
    let width = harness
        .state()
        .core()
        .pane_width(PaneHolder::Session(claude));
    assert!(width > 0.0 && width < 1600.0, "the window's own: {width}");
    for (name, key, slot, open) in [
        ("Left pane", egui::Key::H, PaneSlot::Left, (true, false)),
        ("Right pane", egui::Key::L, PaneSlot::Right, (false, true)),
    ] {
        let toggle = AppAction::ToggleSessionPane {
            record: claude,
            slot,
        };
        for by_chord in [false, true] {
            for want in [open, (false, false)] {
                harness.state_mut().dispatched.clear();
                if by_chord {
                    harness.key_press_modifiers(
                        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                        key,
                    );
                } else {
                    harness.get_by_role_and_label(Role::Button, name).click();
                }
                harness.run_steps(2);
                assert_eq!(actions(&harness), vec![toggle.clone()], "{name}");
                assert_eq!(panes_open(&harness, claude), want, "{name}");
                assert_eq!(harness.query_by_label(CHOOSER).is_some(), want == open);
            }
        }
    }
    assert_eq!(harness.state().core().view(), View::Board(ids.beta));
}

#[test]
fn a_session_windows_bar_saves_its_place_once_on_release() {
    use switchboard::core::PaneSlot;
    let (mut harness, ids) = harness();
    let (claude, _) = popout_with_panes(&mut harness, &ids, None);
    for slot in [PaneSlot::Left, PaneSlot::Right] {
        harness.state_mut().dispatch(AppAction::ToggleSessionPane {
            record: claude,
            slot,
        });
    }
    harness.run_steps(3);
    harness.state_mut().dispatched.clear();
    let left_permille =
        |h: &Harness<'static, SwitchboardApp>| h.state().core().views().session_left_permille;
    let before = left_permille(&harness);
    harness.get_by_role_and_label(Role::Splitter, "Resize right pane");
    let from = harness
        .get_by_role_and_label(Role::Splitter, "Resize left pane")
        .rect()
        .center();
    drag(&mut harness, from, egui::pos2(from.x + 60.0, from.y));
    let saved: Vec<AppAction> = actions(&harness)
        .into_iter()
        .filter(|a| matches!(a, AppAction::SetSessionBar { .. }))
        .collect();
    assert_eq!(
        saved,
        vec![AppAction::SetSessionBar {
            slot: PaneSlot::Left,
            permille: left_permille(&harness),
        }]
    );
    assert!(left_permille(&harness) > before);
}

#[test]
fn a_file_link_in_a_session_window_opens_in_its_panes_and_the_main_window_stays() {
    let (mut harness, ids) = harness();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.md"), "# Notes\n").unwrap();
    let (claude, _) = popout_with_panes(&mut harness, &ids, Some(dir.path().to_path_buf()));
    let mut conversation = two_turns();
    conversation.turns[1].final_text = "See `notes.md` for it.".into();
    harness.state_mut().conversations.seed(claude, conversation);
    harness.run_steps(3);
    click_link(&mut harness, "notes.md");
    let did = actions(&harness);
    assert!(
        did.contains(&AppAction::OpenSessionFileLink {
            holder: claude,
            from: claude,
            path: dir.path().join("notes.md"),
            line: None,
        }),
        "{did:?}"
    );
    assert!(
        !did.iter()
            .any(|a| matches!(a, AppAction::ShowFileRef { .. })),
        "{did:?}"
    );
    assert_eq!(panes_open(&harness, claude), (false, true));
    harness.get_by_label("DOCUMENT · BETA");
    assert_eq!(harness.state().core().view(), View::Board(ids.beta));
}

#[test]
fn a_session_in_a_session_windows_pane_draws_whole_with_pop_out_and_no_back() {
    let (mut harness, ids) = harness();
    let (claude, codex) = popout_with_panes(&mut harness, &ids, None);
    session_pane_with(
        &mut harness,
        claude,
        switchboard::core::PaneSlot::Left,
        switchboard::core::PaneContent::Session(codex),
    );
    harness.get_by_label("SESSION");
    assert_eq!(message_fields(&harness).len(), 2);
    let buttons = |h: &Harness<'static, SwitchboardApp>| {
        ["Pop out", "Close window", "Back"]
            .map(|b| h.query_all_by_role_and_label(Role::Button, b).count())
    };
    // The window's own header, then the pane's as well: so narrow a
    // header keeps its actions under More.
    assert_eq!(buttons(&harness), [0, 1, 0]);
    harness
        .query_all_by_label("More")
        .min_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
        .expect("the pane's More")
        .click();
    harness.run_steps(2);
    harness.get_by_label_contains("Actions").click();
    harness.run_steps(2);
    assert_eq!(buttons(&harness), [1, 1, 0]);
    click(&mut harness, "Pop out");
    assert_eq!(actions(&harness), vec![AppAction::PopOut(codex)]);
}

#[test]
fn the_session_in_a_session_windows_pane_is_read_whatever_the_main_window_shows() {
    let transcripts = FakeTranscripts::with(long_conversation(3));
    let (mut harness, ids, claude) = long_session(&transcripts);
    // The codex agent has the window, and claude is in its pane.
    harness.state_mut().dispatch(AppAction::PopOut(ids.agent));
    session_pane_with(
        &mut harness,
        ids.agent,
        switchboard::core::PaneSlot::Left,
        switchboard::core::PaneContent::Session(claude),
    );
    let app = harness.state_mut();
    app.conversations.clear();
    app.core_mut_for_seeding().seed_view(View::Dispatch);
    app.poll_now();
    assert!(app.conversations.contains(claude));
}

#[test]
fn a_shell_shown_in_two_windows_draws_its_terminal_in_one() {
    const NOTE: &str = "This terminal is shown in another window.";
    let (mut harness, ids) = harness();
    harness.set_size(egui::vec2(1600.0, 1000.0));
    harness.state_mut().dispatch(AppAction::SetFilesOpen(false));
    // A command that is not running draws no terminal of its own.
    harness.state_mut().dispatch(AppAction::PopOut(ids.build));
    session_pane_with(
        &mut harness,
        ids.build,
        switchboard::core::PaneSlot::Left,
        switchboard::core::PaneContent::Session(ids.server),
    );
    let count =
        |h: &Harness<'static, SwitchboardApp>, label: &str| h.query_all_by_label(label).count();
    showing(&mut harness, View::Session(ids.server));
    assert_eq!(count(&harness, "Embedded terminal disabled."), 1);
    assert_eq!(count(&harness, NOTE), 1);
    // Once the main window shows something else, the pane has it.
    showing(&mut harness, View::Board(ids.beta));
    assert_eq!(count(&harness, "Embedded terminal disabled."), 1);
    assert_eq!(count(&harness, NOTE), 0);
}

// ---- quoted names and the card, pane and notice script lines -------------

/// The set called `name`.
fn set_named<'a>(
    harness: &'a Harness<'static, SwitchboardApp>,
    name: &str,
) -> Option<&'a switchboard::core::WorkingSet> {
    harness
        .state()
        .core()
        .working_sets()
        .iter()
        .find(|s| s.name == name)
}

#[test]
fn script_lines_take_quoted_project_session_and_set_names() {
    let (mut harness, _) = harness();
    switchboard::script::run(
        harness.state_mut(),
        r#"add-project "my proj" /tmp/my-proj
new-shell "my proj" "my shell"
new-working-set "Seasonal prices"
working-set "Seasonal prices"
add-to-working-set "my shell" "Seasonal prices"
place-card "Seasonal prices" "my shell" 30 2 10 7"#,
    );
    let core = harness.state().core();
    let proj = core
        .workspaces()
        .iter()
        .find(|w| w.project.name == "my proj")
        .expect("the project");
    let shell = proj
        .sessions
        .iter()
        .find(|s| s.name == "my shell")
        .expect("the session")
        .id;
    let set = set_named(&harness, "Seasonal prices").expect("the set");
    assert_eq!(core.view(), View::WorkingSet(set.id));
    let rect = switchboard::core::grid::clamp(switchboard::core::GridRect {
        x: 30,
        y: 2,
        w: 10,
        h: 7,
    });
    assert!(
        set.items
            .iter()
            .any(|i| i.target == PinTarget::Session(shell) && i.rect == rect),
        "{:?}",
        set.items
    );

    switchboard::script::run(
        harness.state_mut(),
        r#"rename-working-set "Seasonal prices" "Winter prices"
clone-working-set "Winter prices""#,
    );
    assert!(set_named(&harness, "Seasonal prices").is_none());
    assert!(set_named(&harness, "Winter prices").is_some());
    let count = harness.state().core().working_sets().len();
    assert_eq!(count, 2, "the clone is made");
    switchboard::script::run(harness.state_mut(), r#"delete-working-set "Winter prices""#);
    assert_eq!(harness.state().core().working_sets().len(), 1);
    assert!(set_named(&harness, "Winter prices").is_none());
}

/// `add-to-working-set` takes the rest of the line as the set's name,
/// bare or quoted, and no set called by its first word is touched.
#[test]
fn add_to_working_set_takes_a_set_name_with_spaces() {
    let (mut harness, ids) = harness();
    switchboard::script::run(
        harness.state_mut(),
        "new-working-set Seasonal\nnew-working-set \"Seasonal prices\"\nadd-to-working-set build Seasonal prices\nadd-to-working-set server \"Seasonal prices\"",
    );
    let set = set_named(&harness, "Seasonal prices").expect("the set");
    let targets: Vec<_> = set.items.iter().map(|i| i.target.clone()).collect();
    assert_eq!(
        targets,
        [
            PinTarget::Session(ids.build),
            PinTarget::Session(ids.server)
        ]
    );
    assert!(set_named(&harness, "Seasonal").unwrap().items.is_empty());
}

/// `item-open` takes a quoted agent with a space in its name.
#[test]
fn item_open_takes_a_quoted_agent() {
    let (mut harness, _) = harness();
    harness.state_mut().dispatch(AppAction::ItemsLoaded {
        agent: "ops team".into(),
        result: Ok(Some(switchboard::core::items::ItemStore::default())),
    });
    switchboard::script::run(
        harness.state_mut(),
        r#"item-open "ops team" Ship it | yes=go"#,
    );
    let store = harness
        .state()
        .core()
        .standing_items("ops team")
        .expect("the agent's items");
    let titles: Vec<_> = store.items.iter().map(|i| i.title.as_str()).collect();
    assert_eq!(titles, ["Ship it"]);
}

#[test]
fn place_file_card_adds_moves_and_refuses_an_occupied_rect() {
    use switchboard::core::{GridRect, grid};
    let (mut harness, ids) = harness();
    switchboard::script::run(
        harness.state_mut(),
        "new-working-set Desk\nadd-to-working-set build Desk",
    );
    let file = PinTarget::File(ids.alpha, PathBuf::from("notes/plan one.md"));
    let rect_of = |harness: &Harness<'static, SwitchboardApp>, target: &PinTarget| {
        let set = set_named(harness, "Desk").unwrap();
        let found: Vec<_> = set.items.iter().filter(|i| i.target == *target).collect();
        assert!(found.len() <= 1, "a card twice: {:?}", set.items);
        found.first().map(|i| i.rect)
    };
    let build = rect_of(&harness, &PinTarget::Session(ids.build)).expect("the build card");

    switchboard::script::run(
        harness.state_mut(),
        r#"place-file-card Desk alpha "notes/plan one.md" 40 0 10 8"#,
    );
    let first = grid::clamp(GridRect {
        x: 40,
        y: 0,
        w: 10,
        h: 8,
    });
    assert_eq!(rect_of(&harness, &file), Some(first));

    switchboard::script::run(
        harness.state_mut(),
        r#"place-file-card Desk alpha "notes/plan one.md" 40 20 10 8"#,
    );
    let moved = grid::clamp(GridRect {
        x: 40,
        y: 20,
        w: 10,
        h: 8,
    });
    assert_eq!(rect_of(&harness, &file), Some(moved));

    let line = format!(
        r#"place-file-card Desk alpha "notes/plan one.md" {} {} {} {}"#,
        build.x, build.y, build.w, build.h
    );
    switchboard::script::run(harness.state_mut(), &line);
    assert_eq!(rect_of(&harness, &file), Some(moved));
    assert_eq!(
        rect_of(&harness, &PinTarget::Session(ids.build)),
        Some(build)
    );
}

#[test]
fn set_pane_widths_sets_both_bars_and_refuses_a_bad_number() {
    let (mut harness, _) = harness();
    switchboard::script::run(
        harness.state_mut(),
        "new-working-set \"Seasonal prices\"\nset-pane-widths \"Seasonal prices\" 150 300",
    );
    let bars = |harness: &Harness<'static, SwitchboardApp>| {
        let set = set_named(harness, "Seasonal prices").unwrap();
        (set.left_permille, set.right_permille)
    };
    assert_eq!(bars(&harness), (150, 300));
    switchboard::script::run(
        harness.state_mut(),
        "set-pane-widths \"Seasonal prices\" 2000 250",
    );
    assert_eq!(bars(&harness), (1000, 250));
    switchboard::script::run(
        harness.state_mut(),
        "set-pane-widths \"Seasonal prices\" 100 wide",
    );
    assert_eq!(bars(&harness), (1000, 250));
}

#[test]
fn dismiss_lan_notice_hides_the_toast_and_keeps_the_finding() {
    let (mut harness, _) = harness();
    harness
        .state_mut()
        .watch_local_network("switchboard-test-444");
    harness
        .state_mut()
        .dispatch(AppAction::HostServerOutlived(7));
    assert!(harness.state().core().lan_toast().is_some());
    switchboard::script::run(harness.state_mut(), "dismiss-lan-notice");
    assert!(harness.state().core().lan_toast().is_none());
    assert_eq!(harness.state().core().lan_outlived(), Some(7));
}

#[test]
fn standing_board_reuses_its_pane_and_keeps_the_staged_answer_while_filtering() {
    use switchboard::core::{PaneContent, PaneSlot};
    let (mut h, _) = items_harness(true);
    let ops = h.state().core().standing_record_named("ops").unwrap();
    showing(&mut h, View::Session(ops));
    click(&mut h, "Items · 2");
    assert!(actions(&h).contains(&AppAction::SetSessionPaneContent {
        record: ops,
        slot: PaneSlot::Right,
        content: Some(PaneContent::Items("ops".into())),
    }));
    click(&mut h, "merge (recommended)");
    h.get_by_label("it merges");
    click(&mut h, "Needs you");
    assert!(h.query_by_label("Deploy tonight?").is_none());
    h.get_by_label("Send 1 answer");
    click(&mut h, "All items");
    h.get_by_label("Deploy tonight?");
    click(&mut h, "Items · 2");
    assert!(h.query_by_label("Merge the branch?").is_none());
    click(&mut h, "Items · 2");
    h.get_by_label("Send 1 answer");
    assert!(sent_items(&h).is_empty());
}

/// Beside its Items pane a standing agent's header stays at two rows:
/// when the actions do not fit the second one they go into More.
#[test]
fn a_standing_header_keeps_to_two_rows_beside_its_items() {
    let (mut h, _) = items_harness(true);
    let ops = h.state().core().standing_record_named("ops").unwrap();
    showing(&mut h, View::Session(ops));
    click(&mut h, "Items · 2");
    for width in [1280.0, 1400.0, 1512.0, 1600.0, 1728.0, 2200.0] {
        h.set_size(egui::vec2(width, 944.0));
        h.run_steps(4);
        let row = h.get_by_label("Expand activity").rect().center().y;
        assert!(
            h.query_all_by_label("More")
                .any(|n| (n.rect().center().y - row).abs() < 4.0),
            "More wrapped below the toggles at {width}"
        );
    }
}

#[test]
fn standing_board_never_overwrites_a_saved_pane_without_a_choice() {
    use switchboard::core::{PaneContent, PaneSlot};
    let (mut h, ops, _) = standing_harness("Watch.", None);
    for (slot, content) in [
        (PaneSlot::Left, PaneContent::Edited),
        (PaneSlot::Right, PaneContent::Items("other".into())),
    ] {
        h.state_mut().dispatch(AppAction::SetSessionPaneContent {
            record: ops,
            slot,
            content: Some(content),
        });
        h.state_mut()
            .dispatch(AppAction::ToggleSessionPane { record: ops, slot });
    }
    h.run_steps(3);
    h.state_mut().dispatched.clear();
    click(&mut h, "Items");
    assert!(
        !actions(&h)
            .iter()
            .any(|a| matches!(a, AppAction::SetSessionPaneContent { .. }))
    );
    click(&mut h, "Replace left pane");
    assert!(actions(&h).contains(&AppAction::SetSessionPaneContent {
        record: ops,
        slot: PaneSlot::Left,
        content: Some(PaneContent::Items("ops".into())),
    }));
}

#[test]
fn settings_shortcut_searches_across_sections_and_escape_preserves_the_view() {
    let (mut h, ids) = harness();
    showing(&mut h, View::Board(ids.alpha));
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
    h.run_steps(3);
    let search = h
        .query_all_by_role(Role::TextInput)
        .find(|node| {
            node.accesskit_node()
                .placeholder()
                .is_some_and(|s| s.starts_with("Find a setting"))
        })
        .unwrap();
    search.focus();
    search.type_text("worktrees");
    h.run_steps(2);
    h.get_by_label("Ticket worktrees");
    assert!(h.query_by_label("Appearance").is_none());
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(h.state().ui_state.preferences.is_none());
    assert_eq!(h.state().core().view(), View::Board(ids.alpha));
}

#[test]
fn dispatch_notes_stay_with_their_ticket_across_project_filters() {
    let (mut h, _) = harness();
    let mut status = dispatch_status();
    let mut decision = status.tickets[0].decisions[0].clone();
    decision.multiple = false;
    decision.options = vec!["proceed".into()];
    status.tickets[0].decisions = vec![decision.clone()];
    decision.ticket = "t2".into();
    status.tickets[1].decisions = vec![decision];
    h.state_mut()
        .dispatch(AppAction::DispatchStatus(Some(status)));
    showing(&mut h, View::Dispatch);
    h.query_all_by_label("Orchard").next().unwrap().click();
    h.run_steps(2);
    let field = h.get_by_role(Role::MultilineTextInput);
    field.focus();
    field.type_text("Orchard only");
    h.run_steps(2);
    h.query_all_by_label("PTA").next().unwrap().click();
    h.run_steps(2);
    click(&mut h, "proceed");
    assert!(actions(&h).contains(&AppAction::DispatchDecide {
        ticket: "t2".into(),
        decision: "d1".into(),
        answer: "proceed".into(),
        note: None,
    }));
}

#[test]
fn dispatch_console_is_separate_from_the_queue_and_preserves_filters() {
    let (mut h, _) = harness();
    h.state_mut()
        .dispatch(AppAction::DispatchStatus(Some(dispatch_status())));
    showing(&mut h, View::Dispatch);
    type_into(&mut h, "Filter", "roster");
    click(&mut h, "Runner & console");
    h.get_by_label("Open console");
    assert!(h.query_by_label("Filter").is_none());
    click(&mut h, "Tickets");
    assert_eq!(h.state().ui_state.dispatch_listing.text, "roster");
    h.get_by_label("#9 Roster import");
}

#[test]
fn codex_standing_board_drafts_into_chat_without_submitting_or_overwriting() {
    let (mut h, _) = agent_items_harness(true, AgentKind::Codex);
    plain_message_box(&mut h);
    let id = h.state().core().standing_record_named("ops").unwrap();
    h.state_mut()
        .ui_state
        .input_drafts
        .insert(id, "Keep the release notes.".into());
    click_in_list(&mut h, "done");
    click_in_list(&mut h, "merge (recommended)");
    click(&mut h, "Draft in Codex");
    assert_eq!(h.state().core().view(), View::Session(id));
    assert_eq!(
        draft(&h, id).as_deref(),
        Some("Keep the release notes.\nd1 merge, d2 done")
    );
    assert!(sent_items(&h).is_empty());
    assert!(
        !actions(&h)
            .iter()
            .any(|a| matches!(a, AppAction::SendMessage { .. }))
    );
    let board = h.state().core().standing_items("ops").unwrap();
    assert!(board.items[0].answer.is_none());
}

#[test]
fn codex_standing_session_reads_the_rollout_and_drafts_in_the_open_editor() {
    use switchboard::adapters::transcript::AgentTranscripts;

    let (mut h, _) = agent_items_harness(true, AgentKind::Codex);
    let id = h.state().core().standing_record_named("ops").unwrap();
    let handle = ResumeHandle::Codex {
        rollout_id: "ops-thread".into(),
        transcript: Some(PathBuf::from("tests/fixtures/codex-small.jsonl")),
    };
    h.state_mut()
        .conversations
        .seed(id, AgentTranscripts.read_standing(&handle).unwrap());
    showing(&mut h, View::Session(id));
    h.get_by_label("What still needs my attention?");
    h.get_by_label_contains("ctx 28k / 272k (10%)");
    h.get_by_label("All 18 importer tests passed. I updated the handoff.");
    assert!(h.query_by_label_contains("INTERNAL ONLY").is_none());
    click(&mut h, "Items · 2");
    h.run_steps(3);
    click(&mut h, "hold");
    click(&mut h, "Draft in Codex");
    assert_eq!(
        h.state().ui_state.prompt_boxes.editors[&id]
            .core()
            .doc()
            .rendered(),
        "d1 hold"
    );
    assert!(sent_items(&h).is_empty());
}

#[test]
fn create_a_codex_standing_agent_from_the_rail_with_its_items_open() {
    let (mut h, _) = harness();
    click(&mut h, "+ Standing agent");
    h.run_steps(3);
    assert!(h.get_by_label("Start agent").accesskit_node().is_disabled());
    type_into(&mut h, "Agent name", "release-desk");
    type_into(&mut h, "Instructions (optional)", "Check the release.");
    click(&mut h, "Start agent");
    h.run_steps(3);
    assert!(actions(&h).contains(&AppAction::NewStanding {
        name: "release-desk".into(),
        agent: AgentKind::Codex,
        instructions: Some("Check the release.".into()),
        launch_flags: vec![],
        remote_control: false,
    }));
    let core = h.state().core();
    let id = core.standing_record_named("release-desk").unwrap();
    assert_eq!(core.view(), View::Session(id));
    let panes = core.views().session_panes_of(id).unwrap();
    assert!(panes.right.open);
    assert_eq!(
        panes.right.content,
        Some(switchboard::core::PaneContent::Items("release-desk".into()))
    );
}

#[test]
fn codex_session_reads_from_disk_after_a_poll_and_on_append() {
    use std::io::Write;

    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(include_bytes!("fixtures/codex-small.jsonl"))
        .unwrap();
    let services = Services {
        transcripts: Arc::new(switchboard::adapters::transcript::AgentTranscripts),
        ..fakes::services()
    };
    let (mut h, ids) = harness_sized(services, egui::vec2(1200.0, 900.0));
    let core = h.state_mut().core_mut_for_seeding();
    let mut workspaces = core.workspaces().to_vec();
    let r = workspaces
        .iter_mut()
        .flat_map(|w| &mut w.sessions)
        .find(|r| r.id == ids.agent)
        .unwrap();
    r.resume = Some(ResumeHandle::Codex {
        rollout_id: "ops-thread".into(),
        transcript: Some(file.path().to_owned()),
    });
    core.seed(workspaces, vec![]);
    showing(&mut h, View::Session(ids.agent));
    h.state_mut().poll_now();
    h.run_steps(3);
    h.get_by_label("What still needs my attention?");
    file.write_all(
        br#"{"type":"event_msg","payload":{"type":"user_message","message":"One more thing"}}
{"type":"event_msg","payload":{"type":"agent_message","message":"Ready for another question."}}
"#,
    )
    .unwrap();
    h.state_mut().poll_now();
    h.run_steps(3);
    h.get_by_label("Ready for another question.");
}

#[test]
fn schedule_board_creates_pauses_edits_and_deletes_a_message() {
    let (mut h, id, _) = standing_harness("", None);
    click(&mut h, "Schedules");
    h.run_steps(3);
    click(&mut h, "New schedule");
    h.run_steps(3);
    type_into(&mut h, "Message", "Review open decisions");
    h.run_steps(3);
    click(&mut h, "Daily");
    h.run_steps(3);
    click(&mut h, "Save schedule");
    h.run_steps(3);
    h.get_by_label("Review open decisions");
    click(&mut h, "Pause");
    click(&mut h, "Edit");
    h.run_steps(3);
    click(&mut h, "Weekly");
    h.run_steps(3);
    click(&mut h, "Save schedule");
    h.run_steps(3);
    click(&mut h, "Resume");
    let tasks = &h
        .state()
        .core()
        .session(id)
        .unwrap()
        .standing
        .as_ref()
        .unwrap()
        .schedules;
    assert_eq!(
        tasks[0].repeat,
        switchboard::core::schedules::Repeat::Weekly
    );
    click(&mut h, "Delete");
    click(&mut h, "Confirm delete");
    h.run_steps(3);
    h.get_by_label("No scheduled messages yet.");
}

#[test]
fn schedule_delivers_once_to_the_existing_pane_without_changing_the_draft() {
    use switchboard::core::schedules::{Change, Repeat, State};
    let host = FakeHost::default();
    let mut app = test_app(fake_services(
        FakeOpener::default(),
        FakeSecrets::default(),
        host.clone(),
    ));
    let mut ws = Workspace::new(project("Standing agents", at(100)));
    let mut agent = record(
        ws.project.id,
        "ops",
        SessionKind::Agent(AgentKind::ClaudeCode),
        0,
    );
    agent.standing = Some(switchboard::core::Standing::default());
    agent.activity = Activity::Idle;
    let id = agent.id;
    let pane = HostId(id.host_name());
    ws.sessions.push(agent);
    app.core_mut_for_seeding().seed(
        vec![ws],
        vec![HostStatus {
            id: pane.clone(),
            liveness: Liveness::Running {
                pid: 42,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }],
    );
    host.state().snapshots.insert(pane.clone(), "❯".into());
    app.ui_state.input_drafts.insert(id, "unfinished".into());
    let due = chrono::Local::now().naive_local();
    app.dispatch(AppAction::Schedule(
        id,
        Change::Save {
            key: None,
            message: "Brief me".into(),
            due,
            repeat: Repeat::Once,
        },
    ));
    for _ in 0..2 {
        app.dispatch(AppAction::CheckSchedules(due));
        app.settle_host();
    }
    assert_eq!(
        host.state().written,
        vec![(pane, switchboard::core::schedules::wake_prompt("Brief me"))]
    );
    assert_eq!(app.ui_state.input_drafts[&id], "unfinished");
    assert_eq!(
        app.core()
            .session(id)
            .unwrap()
            .standing
            .as_ref()
            .unwrap()
            .schedules[0]
            .state,
        State::Sent
    );
}

// --- the Dispatch tickets side pane

/// A picture as the reader hands it over: an 8 by 8 PNG of one colour,
/// declared as `width` by `height`, so one too large to draw costs nothing.
fn pane_picture(width: u32, height: u32) -> switchboard::ports::evidence::FileBody {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(8, 8, image::Rgb([40, 120, 110]))
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    switchboard::ports::evidence::FileBody::Picture(switchboard::ports::evidence::Picture {
        bytes: out.into_inner().into(),
        width,
        height,
    })
}

/// Orchard with one ticket at an open gate, whose attempt left two
/// pictures, notes and a secret.
fn orchard_at_a_gate() -> switchboard::ports::dispatch::Status {
    use switchboard::ports::dispatch::{
        AttemptView, DecisionView, EvidenceView, ProjectView, Status, TicketView,
    };
    let shot = |rel: &str| EvidenceView {
        path: format!("/d/t1/try/{rel}").into(),
        rel: rel.into(),
        bytes: 9,
        modified_ms: 5,
    };
    Status {
        projects: vec![ProjectView {
            name: "Orchard".into(),
            ..ProjectView::default()
        }],
        tickets: vec![TicketView {
            id: "t1".into(),
            project: "Orchard".into(),
            number: Some(12),
            title: "One file per entry".into(),
            state: "active".into(),
            stages: vec!["try".into(), "accept".into()],
            stage: 1,
            updated_ms: 10,
            decisions: vec![DecisionView {
                id: "d1".into(),
                ticket: "t1".into(),
                stage: "accept".into(),
                name: "accept".into(),
                question: "Does it look right?".into(),
                options: vec!["accept".into(), "fix".into()],
                recommendation: Some("accept".into()),
                state: "pending".into(),
                ..DecisionView::default()
            }],
            attempts: vec![AttemptView {
                stage: "try".into(),
                n: 1,
                state: "complete".into(),
                head: Some("abcdef1234567890".into()),
                ended_ms: Some(9),
                artifacts: vec![
                    ("notes".into(), "/d/t1/try/notes.md".into()),
                    ("token".into(), "/d/t1/try/token".into()),
                ],
                secret: vec!["token".into()],
                evidence: vec![shot("gate.png"), shot("wide.png")],
                ..AttemptView::default()
            }],
            ..TicketView::default()
        }],
        ..Status::default()
    }
}

/// A standing agent's items harness with its session card shown in the
/// set's carousel, Orchard's status in, and the pictures of `evidence`.
fn tickets_pane_harness(
    evidence: &fakes::FakeEvidence,
) -> (Harness<'static, SwitchboardApp>, switchboard::core::SetId) {
    use switchboard::core::SetLayout;
    evidence.state().files = [
        (PathBuf::from("/d/t1/try/gate.png"), Ok(pane_picture(8, 8))),
        (
            PathBuf::from("/d/t1/try/wide.png"),
            Ok(pane_picture(90_000, 8)),
        ),
    ]
    .into();
    let services = Services {
        evidence: Box::new(evidence.clone()),
        ..fakes::services()
    };
    let (mut harness, _) = harness_sized(services, egui::vec2(1512.0, 982.0));
    egui_extras::install_image_loaders(&harness.ctx);
    let mut p = project("Standing agents", at(100));
    p.root = PathBuf::from(fakes::FakeStanding::ROOT);
    let mut r = record(p.id, "ops", SessionKind::Agent(AgentKind::ClaudeCode), 0);
    r.cwd = PathBuf::from(fakes::FakeStanding::ROOT).join("ops");
    r.standing = Some(switchboard::core::Standing::default());
    let id = r.id;
    let mut ws = Workspace::new(p);
    ws.sessions = vec![r];
    let app = harness.state_mut();
    app.core_mut_for_seeding().seed(vec![ws], vec![]);
    app.dispatch(AppAction::ItemsLoaded {
        agent: "ops".into(),
        result: Ok(None),
    });
    app.dispatch(AppAction::DispatchStatus(Some(orchard_at_a_gate())));
    app.dispatch(AppAction::NewWorkingSet {
        name: Some("Desk".into()),
        clone_of: None,
        with: Some(PinTarget::Session(id)),
        columns: 24,
    });
    let set = app.core().working_sets()[0].id;
    app.dispatch(AppAction::SetSetLayout {
        set,
        layout: SetLayout::Carousel,
    });
    showing(&mut harness, View::WorkingSet(set));
    (harness, set)
}

#[test]
fn tickets_sit_left_and_items_right_of_a_standing_agent_with_the_gates_picture_drawn() {
    use switchboard::core::{PaneContent, PaneSlot, TicketsSource};
    let evidence = fakes::FakeEvidence::default();
    let (mut harness, set) = tickets_pane_harness(&evidence);
    let card = harness.state().core().active_card(set).unwrap();
    for (slot, content) in [
        (PaneSlot::Right, Some(PaneContent::Items("ops".into()))),
        (PaneSlot::Left, None),
    ] {
        harness.state_mut().dispatch(AppAction::SetPaneContent {
            set,
            card: card.clone(),
            slot,
            content,
        });
    }
    harness.state_mut().dispatch(AppAction::TogglePane {
        set,
        slot: PaneSlot::Left,
    });
    harness.run_steps(2);
    click(&mut harness, "Tickets · Orchard");
    assert!(actions(&harness).contains(&AppAction::SetPaneContent {
        set,
        card,
        slot: PaneSlot::Left,
        content: Some(PaneContent::Tickets(TicketsSource {
            host: None,
            project: "Orchard".into(),
        })),
    }));
    // The gate's question and the picture, without the ticket's page.
    harness.get_by_label("Does it look right?");
    harness.get_by_label("• accept (recommended)");
    harness.get_by_label("try · attempt 1 · abcdef12");
    frames_until(&mut harness, "the picture read", |h| {
        h.query_by_label_contains("too large to draw here")
            .is_some()
    });
    let left = harness.get_by_label("Tickets · Orchard").rect();
    let right = harness.get_by_label("Items · ops").rect();
    assert!(left.right() < right.left(), "{left:?} {right:?}");
    assert!(matches!(harness.state().core().view(), View::WorkingSet(_)));

    // The other picture is over what a texture may be; a secret is never
    // asked for.
    harness.get_by_label_contains("90000 by 8 pixels is too large to draw here");
    let asked: Vec<PathBuf> = evidence
        .state()
        .asked
        .iter()
        .map(|r| r.path.clone())
        .collect();
    assert_eq!(
        asked,
        [
            PathBuf::from("/d/t1/try/gate.png"),
            PathBuf::from("/d/t1/try/wide.png")
        ],
        "each once"
    );
    assert!(harness.query_by_label("token").is_none());

    // One click to the full picture, and Done back.
    click(&mut harness, "Picture gate.png");
    harness.get_by_label("8 × 8");
    click(&mut harness, "Done");
    assert!(harness.query_by_label("8 × 8").is_none());
    assert!(actions(&harness).iter().any(|a| matches!(
        a,
        AppAction::PaneGroupSeen { stage, n: 1, .. } if stage == "try"
    )));
}

#[test]
fn the_chooser_asks_a_paired_host_once_and_offers_its_projects() {
    use switchboard::adapters::fakes::FakeHostLink;
    use switchboard::core::tickets::{TicketListing, TicketProject, TicketSummary};
    use switchboard::core::{PaneContent, PaneSlot, TicketsSource};
    use switchboard::ports::paired_hosts::{HostEvent, HostListing, HostReport, PairedHost};
    let link = FakeHostLink::default();
    let services = Services {
        host_link: Box::new(link.clone()),
        ..fakes::services()
    };
    let (mut harness, ids) = harness_sized(services, egui::vec2(1512.0, 982.0));
    let studio = uuid::Uuid::from_u128(3);
    let record = ids.agent;
    let app = harness.state_mut();
    app.dispatch(AppAction::PairedHostsLoaded(Ok(vec![PairedHost {
        server_id: studio,
        name: "studio".into(),
        addresses: vec!["studio.local:43187".into()],
        scope: switchboard::ports::remote::Scope::Read,
        paired: at(0),
        token_id: uuid::Uuid::from_u128(4),
        broken: None,
    }])));
    app.dispatch(AppAction::ToggleSessionPane {
        record,
        slot: PaneSlot::Left,
    });
    showing(&mut harness, View::Session(record));
    harness.run_steps(4);
    assert_eq!(link.state().lists, [studio], "asked once");
    let listing = TicketListing {
        connected: true,
        projects: vec![TicketProject {
            name: "Orchard".into(),
            ..TicketProject::default()
        }],
        tickets: vec![TicketSummary {
            id: "t1".into(),
            project: "Orchard".into(),
            title: "One file per entry".into(),
            state: "active".into(),
            ..TicketSummary::default()
        }],
        dropped: 0,
    };
    link.state().events.push(HostEvent::Report {
        server_id: studio,
        report: HostReport::Listing(Box::new(HostListing::for_panes(listing))),
    });
    harness.run_steps(3);
    click(&mut harness, "Tickets · Orchard");
    let source = TicketsSource {
        host: Some(studio),
        project: "Orchard".into(),
    };
    assert!(
        actions(&harness).contains(&AppAction::SetSessionPaneContent {
            record,
            slot: PaneSlot::Left,
            content: Some(PaneContent::Tickets(source)),
        })
    );
    harness.get_by_label("Tickets · Orchard on studio");
    let watch = link.state().follows.last().unwrap()[0].clone();
    assert!(watch.listing && watch.tickets.is_empty());
    assert_eq!(watch.details, ["t1"]);
}
