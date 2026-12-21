//! State-transition tests for the core. Every test dispatches actions at
//! an explicit `Clock` and asserts on state and returned effects.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uuid::Uuid;

use super::action::{AppAction, AppCore, Clock, Composer, Effect, Notice, UNDO_WINDOW, View};
use super::controller::{MenuKind, UiRequest};
use super::definitions::entry_hash;
use super::diff::{DiffRange, runs};
use super::model::{
    Activity, AgentKind, Approval, CardState, Discarded, GridRect, Launch, PinTarget, Project,
    ProjectEnv, ProjectId, RecordId, ResumeHandle, SavedView, SessionKind, SessionRecord, SetId,
    SetRule, Settings, SideTab, Space, SpaceId, ThemeMode, Views, WindowFrame, Workspace,
};
use super::model::{BACKGROUND_HOLD, StopPending, WAKEUP_HOLD, Wakeup};
use super::model::{DispatchRole, HiddenKinds, KindGroup};
use super::reconcile::RECORD_ID_ENV;
use crate::ports::agent::AgentLaunch;
use crate::ports::changes::{DiffBody, DiffLine, FileDiff, FileStatus, LineKind};
use crate::ports::controller::{Button, ControllerEvent, Direction};
use crate::ports::events::{EventKind, SessionEvent};
use crate::ports::host::{HostId, HostStatus, Liveness};
use crate::ports::project_config::{DefinedEntry, ProjectConfig};
use crate::ports::store::{Loaded, StoreError};

// --- fixtures

fn project(name: &str) -> Project {
    let t = Clock::at(0).wall;
    Project {
        id: ProjectId::new(),
        name: name.into(),
        root: PathBuf::from("/tmp/proj"),
        tags: vec![],
        notes: String::new(),
        pinned: vec![],
        env: ProjectEnv::default(),
        shown: Vec::new(),
        created: t,
        last_active: t,
        space: SpaceId::DEFAULT,
        op: None,
        env_sets: Vec::new(),
    }
}

fn record(project: ProjectId, kind: SessionKind, order: u32) -> SessionRecord {
    let t = Clock::at(0).wall;
    SessionRecord {
        id: RecordId::new(),
        project,
        name: format!("s{order}"),
        kind,
        cwd: PathBuf::from("/tmp/proj"),
        launch: match kind {
            SessionKind::Agent(_) | SessionKind::Shell => Launch::Shell,
            SessionKind::Command | SessionKind::Service => Launch::Command {
                command: "npm run dev".into(),
                shell: "/bin/zsh".into(),
            },
        },
        env_profile: None,
        created: t,
        last_seen: t,
        notes: String::new(),
        resume: None,
        autostart: false,
        layout: super::model::CardLayout { order, group: None },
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

fn claude_handle() -> ResumeHandle {
    ResumeHandle::ClaudeCode {
        session_id: Uuid::new_v4(),
        transcript: Some(PathBuf::from("/tmp/transcript.jsonl")),
    }
}

fn running(id: RecordId) -> HostStatus {
    HostStatus {
        id: HostId(id.host_name()),
        liveness: Liveness::Running {
            pid: 42,
            command: "x".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    }
}

fn exited(id: RecordId, code: Option<i32>) -> HostStatus {
    HostStatus {
        liveness: Liveness::Exited { code },
        ..running(id)
    }
}

/// A core that has loaded `workspaces` and reconciled against `host`.
fn loaded(workspaces: Vec<Workspace>, host: Vec<HostStatus>) -> (AppCore, Vec<Effect>) {
    let mut core = AppCore::new();
    core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces,
            notices: vec![],
            ..Loaded::default()
        })),
        Clock::at(0),
    );
    let effects = core.dispatch(AppAction::HostListed(host), Clock::at(1));
    (core, effects)
}

/// One workspace with the given records; returns the core, project id, and record ids.
fn with_records(
    kinds: &[SessionKind],
    host: impl Fn(&SessionRecord) -> Option<HostStatus>,
) -> (AppCore, ProjectId, Vec<RecordId>) {
    let p = project("p");
    let pid = p.id;
    let mut w = Workspace::new(p);
    for (i, kind) in kinds.iter().enumerate() {
        w.sessions
            .push(record(pid, *kind, u32::try_from(i).unwrap()));
    }
    let ids: Vec<_> = w.sessions.iter().map(|s| s.id).collect();
    let statuses: Vec<_> = w.sessions.iter().filter_map(&host).collect();
    let (core, _) = loaded(vec![w], statuses);
    (core, pid, ids)
}

fn saves(effects: &[Effect]) -> usize {
    effects
        .iter()
        .filter(|e| matches!(e, Effect::Save(_)))
        .count()
}

fn spawns(effects: &[Effect]) -> Vec<&Effect> {
    effects
        .iter()
        .filter(|e| matches!(e, Effect::Spawn { .. }))
        .collect()
}

fn event(kind: EventKind, at_ms: u64) -> SessionEvent {
    SessionEvent {
        source: None,
        at: Clock::at(at_ms).wall,
        seq: 0,
        record_id: None,
        provider_session_id: None,
        cwd: Some(PathBuf::from("/tmp/proj")),
        transcript_path: None,
        kind,
    }
}

fn agent() -> SessionKind {
    SessionKind::Agent(AgentKind::ClaudeCode)
}

fn codex() -> SessionKind {
    SessionKind::Agent(AgentKind::Codex)
}

/// One cold Claude Code record with a resume handle.
fn resumable_agent() -> (AppCore, RecordId) {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut r = record(p.id, agent(), 0);
    r.resume = Some(claude_handle());
    let id = r.id;
    w.sessions.push(r);
    let (core, _) = loaded(vec![w], vec![]);
    (core, id)
}

/// Runs a fresh Claude Code launch through to `Spawned(Ok)`.
fn launch_agent(core: &mut AppCore, id: RecordId, handle: Option<ResumeHandle>) -> Vec<Effect> {
    core.dispatch(
        AppAction::LaunchPrepared {
            id,
            result: Ok(AgentLaunch {
                item_allow: None,
                argv: vec!["claude".into()],
                env: vec![],
                resume: handle,
            }),
        },
        Clock::at(10),
    );
    core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(20))
}

// --- 1. startup reconcile

#[test]
fn set_theme_saves_settings_once_per_change() {
    let mut core = AppCore::new();
    let effects = core.dispatch(AppAction::SetTheme(ThemeMode::Dark), Clock::at(0));
    assert_eq!(
        effects,
        vec![Effect::SaveSettings(Settings {
            theme: ThemeMode::Dark,
            ..Settings::default()
        })]
    );
    assert_eq!(core.settings().theme, ThemeMode::Dark);
    assert!(
        core.dispatch(AppAction::SetTheme(ThemeMode::Dark), Clock::at(1))
            .is_empty()
    );
}

#[test]
fn restart_kills_the_pane_and_spawns_again() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let r = record(p.id, SessionKind::Service, 0);
    let id = r.id;
    w.sessions.push(r);
    let (mut core, _) = loaded(vec![w], vec![running(id)]);
    let effects = core.dispatch(AppAction::RestartSession(id), Clock::at(1));
    // The run opened on the record is saved first.
    assert_eq!(saves(&effects), 1);
    assert!(matches!(effects[1], Effect::Kill(ref h) if h.0 == id.host_name()));
    assert!(matches!(effects[2], Effect::Spawn { id: sid, .. } if sid == id));
    assert_eq!(effects.len(), 3);
    assert_eq!(core.session(id).unwrap().runs.len(), 1);
    // While the relaunch is in flight a second restart does nothing.
    assert!(
        core.dispatch(AppAction::RestartSession(id), Clock::at(2))
            .is_empty()
    );
}

#[test]
fn remove_of_a_cold_record_forgets_its_scrollback() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let r = record(p.id, SessionKind::Shell, 0);
    let id = r.id;
    w.sessions.push(r);
    let (mut core, _) = loaded(vec![w], vec![]);
    core.dispatch(AppAction::RemoveSession(id), Clock::at(1));
    assert!(core.session(id).is_none(), "off the board at once");
    // The record and its scrollback go once the undo window closes.
    let effects = core.dispatch(AppAction::Tick, Clock::at(12_000));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Forget(h) if h.0 == id.host_name()))
    );
    assert!(!effects.iter().any(|e| matches!(e, Effect::Kill(_))));
    assert!(core.session(id).is_none());
}

#[test]
fn a_removed_session_comes_back_within_the_undo_window() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell], |s| Some(running(s.id)));
    let id = ids[0];
    let shell = PinTarget::Session(id);
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(shell.clone()),
            columns: 24,
        },
        Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    let e = core.dispatch(AppAction::RemoveSession(id), Clock::at(2));
    assert!(core.session(id).is_none());
    assert!(
        !e.iter().any(|e| matches!(e, Effect::Save(_))),
        "nothing on disk changes until the window closes: {e:?}"
    );
    assert!(core.sets_holding(&shell).is_empty(), "its card is gone");
    let notice = core.notice().expect("the removal notice");
    assert_eq!(notice.text, "Removed s0");
    assert_eq!(notice.undo, Some(id));
    assert_eq!(notice.expires_at, Some(Clock::at(2).mono + UNDO_WINDOW));
    // Undo puts the record and its cards back and drops the notice.
    let e = core.dispatch(AppAction::UndoRemove(id), Clock::at(5));
    assert!(core.session(id).is_some());
    assert_eq!(core.workspace(pid).unwrap().sessions.len(), 1);
    assert_eq!(core.sets_holding(&shell), vec![set]);
    assert!(core.notice().is_none());
    assert!(e.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    // Once the window has closed there is nothing to undo.
    core.dispatch(AppAction::RemoveSession(id), Clock::at(6));
    let e = core.dispatch(AppAction::Tick, Clock::at(17_000));
    assert!(e.iter().any(|e| matches!(e, Effect::Save(_))));
    assert!(core.notice().is_none(), "the notice went with the window");
    core.dispatch(AppAction::UndoRemove(id), Clock::at(18_000));
    assert!(core.session(id).is_none());
}

#[test]
fn quiet_codex_pane_reads_idle_until_output_resumes() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let r = record(p.id, codex(), 0);
    let id = r.id;
    w.sessions.push(r);
    let (mut core, _) = loaded(vec![w], vec![]);
    let now = Clock::at(60_000);
    let mut status = running(id);
    status.last_activity = Some(now.wall - Duration::from_secs(5));
    core.dispatch(AppAction::HostListed(vec![status.clone()]), now);
    assert_eq!(core.card_state(id), CardState::Working);
    status.last_activity = Some(now.wall - Duration::from_secs(30));
    core.dispatch(AppAction::HostListed(vec![status.clone()]), now);
    assert_eq!(core.card_state(id), CardState::Idle);
    let mut w2 = Workspace::new(project("q"));
    let r2 = record(w2.project.id, agent(), 0);
    let id2 = r2.id;
    w2.sessions.push(r2);
    let (mut core2, _) = loaded(vec![w2], vec![]);
    let mut s2 = running(id2);
    s2.last_activity = Some(now.wall - Duration::from_secs(300));
    core2.dispatch(AppAction::HostListed(vec![s2]), now);
    // Claude Code has hooks, so silence means nothing for it: still starting.
    assert_eq!(core2.card_state(id2), CardState::Starting);
}

#[test]
fn document_view_and_file_actions() {
    let p = project("p");
    let pid = p.id;
    let (mut core, _) = loaded(vec![Workspace::new(p)], vec![]);
    let doc = PathBuf::from("/work/p/docs/design.md");
    let e = core.dispatch(AppAction::ShowDocument(pid, doc.clone()), Clock::at(1));
    assert_eq!(core.view(), View::Document(pid, doc.clone()));
    assert_eq!(saves(&e), 1, "showing a document marks the project active");
    assert_eq!(
        core.dispatch(AppAction::OpenDocument(doc.clone()), Clock::at(2)),
        vec![Effect::OpenPath(doc.clone())]
    );
    assert_eq!(
        core.dispatch(AppAction::RevealDocument(doc.clone()), Clock::at(3)),
        vec![Effect::Reveal(doc.clone())]
    );
    core.dispatch(AppAction::SetEditor(" zed ".into()), Clock::at(4));
    assert_eq!(
        core.dispatch(AppAction::OpenInEditor(doc.clone()), Clock::at(5)),
        vec![Effect::OpenInEditor {
            editor: "zed".into(),
            path: doc
        }]
    );
    core.dispatch(AppAction::Back, Clock::at(6));
    assert_eq!(core.view(), View::Switchboard);
}

#[test]
fn a_file_an_agent_named_opens_at_its_line_under_the_closest_project() {
    let mut own = project("own");
    own.root = PathBuf::from("/work/own");
    let mut nested = project("nested");
    nested.root = PathBuf::from("/work/own/vendor/nested");
    let (pid, qid) = (own.id, nested.id);
    let mut ws = Workspace::new(own);
    ws.sessions.push(record(pid, agent(), 0));
    let id = ws.sessions[0].id;
    let (mut core, _) = loaded(vec![ws, Workspace::new(nested)], vec![]);
    let show = |path: &str, line| AppAction::ShowFileRef {
        record: id,
        path: PathBuf::from(path),
        line,
    };

    // Under the session's own root: its project, the line, a save.
    let action_rs = PathBuf::from("/work/own/src/core/action.rs");
    let effects = core.dispatch(
        show("/work/own/src/core/action.rs", Some(1629)),
        Clock::at(1),
    );
    assert_eq!(core.view(), View::Document(pid, action_rs.clone()));
    assert_eq!(core.document_line(), Some((action_rs.as_path(), 1629, 1)));
    assert_eq!(saves(&effects), 1);
    // The same link again: the same view, a new request, so it scrolls.
    core.dispatch(
        show("/work/own/src/core/action.rs", Some(1629)),
        Clock::at(2),
    );
    assert_eq!(core.view(), View::Document(pid, action_rs.clone()));
    assert_eq!(core.document_line(), Some((action_rs.as_path(), 1629, 2)));
    // The same file from the file tree comes up at the top.
    core.dispatch(
        AppAction::ShowDocument(pid, action_rs.clone()),
        Clock::at(2),
    );
    assert_eq!(core.view(), View::Document(pid, action_rs.clone()));
    assert_eq!(core.document_line(), None);
    core.dispatch(
        show("/work/own/src/core/action.rs", Some(1629)),
        Clock::at(2),
    );
    // Any other view drops the line.
    core.dispatch(AppAction::ShowBoard(pid), Clock::at(3));
    assert_eq!(core.document_line(), None);

    // Under another project's root, nested in this one: that project.
    let lib_rs = PathBuf::from("/work/own/vendor/nested/lib.rs");
    core.dispatch(
        show("/work/own/vendor/nested/lib.rs", Some(3)),
        Clock::at(4),
    );
    assert_eq!(core.view(), View::Document(qid, lib_rs.clone()));
    assert_eq!(core.document_line(), Some((lib_rs.as_path(), 3, 4)));
    // Back leaves the document and its line.
    core.dispatch(AppAction::Back, Clock::at(5));
    assert_eq!(core.view(), View::Board(pid));
    assert_eq!(core.document_line(), None);

    // Outside every project: the session's own, and no line given.
    let notes = PathBuf::from("/Users/me/notes/plan.md");
    core.dispatch(show("/Users/me/notes/plan.md", None), Clock::at(6));
    assert_eq!(core.view(), View::Document(pid, notes));
    assert_eq!(core.document_line(), None);

    // A record that is gone: nothing.
    let before = core.view();
    let effects = core.dispatch(
        AppAction::ShowFileRef {
            record: RecordId::new(),
            path: action_rs,
            line: Some(1),
        },
        Clock::at(7),
    );
    assert!(effects.is_empty());
    assert_eq!(core.view(), before);
}

#[test]
fn show_file_at_picks_the_deepest_root_else_the_project_by_id() {
    let mut own = project("own");
    own.root = PathBuf::from("/work/own");
    let mut other = project("other");
    other.root = PathBuf::from("/work/other");
    // The active project, when nothing else decides.
    other.last_active = Clock::at(1).wall;
    let (pid, oid) = (own.id, other.id);
    let (mut core, _) = loaded(vec![Workspace::new(own), Workspace::new(other)], vec![]);
    let at = |path: &str, project: Option<ProjectId>| AppAction::ShowFileAt {
        path: PathBuf::from(path),
        line: 12,
        project: project.map(|p| p.0.to_string()),
    };

    // Under a project's root: that project, whatever is named.
    let lib = PathBuf::from("/work/own/src/lib.rs");
    core.dispatch(at("/work/own/src/lib.rs", Some(oid)), Clock::at(2));
    assert_eq!(core.view(), View::Document(pid, lib.clone()));
    assert_eq!(core.document_line(), Some((lib.as_path(), 12, 1)));

    // A ticket's tree outside every root: the project the ticket names
    // by record id.
    let tree = PathBuf::from("/trees/t1/src/lib.rs");
    core.dispatch(at("/trees/t1/src/lib.rs", Some(pid)), Clock::at(3));
    assert_eq!(core.view(), View::Document(pid, tree.clone()));
    assert_eq!(core.document_line(), Some((tree.as_path(), 12, 2)));

    // No project named, or one that is not here: the active one.
    let gone = ProjectId(uuid::Uuid::new_v4());
    core.dispatch(at("/trees/t1/src/lib.rs", Some(gone)), Clock::at(4));
    assert_eq!(core.view(), View::Document(oid, tree.clone()));
    core.dispatch(at("/trees/t1/src/lib.rs", None), Clock::at(5));
    assert_eq!(core.view(), View::Document(oid, tree));

    // With no project at all, nothing.
    let mut empty = AppCore::new();
    assert!(
        empty
            .dispatch(at("/trees/t1/src/lib.rs", None), Clock::at(6))
            .is_empty()
    );
    assert_eq!(empty.view(), View::Switchboard);
}

fn diff_range(head: &str) -> DiffRange {
    DiffRange {
        dir: PathBuf::from("/wt/t1"),
        base: "base0000".into(),
        head: head.into(),
        updated_ms: 7,
    }
}

fn read_diff(path: &str, range: &DiffRange) -> AppAction {
    AppAction::ReadFileDiff {
        ticket: "t1".into(),
        lane: "repo".into(),
        path: path.into(),
        old_path: None,
        range: range.clone(),
    }
}

fn diff_read(path: &str, range: &DiffRange, result: Result<FileDiff, String>) -> AppAction {
    AppAction::FileDiffRead {
        ticket: "t1".into(),
        lane: "repo".into(),
        path: path.into(),
        range: range.clone(),
        result,
    }
}

#[test]
fn a_file_diff_is_stored_per_file_and_per_head() {
    let mut core = AppCore::new();
    let (one, two) = (diff_range("head1111"), diff_range("head2222"));
    assert!(core.file_diff_due("t1", "repo", "a.rs", &one));
    let effects = core.dispatch(read_diff("a.rs", &one), Clock::at(1));
    assert_eq!(
        effects,
        vec![Effect::ReadFileDiff {
            ticket: "t1".into(),
            lane: "repo".into(),
            path: "a.rs".into(),
            old_path: None,
            range: one.clone(),
        }]
    );
    // Asked again while on its way: nothing more.
    assert!(!core.file_diff_due("t1", "repo", "a.rs", &one));
    assert!(
        core.dispatch(read_diff("a.rs", &one), Clock::at(2))
            .is_empty()
    );

    let first = FileDiff {
        status: FileStatus::Added,
        body: DiffBody::Binary,
    };
    let effects = core.dispatch(diff_read("a.rs", &one, Ok(first.clone())), Clock::at(3));
    assert!(effects.is_empty(), "a diff is never saved");
    let held = core.file_diff("t1", "repo", "a.rs").unwrap();
    assert_eq!(held.last, Some((one.clone(), Ok(first.clone()))));
    assert!(!core.file_diff_due("t1", "repo", "a.rs", &one));
    assert!(
        core.dispatch(read_diff("a.rs", &one), Clock::at(4))
            .is_empty()
    );

    // The head moved: due again, and the old diff stays up meanwhile.
    assert!(core.file_diff_due("t1", "repo", "a.rs", &two));
    assert_eq!(
        core.dispatch(read_diff("a.rs", &two), Clock::at(5)).len(),
        1
    );
    let held = core.file_diff("t1", "repo", "a.rs").unwrap();
    assert!(held.in_flight);
    assert_eq!(held.last, Some((one.clone(), Ok(first))));
    core.dispatch(
        diff_read("a.rs", &two, Ok(FileDiff::default())),
        Clock::at(6),
    );
    assert_eq!(
        core.file_diff("t1", "repo", "a.rs").unwrap().last,
        Some((two.clone(), Ok(FileDiff::default())))
    );

    // Another file of the lane is its own.
    assert!(core.file_diff("t1", "repo", "b.rs").is_none());
    assert!(core.file_diff_due("t1", "repo", "b.rs", &two));
    assert_eq!(
        core.dispatch(read_diff("b.rs", &two), Clock::at(7)).len(),
        1
    );
    assert!(!core.file_diff_due("t1", "repo", "a.rs", &two));
}

#[test]
fn a_failed_diff_is_not_due_again_but_a_click_asks() {
    let mut core = AppCore::new();
    let range = diff_range("head1111");
    core.dispatch(read_diff("a.rs", &range), Clock::at(1));
    core.dispatch(
        diff_read("a.rs", &range, Err("bad revision".into())),
        Clock::at(2),
    );
    // The page does not ask every frame...
    assert!(!core.file_diff_due("t1", "repo", "a.rs", &range));
    // ...but Retry dispatches the read, and the core sends it.
    assert_eq!(
        core.dispatch(read_diff("a.rs", &range), Clock::at(3)).len(),
        1
    );
    assert!(core.file_diff("t1", "repo", "a.rs").unwrap().in_flight);
}

fn diff_lines(kinds: &str) -> Vec<DiffLine> {
    kinds
        .chars()
        .map(|c| DiffLine {
            kind: match c {
                '+' => LineKind::Added,
                '-' => LineKind::Removed,
                _ => LineKind::Context,
            },
            ..DiffLine::default()
        })
        .collect()
}

#[test]
fn runs_fold_long_unchanged_stretches() {
    use super::diff::Run::{Folded, Lines};
    // Ten unchanged, a change, twelve unchanged, a change, ten unchanged.
    let lines = diff_lines(&format!(
        "{}+{}-{}",
        " ".repeat(10),
        " ".repeat(12),
        " ".repeat(10)
    ));
    assert_eq!(
        runs(&lines),
        vec![
            Folded(0..7),
            Lines(7..14),
            Folded(14..20),
            Lines(20..27),
            Folded(27..34),
        ]
    );
    // Hiding fewer than four lines is not worth a fold.
    let lines = diff_lines(&format!("{}+{}-", " ".repeat(6), " ".repeat(9)));
    assert_eq!(runs(&lines), vec![Lines(0..17)]);
    // No change at all: every line shows.
    assert_eq!(runs(&diff_lines("     ")), vec![Lines(0..5)]);
}

#[test]
fn a_space_shows_only_its_own_projects_and_sets() {
    let mut core = AppCore::new();
    let (a, b) = (Workspace::new(project("a")), Workspace::new(project("b")));
    let (ida, idb) = (a.project.id, b.project.id);
    core.seed(vec![a, b], Vec::new());
    core.seed_views(Views::default());
    assert_eq!(core.active_space(), SpaceId::DEFAULT);
    assert!(core.project_visible(ida) && core.project_visible(idb));
    // A new space is shown at once and starts empty.
    let effects = core.dispatch(AppAction::NewSpace("Client".into()), Clock::at(5));
    let client = core.spaces()[1].id;
    assert_eq!(core.active_space(), client);
    assert_eq!(core.view(), View::Switchboard);
    assert_eq!(core.visible_workspaces().count(), 0);
    assert!(!core.project_visible(ida));
    assert!(effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    assert!(effects.iter().any(|e| matches!(e, Effect::SaveSettings(_))));
    // Blank names are refused.
    core.dispatch(AppAction::NewSpace("  ".into()), Clock::at(6));
    assert_eq!(core.spaces().len(), 2);
    // What is made while a space is active belongs to it.
    core.dispatch(
        AppAction::AddProject {
            name: "c".into(),
            root: "/tmp/c".into(),
        },
        Clock::at(7),
    );
    let idc = core.visible_workspaces().next().unwrap().project.id;
    assert_eq!(core.project_space(idc), Some(client));
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: None,
            columns: 24,
        },
        Clock::at(8),
    );
    assert_eq!(core.visible_working_sets().count(), 1);
    assert_eq!(core.working_sets()[0].space, client);
    assert_eq!(core.working_sets()[0].name, "Working Set");
    // Back in the default space, the other projects show and the
    // client's set does not.
    core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), Clock::at(9));
    assert_eq!(core.visible_workspaces().count(), 2);
    assert_eq!(core.visible_working_sets().count(), 0);
    assert!(core.project_visible(ida) && !core.project_visible(idc));
}

/// Two spaces, `DEFAULT` and "B", with one project each and one running
/// session waiting on the user in each. Returns the core, the B space,
/// the two projects and their sessions.
fn two_spaces() -> (AppCore, SpaceId, [ProjectId; 2], [RecordId; 2]) {
    let mut core = AppCore::new();
    let b = SpaceId::new();
    let views = Views {
        spaces: vec![
            Space::default_space(),
            Space {
                id: b,
                name: "B".into(),
                op: None,
            },
        ],
        ..Views::default()
    };
    let pa = project("a");
    let mut pb = project("b");
    pb.space = b;
    let mut workspaces = Vec::new();
    let mut ids = Vec::new();
    for p in [pa.clone(), pb.clone()] {
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, SessionKind::Shell, 0);
        r.activity = Activity::WaitingOnYou;
        ids.push(r.id);
        w.sessions.push(r);
        workspaces.push(w);
    }
    let host = ids.iter().map(|id| running(*id)).collect();
    core.seed(workspaces, host);
    core.seed_views(views);
    (core, b, [pa.id, pb.id], [ids[0], ids[1]])
}

fn new_set(core: &mut AppCore, at: u64) -> SetId {
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: None,
            columns: 24,
        },
        Clock::at(at),
    );
    core.working_sets().last().unwrap().id
}

fn pin(core: &mut AppCore, set: SetId, id: RecordId, at: u64) {
    core.dispatch(
        AppAction::AddToWorkingSet {
            set,
            target: PinTarget::Session(id),
            columns: 24,
        },
        Clock::at(at),
    );
}

#[test]
fn a_space_contains_itself_or_everything_from_global() {
    let other = SpaceId::new();
    assert!(SpaceId::DEFAULT.contains(SpaceId::DEFAULT));
    assert!(!SpaceId::DEFAULT.contains(other));
    assert!(SpaceId::GLOBAL.contains(other));
    assert!(SpaceId::GLOBAL.contains(SpaceId::DEFAULT));
    assert!(!other.contains(SpaceId::GLOBAL));
}

#[test]
fn the_global_space_lists_every_space() {
    let (mut core, _, [pa, pb], _) = two_spaces();
    assert_eq!(core.visible_workspaces().count(), 1);
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(1));
    assert_eq!(core.active_space(), SpaceId::GLOBAL);
    assert_eq!(core.visible_workspaces().count(), 2);
    assert!(core.project_visible(pa) && core.project_visible(pb));
    assert_eq!(core.waiting_count_in(SpaceId::GLOBAL), 2);
    // A page of any space shows without leaving global.
    core.dispatch(AppAction::ShowBoard(pb), Clock::at(2));
    assert_eq!(core.view(), View::Board(pb));
    assert_eq!(core.active_space(), SpaceId::GLOBAL);
    // Stepping into a real space from a page of another gives way.
    core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), Clock::at(3));
    assert_eq!(core.view(), View::Switchboard);
    // The global space is no record.
    assert!(core.space(SpaceId::GLOBAL).is_none());
    assert_eq!(core.spaces().len(), 2);
}

#[test]
fn the_rail_order_groups_by_space_in_global_and_is_recency_elsewhere() {
    let b = SpaceId::new();
    let t = Clock::at(0).wall;
    let at = |n: u64| t + Duration::from_secs(n);
    let (mut old, mut newer, mut newest) = (project("old"), project("newer"), project("newest"));
    old.last_active = at(1);
    newer.last_active = at(2);
    newest.last_active = at(3);
    newest.space = b;
    let ids = [old.id, newer.id, newest.id];
    let mut core = AppCore::new();
    core.seed(
        vec![
            Workspace::new(old),
            Workspace::new(newest),
            Workspace::new(newer),
        ],
        Vec::new(),
    );
    core.seed_views(Views {
        spaces: vec![
            Space::default_space(),
            Space {
                id: b,
                name: "B".into(),
                op: None,
            },
        ],
        ..Views::default()
    });
    let order = |core: &AppCore| -> Vec<ProjectId> {
        core.projects_in_rail_order().iter().map(|p| p.id).collect()
    };
    assert_eq!(order(&core), vec![ids[1], ids[0]]);
    // In global the default space's projects come first, as the spaces
    // are listed, though the newest project is in B.
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(1));
    assert_eq!(order(&core), vec![ids[1], ids[0], ids[2]]);
}

#[test]
fn views_from_a_newer_build_move_no_project_and_show_everything() {
    let mut pb = project("b");
    pb.space = SpaceId::new();
    let pid = pb.id;
    let mut core = AppCore::new();
    let effects = core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces: vec![Workspace::new(pb)],
            notices: Vec::new(),
            settings: Settings::default(),
            // What the store reads from a newer build's file: the version
            // and nothing else.
            views: Views {
                schema_version: super::model::VIEWS_SCHEMA_VERSION + 1,
                ..Views::default()
            },
        })),
        Clock::at(1),
    );
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::Save(_))),
        "{effects:?}"
    );
    assert_ne!(core.project_space(pid), Some(SpaceId::DEFAULT));
    assert_eq!(core.active_space(), SpaceId::GLOBAL);
    assert!(core.project_visible(pid));
    // One listed space and no global set, yet Everywhere stays on offer:
    // it is the only way back to `pb` once another space is picked.
    assert!(core.global_space_offered());
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::SaveSettings(_))),
        "{effects:?}"
    );
}

#[test]
fn views_from_a_newer_build_leave_the_saved_space_alone_until_the_user_moves() {
    let mut core = AppCore::new();
    core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces: Vec::new(),
            notices: Vec::new(),
            settings: Settings::default(),
            views: Views {
                schema_version: super::model::VIEWS_SCHEMA_VERSION + 1,
                ..Views::default()
            },
        })),
        Clock::at(1),
    );
    assert_eq!(core.active_space(), SpaceId::GLOBAL);
    let saved = |effects: &[Effect]| {
        effects.iter().find_map(|e| match e {
            Effect::SaveSettings(s) => Some(s.space),
            _ => None,
        })
    };
    // Another setting saved keeps the space the newer build left.
    let effects = core.dispatch(AppAction::SetExclusive(true), Clock::at(2));
    assert_eq!(saved(&effects), Some(SpaceId::DEFAULT));
    assert_eq!(core.active_space(), SpaceId::GLOBAL);
    // A space the user picks is saved as picked, Everywhere included.
    let effects = core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), Clock::at(3));
    assert_eq!(saved(&effects), Some(SpaceId::DEFAULT));
    let effects = core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(4));
    assert_eq!(saved(&effects), Some(SpaceId::GLOBAL));
}

#[test]
fn unlisted_spaces_share_one_group_after_the_listed_ones() {
    let (mut core, _, [pa, pb], _) = two_spaces();
    let mut workspaces = core.workspaces().to_vec();
    let mut projects = Vec::new();
    for (n, space) in [SpaceId::new(), SpaceId::new(), SpaceId::new()]
        .into_iter()
        .enumerate()
    {
        let mut p = project(&format!("x{n}"));
        p.space = space;
        p.last_active = SystemTime::UNIX_EPOCH + Duration::from_secs(10 + n as u64);
        projects.push(p.id);
        workspaces.push(Workspace::new(p));
    }
    core.seed(workspaces, Vec::new());
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(1));
    let order: Vec<ProjectId> = core.projects_in_rail_order().iter().map(|p| p.id).collect();
    assert_eq!(order, vec![pa, pb, projects[2], projects[1], projects[0]]);
    let groups: Vec<(Option<SpaceId>, Vec<ProjectId>)> = core
        .projects_in_rail_groups()
        .into_iter()
        .map(|(space, ps)| (space.map(|s| s.id), ps.iter().map(|p| p.id).collect()))
        .collect();
    let listed = |p| core.project_space(p);
    assert_eq!(
        groups,
        vec![
            (listed(pa), vec![pa]),
            (listed(pb), vec![pb]),
            (None, vec![projects[2], projects[1], projects[0]]),
        ]
    );
    // The groups read the same order the digits count.
    let flat: Vec<ProjectId> = groups.into_iter().flat_map(|(_, ps)| ps).collect();
    assert_eq!(flat, order);
}

#[test]
fn everywhere_is_offered_when_it_is_more_than_the_one_space() {
    let mut core = AppCore::new();
    core.seed_views(Views {
        spaces: vec![Space::default_space()],
        ..Views::default()
    });
    assert!(!core.global_space_offered());
    // Already there (the last global set deleted, or the script line).
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(1));
    assert!(core.global_space_offered());
    core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), Clock::at(2));
    // A project in a space this build does not list.
    let mut p = project("x");
    p.space = SpaceId::new();
    core.seed(vec![Workspace::new(p)], Vec::new());
    assert!(core.global_space_offered());

    let (core, ..) = two_spaces();
    assert!(core.global_space_offered());
}

#[test]
fn the_switcher_covers_every_space_from_everywhere() {
    let (mut core, ..) = two_spaces();
    assert!(core.switcher_offers_all());
    assert!(!core.switcher_covers_all(false));
    assert!(core.switcher_covers_all(true));
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(1));
    assert!(!core.switcher_offers_all());
    assert!(core.switcher_covers_all(false));
}

#[test]
fn a_global_set_holds_cards_from_every_space() {
    let (mut core, b, [pa, _], [sa, sb]) = two_spaces();
    let own = new_set(&mut core, 1);
    pin(&mut core, own, sa, 2);
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(3));
    let global = new_set(&mut core, 4);
    assert_eq!(core.working_set(global).unwrap().space, SpaceId::GLOBAL);
    // Global lists only its own sets.
    assert_eq!(
        core.visible_working_sets()
            .map(|s| s.id)
            .collect::<Vec<_>>(),
        vec![global]
    );
    pin(&mut core, global, sa, 5);
    pin(&mut core, global, sb, 6);
    assert_eq!(core.working_set(global).unwrap().items.len(), 2);
    // A project moving between spaces leaves global sets alone.
    core.dispatch(AppAction::MoveProjectToSpace(pa, b), Clock::at(7));
    assert_eq!(core.working_set(global).unwrap().items.len(), 2);
    assert!(core.working_set(own).unwrap().items.is_empty());
    assert_eq!(core.active_space(), SpaceId::GLOBAL);
}

#[test]
fn the_global_space_cannot_be_renamed_deleted_or_moved_into() {
    let (mut core, b, [pa, _], _) = two_spaces();
    let own = new_set(&mut core, 1);
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(2));
    // Global is active and holds no set, so only the global guard keeps
    // this from moving the user to the first space.
    let settings = core.settings().clone();
    let effects = core.dispatch(AppAction::DeleteSpace(SpaceId::GLOBAL), Clock::at(2));
    assert!(effects.is_empty(), "{effects:?}");
    assert_eq!(core.settings(), &settings);
    let global = new_set(&mut core, 3);
    let sets = core.working_sets().to_vec();
    let spaces = core.spaces().to_vec();
    let settings = core.settings().clone();
    for action in [
        AppAction::RenameSpace(SpaceId::GLOBAL, "Mine".into()),
        AppAction::DeleteSpace(SpaceId::GLOBAL),
        AppAction::MoveProjectToSpace(pa, SpaceId::GLOBAL),
        AppAction::MoveSetToSpace(own, SpaceId::GLOBAL),
        AppAction::MoveSetToSpace(global, b),
    ] {
        let effects = core.dispatch(action.clone(), Clock::at(4));
        assert_eq!(saves(&effects), 0, "{action:?}");
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SaveViews(_) | Effect::SaveSettings(_))),
            "{action:?}"
        );
    }
    // The header asks the same question before offering the move.
    assert!(core.set_movable(own));
    assert!(!core.set_movable(global));
    assert_eq!(core.working_sets(), &sets[..]);
    assert_eq!(core.spaces(), &spaces[..]);
    assert_eq!(core.settings(), &settings);
    assert_eq!(core.project_space(pa), Some(SpaceId::DEFAULT));
}

#[test]
fn adding_a_project_in_global_puts_it_in_a_real_space() {
    let (mut core, b, _, _) = two_spaces();
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(1));
    // What the add dialog preselects is where `AddProject` puts it.
    assert_eq!(core.add_project_space(), core.spaces()[0].id);
    let space_of = |core: &AppCore, name: &str| {
        core.workspaces()
            .iter()
            .find(|w| w.project.name == name)
            .map(|w| w.project.space)
    };
    core.dispatch(
        AppAction::AddProject {
            name: "c".into(),
            root: "/tmp/c".into(),
        },
        Clock::at(2),
    );
    assert_eq!(space_of(&core, "c"), Some(core.spaces()[0].id));
    core.dispatch(
        AppAction::AddProjectTo {
            name: "d".into(),
            root: "/tmp/d".into(),
            space: b,
        },
        Clock::at(3),
    );
    assert_eq!(space_of(&core, "d"), Some(b));
    let effects = core.dispatch(
        AppAction::AddProjectTo {
            name: "e".into(),
            root: "/tmp/e".into(),
            space: SpaceId::GLOBAL,
        },
        Clock::at(4),
    );
    assert_eq!(space_of(&core, "e"), None);
    assert_eq!(saves(&effects), 0);
    assert_eq!(core.active_space(), SpaceId::GLOBAL);
}

#[test]
fn global_survives_a_restart() {
    let b = SpaceId::new();
    let mut views = Views {
        spaces: vec![
            Space::default_space(),
            Space {
                id: b,
                name: "B".into(),
                op: None,
            },
        ],
        ..Views::default()
    };
    let pa = project("a");
    let mut pb = project("b");
    pb.space = b;
    let mut stray = project("stray");
    stray.space = SpaceId::GLOBAL;
    let (sa, sb) = (
        record(pa.id, SessionKind::Shell, 0),
        record(pb.id, SessionKind::Shell, 0),
    );
    let mut set = crate::core::WorkingSet::named("Everything");
    set.space = SpaceId::GLOBAL;
    for (i, id) in [sa.id, sb.id].into_iter().enumerate() {
        set.items.push(crate::core::PinnedItem {
            target: PinTarget::Session(id),
            rect: GridRect {
                x: 0,
                y: u32::try_from(i * 8).unwrap(),
                w: 10,
                h: 8,
            },
        });
    }
    views.sets.push(set.clone());
    let settings = Settings {
        space: SpaceId::GLOBAL,
        last_view: SavedView::Board(pb.id),
        ..Default::default()
    };
    let (mut wa, mut wb) = (Workspace::new(pa), Workspace::new(pb.clone()));
    wa.sessions.push(sa);
    wb.sessions.push(sb);
    let stray_id = stray.id;
    let mut core = AppCore::new();
    core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces: vec![wa, wb, Workspace::new(stray)],
            notices: Vec::new(),
            settings,
            views,
        })),
        Clock::at(1),
    );
    assert_eq!(core.active_space(), SpaceId::GLOBAL);
    assert_eq!(core.working_sets(), &[set][..]);
    assert_eq!(core.project_space(stray_id), Some(SpaceId::DEFAULT));
    assert_eq!(core.view(), View::Board(pb.id));
}

#[test]
fn showing_something_in_another_space_steps_into_it_and_leaving_goes_to_the_switchboard() {
    let mut core = AppCore::new();
    let a = Workspace::new(project("a"));
    let ida = a.project.id;
    core.seed(vec![a], Vec::new());
    core.seed_views(Views::default());
    core.dispatch(AppAction::NewSpace("Client".into()), Clock::at(1));
    let client = core.active_space();
    // The board of a project in the default space: the space follows.
    core.dispatch(AppAction::ShowBoard(ida), Clock::at(2));
    assert_eq!(core.active_space(), SpaceId::DEFAULT);
    assert_eq!(core.view(), View::Board(ida));
    // Switching away from the space of the page showing lands on the
    // switchboard, so nothing of the old space stays on screen.
    core.dispatch(AppAction::ShowSpace(client), Clock::at(3));
    assert_eq!(core.view(), View::Switchboard);
    // The switchboard is in every space: switching keeps it.
    core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), Clock::at(4));
    assert_eq!(core.view(), View::Switchboard);
    // Renames stick; deleting refuses a space with something in it and
    // the last one.
    core.dispatch(
        AppAction::RenameSpace(client, "  Client work ".into()),
        Clock::at(5),
    );
    assert_eq!(core.space(client).unwrap().name, "Client work");
    core.dispatch(AppAction::DeleteSpace(SpaceId::DEFAULT), Clock::at(6));
    assert_eq!(core.spaces().len(), 2, "the default space has a project");
    core.dispatch(AppAction::DeleteSpace(client), Clock::at(7));
    assert_eq!(core.spaces().len(), 1);
    core.dispatch(AppAction::DeleteSpace(SpaceId::DEFAULT), Clock::at(8));
    assert_eq!(core.spaces().len(), 1, "the last space stays");
}

#[test]
fn moving_a_project_between_spaces_takes_it_off_the_old_space_sets() {
    let mut core = AppCore::new();
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let r = record(p.id, SessionKind::Shell, 0);
    let id = r.id;
    w.sessions.push(r);
    core.seed(vec![w], Vec::new());
    core.seed_views(Views::default());
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::Session(id)),
            columns: 24,
        },
        Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    assert_eq!(core.working_sets()[0].items.len(), 1);
    core.dispatch(AppAction::NewSpace("Client".into()), Clock::at(2));
    let client = core.active_space();
    core.dispatch(AppAction::MoveProjectToSpace(p.id, client), Clock::at(3));
    assert_eq!(core.project_space(p.id), Some(client));
    assert!(
        core.working_set(set).unwrap().items.is_empty(),
        "a set holds only its own space's cards"
    );
    // A card from another space is refused.
    core.dispatch(
        AppAction::AddToWorkingSet {
            set,
            target: PinTarget::Session(id),
            columns: 24,
        },
        Clock::at(4),
    );
    assert!(core.working_set(set).unwrap().items.is_empty());
    // The set can follow the project.
    core.dispatch(AppAction::MoveSetToSpace(set, client), Clock::at(5));
    core.dispatch(
        AppAction::AddToWorkingSet {
            set,
            target: PinTarget::Session(id),
            columns: 24,
        },
        Clock::at(6),
    );
    assert_eq!(core.working_set(set).unwrap().items.len(), 1);
    // A space's waiting count is its own.
    core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), Clock::at(7));
    assert_eq!(core.waiting_count_in(client), 0);
    // Notices about the project carry its space.
    core.dispatch(AppAction::UndoDiscard(id), Clock::at(8));
    assert!(
        core.notices().iter().any(|n| n.space == Some(client)),
        "{:?}",
        core.notices()
    );
}

#[test]
fn a_notice_keeps_its_words_only_where_its_space_is_seen() {
    let (mut core, b, _, _) = two_spaces();
    let text = "cannot start server: gone";
    core.seed_status(
        Some(Notice {
            text: text.into(),
            is_error: true,
            expires_at: None,
            space: Some(b),
            undo: None,
        }),
        None,
        false,
    );
    let shown = |core: &AppCore| core.notice_shown().map(|n| n.text);
    core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), Clock::at(1));
    assert_eq!(shown(&core).as_deref(), Some(Notice::ELSEWHERE));
    core.dispatch(AppAction::ShowSpace(b), Clock::at(2));
    assert_eq!(shown(&core).as_deref(), Some(text));
    // Everywhere contains every space, so it shows the notice as written.
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(3));
    assert_eq!(shown(&core).as_deref(), Some(text));
    // A notice about no space reads the same in any space.
    core.seed_status(
        Some(Notice {
            text: "saved".into(),
            is_error: false,
            expires_at: None,
            space: None,
            undo: None,
        }),
        None,
        false,
    );
    core.dispatch(AppAction::ShowSpace(SpaceId::DEFAULT), Clock::at(4));
    assert_eq!(shown(&core).as_deref(), Some("saved"));
}

#[test]
fn a_load_puts_records_of_a_lost_space_in_the_first_and_reopens_the_last_space() {
    let mut core = AppCore::new();
    let mut p = project("p");
    let lost = SpaceId::new();
    p.space = lost;
    let mut views = Views::default();
    views.spaces.clear();
    let mut set = crate::core::WorkingSet::named("s");
    set.space = lost;
    views.sets.push(set);
    let settings = Settings {
        space: lost,
        last_view: SavedView::Board(p.id),
        ..Default::default()
    };
    let pid = p.id;
    core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces: vec![Workspace::new(p)],
            notices: Vec::new(),
            settings,
            views,
        })),
        Clock::at(1),
    );
    assert_eq!(core.spaces().len(), 1, "the default space is put back");
    assert_eq!(core.active_space(), SpaceId::DEFAULT);
    assert_eq!(core.project_space(pid), Some(SpaceId::DEFAULT));
    assert_eq!(core.working_sets()[0].space, SpaceId::DEFAULT);
    assert_eq!(
        core.view(),
        View::Board(pid),
        "the last view is in the active space"
    );
}

#[test]
fn the_file_side_toggle_is_a_saved_setting() {
    let mut core = AppCore::new();
    core.seed(Vec::new(), Vec::new());
    assert!(!core.settings().files_open);
    let effects = core.dispatch(AppAction::SetFilesOpen(true), Clock::at(1));
    assert!(core.settings().files_open);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SaveSettings(s) if s.files_open))
    );
    // Setting it again to the same value writes nothing.
    let effects = core.dispatch(AppAction::SetFilesOpen(true), Clock::at(2));
    assert!(!effects.iter().any(|e| matches!(e, Effect::SaveSettings(_))));
}

#[test]
fn a_popped_out_session_is_shown_in_its_window_and_the_main_window_steps_back() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |r| Some(running(r.id)));
    let id = ids[0];
    core.dispatch(
        AppAction::ShowBoard(core.workspaces()[0].project.id),
        Clock::at(1),
    );
    core.dispatch(AppAction::ShowSession(id), Clock::at(2));
    assert_eq!(core.view(), View::Session(id));
    let effects = core.dispatch(AppAction::PopOut(id), Clock::at(3));
    assert!(core.popped_out(id));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SaveSettings(s) if s.popouts.len() == 1))
    );
    assert!(
        matches!(core.view(), View::Board(_)),
        "the page left the main window"
    );
    // Showing it again raises the window instead of drawing it here.
    let effects = core.dispatch(AppAction::ShowSession(id), Clock::at(4));
    assert!(matches!(core.view(), View::Board(_)));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FocusWindow(w) if *w == id))
    );
    // A second pop out only focuses; a move is remembered.
    let effects = core.dispatch(AppAction::PopOut(id), Clock::at(5));
    assert!(effects.iter().any(|e| matches!(e, Effect::FocusWindow(_))));
    assert!(!effects.iter().any(|e| matches!(e, Effect::SaveSettings(_))));
    let frame = WindowFrame {
        x: 10,
        y: 20,
        w: 800,
        h: 600,
        monitor: "DELL".into(),
    };
    core.dispatch(AppAction::PopoutMoved(id, frame.clone()), Clock::at(6));
    assert_eq!(core.settings().popouts[0].frame, Some(frame));
    // Closing the window gives the page back to the main window.
    core.dispatch(AppAction::ClosePopout(id), Clock::at(7));
    assert!(!core.popped_out(id));
    core.dispatch(AppAction::ShowSession(id), Clock::at(8));
    assert_eq!(core.view(), View::Session(id));
    // A removed session takes its window with it, once it is gone for
    // good.
    core.dispatch(AppAction::PopOut(id), Clock::at(9));
    core.dispatch(AppAction::RemoveSession(id), Clock::at(10));
    core.dispatch(AppAction::Tick, Clock::at(21_000));
    assert!(core.settings().popouts.is_empty());
}

#[test]
fn the_main_window_frame_is_a_saved_setting() {
    let mut core = AppCore::new();
    core.seed(Vec::new(), Vec::new());
    assert!(core.settings().main_window.is_none());
    let main = WindowFrame {
        x: -3440,
        y: -797,
        w: 3440,
        h: 1400,
        monitor: "DELL".into(),
    };
    let effects = core.dispatch(AppAction::MainWindowMoved(main.clone()), Clock::at(1));
    assert_eq!(core.settings().main_window, Some(main));
    assert!(effects.iter().any(|e| matches!(e, Effect::SaveSettings(_))));
}

#[test]
fn zoom_is_a_saved_setting_per_display_and_native_is_the_default() {
    let mut core = AppCore::new();
    core.seed(Vec::new(), Vec::new());
    assert_eq!(core.monitor_zoom("DELL"), 100);
    core.dispatch(AppAction::SetMonitorZoom("DELL".into(), 120), Clock::at(1));
    assert_eq!(core.monitor_zoom("DELL"), 120);
    assert_eq!(core.monitor_zoom("Built-in"), 100, "each display its own");
    core.dispatch(AppAction::SetMonitorZoom("DELL".into(), 130), Clock::at(2));
    assert_eq!(core.settings().monitor_zoom.len(), 1, "replaced, not added");
    assert_eq!(core.notices().len(), 1, "one zoom notice, the latest");
    assert_eq!(core.notice().unwrap().text, "Zoom 130% on DELL");
    // Native is the default, so it is not kept as an entry.
    core.dispatch(AppAction::SetMonitorZoom("DELL".into(), 100), Clock::at(3));
    assert!(core.settings().monitor_zoom.is_empty());
}

#[test]
fn the_side_position_is_a_saved_setting() {
    let mut core = AppCore::new();
    core.seed(Vec::new(), Vec::new());
    assert!(!core.settings().side_left);
    let effects = core.dispatch(AppAction::SetSideLeft(true), Clock::at(1));
    assert!(core.settings().side_left);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SaveSettings(s) if s.side_left))
    );
}

#[test]
fn store_loaded_installs_workspaces_and_notices() {
    let mut core = AppCore::new();
    let w = Workspace::new(project("a"));
    let effects = core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces: vec![w.clone()],
            notices: vec![StoreError::Corrupt {
                path: "/x.json".into(),
                recovered: true,
                detail: "eof".into(),
            }],
            ..Loaded::default()
        })),
        Clock::at(0),
    );
    // Loading launches nothing; it only asks for each definition file,
    // and for the paired hosts.
    assert_eq!(
        effects,
        vec![
            Effect::ReadProjectConfig {
                project: w.project.id,
                root: w.project.root.clone(),
            },
            Effect::LoadPairedHosts,
        ],
        "{effects:?}"
    );
    assert_eq!(core.workspaces(), &[w]);
    let n = core.notice().unwrap();
    assert!(n.is_error && n.expires_at.is_none());
    assert!(n.text.contains("recovered from backup"));
    assert!(!core.read_only());
}

#[test]
fn locked_store_means_read_only_and_no_saves() {
    let mut core = AppCore::new();
    core.dispatch(
        AppAction::StoreLoaded(Err(StoreError::Locked)),
        Clock::at(0),
    );
    assert!(core.read_only());
    assert!(core.notice().unwrap().is_error);
    let effects = core.dispatch(
        AppAction::AddProject {
            name: "p".into(),
            root: "/p".into(),
        },
        Clock::at(1),
    );
    assert_eq!(saves(&effects), 0);
    assert_eq!(core.workspaces().len(), 1, "state still updates in memory");
}

#[test]
fn other_load_error_is_a_notice() {
    let mut core = AppCore::new();
    core.dispatch(
        AppAction::StoreLoaded(Err(StoreError::Io("disk".into()))),
        Clock::at(0),
    );
    assert!(!core.read_only());
    assert!(core.notice().unwrap().text.contains("disk"));
}

#[test]
fn reconcile_marks_warm_exited_and_cold() {
    let (core, _, ids) = with_records(&[agent(), SessionKind::Shell, agent()], |s| {
        match s.layout.order {
            0 => Some(running(s.id)),
            1 => Some(exited(s.id, Some(3))),
            _ => None,
        }
    });
    assert_eq!(core.card_state(ids[0]), CardState::Starting);
    assert_eq!(core.card_state(ids[1]), CardState::Exited(Some(3)));
    assert_eq!(core.card_state(ids[2]), CardState::NotRunning);
}

#[test]
fn reconcile_never_spawns_agents_or_non_autostart() {
    let p = project("p");
    let pid = p.id;
    let mut w = Workspace::new(p);
    let mut a = record(pid, agent(), 0);
    a.resume = Some(claude_handle());
    a.autostart = true; // hostile/odd data: still never launched
    w.sessions.push(a);
    w.sessions.push(record(pid, SessionKind::Service, 1)); // autostart false
    let mut cmd = record(pid, SessionKind::Command, 2);
    cmd.autostart = true;
    w.sessions.push(cmd);
    let (_, effects) = loaded(vec![w], vec![]);
    assert!(spawns(&effects).is_empty(), "{effects:?}");
}

#[test]
fn reconcile_spawns_cold_autostart_services_only() {
    let p = project("p");
    let pid = p.id;
    let mut w = Workspace::new(p);
    let mut cold = record(pid, SessionKind::Service, 0);
    cold.autostart = true;
    let mut warm = record(pid, SessionKind::Service, 1);
    warm.autostart = true;
    let (cold_id, warm_id) = (cold.id, warm.id);
    w.sessions.push(cold);
    w.sessions.push(warm);
    let (core, effects) = loaded(vec![w], vec![running(warm_id)]);
    let s = spawns(&effects);
    assert_eq!(s.len(), 1);
    let Effect::Spawn { id, spec } = s[0] else {
        unreachable!()
    };
    assert_eq!(*id, cold_id);
    assert_eq!(spec.id, HostId(cold_id.host_name()));
    assert_eq!(spec.cwd, PathBuf::from("/tmp/proj"));
    assert_eq!(
        spec.command.as_deref(),
        Some(&["/bin/zsh".to_string(), "-lc".into(), "npm run dev".into()][..])
    );
    assert!(
        spec.env
            .contains(&(RECORD_ID_ENV.into(), cold_id.0.to_string()))
    );
    assert!(spec.scrollback.is_none());
    assert!(core.is_in_flight(cold_id));
}

#[test]
fn only_the_first_host_poll_reconciles() {
    let p = project("p");
    let pid = p.id;
    let mut w = Workspace::new(p);
    let mut svc = record(pid, SessionKind::Service, 0);
    svc.autostart = true;
    let id = svc.id;
    w.sessions.push(svc);
    let (mut core, first) = loaded(vec![w], vec![]);
    assert_eq!(spawns(&first).len(), 1);
    core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(2));
    let again = core.dispatch(AppAction::HostListed(vec![]), Clock::at(3));
    assert!(spawns(&again).is_empty());
}

/// Sessions an older build spawned are cleaned once, at the first host
/// list: the listed ones, dead panes too, ahead of any autostart spawn.
#[test]
fn the_first_host_poll_hides_the_env_of_listed_sessions() {
    let p = project("p");
    let pid = p.id;
    let mut w = Workspace::new(p);
    let live = record(pid, SessionKind::Shell, 0);
    let dead = record(pid, SessionKind::Shell, 1);
    let unlisted = record(pid, SessionKind::Shell, 2);
    let mut svc = record(pid, SessionKind::Service, 3);
    svc.autostart = true;
    let (live_id, dead_id, unlisted_id) = (live.id, dead.id, unlisted.id);
    w.sessions.extend([live, dead, unlisted, svc]);
    let (mut core, first) = loaded(vec![w], vec![running(live_id), exited(dead_id, Some(0))]);
    let hides: Vec<(usize, &Vec<RecordId>)> = first
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match e {
            Effect::HideHostEnv { ids } => Some((i, ids)),
            _ => None,
        })
        .collect();
    assert_eq!(hides.len(), 1, "{first:?}");
    let (at, ids) = hides[0];
    assert_eq!(ids, &vec![live_id, dead_id]);
    assert!(!ids.contains(&unlisted_id));
    let spawn_at = first
        .iter()
        .position(|e| matches!(e, Effect::Spawn { .. }))
        .expect("the autostart spawn");
    assert!(at < spawn_at, "{first:?}");

    let again = core.dispatch(AppAction::HostListed(vec![running(live_id)]), Clock::at(3));
    assert!(
        !again
            .iter()
            .any(|e| matches!(e, Effect::HideHostEnv { .. })),
        "{again:?}"
    );
}

#[test]
fn nothing_listed_means_nothing_to_hide() {
    let p = project("p");
    let pid = p.id;
    let mut w = Workspace::new(p);
    w.sessions.push(record(pid, SessionKind::Shell, 0));
    let (_, effects) = loaded(vec![w], vec![]);
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::HideHostEnv { .. })),
        "{effects:?}"
    );
}

#[test]
fn host_poll_records_exit_code_once() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |s| Some(running(s.id)));
    let e1 = core.dispatch(
        AppAction::HostListed(vec![exited(ids[0], Some(1))]),
        Clock::at(5),
    );
    assert_eq!(saves(&e1), 1);
    assert_eq!(core.session(ids[0]).unwrap().last_exit, Some(1));
    let e2 = core.dispatch(
        AppAction::HostListed(vec![exited(ids[0], Some(1))]),
        Clock::at(6),
    );
    assert_eq!(saves(&e2), 0, "unchanged status does not save");
}

#[test]
fn host_unavailable_blocks_launches_with_a_notice() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell], |_| None);
    core.dispatch(
        AppAction::HostUnavailable(Some("tmux not found".into())),
        Clock::at(1),
    );
    assert_eq!(core.host_error(), Some("tmux not found"));
    let e1 = core.dispatch(AppAction::ReturnToSession(ids[0]), Clock::at(2));
    assert!(e1.is_empty());
    let e2 = core.dispatch(
        AppAction::NewSession {
            project: pid,
            name: "n".into(),
            kind: SessionKind::Shell,
            cwd: "/tmp".into(),
            launch: Launch::Shell,
            outputs: Vec::new(),
        },
        Clock::at(3),
    );
    assert!(e2.is_empty());
    assert_eq!(core.notices().len(), 2);
    assert!(core.notices().iter().all(|n| n.is_error));
    core.dispatch(AppAction::HostUnavailable(None), Clock::at(4));
    assert!(core.host_error().is_none());
}

// --- 2. card state

fn wakeup_at(ms: u64) -> Wakeup {
    Wakeup {
        fire_at: Some(Clock::at(ms).wall),
        recurring: false,
    }
}

#[test]
fn held_until_takes_the_later_of_a_wakeup_and_the_background_cap() {
    let stop = Clock::at(10_000).wall;
    let wakeup = StopPending {
        tasks: vec![],
        wakeups: vec![wakeup_at(100_000)],
    };
    assert_eq!(
        wakeup.held_until(stop),
        Some(Clock::at(100_000).wall + crate::core::workflow::STOP_GRACE)
    );
    let tasks = StopPending {
        tasks: vec!["shell".into()],
        wakeups: vec![],
    };
    assert_eq!(tasks.held_until(stop), Some(stop + BACKGROUND_HOLD));
    let both = StopPending {
        tasks: vec!["shell".into()],
        wakeups: vec![wakeup_at(100_000)],
    };
    assert_eq!(both.held_until(stop), Some(stop + BACKGROUND_HOLD));
    let late = StopPending {
        tasks: vec!["shell".into()],
        wakeups: vec![wakeup_at(3_600_000)],
    };
    assert_eq!(
        late.held_until(stop),
        Some(Clock::at(3_600_000).wall + crate::core::workflow::STOP_GRACE),
        "a wakeup after the cap wins"
    );
    let recurring = StopPending {
        tasks: vec![],
        wakeups: vec![Wakeup {
            fire_at: None,
            recurring: true,
        }],
    };
    assert_eq!(recurring.held_until(stop), Some(stop + BACKGROUND_HOLD));
    assert_eq!(StopPending::default().held_until(stop), None);
}

#[test]
fn a_wakeup_read_as_tomorrow_holds_no_longer_than_the_wakeup_cap() {
    // A Stop at 22:26:10 listing `24 22 * * *` reads it as tomorrow's
    // 22:24: the agent kept working past the minute it scheduled.
    let stop = Clock::at(10_000).wall;
    let late = StopPending {
        tasks: vec![],
        wakeups: vec![wakeup_at(10_000 + 23 * 3_600_000 + 58 * 60_000)],
    };
    assert_eq!(late.held_until(stop), Some(stop + WAKEUP_HOLD));
    let with_tasks = StopPending {
        tasks: vec!["shell".into()],
        ..late
    };
    assert_eq!(with_tasks.held_until(stop), Some(stop + WAKEUP_HOLD));
}

#[test]
fn a_stop_keeps_what_it_listed_until_the_session_starts_or_ends() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let id = ids[0];
    let listed = StopPending {
        tasks: vec!["subagent general-purpose".into()],
        wakeups: vec![wakeup_at(90_000)],
    };
    let send = |core: &mut AppCore, kind: EventKind, at: u64| {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(kind, at)
            }]),
            Clock::at(at),
        );
    };
    let stopped = |pending: Option<StopPending>| EventKind::Stopped {
        last_message: None,
        pending,
    };
    send(&mut core, stopped(Some(listed.clone())), 2_000);
    assert_eq!(
        core.session(id).unwrap().pending_at_stop,
        Some(listed.clone())
    );
    // A turn started by the work it listed leaves it until its own Stop.
    send(&mut core, EventKind::PromptInjected, 3_000);
    assert_eq!(
        core.session(id).unwrap().pending_at_stop,
        Some(listed.clone())
    );
    send(&mut core, stopped(Some(StopPending::default())), 4_000);
    assert_eq!(
        core.session(id).unwrap().pending_at_stop,
        Some(StopPending::default())
    );
    send(&mut core, stopped(Some(listed.clone())), 5_000);
    send(&mut core, EventKind::SessionEnded { reason: None }, 6_000);
    assert_eq!(core.session(id).unwrap().pending_at_stop, None);
    send(&mut core, stopped(Some(listed.clone())), 7_000);
    send(&mut core, EventKind::SessionStart, 8_000);
    assert_eq!(core.session(id).unwrap().pending_at_stop, None);
    send(&mut core, stopped(Some(listed)), 9_000);
    send(&mut core, EventKind::StopFailed { reason: None }, 10_000);
    assert_eq!(core.session(id).unwrap().pending_at_stop, None);
}

/// A reader that counts what a session spent finds its transcript on
/// the view; a record with no resume handle names none.
#[test]
fn the_session_view_names_the_transcript_of_its_resume_handle() {
    let (core, id) = resumable_agent();
    let view = core.session_view(id, Clock::at(1_000).wall).unwrap();
    assert_eq!(
        view.transcript,
        Some(PathBuf::from("/tmp/transcript.jsonl"))
    );
    let (core, _, ids) = with_records(&[agent()], |_| None);
    let view = core.session_view(ids[0], Clock::at(1_000).wall).unwrap();
    assert_eq!(view.resume_id, None);
    assert_eq!(view.transcript, None);
}

/// An ended session still has an age: the view carries when the record
/// was last seen, running or not.
#[test]
fn the_session_view_carries_last_seen_whether_running_or_not() {
    let ms =
        |t: SystemTime| u64::try_from(t.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap();
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut live = record(p.id, agent(), 0);
    live.last_seen = Clock::at(5_000).wall;
    let mut ended = record(p.id, SessionKind::Shell, 1);
    ended.last_seen = Clock::at(7_000).wall;
    let (live_id, ended_id) = (live.id, ended.id);
    w.sessions.extend([live, ended]);
    let (core, _) = loaded(vec![w], vec![running(live_id)]);
    let now = Clock::at(9_000).wall;
    let view = core.session_view(live_id, now).unwrap();
    assert_eq!(view.liveness, switchboard_control::Liveness::Running);
    assert_eq!(
        view.last_seen_ms,
        Some(ms(core.session(live_id).unwrap().last_seen))
    );
    let view = core.session_view(ended_id, now).unwrap();
    assert_ne!(view.liveness, switchboard_control::Liveness::Running);
    assert_eq!(view.last_seen_ms, Some(ms(Clock::at(7_000).wall)));
}

/// The pane's pid leads its process group, which Dispatch checks is
/// empty before it calls a service stopped; only a running pane has one.
#[test]
fn the_session_view_carries_the_pid_of_a_running_pane_only() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let live = record(p.id, SessionKind::Service, 0);
    let ended = record(p.id, SessionKind::Service, 1);
    let (live_id, ended_id) = (live.id, ended.id);
    w.sessions.extend([live, ended]);
    let (core, _) = loaded(vec![w], vec![running(live_id)]);
    let now = Clock::at(9_000).wall;
    assert_eq!(core.session_view(live_id, now).unwrap().pid, Some(42));
    assert_eq!(core.session_view(ended_id, now).unwrap().pid, None);
}

#[test]
fn the_session_view_says_what_the_stop_listed_and_until_when_it_holds() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let id = ids[0];
    let view = core.session_view(id, Clock::at(1_000).wall).unwrap();
    assert!(view.pending.is_empty());
    assert_eq!((view.wakeup_at_ms, view.held_until_ms), (None, None));
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(id),
            ..event(
                EventKind::Stopped {
                    last_message: None,
                    pending: Some(StopPending {
                        tasks: vec!["shell".into()],
                        wakeups: vec![
                            wakeup_at(90_000),
                            Wakeup {
                                fire_at: None,
                                recurring: true,
                            },
                        ],
                    }),
                },
                2_000,
            )
        }]),
        Clock::at(2_000),
    );
    let view = core.session_view(id, Clock::at(3_000).wall).unwrap();
    assert_eq!(view.pending, ["shell", "wakeup", "recurring wakeup"]);
    let ms =
        |t: SystemTime| u64::try_from(t.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap();
    assert_eq!(view.wakeup_at_ms, Some(ms(Clock::at(90_000).wall)));
    assert_eq!(
        view.held_until_ms,
        Some(ms(Clock::at(2_000).wall + BACKGROUND_HOLD))
    );
    assert_eq!(core.state_text(id), "idle: 3 pending");
    assert_eq!(view.card, CardState::Idle.label());
}

#[test]
fn a_stop_is_remembered_on_its_own_and_an_outside_wait_reads_as_waiting() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let id = ids[0];
    assert_eq!(core.session(id).unwrap().last_stop_at, None);
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(id),
            ..event(EventKind::PromptSubmitted, 100)
        }]),
        Clock::at(1),
    );
    // Any event moves `last_event_at`; only a stop moves `last_stop_at`.
    assert_eq!(core.session(id).unwrap().last_stop_at, None);
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(id),
            // A second later: the wall clock is whole seconds.
            ..event(
                EventKind::Stopped {
                    last_message: None,
                    pending: None,
                },
                2_100,
            )
        }]),
        Clock::at(1),
    );
    assert_eq!(
        core.session(id).unwrap().last_stop_at,
        Some(Clock::at(2_100).wall)
    );
    assert_eq!(core.card_state(id), CardState::Idle);
    // Someone outside (Dispatch) says a decision waits on this session:
    // the card reads as waiting while the pane runs, whatever the hooks
    // last said.
    core.seed_waiting_on(id, Some("finalize the review?".into()));
    assert_eq!(core.card_state(id), CardState::WaitingOnYou);
    assert_eq!(core.waiting_count(), 1);
    core.seed_waiting_on(id, None);
    assert_eq!(core.card_state(id), CardState::Idle);
}

#[test]
fn unknown_activity_is_starting_for_claude_working_for_codex_idle_for_others() {
    let (mut core, _, ids) = with_records(
        &[
            agent(),
            codex(),
            SessionKind::Shell,
            SessionKind::Service,
            SessionKind::Command,
        ],
        |s| Some(running(s.id)),
    );
    assert_eq!(core.card_state(ids[0]), CardState::Starting);
    assert_eq!(core.state_text(ids[0]), "starting");
    assert_eq!(core.card_state(ids[1]), CardState::Working);
    for id in &ids[2..] {
        assert_eq!(core.card_state(*id), CardState::Idle);
    }
    // The first hook ends the starting state.
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(ids[0]),
            ..event(EventKind::SessionStart, 100)
        }]),
        Clock::at(1),
    );
    assert_eq!(core.card_state(ids[0]), CardState::Working);
}

#[test]
fn waiting_reason_follows_the_event() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let cases: [(EventKind, &str); 5] = [
        (
            EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            "waiting on you: permission for Bash",
        ),
        (
            EventKind::PermissionRequested {
                tool: Some("AskUserQuestion".into()),
            },
            "waiting on you: question",
        ),
        (
            EventKind::StopFailed {
                reason: Some("rate_limit".into()),
            },
            "waiting on you: rate limit",
        ),
        (
            EventKind::StopFailed { reason: None },
            "waiting on you: failed",
        ),
        (EventKind::PromptSubmitted, "working"),
    ];
    for (i, (kind, expected)) in cases.into_iter().enumerate() {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(ids[0]),
                ..event(kind.clone(), 1_000 * (u64::try_from(i).unwrap() + 1))
            }]),
            Clock::at(1),
        );
        assert_eq!(core.state_text(ids[0]), expected, "{kind:?}");
    }
    // A working session carries no stale reason.
    assert_eq!(core.session(ids[0]).unwrap().activity_reason, None);
}

#[test]
fn host_liveness_overrides_activity() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(ids[0]),
            ..event(EventKind::PermissionRequested { tool: None }, 100)
        }]),
        Clock::at(1),
    );
    assert_eq!(core.card_state(ids[0]), CardState::WaitingOnYou);
    core.dispatch(
        AppAction::HostListed(vec![exited(ids[0], None)]),
        Clock::at(2),
    );
    assert_eq!(core.card_state(ids[0]), CardState::Exited(None));
    core.dispatch(AppAction::HostListed(vec![]), Clock::at(3));
    assert_eq!(core.card_state(ids[0]), CardState::NotRunning);
}

#[test]
fn missing_host_with_not_resumable_flag() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut r = record(p.id, agent(), 0);
    r.not_resumable = true;
    let id = r.id;
    w.sessions.push(r);
    let (core, _) = loaded(vec![w], vec![]);
    assert_eq!(core.card_state(id), CardState::NotResumable);
    assert_eq!(core.card_state(RecordId::new()), CardState::NotRunning);
}

// --- 3. projects

#[test]
fn add_project_creates_workspace_shows_board_and_saves() {
    let mut core = AppCore::new();
    let now = Clock::at(500);
    let effects = core.dispatch(
        AppAction::AddProject {
            name: "New".into(),
            root: "/r".into(),
        },
        now,
    );
    let w = &core.workspaces()[0];
    assert_eq!(w.project.name, "New");
    assert_eq!(w.project.created, now.wall);
    assert_eq!(w.project.last_active, now.wall);
    assert_eq!(core.view(), View::Board(w.project.id));
    assert_eq!(
        effects,
        vec![
            Effect::Save(w.clone()),
            Effect::ReadProjectConfig {
                project: w.project.id,
                root: "/r".into(),
            },
            Effect::SaveSettings(Settings {
                last_view: SavedView::Board(w.project.id),
                ..Settings::default()
            }),
        ]
    );
}

#[test]
fn a_session_moves_between_boards_with_both_workspaces_saved() {
    let mut core = AppCore::new();
    core.dispatch(
        AppAction::AddProject {
            name: "a".into(),
            root: "/a".into(),
        },
        Clock::at(0),
    );
    let id = core.workspaces()[0].project.id;
    // The record is otherwise as it was; a missing target is a notice.
    let (rid, _) = new_session(&mut core, id, agent(), Launch::Shell);
    core.dispatch(
        AppAction::AddProject {
            name: "c".into(),
            root: "/c".into(),
        },
        Clock::at(4),
    );
    let other = core.workspaces()[1].project.id;
    let e = core.dispatch(AppAction::MoveSession(rid, other), Clock::at(5));
    assert_eq!(saves(&e), 2, "{e:?}");
    assert_eq!(core.session(rid).unwrap().project, other);
    assert!(core.workspace(id).unwrap().sessions.is_empty());
    assert_eq!(core.workspace(other).unwrap().sessions.len(), 1);
    let e = core.dispatch(
        AppAction::MoveSession(rid, ProjectId(uuid::Uuid::new_v4())),
        Clock::at(6),
    );
    assert_eq!(saves(&e), 0);
    assert!(core.notice().unwrap().text.contains("no such project"));
}

#[test]
fn remove_rename_pin_unpin_project() {
    let mut core = AppCore::new();
    core.dispatch(
        AppAction::AddProject {
            name: "a".into(),
            root: "/a".into(),
        },
        Clock::at(0),
    );
    let id = core.workspaces()[0].project.id;
    let e = core.dispatch(AppAction::RenameProject(id, "b".into()), Clock::at(1));
    assert_eq!(saves(&e), 1);
    assert_eq!(core.workspace(id).unwrap().project.name, "b");

    let e = core.dispatch(AppAction::PinDocument(id, "docs/x.md".into()), Clock::at(2));
    assert_eq!(saves(&e), 1);
    core.dispatch(AppAction::PinDocument(id, "docs/x.md".into()), Clock::at(3));
    assert_eq!(
        core.workspace(id).unwrap().project.pinned.len(),
        1,
        "no duplicate pins"
    );
    let e = core.dispatch(
        AppAction::UnpinDocument(id, "docs/x.md".into()),
        Clock::at(4),
    );
    assert_eq!(saves(&e), 1);
    assert!(core.workspace(id).unwrap().project.pinned.is_empty());

    let e = core.dispatch(AppAction::RemoveProject(id), Clock::at(5));
    // Exact: a Save of the removed workspace after its Delete would
    // rewrite the record and bring the project back at the next start.
    assert_eq!(
        e,
        vec![
            Effect::Delete(id),
            Effect::SaveSettings(Settings::default())
        ]
    );
    assert!(core.workspaces().is_empty());
    assert_eq!(
        core.view(),
        View::Switchboard,
        "board of a removed project is gone"
    );
}

#[test]
fn showing_a_board_bumps_last_active_and_saves() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let now = Clock::at(9_000);
    let e = core.dispatch(AppAction::ShowBoard(pid), now);
    assert_eq!(saves(&e), 1);
    assert_eq!(core.workspace(pid).unwrap().project.last_active, now.wall);
}

// --- 4. sessions

fn new_session(
    core: &mut AppCore,
    pid: ProjectId,
    kind: SessionKind,
    launch: Launch,
) -> (RecordId, Vec<Effect>) {
    let effects = core.dispatch(
        AppAction::NewSession {
            project: pid,
            name: "n".into(),
            kind,
            cwd: "/tmp/proj".into(),
            launch,
            outputs: Vec::new(),
        },
        Clock::at(7_000),
    );
    let id = core.workspace(pid).unwrap().sessions.last().unwrap().id;
    (id, effects)
}

#[test]
fn new_agent_session_saves_then_prepares_launch() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell], |_| None);
    let (id, effects) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
    assert_ne!(id, ids[0]);
    let r = core.session(id).unwrap();
    assert_eq!(r.created, Clock::at(7_000).wall);
    assert_eq!(r.layout.order, 1, "next order in the project");
    assert!(matches!(effects[0], Effect::Save(_)));
    assert_eq!(
        effects[1],
        Effect::PrepareLaunch {
            id,
            kind: AgentKind::ClaudeCode,
            name: "n".into(),
            cwd: "/tmp/proj".into()
        }
    );
    assert!(core.is_in_flight(id));
}

#[test]
fn new_shell_command_service_spawn_directly() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, e) = new_session(&mut core, pid, SessionKind::Shell, Launch::Shell);
    let Some(Effect::Spawn { spec, .. }) = spawns(&e).first().copied() else {
        panic!("{e:?}")
    };
    assert_eq!(spec.command, None);
    assert!(
        spec.env
            .iter()
            .any(|(k, v)| k == RECORD_ID_ENV && *v == id.0.to_string())
    );

    let (_, e) = new_session(
        &mut core,
        pid,
        SessionKind::Command,
        Launch::Argv(vec!["ls".into(), "-l".into()]),
    );
    let Some(Effect::Spawn { spec, .. }) = spawns(&e).first().copied() else {
        panic!("{e:?}")
    };
    assert_eq!(spec.command, Some(vec!["ls".into(), "-l".into()]));

    let (_, e) = new_session(
        &mut core,
        pid,
        SessionKind::Service,
        Launch::Command {
            command: "make serve".into(),
            shell: "/bin/bash".into(),
        },
    );
    let Some(Effect::Spawn { spec, .. }) = spawns(&e).first().copied() else {
        panic!("{e:?}")
    };
    assert_eq!(
        spec.command,
        Some(vec!["/bin/bash".into(), "-lc".into(), "make serve".into()])
    );
    assert_eq!(core.workspace(pid).unwrap().sessions.len(), 3);
}

/// A pane's dialog mark belongs to its process: a new spawn drops it.
#[test]
fn a_new_spawn_drops_the_dialog_mark() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
    core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(4));
    core.dispatch(AppAction::PaneDialogSeen { id, seen: true }, Clock::at(5));
    assert!(core.at_auto_mode_dialog(id));
    launch_agent(&mut core, id, None);
    assert!(!core.at_auto_mode_dialog(id));
}

#[test]
fn launch_prepared_stores_resume_and_spawns_with_record_id() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
    let handle = claude_handle();
    let effects = core.dispatch(
        AppAction::LaunchPrepared {
            id,
            result: Ok(AgentLaunch {
                item_allow: None,
                argv: vec!["claude".into(), "--session-id".into(), "x".into()],
                env: vec![("A".into(), "1".into())],
                resume: Some(handle.clone()),
            }),
        },
        Clock::at(10),
    );
    assert_eq!(core.session(id).unwrap().resume, Some(handle));
    assert_eq!(saves(&effects), 1);
    let Some(Effect::Spawn { spec, .. }) = spawns(&effects).first().copied() else {
        panic!("{effects:?}")
    };
    assert_eq!(spec.command.as_ref().unwrap()[0], "claude");
    assert!(spec.env.contains(&("A".into(), "1".into())));
    assert!(spec.env.contains(&(RECORD_ID_ENV.into(), id.0.to_string())));
    assert!(core.is_in_flight(id), "still in flight until spawned");
}

#[test]
fn an_agent_records_own_flags_come_after_the_composed_command_and_before_the_prompt() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(
        &mut core,
        pid,
        agent(),
        Launch::Argv(vec!["--model".into(), "haiku".into()]),
    );
    core.first_prompts.push((id, "pong".into()));
    let effects = core.dispatch(
        AppAction::LaunchPrepared {
            id,
            result: Ok(AgentLaunch {
                item_allow: None,
                argv: vec!["claude".into(), "--session-id".into(), "x".into()],
                env: vec![],
                resume: None,
            }),
        },
        Clock::at(10),
    );
    let spec = effects
        .iter()
        .find_map(|e| match e {
            Effect::Spawn { spec, .. } => Some(spec),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{effects:?}"));
    assert_eq!(
        spec.command.as_ref().unwrap(),
        &[
            "claude",
            "--session-id",
            "x",
            "--model",
            "haiku",
            "--",
            "pong"
        ]
    );
}

#[test]
fn launch_prepared_error_clears_flight_with_notice() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
    let e = core.dispatch(
        AppAction::LaunchPrepared {
            id,
            result: Err("no claude".into()),
        },
        Clock::at(10),
    );
    assert!(e.is_empty());
    assert!(!core.is_in_flight(id));
    assert!(core.notice().unwrap().text.contains("no claude"));
}

#[test]
fn spawned_agent_stays_in_its_pane_and_updates_last_seen() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
    let effects = launch_agent(&mut core, id, Some(claude_handle()));
    assert_eq!(saves(&effects), 1);
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::Attach { .. })),
        "the window is opened from Open, not by the launch: {effects:?}"
    );
    assert!(!effects.iter().any(|e| matches!(e, Effect::Discover { .. })));
    assert_eq!(core.session(id).unwrap().last_seen, Clock::at(20).wall);
    assert!(!core.is_in_flight(id));
    // Open on the running session still brings the window up.
    let e = core.dispatch(AppAction::ReturnToSession(id), Clock::at(21));
    assert!(matches!(&e[0], Effect::Attach { id: i, .. } if *i == id));
}

#[test]
fn spawned_agent_attaches_when_the_setting_asks_for_it() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let e = core.dispatch(AppAction::SetOpenTerminalOnLaunch(true), Clock::at(0));
    assert!(matches!(&e[0], Effect::SaveSettings(s) if s.open_terminal_on_launch));
    let (id, _) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
    let effects = launch_agent(&mut core, id, Some(claude_handle()));
    assert!(effects.contains(&Effect::Attach {
        id,
        host: HostId(id.host_name()),
        title: id.host_name(),
        cwd: "/tmp/proj".into(),
    }));
}

#[test]
fn spawned_shell_just_clears_flight() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(&mut core, pid, SessionKind::Shell, Launch::Shell);
    let e = core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(1));
    assert!(!e.iter().any(|e| matches!(e, Effect::Attach { .. })));
    assert!(!core.is_in_flight(id));
}

#[test]
fn spawned_error_is_a_notice() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(&mut core, pid, SessionKind::Shell, Launch::Shell);
    core.dispatch(
        AppAction::Spawned {
            id,
            result: Err("boom".into()),
        },
        Clock::at(1),
    );
    assert!(!core.is_in_flight(id));
    assert!(core.notice().unwrap().is_error);
    assert!(
        !core.session(id).unwrap().not_resumable,
        "a fresh launch failing is not a resume failure"
    );
}

#[test]
fn codex_spawn_discovers_id_then_binds_it() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    let effects = launch_agent(&mut core, id, None);
    assert!(!effects.iter().any(|e| matches!(e, Effect::Attach { .. })));
    assert!(effects.contains(&Effect::Discover {
        id,
        kind: AgentKind::Codex,
        cwd: "/tmp/proj".into(),
        since: Clock::at(7_000).wall,
    }));
    assert!(core.is_in_flight(id), "in flight until discovered");
    let handle = ResumeHandle::Codex {
        rollout_id: "r1".into(),
        transcript: None,
    };
    let e = core.dispatch(
        AppAction::Discovered {
            id,
            result: Ok(Some(handle.clone())),
        },
        Clock::at(30),
    );
    assert_eq!(saves(&e), 1);
    assert_eq!(core.session(id).unwrap().resume, Some(handle));
    assert!(!core.is_in_flight(id));
}

#[test]
fn codex_discovery_failure_notices_and_unblocks() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (id, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    launch_agent(&mut core, id, None);
    core.dispatch(
        AppAction::Discovered {
            id,
            result: Ok(None),
        },
        Clock::at(30),
    );
    assert!(
        core.notice()
            .unwrap()
            .text
            .contains("Codex session id unknown")
    );
    assert!(!core.is_in_flight(id));
    assert!(core.session(id).unwrap().resume.is_none());
}

#[test]
fn codex_discovery_refuses_an_id_bound_to_another_record() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (first, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    let (second, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    let handle = ResumeHandle::Codex {
        rollout_id: "r1".into(),
        transcript: None,
    };
    launch_agent(&mut core, first, None);
    core.dispatch(
        AppAction::Discovered {
            id: first,
            result: Ok(Some(handle.clone())),
        },
        Clock::at(30),
    );
    launch_agent(&mut core, second, None);
    // The first session kept writing its rollout, so a naive scan finds
    // it again for the second launch.
    let e = core.dispatch(
        AppAction::Discovered {
            id: second,
            result: Ok(Some(handle.clone())),
        },
        Clock::at(40),
    );
    assert_eq!(saves(&e), 0);
    assert_eq!(core.session(first).unwrap().resume, Some(handle));
    assert!(core.session(second).unwrap().resume.is_none());
    assert!(!core.is_in_flight(second));
    assert!(core.notice().unwrap().is_error);
    assert!(core.notice().unwrap().text.contains("another card"));
}

#[test]
fn fresh_launch_of_a_not_resumable_codex_record_drops_the_dead_handle() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut r = record(p.id, codex(), 0);
    r.resume = Some(ResumeHandle::Codex {
        rollout_id: "dead".into(),
        transcript: None,
    });
    r.not_resumable = true;
    let id = r.id;
    w.sessions.push(r);
    let (mut core, _) = loaded(vec![w], vec![]);

    let e = core.dispatch(AppAction::ReturnToSession(id), Clock::at(5));
    assert!(e.iter().any(|e| matches!(e, Effect::PrepareLaunch { .. })));
    assert_eq!(saves(&e), 1);
    let record = core.session(id).unwrap();
    assert!(!record.not_resumable);
    assert!(record.resume.is_none(), "the old rollout id is gone");

    // Without a handle the new conversation is discovered and bound.
    let e = launch_agent(&mut core, id, None);
    assert!(
        e.iter().any(|e| matches!(e, Effect::Discover { .. })),
        "{e:?}"
    );
}

#[test]
fn removing_a_project_forgets_its_flights_views_and_codex_turn() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (first, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    launch_agent(&mut core, first, None);
    assert!(core.is_in_flight(first), "discovery pending");
    core.dispatch(AppAction::ShowSession(first), Clock::at(30));
    assert_eq!(core.view(), View::Session(first));

    let other = project("other");
    let opid = other.id;
    core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces: vec![core.workspace(pid).unwrap().clone(), Workspace::new(other)],
            ..Loaded::default()
        })),
        Clock::at(31),
    );
    let (queued, _) = new_session(&mut core, opid, codex(), Launch::Argv(vec![]));
    assert!(core.queued_codex(queued), "blocked behind the discovery");

    let e = core.dispatch(AppAction::RemoveProject(pid), Clock::at(40));
    assert!(core.workspace(pid).is_none());
    assert!(e.contains(&Effect::Delete(pid)));
    assert!(!core.is_in_flight(first));
    assert_ne!(core.view(), View::Session(first));
    assert!(
        e.iter().any(
            |e| matches!(e, Effect::PrepareLaunch { id, kind: AgentKind::Codex, .. } if *id == queued)
        ),
        "the queued Codex launch proceeds: {e:?}"
    );
    assert!(!core.queued_codex(queued));

    // A late result for the removed record is ignored.
    let e = core.dispatch(
        AppAction::Discovered {
            id: first,
            result: Ok(Some(ResumeHandle::Codex {
                rollout_id: "r".into(),
                transcript: None,
            })),
        },
        Clock::at(50),
    );
    assert!(e.is_empty(), "{e:?}");
}

#[test]
fn a_failed_effect_is_an_error_notice() {
    let mut core = AppCore::new();
    let e = core.dispatch(
        AppAction::Failed("kill s-1 failed: gone".into()),
        Clock::at(1),
    );
    assert!(e.is_empty());
    let notice = core.notice().unwrap();
    assert!(notice.is_error);
    assert_eq!(notice.text, "kill s-1 failed: gone");
}

#[test]
fn codex_launches_serialize() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (first, e1) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    assert!(e1.iter().any(|e| matches!(e, Effect::PrepareLaunch { .. })));
    let (second, e2) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    assert_eq!(saves(&e2), 1);
    assert!(
        !e2.iter().any(|e| matches!(e, Effect::PrepareLaunch { .. })),
        "second Codex launch waits: {e2:?}"
    );
    assert!(core.queued_codex(second));
    assert!(core.is_in_flight(second), "queued counts as in flight");
    assert!(
        core.dispatch(AppAction::ReturnToSession(second), Clock::at(8))
            .is_empty()
    );

    launch_agent(&mut core, first, None);
    assert!(core.queued_codex(second), "still waiting on discovery");
    let e = core.dispatch(
        AppAction::Discovered {
            id: first,
            result: Ok(Some(ResumeHandle::Codex {
                rollout_id: "r1".into(),
                transcript: None,
            })),
        },
        Clock::at(40_000),
    );
    assert!(!core.queued_codex(second));
    assert!(e.iter().any(
        |e| matches!(e, Effect::PrepareLaunch { id, kind: AgentKind::Codex, .. } if *id == second)
    ));
    let e = launch_agent(&mut core, second, None);
    let Some(Effect::Discover { since, .. }) =
        e.iter().find(|e| matches!(e, Effect::Discover { .. }))
    else {
        panic!("{e:?}")
    };
    assert_eq!(
        *since,
        Clock::at(40_000).wall,
        "discovery window starts at the real launch"
    );
}

#[test]
fn codex_queue_advances_after_a_failed_launch() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let (first, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    let (second, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    let e = core.dispatch(
        AppAction::LaunchPrepared {
            id: first,
            result: Err("nope".into()),
        },
        Clock::at(5),
    );
    assert!(
        e.iter()
            .any(|e| matches!(e, Effect::PrepareLaunch { id, .. } if *id == second))
    );
    assert!(!core.queued_codex(second));
}

#[test]
fn claude_launch_does_not_block_codex() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
    let (id, e) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
    assert!(e.iter().any(|e| matches!(e, Effect::PrepareLaunch { .. })));
    assert!(!core.queued_codex(id));
}

#[test]
fn attached_error_is_a_notice() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    core.dispatch(
        AppAction::Attached {
            id: ids[0],
            result: Err("no ghostty".into()),
        },
        Clock::at(1),
    );
    assert!(core.notice().unwrap().text.contains("no ghostty"));
}

#[test]
fn session_edits_save() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let id = ids[0];
    assert_eq!(
        saves(&core.dispatch(AppAction::RenameSession(id, "x".into()), Clock::at(1))),
        1
    );
    assert_eq!(
        saves(&core.dispatch(AppAction::SetSessionNotes(id, "n".into()), Clock::at(2))),
        1
    );
    assert_eq!(
        saves(&core.dispatch(AppAction::SetAutostart(id, true), Clock::at(3))),
        1
    );
    let e = core.dispatch(
        AppAction::MoveCard {
            id,
            order: 7,
            group: Some("g".into()),
        },
        Clock::at(4),
    );
    assert_eq!(saves(&e), 1);
    let s = core.session(id).unwrap();
    assert_eq!(
        (s.name.as_str(), s.notes.as_str(), s.autostart),
        ("x", "n", true)
    );
    assert_eq!((s.layout.order, s.layout.group.as_deref()), (7, Some("g")));
}

#[test]
fn cloning_a_session_asks_for_a_transcript_copy_then_makes_a_cold_record() {
    let (mut core, id) = resumable_agent();
    core.edit_session(id, &mut crate::core::action::Out::default(), |s| {
        s.replaced = vec![Uuid::new_v4()];
    });
    let handle = core.session(id).unwrap().resume.clone().unwrap();
    let e = core.dispatch(
        AppAction::CloneSession {
            id,
            before: 3,
            prompt: "third prompt".into(),
        },
        Clock::at(1),
    );
    assert_eq!(
        e,
        vec![Effect::CloneTranscript {
            source: id,
            handle,
            before: 3,
            prompt: "third prompt".into(),
        }],
        "nothing is made until the copy exists"
    );
    let forked = ResumeHandle::ClaudeCode {
        session_id: Uuid::new_v4(),
        transcript: Some(PathBuf::from("/tmp/forked.jsonl")),
    };
    let e = core.dispatch(
        AppAction::TranscriptCloned {
            source: id,
            prompt: "third prompt".into(),
            result: Ok(forked.clone()),
        },
        Clock::at(2),
    );
    assert_eq!(saves(&e), 1);
    assert!(
        !e.iter().any(|e| matches!(
            e,
            Effect::PrepareResume { .. } | Effect::PrepareLaunch { .. } | Effect::Spawn { .. }
        )),
        "a clone is never launched on its own"
    );
    let source = core.session(id).unwrap().clone();
    let clone = core
        .workspace(source.project)
        .unwrap()
        .sessions
        .iter()
        .find(|s| s.id != id)
        .unwrap()
        .clone();
    assert_eq!(clone.name, "s0 clone");
    assert_eq!(clone.kind, source.kind);
    assert_eq!(clone.cwd, source.cwd);
    assert_eq!(clone.resume, Some(forked));
    assert!(
        clone.replaced.is_empty(),
        "the source's are not the clone's"
    );
    assert_eq!(clone.layout.order, source.layout.order + 1);
    assert_eq!(clone.created, Clock::at(2).wall);
    assert!(!clone.not_resumable && !core.is_in_flight(clone.id));
    assert_eq!(core.view(), View::Session(clone.id));
    assert_eq!(
        core.take_primed(),
        vec![(clone.id, "third prompt".to_owned())]
    );
    assert!(core.take_primed().is_empty(), "handed over once");
}

#[test]
fn discarding_cuts_the_session_in_place_and_undo_puts_it_back() {
    let (mut core, id) = resumable_agent();
    let original = core.session(id).unwrap().resume.clone().unwrap();
    let e = core.dispatch(
        AppAction::DiscardTo {
            id,
            before: 2,
            prompt: "second prompt".into(),
        },
        Clock::at(1),
    );
    assert_eq!(
        e,
        vec![Effect::DiscardTranscript {
            id,
            handle: original.clone(),
            before: 2,
            prompt: "second prompt".into(),
        }]
    );
    let cut = ResumeHandle::ClaudeCode {
        session_id: Uuid::new_v4(),
        transcript: Some(PathBuf::from("/tmp/cut.jsonl")),
    };
    let e = core.dispatch(
        AppAction::TranscriptDiscarded {
            id,
            before: 2,
            prompt: "second prompt".into(),
            result: Ok(cut.clone()),
        },
        Clock::at(2),
    );
    assert_eq!(saves(&e), 1);
    assert!(
        !e.iter().any(|e| matches!(e, Effect::Kill(_))),
        "nothing ran, nothing to stop"
    );
    let s = core.session(id).unwrap();
    assert_eq!(s.resume, Some(cut.clone()));
    assert_eq!(
        s.discard,
        Some(Discarded {
            previous: original.clone(),
            before: 2,
            prompt: "second prompt".into(),
        })
    );
    assert_eq!(core.workspaces()[0].sessions.len(), 1, "no new record");
    assert_eq!(core.take_primed(), vec![(id, "second prompt".to_owned())]);

    let e = core.dispatch(AppAction::UndoDiscard(id), Clock::at(3));
    assert_eq!(saves(&e), 1);
    let s = core.session(id).unwrap();
    assert_eq!(s.resume, Some(original));
    assert_eq!(s.discard, None);
    assert!(
        core.dispatch(AppAction::UndoDiscard(id), Clock::at(4))
            .is_empty()
    );
    assert!(
        core.notices()
            .last()
            .unwrap()
            .text
            .contains("nothing to undo")
    );
}

#[test]
fn a_discard_stops_a_running_agent_and_a_sent_message_ends_the_undo() {
    let project = project("p");
    let mut workspace = Workspace::new(project.clone());
    let mut record = record(project.id, agent(), 0);
    let original = claude_handle();
    record.resume = Some(original.clone());
    let id = record.id;
    workspace.sessions.push(record);
    let (mut core, _) = loaded(vec![workspace], vec![running(id)]);
    let cut = ResumeHandle::ClaudeCode {
        session_id: Uuid::new_v4(),
        transcript: Some(PathBuf::from("/tmp/cut.jsonl")),
    };
    let e = core.dispatch(
        AppAction::TranscriptDiscarded {
            id,
            before: 1,
            prompt: String::new(),
            result: Ok(cut.clone()),
        },
        Clock::at(2),
    );
    assert!(
        e.iter()
            .any(|e| matches!(e, Effect::Kill(h) if h.0 == id.host_name())),
        "the running agent is on the old conversation: {e:?}"
    );
    assert!(core.session(id).unwrap().discard.is_some());
    // A message into the pane is the point of no return.
    let e = core.dispatch(
        AppAction::SendInput {
            id,
            text: "go".into(),
        },
        Clock::at(3),
    );
    assert_eq!(saves(&e), 1);
    assert!(e.iter().any(|e| matches!(e, Effect::SendInput { .. })));
    assert_eq!(core.session(id).unwrap().discard, None);
    assert_eq!(core.session(id).unwrap().resume, Some(cut));
}

#[test]
fn cloning_refuses_codex_and_transcript_less_sessions_and_reports_a_failed_copy() {
    let (mut core, pid, ids) = with_records(&[codex(), agent()], |_| None);
    let clone = |core: &mut AppCore, id| {
        core.dispatch(
            AppAction::CloneSession {
                id,
                before: 1,
                prompt: String::new(),
            },
            Clock::at(1),
        )
    };
    assert!(clone(&mut core, ids[0]).is_empty());
    assert!(core.notice().unwrap().text.contains("only Claude Code"));
    assert!(clone(&mut core, ids[1]).is_empty());
    assert!(
        core.notices()
            .last()
            .unwrap()
            .text
            .contains("no transcript")
    );

    let (mut core2, id) = resumable_agent();
    let e = core2.dispatch(
        AppAction::TranscriptCloned {
            source: id,
            prompt: String::new(),
            result: Err("disk full".into()),
        },
        Clock::at(2),
    );
    assert!(e.is_empty());
    assert!(core2.notice().unwrap().text.contains("disk full"));
    assert_eq!(core2.workspaces()[0].sessions.len(), 1);
    assert_eq!(core.workspace(pid).unwrap().sessions.len(), 2);
}

// --- 5. return (idempotent)

#[test]
fn return_to_running_attaches_and_return_to_exited_relaunches() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |s| {
        Some(if s.layout.order == 0 {
            running(s.id)
        } else {
            exited(s.id, Some(0))
        })
    });
    // Running agent: attach only.
    let e = core.dispatch(AppAction::ReturnToSession(ids[0]), Clock::at(1));
    assert_eq!(e.len(), 1);
    assert!(matches!(&e[0], Effect::Attach { id: i, .. } if *i == ids[0]));
    assert!(!core.is_in_flight(ids[0]));
    // Exited shell: the dead pane is killed, then the shell is spawned again.
    let e = core.dispatch(AppAction::ReturnToSession(ids[1]), Clock::at(2));
    assert!(matches!(&e[0], Effect::Kill(h) if h.0 == ids[1].host_name()));
    assert_eq!(spawns(&e).len(), 1);
    assert!(!e.iter().any(|x| matches!(x, Effect::Attach { .. })));
}

#[test]
fn return_to_an_exited_pane_keeps_its_last_output_before_the_kill() {
    let output = Clock::at(50_000).wall;
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |s| {
        Some(HostStatus {
            last_activity: Some(output),
            ..exited(s.id, Some(0))
        })
    });
    let id = ids[0];
    let e = core.dispatch(AppAction::ReturnToSession(id), Clock::at(60_000));
    assert!(
        matches!(&e[0], Effect::Save(w) if w.sessions[0].last_seen == output),
        "{e:?}"
    );
    assert!(matches!(&e[1], Effect::Kill(h) if h.0 == id.host_name()));
    assert_eq!(spawns(&e).len(), 1);
    assert!(core.session(id).unwrap().last_seen >= output);
}

#[test]
fn repeated_return_while_in_flight_spawns_once() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let id = ids[0];
    let e1 = core.dispatch(AppAction::ReturnToSession(id), Clock::at(1));
    assert_eq!(spawns(&e1).len(), 1);
    let e2 = core.dispatch(AppAction::ReturnToSession(id), Clock::at(2));
    let e3 = core.dispatch(AppAction::ReturnToSession(id), Clock::at(3));
    assert!(e2.is_empty() && e3.is_empty(), "{e2:?} {e3:?}");
    core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(4));
    // Host now reports it; a further return attaches instead of spawning.
    core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(5));
    let e4 = core.dispatch(AppAction::ReturnToSession(id), Clock::at(6));
    assert!(matches!(e4[0], Effect::Attach { .. }));
}

#[test]
fn repeated_return_during_agent_resume_is_ignored() {
    let (mut core, id) = resumable_agent();
    let e1 = core.dispatch(AppAction::ReturnToSession(id), Clock::at(1));
    assert!(matches!(e1[0], Effect::CheckTranscript { .. }));
    assert!(
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(2))
            .is_empty()
    );
    let e2 = core.dispatch(
        AppAction::TranscriptChecked { id, exists: true },
        Clock::at(3),
    );
    assert!(matches!(e2[0], Effect::PrepareResume { .. }));
    assert!(
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(4))
            .is_empty()
    );
    let e3 = core.dispatch(
        AppAction::LaunchPrepared {
            id,
            result: Ok(AgentLaunch {
                item_allow: None,
                argv: vec!["claude".into(), "--resume".into()],
                env: vec![],
                resume: None,
            }),
        },
        Clock::at(5),
    );
    assert_eq!(spawns(&e3).len(), 1);
    assert!(
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(6))
            .is_empty()
    );
    let e4 = core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(7));
    assert!(!e4.iter().any(|e| matches!(e, Effect::Attach { .. })));
    assert!(!core.is_in_flight(id));
    assert!(
        core.session(id).unwrap().resume.is_some(),
        "resume handle kept"
    );
}

#[test]
fn missing_transcript_marks_not_resumable() {
    let (mut core, id) = resumable_agent();
    core.dispatch(AppAction::ReturnToSession(id), Clock::at(1));
    let effects = core.dispatch(
        AppAction::TranscriptChecked { id, exists: false },
        Clock::at(2),
    );
    assert_eq!(saves(&effects), 1);
    assert_eq!(effects.len(), 1, "no launch: {effects:?}");
    assert!(core.session(id).unwrap().not_resumable);
    assert_eq!(core.card_state(id), CardState::NotResumable);
    assert!(!core.is_in_flight(id));
    let notice = core.notice().unwrap();
    assert!(notice.text.contains("not resumable"));
    assert!(!notice.is_error && notice.expires_at.is_some());

    // Returning again offers a fresh session instead of failing.
    let effects = core.dispatch(AppAction::ReturnToSession(id), Clock::at(3));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::PrepareLaunch { .. })),
        "{effects:?}"
    );
    assert!(!core.session(id).unwrap().not_resumable);
}

#[test]
fn failed_resume_spawn_marks_not_resumable() {
    let (mut core, id) = resumable_agent();
    core.dispatch(AppAction::ReturnToSession(id), Clock::at(1));
    core.dispatch(
        AppAction::TranscriptChecked { id, exists: true },
        Clock::at(2),
    );
    core.dispatch(
        AppAction::LaunchPrepared {
            id,
            result: Ok(AgentLaunch {
                item_allow: None,
                argv: vec![],
                env: vec![],
                resume: None,
            }),
        },
        Clock::at(3),
    );
    let e = core.dispatch(
        AppAction::Spawned {
            id,
            result: Err("exit 1".into()),
        },
        Clock::at(4),
    );
    assert_eq!(saves(&e), 1);
    assert!(core.session(id).unwrap().not_resumable);
    assert!(core.notice().unwrap().is_error);
}

#[test]
fn return_to_agent_without_resume_starts_fresh() {
    let (mut core, _, ids) = with_records(&[agent()], |_| None);
    let e = core.dispatch(AppAction::ReturnToSession(ids[0]), Clock::at(1));
    assert!(matches!(e[0], Effect::PrepareLaunch { .. }), "{e:?}");
    assert!(core.is_in_flight(ids[0]));
}

#[test]
fn return_to_missing_service_reruns_it() {
    let (mut core, _, ids) = with_records(&[SessionKind::Service], |_| None);
    let e = core.dispatch(AppAction::ReturnToSession(ids[0]), Clock::at(1));
    let Some(Effect::Spawn { spec, .. }) = e.iter().find(|e| matches!(e, Effect::Spawn { .. }))
    else {
        panic!("{e:?}")
    };
    assert_eq!(spec.command.as_ref().unwrap()[2], "npm run dev");
}

#[test]
fn stray_results_for_unknown_flights_are_ignored() {
    let (mut core, _, ids) = with_records(&[agent()], |_| None);
    let id = ids[0];
    assert!(
        core.dispatch(
            AppAction::TranscriptChecked { id, exists: true },
            Clock::at(1)
        )
        .is_empty()
    );
    assert!(
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(2))
            .is_empty()
    );
    assert!(
        core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec![],
                    env: vec![],
                    resume: None
                })
            },
            Clock::at(3)
        )
        .is_empty()
    );
}

// --- 6. kill / remove

#[test]
fn kill_emits_kill_only_when_host_has_it() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell, SessionKind::Shell], |s| {
        (s.layout.order == 0).then(|| running(s.id))
    });
    let e = core.dispatch(AppAction::KillSession(ids[0]), Clock::at(1));
    assert_eq!(e, vec![Effect::Kill(HostId(ids[0].host_name()))]);
    assert!(
        core.dispatch(AppAction::KillSession(ids[1]), Clock::at(2))
            .is_empty()
    );
}

#[test]
fn remove_session_drops_record_and_saves_without_killing() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell], |s| Some(running(s.id)));
    core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(1));
    let e = core.dispatch(AppAction::RemoveSession(ids[0]), Clock::at(2));
    assert!(matches!(e[0], Effect::SaveSettings(_)), "the view moved");
    assert!(core.session(ids[0]).is_none());
    assert!(core.workspace(pid).unwrap().sessions.is_empty());
    assert_ne!(core.view(), View::Session(ids[0]));
    let e = core.dispatch(AppAction::Tick, Clock::at(13_000));
    assert!(matches!(e[0], Effect::Save(_)), "{e:?}");
    assert!(!e.iter().any(|e| matches!(e, Effect::Kill(_))));
}

#[test]
fn navigation_is_remembered_in_settings() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell], |_| None);
    core.dispatch(AppAction::ShowBoard(pid), Clock::at(0));
    let e = core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(1));
    assert!(
        e.iter().any(|e| matches!(
            e,
            Effect::SaveSettings(s) if s.last_view == SavedView::Session(ids[0])
        )),
        "{e:?}"
    );
    let e = core.dispatch(AppAction::Back, Clock::at(2));
    assert_eq!(
        e,
        vec![Effect::SaveSettings(Settings {
            last_view: SavedView::Board(pid),
            ..Settings::default()
        })]
    );
    assert!(
        core.dispatch(AppAction::Tick, Clock::at(3)).is_empty(),
        "nothing to save when the view did not move"
    );
    // A document remembers its board: previews are not restored.
    core.dispatch(
        AppAction::ShowDocument(pid, "README.md".into()),
        Clock::at(4),
    );
    assert_eq!(core.settings().last_view, SavedView::Board(pid));
}

#[test]
fn the_last_view_is_restored_at_startup_if_it_still_exists() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let r = record(p.id, SessionKind::Shell, 0);
    let id = r.id;
    w.sessions.push(r);
    let load = |last_view: SavedView, workspaces: Vec<Workspace>| {
        let mut core = AppCore::new();
        let effects = core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                workspaces,
                settings: Settings {
                    last_view,
                    ..Settings::default()
                },
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        (core, effects)
    };
    let (core, effects) = load(SavedView::Session(id), vec![w.clone()]);
    assert_eq!(core.view(), View::Session(id));
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::SaveSettings(_))),
        "restoring changes nothing on disk: {effects:?}"
    );
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::Spawn { .. })),
        "restoring a view never launches"
    );
    let (core, _) = load(SavedView::Board(p.id), vec![w.clone()]);
    assert_eq!(core.view(), View::Board(p.id));

    // A record that is gone falls back to the switchboard, and the
    // stale reference is written over.
    let (core, effects) = load(SavedView::Session(RecordId::new()), vec![w]);
    assert_eq!(core.view(), View::Switchboard);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SaveSettings(s) if s.last_view == SavedView::Switchboard)),
        "{effects:?}"
    );
}

// --- 7. events

#[test]
fn events_match_by_record_id_not_cwd() {
    // Two agents in the same cwd; only the addressed one changes.
    let (mut core, _, ids) = with_records(&[agent(), agent()], |s| Some(running(s.id)));
    let e = core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(ids[1]),
            ..event(EventKind::PermissionRequested { tool: None }, 100)
        }]),
        Clock::at(1),
    );
    assert_eq!(saves(&e), 1);
    assert_eq!(core.card_state(ids[0]), CardState::Starting);
    assert_eq!(core.card_state(ids[1]), CardState::WaitingOnYou);
    assert_eq!(core.waiting_count(), 1);
    assert_eq!(
        core.session(ids[1]).unwrap().last_event_at,
        Some(Clock::at(100).wall)
    );
    assert_eq!(core.session(ids[1]).unwrap().last_seen, Clock::at(100).wall);
}

#[test]
fn events_match_by_provider_session_id() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut a = record(p.id, agent(), 0);
    let mut b = record(p.id, agent(), 1);
    let (ha, hb) = (claude_handle(), claude_handle());
    a.resume = Some(ha);
    b.resume = Some(hb.clone());
    let (ida, idb) = (a.id, b.id);
    w.sessions.push(a);
    w.sessions.push(b);
    let (mut core, _) = loaded(vec![w], vec![running(ida), running(idb)]);
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            provider_session_id: Some(hb.provider_id()),
            ..event(
                EventKind::Stopped {
                    last_message: None,
                    pending: None,
                },
                100,
            )
        }]),
        Clock::at(1),
    );
    assert_eq!(core.card_state(ida), CardState::Starting);
    assert_eq!(core.card_state(idb), CardState::Idle);
}

#[test]
fn unmatched_events_are_ignored() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let e = core.dispatch(
        AppAction::Events(vec![
            event(
                EventKind::Stopped {
                    last_message: None,
                    pending: None,
                },
                100,
            ),
            SessionEvent {
                source: None,
                provider_session_id: Some("nobody".into()),
                ..event(
                    EventKind::Stopped {
                        last_message: None,
                        pending: None,
                    },
                    101,
                )
            },
            SessionEvent {
                source: None,
                record_id: Some(RecordId::new()),
                ..event(
                    EventKind::Stopped {
                        last_message: None,
                        pending: None,
                    },
                    102,
                )
            },
        ]),
        Clock::at(1),
    );
    assert!(e.is_empty());
    assert_eq!(core.card_state(ids[0]), CardState::Starting);
}

#[test]
fn older_or_equal_events_are_ignored() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let at = |kind, ms| SessionEvent {
        source: None,
        record_id: Some(ids[0]),
        ..event(kind, ms)
    };
    core.dispatch(
        AppAction::Events(vec![at(EventKind::PromptSubmitted, 5_000)]),
        Clock::at(1),
    );
    // A spooled Stop from before the live prompt must not win.
    let e = core.dispatch(
        AppAction::Events(vec![
            at(
                EventKind::Stopped {
                    last_message: None,
                    pending: None,
                },
                4_000,
            ),
            at(
                EventKind::Stopped {
                    last_message: None,
                    pending: None,
                },
                5_000,
            ),
        ]),
        Clock::at(2),
    );
    assert!(e.is_empty());
    assert_eq!(core.card_state(ids[0]), CardState::Working);
    core.dispatch(
        AppAction::Events(vec![at(
            EventKind::Stopped {
                last_message: None,
                pending: None,
            },
            6_000,
        )]),
        Clock::at(3),
    );
    assert_eq!(core.card_state(ids[0]), CardState::Idle);
}

#[test]
fn event_kinds_map_to_activities() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let cases = [
        (EventKind::SessionStart, CardState::Working),
        (
            EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            CardState::WaitingOnYou,
        ),
        (EventKind::PermissionDenied, CardState::Working),
        (
            EventKind::Notification {
                kind: "permission_prompt".into(),
            },
            CardState::WaitingOnYou,
        ),
        (
            EventKind::Notification {
                kind: "idle_prompt".into(),
            },
            CardState::Idle,
        ),
        (EventKind::PromptSubmitted, CardState::Working),
        (EventKind::ToolFinished, CardState::Working),
        (
            EventKind::Notification {
                kind: "other".into(),
            },
            CardState::Working,
        ),
        (
            EventKind::Notification {
                kind: "agent_needs_input".into(),
            },
            CardState::WaitingOnYou,
        ),
        (
            EventKind::Notification {
                kind: "elicitation_dialog".into(),
            },
            CardState::WaitingOnYou,
        ),
        (
            EventKind::Notification {
                kind: "quota_auto_resume_stale".into(),
            },
            CardState::WaitingOnYou,
        ),
        (
            EventKind::Notification {
                kind: "quota_auto_resume_fired".into(),
            },
            CardState::Working,
        ),
        (
            EventKind::Notification {
                kind: "agent_completed".into(),
            },
            CardState::Working,
        ),
        (
            EventKind::StopFailed {
                reason: Some("server_error".into()),
            },
            CardState::WaitingOnYou,
        ),
        (
            EventKind::Stopped {
                last_message: Some("done".into()),
                pending: None,
            },
            CardState::Idle,
        ),
        (EventKind::SessionEnded { reason: None }, CardState::Idle),
    ];
    for (i, (kind, expected)) in cases.into_iter().enumerate() {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(ids[0]),
                ..event(kind.clone(), 1_000 * (u64::try_from(i).unwrap() + 1))
            }]),
            Clock::at(1),
        );
        assert_eq!(core.card_state(ids[0]), expected, "{kind:?}");
    }
    assert_eq!(core.session(ids[0]).unwrap().activity, Activity::Ended);
}

#[test]
fn session_start_fills_in_transcript_path() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut r = record(p.id, agent(), 0);
    let sid = Uuid::new_v4();
    r.resume = Some(ResumeHandle::ClaudeCode {
        session_id: sid,
        transcript: None,
    });
    let id = r.id;
    w.sessions.push(r);
    let (mut core, _) = loaded(vec![w], vec![]);
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(id),
            transcript_path: Some("/t/1.jsonl".into()),
            ..event(EventKind::SessionStart, 100)
        }]),
        Clock::at(1),
    );
    assert_eq!(
        core.session(id)
            .unwrap()
            .resume
            .as_ref()
            .unwrap()
            .transcript(),
        Some(&PathBuf::from("/t/1.jsonl"))
    );
    // A later start with a different path does not overwrite what we have.
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(id),
            transcript_path: Some("/t/2.jsonl".into()),
            ..event(EventKind::SessionStart, 200)
        }]),
        Clock::at(2),
    );
    assert_eq!(
        core.session(id)
            .unwrap()
            .resume
            .as_ref()
            .unwrap()
            .transcript(),
        Some(&PathBuf::from("/t/1.jsonl"))
    );
}

#[test]
fn a_new_session_id_from_the_pane_rebinds_the_record_after_clear() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut r = record(p.id, agent(), 0);
    let old = Uuid::new_v4();
    r.resume = Some(ResumeHandle::ClaudeCode {
        session_id: old,
        transcript: Some("/t/old.jsonl".into()),
    });
    r.discard = Some(Discarded {
        previous: claude_handle(),
        before: 2,
        prompt: "x".into(),
    });
    let id = r.id;
    w.sessions.push(r);
    let (mut core, _) = loaded(vec![w], vec![]);
    // The same id again changes nothing, and a different id without the
    // record id (another process in the cwd) is not even matched.
    let new = Uuid::new_v4();
    core.dispatch(
        AppAction::Events(vec![
            SessionEvent {
                source: None,
                record_id: Some(id),
                provider_session_id: Some(old.to_string()),
                ..event(EventKind::PromptSubmitted, 1000)
            },
            SessionEvent {
                source: None,
                provider_session_id: Some(new.to_string()),
                transcript_path: Some("/t/new.jsonl".into()),
                ..event(EventKind::SessionStart, 1500)
            },
        ]),
        Clock::at(1),
    );
    assert_eq!(
        core.session(id)
            .unwrap()
            .resume
            .as_ref()
            .unwrap()
            .provider_id(),
        old.to_string()
    );
    let effects = core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(id),
            provider_session_id: Some(new.to_string()),
            transcript_path: Some("/t/new.jsonl".into()),
            ..event(EventKind::SessionStart, 2000)
        }]),
        Clock::at(2),
    );
    let record = core.session(id).unwrap();
    assert_eq!(
        record.resume,
        Some(ResumeHandle::ClaudeCode {
            session_id: new,
            transcript: Some("/t/new.jsonl".into()),
        })
    );
    assert!(record.discard.is_none(), "the cut conversation is gone too");
    assert_eq!(saves(&effects), 1);
    assert!(
        core.notices()
            .iter()
            .any(|n| n.text.contains("new conversation"))
    );
}

#[test]
fn events_coalesce_saves_per_workspace() {
    let pa = project("a");
    let pb = project("b");
    let mut wa = Workspace::new(pa.clone());
    let mut wb = Workspace::new(pb.clone());
    wa.sessions.push(record(pa.id, agent(), 0));
    wa.sessions.push(record(pa.id, agent(), 1));
    wb.sessions.push(record(pb.id, agent(), 0));
    let ids: Vec<_> = wa
        .sessions
        .iter()
        .chain(&wb.sessions)
        .map(|s| s.id)
        .collect();
    let (mut core, _) = loaded(vec![wa, wb], vec![]);
    let events = ids
        .iter()
        .map(|id| SessionEvent {
            source: None,
            record_id: Some(*id),
            ..event(EventKind::PromptSubmitted, 100)
        })
        .collect();
    let e = core.dispatch(AppAction::Events(events), Clock::at(1));
    assert_eq!(e.len(), 2);
    assert_eq!(saves(&e), 2);
}

// --- 8. navigation and notices

#[test]
fn view_stack_pushes_without_duplicates_and_pops_to_switchboard() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell], |_| None);
    assert_eq!(core.view(), View::Switchboard);
    core.dispatch(AppAction::ShowBoard(pid), Clock::at(1));
    core.dispatch(AppAction::ShowBoard(pid), Clock::at(2));
    core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(3));
    core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(4));
    assert_eq!(core.view(), View::Session(ids[0]));
    core.dispatch(AppAction::Back, Clock::at(5));
    assert_eq!(core.view(), View::Board(pid));
    core.dispatch(AppAction::Back, Clock::at(6));
    assert_eq!(core.view(), View::Switchboard);
    core.dispatch(AppAction::Back, Clock::at(7));
    assert_eq!(
        core.view(),
        View::Switchboard,
        "never below the switchboard"
    );
    core.dispatch(AppAction::ShowSwitchboard, Clock::at(8));
    core.dispatch(AppAction::Back, Clock::at(9));
    assert_eq!(core.view(), View::Switchboard);
}

#[test]
fn notices_dismiss_and_expire() {
    let (mut core, _, ids) = with_records(&[agent()], |_| None);
    let id = ids[0];
    core.dispatch(
        AppAction::Attached {
            id,
            result: Err("e".into()),
        },
        Clock::at(1),
    );
    assert_eq!(core.notices().len(), 1);
    core.dispatch(AppAction::DismissNotice, Clock::at(2));
    assert!(core.notice().is_none());
    core.dispatch(AppAction::DismissNotice, Clock::at(3));

    // A success notice expires after 4 s; an error stays.
    core.session_mut(id).unwrap().resume = Some(claude_handle());
    core.dispatch(AppAction::ReturnToSession(id), Clock::at(1_000));
    core.dispatch(
        AppAction::TranscriptChecked { id, exists: false },
        Clock::at(1_000),
    );
    core.dispatch(
        AppAction::Attached {
            id,
            result: Err("e".into()),
        },
        Clock::at(1_001),
    );
    assert_eq!(core.notices().len(), 2);
    core.dispatch(AppAction::Tick, Clock::at(4_999));
    assert_eq!(core.notices().len(), 2);
    core.dispatch(AppAction::Tick, Clock::at(5_000));
    assert_eq!(core.notices().len(), 1);
    assert!(core.notice().unwrap().is_error);
}

#[test]
fn save_failure_is_a_notice() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    core.dispatch(
        AppAction::SaveFinished(pid, Err(StoreError::Io("full".into()))),
        Clock::at(1),
    );
    assert!(core.notice().unwrap().text.contains("full"));
    core.dispatch(AppAction::SaveFinished(pid, Ok(())), Clock::at(2));
    assert_eq!(core.notices().len(), 1);
}

// --- 9. read model

#[test]
fn sessions_sorted_by_state_then_order() {
    let (mut core, pid, ids) = with_records(
        &[SessionKind::Shell, agent(), SessionKind::Shell, agent()],
        |s| (s.layout.order != 2).then(|| running(s.id)),
    );
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(ids[3]),
            ..event(EventKind::PermissionRequested { tool: None }, 100)
        }]),
        Clock::at(1),
    );
    let sorted: Vec<_> = core.sessions_sorted(pid).iter().map(|s| s.id).collect();
    // waiting (3), working (1), idle (0), not running (2)
    assert_eq!(sorted, vec![ids[3], ids[1], ids[0], ids[2]]);
    assert!(core.sessions_sorted(ProjectId::new()).is_empty());
}

#[test]
fn all_sessions_sorted_waiting_first_then_project_recency() {
    let mut old = project("old");
    old.last_active = Clock::at(0).wall;
    let mut new = project("new");
    new.last_active = Clock::at(10_000).wall;
    let mut wo = Workspace::new(old.clone());
    let mut wn = Workspace::new(new.clone());
    wo.sessions.push(record(old.id, agent(), 0));
    wo.sessions.push(record(old.id, SessionKind::Shell, 1));
    wn.sessions.push(record(new.id, SessionKind::Shell, 0));
    let (old_agent, old_shell, new_shell) =
        (wo.sessions[0].id, wo.sessions[1].id, wn.sessions[0].id);
    let (mut core, _) = loaded(
        vec![wo, wn],
        vec![running(old_agent), running(old_shell), running(new_shell)],
    );
    core.dispatch(
        AppAction::Events(vec![SessionEvent {
            source: None,
            record_id: Some(old_agent),
            ..event(EventKind::PermissionRequested { tool: None }, 100)
        }]),
        Clock::at(1),
    );
    let sorted: Vec<_> = core.all_sessions_sorted().iter().map(|s| s.id).collect();
    assert_eq!(sorted, vec![old_agent, new_shell, old_shell]);
    let recency: Vec<_> = core
        .workspaces_by_recency()
        .iter()
        .map(|w| w.project.name.as_str())
        .collect();
    assert_eq!(recency, vec!["new", "old"]);
}

#[test]
fn seed_counts_as_reconciled() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut svc = record(p.id, SessionKind::Service, 0);
    svc.autostart = true;
    w.sessions.push(svc);
    let mut core = AppCore::new();
    core.seed(vec![w], vec![]);
    let e = core.dispatch(AppAction::HostListed(vec![]), Clock::at(1));
    assert!(e.is_empty(), "seeded state never launches: {e:?}");
}

#[test]
fn clock_at_is_monotone_in_both_scales() {
    let (a, b) = (Clock::at(1_000), Clock::at(2_000));
    assert_eq!(b.mono.checked_sub(a.mono), Some(Duration::from_secs(1)));
    assert_eq!(
        b.wall.duration_since(a.wall).unwrap(),
        Duration::from_secs(1)
    );
    assert!(a.wall > SystemTime::UNIX_EPOCH);
}

#[test]
fn return_right_after_spawn_attaches_instead_of_spawning_again() {
    let mut core = AppCore::new();
    let root = PathBuf::from("/tmp/p");
    core.dispatch(AppAction::StoreLoaded(Ok(Loaded::default())), Clock::at(0));
    core.dispatch(AppAction::HostListed(vec![]), Clock::at(1));
    core.dispatch(
        AppAction::AddProject {
            name: "p".into(),
            root: root.clone(),
        },
        Clock::at(2),
    );
    let project = core.workspaces()[0].project.id;
    let effects = core.dispatch(
        AppAction::NewSession {
            project,
            name: "sh".into(),
            kind: SessionKind::Shell,
            cwd: root,
            launch: Launch::Shell,
            outputs: Vec::new(),
        },
        Clock::at(3),
    );
    assert!(effects.iter().any(|e| matches!(e, Effect::Spawn { .. })));
    let id = core.workspaces()[0].sessions[0].id;
    core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(4));
    // No host poll has happened yet.
    let effects = core.dispatch(AppAction::ReturnToSession(id), Clock::at(5));
    assert!(
        effects.iter().any(|e| matches!(e, Effect::Attach { .. })),
        "expected Attach, got {effects:?}"
    );
    assert!(!effects.iter().any(|e| matches!(e, Effect::Spawn { .. })));
}

#[test]
fn send_input_targets_a_running_session_only() {
    let mut core = AppCore::new();
    let root = PathBuf::from("/tmp/p");
    core.dispatch(AppAction::StoreLoaded(Ok(Loaded::default())), Clock::at(0));
    core.dispatch(AppAction::HostListed(vec![]), Clock::at(1));
    core.dispatch(
        AppAction::AddProject {
            name: "p".into(),
            root: root.clone(),
        },
        Clock::at(2),
    );
    let project = core.workspaces()[0].project.id;
    core.dispatch(
        AppAction::NewSession {
            project,
            name: "sh".into(),
            kind: SessionKind::Shell,
            cwd: root,
            launch: Launch::Shell,
            outputs: Vec::new(),
        },
        Clock::at(3),
    );
    let id = core.workspaces()[0].sessions[0].id;
    // Not running yet (spawn not confirmed): an error notice, no effect.
    let effects = core.dispatch(
        AppAction::SendInput {
            id,
            text: "ls".into(),
        },
        Clock::at(4),
    );
    assert!(effects.is_empty());
    assert!(core.notices().iter().any(|n| n.is_error));
    core.dispatch(
        AppAction::HostListed(vec![HostStatus {
            id: HostId(id.host_name()),
            liveness: Liveness::Running {
                pid: 1,
                command: "zsh".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        }]),
        Clock::at(5),
    );
    let effects = core.dispatch(
        AppAction::SendInput {
            id,
            text: "ls".into(),
        },
        Clock::at(6),
    );
    assert_eq!(
        effects,
        vec![Effect::SendInput {
            host: HostId(id.host_name()),
            text: "ls".into()
        }]
    );
}

#[test]
fn send_message_types_into_the_pane_and_ends_a_discard() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let mut r = record(p.id, agent(), 0);
    r.discard = Some(Discarded {
        previous: claude_handle(),
        before: 2,
        prompt: "x".into(),
    });
    let id = r.id;
    w.sessions.push(r);
    let (mut core, _) = loaded(vec![w], vec![]);
    let send = |core: &mut AppCore, at| {
        core.dispatch(
            AppAction::SendMessage {
                id,
                text: "go".into(),
                from: Composer::Line,
            },
            Clock::at(at),
        )
    };
    // No pane: nothing is typed and the discard can still be undone.
    assert!(send(&mut core, 1).is_empty());
    assert!(core.session(id).unwrap().discard.is_some());

    core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(2));
    let e = send(&mut core, 3);
    assert_eq!(saves(&e), 1);
    assert!(e.contains(&Effect::SendMessage {
        id,
        host: HostId(id.host_name()),
        text: "go".into(),
        from: Composer::Line,
    }));
    assert_eq!(core.session(id).unwrap().discard, None);
}

#[test]
fn an_editor_message_that_finds_no_pane_is_primed_back() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let id = ids[0];
    let send = |core: &mut AppCore, from| {
        core.dispatch(
            AppAction::SendMessage {
                id,
                text: "go".into(),
                from,
            },
            Clock::at(1),
        )
    };
    assert!(send(&mut core, Composer::Editor).is_empty());
    assert_eq!(core.take_primed(), vec![(id, "go".to_owned())]);
    // The line box never emptied itself, so it has nothing to get back.
    assert!(send(&mut core, Composer::Line).is_empty());
    assert!(core.take_primed().is_empty());

    core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(2));
    assert!(!send(&mut core, Composer::Editor).is_empty());
    assert!(core.take_primed().is_empty(), "the pane has it");
}

#[test]
fn interrupt_sends_escape_only_to_a_running_pane() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let id = ids[0];
    let effects = core.dispatch(AppAction::Interrupt(id), Clock::at(1));
    assert!(effects.is_empty());
    assert!(core.notices().iter().any(|n| n.is_error));

    core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(2));
    let effects = core.dispatch(AppAction::Interrupt(id), Clock::at(3));
    assert_eq!(
        effects,
        vec![Effect::SendKeys {
            host: HostId(id.host_name()),
            bytes: vec![0x1b],
        }]
    );
}

// --- 10. definitions from .switchboard/project.json

fn entry(name: &str, kind: SessionKind, command: &str) -> DefinedEntry {
    DefinedEntry {
        name: name.into(),
        kind,
        command: command.into(),
        cwd: None,
        env: Vec::new(),
        autostart: false,
        outputs: Vec::new(),
    }
}

#[test]
fn saving_the_config_writes_it_then_reads_it_back() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let e = core.dispatch(
        AppAction::SaveProjectConfig {
            project: pid,
            text: "{}".into(),
        },
        Clock::at(1),
    );
    assert_eq!(
        e,
        vec![Effect::WriteProjectConfig {
            project: pid,
            root: PathBuf::from("/tmp/proj"),
            text: "{}".into(),
        }]
    );
    let e = core.dispatch(
        AppAction::ProjectConfigWritten {
            project: pid,
            result: Ok(()),
        },
        Clock::at(2),
    );
    assert_eq!(
        e,
        vec![Effect::ReadProjectConfig {
            project: pid,
            root: PathBuf::from("/tmp/proj"),
        }]
    );
    assert!(core.notices().last().unwrap().text.contains("saved"));
    let e = core.dispatch(
        AppAction::ProjectConfigWritten {
            project: pid,
            result: Err("read-only".into()),
        },
        Clock::at(3),
    );
    assert!(e.is_empty());
    assert!(core.notices().last().unwrap().text.contains("read-only"));
}

#[test]
fn the_config_files_show_list_lands_on_the_project_record() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let mut cfg = ProjectConfig {
        shell: "/bin/zsh".into(),
        show: vec![PathBuf::from("manager")],
        ..ProjectConfig::default()
    };
    let e = core.dispatch(
        AppAction::ProjectConfigRead {
            project: pid,
            result: Ok(Some(cfg.clone())),
        },
        Clock::at(1),
    );
    assert_eq!(saves(&e), 1);
    assert_eq!(
        core.workspace(pid).unwrap().project.shown,
        [PathBuf::from("manager")]
    );
    // The same list again is not a change; an unreadable file keeps it;
    // a removed file clears it.
    let e = core.dispatch(
        AppAction::ProjectConfigRead {
            project: pid,
            result: Ok(Some(cfg.clone())),
        },
        Clock::at(2),
    );
    assert_eq!(saves(&e), 0);
    cfg.show.clear();
    let e = core.dispatch(
        AppAction::ProjectConfigRead {
            project: pid,
            result: Err("unreadable".into()),
        },
        Clock::at(3),
    );
    assert_eq!(saves(&e), 0);
    assert_eq!(core.workspace(pid).unwrap().project.shown.len(), 1);
    let e = core.dispatch(
        AppAction::ProjectConfigRead {
            project: pid,
            result: Ok(None),
        },
        Clock::at(4),
    );
    assert_eq!(saves(&e), 1);
    assert!(core.workspace(pid).unwrap().project.shown.is_empty());
}

/// The reader's success shape for a file with these entries.
#[allow(clippy::unnecessary_wraps)]
fn config(entries: Vec<DefinedEntry>) -> Result<Option<ProjectConfig>, String> {
    Ok(Some(ProjectConfig {
        entries,
        warnings: vec![],
        shell: "/bin/zsh".into(),
        show: vec![],
    }))
}

fn read(
    core: &mut AppCore,
    pid: ProjectId,
    result: Result<Option<ProjectConfig>, String>,
    at: u64,
) -> Vec<Effect> {
    core.dispatch(
        AppAction::ProjectConfigRead {
            project: pid,
            result,
        },
        Clock::at(at),
    )
}

fn defined(core: &AppCore, pid: ProjectId, name: &str) -> SessionRecord {
    core.workspace(pid)
        .unwrap()
        .sessions
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no record {name}"))
        .clone()
}

#[test]
fn project_config_read_adds_pending_records_once() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    let entries = vec![
        entry("lint", SessionKind::Command, "cargo clippy"),
        DefinedEntry {
            cwd: Some("web".into()),
            env: vec!["PORT".into()],
            autostart: true,
            ..entry("web", SessionKind::Service, "npm run dev")
        },
    ];
    let effects = read(&mut core, pid, config(entries.clone()), 1);
    assert_eq!(saves(&effects), 1);
    assert!(spawns(&effects).is_empty(), "listing never runs anything");

    let lint = defined(&core, pid, "lint");
    assert_eq!(lint.kind, SessionKind::Command);
    assert_eq!(lint.cwd, PathBuf::from("/tmp/proj"));
    assert_eq!(
        lint.launch,
        Launch::Command {
            command: "cargo clippy".into(),
            shell: "/bin/zsh".into()
        }
    );
    assert_eq!(lint.approval(), Approval::Pending);
    assert!(!lint.runnable());
    let web = defined(&core, pid, "web");
    assert_eq!(web.cwd, PathBuf::from("/tmp/proj/web"));
    let source = web.source.as_ref().unwrap();
    assert_eq!(source.env, vec!["PORT".to_string()]);
    assert!(source.autostart);
    assert!(!web.effective_autostart(), "not approved, so no autostart");
    assert_eq!(source.hash, entry_hash(&entries[1]));
    let status = core.config_status(pid).unwrap();
    assert!(status.present && status.warnings.is_empty() && status.error.is_none());

    // The same file again changes nothing and saves nothing.
    let ids_before: Vec<_> = core
        .workspace(pid)
        .unwrap()
        .sessions
        .iter()
        .map(|s| s.id)
        .collect();
    let effects = read(&mut core, pid, config(entries), 2);
    assert!(effects.is_empty(), "{effects:?}");
    let ids_after: Vec<_> = core
        .workspace(pid)
        .unwrap()
        .sessions
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(ids_before, ids_after);
}

#[test]
fn approve_and_revoke_save_and_gate_launch() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    read(
        &mut core,
        pid,
        config(vec![entry("lint", SessionKind::Command, "cargo clippy")]),
        1,
    );
    let id = defined(&core, pid, "lint").id;

    // Unapproved: Return and Restart refuse with a notice, no spawn.
    for action in [
        AppAction::ReturnToSession(id),
        AppAction::RestartSession(id),
    ] {
        let effects = core.dispatch(action, Clock::at(2));
        assert!(spawns(&effects).is_empty(), "{effects:?}");
        assert!(
            core.notices()
                .iter()
                .any(|n| n.is_error && n.text.contains("approve"))
        );
        assert!(!core.is_in_flight(id));
    }

    let effects = core.dispatch(AppAction::ApproveDefinition(id), Clock::at(3));
    assert_eq!(saves(&effects), 1);
    let lint = defined(&core, pid, "lint");
    assert_eq!(lint.approval(), Approval::Approved);
    assert!(lint.runnable());

    // Approved: a Return launches it.
    let effects = core.dispatch(AppAction::ReturnToSession(id), Clock::at(4));
    assert_eq!(spawns(&effects).len(), 1);

    let effects = core.dispatch(AppAction::RevokeApproval(id), Clock::at(5));
    assert_eq!(saves(&effects), 1);
    assert_eq!(defined(&core, pid, "lint").approval(), Approval::Pending);
}

#[test]
fn changed_entry_drops_approval_but_keeps_the_record() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    read(
        &mut core,
        pid,
        config(vec![entry("lint", SessionKind::Command, "cargo clippy")]),
        1,
    );
    let id = defined(&core, pid, "lint").id;
    core.dispatch(AppAction::ApproveDefinition(id), Clock::at(2));
    core.dispatch(
        AppAction::HostListed(vec![exited(id, Some(1))]),
        Clock::at(3),
    );
    assert_eq!(defined(&core, pid, "lint").last_exit, Some(1));

    let effects = read(
        &mut core,
        pid,
        config(vec![entry(
            "lint",
            SessionKind::Command,
            "cargo clippy -- -D warnings",
        )]),
        4,
    );
    assert_eq!(saves(&effects), 1);
    let lint = defined(&core, pid, "lint");
    assert_eq!(lint.id, id, "same record");
    assert_eq!(lint.approval(), Approval::Changed);
    assert!(!lint.runnable());
    assert_eq!(lint.last_exit, Some(1), "history kept");
    assert!(
        matches!(&lint.launch, Launch::Command { command, .. } if command.ends_with("warnings"))
    );

    // Reverting the edit restores the approval: it is keyed to content.
    read(
        &mut core,
        pid,
        config(vec![entry("lint", SessionKind::Command, "cargo clippy")]),
        5,
    );
    assert_eq!(defined(&core, pid, "lint").approval(), Approval::Approved);
}

#[test]
fn removed_entry_or_missing_file_orphans_not_deletes() {
    let (mut core, pid, _) = with_records(&[SessionKind::Shell], |_| None);
    read(
        &mut core,
        pid,
        config(vec![
            entry("lint", SessionKind::Command, "x"),
            entry("web", SessionKind::Service, "y"),
        ]),
        1,
    );
    let effects = read(
        &mut core,
        pid,
        config(vec![entry("web", SessionKind::Service, "y")]),
        2,
    );
    assert_eq!(saves(&effects), 1);
    assert_eq!(defined(&core, pid, "lint").approval(), Approval::Orphaned);
    assert_eq!(defined(&core, pid, "web").approval(), Approval::Pending);

    read(&mut core, pid, Ok(None), 3);
    assert_eq!(defined(&core, pid, "web").approval(), Approval::Orphaned);
    assert!(!core.config_status(pid).unwrap().present);
    // The user's own shell record is untouched and still runnable.
    let shell = defined(&core, pid, "s0");
    assert_eq!(shell.approval(), Approval::NotApplicable);
    assert!(shell.runnable());
    assert_eq!(core.workspace(pid).unwrap().sessions.len(), 3);

    // An orphan cannot be approved.
    let id = defined(&core, pid, "web").id;
    let effects = core.dispatch(AppAction::ApproveDefinition(id), Clock::at(4));
    assert!(effects.is_empty());
    assert!(core.notices().iter().any(|n| n.is_error));
}

#[test]
fn autostart_from_the_file_needs_approval_and_a_live_definition() {
    let p = project("p");
    let pid = p.id;
    let mut core = AppCore::new();
    core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces: vec![Workspace::new(p)],
            ..Loaded::default()
        })),
        Clock::at(0),
    );
    let web = DefinedEntry {
        autostart: true,
        ..entry("web", SessionKind::Service, "npm run dev")
    };
    read(&mut core, pid, config(vec![web.clone()]), 1);
    // First host poll is the reconcile: pending entries never start.
    let effects = core.dispatch(AppAction::HostListed(vec![]), Clock::at(2));
    assert!(spawns(&effects).is_empty(), "{effects:?}");

    let id = defined(&core, pid, "web").id;
    core.dispatch(AppAction::ApproveDefinition(id), Clock::at(3));
    assert!(defined(&core, pid, "web").effective_autostart());
    // Approval alone launches nothing; the next reconcile does.
    core.dispatch(
        AppAction::StoreLoaded(Ok(Loaded {
            workspaces: core.workspaces().to_vec(),
            ..Loaded::default()
        })),
        Clock::at(4),
    );
    read(&mut core, pid, config(vec![web]), 5);
    let effects = core.dispatch(AppAction::HostListed(vec![]), Clock::at(6));
    assert_eq!(spawns(&effects).len(), 1);

    // Orphaned: approved once, but gone from the file, so no autostart.
    core.dispatch(AppAction::HostListed(vec![]), Clock::at(7));
    read(&mut core, pid, Ok(None), 8);
    assert!(!defined(&core, pid, "web").effective_autostart());
}

#[test]
fn config_error_is_one_notice_until_it_changes() {
    let (mut core, pid, _) = with_records(&[], |_| None);
    read(
        &mut core,
        pid,
        config(vec![entry("lint", SessionKind::Command, "x")]),
        1,
    );
    core.dispatch(AppAction::DismissNotice, Clock::at(1));
    for at in 2..5 {
        read(&mut core, pid, Err("project.json: bad".into()), at);
    }
    assert_eq!(core.notices().len(), 1);
    assert!(core.notices()[0].text.contains("project.json: bad"));
    // The records from the last good read stay as they were.
    assert_eq!(defined(&core, pid, "lint").approval(), Approval::Pending);
    let status = core.config_status(pid).unwrap();
    assert_eq!(status.error.as_deref(), Some("project.json: bad"));
    read(&mut core, pid, Err("project.json: worse".into()), 5);
    assert_eq!(core.notices().len(), 2);
}

#[test]
fn entry_hash_is_stable_and_order_sensitive() {
    let e = DefinedEntry {
        cwd: Some("web".into()),
        env: vec!["A".into(), "B".into()],
        ..entry("web", SessionKind::Service, "npm run dev")
    };
    let h = entry_hash(&e);
    assert_eq!(h.len(), 64);
    assert_eq!(h, entry_hash(&e.clone()));
    // Pinned: a change here would silently drop every saved approval.
    assert_eq!(
        h,
        "8bb9356dd9ae7d4f35d7078088e284357a0e308721da3e0b3e09e518dd44b436"
    );
    let swapped = DefinedEntry {
        env: vec!["B".into(), "A".into()],
        ..e.clone()
    };
    assert_ne!(h, entry_hash(&swapped));
    let auto = DefinedEntry {
        autostart: true,
        ..e.clone()
    };
    assert_ne!(h, entry_hash(&auto));
    let kind = DefinedEntry {
        kind: SessionKind::Command,
        ..e
    };
    assert_ne!(h, entry_hash(&kind));
}

#[test]
fn set_side_tab_saves_settings() {
    let mut core = AppCore::new();
    let effects = core.dispatch(AppAction::SetSideTab(SideTab::Run), Clock::at(1));
    assert_eq!(core.settings().side_tab, SideTab::Run);
    assert!(matches!(effects[..], [Effect::SaveSettings(_)]));
}

#[test]
fn working_sets_are_made_and_take_cards_once() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell, SessionKind::Command], |_| None);
    assert!(core.working_sets().is_empty());
    let shell = PinTarget::Session(ids[0]);
    // A new set with a card is shown at once and saved.
    let e = core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(shell.clone()),
            columns: 24,
        },
        Clock::at(1),
    );
    let first = core.working_sets()[0].id;
    assert_eq!(core.view(), View::WorkingSet(first));
    assert_eq!(core.working_sets()[0].name, "Working Set");
    assert_eq!(core.sets_holding(&shell), vec![first]);
    assert!(
        e.iter()
            .any(|e| matches!(e, Effect::SaveViews(v) if v.sets.len() == 1)),
        "{e:?}"
    );
    // Adding to a set: once, in the first free spot; twice is once.
    let command = PinTarget::Session(ids[1]);
    core.dispatch(
        AppAction::AddToWorkingSet {
            set: first,
            target: command.clone(),
            columns: 24,
        },
        Clock::at(2),
    );
    let e = core.dispatch(
        AppAction::AddToWorkingSet {
            set: first,
            target: command.clone(),
            columns: 24,
        },
        Clock::at(3),
    );
    assert!(e.is_empty(), "{e:?}");
    let rects: Vec<GridRect> = core
        .working_set(first)
        .unwrap()
        .items
        .iter()
        .map(|i| i.rect)
        .collect();
    assert_eq!(
        rects[0],
        GridRect {
            x: 0,
            y: 0,
            w: 10,
            h: 8
        }
    );
    assert_eq!(
        rects[1],
        GridRect {
            x: 10,
            y: 0,
            w: 10,
            h: 7
        }
    );
    // A target that does not exist is not added; a file needs its project.
    let e = core.dispatch(
        AppAction::AddToWorkingSet {
            set: first,
            target: PinTarget::Session(RecordId::new()),
            columns: 24,
        },
        Clock::at(11),
    );
    assert!(e.is_empty());
    core.dispatch(
        AppAction::AddToWorkingSet {
            set: first,
            target: PinTarget::File(pid, "README.md".into()),
            columns: 24,
        },
        Clock::at(12),
    );
    assert_eq!(core.working_set(first).unwrap().items.len(), 3);
}

#[test]
fn working_sets_are_named_cloned_renamed_and_deleted() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell, SessionKind::Command], |_| None);
    let shell = PinTarget::Session(ids[0]);
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(shell.clone()),
            columns: 24,
        },
        Clock::at(1),
    );
    let first = core.working_sets()[0].id;
    core.dispatch(
        AppAction::AddToWorkingSet {
            set: first,
            target: PinTarget::Session(ids[1]),
            columns: 24,
        },
        Clock::at(2),
    );
    // A second, named set; a target can sit on both.
    core.dispatch(
        AppAction::NewWorkingSet {
            name: Some("  Release  ".into()),
            clone_of: None,
            with: None,
            columns: 24,
        },
        Clock::at(4),
    );
    let second = core.working_sets()[1].id;
    assert_eq!(core.working_sets()[1].name, "Release");
    assert_eq!(core.view(), View::WorkingSet(second));
    core.dispatch(
        AppAction::AddToWorkingSet {
            set: second,
            target: shell.clone(),
            columns: 24,
        },
        Clock::at(5),
    );
    assert_eq!(core.sets_holding(&shell), vec![first, second]);
    // A clone copies the cards and takes the name with "copy".
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: Some(first),
            with: None,
            columns: 24,
        },
        Clock::at(6),
    );
    let third = core.working_sets()[2].id;
    assert_eq!(core.working_sets()[2].name, "Working Set copy");
    assert_eq!(core.working_set(third).unwrap().items.len(), 2);
    assert_ne!(third, first);
    // Rename trims and refuses blank; delete drops the set and its view.
    core.dispatch(
        AppAction::RenameWorkingSet {
            set: third,
            name: " Hotfix ".into(),
        },
        Clock::at(7),
    );
    assert_eq!(core.working_set(third).unwrap().name, "Hotfix");
    let e = core.dispatch(
        AppAction::RenameWorkingSet {
            set: third,
            name: "  ".into(),
        },
        Clock::at(8),
    );
    assert!(e.is_empty());
    assert_eq!(core.view(), View::WorkingSet(third));
    let e = core.dispatch(AppAction::DeleteWorkingSet(third), Clock::at(9));
    assert!(matches!(e[0], Effect::SaveViews(_)));
    assert!(core.working_set(third).is_none());
    assert_eq!(
        core.view(),
        View::WorkingSet(second),
        "back to the one before"
    );
    // Removing from one set leaves the other.
    core.dispatch(
        AppAction::RemoveFromWorkingSet {
            set: first,
            target: shell.clone(),
        },
        Clock::at(10),
    );
    assert_eq!(core.sets_holding(&shell), vec![second]);
}

#[test]
fn working_set_places_a_card_only_where_it_fits() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell], |_| None);
    let file = PinTarget::File(pid, "README.md".into());
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::Session(ids[0])),
            columns: 24,
        },
        Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    core.dispatch(
        AppAction::AddToWorkingSet {
            set,
            target: file.clone(),
            columns: 24,
        },
        Clock::at(1),
    );
    assert_eq!(
        core.working_set(set).unwrap().items[1].rect,
        GridRect {
            x: 10,
            y: 0,
            w: 10,
            h: 10
        }
    );
    // A move onto another card is refused; a move into free space is kept.
    let e = core.dispatch(
        AppAction::PlacePin {
            set,
            target: file.clone(),
            rect: GridRect {
                x: 5,
                y: 2,
                w: 10,
                h: 10,
            },
        },
        Clock::at(5),
    );
    assert!(e.is_empty(), "{e:?}");
    let e = core.dispatch(
        AppAction::PlacePin {
            set,
            target: file.clone(),
            rect: GridRect {
                x: 17,
                y: 0,
                w: 1,
                h: 1,
            },
        },
        Clock::at(6),
    );
    assert_eq!(e.len(), 1);
    assert_eq!(
        core.working_set(set).unwrap().items[1].rect,
        GridRect {
            x: 17,
            y: 0,
            w: 3,
            h: 2
        },
        "clamped to the minimum"
    );
}

#[test]
fn working_set_drops_cards_whose_session_or_project_is_gone() {
    let (mut core, pid, ids) = with_records(&[SessionKind::Shell], |_| None);
    let shell = PinTarget::Session(ids[0]);
    let file = PinTarget::File(pid, "a.md".into());
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(shell.clone()),
            columns: 24,
        },
        Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    core.dispatch(
        AppAction::AddToWorkingSet {
            set,
            target: file.clone(),
            columns: 24,
        },
        Clock::at(1),
    );
    let e = core.dispatch(AppAction::RemoveSession(ids[0]), Clock::at(2));
    assert!(
        e.iter()
            .any(|e| matches!(e, Effect::SaveViews(v) if v.sets[0].items.len() == 1)),
        "{e:?}"
    );
    assert!(core.sets_holding(&shell).is_empty());
    assert_eq!(core.sets_holding(&file), vec![set]);
    core.dispatch(AppAction::RemoveProject(pid), Clock::at(3));
    assert!(core.working_set(set).unwrap().items.is_empty());
}

#[test]
fn working_set_loads_and_is_pruned_and_the_view_is_restored() {
    let p = project("p");
    let mut w = Workspace::new(p.clone());
    let r = record(p.id, SessionKind::Shell, 0);
    let id = r.id;
    w.sessions.push(r);
    let mut views = Views::default();
    let set = crate::core::SetId::new();
    views.sets.push(crate::core::WorkingSet {
        id: set,
        name: "Working Set".into(),
        space: SpaceId::DEFAULT,
        items: vec![
            crate::core::PinnedItem {
                target: PinTarget::Session(id),
                rect: GridRect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 8,
                },
            },
            crate::core::PinnedItem {
                target: PinTarget::Session(RecordId::new()),
                rect: GridRect {
                    x: 10,
                    y: 0,
                    w: 10,
                    h: 8,
                },
            },
        ],
        op: None,
        rule: None,
        dismissed: Vec::new(),
        running_only: false,
        card_scale: crate::core::WorkingSet::default_card_scale(),
        active_document: None,
        ..crate::core::WorkingSet::default()
    });
    let load = |last_view: SavedView| {
        let mut core = AppCore::new();
        let effects = core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                workspaces: vec![w.clone()],
                settings: Settings {
                    last_view,
                    ..Settings::default()
                },
                views: views.clone(),
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        (core, effects)
    };
    let (core, effects) = load(SavedView::Set(set));
    assert_eq!(core.view(), View::WorkingSet(set));
    assert_eq!(
        core.working_set(set).unwrap().items.len(),
        1,
        "the stale card is dropped"
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SaveViews(v) if v.sets[0].items.len() == 1)),
        "{effects:?}"
    );
    assert!(!effects.iter().any(|e| matches!(e, Effect::Spawn { .. })));
    // The old unit variant means the first set; a gone set means the switchboard.
    let (core, _) = load(SavedView::WorkingSet);
    assert_eq!(core.view(), View::WorkingSet(set));
    let (core, _) = load(SavedView::Set(crate::core::SetId::new()));
    assert_eq!(core.view(), View::Switchboard);
}

// --- workflows: the plan review loop

mod workflow {
    use super::*;
    use crate::core::action::Out;
    use crate::core::model::{
        Ask, AskKind, BUILTIN_WORKFLOW, HandoffMode, RunState, Verdict, WorkflowDefinition,
        WorkflowId,
    };
    use crate::core::round_paths;
    use crate::core::workflow::{LOST_PROMPT_AFTER, SETTLE_PROBES, STOP_GRACE, round_status};
    use crate::ports::round_files::{FileStamp, Probed};

    const PLAN: &str = "/tmp/proj/docs/plan.md";

    #[allow(clippy::unnecessary_wraps)] // the shape `found` takes
    fn probed(first_line: &str, version: u64) -> Option<Probed> {
        Some(Probed {
            stamp: FileStamp {
                modified: std::time::UNIX_EPOCH + Duration::from_secs(version),
                len: version,
            },
            first_line: first_line.into(),
            notes_not_done: false,
        })
    }

    fn run_of(core: &AppCore) -> &crate::core::WorkflowRun {
        core.workflows().next().expect("a run")
    }

    fn spawn_argv(effects: &[Effect]) -> Vec<String> {
        effects
            .iter()
            .find_map(|e| match e {
                Effect::Spawn { spec, .. } => spec.command.clone(),
                _ => None,
            })
            .expect("a spawn")
    }

    fn sent(effects: &[Effect]) -> Vec<(HostId, String)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::SendInput { host, text } => Some((host.clone(), text.clone())),
                _ => None,
            })
            .collect()
    }

    /// Settle the awaited file with `first_line`; returns the effects of
    /// the probe that settled it.
    fn settle(core: &mut AppCore, run: WorkflowId, first_line: &str, at: u64) -> Vec<Effect> {
        settle_notes(core, run, first_line, false, at)
    }

    /// `settle`, the file's owner's-notes section reporting a point
    /// `not done` when `not_done`.
    fn settle_notes(
        core: &mut AppCore,
        run: WorkflowId,
        first_line: &str,
        not_done: bool,
        at: u64,
    ) -> Vec<Effect> {
        let path = core.workflow(run).unwrap().awaited_file().unwrap().clone();
        let mut last = Vec::new();
        for i in 0..SETTLE_PROBES {
            let found = probed(first_line, 7).map(|p| Probed {
                notes_not_done: not_done,
                ..p
            });
            last = core.dispatch(
                AppAction::RoundFileProbed {
                    run,
                    path: path.clone(),
                    found,
                },
                Clock::at(at + u64::from(i)),
            );
        }
        last
    }

    /// What Dispatch appends to the reviewer's prompts; the braces must
    /// reach the reviewer as typed.
    fn notes() -> crate::core::OwnerNotes {
        crate::core::OwnerNotes {
            first: "FIRST NOTES {plan}".into(),
            round: "ROUND NOTES {plan}".into(),
        }
    }

    /// A run started over the control port with `owner_notes` and
    /// `owner_round`, the round cap 2; nothing launched or cloned yet.
    fn start_with(
        owner_notes: Option<crate::core::OwnerNotes>,
        owner_round: Option<&str>,
    ) -> (AppCore, WorkflowId, RecordId) {
        let (mut core, source) = resumable_agent();
        core.dispatch(AppAction::SetWorkflowRoundCap(2), Clock::at(1));
        core.dispatch(
            AppAction::Control {
                op: "run".into(),
                action: crate::core::ControlAction::StartWorkflow {
                    source,
                    plan: PLAN.into(),
                    definition: BUILTIN_WORKFLOW.into(),
                    reviewer_cwd: None,
                    reviewer_args: Vec::new(),
                    owner_round: owner_round.map(str::to_owned),
                    dispatch_role: None,
                    owner_notes,
                },
            },
            Clock::at(100),
        );
        let (run, reviewer) = (run_of(&core).id, run_of(&core).reviewer);
        (core, run, reviewer)
    }

    fn first_prompt_of(core: &AppCore, id: RecordId) -> String {
        core.first_prompts
            .iter()
            .find(|(r, _)| *r == id)
            .map_or_else(
                || panic!("no first prompt: {:?}", core.first_prompts),
                |(_, p)| p.clone(),
            )
    }

    /// A run past its start: the reviewer spawned (so its pane counts as
    /// running), the planner cloned, the first feedback awaited.
    fn started() -> (AppCore, WorkflowId, RecordId, RecordId, RecordId) {
        let (mut core, source) = resumable_agent();
        let effects = core.dispatch(
            AppAction::StartWorkflow {
                source,
                plan: PLAN.into(),
                definition: BUILTIN_WORKFLOW.into(),
            },
            Clock::at(100),
        );
        let run = run_of(&core).id;
        let reviewer = run_of(&core).reviewer;
        assert!(matches!(
            effects.iter().find(|e| matches!(e, Effect::PrepareLaunch { .. })),
            Some(Effect::PrepareLaunch { id, kind: AgentKind::Codex, .. }) if *id == reviewer
        ));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CloneAllTranscript { run: r, .. } if *r == run))
        );
        let effects = core.dispatch(
            AppAction::LaunchPrepared {
                id: reviewer,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["codex".into()],
                    env: vec![],
                    resume: None,
                }),
            },
            Clock::at(110),
        );
        let argv = spawn_argv(&effects);
        assert_eq!(argv[0], "codex");
        assert!(
            argv[1].contains("/tmp/proj/docs/plan.feedback-1.md"),
            "{argv:?}"
        );
        assert!(argv[1].contains("No further feedback."), "{argv:?}");
        core.dispatch(
            AppAction::Spawned {
                id: reviewer,
                result: Ok(()),
            },
            Clock::at(120),
        );
        // Codex ids are discovered after the spawn; until then the
        // reviewer is in flight.
        core.dispatch(
            AppAction::Discovered {
                id: reviewer,
                result: Ok(Some(ResumeHandle::Codex {
                    rollout_id: "r-1".into(),
                    transcript: None,
                })),
            },
            Clock::at(125),
        );
        core.dispatch(
            AppAction::WorkflowCloned {
                run,
                result: Ok(claude_handle()),
            },
            Clock::at(130),
        );
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingFeedback);
        let planner = r.planner.expect("planner");
        assert!(core.session(planner).unwrap().resume.is_some());
        assert_eq!(core.view(), View::Workflow(run));
        (core, run, source, reviewer, planner)
    }

    /// A planner is no Dispatch stage: it is granted nothing, whatever
    /// its source holds, and gets its own token at its own launch.
    #[test]
    fn the_planner_clone_has_no_sets_and_no_token() {
        let (mut core, source) = resumable_agent();
        core.edit_session(source, &mut Out::default(), |s| {
            s.env_sets = vec!["dev".into()];
            s.token_hash = Some("h".into());
            s.replaced = vec![Uuid::new_v4()];
        });
        core.dispatch(
            AppAction::StartWorkflow {
                source,
                plan: PLAN.into(),
                definition: BUILTIN_WORKFLOW.into(),
            },
            Clock::at(100),
        );
        let run = run_of(&core).id;
        core.dispatch(
            AppAction::WorkflowCloned {
                run,
                result: Ok(claude_handle()),
            },
            Clock::at(130),
        );
        let planner = core.session(run_of(&core).planner.unwrap()).unwrap();
        assert!(planner.env_sets.is_empty());
        assert_eq!(planner.token_hash, None);
        assert!(planner.replaced.is_empty());
    }

    /// A Dispatch run's planner may copy a held session, and is not it: no
    /// Remote Control name. An owner's run copies the launch whole.
    #[test]
    fn a_dispatch_runs_planner_drops_remote_control_and_an_owners_keeps_it() {
        let launch = |flags: &[&str]| Launch::Argv(flags.iter().map(|f| (*f).into()).collect());
        let whole = ["--remote-control=Held one", "--model", "haiku"];
        for (role, want) in [
            (Some(DispatchRole::Unattended), &whole[1..]),
            (None, &whole[..]),
        ] {
            let (mut core, source) = resumable_agent();
            core.edit_session(source, &mut Out::default(), |s| s.launch = launch(&whole));
            core.dispatch(
                AppAction::Control {
                    op: "w1".into(),
                    action: crate::core::ControlAction::StartWorkflow {
                        source,
                        plan: PLAN.into(),
                        definition: BUILTIN_WORKFLOW.into(),
                        reviewer_cwd: None,
                        reviewer_args: Vec::new(),
                        owner_round: None,
                        dispatch_role: role,
                        owner_notes: None,
                    },
                },
                Clock::at(100),
            );
            let run = run_of(&core).id;
            core.dispatch(
                AppAction::WorkflowCloned {
                    run,
                    result: Ok(claude_handle()),
                },
                Clock::at(130),
            );
            let planner = core.session(run_of(&core).planner.unwrap()).unwrap();
            assert_eq!(planner.launch, launch(want), "{role:?}");
        }
    }

    #[test]
    fn start_needs_a_clonable_planner_and_an_absolute_plan() {
        let (mut core, _, ids) = with_records(&[codex()], |_| None);
        core.dispatch(
            AppAction::StartWorkflow {
                source: ids[0],
                plan: PLAN.into(),
                definition: BUILTIN_WORKFLOW.into(),
            },
            Clock::at(1),
        );
        assert_eq!(core.workflows().count(), 0);
        assert!(core.notices().iter().any(|n| n.is_error));
        let (mut core, source) = resumable_agent();
        core.dispatch(
            AppAction::StartWorkflow {
                source,
                plan: "docs/plan.md".into(),
                definition: BUILTIN_WORKFLOW.into(),
            },
            Clock::at(1),
        );
        assert_eq!(core.workflows().count(), 0);
    }

    #[test]
    fn the_run_probes_once_a_tick_and_ignores_the_missing_file() {
        let (mut core, run, ..) = started();
        let (feedback, _) = round_paths(std::path::Path::new(PLAN), 1);
        let effects = core.dispatch(AppAction::Tick, Clock::at(200));
        assert_eq!(
            effects,
            vec![Effect::ProbeRoundFile {
                run,
                path: feedback.clone()
            }]
        );
        core.dispatch(
            AppAction::RoundFileProbed {
                run,
                path: feedback,
                found: None,
            },
            Clock::at(201),
        );
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
    }

    #[test]
    fn feedback_settles_after_unchanged_probes_and_the_planner_is_resumed_with_the_prompt() {
        let (mut core, run, _, _, planner) = started();
        let (feedback, response) = round_paths(std::path::Path::new(PLAN), 1);
        // A file still being written does not count.
        for v in 0..2 {
            core.dispatch(
                AppAction::RoundFileProbed {
                    run,
                    path: feedback.clone(),
                    found: probed("- item", v),
                },
                Clock::at(300 + v),
            );
        }
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        let effects = settle(&mut core, run, "- item", 400);
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingResponse);
        assert_eq!(r.rounds[0].verdict, Some(Verdict::Changes));
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::SnapshotRound { n: 1, files, note: None, .. } if files.len() == 3
        )));
        // The planner is cold, so the prompt rides on its resume.
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckTranscript { id, .. } if *id == planner))
        );
        core.dispatch(
            AppAction::TranscriptChecked {
                id: planner,
                exists: true,
            },
            Clock::at(410),
        );
        let effects = core.dispatch(
            AppAction::LaunchPrepared {
                id: planner,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["claude".into(), "--resume".into(), "x".into()],
                    env: vec![],
                    resume: Some(claude_handle()),
                }),
            },
            Clock::at(420),
        );
        let argv = spawn_argv(&effects);
        assert_eq!(argv.len(), 5);
        assert_eq!(argv[3], "--", "the prompt is closed off from the flags");
        assert!(argv[4].contains(&feedback.display().to_string()));
        assert!(argv[4].contains(&response.display().to_string()));
        assert!(argv[4].contains("Never mention the reviewer"));
    }

    #[test]
    fn a_response_opens_the_next_round_for_the_running_reviewer() {
        let (mut core, run, _, reviewer, _) = started();
        settle(&mut core, run, "- item", 400);
        let effects = settle(&mut core, run, "accepted", 500);
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingFeedback);
        assert_eq!(r.rounds.len(), 2);
        assert!(r.rounds[0].responded);
        let sent = sent(&effects);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, HostId(reviewer.host_name()));
        assert!(sent[0].1.contains("plan.response-1.md"), "{}", sent[0].1);
        assert!(sent[0].1.contains("plan.feedback-2.md"), "{}", sent[0].1);
    }

    #[test]
    fn the_no_feedback_line_converges_the_run() {
        let (mut core, run, ..) = started();
        let effects = settle(&mut core, run, "  No further feedback.  ", 400);
        let r = run_of(&core);
        assert_eq!(r.state, RunState::Converged);
        assert_eq!(r.rounds[0].verdict, Some(Verdict::Nothing));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::SnapshotRound { .. }))
        );
        assert!(sent(&effects).is_empty());
        core.dispatch(
            AppAction::RoundSnapshotted {
                run,
                n: 1,
                result: Ok(()),
            },
            Clock::at(401),
        );
        assert!(run_of(&core).rounds[0].snapshot);
    }

    /// The owner's notes follow every reviewer prompt, `first` after
    /// the first-round template and `round` after the others; a round
    /// that opens with the no-feedback line but reports a note `not
    /// done` goes to the planner, who is told why, up to the cap.
    #[test]
    fn the_owners_notes_follow_the_reviewer_and_a_note_not_done_holds_the_round() {
        let (mut core, run, reviewer) = start_with(Some(notes()), None);
        assert_eq!(run_of(&core).definition, BUILTIN_WORKFLOW);
        assert_eq!(run_of(&core).owner_notes, Some(notes()));
        let first = first_prompt_of(&core, reviewer);
        assert!(first.starts_with("Review the plan at"), "{first}");
        assert!(first.ends_with("\n\nFIRST NOTES {plan}"), "{first}");
        launch_agent(&mut core, reviewer, None);
        core.dispatch(
            AppAction::WorkflowCloned {
                run,
                result: Ok(claude_handle()),
            },
            Clock::at(130),
        );
        let planner = run_of(&core).planner.unwrap();
        settle_notes(&mut core, run, "No further feedback.", true, 400);
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingResponse);
        assert_eq!(r.rounds[0].verdict, Some(Verdict::Changes));
        let asked = first_prompt_of(&core, planner);
        assert!(
            asked.ends_with("Any point marked `not done` under `## Owner's notes` in that file is one to answer, whatever its first line says."),
            "{asked}"
        );
        let effects = settle(&mut core, run, "answered", 500);
        let sent_now = sent(&effects);
        assert_eq!(sent_now.len(), 1);
        assert!(
            sent_now[0].1.contains("plan.feedback-2.md"),
            "{}",
            sent_now[0].1
        );
        assert!(
            sent_now[0].1.ends_with("\n\nROUND NOTES {plan}"),
            "{}",
            sent_now[0].1
        );
        // Held at the cap, the run ends there and asks nothing more.
        settle_notes(&mut core, run, "No further feedback.", true, 600);
        assert_eq!(run_of(&core).state, RunState::AwaitingResponse);
        settle(&mut core, run, "answered", 700);
        assert_eq!(run_of(&core).state, RunState::AtCap);
        // A round with every note done converges as before.
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(800));
        assert!(sent(&effects)[0].1.ends_with("ROUND NOTES {plan}"));
        settle_notes(&mut core, run, "No further feedback.", false, 900);
        assert_eq!(run_of(&core).state, RunState::Converged);
    }

    /// Without the notes a `not done` is nobody's business: the first
    /// line alone is the verdict, and the prompts carry nothing extra.
    #[test]
    fn a_run_without_notes_is_judged_on_its_first_line_alone() {
        let (mut core, run, reviewer) = start_with(None, None);
        let first = first_prompt_of(&core, reviewer);
        assert!(!first.contains("NOTES"), "{first}");
        launch_agent(&mut core, reviewer, None);
        core.dispatch(
            AppAction::WorkflowCloned {
                run,
                result: Ok(claude_handle()),
            },
            Clock::at(130),
        );
        settle_notes(&mut core, run, "No further feedback.", true, 400);
        assert_eq!(run_of(&core).state, RunState::Converged);
        assert_eq!(run_of(&core).owner_notes, None);
    }

    /// A run opened by the owner's round gives the reviewer the
    /// first-round notes with its first prompt, at round 2.
    #[test]
    fn a_run_opened_by_the_owners_round_gives_the_first_notes_at_the_reviewers_first_prompt() {
        let (mut core, run, reviewer) = start_with(Some(notes()), Some("Step 3 deletes data."));
        assert!(!core.first_prompts.iter().any(|(id, _)| *id == reviewer));
        launch_agent(&mut core, reviewer, None);
        core.dispatch(
            AppAction::WorkflowCloned {
                run,
                result: Ok(claude_handle()),
            },
            Clock::at(130),
        );
        let planner = run_of(&core).planner.unwrap();
        let asked = first_prompt_of(&core, planner);
        assert!(!asked.contains("not done"), "the owner's round: {asked}");
        let effects = settle(&mut core, run, "ok", 200);
        let sent_now = sent(&effects);
        assert_eq!(sent_now.len(), 1);
        assert!(sent_now[0].1.starts_with("Review the plan at"));
        assert!(sent_now[0].1.contains("plan.feedback-2.md"));
        assert!(
            sent_now[0].1.ends_with("FIRST NOTES {plan}"),
            "{}",
            sent_now[0].1
        );
    }

    /// A continue that prompts the reviewer again carries the notes.
    #[test]
    fn continue_carries_the_owners_notes() {
        let (mut core, run, reviewer) = start_with(Some(notes()), None);
        core.dispatch(
            AppAction::WorkflowCloned {
                run,
                result: Ok(claude_handle()),
            },
            Clock::at(130),
        );
        core.dispatch(AppAction::PauseWorkflow(run), Clock::at(140));
        core.first_prompts.clear();
        core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(150));
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        let again = first_prompt_of(&core, reviewer);
        assert!(again.ends_with("FIRST NOTES {plan}"), "{again}");
    }

    #[test]
    fn the_cap_stops_the_loop_and_continue_runs_one_more_round() {
        let (mut core, source) = resumable_agent();
        core.dispatch(AppAction::SetWorkflowRoundCap(1), Clock::at(1));
        assert_eq!(core.settings().workflow_round_cap, 1);
        core.dispatch(
            AppAction::StartWorkflow {
                source,
                plan: PLAN.into(),
                definition: BUILTIN_WORKFLOW.into(),
            },
            Clock::at(100),
        );
        let run = run_of(&core).id;
        let reviewer = run_of(&core).reviewer;
        launch_agent(&mut core, reviewer, None);
        core.dispatch(
            AppAction::WorkflowCloned {
                run,
                result: Ok(claude_handle()),
            },
            Clock::at(130),
        );
        settle(&mut core, run, "- item", 400);
        settle(&mut core, run, "accepted", 500);
        assert_eq!(run_of(&core).state, RunState::AtCap);
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(600));
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingFeedback);
        assert_eq!((r.rounds.len(), r.cap), (2, 2));
        assert_eq!(sent(&effects).len(), 1);
    }

    #[test]
    fn a_quiet_agent_stalls_the_run_once_and_the_mark_lifts_when_it_moves() {
        let (mut core, run, _, reviewer, _) = started();
        let quiet_since = |secs: u64| HostStatus {
            last_activity: Some(Clock::at(secs * 1000).wall),
            ..running(reviewer)
        };
        // Quiet for a minute: still working as far as anyone can tell.
        core.dispatch(
            AppAction::HostListed(vec![quiet_since(140)]),
            Clock::at(200_000),
        );
        core.dispatch(AppAction::Tick, Clock::at(200_000));
        assert!(!core.stalled(run));
        assert!(core.notice().is_none());
        // Past the stall threshold: noticed once, the agent reads as
        // waiting on the user.
        core.dispatch(AppAction::Tick, Clock::at(261_000));
        assert!(core.stalled(run));
        let text = core.notice().expect("a notice").text.clone();
        assert!(
            text.contains("plan review") && text.contains("2 min"),
            "{text}"
        );
        assert_eq!(core.card_state(reviewer), CardState::WaitingOnYou);
        core.dispatch(AppAction::DismissNotice, Clock::at(262_000));
        core.dispatch(AppAction::Tick, Clock::at(263_000));
        assert!(core.notice().is_none(), "said once");
        // Output again: the mark lifts, and a later stall is noticed anew.
        core.dispatch(
            AppAction::HostListed(vec![quiet_since(262)]),
            Clock::at(264_000),
        );
        core.dispatch(AppAction::Tick, Clock::at(264_000));
        assert!(!core.stalled(run));
        assert_eq!(core.card_state(reviewer), CardState::Working);
        core.dispatch(AppAction::Tick, Clock::at(400_000));
        assert!(core.stalled(run));
        assert!(core.notice().is_some());
    }

    #[test]
    fn an_exited_agent_fails_the_run_and_continue_relaunches_it() {
        let (mut core, run, _, reviewer, _) = started();
        core.dispatch(
            AppAction::HostListed(vec![exited(reviewer, Some(1))]),
            Clock::at(200),
        );
        let effects = core.dispatch(AppAction::Tick, Clock::at(201));
        assert!(matches!(run_of(&core).state, RunState::Failed(ref why) if why.contains("exited")));
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::ProbeRoundFile { .. }))
        );
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(300));
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        // The dead pane is cleared and the reviewer resumed, with the
        // first prompt on its command line again.
        assert!(effects.iter().any(|e| matches!(e, Effect::Kill(_))));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckTranscript { id, .. } if *id == reviewer))
        );
        core.dispatch(
            AppAction::TranscriptChecked {
                id: reviewer,
                exists: true,
            },
            Clock::at(310),
        );
        let effects = core.dispatch(
            AppAction::LaunchPrepared {
                id: reviewer,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["codex".into(), "resume".into(), "r-1".into()],
                    env: vec![],
                    resume: None,
                }),
            },
            Clock::at(320),
        );
        let argv = spawn_argv(&effects);
        assert_eq!(argv.len(), 4);
        assert!(argv[3].contains("plan.feedback-1.md"), "{argv:?}");
    }

    /// A hook event for `id`, at `at_ms` on both clocks.
    fn hook(core: &mut AppCore, id: RecordId, kind: EventKind, at_ms: u64) {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(kind, at_ms)
            }]),
            Clock::at(at_ms),
        );
    }

    fn stop(core: &mut AppCore, id: RecordId, at_ms: u64) {
        hook(
            core,
            id,
            EventKind::Stopped {
                last_message: None,
                pending: None,
            },
            at_ms,
        );
    }

    /// A probe that finds the awaited file missing.
    fn missing(core: &mut AppCore, run: WorkflowId, at_ms: u64) -> Vec<Effect> {
        let path = core.workflow(run).unwrap().awaited_file().unwrap().clone();
        core.dispatch(
            AppAction::RoundFileProbed {
                run,
                path,
                found: None,
            },
            Clock::at(at_ms),
        )
    }

    /// Milliseconds after the stop at `stop_ms` when the grace is over.
    fn past_grace(stop_ms: u64) -> u64 {
        stop_ms + u64::try_from(STOP_GRACE.as_millis()).unwrap()
    }

    #[test]
    fn a_reviewer_that_stops_without_its_file_fails_the_run_after_the_grace() {
        let (mut core, run, _, reviewer, _) = started();
        assert_eq!(
            run_of(&core).rounds[0].feedback_asked,
            Some(Clock::at(100).wall)
        );
        stop(&mut core, reviewer, 5_000);
        missing(&mut core, run, past_grace(5_000) - 1_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "in grace");
        let effects = missing(&mut core, run, past_grace(5_000));
        assert!(
            matches!(&run_of(&core).state, RunState::Failed(why)
                if why.contains("stopped without writing") && why.ends_with("plan.feedback-1.md")),
            "{:?}",
            run_of(&core).state
        );
        assert!(saves(&effects) > 0);
        let view = core.run_view(run).unwrap();
        assert!(matches!(
            view.state,
            switchboard_control::RunState::Paused { failed: true, .. }
        ));
    }

    fn stop_listing(core: &mut AppCore, id: RecordId, at_ms: u64, pending: StopPending) {
        hook(
            core,
            id,
            EventKind::Stopped {
                last_message: None,
                pending: Some(pending),
            },
            at_ms,
        );
    }

    fn wakeup(fire_ms: u64) -> StopPending {
        StopPending {
            tasks: vec![],
            wakeups: vec![super::wakeup_at(fire_ms)],
        }
    }

    #[test]
    fn a_reviewer_holding_on_a_wakeup_fails_only_after_it_has_passed() {
        let (mut core, run, _, reviewer, _) = started();
        stop_listing(&mut core, reviewer, 5_000, wakeup(95_000));
        missing(&mut core, run, past_grace(5_000));
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "held");
        missing(&mut core, run, past_grace(95_000) - 1_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "held");
        missing(&mut core, run, past_grace(95_000));
        assert!(
            matches!(&run_of(&core).state, RunState::Failed(why) if why.contains("stopped without writing")),
            "{:?}",
            run_of(&core).state
        );
    }

    #[test]
    fn a_held_stop_whose_pane_is_gone_fails_after_the_grace() {
        let (mut core, run, _, reviewer, _) = started();
        stop_listing(
            &mut core,
            reviewer,
            5_000,
            StopPending {
                tasks: vec!["shell".into()],
                wakeups: vec![],
            },
        );
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(6_000));
        assert!(!core.is_running(reviewer));
        missing(&mut core, run, past_grace(5_000));
        assert!(matches!(run_of(&core).state, RunState::Failed(_)));
    }

    #[test]
    fn a_held_agent_gone_quiet_is_not_stalled_until_the_hold_ends() {
        let (mut core, run, _, reviewer, _) = started();
        stop_listing(&mut core, reviewer, 5_000, wakeup(600_000));
        core.dispatch(
            AppAction::HostListed(vec![HostStatus {
                last_activity: Some(Clock::at(5_000).wall),
                ..running(reviewer)
            }]),
            Clock::at(6_000),
        );
        core.dispatch(AppAction::Tick, Clock::at(300_000));
        assert!(!core.stalled(run));
        assert!(core.notice().is_none());
        assert_eq!(core.card_state(reviewer), CardState::Idle);
        assert!(core.stalled_agents().next().is_none());
        // Once the wakeup and its grace are past, the stall check runs.
        core.dispatch(AppAction::Tick, Clock::at(past_grace(600_000)));
        assert!(core.stalled(run));
        assert!(core.notice().is_some());
        assert_eq!(core.card_state(reviewer), CardState::WaitingOnYou);
    }

    #[test]
    fn a_hold_that_starts_lifts_a_stall_mark() {
        let (mut core, run, _, reviewer, _) = started();
        core.dispatch(
            AppAction::HostListed(vec![HostStatus {
                last_activity: Some(Clock::at(5_000).wall),
                ..running(reviewer)
            }]),
            Clock::at(6_000),
        );
        core.dispatch(AppAction::Tick, Clock::at(200_000));
        assert!(core.stalled(run));
        stop_listing(&mut core, reviewer, 201_000, wakeup(400_000));
        core.dispatch(AppAction::Tick, Clock::at(202_000));
        assert!(!core.stalled(run));
        assert_eq!(core.card_state(reviewer), CardState::Idle);
    }

    #[test]
    fn a_planner_that_stops_without_its_response_fails_the_run() {
        let (mut core, run, _, _, planner) = started();
        settle(&mut core, run, "- item", 400);
        assert_eq!(run_of(&core).state, RunState::AwaitingResponse);
        assert_eq!(
            run_of(&core).rounds[0].response_asked,
            Some(Clock::at(402).wall)
        );
        stop(&mut core, planner, 5_000);
        missing(&mut core, run, past_grace(5_000));
        assert!(
            matches!(&run_of(&core).state, RunState::Failed(why)
                if why.ends_with("plan.response-1.md")),
            "{:?}",
            run_of(&core).state
        );
    }

    #[test]
    fn a_stop_from_before_the_prompt_or_one_still_busy_does_not_fail_the_run() {
        // The same second as the prompt: the previous turn's stop.
        let (mut core, run, _, reviewer, _) = started();
        stop(&mut core, reviewer, 500);
        missing(&mut core, run, 100_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        // A prompt submitted after the stop: working again.
        let (mut core, run, _, reviewer, _) = started();
        stop(&mut core, reviewer, 5_000);
        hook(&mut core, reviewer, EventKind::PromptSubmitted, 6_000);
        missing(&mut core, run, 100_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        // A permission prompt after the stop: waiting on the user.
        let (mut core, run, _, reviewer, _) = started();
        stop(&mut core, reviewer, 5_000);
        hook(
            &mut core,
            reviewer,
            EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            6_000,
        );
        missing(&mut core, run, 100_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
    }

    #[test]
    fn an_idle_notification_after_the_stop_does_not_hide_it() {
        let (mut core, run, _, reviewer, _) = started();
        stop(&mut core, reviewer, 5_000);
        hook(
            &mut core,
            reviewer,
            EventKind::Notification {
                kind: "idle_prompt".into(),
            },
            20_000,
        );
        missing(&mut core, run, past_grace(5_000));
        assert!(matches!(run_of(&core).state, RunState::Failed(_)));
    }

    #[test]
    fn a_file_that_appears_after_the_stop_is_still_honoured() {
        let (mut core, run, _, reviewer, _) = started();
        stop(&mut core, reviewer, 5_000);
        settle(&mut core, run, "- item", 40_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingResponse);
    }

    #[test]
    fn a_round_saved_without_an_asked_time_is_freed_by_pause_and_continue() {
        let (mut core, run, _, reviewer, _) = started();
        core.workspaces[0].workflows[0].rounds[0].feedback_asked = None;
        stop(&mut core, reviewer, 5_000);
        missing(&mut core, run, 100_000);
        assert_eq!(
            run_of(&core).state,
            RunState::AwaitingFeedback,
            "never fails"
        );
        // Continue while waiting does nothing.
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(101_000));
        assert!(sent(&effects).is_empty());
        core.dispatch(AppAction::PauseWorkflow(run), Clock::at(102_000));
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(103_000));
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        assert_eq!(sent(&effects).len(), 1, "the idle reviewer is asked again");
        assert_eq!(
            run_of(&core).rounds[0].feedback_asked,
            Some(Clock::at(103_000).wall)
        );
        // From here the rule applies.
        stop(&mut core, reviewer, 110_000);
        missing(&mut core, run, past_grace(110_000));
        assert!(matches!(run_of(&core).state, RunState::Failed(_)));
    }

    /// Milliseconds after the ask at `asked_ms` when a missing prompt
    /// fails the run.
    fn past_lost(asked_ms: u64) -> u64 {
        asked_ms + u64::try_from(LOST_PROMPT_AFTER.as_millis()).unwrap()
    }

    fn make_claude(core: &mut AppCore, id: RecordId) {
        core.edit_session(id, &mut Out::default(), |s| {
            s.kind = SessionKind::Agent(AgentKind::ClaudeCode);
        });
    }

    /// A run in its second round, asked at 502, whose Claude Code
    /// reviewer ended round 1's turn (`stopped`) or reported nothing.
    fn claude_round_two(stopped: bool) -> (AppCore, WorkflowId, RecordId) {
        let (mut core, run, _, reviewer, _) = started();
        make_claude(&mut core, reviewer);
        // The wall clock has whole-second resolution, so the spawn and
        // the Stop would compare equal and fail the strict `>` in
        // `reported_since_spawn`; move the spawn a second back.
        for (r, at) in &mut core.spawned_at {
            if *r == reviewer {
                *at -= Duration::from_secs(1);
            }
        }
        if stopped {
            stop(&mut core, reviewer, 300);
        }
        settle(&mut core, run, "- item", 400);
        let effects = settle(&mut core, run, "accepted", 500);
        assert_eq!(sent(&effects).len(), 1);
        let r = run_of(&core);
        assert_eq!(r.rounds[1].feedback_asked, Some(Clock::at(502).wall));
        (core, run, reviewer)
    }

    fn failed_unprompted(core: &AppCore, file: &str) -> bool {
        matches!(&run_of(core).state, RunState::Failed(why)
            if why.contains("never started a turn") && why.contains(file))
    }

    #[test]
    fn a_claude_reviewer_that_never_starts_a_turn_fails_the_run_after_the_bound() {
        let (mut core, run, reviewer) = claude_round_two(true);
        assert_eq!(core.session(reviewer).unwrap().activity, Activity::Idle);
        missing(&mut core, run, past_lost(502) - 1_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        let effects = missing(&mut core, run, past_lost(502));
        assert!(
            failed_unprompted(&core, "plan.feedback-2.md"),
            "{:?}",
            run_of(&core).state
        );
        assert!(saves(&effects) > 0);
    }

    /// The lost prompt's reason says what state the session was in, for
    /// a pane this process spawned and for one it adopted.
    #[test]
    fn a_lost_prompts_reason_carries_the_sessions_state() {
        let reason = |core: &AppCore| match &run_of(core).state {
            RunState::Failed(why) => why.clone(),
            other => panic!("{other:?}"),
        };
        let (mut core, run, _) = claude_round_two(true);
        missing(&mut core, run, past_lost(502));
        assert_eq!(
            reason(&core),
            "plan review never started a turn on the round's prompt; the file \
             /tmp/proj/docs/plan.feedback-2.md was not written (session: last hook 180 s ago, card idle; \
             waiting on nothing; pane started 181 s ago)"
        );
        let (mut core, run, reviewer) = claude_round_two(true);
        core.spawned_at.retain(|(r, _)| *r != reviewer);
        missing(&mut core, run, past_lost(502));
        let why = reason(&core);
        assert!(failed_unprompted(&core, "plan.feedback-2.md"), "{why}");
        assert!(
            why.ends_with("(session: last hook 180 s ago, card idle; waiting on nothing; pane adopted, start time unknown)"),
            "{why}"
        );
    }

    #[test]
    fn a_claude_planner_that_never_starts_a_turn_fails_the_run() {
        let (mut core, run, _, _, planner) = started();
        make_claude(&mut core, planner);
        core.dispatch(
            AppAction::HostListed(vec![running(planner)]),
            Clock::at(250),
        );
        stop(&mut core, planner, 300);
        settle(&mut core, run, "- item", 400);
        assert_eq!(
            run_of(&core).rounds[0].response_asked,
            Some(Clock::at(402).wall)
        );
        missing(&mut core, run, past_lost(402) - 1_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingResponse);
        missing(&mut core, run, past_lost(402));
        assert!(
            failed_unprompted(&core, "plan.response-1.md"),
            "{:?}",
            run_of(&core).state
        );
    }

    #[test]
    fn a_typed_prompt_after_the_ask_keeps_the_run_waiting() {
        let (mut core, run, reviewer) = claude_round_two(true);
        hook(&mut core, reviewer, EventKind::PromptSubmitted, 1_000);
        assert_eq!(
            core.session(reviewer).unwrap().last_prompt_at,
            Some(Clock::at(1_000).wall)
        );
        // Idle again, so only the prompt stamp holds the run.
        core.edit_session(reviewer, &mut Out::default(), |s| {
            s.activity = Activity::Idle;
        });
        missing(&mut core, run, past_lost(502) + 60_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
    }

    #[test]
    fn an_injected_prompt_does_not_show_the_ask_was_taken() {
        let (mut core, run, reviewer) = claude_round_two(true);
        hook(&mut core, reviewer, EventKind::PromptInjected, 1_000);
        assert_eq!(core.session(reviewer).unwrap().last_prompt_at, None);
        core.edit_session(reviewer, &mut Out::default(), |s| {
            s.activity = Activity::Idle;
        });
        missing(&mut core, run, past_lost(502) + 60_000);
        assert!(failed_unprompted(&core, "plan.feedback-2.md"));
    }

    #[test]
    fn a_permission_dialog_holds_a_queued_ask() {
        let (mut core, run, reviewer) = claude_round_two(true);
        let tool = Some("Bash".into());
        hook(
            &mut core,
            reviewer,
            EventKind::PermissionRequested { tool },
            1_000,
        );
        missing(&mut core, run, past_lost(502) + 60_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
    }

    #[test]
    fn a_dead_pane_is_not_blamed_for_a_lost_prompt() {
        let (mut core, run, reviewer) = claude_round_two(true);
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(600));
        assert!(!core.is_running(reviewer));
        missing(&mut core, run, past_lost(502) + 60_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
    }

    #[test]
    fn a_working_card_a_codex_reviewer_or_silent_hooks_never_fail_unprompted() {
        let (mut core, run, reviewer) = claude_round_two(true);
        core.edit_session(reviewer, &mut Out::default(), |s| {
            s.activity = Activity::Working;
        });
        missing(&mut core, run, past_lost(502) + 60_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "working");

        let (mut core, run, _, reviewer, _) = started();
        stop(&mut core, reviewer, 300);
        settle(&mut core, run, "- item", 400);
        settle(&mut core, run, "accepted", 500);
        assert_eq!(run_of(&core).rounds.len(), 2);
        missing(&mut core, run, past_lost(502) + 60_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "codex");

        let (mut core, run, reviewer) = claude_round_two(false);
        assert!(core.session(reviewer).unwrap().last_event_at.is_none());
        missing(&mut core, run, past_lost(502) + 60_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "no hooks");
    }

    /// The run failed for a lost prompt, then Continue at 200 s.
    fn continued_after_a_lost_prompt() -> (AppCore, WorkflowId, RecordId) {
        let (mut core, run, reviewer) = claude_round_two(true);
        missing(&mut core, run, past_lost(502));
        assert!(failed_unprompted(&core, "plan.feedback-2.md"));
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(200_000));
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingFeedback);
        assert_eq!(r.rounds[1].feedback_asked, Some(Clock::at(200_000).wall));
        let sent = sent(&effects);
        assert_eq!(sent.len(), 1, "the reviewer is asked once more");
        assert_eq!(sent[0].0, HostId(reviewer.host_name()));
        assert!(sent[0].1.contains("plan.feedback-2.md"), "{}", sent[0].1);
        (core, run, reviewer)
    }

    #[test]
    fn continue_after_a_lost_prompt_re_prompts_and_the_bound_starts_again() {
        let (mut core, run, reviewer) = continued_after_a_lost_prompt();
        hook(&mut core, reviewer, EventKind::PromptSubmitted, 201_000);
        missing(&mut core, run, past_lost(200_000) + 1_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);

        let (mut core, run, _) = continued_after_a_lost_prompt();
        missing(&mut core, run, past_lost(200_000) - 1_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        missing(&mut core, run, past_lost(200_000));
        assert!(failed_unprompted(&core, "plan.feedback-2.md"));
    }

    fn failed_at_dialog(core: &AppCore, file: &str) -> bool {
        matches!(&run_of(core).state, RunState::Failed(why)
            if why.contains(crate::core::AUTO_MODE_DIALOG_TITLE) && why.contains(file))
    }

    /// A round prompt refused at the dialog fails the run at once, by
    /// name; Continue once the dialog is gone asks again.
    #[test]
    fn a_prompt_refused_at_the_dialog_fails_the_run_at_once() {
        let (mut core, run, reviewer) = claude_round_two(true);
        core.dispatch(
            AppAction::SendBlocked {
                id: reviewer,
                text: "the round's prompt".into(),
                queued: false,
            },
            Clock::at(1_000),
        );
        missing(&mut core, run, 2_000);
        assert!(
            failed_at_dialog(&core, "plan.feedback-2.md"),
            "{:?}",
            run_of(&core).state
        );
        core.dispatch(
            AppAction::PaneDialogSeen {
                id: reviewer,
                seen: false,
            },
            Clock::at(3_000),
        );
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(4_000));
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        assert_eq!(sent(&effects).len(), 1, "asked again");
    }

    /// A dialog seen after a prompt that was taken does not fail the run:
    /// the turn is under way. Without a mark the bound still applies.
    #[test]
    fn a_taken_prompt_is_not_failed_by_a_later_dialog() {
        let (mut core, run, reviewer) = claude_round_two(true);
        hook(&mut core, reviewer, EventKind::PromptSubmitted, 1_000);
        core.edit_session(reviewer, &mut Out::default(), |s| {
            s.activity = Activity::Idle;
        });
        core.dispatch(
            AppAction::PaneDialogSeen {
                id: reviewer,
                seen: true,
            },
            Clock::at(5_000),
        );
        missing(&mut core, run, past_lost(502) + 60_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);

        let (mut core, run, _) = claude_round_two(true);
        missing(&mut core, run, past_lost(502) - 1_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "no mark");
    }

    /// The run failed for a lost prompt with the reviewer's pane gone,
    /// then Continue at 200 s relaunched it, spawned at 200.1 s. The old
    /// process's Stop at 300 (and `ended`, a `SessionEnded` at 350)
    /// stays stamped on the record.
    fn relaunched_after_a_lost_prompt(ended: bool) -> (AppCore, WorkflowId, RecordId) {
        let (mut core, run, reviewer) = claude_round_two(true);
        if ended {
            hook(
                &mut core,
                reviewer,
                EventKind::SessionEnded { reason: None },
                350,
            );
        }
        missing(&mut core, run, past_lost(502));
        assert!(failed_unprompted(&core, "plan.feedback-2.md"));
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(199_000));
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(200_000));
        assert!(
            sent(&effects).is_empty(),
            "the ask goes on the command line"
        );
        assert_eq!(
            run_of(&core).rounds[1].feedback_asked,
            Some(Clock::at(200_000).wall)
        );
        if effects
            .iter()
            .any(|e| matches!(e, Effect::PrepareLaunch { id, .. } if *id == reviewer))
        {
            core.dispatch(
                AppAction::LaunchPrepared {
                    id: reviewer,
                    result: Ok(AgentLaunch {
                        item_allow: None,
                        argv: vec!["claude".into()],
                        env: vec![],
                        resume: None,
                    }),
                },
                Clock::at(200_050),
            );
        }
        core.dispatch(
            AppAction::Spawned {
                id: reviewer,
                result: Ok(()),
            },
            Clock::at(200_100),
        );
        core.dispatch(
            AppAction::HostListed(vec![running(reviewer)]),
            Clock::at(200_200),
        );
        assert!(core.is_running(reviewer));
        (core, run, reviewer)
    }

    #[test]
    fn a_relaunched_reviewer_is_not_blamed_for_the_old_process_stamps() {
        for ended in [false, true] {
            let (mut core, run, reviewer) = relaunched_after_a_lost_prompt(ended);
            assert!(core.session(reviewer).unwrap().last_event_at.is_some());
            missing(&mut core, run, past_lost(200_000) + 60_000);
            assert_eq!(
                run_of(&core).state,
                RunState::AwaitingFeedback,
                "ended: {ended}"
            );
            // Once the new process reports and takes nothing, the check
            // applies again.
            hook(&mut core, reviewer, EventKind::SessionStart, 300_000);
            core.edit_session(reviewer, &mut Out::default(), |s| {
                s.activity = Activity::Idle;
            });
            missing(&mut core, run, past_lost(200_000) + 70_000);
            assert!(
                failed_unprompted(&core, "plan.feedback-2.md"),
                "ended: {ended}: {:?}",
                run_of(&core).state
            );
        }
    }

    #[test]
    fn only_an_event_after_the_spawn_counts_as_the_new_process() {
        let (mut core, run, reviewer) = relaunched_after_a_lost_prompt(false);
        let start = |core: &mut AppCore, at_ms: u64| {
            hook(core, reviewer, EventKind::SessionStart, at_ms);
            core.edit_session(reviewer, &mut Out::default(), |s| {
                s.activity = Activity::Idle;
            });
        };
        start(&mut core, 200_100);
        missing(&mut core, run, past_lost(200_000) + 60_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        // The next whole second on this clock's wall.
        start(&mut core, 201_100);
        missing(&mut core, run, past_lost(200_000) + 61_000);
        assert!(failed_unprompted(&core, "plan.feedback-2.md"));
    }

    #[test]
    fn an_adopted_pane_keeps_the_plain_has_reported_rule() {
        let (mut core, run, reviewer) = claude_round_two(true);
        assert!(core.spawned_at.iter().any(|(r, _)| *r == reviewer));
        // A restart loses the spawn time.
        core.spawned_at.clear();
        missing(&mut core, run, past_lost(502));
        assert!(failed_unprompted(&core, "plan.feedback-2.md"));
    }

    #[test]
    fn continue_sends_nothing_into_a_relaunched_pane_that_has_not_reported() {
        let (mut core, run, reviewer) = relaunched_after_a_lost_prompt(false);
        core.workspaces[0].workflows[0].state = RunState::Failed("stuck".into());
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(250_000));
        assert!(sent(&effects).is_empty(), "{effects:?}");
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingFeedback);
        assert_eq!(r.rounds[1].feedback_asked, Some(Clock::at(200_000).wall));

        hook(&mut core, reviewer, EventKind::SessionStart, 260_000);
        core.edit_session(reviewer, &mut Out::default(), |s| {
            s.activity = Activity::Idle;
        });
        core.workspaces[0].workflows[0].state = RunState::Failed("stuck".into());
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(270_000));
        assert_eq!(sent(&effects).len(), 1, "the reviewer is asked once more");
        assert_eq!(
            run_of(&core).rounds[1].feedback_asked,
            Some(Clock::at(270_000).wall)
        );
    }

    #[test]
    fn the_spawn_time_follows_the_record() {
        let (mut core, _, reviewer) = relaunched_after_a_lost_prompt(false);
        let marks: Vec<_> = core
            .spawned_at
            .iter()
            .filter(|(r, _)| *r == reviewer)
            .collect();
        // The relaunch's spawn replaced the first one's.
        assert_eq!(marks, [&(reviewer, Clock::at(200_100).wall)]);
        let project = core.workspaces[0].project.id;
        core.dispatch(AppAction::RemoveProject(project), Clock::at(400_000));
        assert!(core.spawned_at.iter().all(|(r, _)| *r != reviewer));
    }

    #[test]
    fn round_one_waits_while_the_owner_has_something_to_clear() {
        /// A fresh Claude reviewer whose `SessionStart` came, then `edit`.
        fn fresh(edit: impl FnOnce(&mut AppCore, RecordId)) -> (AppCore, WorkflowId) {
            let (mut core, run, _, reviewer, _) = started();
            make_claude(&mut core, reviewer);
            hook(&mut core, reviewer, EventKind::SessionStart, 1_000);
            edit(&mut core, reviewer);
            (core, run)
        }
        let late = past_lost(100) + 60_000;
        let (mut core, run) = fresh(|core, id| {
            core.dispatch(AppAction::PromptSeen { id, seen: true }, Clock::at(2_000));
        });
        missing(&mut core, run, late);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "trust");
        let reviewer = run_of(&core).reviewer;
        core.dispatch(
            AppAction::PromptSeen {
                id: reviewer,
                seen: false,
            },
            Clock::at(late + 1_000),
        );
        missing(&mut core, run, late + 2_000);
        assert!(
            failed_unprompted(&core, "plan.feedback-1.md"),
            "{:?}",
            run_of(&core).state
        );

        let (mut core, run) = fresh(|core, id| {
            core.edit_session(id, &mut Out::default(), |s| {
                s.waiting_on = Some("finalize?".into());
            });
        });
        missing(&mut core, run, late);
        assert_eq!(
            run_of(&core).state,
            RunState::AwaitingFeedback,
            "waiting on"
        );

        let (mut core, run) = fresh(|core, id| {
            core.edit_session(id, &mut Out::default(), |s| {
                s.asking = Some(Ask {
                    message: "which?".into(),
                    at: Clock::at(1_500).wall,
                    kind: AskKind::default(),
                    answer: None,
                });
            });
        });
        missing(&mut core, run, late);
        assert!(
            failed_unprompted(&core, "plan.feedback-1.md"),
            "an ask does not excuse a prompt that was never taken: {:?}",
            run_of(&core).state
        );

        // The round prompt was taken and left the ask standing.
        let (mut core, run) = fresh(|core, id| {
            ask(core, id, 1_500);
            hook(core, id, EventKind::PromptSubmitted, 2_500);
            core.edit_session(id, &mut Out::default(), |s| {
                s.activity = Activity::Idle;
            });
        });
        missing(&mut core, run, late);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback, "taken");
    }

    /// Seed a question from `id`, asked at `at_ms`.
    fn ask(core: &mut AppCore, id: RecordId, at_ms: u64) {
        core.edit_session(id, &mut Out::default(), |s| {
            s.asking = Some(Ask {
                message: "which?".into(),
                at: Clock::at(at_ms).wall,
                kind: AskKind::default(),
                answer: None,
            });
        });
    }

    /// Idle Claude Code `id` with a Stop, then report the prompt it was
    /// sent; whether its ask is still standing after.
    fn ask_survives_the_prompt(core: &mut AppCore, id: RecordId, at_ms: u64) -> bool {
        make_claude(core, id);
        stop(core, id, at_ms);
        hook(core, id, EventKind::PromptSubmitted, at_ms + 1_000);
        core.session(id).unwrap().asking.is_some()
    }

    #[test]
    fn a_review_round_and_a_planners_respond_leave_their_asks() {
        let (mut core, run, _, reviewer, planner) = started();
        core.dispatch(
            AppAction::HostListed(vec![running(reviewer), running(planner)]),
            Clock::at(150),
        );
        ask(&mut core, reviewer, 0);
        ask(&mut core, planner, 0);
        let effects = settle(&mut core, run, "- item", 400);
        assert_eq!(sent(&effects)[0].0, HostId(planner.host_name()));
        assert!(core.relayed.contains(&planner), "the respond is marked");
        assert!(!core.relayed.contains(&reviewer));
        let effects = settle(&mut core, run, "accepted", 500);
        assert!(sent(&effects)[0].1.contains("plan.feedback-2.md"));
        assert!(core.relayed.contains(&reviewer), "the round is marked");

        assert!(ask_survives_the_prompt(&mut core, reviewer, 10_000));
        assert!(!core.relayed.contains(&reviewer), "the mark is consumed");
        assert!(ask_survives_the_prompt(&mut core, planner, 20_000));
        assert!(!core.relayed.contains(&planner));
    }

    #[test]
    fn a_send_into_a_gone_pane_or_to_an_agent_with_no_ask_is_not_marked() {
        let (mut core, run, _, reviewer, planner) = started();
        // The planner's pane is gone: the respond becomes its first
        // prompt, and the launch clears the ask.
        ask(&mut core, planner, 0);
        settle(&mut core, run, "- item", 400);
        assert!(core.first_prompts.iter().any(|(id, _)| *id == planner));
        assert!(!core.relayed.contains(&planner));
        core.dispatch(
            AppAction::HostListed(vec![running(reviewer), running(planner)]),
            Clock::at(450),
        );
        let effects = settle(&mut core, run, "accepted", 500);
        assert_eq!(sent(&effects).len(), 1);
        assert!(core.relayed.is_empty(), "the reviewer asked nothing");
    }

    #[test]
    fn a_continue_re_prompt_leaves_the_ask() {
        let (mut core, run, _, reviewer, _) = started();
        ask(&mut core, reviewer, 1_000);
        stop(&mut core, reviewer, 5_000);
        missing(&mut core, run, past_grace(5_000));
        assert!(matches!(run_of(&core).state, RunState::Failed(_)));
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(60_000));
        assert_eq!(sent(&effects).len(), 1);
        assert!(core.relayed.contains(&reviewer));
        assert!(ask_survives_the_prompt(&mut core, reviewer, 61_000));
    }

    #[test]
    fn the_hand_off_compact_is_marked() {
        let (mut core, run, source, ..) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(AppAction::HostListed(vec![running(source)]), Clock::at(410));
        ask(&mut core, source, 0);
        let effects = core.dispatch(
            AppAction::HandOffWorkflow {
                run,
                mode: HandoffMode::Compact,
            },
            Clock::at(420),
        );
        assert_eq!(sent(&effects)[0].1, "/compact");
        assert!(core.relayed.contains(&source));
    }

    #[test]
    fn the_owners_feedback_and_objection_answer_the_ask() {
        let (mut core, run, _, reviewer, planner) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(
            AppAction::HostListed(vec![running(reviewer), running(planner)]),
            Clock::at(410),
        );
        ask(&mut core, planner, 0);
        let effects = core.dispatch(
            AppAction::UserFeedback {
                run,
                text: "Split step 3.".into(),
            },
            Clock::at(420),
        );
        assert_eq!(sent(&effects).len(), 1);
        assert!(core.relayed.is_empty(), "the owner's words are not marked");
        assert!(!ask_survives_the_prompt(&mut core, planner, 10_000));

        let (mut core, run, _, reviewer, planner) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(
            AppAction::HostListed(vec![running(reviewer), running(planner)]),
            Clock::at(410),
        );
        ask(&mut core, planner, 0);
        let effects = core.dispatch(
            AppAction::ObjectWorkflow {
                run,
                round: 2,
                text: "Step 3 deletes data.".into(),
            },
            Clock::at(420),
        );
        assert_eq!(sent(&effects).len(), 1);
        assert!(core.relayed.is_empty());
        assert!(!ask_survives_the_prompt(&mut core, planner, 10_000));
    }

    #[test]
    fn continue_from_failed_re_prompts_a_running_agent_that_stopped() {
        let (mut core, run, _, reviewer, _) = started();
        stop(&mut core, reviewer, 5_000);
        missing(&mut core, run, past_grace(5_000));
        assert!(matches!(run_of(&core).state, RunState::Failed(_)));
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(60_000));
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingFeedback);
        assert_eq!(r.rounds[0].feedback_asked, Some(Clock::at(60_000).wall));
        let sent = sent(&effects);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, HostId(reviewer.host_name()));
        assert!(sent[0].1.contains("plan.feedback-1.md"), "{}", sent[0].1);
        // The old stop is before the new prompt: no second failure.
        missing(&mut core, run, 200_000);
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        // A user's pause reads as an ordinary pause on the wire.
        core.dispatch(AppAction::PauseWorkflow(run), Clock::at(201_000));
        assert!(matches!(
            core.run_view(run).unwrap().state,
            switchboard_control::RunState::Paused { failed: false, .. }
        ));
    }

    #[test]
    fn continue_re_prompts_a_user_rounds_planner_with_the_users_feedback() {
        let (mut core, run, _, _, planner) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(
            AppAction::HostListed(vec![running(planner)]),
            Clock::at(410),
        );
        core.dispatch(
            AppAction::UserFeedback {
                run,
                text: "Split step 3.".into(),
            },
            Clock::at(420),
        );
        stop(&mut core, planner, 5_000);
        missing(&mut core, run, past_grace(5_000));
        assert!(matches!(run_of(&core).state, RunState::Failed(_)));
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(60_000));
        let sent = sent(&effects);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, HostId(planner.host_name()));
        assert!(sent[0].1.contains("Split step 3."), "{}", sent[0].1);
        assert!(!sent[0].1.contains("plan.feedback-2.md"), "{}", sent[0].1);
    }

    #[test]
    fn pause_by_hand_then_continue_waits_without_re_prompting_a_running_agent() {
        let (mut core, run, ..) = started();
        core.dispatch(AppAction::PauseWorkflow(run), Clock::at(200));
        assert_eq!(
            run_of(&core).state,
            RunState::Paused("paused by you".into())
        );
        assert!(core.dispatch(AppAction::Tick, Clock::at(201)).is_empty());
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(300));
        assert_eq!(run_of(&core).state, RunState::AwaitingFeedback);
        assert!(sent(&effects).is_empty());
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::PrepareLaunch { .. }))
        );
    }

    #[test]
    fn finalize_clean_up_and_hand_off() {
        let (mut core, run, source, ..) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(AppAction::CleanUpWorkflow(run), Clock::at(410));
        core.dispatch(AppAction::FinalizeWorkflow(run), Clock::at(420));
        assert_eq!(run_of(&core).state, RunState::Finalized);
        let (feedback, response) = round_paths(std::path::Path::new(PLAN), 1);
        let effects = core.dispatch(AppAction::CleanUpWorkflow(run), Clock::at(430));
        assert_eq!(
            effects,
            vec![Effect::RemoveRoundFiles {
                run,
                files: vec![feedback, response]
            }]
        );
        core.dispatch(
            AppAction::RoundFilesRemoved {
                run,
                result: Ok(()),
            },
            Clock::at(431),
        );
        assert!(run_of(&core).cleaned);
        // Compact needs a live pane; as-is resumes the session and
        // primes the prompt as its draft, for the user to edit and send.
        core.dispatch(
            AppAction::HandOffWorkflow {
                run,
                mode: HandoffMode::Compact,
            },
            Clock::at(440),
        );
        assert_eq!(run_of(&core).state, RunState::Finalized);
        let effects = core.dispatch(
            AppAction::HandOffWorkflow {
                run,
                mode: HandoffMode::AsIs,
            },
            Clock::at(450),
        );
        assert_eq!(run_of(&core).state, RunState::HandedOff);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckTranscript { id, .. } if *id == source))
        );
        assert_eq!(core.view(), View::Session(source));
        let primed = core.take_primed();
        assert_eq!(primed.len(), 1);
        assert_eq!(primed[0].0, source);
        assert!(primed[0].1.contains("Enter plan mode"), "{}", primed[0].1);
        core.dispatch(
            AppAction::TranscriptChecked {
                id: source,
                exists: true,
            },
            Clock::at(460),
        );
        let effects = core.dispatch(
            AppAction::LaunchPrepared {
                id: source,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["claude".into()],
                    env: vec![],
                    resume: Some(claude_handle()),
                }),
            },
            Clock::at(470),
        );
        let argv = spawn_argv(&effects);
        assert!(
            !argv.iter().any(|a| a.contains("Enter plan mode")),
            "nothing is submitted for the user: {argv:?}"
        );
    }

    #[test]
    fn compact_hand_off_sends_the_command_then_the_prompt() {
        let (mut core, run, source, ..) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(AppAction::HostListed(vec![running(source)]), Clock::at(410));
        let effects = core.dispatch(
            AppAction::HandOffWorkflow {
                run,
                mode: HandoffMode::Compact,
            },
            Clock::at(420),
        );
        let sent = sent(&effects);
        assert_eq!(sent.len(), 1, "only /compact goes straight in");
        assert_eq!(sent[0].1, "/compact");
        let primed = core.take_primed();
        assert_eq!(primed[0].0, source);
        assert!(primed[0].1.contains(PLAN), "the prompt is the draft");
    }

    #[test]
    fn fresh_hand_off_launches_a_new_session_with_the_prompt() {
        let (mut core, run, source, ..) = started();
        settle(&mut core, run, "No further feedback.", 400);
        let before = core.all_sessions_sorted().len();
        let effects = core.dispatch(
            AppAction::HandOffWorkflow {
                run,
                mode: HandoffMode::Fresh,
            },
            Clock::at(420),
        );
        assert_eq!(core.all_sessions_sorted().len(), before + 1);
        let fresh = effects
            .iter()
            .find_map(|e| match e {
                Effect::PrepareLaunch { id, .. } => Some(*id),
                _ => None,
            })
            .expect("launch");
        assert_ne!(fresh, source);
        assert!(core.session(fresh).unwrap().name.ends_with("implement"));
        assert_eq!(
            core.view(),
            View::Session(fresh),
            "the fresh session is shown"
        );
        let primed = core.take_primed();
        assert_eq!(
            primed[0].0, fresh,
            "the prompt is its draft, not its first prompt"
        );
        assert!(primed[0].1.contains(PLAN));
    }

    #[test]
    fn the_users_own_feedback_is_a_round_for_the_planner_only() {
        let (mut core, run, _, _, planner) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(
            AppAction::HostListed(vec![running(planner)]),
            Clock::at(410),
        );
        let effects = core.dispatch(
            AppAction::UserFeedback {
                run,
                text: "  Split step 3.  ".into(),
            },
            Clock::at(420),
        );
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingResponse);
        assert_eq!(r.rounds.len(), 2);
        assert_eq!(r.rounds[1].user_feedback.as_deref(), Some("Split step 3."));
        let sent = sent(&effects);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, HostId(planner.host_name()));
        assert!(sent[0].1.contains("Split step 3."));
        assert!(sent[0].1.contains("plan.response-2.md"));
        let effects = settle(&mut core, run, "ok", 500);
        assert_eq!(run_of(&core).state, RunState::Converged);
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::SnapshotRound { n: 2, note: Some(t), .. } if t == "Split step 3."
        )));
    }

    /// A settled, finalized run whose planner is running, renamed to a
    /// definition that is not in the settings.
    fn finished_naming(definition: &str) -> (AppCore, WorkflowId, RecordId) {
        let (mut core, run, _, _, planner) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(
            AppAction::HostListed(vec![running(planner)]),
            Clock::at(410),
        );
        core.dispatch(AppAction::FinalizeWorkflow(run), Clock::at(420));
        assert_eq!(run_of(&core).state, RunState::Finalized);
        core.workspaces[0].workflows[0].definition = definition.into();
        (core, run, planner)
    }

    #[test]
    fn a_finished_dispatch_run_whose_definition_is_gone_refuses_a_note() {
        let (mut core, run, _) = finished_naming("Dispatch: reviewer@gone");
        let effects = core.dispatch(
            AppAction::UserFeedback {
                run,
                text: "Split step 3.".into(),
            },
            Clock::at(430),
        );
        let r = run_of(&core);
        assert_eq!(r.state, RunState::Finalized);
        assert_eq!(r.rounds.len(), 1);
        assert!(sent(&effects).is_empty(), "no planner prompt");
        let n = core.notices.last().unwrap();
        assert!(n.is_error);
        assert!(n.text.contains("Dispatch: reviewer@gone"), "{}", n.text);
    }

    #[test]
    fn a_finished_dispatch_run_whose_definition_is_gone_refuses_a_handoff() {
        let (mut core, run, _) = finished_naming("Dispatch: reviewer@gone");
        core.workspaces[0].workflows[0].state = RunState::HandedOff;
        core.dispatch(
            AppAction::HandOffWorkflow {
                run,
                mode: HandoffMode::AsIs,
            },
            Clock::at(430),
        );
        assert_eq!(run_of(&core).state, RunState::HandedOff);
        assert!(core.take_primed().is_empty());
        let n = core.notices.last().unwrap();
        assert!(n.text.contains("Dispatch: reviewer@gone"), "{}", n.text);
    }

    #[test]
    fn a_finished_owner_run_whose_definition_is_gone_falls_back_to_the_builtin() {
        let (mut core, run, planner) = finished_naming("Deleted by the owner");
        let effects = core.dispatch(
            AppAction::UserFeedback {
                run,
                text: "Split step 3.".into(),
            },
            Clock::at(430),
        );
        assert_eq!(run_of(&core).state, RunState::AwaitingResponse);
        let sent = sent(&effects);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, HostId(planner.host_name()));
        assert!(sent[0].1.contains("plan.response-2.md"), "{}", sent[0].1);
    }

    #[test]
    fn a_pause_leaves_a_finished_run_finished_so_it_cannot_be_continued() {
        let (mut core, run, _) = finished_naming("Dispatch: reviewer@gone");
        core.dispatch(AppAction::PauseWorkflow(run), Clock::at(430));
        assert_eq!(run_of(&core).state, RunState::Finalized);
        let effects = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(440));
        assert_eq!(run_of(&core).state, RunState::Finalized);
        assert!(sent(&effects).is_empty(), "no prompt from the built-in");
    }

    #[test]
    fn an_objection_opens_a_round_for_the_planner_and_the_reviewer_re_reads() {
        let (mut core, run, _, reviewer, planner) = started();
        settle(&mut core, run, "No further feedback.", 400);
        // A cap below the next round: the objection's review runs anyway.
        core.dispatch(AppAction::RaiseWorkflowCap { run, cap: 1 }, Clock::at(405));
        assert_eq!(run_of(&core).state, RunState::Converged);
        core.dispatch(
            AppAction::HostListed(vec![running(reviewer), running(planner)]),
            Clock::at(410),
        );
        let effects = core.dispatch(
            AppAction::ObjectWorkflow {
                run,
                round: 2,
                text: "  Step 3 deletes data.  ".into(),
            },
            Clock::at(420),
        );
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingResponse);
        assert_eq!(r.rounds.len(), 2);
        assert!(r.rounds[1].objection);
        assert_eq!(
            r.rounds[1].user_feedback.as_deref(),
            Some("Step 3 deletes data.")
        );
        assert_eq!(round_status(r, &r.rounds[1]), "answering");
        let sent_now = sent(&effects);
        assert_eq!(sent_now.len(), 1);
        assert_eq!(sent_now[0].0, HostId(planner.host_name()));
        assert!(sent_now[0].1.contains("Step 3 deletes data."));
        assert!(sent_now[0].1.contains("plan.response-2.md"));
        let effects = settle(&mut core, run, "ok", 500);
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingFeedback);
        assert_eq!(r.rounds.len(), 3);
        assert!(r.cap >= 3, "{}", r.cap);
        assert_eq!(round_status(r, &r.rounds[1]), "owner's objection");
        let sent_now = sent(&effects);
        assert_eq!(sent_now.len(), 1);
        assert_eq!(sent_now[0].0, HostId(reviewer.host_name()));
        assert!(sent_now[0].1.contains("plan.response-2.md"));
        assert!(sent_now[0].1.contains("plan.feedback-3.md"));
        // From there the loop converges as it always does.
        settle(&mut core, run, "No further feedback.", 600);
        assert_eq!(run_of(&core).state, RunState::Converged);
    }

    /// A rerun carrying the owner's `revise` opens with it: the planner
    /// answers round 1 before the reviewer reads anything, and the
    /// reviewer's first prompt is the first-round one, at round 2.
    #[test]
    fn a_run_that_opens_with_the_owners_round_asks_the_planner_first() {
        let (mut core, source) = resumable_agent();
        core.dispatch(
            AppAction::Control {
                op: "run".into(),
                action: crate::core::ControlAction::StartWorkflow {
                    source,
                    plan: PLAN.into(),
                    definition: BUILTIN_WORKFLOW.into(),
                    reviewer_cwd: None,
                    reviewer_args: Vec::new(),
                    owner_round: Some("  Step 3 deletes data.  ".into()),
                    dispatch_role: None,
                    owner_notes: None,
                },
            },
            Clock::at(100),
        );
        let r = run_of(&core).clone();
        let (run, reviewer) = (r.id, r.reviewer);
        assert_eq!(r.state, RunState::Starting);
        assert_eq!(r.rounds.len(), 1);
        assert!(r.rounds[0].objection);
        assert_eq!(r.rounds[0].verdict, Some(Verdict::Changes));
        assert_eq!(
            r.rounds[0].user_feedback.as_deref(),
            Some("Step 3 deletes data.")
        );
        assert_eq!(r.rounds[0].feedback_asked, None);
        assert!(
            !core.first_prompts.iter().any(|(id, _)| *id == reviewer),
            "the reviewer launches idle"
        );
        core.dispatch(
            AppAction::WorkflowCloned {
                run,
                result: Ok(claude_handle()),
            },
            Clock::at(130),
        );
        let r = run_of(&core).clone();
        let planner = r.planner.expect("planner");
        assert_eq!(r.state, RunState::AwaitingResponse);
        assert!(r.rounds[0].response_asked.is_some());
        let (_, prompt) = core
            .first_prompts
            .iter()
            .find(|(id, _)| *id == planner)
            .expect("the planner is asked");
        assert!(prompt.contains("Step 3 deletes data."), "{prompt}");
        assert!(prompt.contains("plan.response-1.md"), "{prompt}");
        assert_eq!(r.awaited_file(), Some(&r.rounds[0].response));
        // A pause and a continue with the planner's pane gone asks it
        // again.
        core.dispatch(AppAction::PauseWorkflow(run), Clock::at(140));
        core.first_prompts.clear();
        core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(150));
        assert_eq!(run_of(&core).state, RunState::AwaitingResponse);
        assert!(
            core.first_prompts
                .iter()
                .any(|(id, p)| *id == planner && p.contains("Step 3 deletes data.")),
            "{:?}",
            core.first_prompts
        );
        assert!(core.relayed.is_empty(), "the owner's round is not marked");
        core.dispatch(
            AppAction::HostListed(vec![running(reviewer), running(planner)]),
            Clock::at(160),
        );
        ask(&mut core, reviewer, 0);
        let effects = settle(&mut core, run, "ok", 200);
        let r = run_of(&core);
        assert_eq!(r.state, RunState::AwaitingFeedback);
        assert_eq!(r.rounds.len(), 2);
        assert!(
            core.relayed.contains(&reviewer),
            "the first round is marked"
        );
        let sent_now = sent(&effects);
        assert_eq!(sent_now.len(), 1);
        assert_eq!(sent_now[0].0, HostId(reviewer.host_name()));
        assert!(
            sent_now[0].1.starts_with("Review the plan at"),
            "{}",
            sent_now[0].1
        );
        assert!(sent_now[0].1.contains("plan.feedback-2.md"));
        settle(&mut core, run, "No further feedback.", 300);
        assert_eq!(run_of(&core).state, RunState::Converged);
    }

    #[test]
    fn an_objection_is_refused_unless_the_review_finished_and_names_the_next_round() {
        let (mut core, run, _, _, planner) = started();
        settle(&mut core, run, "No further feedback.", 400);
        core.dispatch(
            AppAction::HostListed(vec![running(planner)]),
            Clock::at(410),
        );
        // Each refusal posts one error and prompts nobody.
        let refused = |core: &mut AppCore, round: u32, text: &str, at: u64| {
            let errors = |c: &AppCore| c.notices().iter().filter(|n| n.is_error).count();
            let before = errors(core);
            let effects = core.dispatch(
                AppAction::ObjectWorkflow {
                    run,
                    round,
                    text: text.into(),
                },
                Clock::at(at),
            );
            assert!(sent(&effects).is_empty(), "{round} {text}");
            assert_eq!(errors(core), before + 1, "{round} {text}");
            assert_eq!(run_of(core).rounds.len(), 1);
            core.notices()
                .iter()
                .rev()
                .find(|n| n.is_error)
                .unwrap()
                .text
                .clone()
        };
        for (round, text) in [(3, "late"), (1, "early"), (2, "   ")] {
            refused(&mut core, round, text, 420);
            assert_eq!(run_of(&core).state, RunState::Converged);
        }
        core.dispatch(AppAction::FinalizeWorkflow(run), Clock::at(430));
        let text = refused(&mut core, 2, "too late", 440);
        assert!(text.contains("converged or reached its cap"), "{text}");
        assert_eq!(run_of(&core).state, RunState::Finalized);
        core.dispatch(
            AppAction::HandOffWorkflow {
                run,
                mode: HandoffMode::AsIs,
            },
            Clock::at(450),
        );
        assert_eq!(run_of(&core).state, RunState::HandedOff);
        refused(&mut core, 2, "too late", 460);
        assert_eq!(run_of(&core).state, RunState::HandedOff);
    }

    #[test]
    fn a_loaded_run_keeps_waiting_and_removal_leaves_its_sessions() {
        let (core, run, _, reviewer, planner) = started();
        let workspace = core.workspaces()[0].clone();
        let (mut fresh, _) = loaded(vec![workspace], vec![]);
        let effects = fresh.dispatch(AppAction::Tick, Clock::at(5));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::ProbeRoundFile { run: r, .. } if *r == run))
        );
        fresh.dispatch(AppAction::RemoveWorkflow(run), Clock::at(6));
        assert_eq!(fresh.workflows().count(), 1, "a waiting run is not removed");
        fresh.dispatch(AppAction::PauseWorkflow(run), Clock::at(7));
        let effects = fresh.dispatch(AppAction::RemoveWorkflow(run), Clock::at(8));
        assert_eq!(fresh.workflows().count(), 0);
        assert_eq!(saves(&effects), 1);
        assert!(fresh.session(reviewer).is_some() && fresh.session(planner).is_some());
    }

    #[test]
    fn definitions_are_the_builtin_or_the_users_copy() {
        let mut settings = Settings::default();
        assert_eq!(settings.workflow("nope"), None);
        let builtin = settings.workflow(BUILTIN_WORKFLOW).unwrap();
        assert_eq!(builtin, WorkflowDefinition::default());
        let mine = WorkflowDefinition {
            name: BUILTIN_WORKFLOW.into(),
            cap: Some(9),
            ..WorkflowDefinition::default()
        };
        settings.workflows.push(mine.clone());
        assert_eq!(settings.workflow(BUILTIN_WORKFLOW), Some(mine));
        let round = crate::core::Round {
            n: 2,
            feedback: "/p/plan.feedback-2.md".into(),
            response: "/p/plan.response-2.md".into(),
            verdict: None,
            user_feedback: None,
            responded: false,
            snapshot: false,
            feedback_asked: None,
            response_asked: None,
            objection: false,
        };
        let text = builtin.render(
            "{plan} {feedback} {response} {round}/{cap} {no_feedback}",
            &round,
            std::path::Path::new("/p/plan.md"),
            4,
        );
        assert_eq!(
            text,
            "/p/plan.md /p/plan.feedback-2.md /p/plan.response-2.md 2/4 No further feedback."
        );
    }

    /// A restart pauses a run that waits on an agent, so the file that
    /// lands afterwards prompts no one, and Continue stays the owner's.
    #[test]
    fn a_host_restart_pauses_a_waiting_review_and_its_file_resumes_no_one() {
        use crate::core::action::HOST_RESTART_PAUSE;
        let (mut core, run, _, reviewer, planner) = started();
        core.dispatch(
            AppAction::HostListed(vec![running(reviewer), running(planner)]),
            Clock::at(200),
        );
        let path = run_of(&core).awaited_file().unwrap().clone();
        let e = core.dispatch(AppAction::RestartHost, Clock::at(300));
        assert!(e.iter().any(|e| matches!(e, Effect::ShutDownHost)));
        assert_eq!(
            run_of(&core).state,
            RunState::Paused(HOST_RESTART_PAUSE.into())
        );
        let e = core.dispatch(AppAction::ContinueWorkflow(run), Clock::at(350));
        assert!(e.is_empty(), "{e:?}");
        assert_eq!(
            run_of(&core).state,
            RunState::Paused(HOST_RESTART_PAUSE.into())
        );
        core.dispatch(AppAction::HostShutDown { result: Ok(()) }, Clock::at(400));
        for i in 0..SETTLE_PROBES {
            let e = core.dispatch(
                AppAction::RoundFileProbed {
                    run,
                    path: path.clone(),
                    found: probed("No further feedback.", 9),
                },
                Clock::at(500 + u64::from(i)),
            );
            assert!(
                !e.iter().any(|e| matches!(
                    e,
                    Effect::SendInput { .. }
                        | Effect::Spawn { .. }
                        | Effect::PrepareLaunch { .. }
                        | Effect::PrepareResume { .. }
                        | Effect::CheckTranscript { .. }
                )),
                "{e:?}"
            );
        }
        assert_eq!(
            run_of(&core).state,
            RunState::Paused(HOST_RESTART_PAUSE.into())
        );
    }
}

// --- runs: one record per execution of a command

mod runs {
    use super::*;
    use crate::core::model::RUNS_KEPT;

    fn command_with_outputs() -> (AppCore, RecordId) {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, SessionKind::Command, 0);
        r.outputs = vec!["reports/*.pdf".into()];
        let id = r.id;
        w.sessions.push(r);
        let (core, _) = loaded(vec![w], vec![]);
        (core, id)
    }

    #[test]
    fn a_launch_opens_a_run_with_its_own_log() {
        let (mut core, id) = command_with_outputs();
        let effects = core.dispatch(AppAction::ReturnToSession(id), Clock::at(5_000));
        let run = core.session(id).unwrap().last_run().unwrap().clone();
        assert_eq!(run.n, 1);
        assert_eq!(run.started, Clock::at(5_000).wall);
        assert!(run.open());
        assert_eq!(run.log, format!("{}-r1.vt", id.host_name()));
        assert!(effects.iter().any(|e| matches!(e, Effect::Spawn { .. })));
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::FindArtifacts { .. }))
        );
    }

    #[test]
    fn the_host_poll_closes_the_run_with_its_exit_code_and_asks_for_artifacts() {
        let (mut core, id) = command_with_outputs();
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(5_000));
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(5_100));
        // Still running: nothing closes.
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(6_000));
        assert!(core.session(id).unwrap().last_run().unwrap().open());
        let effects = core.dispatch(
            AppAction::HostListed(vec![exited(id, Some(0))]),
            Clock::at(9_000),
        );
        let run = core.session(id).unwrap().last_run().unwrap().clone();
        assert_eq!(run.ended, Some(Clock::at(9_000).wall));
        assert_eq!(run.exit, Some(0));
        assert_eq!(
            run.duration(Clock::at(20_000).wall),
            Some(Duration::from_secs(4))
        );
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::FindArtifacts { id: i, n: 1, patterns, since, .. }
                if *i == id && patterns == &vec!["reports/*.pdf".to_owned()] && *since == run.started
        )));
        // A second poll with the same exit changes nothing more.
        let effects = core.dispatch(
            AppAction::HostListed(vec![exited(id, Some(0))]),
            Clock::at(10_000),
        );
        assert!(effects.is_empty());
        let effects = core.dispatch(
            AppAction::ArtifactsFound {
                id,
                n: 1,
                paths: vec!["/tmp/proj/reports/a.pdf".into()],
            },
            Clock::at(11_000),
        );
        assert_eq!(saves(&effects), 1);
        assert_eq!(
            core.session(id).unwrap().last_run().unwrap().artifacts,
            vec![PathBuf::from("/tmp/proj/reports/a.pdf")]
        );
    }

    #[test]
    fn a_run_whose_pane_is_gone_closes_without_a_code_and_no_outputs_means_no_search() {
        let (mut core, _, ids) = with_records(&[SessionKind::Command], |_| None);
        let id = ids[0];
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(5_000));
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(5_100));
        let effects = core.dispatch(AppAction::HostListed(vec![]), Clock::at(7_000));
        let run = core.session(id).unwrap().last_run().unwrap().clone();
        assert_eq!(run.ended, Some(Clock::at(7_000).wall));
        assert_eq!(run.exit, None);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::FindArtifacts { .. }))
        );
    }

    #[test]
    fn only_the_last_runs_are_kept_and_the_older_logs_are_removed() {
        let (mut core, _, ids) = with_records(&[SessionKind::Command], |_| None);
        let id = ids[0];
        let mut removed = Vec::new();
        for i in 0..=RUNS_KEPT {
            let at = 1_000 * (u64::try_from(i).unwrap() + 1);
            let effects = core.dispatch(AppAction::RestartSession(id), Clock::at(at));
            removed.extend(effects.iter().filter_map(|e| match e {
                Effect::RemoveLog(name) => Some(name.clone()),
                _ => None,
            }));
            core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(at + 1));
            core.dispatch(
                AppAction::HostListed(vec![exited(id, Some(0))]),
                Clock::at(at + 500),
            );
        }
        let runs = &core.session(id).unwrap().runs;
        assert_eq!(runs.len(), RUNS_KEPT);
        assert_eq!(runs.first().unwrap().n, 2);
        assert_eq!(removed, vec![format!("{}-r1.vt", id.host_name())]);
    }

    #[test]
    fn a_new_command_carries_its_output_patterns_and_they_can_be_changed() {
        let (mut core, pid, _) = with_records(&[], |_| None);
        core.dispatch(
            AppAction::NewSession {
                project: pid,
                name: "report".into(),
                kind: SessionKind::Command,
                cwd: "/tmp/proj".into(),
                launch: Launch::Command {
                    command: "make report".into(),
                    shell: "/bin/zsh".into(),
                },
                outputs: vec!["out/*.pdf".into()],
            },
            Clock::at(1),
        );
        let id = core.workspace(pid).unwrap().sessions[0].id;
        assert_eq!(
            core.session(id).unwrap().outputs,
            vec!["out/*.pdf".to_owned()]
        );
        let effects = core.dispatch(AppAction::SetOutputs(id, vec!["a.md".into()]), Clock::at(2));
        assert_eq!(saves(&effects), 1);
        assert_eq!(core.session(id).unwrap().outputs, vec!["a.md".to_owned()]);
    }
}

// --- the hand controller

/// A set of an agent (left) and a shell (right), shown.
fn controller_set(
    core: &mut AppCore,
    agent_id: RecordId,
    shell_id: RecordId,
) -> super::model::SetId {
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::Session(agent_id)),
            columns: 24,
        },
        Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    core.dispatch(
        AppAction::AddToWorkingSet {
            set,
            target: PinTarget::Session(shell_id),
            columns: 24,
        },
        Clock::at(1),
    );
    core.dispatch(AppAction::ShowWorkingSet(set), Clock::at(1));
    set
}

fn press(core: &mut AppCore, button: Button, down: bool, at: u64) {
    core.dispatch(
        AppAction::Controller(ControllerEvent::Button { button, down }),
        Clock::at(at),
    );
}

/// The stick let go: the device reports it, and until then a stick
/// that picked a menu slice counts for nothing.
fn centre(core: &mut AppCore, at: u64) {
    core.dispatch(
        AppAction::Controller(ControllerEvent::StickCentred),
        Clock::at(at),
    );
}

fn flick(core: &mut AppCore, direction: Direction, at: u64) {
    core.dispatch(
        AppAction::Controller(ControllerEvent::Flick(direction)),
        Clock::at(at),
    );
}

#[test]
fn the_stick_moves_the_selection_and_so_does_the_keyboard() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |s| Some(running(s.id)));
    let (agent_id, shell_id) = (ids[0], ids[1]);
    let set = controller_set(&mut core, agent_id, shell_id);
    let (left, right) = (PinTarget::Session(agent_id), PinTarget::Session(shell_id));
    assert_eq!(
        core.active_card(set),
        Some(left.clone()),
        "with nothing chosen the top-left card is selected"
    );
    flick(&mut core, Direction::Right, 4);
    assert_eq!(core.active_card(set), Some(right.clone()));
    flick(&mut core, Direction::Right, 5);
    assert_eq!(
        core.active_card(set),
        Some(right.clone()),
        "no wrap at the edge"
    );
    flick(&mut core, Direction::Left, 6);
    assert_eq!(core.active_card(set), Some(left.clone()));
    core.dispatch(AppAction::StepCard(Direction::Right), Clock::at(7));
    assert_eq!(core.active_card(set), Some(right.clone()));
    core.dispatch(AppAction::StepCard(Direction::Left), Clock::at(7));
    assert_eq!(core.active_card(set), Some(left.clone()));
    // A click picks a card too, and a card that leaves the set gives
    // the selection back to the top-left one.
    core.dispatch(
        AppAction::ActivateCard {
            set,
            target: right.clone(),
        },
        Clock::at(8),
    );
    assert_eq!(core.active_card(set), Some(right.clone()));
    core.dispatch(AppAction::RemoveSession(shell_id), Clock::at(9));
    assert_eq!(core.active_card(set), Some(left));
}

#[test]
fn c_holds_the_selected_agent_open_for_dictation() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |s| Some(running(s.id)));
    let (agent_id, shell_id) = (ids[0], ids[1]);
    let set = controller_set(&mut core, agent_id, shell_id);
    assert_eq!(core.hold_listen(), None);
    press(&mut core, Button::C, true, 2);
    assert_eq!(core.hold_listen(), Some(agent_id));
    // Moving the selection while C is down does not move the listener.
    flick(&mut core, Direction::Right, 4);
    assert_eq!(core.hold_listen(), Some(agent_id));
    press(&mut core, Button::C, false, 5);
    assert_eq!(core.hold_listen(), None);
    // The shell is selected now: nothing to dictate into, and a notice says so.
    assert_eq!(core.active_card(set), Some(PinTarget::Session(shell_id)));
    press(&mut core, Button::C, true, 7);
    assert_eq!(core.hold_listen(), None);
    assert_eq!(
        core.notice().map(|n| n.text.clone()),
        Some("No agent selected to listen into".to_owned())
    );
    press(&mut core, Button::C, false, 8);
    // On a session's own page C holds that session.
    core.dispatch(AppAction::ShowSession(agent_id), Clock::at(9));
    press(&mut core, Button::C, true, 10);
    assert_eq!(core.hold_listen(), Some(agent_id));
    // Losing the device lets go of everything.
    core.dispatch(
        AppAction::Controller(ControllerEvent::Connected(false)),
        Clock::at(11),
    );
    assert_eq!(core.hold_listen(), None);
    assert!(!core.controller_connected());
}

#[test]
fn controller_lines_parse_to_events_and_the_rest_are_ignored() {
    assert_eq!(
        ControllerEvent::parse("Z1\n"),
        Some(ControllerEvent::Button {
            button: Button::Z,
            down: true
        })
    );
    assert_eq!(
        ControllerEvent::parse("SL"),
        Some(ControllerEvent::Flick(Direction::Left))
    );
    assert_eq!(
        ControllerEvent::parse("S0"),
        Some(ControllerEvent::StickCentred)
    );
    assert_eq!(ControllerEvent::parse("P"), None);
    assert_eq!(ControllerEvent::parse("# nunchuk error"), None);
}

#[test]
fn z_holds_a_radial_menu_on_the_selected_card_and_letting_go_picks_the_slice() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |s| Some(running(s.id)));
    let (agent_id, shell_id) = (ids[0], ids[1]);
    let set = controller_set(&mut core, agent_id, shell_id);
    assert!(core.radial_menu().is_none());
    press(&mut core, Button::Z, true, 2000);
    let menu = core.radial_menu().expect("the menu is open");
    assert_eq!((menu.target, menu.highlighted), (agent_id, None));
    // The stick points at slices instead of moving the selection.
    flick(&mut core, Direction::Right, 3000);
    assert_eq!(
        core.radial_menu().unwrap().highlighted,
        Some(Direction::Right)
    );
    assert_eq!(core.active_card(set), Some(PinTarget::Session(agent_id)));
    centre(&mut core, 4000);
    assert_eq!(core.radial_menu().unwrap().highlighted, None);
    // Letting go on nothing does nothing.
    press(&mut core, Button::Z, false, 5000);
    centre(&mut core, 5001);
    assert!(core.radial_menu().is_none());
    assert_eq!(core.view(), View::WorkingSet(set));
    // Up is View and Left is Terminal: requests for the UI.
    press(&mut core, Button::Z, true, 6000);
    flick(&mut core, Direction::Up, 7000);
    press(&mut core, Button::Z, false, 8000);
    centre(&mut core, 8001);
    assert_eq!(
        core.take_ui_requests(),
        vec![UiRequest::ViewAnswer(agent_id)]
    );
    press(&mut core, Button::Z, true, 9000);
    flick(&mut core, Direction::Left, 10000);
    press(&mut core, Button::Z, false, 11000);
    centre(&mut core, 11001);
    assert_eq!(core.take_ui_requests(), vec![UiRequest::Terminal(agent_id)]);
    assert!(core.take_ui_requests().is_empty(), "taken once");
    // Down is Stop: Escape to the pane.
    press(&mut core, Button::Z, true, 12000);
    flick(&mut core, Direction::Down, 13000);
    let e = core.dispatch(
        AppAction::Controller(ControllerEvent::Button {
            button: Button::Z,
            down: false,
        }),
        Clock::at(14000),
    );
    assert!(
        e.iter()
            .any(|e| matches!(e, Effect::SendKeys { bytes, .. } if bytes == &[0x1b]))
    );
    centre(&mut core, 14001);
    // Right is Open.
    press(&mut core, Button::Z, true, 15000);
    flick(&mut core, Direction::Right, 16000);
    press(&mut core, Button::Z, false, 17000);
    centre(&mut core, 17001);
    assert_eq!(core.view(), View::Session(agent_id));
    // On the session's page Z opens the session menu; on the
    // switchboard nothing.
    press(&mut core, Button::Z, true, 18000);
    assert_eq!(core.radial_menu().map(|m| m.kind), Some(MenuKind::Session));
    press(&mut core, Button::Z, false, 19000);
    centre(&mut core, 19001);
    core.dispatch(AppAction::ShowSwitchboard, Clock::at(20000));
    press(&mut core, Button::Z, true, 21000);
    assert!(core.radial_menu().is_none());
    press(&mut core, Button::Z, false, 22000);
    centre(&mut core, 22001);
}

#[test]
fn a_double_press_of_c_latches_listening_and_the_next_press_stops_it() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |s| Some(running(s.id)));
    let (agent_id, shell_id) = (ids[0], ids[1]);
    controller_set(&mut core, agent_id, shell_id);
    // Press, release: a hold. Press again inside the window: latched.
    press(&mut core, Button::C, true, 1_000);
    assert_eq!(
        (core.hold_listen(), core.listen_presses()),
        (Some(agent_id), 1)
    );
    press(&mut core, Button::C, false, 1_100);
    assert_eq!(core.hold_listen(), None);
    press(&mut core, Button::C, true, 1_300);
    assert_eq!(
        (core.hold_listen(), core.listen_presses()),
        (Some(agent_id), 2)
    );
    press(&mut core, Button::C, false, 1_400);
    assert_eq!(core.hold_listen(), Some(agent_id), "latched on");
    assert_eq!(
        core.notice().map(|n| n.text.clone()),
        Some("Listening stays on; press C to stop".to_owned())
    );
    // A single press later turns it off: down is a fresh press, up lets go.
    press(&mut core, Button::C, true, 5_000);
    assert_eq!(
        (core.hold_listen(), core.listen_presses()),
        (Some(agent_id), 3)
    );
    press(&mut core, Button::C, false, 5_100);
    assert_eq!(core.hold_listen(), None);
    // The device repeats the button states once a second: a repeated
    // release is not a release. Latch again and let the heartbeat come.
    press(&mut core, Button::C, true, 6_000);
    press(&mut core, Button::C, false, 6_100);
    press(&mut core, Button::C, true, 6_300);
    press(&mut core, Button::C, false, 6_400);
    assert_eq!(core.hold_listen(), Some(agent_id));
    press(&mut core, Button::C, false, 7_400);
    press(&mut core, Button::Z, false, 7_400);
    assert_eq!(
        core.hold_listen(),
        Some(agent_id),
        "the heartbeat changed nothing"
    );
    press(&mut core, Button::C, true, 8_000);
    press(&mut core, Button::C, false, 8_100);
    assert_eq!(core.hold_listen(), None);
    // Two presses far apart are two holds.
    press(&mut core, Button::C, true, 9_000);
    press(&mut core, Button::C, false, 9_100);
    press(&mut core, Button::C, true, 9_600);
    press(&mut core, Button::C, false, 9_700);
    assert_eq!(core.hold_listen(), None);
}

#[test]
fn c_on_a_file_card_holds_it_for_the_stick_to_scroll() {
    let (mut core, pid, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let agent_id = ids[0];
    let file = PinTarget::File(pid, "README.md".into());
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(file.clone()),
            columns: 24,
        },
        Clock::at(1),
    );
    let set = core.working_sets()[0].id;
    core.dispatch(
        AppAction::AddToWorkingSet {
            set,
            target: PinTarget::Session(agent_id),
            columns: 24,
        },
        Clock::at(1),
    );
    core.dispatch(AppAction::ShowWorkingSet(set), Clock::at(1));
    assert_eq!(core.active_card(set), Some(file.clone()));
    assert_eq!(core.scroll_hold(), None);
    press(&mut core, Button::C, true, 2);
    assert_eq!(core.scroll_hold(), Some((&file, None)));
    assert_eq!(core.hold_listen(), None, "a file is not listened into");
    // The stick scrolls instead of moving the selection.
    flick(&mut core, Direction::Right, 3);
    assert_eq!(core.scroll_hold(), Some((&file, Some(Direction::Right))));
    assert_eq!(core.active_card(set), Some(file.clone()));
    centre(&mut core, 4);
    assert_eq!(core.scroll_hold(), Some((&file, None)));
    press(&mut core, Button::C, false, 5);
    assert_eq!(core.scroll_hold(), None);
    flick(&mut core, Direction::Right, 6);
    assert_eq!(core.active_card(set), Some(PinTarget::Session(agent_id)));
}

#[test]
fn a_double_press_of_z_is_escape_and_opens_no_menu() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |s| Some(running(s.id)));
    let (agent_id, shell_id) = (ids[0], ids[1]);
    controller_set(&mut core, agent_id, shell_id);
    press(&mut core, Button::Z, true, 1_000);
    press(&mut core, Button::Z, false, 1_100);
    assert!(core.take_ui_requests().is_empty());
    press(&mut core, Button::Z, true, 1_300);
    assert!(
        core.radial_menu().is_none(),
        "the second press is not a menu"
    );
    assert_eq!(core.take_ui_requests(), vec![UiRequest::Escape]);
    press(&mut core, Button::Z, false, 1_400);
    assert!(
        core.take_ui_requests().is_empty(),
        "letting go picks nothing"
    );
    // Far apart, each press is a menu again.
    press(&mut core, Button::Z, true, 5_000);
    assert!(core.radial_menu().is_some());
    press(&mut core, Button::Z, false, 5_100);
}

#[test]
fn dwelling_on_a_slice_picks_it_before_z_is_let_go() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |s| Some(running(s.id)));
    let (agent_id, shell_id) = (ids[0], ids[1]);
    controller_set(&mut core, agent_id, shell_id);
    press(&mut core, Button::Z, true, 1_000);
    flick(&mut core, Direction::Up, 1_100);
    core.dispatch(AppAction::Tick, Clock::at(1_400));
    let menu = core.radial_menu().expect("still open under the dwell");
    assert!(
        menu.progress() > 0.5 && menu.progress() < 0.7,
        "{}",
        menu.progress()
    );
    assert!(core.take_ui_requests().is_empty());
    // Moving to another slice starts the dwell over.
    flick(&mut core, Direction::Left, 1_500);
    core.dispatch(AppAction::Tick, Clock::at(1_700));
    assert!(core.radial_menu().is_some());
    core.dispatch(AppAction::Tick, Clock::at(2_000));
    assert!(core.radial_menu().is_none(), "the dwell picked it");
    assert_eq!(core.take_ui_requests(), vec![UiRequest::Terminal(agent_id)]);
    // Z is still held; letting go now picks nothing more.
    press(&mut core, Button::Z, false, 2_500);
    assert!(core.take_ui_requests().is_empty());
}

#[test]
fn a_sessions_radial_menu_goes_back_pops_out_and_toggles_the_pane() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let id = ids[0];
    core.dispatch(AppAction::ShowSession(id), Clock::at(1));
    press(&mut core, Button::Z, true, 1_000);
    let menu = core.radial_menu().expect("open on the session page");
    assert_eq!(menu.kind, MenuKind::Session);
    assert_eq!(menu.label(Direction::Up), "Pop out");
    assert_eq!(menu.label(Direction::Right), "Back");
    flick(&mut core, Direction::Left, 1_100);
    press(&mut core, Button::Z, false, 1_200);
    centre(&mut core, 1201);
    assert_eq!(core.take_ui_requests(), vec![UiRequest::ToggleTerminal]);
    press(&mut core, Button::Z, true, 3_000);
    flick(&mut core, Direction::Up, 3_100);
    press(&mut core, Button::Z, false, 3_200);
    centre(&mut core, 3201);
    assert!(core.popped_out(id));
    press(&mut core, Button::Z, true, 5_000);
    flick(&mut core, Direction::Right, 5_100);
    press(&mut core, Button::Z, false, 5_200);
    centre(&mut core, 5201);
    assert_ne!(core.view(), View::Session(id), "Back left the page");
}

#[test]
fn the_stick_is_read_for_scrolling_except_while_a_menu_has_it() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let id = ids[0];
    core.dispatch(AppAction::ShowSession(id), Clock::at(1));
    assert_eq!(core.stick(), None);
    flick(&mut core, Direction::Down, 100);
    assert_eq!(core.stick(), Some(Direction::Down));
    press(&mut core, Button::Z, true, 1_000);
    assert_eq!(core.stick(), None, "the menu has the stick");
    press(&mut core, Button::Z, false, 1_100);
    assert_eq!(core.stick(), Some(Direction::Down));
    centre(&mut core, 1_200);
    assert_eq!(core.stick(), None);
}

#[test]
fn on_a_session_page_left_and_right_ask_for_a_jump_between_messages() {
    let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
    let id = ids[0];
    core.dispatch(AppAction::ShowSession(id), Clock::at(1));
    flick(&mut core, Direction::Left, 100);
    centre(&mut core, 200);
    flick(&mut core, Direction::Right, 300);
    assert_eq!(
        core.take_ui_requests(),
        vec![
            UiRequest::JumpMessage { id, back: true },
            UiRequest::JumpMessage { id, back: false }
        ]
    );
    // Up and down are for scrolling, not a jump.
    flick(&mut core, Direction::Down, 400);
    assert!(core.take_ui_requests().is_empty());
}

#[test]
fn a_stick_still_held_from_a_menu_pick_moves_nothing_until_it_comes_back() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |s| Some(running(s.id)));
    let (agent_id, shell_id) = (ids[0], ids[1]);
    let set = controller_set(&mut core, agent_id, shell_id);
    // Open the session from the menu with the stick to the right...
    press(&mut core, Button::Z, true, 1_000);
    flick(&mut core, Direction::Right, 1_100);
    press(&mut core, Button::Z, false, 1_200);
    assert_eq!(core.view(), View::Session(agent_id));
    // ...and keep holding it: the device repeats the flick, which on the
    // session page would be a jump; it is not one, and no scrolling.
    flick(&mut core, Direction::Right, 1_500);
    assert!(core.take_ui_requests().is_empty());
    assert_eq!(core.stick(), None);
    // Let go, then a fresh flick counts.
    centre(&mut core, 1_600);
    flick(&mut core, Direction::Right, 1_700);
    assert_eq!(
        core.take_ui_requests(),
        vec![UiRequest::JumpMessage {
            id: agent_id,
            back: false
        }]
    );
    // Same going Back: the selection on the working set stays put.
    centre(&mut core, 2_000);
    press(&mut core, Button::Z, true, 3_000);
    flick(&mut core, Direction::Right, 3_100);
    press(&mut core, Button::Z, false, 3_200);
    assert_eq!(core.view(), View::WorkingSet(set));
    flick(&mut core, Direction::Right, 3_500);
    assert_eq!(core.active_card(set), Some(PinTarget::Session(agent_id)));
}

// --- rule sets: sessions active in the last N hours

const HOUR_MS: u64 = 3_600_000;

fn recent_set(core: &mut AppCore, hours: u32, at: u64) -> SetId {
    core.dispatch(
        AppAction::NewRuleSet {
            name: None,
            rule: SetRule::recent(hours),
        },
        Clock::at(at),
    );
    core.working_sets().last().unwrap().id
}

#[test]
fn the_rail_lists_rule_sets_before_hand_sets_in_record_order() {
    let mut core = AppCore::new();
    let a = new_set(&mut core, 1);
    let r1 = recent_set(&mut core, 24, 2);
    let b = new_set(&mut core, 3);
    let r2 = recent_set(&mut core, 48, 4);
    let rail: Vec<SetId> = core
        .working_sets_in_rail_order()
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(rail, vec![r1, r2, a, b]);
    let record: Vec<SetId> = core.working_sets().iter().map(|s| s.id).collect();
    assert_eq!(record, vec![a, r1, b, r2]);
}

fn tick(core: &mut AppCore, at: u64) -> Vec<Effect> {
    core.dispatch(AppAction::Tick, Clock::at(at))
}

fn members(core: &AppCore, set: SetId) -> Vec<RecordId> {
    core.rule_members(set).to_vec()
}

/// A running pane that last printed at `at_ms`.
fn printed(id: RecordId, at_ms: u64) -> HostStatus {
    HostStatus {
        last_activity: Some(Clock::at(at_ms).wall),
        ..running(id)
    }
}

/// A hook event aimed at `id` by its record id.
fn hook(id: RecordId, kind: EventKind, at_ms: u64) -> AppAction {
    AppAction::Events(vec![SessionEvent {
        source: None,
        record_id: Some(id),
        ..event(kind, at_ms)
    }])
}

fn dismiss(core: &mut AppCore, set: SetId, record: RecordId, at: u64) -> Vec<Effect> {
    core.dispatch(AppAction::DismissFromSet { set, record }, Clock::at(at))
}

#[test]
fn a_recent_set_follows_activity() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell, SessionKind::Shell], |_| None);
    let set = recent_set(&mut core, 1, 1_000);
    assert_eq!(core.view(), View::WorkingSet(set));
    assert_eq!(core.working_set(set).unwrap().name, "Recent sessions");
    tick(&mut core, 2_000);
    // Both were launched at the same instant: ties go by id.
    let mut by_id = ids.clone();
    by_id.sort();
    assert_eq!(members(&core, set), by_id);
    // Pane output moves one ahead.
    core.dispatch(
        AppAction::HostListed(vec![printed(ids[1], 30 * 60_000)]),
        Clock::at(30 * 60_000),
    );
    tick(&mut core, 30 * 60_000);
    assert_eq!(members(&core, set), vec![ids[1], ids[0]]);
    // An hour with nothing from the first: it leaves.
    tick(&mut core, 61 * 60_000);
    assert_eq!(members(&core, set), vec![ids[1]]);
    tick(&mut core, 91 * 60_000);
    assert!(members(&core, set).is_empty());
    // Output brings it back.
    core.dispatch(
        AppAction::HostListed(vec![printed(ids[0], 95 * 60_000)]),
        Clock::at(95 * 60_000),
    );
    tick(&mut core, 95 * 60_000);
    assert_eq!(members(&core, set), vec![ids[0]]);
    // The cards are laid out in that order, one size each.
    let ws = core.working_set(set).unwrap();
    let cards = core.set_cards(ws, 24);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].target, PinTarget::Session(ids[0]));
    assert_eq!((cards[0].rect.w, cards[0].rect.h), (10, 8));
    assert_eq!(core.working_set_sessions(set), vec![ids[0]]);
}

#[test]
fn a_dismissed_session_stays_off_until_it_is_active_again() {
    let (mut core, _, ids) = with_records(&[agent()], |r| Some(running(r.id)));
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    assert_eq!(members(&core, set), vec![id]);
    let effects = dismiss(&mut core, set, id, 3_000);
    assert!(effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    tick(&mut core, 4_000);
    assert!(members(&core, set).is_empty());
    tick(&mut core, HOUR_MS);
    assert!(members(&core, set).is_empty());
    core.dispatch(
        hook(id, EventKind::PromptSubmitted, HOUR_MS + 1_000),
        Clock::at(HOUR_MS + 1_000),
    );
    tick(&mut core, HOUR_MS + 2_000);
    assert_eq!(members(&core, set), vec![id]);
}

#[test]
fn an_end_after_a_kill_does_not_undo_the_dismissal() {
    let (mut core, _, ids) = with_records(&[agent()], |r| Some(running(r.id)));
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    core.dispatch(AppAction::KillSession(id), Clock::at(10_000));
    dismiss(&mut core, set, id, 10_000);
    core.dispatch(
        hook(id, EventKind::SessionEnded { reason: None }, 12_000),
        Clock::at(12_000),
    );
    core.dispatch(AppAction::HostListed(vec![]), Clock::at(13_000));
    tick(&mut core, 14_000);
    assert!(members(&core, set).is_empty());
    let d = &core.working_set(set).unwrap().dismissed[0];
    assert_eq!(d.at, Clock::at(12_000).wall);
    core.dispatch(
        hook(id, EventKind::PromptSubmitted, 20_000),
        Clock::at(20_000),
    );
    tick(&mut core, 21_000);
    assert_eq!(members(&core, set), vec![id]);
}

#[test]
fn kill_and_dismiss_kills_the_pane_and_the_end_does_not_bring_it_back() {
    let (mut core, _, ids) = with_records(&[agent()], |r| Some(running(r.id)));
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    let effects = core.dispatch(
        AppAction::KillAndDismiss { set, record: id },
        Clock::at(10_000),
    );
    assert!(effects.iter().any(|e| matches!(e, Effect::Kill(_))));
    assert!(effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    assert!(members(&core, set).is_empty());
    core.dispatch(
        hook(id, EventKind::SessionEnded { reason: None }, 12_000),
        Clock::at(12_000),
    );
    core.dispatch(AppAction::HostListed(vec![]), Clock::at(13_000));
    tick(&mut core, 14_000);
    assert!(members(&core, set).is_empty());
}

#[test]
fn a_new_rule_sets_hours_are_clamped() {
    let (mut core, _, _) = with_records(&[SessionKind::Shell], |_| None);
    let low = recent_set(&mut core, 0, 1_000);
    let high = recent_set(&mut core, 10_000, 1_000);
    assert_eq!(
        core.working_set(low).unwrap().rule,
        Some(SetRule::recent(1))
    );
    assert_eq!(
        core.working_set(high).unwrap().rule,
        Some(SetRule::recent(720))
    );
}

#[test]
fn a_live_pane_without_output_leaves_the_window() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |r| Some(running(r.id)));
    let set = recent_set(&mut core, 1, 1_000);
    tick(&mut core, 2_000);
    assert_eq!(members(&core, set), vec![ids[0]]);
    core.dispatch(
        AppAction::HostListed(vec![printed(ids[0], 1_000)]),
        Clock::at(61 * 60_000),
    );
    tick(&mut core, 61 * 60_000);
    assert!(members(&core, set).is_empty());
}

#[test]
fn widening_the_hours_brings_back_quiet_sessions() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let set = recent_set(&mut core, 1, 1_000);
    tick(&mut core, 2 * HOUR_MS);
    assert!(members(&core, set).is_empty());
    let effects = core.dispatch(
        AppAction::SetRuleHours { set, hours: 48 },
        Clock::at(2 * HOUR_MS),
    );
    assert!(effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    assert_eq!(members(&core, set), vec![ids[0]]);
    let hours = |core: &AppCore| core.working_set(set).unwrap().rule;
    for (asked, kept) in [(0, 1), (10_000, 720), (48, 48)] {
        core.dispatch(
            AppAction::SetRuleHours { set, hours: asked },
            Clock::at(2 * HOUR_MS),
        );
        assert_eq!(hours(&core), Some(SetRule::recent(kept)));
    }
    // A hand set has no hours to change.
    let hand = new_set(&mut core, 3);
    let effects = core.dispatch(
        AppAction::SetRuleHours {
            set: hand,
            hours: 5,
        },
        Clock::at(4),
    );
    assert!(!effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    assert_eq!(core.working_set(hand).unwrap().rule, None);
}

#[test]
fn a_tick_never_saves_views() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell, SessionKind::Shell], |_| None);
    let set = recent_set(&mut core, 1, 1_000);
    let mut effects = Vec::new();
    for minute in 0..120 {
        let at = minute * 60_000 + 1_000;
        let id = ids[usize::try_from(minute % 2).unwrap()];
        if minute < 60 {
            core.dispatch(AppAction::HostListed(vec![printed(id, at)]), Clock::at(at));
        }
        effects.extend(tick(&mut core, at));
    }
    assert!(members(&core, set).is_empty());
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::SaveViews(_))),
        "{effects:?}"
    );
}

#[test]
fn a_rule_set_refuses_pins() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    let views = core.working_sets().to_vec();
    for action in [
        AppAction::AddToWorkingSet {
            set,
            target: PinTarget::Session(ids[0]),
            columns: 24,
        },
        AppAction::PlacePin {
            set,
            target: PinTarget::Session(ids[0]),
            rect: GridRect {
                x: 0,
                y: 0,
                w: 10,
                h: 8,
            },
        },
    ] {
        let effects = core.dispatch(action.clone(), Clock::at(3_000));
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::SaveViews(_))),
            "{action:?}"
        );
    }
    assert_eq!(core.working_sets(), &views[..]);
    assert!(core.sets_holding(&PinTarget::Session(ids[0])).is_empty());
}

#[test]
fn rule_sets_keep_to_their_space() {
    let (mut core, _, _, [sa, _]) = two_spaces();
    let set = recent_set(&mut core, 24, 1_000);
    assert_eq!(core.working_set(set).unwrap().space, SpaceId::DEFAULT);
    tick(&mut core, 2_000);
    assert_eq!(members(&core, set), vec![sa]);
}

#[test]
fn a_global_rule_set_covers_every_workspace() {
    let (mut core, _, _, [sa, sb]) = two_spaces();
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(1));
    let set = recent_set(&mut core, 24, 1_000);
    assert_eq!(core.working_set(set).unwrap().space, SpaceId::GLOBAL);
    core.dispatch(
        AppAction::HostListed(vec![printed(sa, 2_000), printed(sb, 3_000)]),
        Clock::at(3_000),
    );
    tick(&mut core, 4_000);
    assert_eq!(members(&core, set), vec![sb, sa]);
}

#[test]
fn moving_a_rule_set_keeps_its_rule() {
    let (mut core, b, _, [sa, sb]) = two_spaces();
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    dismiss(&mut core, set, sa, 3_000);
    let before = core.working_set(set).unwrap().clone();
    core.dispatch(AppAction::MoveSetToSpace(set, b), Clock::at(4_000));
    let after = core.working_set(set).unwrap();
    assert_eq!(after.space, b);
    assert_eq!(after.rule, before.rule);
    assert_eq!(after.dismissed, before.dismissed);
    // The move itself brings the new space's sessions in, before a tick.
    assert_eq!(members(&core, set), vec![sb]);
}

#[test]
fn a_cloned_rule_set_has_members_before_a_tick() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: Some(set),
            with: None,
            columns: 24,
        },
        Clock::at(3_000),
    );
    let clone = core.working_sets().last().unwrap().id;
    assert_ne!(clone, set);
    assert_eq!(members(&core, clone), vec![ids[0]]);
}

#[test]
fn an_exited_pane_keeps_its_last_output() {
    let (mut core, _, ids) = with_records(&[SessionKind::Service], |r| Some(running(r.id)));
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    let printed_at = 30 * HOUR_MS;
    core.dispatch(
        AppAction::HostListed(vec![printed(id, printed_at)]),
        Clock::at(printed_at),
    );
    tick(&mut core, printed_at + 60_000);
    assert_eq!(members(&core, set), vec![id]);
    // It crashes a minute later: tmux keeps the time of its last output.
    let dead = HostStatus {
        liveness: Liveness::Exited { code: Some(1) },
        ..printed(id, printed_at)
    };
    core.dispatch(
        AppAction::HostListed(vec![dead]),
        Clock::at(printed_at + 2 * 60_000),
    );
    tick(&mut core, printed_at + 3 * 60_000);
    assert_eq!(members(&core, set), vec![id]);
    assert_eq!(core.last_active(id), Some(Clock::at(printed_at).wall));
    // And leaves once the window has passed since that output.
    tick(&mut core, printed_at + 25 * HOUR_MS);
    assert!(members(&core, set).is_empty());
}

#[test]
fn a_killed_pane_keeps_its_last_output() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |r| Some(running(r.id)));
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    let printed_at = 30 * HOUR_MS;
    core.dispatch(
        AppAction::HostListed(vec![printed(id, printed_at)]),
        Clock::at(printed_at),
    );
    let effects = core.dispatch(AppAction::KillSession(id), Clock::at(printed_at + 60_000));
    assert!(effects.iter().any(|e| matches!(e, Effect::Kill(_))));
    assert!(effects.iter().any(|e| matches!(e, Effect::Save(_))));
    // The kill took the pane, and its status, with it.
    core.dispatch(
        AppAction::HostListed(vec![]),
        Clock::at(printed_at + 2 * 60_000),
    );
    tick(&mut core, printed_at + 3 * 60_000);
    assert_eq!(members(&core, set), vec![id]);
    assert_eq!(core.last_active(id), Some(Clock::at(printed_at).wall));
}

#[test]
fn a_pane_lost_with_its_server_keeps_its_last_output() {
    let (mut core, _, ids) = with_records(&[SessionKind::Service], |r| Some(running(r.id)));
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    let printed_at = 30 * HOUR_MS;
    core.dispatch(
        AppAction::HostListed(vec![printed(id, printed_at)]),
        Clock::at(printed_at),
    );
    let effects = core.dispatch(
        AppAction::HostListed(vec![]),
        Clock::at(printed_at + 60_000),
    );
    assert!(effects.iter().any(|e| matches!(e, Effect::Save(_))));
    tick(&mut core, printed_at + 2 * 60_000);
    assert_eq!(members(&core, set), vec![id]);
    assert_eq!(core.last_active(id), Some(Clock::at(printed_at).wall));
}

#[test]
fn dismissals_of_removed_sessions_are_pruned() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    assert_eq!(core.working_sets().len(), 1);
    tick(&mut core, 2_000);
    dismiss(&mut core, set, id, 3_000);
    assert_eq!(core.working_set(set).unwrap().dismissed.len(), 1);
    let effects = core.dispatch(AppAction::RemoveSession(id), Clock::at(4_000));
    assert!(effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    assert!(core.working_set(set).unwrap().dismissed.is_empty());
    let mut later = Vec::new();
    for at in [
        5_000,
        4_000 + u64::try_from(UNDO_WINDOW.as_millis()).unwrap() + 1_000,
    ] {
        later.extend(tick(&mut core, at));
    }
    assert!(core.session(id).is_none());
    assert!(core.working_set(set).unwrap().dismissed.is_empty());
    assert!(!later.iter().any(|e| matches!(e, Effect::SaveViews(_))));
}

#[test]
fn undo_restores_a_dismissal() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    dismiss(&mut core, set, id, 3_000);
    let dismissed = core.working_set(set).unwrap().dismissed.clone();
    core.dispatch(AppAction::RemoveSession(id), Clock::at(4_000));
    core.dispatch(AppAction::UndoRemove(id), Clock::at(5_000));
    tick(&mut core, 6_000);
    assert!(core.session(id).is_some());
    assert_eq!(core.working_set(set).unwrap().dismissed, dismissed);
    assert!(members(&core, set).is_empty());
}

// --- rule set filters: Dispatch's unattended sessions and kinds

fn sorted(mut ids: Vec<RecordId>) -> Vec<RecordId> {
    ids.sort();
    ids
}

fn mark(core: &mut AppCore, id: RecordId, role: Option<DispatchRole>) {
    core.edit_session(id, &mut crate::core::action::Out::default(), |s| {
        s.dispatch_role = role;
    });
}

fn rule_of(core: &AppCore, set: SetId) -> SetRule {
    core.working_set(set).unwrap().rule.unwrap()
}

/// Seven sessions in one window: an unattended stage agent, an
/// unattended lane service, the runner (named only in settings), an
/// attended held stage, an attended supervisor, the console and one
/// made by hand. The held stage and the hand-made one carry a worker's
/// op, which membership never reads.
#[test]
fn a_recent_set_hides_dispatchs_unattended_sessions_until_shown() {
    let kinds = [
        agent(),
        SessionKind::Service,
        SessionKind::Shell,
        agent(),
        agent(),
        SessionKind::Shell,
        SessionKind::Shell,
    ];
    let (mut core, _, ids) = with_records(&kinds, |_| None);
    let [stage, service, runner, held, supervisor, console, by_hand] = ids[..] else {
        unreachable!()
    };
    mark(&mut core, stage, Some(DispatchRole::Unattended));
    mark(&mut core, service, Some(DispatchRole::Unattended));
    mark(&mut core, held, Some(DispatchRole::Attended));
    mark(&mut core, supervisor, Some(DispatchRole::Attended));
    for id in [held, by_hand] {
        core.edit_session(id, &mut crate::core::action::Out::default(), |s| {
            s.op = Some("ab12cd34-0123456789".into());
        });
    }
    core.settings.dispatch_runner = Some(runner);
    core.settings.dispatch_console = Some(console);
    let set = recent_set(&mut core, 24, 1_000);
    assert_eq!(rule_of(&core, set), SetRule::DEFAULT);
    tick(&mut core, 2_000);
    assert_eq!(
        sorted(members(&core, set)),
        sorted(vec![held, supervisor, console, by_hand])
    );
    let tally = core.rule_tally(set);
    assert_eq!(tally.unattended_hidden, 3);
    assert_eq!((tally.agents, tally.shells, tally.services), (2, 2, 0));
    let effects = core.dispatch(
        AppAction::SetRuleShowUnattended { set, show: true },
        Clock::at(3_000),
    );
    assert!(effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    assert_eq!(sorted(members(&core, set)), sorted(ids.clone()));
    let tally = core.rule_tally(set);
    assert_eq!(tally.unattended_hidden, 0);
    assert_eq!(
        (tally.agents, tally.shells, tally.services, tally.commands),
        (3, 3, 1, 0)
    );
    core.dispatch(
        AppAction::SetRuleShowUnattended { set, show: false },
        Clock::at(4_000),
    );
    assert_eq!(members(&core, set).len(), 4);
}

#[test]
fn each_kind_toggle_leaves_out_only_its_kind_and_brings_it_back() {
    let kinds = [
        agent(),
        SessionKind::Shell,
        SessionKind::Service,
        SessionKind::Command,
        SessionKind::Agent(AgentKind::Codex),
    ];
    let (mut core, _, ids) = with_records(&kinds, |_| None);
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    for (at, group) in (3_000..).step_by(1_000).zip(KindGroup::ALL) {
        let effects = core.dispatch(
            AppAction::SetRuleKindShown {
                set,
                kind: group,
                show: false,
            },
            Clock::at(at),
        );
        assert!(effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
        let SetRule::Recent { hidden, .. } = rule_of(&core, set);
        assert!(hidden.hides(group));
        let expected: Vec<RecordId> = ids
            .iter()
            .zip(kinds)
            .filter(|(_, k)| KindGroup::of(*k) != group)
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(sorted(members(&core, set)), sorted(expected), "{group:?}");
        // The tally still counts the hidden kind, so its pill can say
        // what lighting it would show.
        let tally = core.rule_tally(set);
        let want = if group == KindGroup::Agents { 2 } else { 1 };
        assert_eq!(tally.count(group), want, "{group:?}");
        core.dispatch(
            AppAction::SetRuleKindShown {
                set,
                kind: group,
                show: true,
            },
            Clock::at(at + 500),
        );
        assert_eq!(members(&core, set).len(), kinds.len(), "{group:?}");
    }
    // A kind's count follows the Dispatch filter.
    mark(&mut core, ids[0], Some(DispatchRole::Unattended));
    tick(&mut core, 10_000);
    let tally = core.rule_tally(set);
    assert_eq!((tally.agents, tally.unattended_hidden), (1, 1));
    core.dispatch(
        AppAction::SetRuleShowUnattended { set, show: true },
        Clock::at(11_000),
    );
    assert_eq!(core.rule_tally(set).agents, 2);
}

#[test]
fn the_filters_survive_a_new_set_the_hours_and_a_clone_and_a_hand_set_ignores_them() {
    let (mut core, _, _) = with_records(&[SessionKind::Shell], |_| None);
    let mut hidden = HiddenKinds::default();
    hidden.set(KindGroup::Shells, true);
    let asked = SetRule::Recent {
        hours: 10_000,
        show_unattended: true,
        hidden,
    };
    core.dispatch(
        AppAction::NewRuleSet {
            name: None,
            rule: asked,
        },
        Clock::at(1_000),
    );
    let set = core.working_sets().last().unwrap().id;
    let SetRule::Recent {
        hours,
        show_unattended,
        hidden: kept,
    } = rule_of(&core, set);
    assert!(hours < 10_000, "the hours are clamped");
    assert!(show_unattended);
    assert_eq!(kept, hidden);
    core.dispatch(AppAction::SetRuleHours { set, hours: 2 }, Clock::at(2_000));
    assert_eq!(
        rule_of(&core, set),
        SetRule::Recent {
            hours: 2,
            show_unattended: true,
            hidden,
        }
    );
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: Some(set),
            with: None,
            columns: 24,
        },
        Clock::at(3_000),
    );
    let clone = core.working_sets().last().unwrap().id;
    assert_eq!(rule_of(&core, clone), rule_of(&core, set));
    let hand = new_set(&mut core, 4_000);
    let before = core.working_set(hand).unwrap().clone();
    let a = core.dispatch(
        AppAction::SetRuleShowUnattended {
            set: hand,
            show: true,
        },
        Clock::at(5_000),
    );
    let b = core.dispatch(
        AppAction::SetRuleKindShown {
            set: hand,
            kind: KindGroup::Agents,
            show: false,
        },
        Clock::at(6_000),
    );
    assert_eq!(core.working_set(hand).unwrap(), &before);
    assert!(
        !a.iter()
            .chain(&b)
            .any(|e| matches!(e, Effect::SaveViews(_)))
    );
}

#[test]
fn a_dismissal_outlives_a_kind_filter_and_new_activity_ends_it() {
    let (mut core, _, ids) = with_records(&[agent()], |r| Some(running(r.id)));
    let id = ids[0];
    let set = recent_set(&mut core, 24, 1_000);
    tick(&mut core, 2_000);
    dismiss(&mut core, set, id, 3_000);
    let shown = |show| AppAction::SetRuleKindShown {
        set,
        kind: KindGroup::Agents,
        show,
    };
    core.dispatch(shown(false), Clock::at(4_000));
    core.dispatch(shown(true), Clock::at(5_000));
    assert!(members(&core, set).is_empty(), "still dismissed");
    assert_eq!(core.working_set(set).unwrap().dismissed.len(), 1);
    core.dispatch(
        hook(id, EventKind::PromptSubmitted, 6_000),
        Clock::at(6_000),
    );
    tick(&mut core, 7_000);
    assert_eq!(members(&core, set), vec![id]);
}

#[test]
fn a_filtered_out_waiting_session_leaves_the_set_but_not_the_waiting_count() {
    let (mut core, _, ids) = with_records(&[agent(), SessionKind::Shell], |r| Some(running(r.id)));
    let (worker, shell) = (ids[0], ids[1]);
    mark(&mut core, worker, Some(DispatchRole::Unattended));
    core.dispatch(
        hook(
            worker,
            EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            1_500,
        ),
        Clock::at(1_500),
    );
    assert!(core.counts_as_waiting(worker));
    let set = recent_set(&mut core, 24, 2_000);
    tick(&mut core, 3_000);
    let ws = core.working_set(set).unwrap();
    assert_eq!(core.set_card_count(ws), 1);
    let cards = core.set_cards(ws, 24);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].target, PinTarget::Session(shell));
    assert_eq!(core.waiting_count_in(SpaceId::DEFAULT), 1);
}

#[test]
fn an_owners_clone_of_a_marked_session_is_unmarked() {
    let (mut core, id) = resumable_agent();
    mark(&mut core, id, Some(DispatchRole::Unattended));
    core.dispatch(
        AppAction::CloneSession {
            id,
            before: 1,
            prompt: "p".into(),
        },
        Clock::at(1),
    );
    core.dispatch(
        AppAction::TranscriptCloned {
            source: id,
            prompt: "p".into(),
            result: Ok(claude_handle()),
        },
        Clock::at(2),
    );
    let project = core.session(id).unwrap().project;
    let clone = core
        .workspace(project)
        .unwrap()
        .sessions
        .iter()
        .find(|s| s.id != id)
        .unwrap();
    assert_eq!(clone.dispatch_role, None);
}

/// Six shells that printed at distinct times, on a rule set laid out
/// at 30 columns: newest first, `ids[5]` is card 0.
fn six_on_a_grid() -> (AppCore, SetId, Vec<RecordId>) {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell; 6], |_| None);
    let set = recent_set(&mut core, 24, 1_000);
    let statuses = ids
        .iter()
        .zip(0u64..)
        .map(|(id, i)| printed(*id, 2_000 + i * 1_000))
        .collect();
    core.dispatch(AppAction::HostListed(statuses), Clock::at(8_000));
    core.dispatch(AppAction::ViewColumns(30), Clock::at(8_000));
    tick(&mut core, 9_000);
    let cards: Vec<RecordId> = ids.iter().rev().copied().collect();
    assert_eq!(members(&core, set), cards);
    (core, set, cards)
}

fn step(core: &mut AppCore, direction: Direction) {
    core.dispatch(AppAction::StepCard(direction), Clock::at(10_000));
}

#[test]
fn the_controller_steps_a_rule_set_across_its_grid() {
    let (mut core, set, cards) = six_on_a_grid();
    let card = |n: usize| Some(PinTarget::Session(cards[n]));
    assert_eq!(core.active_card(set), card(0));
    step(&mut core, Direction::Up);
    assert_eq!(core.active_card(set), card(0));
    step(&mut core, Direction::Down);
    assert_eq!(core.active_card(set), card(3));
    core.dispatch(
        AppAction::ActivateCard {
            set,
            target: PinTarget::Session(cards[2]),
        },
        Clock::at(5_000),
    );
    // The last card of a row does not wrap to the next.
    step(&mut core, Direction::Right);
    assert_eq!(core.active_card(set), card(2));
}

#[test]
fn a_larger_card_scale_puts_fewer_cards_on_a_row() {
    let (mut core, set, cards) = six_on_a_grid();
    core.dispatch(
        AppAction::SetRuleCardScale { set, scale: 120 },
        Clock::at(5_000),
    );
    let ws = core.working_set(set).unwrap();
    let laid = core.set_cards(ws, 30);
    assert!(laid.iter().all(|i| i.rect.w == 13));
    assert_eq!((laid[1].rect.y, laid[2].rect.y), (0, 10));
    step(&mut core, Direction::Down);
    assert_eq!(core.active_card(set), Some(PinTarget::Session(cards[2])));
}

#[test]
fn a_running_only_rule_set_leaves_out_stopped_sessions() {
    let (mut core, _, ids) = with_records(&[SessionKind::Shell, SessionKind::Shell], |_| None);
    let set = recent_set(&mut core, 24, 1_000);
    let stopped = HostStatus {
        liveness: Liveness::Exited { code: Some(0) },
        ..printed(ids[1], 3_000)
    };
    core.dispatch(
        AppAction::HostListed(vec![printed(ids[0], 2_000), stopped]),
        Clock::at(3_000),
    );
    tick(&mut core, 4_000);
    assert_eq!(members(&core, set), vec![ids[1], ids[0]]);
    let e = core.dispatch(
        AppAction::SetRuleRunningOnly { set, on: true },
        Clock::at(5_000),
    );
    assert!(e.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    assert!(core.working_set(set).unwrap().running_only);
    assert_eq!(members(&core, set), vec![ids[0]]);
    let ws = core.working_set(set).unwrap();
    assert_eq!(core.set_card_count(ws), 1);
    assert_eq!(core.set_cards(ws, 30).len(), 1);
    assert_eq!(core.active_card(set), Some(PinTarget::Session(ids[0])));
    for direction in [
        Direction::Right,
        Direction::Down,
        Direction::Left,
        Direction::Up,
    ] {
        step(&mut core, direction);
        assert_eq!(core.active_card(set), Some(PinTarget::Session(ids[0])));
    }
    // Choose the shown card, then ask for the hidden one: the choice
    // must survive, which shows once the hidden card is back first.
    for id in [ids[0], ids[1]] {
        core.dispatch(
            AppAction::ActivateCard {
                set,
                target: PinTarget::Session(id),
            },
            Clock::at(5_000),
        );
    }
    let e = core.dispatch(
        AppAction::SetRuleRunningOnly { set, on: false },
        Clock::at(6_000),
    );
    assert!(e.iter().any(|e| matches!(e, Effect::SaveViews(_))));
    assert_eq!(members(&core, set), vec![ids[1], ids[0]]);
    assert_eq!(core.active_card(set), Some(PinTarget::Session(ids[0])));
    assert!(core.working_set(set).unwrap().dismissed.is_empty());
}

#[test]
fn rule_set_scale_and_toggle_are_clamped_and_a_hand_set_ignores_them() {
    let mut core = AppCore::new();
    let set = recent_set(&mut core, 24, 1);
    let scale = |core: &mut AppCore, asked: u32| {
        core.dispatch(
            AppAction::SetRuleCardScale { set, scale: asked },
            Clock::at(2),
        );
        core.working_set(set).unwrap().card_scale
    };
    assert_eq!(scale(&mut core, 0), 90);
    assert_eq!(scale(&mut core, 1_000), 200);
    assert_eq!(scale(&mut core, 115), 120);
    core.dispatch(
        AppAction::SetRuleRunningOnly { set, on: true },
        Clock::at(3),
    );
    // A clone carries both.
    core.dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: Some(set),
            with: None,
            columns: 24,
        },
        Clock::at(4),
    );
    let copy = core.working_sets().last().unwrap();
    assert_ne!(copy.id, set);
    assert!(copy.running_only);
    assert_eq!(copy.card_scale, 120);
    let hand = new_set(&mut core, 5);
    let before = core.working_set(hand).unwrap().clone();
    core.dispatch(
        AppAction::SetRuleCardScale {
            set: hand,
            scale: 150,
        },
        Clock::at(6),
    );
    core.dispatch(
        AppAction::SetRuleRunningOnly {
            set: hand,
            on: true,
        },
        Clock::at(6),
    );
    assert_eq!(core.working_set(hand), Some(&before));
}

#[test]
fn view_columns_saves_nothing() {
    let mut core = AppCore::new();
    assert_eq!(core.view_columns(), crate::core::action::RULE_COLUMNS);
    let e = core.dispatch(AppAction::ViewColumns(40), Clock::at(1));
    assert!(e.is_empty());
    assert_eq!(core.view_columns(), 40);
}

// --- the control port: quiet commands under an operation id

mod control {
    use super::*;
    use crate::core::{
        ControlAction, PinnedItem, RunState, SetId, WorkflowDefinition, WorkflowId, WorkingSet,
    };
    use switchboard_control::RecordKind;

    fn control(core: &mut AppCore, op: &str, action: ControlAction, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::Control {
                op: op.into(),
                action,
            },
            Clock::at(at),
        )
    }

    fn new_session_op(project: ProjectId, prompt: Option<&str>) -> ControlAction {
        ControlAction::NewSession {
            project,
            name: "investigator".into(),
            kind: agent(),
            cwd: "/tmp/proj".into(),
            launch: Launch::Shell,
            prompt: prompt.map(str::to_owned),
            notes: "Dispatch ticket 1, stage investigate".into(),
            env: BTreeMap::new(),
            env_sets: Vec::new(),
            replaces: None,
            dispatch_role: None,
            proof: None,
        }
    }

    fn role(core: &AppCore, id: RecordId) -> Option<DispatchRole> {
        core.session(id).unwrap().dispatch_role
    }

    fn made_session(core: &mut AppCore, op: &str) -> RecordId {
        let outcome = core.take_control_outcome(op).unwrap();
        assert_eq!(outcome.error, None);
        let made = outcome
            .made
            .iter()
            .find(|m| m.kind == RecordKind::Session)
            .unwrap();
        RecordId(made.id.parse().unwrap())
    }

    #[test]
    fn a_session_new_and_a_clone_keep_the_mark_they_were_sent() {
        let (mut core, source) = resumable_agent();
        let project = core.session(source).unwrap().project;
        mark(&mut core, source, Some(DispatchRole::Unattended));
        for (op, mark) in [
            ("a", Some(DispatchRole::Unattended)),
            ("b", Some(DispatchRole::Attended)),
            ("c", None),
        ] {
            let mut action = new_session_op(project, None);
            if let ControlAction::NewSession { dispatch_role, .. } = &mut action {
                *dispatch_role = mark;
            }
            control(&mut core, op, action, 1);
            let id = made_session(&mut core, op);
            assert_eq!(role(&core, id), mark, "{op}");
        }
        for (op, mark) in [
            ("d", Some(DispatchRole::Attended)),
            // No mark asked: the source's is not copied.
            ("e", None),
        ] {
            control(
                &mut core,
                op,
                ControlAction::CloneSession {
                    source,
                    name: "fixer".into(),
                    prompt: "Fix.".into(),
                    notes: String::new(),
                    env_sets: Vec::new(),
                    dispatch_role: mark,
                    proof: None,
                },
                2,
            );
            let id = made_session(&mut core, op);
            assert_eq!(role(&core, id), mark, "{op}");
        }
    }

    #[test]
    fn a_workflow_start_marks_its_reviewer_run_and_later_planner() {
        let (mut core, source) = resumable_agent();
        let def = WorkflowDefinition {
            name: "Dispatch: reviewer@abc".into(),
            ..WorkflowDefinition::default()
        };
        control(&mut core, "def", ControlAction::InstallDefinition(def), 1);
        control(
            &mut core,
            "run",
            ControlAction::StartWorkflow {
                source,
                plan: "/dispatch/t1/review/1/repo/plan.md".into(),
                definition: "Dispatch: reviewer@abc".into(),
                reviewer_cwd: None,
                reviewer_args: Vec::new(),
                owner_round: None,
                dispatch_role: Some(DispatchRole::Unattended),
                owner_notes: None,
            },
            2,
        );
        let run = core.workflows().next().unwrap().clone();
        assert_eq!(run.dispatch_role, Some(DispatchRole::Unattended));
        assert_eq!(role(&core, run.reviewer), Some(DispatchRole::Unattended));
        assert_eq!(role(&core, source), None, "the source is left alone");
        core.dispatch(
            AppAction::WorkflowCloned {
                run: run.id,
                result: Ok(claude_handle()),
            },
            Clock::at(3),
        );
        let planner = core.workflow(run.id).unwrap().planner.unwrap();
        assert_eq!(role(&core, planner), Some(DispatchRole::Unattended));
    }

    #[test]
    fn an_owners_workflow_from_a_marked_source_makes_unmarked_sessions() {
        let (mut core, source) = resumable_agent();
        mark(&mut core, source, Some(DispatchRole::Unattended));
        core.dispatch(
            AppAction::StartWorkflow {
                source,
                plan: "/tmp/proj/docs/plan.md".into(),
                definition: crate::core::model::BUILTIN_WORKFLOW.into(),
            },
            Clock::at(1),
        );
        let run = core.workflows().next().unwrap().clone();
        assert_eq!(run.dispatch_role, None);
        assert_eq!(role(&core, run.reviewer), None);
        core.dispatch(
            AppAction::WorkflowCloned {
                run: run.id,
                result: Ok(claude_handle()),
            },
            Clock::at(2),
        );
        let planner = core.workflow(run.id).unwrap().planner.unwrap();
        assert_eq!(role(&core, planner), None, "never the source's mark");
    }

    fn at(x: u32) -> GridRect {
        GridRect {
            x,
            y: 0,
            w: 10,
            h: 8,
        }
    }

    fn hand_set(space: SpaceId, pins: &[(RecordId, GridRect)]) -> WorkingSet {
        WorkingSet {
            space,
            items: pins
                .iter()
                .map(|(id, rect)| PinnedItem {
                    target: PinTarget::Session(*id),
                    rect: *rect,
                })
                .collect(),
            ..WorkingSet::default()
        }
    }

    fn save_views(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::SaveViews(_)))
            .count()
    }

    /// A Fresh supervisor's card lands where the old one was pinned,
    /// and nothing else on any set moves.
    #[test]
    fn a_new_session_that_replaces_another_takes_its_pins_in_place() {
        let (mut core, pid, ids) = with_records(&[agent(), SessionKind::Shell], |_| None);
        let [old, x] = [ids[0], ids[1]];
        let a = hand_set(SpaceId::DEFAULT, &[(old, at(0)), (x, at(10))]);
        let rule = WorkingSet {
            rule: Some(SetRule::recent(24)),
            dismissed: vec![crate::core::Dismissal {
                record: old,
                at: SystemTime::UNIX_EPOCH,
            }],
            ..WorkingSet::default()
        };
        core.seed_views(Views {
            sets: vec![a.clone(), rule.clone()],
            ..Views::default()
        });
        let mut op = new_session_op(pid, None);
        if let ControlAction::NewSession { replaces, .. } = &mut op {
            *replaces = Some(old);
        }
        let effects = control(&mut core, "op-1", op, 10);
        let new = core
            .workspace(pid)
            .unwrap()
            .sessions
            .iter()
            .find(|s| s.name == "investigator")
            .map(|s| s.id)
            .unwrap();
        let after = core.working_set(a.id).unwrap();
        assert_eq!(
            after.items,
            vec![
                PinnedItem {
                    target: PinTarget::Session(new),
                    rect: at(0),
                },
                PinnedItem {
                    target: PinTarget::Session(x),
                    rect: at(10),
                },
            ]
        );
        assert_eq!(core.working_set(rule.id), Some(&rule));
        assert_eq!(save_views(&effects), 1, "{effects:?}");
    }

    #[test]
    fn a_takeover_into_a_set_that_already_pins_the_successor_drops_the_old_card() {
        let (mut core, _, ids) = with_records(&[agent(), agent()], |_| None);
        let [a, b] = [ids[0], ids[1]];
        let set_a = hand_set(SpaceId::DEFAULT, &[(a, at(0))]);
        let set_b = hand_set(SpaceId::DEFAULT, &[(a, at(0)), (b, at(10))]);
        core.seed_views(Views {
            sets: vec![set_a.clone(), set_b.clone()],
            ..Views::default()
        });
        let mut out = crate::core::action::Out::default();
        core.take_over_pins(a, b, &mut out);
        assert_eq!(
            core.working_set(set_b.id).unwrap().items,
            vec![PinnedItem {
                target: PinTarget::Session(b),
                rect: at(10),
            }]
        );
        assert_eq!(
            core.working_set(set_a.id).unwrap().items,
            vec![PinnedItem {
                target: PinTarget::Session(b),
                rect: at(0),
            }]
        );
    }

    /// A successor outside a set's space would be pruned off it, so the
    /// old card stays where it is.
    #[test]
    fn a_takeover_leaves_a_set_of_another_space_alone() {
        let (mut core, b_space, _, [in_default, in_b]) = two_spaces();
        let set = hand_set(b_space, &[(in_b, at(0))]);
        core.seed_views(Views {
            sets: vec![set.clone()],
            ..core.views.clone()
        });
        let mut out = crate::core::action::Out::default();
        core.take_over_pins(in_b, in_default, &mut out);
        assert_eq!(core.working_set(set.id), Some(&set));
    }

    #[test]
    fn a_new_session_without_replaces_leaves_the_views_alone() {
        let (mut core, pid, ids) = with_records(&[agent()], |_| None);
        core.seed_views(Views {
            sets: vec![hand_set(SpaceId::DEFAULT, &[(ids[0], at(0))])],
            ..Views::default()
        });
        let before = core.views.clone();
        let effects = control(&mut core, "op-1", new_session_op(pid, None), 10);
        assert_eq!(core.views, before);
        assert_eq!(save_views(&effects), 0, "{effects:?}");
    }

    /// A launcher's variables land on the record, where every spawn
    /// reads them; a clone of that session is a new attempt and starts
    /// with none.
    #[test]
    fn a_port_sessions_env_lands_on_its_record_and_a_clone_starts_with_none() {
        let (mut core, pid, _) = with_records(&[], |_| None);
        let env = BTreeMap::from([(
            "DISPATCH_INPUT_PERSONAS".to_owned(),
            "/d/personas.md".to_owned(),
        )]);
        let mut op = new_session_op(pid, Some("Try it"));
        if let ControlAction::NewSession { env: e, .. } = &mut op {
            *e = env;
        }
        control(&mut core, "op-1", op, 10);
        let made = core
            .workspace(pid)
            .unwrap()
            .sessions
            .iter()
            .find(|s| s.name == "investigator")
            .map(|s| s.id)
            .unwrap();
        assert_eq!(
            core.session(made).unwrap().env,
            [(
                "DISPATCH_INPUT_PERSONAS".to_owned(),
                "/d/personas.md".to_owned()
            )]
        );
        // A source with variables of its own.
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.resume = Some(claude_handle());
        r.env = vec![("DISPATCH_INPUT_PLAN".into(), "/d/plan.md".into())];
        let source = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        control(
            &mut core,
            "op-3",
            ControlAction::CloneSession {
                source,
                name: "rebaser".into(),
                prompt: "Rebase.".into(),
                notes: String::new(),
                env_sets: Vec::new(),
                dispatch_role: None,
                proof: None,
            },
            12,
        );
        let clone = core
            .workspace(p.id)
            .unwrap()
            .sessions
            .iter()
            .find(|s| s.name == "rebaser")
            .expect("the clone's record");
        assert!(clone.env.is_empty(), "{:?}", clone.env);
    }

    /// The port's run of a command launches it once; a second run while
    /// the pane is live is refused and starts nothing.
    #[test]
    fn a_port_run_launches_a_runnable_command_once_and_not_while_live() {
        let (mut core, _, ids) = with_records(&[SessionKind::Command], |_| None);
        let id = ids[0];
        let effects = control(&mut core, "op-1", ControlAction::Run(id), 2);
        assert_eq!(super::spawns(&effects).len(), 1, "{effects:?}");
        assert_eq!(core.take_control_outcome("op-1").unwrap().error, None);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(3));
        let effects = control(&mut core, "op-2", ControlAction::Run(id), 4);
        assert!(super::spawns(&effects).is_empty(), "{effects:?}");
        let error = core.take_control_outcome("op-2").unwrap().error.unwrap();
        assert!(error.starts_with("running"), "{error}");
    }

    /// An entry from the project file nobody approved is refused, and
    /// so are an agent and a service: only a command is run this way.
    #[test]
    fn a_port_run_refuses_an_unapproved_entry_an_agent_and_a_service() {
        let (mut core, pid, ids) = with_records(&[agent(), SessionKind::Service], |_| None);
        read(
            &mut core,
            pid,
            config(vec![entry("lint", SessionKind::Command, "cargo clippy")]),
            1,
        );
        let lint = defined(&core, pid, "lint").id;
        for (n, id, want) in [
            (1, lint, "not approved"),
            (2, ids[0], "not a command"),
            (3, ids[1], "not a command"),
        ] {
            let op = format!("op-{n}");
            let effects = control(&mut core, &op, ControlAction::Run(id), 2);
            assert!(super::spawns(&effects).is_empty(), "{effects:?}");
            let error = core.take_control_outcome(&op).unwrap().error.unwrap();
            assert!(error.contains(want), "{error}");
        }
    }

    /// The port's resume of a running pane leaves it as it is: the
    /// quiet port never opens a terminal.
    #[test]
    fn a_port_resume_of_a_running_session_does_nothing() {
        let (mut core, id) = resumable_agent();
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(2));
        let effects = control(&mut core, "op-r", ControlAction::Resume(id), 3);
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Attach { .. })),
            "{effects:?}"
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::CheckTranscript { .. } | Effect::Spawn { .. })),
            "{effects:?}"
        );
        assert_eq!(core.take_control_outcome("op-r").unwrap().error, None);
    }

    #[test]
    fn a_port_resume_of_a_cold_agent_starts_the_preflight() {
        let (mut core, id) = resumable_agent();
        let effects = control(&mut core, "op-r", ControlAction::Resume(id), 3);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckTranscript { id: i, .. } if *i == id)),
            "{effects:?}"
        );
        assert_eq!(core.take_control_outcome("op-r").unwrap().error, None);
    }

    /// Never a fresh launch: that would run the first prompt again.
    #[test]
    fn a_port_resume_of_a_session_that_cannot_resume_is_refused() {
        for no_handle in [false, true] {
            let p = project("p");
            let mut w = Workspace::new(p.clone());
            let mut r = record(p.id, agent(), 0);
            if no_handle {
                r.resume = None;
            } else {
                r.resume = Some(claude_handle());
                r.not_resumable = true;
            }
            let id = r.id;
            w.sessions.push(r);
            let (mut core, _) = loaded(vec![w], vec![]);
            let effects = control(&mut core, "op-r", ControlAction::Resume(id), 3);
            assert!(
                !effects.iter().any(|e| matches!(
                    e,
                    Effect::CheckTranscript { .. }
                        | Effect::Spawn { .. }
                        | Effect::PrepareLaunch { .. }
                )),
                "{effects:?}"
            );
            let error = core.take_control_outcome("op-r").unwrap().error.unwrap();
            assert!(error.contains("not resumable"), "{error}");
        }
    }

    /// `session.clone` makes the record at once, so the asker has its
    /// id and its op, and launches it through the copied transcript.
    #[test]
    fn a_session_cloned_by_the_port_exists_before_its_copy_and_launches_from_it() {
        let (mut core, source) = resumable_agent();
        core.edit_session(source, &mut crate::core::action::Out::default(), |s| {
            s.replaced = vec![Uuid::new_v4()];
        });
        let pid = core.session(source).unwrap().project;
        let effects = control(
            &mut core,
            "op-9",
            ControlAction::CloneSession {
                source,
                name: "rebaser".into(),
                prompt: "Rebase onto main.".into(),
                notes: "Dispatch ticket 1, rebase".into(),
                env_sets: Vec::new(),
                dispatch_role: None,
                proof: None,
            },
            10,
        );
        let outcome = core.take_control_outcome("op-9").expect("an outcome");
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.made.len(), 1);
        let id = core
            .workspace(pid)
            .unwrap()
            .sessions
            .iter()
            .find(|s| s.name == "rebaser")
            .map(|s| s.id)
            .expect("the clone's record");
        assert_eq!(outcome.made[0].id, id.0.to_string());
        let record = core.session(id).unwrap();
        assert_eq!(record.op.as_deref(), Some("op-9"));
        assert_eq!(record.notes, "Dispatch ticket 1, rebase");
        assert!(record.pending_launch);
        assert_eq!(record.resume, None, "no handle until the copy exists");
        assert!(record.replaced.is_empty());
        assert_eq!(record.cwd, core.session(source).unwrap().cwd);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CloneTranscriptInto { target, .. } if *target == id)),
            "{effects:?}"
        );
        let copy = claude_handle();
        let effects = core.dispatch(
            AppAction::TranscriptClonedInto {
                target: id,
                prompt: "Rebase onto main.".into(),
                result: Ok(copy.clone()),
            },
            Clock::at(11),
        );
        assert_eq!(core.session(id).unwrap().resume, Some(copy));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckTranscript { id: i, .. } if *i == id)),
            "the record resumes through the copy: {effects:?}"
        );
        // A copy that could not be made leaves a record that never ran.
        let effects = control(
            &mut core,
            "op-10",
            ControlAction::CloneSession {
                source,
                name: "rebaser".into(),
                prompt: "again".into(),
                notes: String::new(),
                env_sets: Vec::new(),
                dispatch_role: None,
                proof: None,
            },
            12,
        );
        let second = match &effects[0] {
            Effect::LogOperation { ids, .. } => ids[0].parse::<Uuid>().map(RecordId).unwrap(),
            other => panic!("{other:?}"),
        };
        core.dispatch(
            AppAction::TranscriptClonedInto {
                target: second,
                prompt: "again".into(),
                result: Err("no transcript".into()),
            },
            Clock::at(13),
        );
        let record = core.session(second).unwrap();
        assert!(record.not_resumable && !record.pending_launch);
    }

    #[test]
    fn a_session_made_by_the_port_carries_its_op_and_moves_nothing_on_screen() {
        let (mut core, pid, _) = with_records(&[], |_| None);
        core.dispatch(AppAction::ShowSwitchboard, Clock::at(1));
        core.dispatch(AppAction::SetOpenTerminalOnLaunch(true), Clock::at(2));
        let view = core.view();
        let effects = control(
            &mut core,
            "op-1",
            new_session_op(pid, Some("Investigate #1")),
            10,
        );
        // The log line leads, the save follows, then the launch.
        assert!(
            matches!(&effects[0], Effect::LogOperation { op, kind, ids } if op == "op-1" && kind == "session.new" && ids.len() == 1),
            "{effects:?}"
        );
        assert!(matches!(&effects[1], Effect::Save(_)));
        let outcome = core.take_control_outcome("op-1").expect("an outcome");
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.made.len(), 1);
        assert_eq!(outcome.made[0].kind, RecordKind::Session);
        let id = core.workspace(pid).unwrap().sessions[0].id;
        assert_eq!(outcome.made[0].id, id.0.to_string());
        let record = core.session(id).unwrap();
        assert_eq!(record.op.as_deref(), Some("op-1"));
        assert_eq!(record.notes, "Dispatch ticket 1, stage investigate");
        // The pending mark is in the saved record, before the launch.
        assert!(record.pending_launch);
        assert!(matches!(&effects[1], Effect::Save(w) if w.sessions[0].pending_launch));
        assert_eq!(core.view(), view);
        assert!(core.notice().is_none());
        // The first prompt rides on the command line, and no terminal
        // window opens for a session another process asked for.
        let effects = launch_agent(&mut core, id, Some(claude_handle()));
        assert!(!effects.iter().any(|e| matches!(e, Effect::Attach { .. })));
        assert!(!core.session(id).unwrap().pending_launch);
        assert_eq!(core.view(), view);
        assert!(core.take_control_outcome("op-1").is_none(), "taken once");
    }

    #[test]
    fn a_failed_launch_clears_the_pending_mark_and_a_bad_command_is_an_error_not_a_notice() {
        let (mut core, pid, _) = with_records(&[], |_| None);
        control(&mut core, "op-2", new_session_op(pid, None), 10);
        let id = core.workspace(pid).unwrap().sessions[0].id;
        core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Err("no claude".into()),
            },
            Clock::at(11),
        );
        assert!(!core.session(id).unwrap().pending_launch);
        let effects = control(
            &mut core,
            "op-3",
            new_session_op(ProjectId::new(), None),
            12,
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::LogOperation { .. }))
        );
        let outcome = core.take_control_outcome("op-3").unwrap();
        assert!(outcome.made.is_empty());
        assert!(outcome.error.unwrap().contains("unknown project"));
        // The error went to the asker; the window shows nothing new
        // beyond the launch failure the user should still see.
        assert_eq!(core.notices().len(), 1);
    }

    #[test]
    fn a_project_is_added_to_the_named_space_without_showing_its_board() {
        let (mut core, _, _) = with_records(&[], |_| None);
        control(
            &mut core,
            "sp",
            ControlAction::NewSpace {
                name: "Dispatch · Switchboard".into(),
            },
            1,
        );
        let space = core.take_control_outcome("sp").unwrap().made[0].id.clone();
        let space = SpaceId(uuid::Uuid::parse_str(&space).unwrap());
        assert_eq!(core.space(space).unwrap().op.as_deref(), Some("sp"));
        assert_ne!(
            core.settings().space,
            space,
            "the user's space is untouched"
        );
        let view = core.view();
        let effects = control(
            &mut core,
            "pj",
            ControlAction::AddProject {
                space,
                name: "#1".into(),
                root: "/tmp/wt".into(),
            },
            2,
        );
        assert!(matches!(&effects[0], Effect::LogOperation { kind, .. } if kind == "project.add"));
        let made = core.take_control_outcome("pj").unwrap().made;
        assert_eq!(made[0].kind, RecordKind::Project);
        let pid = ProjectId(uuid::Uuid::parse_str(&made[0].id).unwrap());
        let project = &core.workspace(pid).unwrap().project;
        assert_eq!(project.space, space);
        assert_eq!(project.op.as_deref(), Some("pj"));
        assert_eq!(core.view(), view);
        assert_eq!(core.project_views(Some(space)).len(), 1);
        assert_eq!(core.records_with_op("pj", Clock::at(3).wall).len(), 1);
    }

    #[test]
    fn a_set_is_synced_whole_or_not_at_all() {
        let (mut core, pid, ids) = with_records(&[agent(), agent()], |s| Some(running(s.id)));
        let space = core.settings().space;
        control(
            &mut core,
            "set",
            ControlAction::NewSet {
                space,
                name: "queue".into(),
            },
            1,
        );
        let set = core.take_control_outcome("set").unwrap().made[0].id.clone();
        let set = SetId(uuid::Uuid::parse_str(&set).unwrap());
        let card = |id: RecordId, y: u32| PinnedItem {
            target: PinTarget::Session(id),
            rect: GridRect {
                x: 0,
                y,
                w: 10,
                h: 8,
            },
        };
        control(
            &mut core,
            "s1",
            ControlAction::SyncSet {
                set,
                items: vec![card(ids[0], 0), card(ids[1], 8)],
            },
            2,
        );
        assert_eq!(core.take_control_outcome("s1").unwrap().error, None);
        assert_eq!(core.working_set(set).unwrap().items.len(), 2);
        // An overlap refuses the whole list; the set keeps its cards.
        control(
            &mut core,
            "s2",
            ControlAction::SyncSet {
                set,
                items: vec![card(ids[0], 0), card(ids[1], 4)],
            },
            3,
        );
        assert!(
            core.take_control_outcome("s2")
                .unwrap()
                .error
                .unwrap()
                .contains("overlaps")
        );
        assert_eq!(core.working_set(set).unwrap().items[1].rect.y, 8);
        // A target from another space is refused the same way.
        control(
            &mut core,
            "sp2",
            ControlAction::NewSpace {
                name: "Other".into(),
            },
            4,
        );
        let other = core.take_control_outcome("sp2").unwrap().made[0].id.clone();
        let other = SpaceId(uuid::Uuid::parse_str(&other).unwrap());
        core.dispatch(AppAction::MoveProjectToSpace(pid, other), Clock::at(5));
        control(
            &mut core,
            "s3",
            ControlAction::SyncSet {
                set,
                items: vec![card(ids[0], 0)],
            },
            6,
        );
        assert!(
            core.take_control_outcome("s3")
                .unwrap()
                .error
                .unwrap()
                .contains("space")
        );
        // The empty list is how the set is cleared.
        control(
            &mut core,
            "s4",
            ControlAction::SyncSet { set, items: vec![] },
            7,
        );
        assert_eq!(core.take_control_outcome("s4").unwrap().error, None);
        assert!(core.working_set(set).unwrap().items.is_empty());
    }

    #[test]
    fn waiting_set_from_outside_reads_as_waiting_and_shows_in_the_views() {
        let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
        let id = ids[0];
        let now = Clock::at(50).wall;
        control(
            &mut core,
            "w1",
            ControlAction::SetWaiting {
                id,
                reason: Some("finalize the review?".into()),
            },
            50,
        );
        assert_eq!(core.card_state(id), CardState::WaitingOnYou);
        let view = core.session_view(id, now).unwrap();
        assert!(view.waiting);
        assert_eq!(view.waiting_reason.as_deref(), Some("finalize the review?"));
        assert_eq!(view.liveness, switchboard_control::Liveness::Running);
        assert_eq!(core.waiting_views(now).len(), 1);
        control(
            &mut core,
            "w2",
            ControlAction::SetWaiting { id, reason: None },
            51,
        );
        assert_ne!(core.card_state(id), CardState::WaitingOnYou);
        assert!(core.waiting_views(now).is_empty());
    }

    fn named(name: &str) -> WorkflowDefinition {
        WorkflowDefinition {
            name: name.into(),
            ..WorkflowDefinition::default()
        }
    }

    /// A bare run in the first workspace that names `definition`.
    fn seed_run(core: &mut AppCore, definition: &str, state: RunState) {
        let t = Clock::at(0).wall;
        let project = core.workspaces[0].project.id;
        core.workspaces[0].workflows.push(crate::core::WorkflowRun {
            id: WorkflowId::new(),
            project,
            definition: definition.into(),
            source: RecordId::new(),
            plan: "/p/plan.md".into(),
            planner: None,
            reviewer: RecordId::new(),
            rounds: Vec::new(),
            state,
            cap: 4,
            cleaned: false,
            created: t,
            updated: t,
            op: None,
            dispatch_role: None,
            owner_notes: None,
        });
    }

    fn definition_names(core: &AppCore) -> Vec<&str> {
        core.settings()
            .workflows
            .iter()
            .map(|d| d.name.as_str())
            .collect()
    }

    fn settings_saves(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::SaveSettings(_)))
            .count()
    }

    #[test]
    fn a_dispatch_install_prunes_definitions_no_unfinished_run_names() {
        let (mut core, _) = resumable_agent();
        seed_run(
            &mut core,
            "Dispatch: reviewer@old",
            RunState::AwaitingFeedback,
        );
        seed_run(&mut core, "Dispatch: reviewer@done", RunState::Finalized);
        core.settings.workflows = vec![
            named("Mine"),
            named("Dispatch: reviewer@old"),
            named("Dispatch: reviewer@done"),
            named("Dispatch: reviewer@x"),
        ];
        let effects = control(
            &mut core,
            "def",
            ControlAction::InstallDefinition(named("Dispatch: reviewer@new")),
            1,
        );
        assert_eq!(core.take_control_outcome("def").unwrap().error, None);
        assert_eq!(
            definition_names(&core),
            ["Mine", "Dispatch: reviewer@old", "Dispatch: reviewer@new"]
        );
        assert_eq!(settings_saves(&effects), 1, "one closure, one save");
    }

    #[test]
    fn a_failed_run_keeps_its_definition_through_an_install() {
        let (mut core, _) = resumable_agent();
        seed_run(
            &mut core,
            "Dispatch: reviewer@old",
            RunState::Failed("the reviewer stopped".into()),
        );
        core.settings.workflows = vec![named("Dispatch: reviewer@old")];
        control(
            &mut core,
            "def",
            ControlAction::InstallDefinition(named("Dispatch: reviewer@new")),
            1,
        );
        assert_eq!(
            definition_names(&core),
            ["Dispatch: reviewer@old", "Dispatch: reviewer@new"]
        );
    }

    #[test]
    fn an_owner_install_prunes_nothing() {
        let (mut core, _) = resumable_agent();
        core.settings.workflows =
            vec![named("Dispatch: reviewer@a"), named("Dispatch: reviewer@b")];
        control(
            &mut core,
            "def",
            ControlAction::InstallDefinition(named("Mine")),
            1,
        );
        assert_eq!(
            definition_names(&core),
            ["Dispatch: reviewer@a", "Dispatch: reviewer@b", "Mine"]
        );
    }

    fn stale_settings() -> Settings {
        Settings {
            workflows: vec![
                named("Dispatch: reviewer@a"),
                named("Mine"),
                named("Dispatch: reviewer@b"),
                named("Dispatch: reviewer@c"),
            ],
            ..Settings::default()
        }
    }

    #[test]
    fn a_load_prunes_stale_dispatch_definitions_and_saves() {
        let mut core = AppCore::new();
        let effects = core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                settings: stale_settings(),
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        assert_eq!(definition_names(&core), ["Mine"]);
        assert_eq!(settings_saves(&effects), 1);
    }

    #[test]
    fn a_locked_load_prunes_memory_but_writes_nothing() {
        let mut core = AppCore::new();
        let effects = core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                settings: stale_settings(),
                notices: vec![StoreError::Locked],
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        assert!(core.read_only());
        assert_eq!(definition_names(&core), ["Mine"]);
        assert_eq!(settings_saves(&effects), 0);
    }

    #[test]
    fn a_review_started_by_the_port_puts_the_reviewer_where_asked_and_marks_the_run() {
        let (mut core, source) = resumable_agent();
        let def = WorkflowDefinition {
            name: "Dispatch: reviewer@abc".into(),
            ..WorkflowDefinition::default()
        };
        control(
            &mut core,
            "def",
            ControlAction::InstallDefinition(def.clone()),
            1,
        );
        assert_eq!(core.take_control_outcome("def").unwrap().error, None);
        assert_eq!(
            core.settings().workflow("Dispatch: reviewer@abc"),
            Some(def.clone())
        );
        // Installing again replaces, never duplicates.
        control(&mut core, "def2", ControlAction::InstallDefinition(def), 2);
        assert_eq!(core.settings().workflows.len(), 1);
        core.dispatch(AppAction::ShowSwitchboard, Clock::at(3));
        let effects = control(
            &mut core,
            "run",
            ControlAction::StartWorkflow {
                source,
                plan: "/dispatch/t1/review/1/repo/plan.md".into(),
                definition: "Dispatch: reviewer@abc".into(),
                reviewer_cwd: Some("/dispatch/t1/review/1/repo".into()),
                reviewer_args: vec!["--allowedTools".into(), "Edit(//dispatch/**)".into()],
                owner_round: None,
                dispatch_role: None,
                owner_notes: None,
            },
            4,
        );
        assert!(
            matches!(&effects[0], Effect::LogOperation { kind, ids, .. } if kind == "workflow.start" && ids.len() == 2)
        );
        let made = core.take_control_outcome("run").unwrap().made;
        assert_eq!(made[0].kind, RecordKind::Run);
        assert_eq!(made[1].kind, RecordKind::Session);
        assert_eq!(core.view(), View::Switchboard, "no review page opened");
        let run = core.workflows().next().unwrap().clone();
        assert_eq!(run.op.as_deref(), Some("run"));
        let reviewer = core.session(run.reviewer).unwrap();
        assert_eq!(reviewer.op.as_deref(), Some("run"));
        assert_eq!(reviewer.cwd, PathBuf::from("/dispatch/t1/review/1/repo"));
        assert_eq!(
            reviewer.launch,
            Launch::Argv(vec!["--allowedTools".into(), "Edit(//dispatch/**)".into()]),
            "the asker's flags ride on the reviewer"
        );
        assert!(reviewer.pending_launch);
        core.dispatch(
            AppAction::WorkflowCloned {
                run: run.id,
                result: Ok(claude_handle()),
            },
            Clock::at(5),
        );
        let run = core.workflow(run.id).unwrap().clone();
        assert_eq!(run.state, RunState::AwaitingFeedback);
        let planner = core.session(run.planner.unwrap()).unwrap();
        assert_eq!(planner.op.as_deref(), Some("run"), "the clone is the run's");
        assert!(!planner.pending_launch);
        let view = core.run_view(run.id).unwrap();
        assert_eq!(view.state, switchboard_control::RunState::AwaitingFeedback);
        assert_eq!(view.round, 1);
        let found = core.records_with_op("run", Clock::at(6).wall);
        assert_eq!(found.len(), 3, "run, reviewer, planner: {found:?}");
        // A source without a transcript cannot be reviewed: an error for
        // the asker, nothing made, nothing logged.
        let (id, _) = super::new_session(&mut core, run.project, agent(), Launch::Shell);
        let effects = control(
            &mut core,
            "run2",
            ControlAction::StartWorkflow {
                source: id,
                plan: "/p.md".into(),
                definition: "Dispatch: reviewer@abc".into(),
                reviewer_cwd: None,
                reviewer_args: Vec::new(),
                owner_round: None,
                dispatch_role: None,
                owner_notes: None,
            },
            7,
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::LogOperation { .. }))
        );
        let outcome = core.take_control_outcome("run2").unwrap();
        assert!(outcome.made.is_empty());
        assert!(outcome.error.unwrap().contains("cannot be the planner"));
    }

    #[test]
    fn an_interrupted_launch_is_listed_after_a_reload() {
        let (mut core, pid, _) = with_records(&[], |_| None);
        control(&mut core, "op-9", new_session_op(pid, None), 1);
        let saved = core.workspace(pid).unwrap().clone();
        assert!(saved.sessions[0].pending_launch);
        // The app dies here; the next start loads what was saved.
        let (core, _) = loaded(vec![saved], vec![]);
        assert_eq!(core.interrupted_ops(), vec!["op-9".to_owned()]);
    }

    #[test]
    fn a_rule_set_refuses_a_sync_and_reports_its_rule() {
        let (mut core, _, ids) = with_records(&[SessionKind::Shell], |_| None);
        let set = recent_set(&mut core, 24, 1_000);
        tick(&mut core, 2_000);
        let views = core.working_sets().to_vec();
        let effects = control(
            &mut core,
            "s1",
            ControlAction::SyncSet {
                set,
                items: vec![PinnedItem {
                    target: PinTarget::Session(ids[0]),
                    rect: GridRect {
                        x: 0,
                        y: 0,
                        w: 10,
                        h: 8,
                    },
                }],
            },
            3_000,
        );
        assert!(!effects.iter().any(|e| matches!(e, Effect::SaveViews(_))));
        assert_eq!(
            core.take_control_outcome("s1").unwrap().error.as_deref(),
            Some("the set is chosen by a rule")
        );
        assert_eq!(core.working_sets(), &views[..]);
        let reported = core.set_views(SpaceId::DEFAULT);
        assert_eq!(
            reported[0].rule,
            Some(switchboard_control::SetRule::Recent { hours: 24 })
        );
        assert_eq!(reported[0].items.len(), 1);
    }
}

mod dispatch_page {
    use super::*;
    use crate::core::dispatch::{
        ArtifactRead, CONSOLE_NAME, CONSOLE_SPACE, RUNNER_GATE_RUNS, RUNNER_NAME,
        RUNNER_NO_COMMAND, RUNNER_NOT_UP, RUNNER_OUTSIDE, RUNNER_STILL_ANSWERS,
        RUNNER_STOP_OUTSIDE, RunnerStanding, RunnerStop, revisable,
    };
    use crate::ports::dispatch::{
        AttemptView, Body, BuildId, DecisionView, EventView, EventsView, ProjectView, Reply,
        StaleWhy, Status, TicketView, WorktreesView,
    };

    fn status(session: Option<RecordId>) -> Status {
        Status {
            data_dir: "/dispatch".into(),
            worktrees: "/wt".into(),
            projects: vec![ProjectView {
                name: "Orchard".into(),
                queue: vec!["t1".into()],
                slots: 2,
                waiting_on_me: 2,
                running: 0,
                waiting_outside: 0,
                pending: 1,
                min_free_gb: 0,
                free_gb: None,
                supervisor: None,
            }],
            tickets: vec![TicketView {
                id: "t1".into(),
                project: "Orchard".into(),
                number: Some(104),
                title: "One file per entry".into(),
                state: "active".into(),
                stages: vec!["investigate".into(), "lanes".into(), "plan".into()],
                stage: 1,
                attempts: vec![AttemptView {
                    stage: "investigate".into(),
                    n: 1,
                    context: "root".into(),
                    kind: "agent".into(),
                    state: "complete".into(),
                    session: session.map(|s| s.0.to_string()),
                    artifacts: vec![("notes".into(), "/dispatch/t1/notes.md".into())],
                    ..AttemptView::default()
                }],
                decisions: vec![DecisionView {
                    id: "d1".into(),
                    ticket: "t1".into(),
                    stage: "lanes".into(),
                    name: "lanes".into(),
                    question: "Which lanes?".into(),
                    options: vec!["backend".into(), "frontend".into()],
                    recommendation: Some("frontend".into()),
                    state: "pending".into(),
                    ..DecisionView::default()
                }],
                ..TicketView::default()
            }],
            runner: BuildId {
                version: env!("CARGO_PKG_VERSION").into(),
                ..BuildId::default()
            },
        }
    }

    /// A ticket stopped by a resource another ticket holds says so and
    /// who holds it, ahead of its project's limits; a question or an
    /// attempt running says that instead.
    #[test]
    fn ticket_standing_says_what_a_ticket_waits_for() {
        let (mut core, _) = loaded(vec![], vec![]);
        let mut st = status(None);
        st.projects[0].running = 2;
        st.tickets[0].decisions.clear();
        st.tickets[0].waiting_for = Some("my-dev, held by baea8dbe (#56)".into());
        core.dispatch(AppAction::DispatchStatus(Some(st.clone())), Clock::at(2));
        assert_eq!(
            core.ticket_standing(&st.tickets[0]),
            "waiting for my-dev, held by baea8dbe (#56)"
        );
        st.tickets[0].waiting_for = None;
        assert_eq!(
            core.ticket_standing(&st.tickets[0]),
            "held: all 2 slots in use"
        );
        st.tickets[0].waiting_for = Some("my-dev, held by baea8dbe (#56)".into());
        st.tickets[0].attempts[0].state = "running".into();
        assert_eq!(core.ticket_standing(&st.tickets[0]), "investigate running");
        st.tickets[0].decisions = status(None).tickets[0].decisions.clone();
        assert_eq!(core.ticket_standing(&st.tickets[0]), "1 waiting on you");
    }

    /// A wait for a slot is said before anything else of an active
    /// ticket's own, whether or not its last attempt is open, and a
    /// ticket outside the limit is not held by a full project.
    #[test]
    fn ticket_standing_says_a_ticket_waits_for_a_slot() {
        let (mut core, _) = loaded(vec![], vec![]);
        let mut st = status(None);
        st.projects[0].running = 2;
        st.tickets[0].decisions.clear();
        core.dispatch(AppAction::DispatchStatus(Some(st.clone())), Clock::at(2));
        let t = &mut st.tickets[0];
        t.slot_wait = Some("answered, waiting for a slot".into());
        assert_eq!(core.ticket_standing(t), "answered, waiting for a slot");
        t.attempts[0].state = "running".into();
        assert_eq!(core.ticket_standing(t), "answered, waiting for a slot");
        t.slot_wait = None;
        t.attempts[0].state = "complete".into();
        assert_eq!(core.ticket_standing(t), "held: all 2 slots in use");
        t.outside_limit = true;
        assert_eq!(core.ticket_standing(t), "investigate complete");
        // The other limits hold it like any ticket.
        st.projects[0].pending = 2;
        core.dispatch(AppAction::DispatchStatus(Some(st.clone())), Clock::at(3));
        assert_eq!(
            core.ticket_standing(&st.tickets[0]),
            "held: 2 decision(s) waiting, the limit is 2"
        );
    }

    /// The table's order and narrowing are the core's: a total order
    /// per column with ids breaking ties, state and text filters, and
    /// a header click that flips the same column or starts another the
    /// way it reads best.
    #[test]
    fn tickets_listed_narrows_and_orders_the_table() {
        use crate::core::{TicketListing, TicketOnly, TicketSort};
        let (mut core, _) = loaded(vec![], vec![]);
        let ticket = |id: &str, project: &str, number: u64, title: &str, state: &str| TicketView {
            id: id.into(),
            project: project.into(),
            number: Some(number),
            title: title.into(),
            state: state.into(),
            stages: vec!["investigate".into(), "plan".into()],
            stage: 1,
            ..TicketView::default()
        };
        let mut waiting = ticket("t1", "Orchard", 104, "One file per entry", "active");
        waiting.updated_ms = 10;
        waiting.decisions = vec![DecisionView {
            id: "d1".into(),
            ticket: "t1".into(),
            state: "pending".into(),
            ..DecisionView::default()
        }];
        let mut running = ticket("t2", "PTA", 9, "Roster import", "active");
        running.updated_ms = 30;
        running.attempts = vec![AttemptView {
            stage: "plan".into(),
            state: "running".into(),
            ..AttemptView::default()
        }];
        let mut parked = ticket("t3", "PTA", 12, "Night sync", "parked");
        parked.updated_ms = 20;
        parked.reason = Some("by hand".into());
        let mut st = status(None);
        st.tickets = vec![waiting, running, parked];
        core.dispatch(AppAction::DispatchStatus(Some(st)), Clock::at(2));
        let ids = |core: &AppCore, l: &TicketListing| -> Vec<String> {
            core.tickets_listed(l)
                .iter()
                .map(|t| t.id.clone())
                .collect()
        };
        let mut l = TicketListing::default();
        assert_eq!(ids(&core, &l), ["t2", "t3", "t1"], "newest written first");
        l.sort_by(TicketSort::Standing);
        assert!(l.ascending, "a column that reads best ascending starts so");
        assert_eq!(
            ids(&core, &l),
            ["t1", "t2", "t3"],
            "waiting, running, parked"
        );
        l.sort_by(TicketSort::Standing);
        assert!(!l.ascending, "the same column again flips");
        l.sort_by(TicketSort::Title);
        assert_eq!(ids(&core, &l), ["t3", "t1", "t2"]);
        l.sort_by(TicketSort::Updated);
        assert!(!l.ascending, "updated starts newest first");
        l.only = TicketOnly::Waiting;
        assert_eq!(ids(&core, &l), ["t1"]);
        l.only = TicketOnly::Parked;
        assert_eq!(ids(&core, &l), ["t3"]);
        l.only = TicketOnly::All;
        l.text = "ROSTER".into();
        assert_eq!(ids(&core, &l), ["t2"], "words match case-insensitively");
        l.text = "pta parked".into();
        assert_eq!(ids(&core, &l), ["t3"], "every word must match somewhere");
        l.text.clear();
        l.project = Some("PTA".into());
        assert_eq!(ids(&core, &l), ["t2", "t3"]);
        assert_eq!(
            crate::core::dispatch::ticket_source(core.tickets_listed(&l)[0]),
            "#9"
        );
        assert_eq!(
            crate::core::dispatch::ticket_stage(core.tickets_listed(&l)[0]),
            "plan 2/2"
        );
    }

    #[test]
    fn a_ticket_source_is_its_number_or_else_its_key() {
        use crate::core::dispatch::ticket_source;
        let view = |kind: &str, number: Option<u64>, key: Option<&str>| TicketView {
            kind: kind.into(),
            number,
            key: key.map(str::to_owned),
            ..TicketView::default()
        };
        assert_eq!(ticket_source(&view("pull-request", Some(3), None)), "PR #3");
        assert_eq!(ticket_source(&view("github", Some(104), None)), "#104");
        assert_eq!(
            ticket_source(&view("manual", None, Some("ABC-123"))),
            "ABC-123"
        );
        assert_eq!(ticket_source(&view("manual", None, None)), "");
        assert_eq!(
            ticket_source(&view("github", Some(104), Some("ABC-123"))),
            "#104",
            "a numbered ticket never shows a key"
        );
    }

    /// A close can take several passes; the ticket stays findable under
    /// Parked meanwhile, and its standing is coloured as needing a look
    /// in the table and the header alike, as is an active ticket with
    /// a question pending.
    #[test]
    fn a_closing_ticket_is_listed_under_parked_and_reads_as_urgent() {
        use crate::core::{TicketListing, TicketOnly};
        let (mut core, _) = loaded(vec![], vec![]);
        let mut st = status(None);
        let mut closing = st.tickets[0].clone();
        closing.id = "t2".into();
        closing.state = "closing".into();
        closing.decisions.clear();
        st.tickets.push(closing);
        core.dispatch(AppAction::DispatchStatus(Some(st)), Clock::at(1));
        let l = TicketListing {
            only: TicketOnly::Parked,
            ..TicketListing::default()
        };
        let listed: Vec<&str> = core
            .tickets_listed(&l)
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(listed, ["t2"]);
        assert!(core.ticket_urgent(core.ticket("t2").unwrap()));
        assert!(
            core.ticket_urgent(core.ticket("t1").unwrap()),
            "active, with a decision pending"
        );
    }

    /// The close dialog stands only while its ticket's page is on
    /// screen (the main view's, or the Dispatch window's own while that
    /// window is open) and the runner offers the close.
    #[test]
    fn a_close_dialog_stands_while_its_page_shows_and_the_close_is_offered() {
        let (mut core, _) = loaded(vec![], vec![]);
        let mut st = status(None);
        st.tickets[0].closable = true;
        core.dispatch(AppAction::DispatchStatus(Some(st.clone())), Clock::at(1));
        assert!(!core.close_dialog_stands("t1", None), "no page shows it");
        core.dispatch(AppAction::ShowTicket("t1".into()), Clock::at(2));
        assert_eq!(core.ticket_on_screen(None), Some("t1"));
        assert!(core.close_dialog_stands("t1", None));
        core.dispatch(AppAction::PopOutDispatch, Clock::at(3));
        assert_eq!(
            core.ticket_on_screen(None),
            None,
            "the window shows its own page"
        );
        assert!(core.close_dialog_stands("t1", Some("t1")));
        core.dispatch(AppAction::CloseDispatchWindow, Clock::at(4));
        core.dispatch(AppAction::ShowTicket("t1".into()), Clock::at(5));
        st.tickets[0].closable = false;
        core.dispatch(AppAction::DispatchStatus(Some(st)), Clock::at(6));
        assert!(
            !core.close_dialog_stands("t1", None),
            "its close is under way"
        );
    }

    /// The runner lists tickets newest-written first, so a ticket a
    /// watch keeps saving would carry its decision to the top on every
    /// poll. The pending list orders by when each decision was asked.
    #[test]
    fn pending_decisions_keep_the_order_they_were_asked_in_as_tickets_are_rewritten() {
        let (mut core, _) = loaded(vec![], vec![]);
        let decision = |ticket: &str, id: &str, made_ms: u64| DecisionView {
            id: id.into(),
            ticket: ticket.into(),
            state: "pending".into(),
            made_ms,
            ..DecisionView::default()
        };
        let ticket = |id: &str, updated_ms: u64, decisions: Vec<DecisionView>| TicketView {
            id: id.into(),
            project: "Orchard".into(),
            state: "active".into(),
            updated_ms,
            decisions,
            ..TicketView::default()
        };
        let mut st = status(None);
        st.tickets = vec![
            ticket("t2", 50, vec![decision("t2", "d1", 20)]),
            ticket(
                "t1",
                40,
                vec![decision("t1", "d1", 10), decision("t1", "d2", 30)],
            ),
        ];
        core.dispatch(AppAction::DispatchStatus(Some(st.clone())), Clock::at(2));
        let order = |core: &AppCore| -> Vec<(String, String)> {
            core.pending_decisions()
                .iter()
                .map(|d| (d.ticket.clone(), d.id.clone()))
                .collect()
        };
        let asked = vec![
            ("t1".to_owned(), "d1".to_owned()),
            ("t2".to_owned(), "d1".to_owned()),
            ("t1".to_owned(), "d2".to_owned()),
        ];
        assert_eq!(order(&core), asked);
        // t1 is written again (a check saved) and the runner lists it first.
        st.tickets.swap(0, 1);
        st.tickets[0].updated_ms = 60;
        core.dispatch(AppAction::DispatchStatus(Some(st)), Clock::at(3));
        assert_eq!(
            order(&core),
            asked,
            "the list does not follow the write order"
        );
    }

    #[test]
    fn a_status_is_kept_when_the_runner_goes_and_its_decisions_count_as_waiting() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let r = record(p.id, agent(), 0);
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        assert_eq!(core.waiting_count(), 0);
        core.dispatch(
            AppAction::DispatchStatus(Some(status(Some(id)))),
            Clock::at(2),
        );
        assert!(core.dispatch_state().connected);
        assert_eq!(
            core.waiting_count(),
            1,
            "a pending decision waits on the user"
        );
        assert_eq!(core.pending_decisions()[0].id, "d1");
        assert_eq!(
            core.ticket_of_session(id).map(|t| t.number),
            Some(Some(104))
        );
        core.dispatch(AppAction::DispatchStatus(None), Clock::at(3));
        assert!(!core.dispatch_state().connected);
        assert_eq!(
            core.ticket("t1").map(|t| t.stage),
            Some(1),
            "the last status stays"
        );
        core.dispatch(AppAction::ShowTicket("t1".into()), Clock::at(4));
        assert_eq!(core.view(), View::Ticket("t1".into()));
        core.dispatch(AppAction::ShowTicket("nope".into()), Clock::at(5));
        assert_eq!(core.view(), View::Ticket("t1".into()));
        assert!(core.notice().is_some_and(|n| n.is_error));
    }

    #[test]
    fn answering_a_decision_is_one_call_whose_reply_updates_the_ticket() {
        let (mut core, _) = loaded(vec![], vec![]);
        let decide = AppAction::DispatchDecide {
            ticket: "t1".into(),
            decision: "d1".into(),
            answer: "frontend".into(),
            note: None,
        };
        let e = core.dispatch(decide.clone(), Clock::at(1));
        assert!(
            !e.iter().any(|e| matches!(e, Effect::DispatchCall(_))),
            "no runner, no call"
        );
        assert!(core.notice().is_some_and(|n| n.is_error));
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(2));
        let e = core.dispatch(decide, Clock::at(3));
        let body = Body::Decide {
            ticket: "t1".into(),
            decision: "d1".into(),
            answer: "frontend".into(),
            note: None,
            by: None,
        };
        assert!(e.contains(&Effect::DispatchCall(body.clone())));
        let mut answered = core.ticket("t1").unwrap().decisions[0].clone();
        answered.state = "answered".into();
        answered.answer = Some("frontend".into());
        core.dispatch(
            AppAction::DispatchReplied {
                body: body.clone(),
                result: Ok(Reply::Decided(answered)),
            },
            Clock::at(4),
        );
        assert_eq!(core.pending_decisions().len(), 0);
        assert_eq!(core.waiting_count(), 0);
        core.dispatch(
            AppAction::DispatchReplied {
                body,
                result: Ok(Reply::failed("no such decision")),
            },
            Clock::at(5),
        );
        assert!(
            core.notices()
                .iter()
                .any(|n| n.text.contains("no such decision"))
        );
        // An artifact is asked for once and kept by path.
        let read = AppAction::DispatchReadArtifact {
            ticket: "t1".into(),
            path: "/dispatch/t1/notes.md".into(),
        };
        let e = core.dispatch(read.clone(), Clock::at(6));
        assert!(
            e.iter()
                .any(|e| matches!(e, Effect::DispatchCall(Body::Artifact { .. })))
        );
        core.dispatch(
            AppAction::DispatchReplied {
                body: Body::Artifact {
                    ticket: "t1".into(),
                    path: "/dispatch/t1/notes.md".into(),
                },
                result: Ok(Reply::Artifact {
                    text: "# notes".into(),
                }),
            },
            Clock::at(7),
        );
        let e = core.dispatch(read, Clock::at(8));
        assert!(e.is_empty(), "already read");
        assert_eq!(
            core.dispatch_state()
                .artifacts
                .get(std::path::Path::new("/dispatch/t1/notes.md"))
                .map(String::as_str),
            Some("# notes")
        );
        // A lost connection is reported once and marks the runner gone.
        core.dispatch(
            AppAction::DispatchReplied {
                body: Body::Status,
                result: Err("connection reset".into()),
            },
            Clock::at(9),
        );
        assert!(!core.dispatch_state().connected);
    }

    #[test]
    fn the_console_is_made_once_in_its_own_space_and_commands_are_typed_into_it() {
        let (mut core, _) = loaded(vec![], vec![]);
        core.dispatch(
            AppAction::DispatchConfigured {
                command: "/opt/sb/dispatch".into(),
                data_dir: "/dispatch".into(),
                switchboard_data_dir: "/sb".into(),
            },
            Clock::at(1),
        );
        let e = core.dispatch(AppAction::DispatchConsole("decisions".into()), Clock::at(2));
        let console = core.console().expect("a console was made");
        let record = core.session(console).unwrap().clone();
        assert_eq!(record.name, CONSOLE_NAME);
        assert_eq!(record.kind, SessionKind::Shell);
        assert_eq!(record.cwd, PathBuf::from("/dispatch"));
        let project = core.workspace(record.project).unwrap().project.clone();
        assert_eq!(project.name, CONSOLE_SPACE);
        assert_eq!(project.root, PathBuf::from("/dispatch"));
        let space = core
            .spaces()
            .iter()
            .find(|s| s.id == project.space)
            .unwrap();
        assert_eq!(space.name, CONSOLE_SPACE);
        assert_eq!(core.settings().dispatch_console, Some(console));
        assert!(
            e.iter()
                .any(|e| matches!(e, Effect::Spawn { id, .. } if *id == console))
        );
        assert!(
            !e.iter().any(|e| matches!(e, Effect::SendInput { .. })),
            "nothing typed into a shell that is not up yet"
        );
        assert_ne!(
            core.view(),
            View::Board(project.id),
            "the page did not change"
        );
        // Up now: the command line is the executable and the words.
        core.dispatch(AppAction::HostListed(vec![running(console)]), Clock::at(3));
        let e = core.dispatch(AppAction::DispatchConsole("decisions".into()), Clock::at(4));
        assert!(e.iter().any(
            |e| matches!(e, Effect::SendInput { text, .. } if text == "'/opt/sb/dispatch' decisions")
        ));
        let e = core.dispatch(AppAction::DispatchConsole("!ls -la".into()), Clock::at(5));
        assert!(
            e.iter()
                .any(|e| matches!(e, Effect::SendInput { text, .. } if text == "ls -la"))
        );
        core.dispatch(AppAction::OpenDispatchConsole, Clock::at(6));
        assert_eq!(
            core.workspace(record.project).unwrap().sessions.len(),
            1,
            "the console is found, not made again"
        );
        // Gone, it is made again on the next command.
        core.dispatch(AppAction::RemoveSession(console), Clock::at(7));
        core.dispatch(AppAction::DispatchConsole("status".into()), Clock::at(8));
        let again = core.console().expect("made again");
        assert_ne!(again, console);
    }

    fn configured(core: &mut AppCore, command: &str) {
        core.dispatch(
            AppAction::DispatchConfigured {
                command: command.into(),
                data_dir: "/dispatch".into(),
                switchboard_data_dir: "/sb".into(),
            },
            Clock::at(1),
        );
    }

    fn runner_argv(command: &str) -> Launch {
        Launch::Argv(
            [
                "/usr/bin/env",
                "RUST_LOG=info",
                "DISPATCH_DATA_DIR=/dispatch",
                "SWITCHBOARD_DATA_DIR=/sb",
                command,
                "run",
            ]
            .map(String::from)
            .to_vec(),
        )
    }

    fn spawns(effects: &[Effect], id: RecordId) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::Spawn { id: x, .. } if *x == id))
            .count()
    }

    /// A runner the app started, up and answering.
    fn runner_up(core: &mut AppCore) -> RecordId {
        core.dispatch(AppAction::DispatchRunnerStart, Clock::at(2));
        let id = core.runner().expect("a runner");
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(3));
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(4));
        id
    }

    #[test]
    fn the_runner_toggle_makes_one_autostart_service_beside_the_console() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        core.dispatch(AppAction::OpenDispatchConsole, Clock::at(2));
        let console = core.console().unwrap();
        let e = core.dispatch(AppAction::DispatchRunnerStart, Clock::at(3));
        let id = core.runner().expect("a runner was made");
        let record = core.session(id).unwrap().clone();
        assert_eq!(record.name, RUNNER_NAME);
        assert_eq!(record.kind, SessionKind::Service);
        assert_eq!(record.project, core.session(console).unwrap().project);
        assert_eq!(record.cwd, PathBuf::from("/dispatch"));
        assert_eq!(record.launch, runner_argv("/opt/sb/dispatch"));
        assert!(record.autostart && record.effective_autostart());
        assert_eq!(core.settings().dispatch_runner, Some(id));
        assert_eq!(spawns(&e, id), 1);
        assert!(e.iter().any(|e| matches!(e, Effect::Save(_))));
        assert!(e.iter().any(|e| matches!(e, Effect::SaveSettings(_))));
        assert_eq!(record.runs.len(), 1);
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(4));
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(5));
        let e = core.dispatch(AppAction::DispatchRunnerStart, Clock::at(6));
        assert_eq!(spawns(&e, id), 0, "a running runner is left as it is");
        assert_eq!(core.workspace(record.project).unwrap().sessions.len(), 2);
        let e = core.dispatch(AppAction::DispatchRunnerStop, Clock::at(7));
        assert!(e.iter().any(|e| matches!(e, Effect::Kill(_))));
        let record = core.session(id).unwrap();
        assert!(!record.autostart);
        let run = record.last_run().unwrap();
        assert!(run.ended.is_some());
        assert_eq!(run.exit, None);
        assert!(!core.is_running(id));
    }

    #[test]
    fn stop_then_start_before_any_poll_waits_for_the_old_runner() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(5));
        core.dispatch(AppAction::DispatchRunnerStop, Clock::at(1000));
        let e = core.dispatch(AppAction::DispatchRunnerStart, Clock::at(1100));
        assert_eq!(spawns(&e, id), 0, "the old runner may still hold the lock");
        assert!(core.notice().is_none());
        assert_eq!(core.session(id).unwrap().runs.len(), 1);
        assert!(core.session(id).unwrap().autostart);
        assert!(matches!(
            core.dispatch_state().runner_stop,
            RunnerStop::StartWhenStopped { .. }
        ));
        // The killed runner still answering, then a silence too soon.
        let e = core.dispatch(
            AppAction::DispatchStatus(Some(status(None))),
            Clock::at(2000),
        );
        assert_eq!(spawns(&e, id), 0);
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(3000));
        assert_eq!(spawns(&e, id), 0, "a silence before RUNNER_LET_GO");
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(4000));
        assert_eq!(spawns(&e, id), 1);
        assert_eq!(core.session(id).unwrap().runs.len(), 2);
        assert_eq!(core.dispatch_state().runner_stop, RunnerStop::None);
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(5000));
        assert_eq!(spawns(&e, id), 0, "launched once");

        // Up but never answered, as while it starts: the same wait.
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(5100));
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(5200));
        assert!(!core.dispatch_state().connected);
        core.dispatch(AppAction::DispatchRunnerStop, Clock::at(6000));
        let e = core.dispatch(AppAction::DispatchRunnerStart, Clock::at(6100));
        assert_eq!(spawns(&e, id), 0);
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(9000));
        assert_eq!(spawns(&e, id), 1);

        // Stopped with no pane, a Start launches at once.
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(9100));
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(9200));
        core.dispatch(AppAction::DispatchRunnerStop, Clock::at(9300));
        assert_eq!(core.dispatch_state().runner_stop, RunnerStop::None);
        let e = core.dispatch(AppAction::DispatchRunnerStart, Clock::at(9400));
        assert_eq!(spawns(&e, id), 1);
    }

    #[test]
    fn a_stop_withdraws_a_start_queued_behind_an_earlier_stop() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::DispatchRunnerStop, Clock::at(1000));
        core.dispatch(AppAction::DispatchRunnerStart, Clock::at(1100));
        core.dispatch(AppAction::DispatchRunnerStop, Clock::at(1200));
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(5000));
        assert_eq!(spawns(&e, id), 0);
        assert!(!core.session(id).unwrap().autostart);
    }

    fn control_runner(
        core: &mut AppCore,
        verb: switchboard_control::RunnerVerb,
        at: u64,
    ) -> (Vec<Effect>, Option<String>) {
        let op = format!("op-{at}");
        let e = core.dispatch(
            AppAction::Control {
                op: op.clone(),
                action: crate::core::ControlAction::DispatchRunner(verb),
            },
            Clock::at(at),
        );
        let outcome = core.take_control_outcome(&op).expect("an outcome");
        (e, outcome.error)
    }

    fn kills(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::Kill(_)))
            .count()
    }

    /// The runner's record as every save in `effects` holds it.
    fn saved_autostart(effects: &[Effect], id: RecordId) -> Vec<bool> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Save(ws) => ws.sessions.iter().find(|s| s.id == id),
                _ => None,
            })
            .map(|s| s.autostart)
            .collect()
    }

    #[test]
    fn a_control_restart_kills_once_and_starts_after_the_old_runner_lets_go() {
        use switchboard_control::RunnerVerb;
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(5));
        let (e, error) = control_runner(&mut core, RunnerVerb::Restart, 1000);
        assert_eq!(error, None);
        assert_eq!(kills(&e), 1);
        assert_eq!(spawns(&e, id), 0, "the old runner may still hold the lock");
        assert_eq!(core.runner_standing(), RunnerStanding::StartQueued);
        let saved = saved_autostart(&e, id);
        assert!(!saved.is_empty() && saved.iter().all(|a| *a), "{saved:?}");
        assert!(core.session(id).unwrap().autostart);
        assert!(core.notice().is_none());
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(4100));
        assert_eq!(spawns(&e, id), 1);
        assert!(saved_autostart(&e, id).iter().all(|a| *a));
    }

    /// `status(None)` from a runner that started with `runner`, plus an
    /// open attempt of `kind` at `stage` when given.
    fn stale_status(runner: BuildId, open: Option<(&str, &str)>) -> Status {
        let mut st = status(None);
        st.runner = runner;
        if let Some((kind, stage)) = open {
            st.tickets[0].attempts.push(AttemptView {
                stage: stage.into(),
                n: 1,
                kind: kind.into(),
                state: "running".into(),
                ..AttemptView::default()
            });
        }
        st
    }

    fn notices_with(core: &AppCore, text: &str) -> usize {
        core.notices()
            .iter()
            .filter(|n| n.text.contains(text))
            .count()
    }

    /// After a restart's kill: the old runner gone, the new one spawned
    /// and listed, as the next polls would find it.
    fn restarted(core: &mut AppCore, id: RecordId, at: u64) {
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(at));
        assert_eq!(spawns(&e, id), 1, "the new runner launched");
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(at + 1));
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(at + 2));
    }

    #[test]
    fn a_runner_with_no_recorded_build_is_restarted_once_while_idle() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        let blank = stale_status(BuildId::default(), None);
        let e = core.dispatch(AppAction::DispatchStatus(Some(blank.clone())), Clock::at(5));
        assert_eq!(kills(&e), 1);
        assert_eq!(core.runner_standing(), RunnerStanding::StartQueued);
        assert!(core.session(id).unwrap().autostart);
        assert_eq!(notices_with(&core, "Restarting the runner"), 1);
        restarted(&mut core, id, 4100);
        // The disk binary is as old: no second restart, one notice.
        for at in 0..5 {
            let e = core.dispatch(
                AppAction::DispatchStatus(Some(blank.clone())),
                Clock::at(5000 + at),
            );
            assert_eq!(kills(&e), 0);
        }
        assert_eq!(notices_with(&core, "Restarting the runner"), 1);
        assert_eq!(notices_with(&core, "was restarted and still runs"), 1);
        // A new file on disk is worth one more.
        core.dispatch(
            AppAction::DispatchBuildOnDisk(Some(BuildId {
                mtime_ms: 9,
                len: 9,
                ..BuildId::default()
            })),
            Clock::at(6000),
        );
        let e = core.dispatch(AppAction::DispatchStatus(Some(blank)), Clock::at(6001));
        assert_eq!(kills(&e), 1);
        assert_eq!(notices_with(&core, "Restarting the runner"), 2);
    }

    #[test]
    fn an_open_agent_attempt_holds_the_restart_and_is_noticed_once() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        runner_up(&mut core);
        let old = BuildId {
            version: "0.0.1".into(),
            ..BuildId::default()
        };
        let busy = stale_status(old.clone(), Some(("agent", "plan")));
        for at in 0..5 {
            let e = core.dispatch(
                AppAction::DispatchStatus(Some(busy.clone())),
                Clock::at(5 + at),
            );
            assert_eq!(kills(&e), 0, "an attempt is open");
        }
        assert_eq!(core.runner_stale(), Some(StaleWhy::Version));
        assert_eq!(
            notices_with(&core, "It restarts when no attempt is open"),
            1
        );
        let e = core.dispatch(
            AppAction::DispatchStatus(Some(stale_status(old, None))),
            Clock::at(20),
        );
        assert_eq!(kills(&e), 1, "restarted on the poll after it closed");
    }

    #[test]
    fn a_stale_runner_started_outside_the_app_is_noticed_and_not_restarted() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let old = BuildId {
            version: "0.0.1".into(),
            ..BuildId::default()
        };
        for at in 0..3 {
            let e = core.dispatch(
                AppAction::DispatchStatus(Some(stale_status(old.clone(), None))),
                Clock::at(5 + at),
            );
            assert_eq!(kills(&e), 0, "the app restarts only its own");
        }
        assert_eq!(core.runner_standing(), RunnerStanding::Outside);
        assert_eq!(core.runner_stale(), Some(StaleWhy::Version));
        assert_eq!(notices_with(&core, "started outside the app"), 1);
    }

    #[test]
    fn a_gate_waiting_on_the_owner_is_not_busy_and_a_working_gate_is() {
        let old = BuildId {
            version: "0.0.1".into(),
            ..BuildId::default()
        };
        // `status` has a pending `lanes` decision.
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        runner_up(&mut core);
        let waiting = stale_status(old.clone(), Some(("gate-only", "lanes")));
        let e = core.dispatch(AppAction::DispatchStatus(Some(waiting)), Clock::at(5));
        assert_eq!(kills(&e), 1, "an owner wait is not busy");

        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        runner_up(&mut core);
        let deploy = stale_status(old, Some(("gate-only", "deploy")));
        let e = core.dispatch(AppAction::DispatchStatus(Some(deploy)), Clock::at(5));
        assert_eq!(kills(&e), 0, "a working gate may be a deploy");
        assert_eq!(core.runner_restart_refusal(), Some(RUNNER_GATE_RUNS));
        let e = core.dispatch(AppAction::DispatchRunnerRestart, Clock::at(6));
        assert_eq!(kills(&e), 0);
        assert_eq!(notices_with(&core, RUNNER_GATE_RUNS), 1);
    }

    #[test]
    fn the_restart_button_restarts_whenever_no_gate_works() {
        let old = BuildId {
            version: "0.0.1".into(),
            ..BuildId::default()
        };
        // Idle, and with an agent attempt open: the click accepts it.
        for open in [None, Some(("agent", "plan"))] {
            let (mut core, _) = loaded(vec![], vec![]);
            configured(&mut core, "/opt/sb/dispatch");
            runner_up(&mut core);
            let st = stale_status(old.clone(), open);
            core.dispatch(AppAction::DispatchStatus(Some(st)), Clock::at(5));
            let e = core.dispatch(AppAction::DispatchRunnerRestart, Clock::at(6));
            assert_eq!(kills(&e), usize::from(open.is_some()), "{open:?}");
        }
        // After the automatic restart is spent, a click still restarts.
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        let st = stale_status(old, None);
        core.dispatch(AppAction::DispatchStatus(Some(st.clone())), Clock::at(5));
        restarted(&mut core, id, 4100);
        core.dispatch(AppAction::DispatchStatus(Some(st)), Clock::at(5000));
        let e = core.dispatch(AppAction::DispatchRunnerRestart, Clock::at(5001));
        assert_eq!(kills(&e), 1);
        // Not up: refused.
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let e = core.dispatch(AppAction::DispatchRunnerRestart, Clock::at(5));
        assert_eq!(kills(&e), 0);
        assert_eq!(core.runner_restart_refusal(), Some(RUNNER_NOT_UP));
    }

    #[test]
    fn a_control_stop_or_start_does_what_the_buttons_do() {
        use switchboard_control::RunnerVerb;
        let pair = |verb: RunnerVerb, button: AppAction| {
            let (mut by_port, _) = loaded(vec![], vec![]);
            configured(&mut by_port, "/opt/sb/dispatch");
            let (mut by_button, _) = loaded(vec![], vec![]);
            configured(&mut by_button, "/opt/sb/dispatch");
            runner_up(&mut by_port);
            runner_up(&mut by_button);
            let (port, error) = control_runner(&mut by_port, verb, 1000);
            assert_eq!(error, None);
            let button = by_button.dispatch(button, Clock::at(1000));
            // Each core made its own runner, so the effects are compared
            // by kind and by what the runner's saved record says.
            let kinds = |e: &[Effect]| -> Vec<String> {
                e.iter()
                    .map(|e| {
                        let text = format!("{e:?}");
                        text.split(['(', ' ']).next().unwrap_or_default().to_owned()
                    })
                    .collect()
            };
            assert_eq!(kinds(&port), kinds(&button), "{verb:?}");
            assert_eq!(
                saved_autostart(&port, by_port.runner().unwrap()),
                saved_autostart(&button, by_button.runner().unwrap()),
                "{verb:?}"
            );
            assert_eq!(
                by_port.runner_standing(),
                by_button.runner_standing(),
                "{verb:?}"
            );
        };
        pair(RunnerVerb::Stop, AppAction::DispatchRunnerStop);
        pair(RunnerVerb::Start, AppAction::DispatchRunnerStart);
    }

    #[test]
    fn a_control_stop_with_nothing_to_stop_succeeds_and_kills_nothing() {
        use switchboard_control::RunnerVerb;
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let (e, error) = control_runner(&mut core, RunnerVerb::Stop, 2);
        assert_eq!((kills(&e), error), (0, None), "no runner record");

        let id = runner_up(&mut core);
        let (e, error) = control_runner(&mut core, RunnerVerb::Stop, 1000);
        assert_eq!((kills(&e), error), (1, None));
        assert_eq!(core.runner_standing(), RunnerStanding::Stopping);
        let (e, error) = control_runner(&mut core, RunnerVerb::Stop, 1100);
        assert_eq!(
            (kills(&e), error),
            (0, None),
            "a second stop while stopping"
        );

        // Stopped, with the record still saying it comes back.
        core.dispatch(AppAction::DispatchStatus(None), Clock::at(5000));
        assert_eq!(core.runner_standing(), RunnerStanding::Stopped);
        core.edit_session(id, &mut super::super::action::Out::default(), |s| {
            s.autostart = true;
        });
        let (e, error) = control_runner(&mut core, RunnerVerb::Stop, 6000);
        assert_eq!((kills(&e), error), (0, None));
        assert_eq!(saved_autostart(&e, id), vec![false]);
        assert!(!core.session(id).unwrap().autostart);
    }

    #[test]
    fn a_control_stop_or_restart_of_a_runner_outside_the_app_is_an_error() {
        use switchboard_control::RunnerVerb;
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(2));
        let (e, error) = control_runner(&mut core, RunnerVerb::Stop, 3);
        assert_eq!(error.as_deref(), Some(RUNNER_STOP_OUTSIDE));
        assert_eq!(kills(&e), 0);
        let (e, error) = control_runner(&mut core, RunnerVerb::Restart, 4);
        assert_eq!(error.as_deref(), Some(RUNNER_OUTSIDE));
        assert_eq!(kills(&e), 0);
        assert!(!e.iter().any(|e| matches!(e, Effect::Spawn { .. })));
        assert!(core.notice().is_none());
    }

    #[test]
    fn a_control_restart_with_nothing_running_starts_at_once() {
        use switchboard_control::RunnerVerb;
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let (e, error) = control_runner(&mut core, RunnerVerb::Restart, 2);
        assert_eq!(error, None);
        let id = core.runner().expect("a runner was made");
        assert_eq!(spawns(&e, id), 1);
        assert_eq!(kills(&e), 0);
    }

    #[test]
    fn start_is_refused_while_a_runner_outside_the_app_answers() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(2));
        let e = core.dispatch(AppAction::DispatchRunnerStart, Clock::at(3));
        assert!(!e.iter().any(|e| matches!(e, Effect::Spawn { .. })));
        assert_eq!(core.notice().map(|n| n.text.as_str()), Some(RUNNER_OUTSIDE));
    }

    #[test]
    fn start_is_refused_without_a_dispatch_beside_the_app() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "dispatch");
        let e = core.dispatch(AppAction::DispatchRunnerStart, Clock::at(2));
        assert!(core.runner().is_none());
        assert!(core.settings().dispatch_runner.is_none());
        assert!(!e.iter().any(|e| matches!(e, Effect::Spawn { .. })));
        assert_eq!(
            core.notice().map(|n| n.text.as_str()),
            Some(RUNNER_NO_COMMAND)
        );
    }

    #[test]
    fn a_queued_start_is_dropped_while_a_runner_keeps_answering() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(5));
        core.dispatch(AppAction::DispatchRunnerStop, Clock::at(1000));
        core.dispatch(AppAction::DispatchRunnerStart, Clock::at(1100));
        let e = core.dispatch(
            AppAction::DispatchStatus(Some(status(None))),
            Clock::at(3000),
        );
        assert_eq!(spawns(&e, id), 0);
        assert_eq!(core.runner_standing(), RunnerStanding::StartQueued);
        let e = core.dispatch(
            AppAction::DispatchStatus(Some(status(None))),
            Clock::at(4000),
        );
        assert_eq!(spawns(&e, id), 0);
        assert_eq!(core.dispatch_state().runner_stop, RunnerStop::None);
        assert_eq!(core.runner_standing(), RunnerStanding::Outside);
        assert_eq!(
            core.notice().map(|n| n.text.as_str()),
            Some(RUNNER_STILL_ANSWERS)
        );
        assert!(!core.session(id).unwrap().autostart);
        assert_eq!(core.runner_refusal(), Some(RUNNER_OUTSIDE));
    }

    #[test]
    fn the_runner_standing_follows_the_pane_the_stop_and_the_port() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "dispatch");
        assert_eq!(core.runner_standing(), RunnerStanding::Stopped);
        assert_eq!(core.runner_refusal(), Some(RUNNER_NO_COMMAND));
        configured(&mut core, "/opt/sb/dispatch");
        assert_eq!(core.runner_refusal(), None);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(2));
        assert_eq!(core.runner_standing(), RunnerStanding::Outside);
        core.dispatch(AppAction::DispatchStatus(None), Clock::at(3));
        assert_eq!(core.runner_standing(), RunnerStanding::Gone);
        let id = runner_up(&mut core);
        assert_eq!(core.runner_standing(), RunnerStanding::Starting);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(5));
        let up = core.runner_standing();
        assert!(matches!(up, RunnerStanding::Up { .. }));
        assert!(up.up() && up.stoppable());
        core.dispatch(AppAction::DispatchRunnerStop, Clock::at(1000));
        assert_eq!(core.runner_standing(), RunnerStanding::Stopping);
        assert!(!core.runner_standing().stoppable());
        core.dispatch(AppAction::DispatchRunnerStart, Clock::at(1100));
        assert_eq!(core.runner_standing(), RunnerStanding::StartQueued);
        assert!(core.runner_standing().stoppable());
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1200));
        assert!(matches!(core.runner_standing(), RunnerStanding::Up { .. }));
    }

    #[test]
    fn a_bare_dispatch_never_replaces_a_started_runner_s_executable() {
        let proj = project(CONSOLE_SPACE);
        let mut ws = Workspace::new(proj.clone());
        let mut r = record(proj.id, SessionKind::Service, 0);
        r.name = RUNNER_NAME.into();
        r.cwd = "/dispatch".into();
        r.launch = runner_argv("/old/dispatch");
        r.autostart = true;
        let id = r.id;
        ws.sessions.push(r);
        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                workspaces: vec![ws],
                settings: Settings {
                    dispatch_runner: Some(id),
                    ..Settings::default()
                },
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        configured(&mut core, "dispatch");
        assert_eq!(
            core.session(id).unwrap().launch,
            runner_argv("/old/dispatch")
        );
        let listed = core.dispatch(AppAction::HostListed(vec![]), Clock::at(2));
        assert!(listed.iter().any(|e| matches!(
            e,
            Effect::Spawn { id: x, spec } if *x == id
                && spec.command.as_ref().unwrap().contains(&"/old/dispatch".to_owned())
        )));
    }

    #[test]
    fn a_started_runner_comes_back_on_the_next_load_with_the_current_executable() {
        for autostart in [true, false] {
            let proj = project(CONSOLE_SPACE);
            let mut ws = Workspace::new(proj.clone());
            let mut r = record(proj.id, SessionKind::Service, 0);
            r.name = RUNNER_NAME.into();
            r.cwd = "/dispatch".into();
            r.launch = runner_argv("/old/dispatch");
            r.autostart = autostart;
            let id = r.id;
            ws.sessions.push(r);
            let mut core = AppCore::new();
            core.dispatch(
                AppAction::StoreLoaded(Ok(Loaded {
                    workspaces: vec![ws],
                    settings: Settings {
                        dispatch_runner: Some(id),
                        ..Settings::default()
                    },
                    ..Loaded::default()
                })),
                Clock::at(0),
            );
            configured(&mut core, "/new/dispatch");
            assert_eq!(
                core.session(id).unwrap().launch,
                runner_argv("/new/dispatch")
            );
            let listed = core.dispatch(AppAction::HostListed(vec![]), Clock::at(2));
            let spawned: Vec<_> = listed
                .iter()
                .filter_map(|e| match e {
                    Effect::Spawn { id: x, spec } if *x == id => Some(spec.clone()),
                    _ => None,
                })
                .collect();
            if autostart {
                assert_eq!(spawned.len(), 1);
                assert!(
                    spawned[0]
                        .command
                        .as_ref()
                        .unwrap()
                        .contains(&"/new/dispatch".to_owned())
                );
            } else {
                assert!(spawned.is_empty());
            }
        }
    }

    /// Dispatch marks a ticket's session waiting for the same decision
    /// the status lists, so the badge counts it once; an agent asking
    /// for itself still counts on top.
    #[test]
    fn a_tickets_agent_at_a_prompt_of_its_own_is_listed_with_its_attempt() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.waiting_on = Some("lanes decision".into());
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        let mut status = status(Some(id));
        status.tickets[0].attempts[0].state = "running".into();
        status.tickets[0].attempts[0].stage = "implement".into();
        status.tickets[0].attempts[0].context = "backend".into();
        core.dispatch(AppAction::DispatchStatus(Some(status)), Clock::at(2));
        assert!(
            core.waiting_agents().is_empty(),
            "Dispatch's own mark is not the agent waiting"
        );
        core.dispatch(AppAction::PromptSeen { id, seen: true }, Clock::at(3));
        let agents = core.waiting_agents();
        assert_eq!(agents.len(), 1);
        assert_eq!(
            (
                agents[0].session,
                agents[0].ticket.as_str(),
                agents[0].stage.as_str(),
                agents[0].context.as_str()
            ),
            (id, "t1", "implement", "backend")
        );
        assert_eq!(agents[0].reason, "Claude asks whether to trust this folder");
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(EventKind::SessionStart, 100)
            }]),
            Clock::at(4),
        );
        assert!(core.waiting_agents().is_empty());
        // A permission request of its own, with its reason.
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                seq: 1,
                ..event(
                    EventKind::PermissionRequested {
                        tool: Some("Bash".into()),
                    },
                    2_000,
                )
            }]),
            Clock::at(5),
        );
        let agents = core.waiting_agents();
        assert_eq!(agents.len(), 1, "{agents:?}");
        assert!(agents[0].reason.contains("Bash"), "{}", agents[0].reason);
    }

    #[test]
    fn the_trust_question_is_answered_with_keys_only_while_it_shows() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let r = record(p.id, agent(), 0);
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        let effects = core.dispatch(AppAction::TrustFolder(id), Clock::at(2));
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::SendKeys { .. })),
            "no question, no keys: {effects:?}"
        );
        assert!(core.notice().is_some());
        core.dispatch(AppAction::PromptSeen { id, seen: true }, Clock::at(3));
        let effects = core.dispatch(AppAction::TrustFolder(id), Clock::at(4));
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::SendKeys { host, bytes }
                if host.0 == id.host_name() && bytes == crate::core::action::TRUST_YES_KEYS
        )));
        assert!(
            !core.at_trust_prompt(id),
            "answered, until the pane says otherwise"
        );
    }

    #[test]
    fn claudes_trust_prompt_is_the_users_turn_until_a_hook_runs() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.waiting_on = Some("lanes decision".into());
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        core.dispatch(
            AppAction::DispatchStatus(Some(status(Some(id)))),
            Clock::at(2),
        );
        assert!(!core.counts_as_waiting(id), "the mark alone is Dispatch's");
        core.dispatch(AppAction::PromptSeen { id, seen: true }, Clock::at(3));
        assert_eq!(core.card_state(id), CardState::WaitingOnYou);
        assert!(core.at_trust_prompt(id));
        assert!(
            core.counts_as_waiting(id),
            "a prompt of Claude's own is the user's, whatever Dispatch marked"
        );
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(EventKind::SessionStart, 100)
            }]),
            Clock::at(4),
        );
        assert!(
            !core.at_trust_prompt(id),
            "the first hook means it was answered"
        );
        assert!(!core.counts_as_waiting(id));
        // Seen again then gone from the pane, without any hook.
        core.dispatch(AppAction::PromptSeen { id, seen: true }, Clock::at(5));
        core.dispatch(AppAction::PromptSeen { id, seen: false }, Clock::at(6));
        assert!(!core.at_trust_prompt(id));
    }

    #[test]
    fn a_session_waiting_only_for_dispatch_is_counted_once_with_its_decision() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.waiting_on = Some("lanes decision".into());
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        assert_eq!(core.card_state(id), CardState::WaitingOnYou);
        assert_eq!(
            core.waiting_count(),
            1,
            "before any status the mark is all there is"
        );
        core.dispatch(
            AppAction::DispatchStatus(Some(status(Some(id)))),
            Clock::at(2),
        );
        assert_eq!(
            core.waiting_count(),
            1,
            "the decision, not the mark and the decision"
        );
        assert_eq!(core.waiting_count_in(p.space), 0);
        assert!(!core.counts_as_waiting(id));
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(EventKind::PermissionRequested { tool: None }, 100)
            }]),
            Clock::at(3),
        );
        assert!(
            core.counts_as_waiting(id),
            "an agent asking for itself counts"
        );
        assert_eq!(core.waiting_count(), 2);
    }

    #[test]
    fn a_session_that_asks_waits_on_the_owner_until_their_next_prompt() {
        use crate::core::{ControlAction, token_hash};
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.token_hash = Some(token_hash("t"));
        // Dispatch's mark alone does not count once its status is seen,
        // so the ask is what makes the session count below.
        r.waiting_on = Some("finalize?".into());
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(2));
        assert!(!core.counts_as_waiting(id));
        let before = core.waiting_count();
        let e = core.dispatch(
            AppAction::Control {
                op: "a".into(),
                action: ControlAction::Ask {
                    id,
                    token: "t".into(),
                    message: Some("merge now or run the checks first?".into()),
                    kind: None,
                    choices: vec![],
                },
            },
            Clock::at(5_000),
        );
        assert_eq!(saves(&e), 1);
        assert_eq!(core.take_control_outcome("a").unwrap().error, None);
        assert_eq!(core.card_state(id), CardState::WaitingOnYou);
        assert_eq!(
            core.waiting_reason(id).as_deref(),
            Some("merge now or run the checks first?")
        );
        assert!(
            core.counts_as_waiting(id),
            "an ask is the owner's, not Dispatch's"
        );
        assert_eq!(core.waiting_count(), before + 1);
        let prompt = |at| {
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(EventKind::PromptSubmitted, at)
            }])
        };
        core.dispatch(prompt(5_000), Clock::at(5_100));
        assert!(
            core.session(id).unwrap().asking.is_some(),
            "the prompt that started the asking turn does not answer it"
        );
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(
                    EventKind::Stopped {
                        last_message: None,
                        pending: None,
                    },
                    8_000,
                )
            }]),
            Clock::at(8_100),
        );
        core.dispatch(prompt(9_000), Clock::at(9_100));
        assert_eq!(core.session(id).unwrap().asking, None);
    }

    /// A running agent that asked at `1_000`, with a token for the ask.
    fn asking_core() -> (AppCore, RecordId) {
        use crate::core::{ControlAction, token_hash};
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.token_hash = Some(token_hash("t"));
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        core.dispatch(
            AppAction::Control {
                op: "a".into(),
                action: ControlAction::Ask {
                    id,
                    token: "t".into(),
                    message: Some("merge now?".into()),
                    kind: None,
                    choices: vec![],
                },
            },
            Clock::at(1_000),
        );
        assert!(core.session(id).unwrap().asking.is_some());
        (core, id)
    }

    fn hook(core: &mut AppCore, id: RecordId, kind: EventKind, at: u64) {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(kind, at)
            }]),
            Clock::at(at + 1),
        );
    }

    fn stopped() -> EventKind {
        EventKind::Stopped {
            last_message: None,
            pending: None,
        }
    }

    /// A background task's notification or a harness reminder starts a
    /// turn, but the owner has not answered.
    #[test]
    fn an_injected_prompt_leaves_the_ask_standing() {
        let (mut core, id) = asking_core();
        hook(&mut core, id, EventKind::PromptInjected, 2_000);
        assert_eq!(core.session(id).unwrap().activity, Activity::Working);
        assert!(core.session(id).unwrap().asking.is_some());
        assert_eq!(core.card_state(id), CardState::WaitingOnYou);
        assert_eq!(core.standing_ask(id), Some("merge now?"));
    }

    /// A prompt the helper reads as typed clears only when no turn is
    /// open: one that arrives mid-turn is a reminder it could not flag.
    #[test]
    fn a_typed_prompt_answers_only_between_turns() {
        let (mut core, id) = asking_core();
        hook(&mut core, id, EventKind::ToolFinished, 2_000);
        hook(&mut core, id, EventKind::PromptSubmitted, 3_000);
        assert!(
            core.session(id).unwrap().asking.is_some(),
            "a turn was open"
        );
        hook(&mut core, id, stopped(), 4_000);
        hook(&mut core, id, EventKind::PromptSubmitted, 5_000);
        assert_eq!(core.session(id).unwrap().asking, None);
    }

    /// An injected turn's own stop does not let a later unflagged
    /// reminder, inside the next injected turn, pass for the owner.
    #[test]
    fn a_reminder_inside_an_injected_turn_does_not_answer() {
        let (mut core, id) = asking_core();
        hook(&mut core, id, EventKind::PromptInjected, 2_000);
        hook(&mut core, id, stopped(), 3_000);
        hook(&mut core, id, EventKind::PromptInjected, 4_000);
        hook(&mut core, id, EventKind::PromptSubmitted, 5_000);
        assert!(core.session(id).unwrap().asking.is_some());
        hook(&mut core, id, stopped(), 6_000);
        hook(&mut core, id, EventKind::PromptSubmitted, 7_000);
        assert_eq!(core.session(id).unwrap().asking, None);
    }

    /// A prompt another tool sends with `session.send` (Dispatch's
    /// dirty-tree nudge) is not the owner's answer; one the owner sends
    /// from the app is.
    #[test]
    fn a_prompt_sent_over_control_leaves_the_ask() {
        use crate::core::ControlAction;
        let (mut core, id) = asking_core();
        hook(&mut core, id, stopped(), 2_000);
        core.dispatch(
            AppAction::Control {
                op: "s".into(),
                action: ControlAction::SendInput {
                    id,
                    text: "commit your work".into(),
                },
            },
            Clock::at(2_500),
        );
        hook(&mut core, id, EventKind::PromptSubmitted, 3_000);
        assert!(core.session(id).unwrap().asking.is_some());
        hook(&mut core, id, stopped(), 4_000);
        hook(&mut core, id, EventKind::PromptSubmitted, 5_000);
        assert_eq!(core.session(id).unwrap().asking, None);

        let (mut core, id) = asking_core();
        hook(&mut core, id, stopped(), 2_000);
        core.dispatch(
            AppAction::SendInput {
                id,
                text: "merge it".into(),
            },
            Clock::at(2_500),
        );
        hook(&mut core, id, EventKind::PromptSubmitted, 3_000);
        assert_eq!(core.session(id).unwrap().asking, None);
    }

    /// The owner's reply from a paired device answers the ask as one
    /// typed in the app does, and sets no mark to consume later.
    #[test]
    fn a_prompt_sent_by_the_owners_device_answers_the_ask() {
        use crate::core::ControlAction;
        let (mut core, id) = asking_core();
        hook(&mut core, id, stopped(), 2_000);
        core.dispatch(
            AppAction::Control {
                op: "s".into(),
                action: ControlAction::OwnerSend {
                    id,
                    text: "merge it".into(),
                },
            },
            Clock::at(2_500),
        );
        assert!(!core.relayed.contains(&id));
        assert!(
            core.take_control_outcome("s")
                .is_some_and(|o| o.error.is_none())
        );
        hook(&mut core, id, EventKind::PromptSubmitted, 3_000);
        assert_eq!(core.session(id).unwrap().asking, None);
    }

    /// The same text as a tool's `session.send` leaves the ask; the two
    /// differ only by the channel the app saw.
    #[test]
    fn a_prompt_sent_by_a_tool_leaves_the_ask() {
        use crate::core::ControlAction;
        let (mut core, id) = asking_core();
        hook(&mut core, id, stopped(), 2_000);
        core.dispatch(
            AppAction::Control {
                op: "s".into(),
                action: ControlAction::SendInput {
                    id,
                    text: "merge it".into(),
                },
            },
            Clock::at(2_500),
        );
        hook(&mut core, id, EventKind::PromptSubmitted, 3_000);
        assert!(core.session(id).unwrap().asking.is_some());
    }

    /// `/clear`, `/compact` and `/resume` run `SessionStart` between
    /// turns with no `Stop` after (spike 17): the owner's next prompt
    /// still answers, after any event that sets no activity. One inside
    /// an open turn keeps it open.
    #[test]
    fn a_session_start_opens_no_turn() {
        let (mut core, id) = asking_core();
        hook(&mut core, id, stopped(), 2_000);
        hook(
            &mut core,
            id,
            EventKind::SessionEnded { reason: None },
            3_000,
        );
        hook(&mut core, id, EventKind::SessionStart, 4_000);
        assert_eq!(core.session(id).unwrap().activity, Activity::Working);
        hook(&mut core, id, EventKind::PromptSubmitted, 5_000);
        assert_eq!(core.session(id).unwrap().asking, None);

        // A notification that sets no activity leaves the mark.
        let (mut core, id) = asking_core();
        hook(&mut core, id, stopped(), 2_000);
        hook(&mut core, id, EventKind::SessionStart, 3_000);
        hook(
            &mut core,
            id,
            EventKind::Notification {
                kind: "auth_success".into(),
            },
            4_000,
        );
        hook(&mut core, id, EventKind::PromptSubmitted, 5_000);
        assert_eq!(core.session(id).unwrap().asking, None);

        let (mut core, id) = asking_core();
        hook(&mut core, id, EventKind::PromptInjected, 2_000);
        hook(&mut core, id, EventKind::SessionStart, 3_000);
        hook(&mut core, id, EventKind::PromptSubmitted, 4_000);
        assert!(
            core.session(id).unwrap().asking.is_some(),
            "a compaction inside the injected turn"
        );
    }

    fn relay(core: &mut AppCore, id: RecordId, at: u64) {
        use crate::core::ControlAction;
        core.dispatch(
            AppAction::Control {
                op: "s".into(),
                action: ControlAction::SendInput {
                    id,
                    text: "commit your work".into(),
                },
            },
            Clock::at(at),
        );
    }

    /// A send that reaches no pane, or one before a relaunch, leaves no
    /// mark to swallow the owner's next prompt.
    #[test]
    fn a_send_that_cannot_arrive_leaves_no_mark() {
        let (mut core, id) = asking_core();
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(1_500));
        relay(&mut core, id, 2_000);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(2_500));
        hook(&mut core, id, stopped(), 3_000);
        hook(&mut core, id, EventKind::PromptSubmitted, 4_000);
        assert_eq!(core.session(id).unwrap().asking, None);

        let (mut core, id) = asking_core();
        relay(&mut core, id, 2_000);
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(2_500));
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(3_000));
        launch_agent(&mut core, id, Some(claude_handle()));
        assert!(!core.relayed.contains(&id));
    }

    /// The cards show the ask under a reason only when the reason is
    /// something else.
    #[test]
    fn the_ask_shows_once_beside_the_reason() {
        let (mut core, id) = asking_core();
        assert_eq!(core.waiting_reason(id).as_deref(), Some("merge now?"));
        assert_eq!(core.ask_beside_reason(id), None);
        hook(
            &mut core,
            id,
            EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            2_000,
        );
        assert_eq!(
            core.waiting_reason(id).as_deref(),
            Some("permission for Bash")
        );
        assert_eq!(core.ask_beside_reason(id), Some("merge now?"));
    }

    #[test]
    fn an_ask_stands_only_while_the_pane_runs() {
        let (mut core, id) = asking_core();
        assert_eq!(core.standing_ask(id), Some("merge now?"));
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(2_000));
        assert_eq!(core.standing_ask(id), None);
        assert!(core.session(id).unwrap().asking.is_some());
    }

    /// A device's answer with a note the runner would refuse is refused
    /// before it is sent, by the route the decision carries.
    #[test]
    fn a_note_refused_by_its_route_is_refused_before_it_is_sent() {
        use crate::ports::dispatch::NoteRouteView;
        let d = DecisionView {
            id: "d1".into(),
            options: vec!["done".into(), "park".into()],
            note_routes: vec![
                NoteRouteView {
                    answer: "done".into(),
                    goes_to: Vec::new(),
                    refusal: Some("no stage after `try` reads this note".into()),
                },
                NoteRouteView {
                    answer: "park".into(),
                    ..NoteRouteView::default()
                },
            ],
            ..DecisionView::default()
        };
        assert_eq!(
            crate::core::tickets::note_refusal(&d, &["done"], Some("x")).as_deref(),
            Some("no stage after `try` reads this note")
        );
        assert_eq!(
            crate::core::tickets::note_refusal(&d, &["done"], None),
            None
        );
        assert_eq!(
            crate::core::tickets::note_refusal(&d, &["done"], Some(" ")),
            None
        );
        assert_eq!(
            crate::core::tickets::note_refusal(&d, &["park"], Some("x")),
            None
        );
        let copied = crate::core::tickets::TicketDecision::from(&d);
        assert_eq!(
            copied.note_routes[0].refusal.as_deref(),
            Some("no stage after `try` reads this note")
        );
    }

    /// A fix note's reading reaches a device's decision, and is left out
    /// of its JSON when there is none.
    #[test]
    fn a_ticket_decision_copies_the_fix_selection() {
        let d = DecisionView {
            id: "d1".into(),
            fix_selection: Some("fix note selects points 1, 3 of 5".into()),
            ..DecisionView::default()
        };
        let copied = crate::core::tickets::TicketDecision::from(&d);
        assert_eq!(
            copied.fix_selection.as_deref(),
            Some("fix note selects points 1, 3 of 5")
        );
        let none = crate::core::tickets::TicketDecision::from(&DecisionView::default());
        let json = serde_json::to_value(&none).unwrap();
        assert!(json.get("fix_selection").is_none(), "{json}");
    }

    /// The plan tab's feedback block, and the card's Revise…, apply to a
    /// pending `finalize` that offers `revise` on a stage reviewing the
    /// plan, and to nothing else.
    #[test]
    fn revisable_is_a_pending_finalize_on_a_plan_review() {
        let mut t = status(None).tickets.remove(0);
        t.attempts.push(AttemptView {
            stage: "review-plan".into(),
            n: 1,
            kind: "workflow".into(),
            artifacts: vec![("plan".into(), "/dispatch/t1/review/1/plan.md".into())],
            ..AttemptView::default()
        });
        t.decisions.push(DecisionView {
            id: "d7".into(),
            ticket: "t1".into(),
            stage: "review-plan".into(),
            name: "finalize".into(),
            options: vec!["finalize".into(), "revise".into(), "park".into()],
            state: "pending".into(),
            needs_note: vec!["revise".into()],
            ..DecisionView::default()
        });
        assert_eq!(revisable(&t).map(|d| d.id.as_str()), Some("d7"));

        let mut answered = t.clone();
        answered.decisions[1].state = "answered".into();
        assert!(revisable(&answered).is_none(), "answered");

        let mut named = t.clone();
        named.decisions[1].name = "merge".into();
        assert!(revisable(&named).is_none(), "another decision");

        let mut no_revise = t.clone();
        no_revise.decisions[1].options.retain(|o| o != "revise");
        assert!(revisable(&no_revise).is_none(), "revise not offered");

        let mut draft = t.clone();
        draft.attempts[1].artifacts = vec![("draft".into(), "/dispatch/t1/draft.md".into())];
        assert!(revisable(&draft).is_none(), "another subject");

        // The newest attempt of the stage decides, not an older one.
        let mut newer = draft.clone();
        newer.attempts.insert(1, t.attempts[1].clone());
        newer.attempts[2].n = 2;
        assert!(
            revisable(&newer).is_none(),
            "the newest attempt reviews a draft"
        );
    }

    #[test]
    fn resuming_a_parked_ticket_is_one_call_whose_reply_replaces_it() {
        let (mut core, _) = loaded(vec![], vec![]);
        let mut parked = status(None);
        parked.tickets[0].state = "parked".into();
        core.dispatch(AppAction::DispatchStatus(Some(parked)), Clock::at(1));
        let e = core.dispatch(AppAction::DispatchResume("t1".into()), Clock::at(2));
        assert!(e.contains(&Effect::DispatchCall(Body::Resume {
            ticket: "t1".into()
        })));
        let mut active = core.ticket("t1").unwrap().clone();
        active.state = "active".into();
        core.dispatch(
            AppAction::DispatchReplied {
                body: Body::Resume {
                    ticket: "t1".into(),
                },
                result: Ok(Reply::Ticket(active)),
            },
            Clock::at(3),
        );
        assert_eq!(core.ticket("t1").unwrap().state, "active");
    }

    #[test]
    fn a_fresh_supervisor_is_one_call_to_the_port() {
        let (mut core, _) = loaded(vec![], vec![]);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(1));
        let e = core.dispatch(
            AppAction::DispatchSupervisorFresh("Orchard".into()),
            Clock::at(2),
        );
        assert!(
            e.contains(&Effect::DispatchCall(Body::SupervisorFresh {
                project: "Orchard".into()
            })),
            "{e:?}"
        );
    }

    #[test]
    fn a_supervisor_chip_reads_the_session_in_this_window() {
        let (mut core, id) = resumable_agent();
        let mut with = status(None);
        assert_eq!(core.supervisor_chip(&with.projects[0]), None, "no table");
        with.projects[0].supervisor = Some(crate::ports::dispatch::SupervisorView {
            session: Some(id.0.to_string()),
            ..Default::default()
        });
        core.dispatch(AppAction::DispatchStatus(Some(with.clone())), Clock::at(1));
        let chip = core.supervisor_chip(&with.projects[0]).unwrap();
        assert_eq!(chip.session, Some(id));
        assert_eq!(chip.state, crate::core::SupervisorState::Cold);
        assert!(chip.resumable);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(2));
        let chip = core.supervisor_chip(&with.projects[0]).unwrap();
        assert!(!chip.resumable, "a running pane is not resumed");
        // A session this window does not have reads as none.
        with.projects[0].supervisor.as_mut().unwrap().session =
            Some(uuid::Uuid::new_v4().to_string());
        let chip = core.supervisor_chip(&with.projects[0]).unwrap();
        assert_eq!(chip.session, None);
        assert_eq!(chip.state, crate::core::SupervisorState::None);
    }

    #[test]
    fn closing_a_ticket_is_one_call_whose_reply_replaces_it_and_a_refusal_is_told() {
        let (mut core, _) = loaded(vec![], vec![]);
        let close = AppAction::DispatchClose("t1".into());
        let e = core.dispatch(close.clone(), Clock::at(1));
        assert!(
            !e.iter().any(|e| matches!(e, Effect::DispatchCall(_))),
            "no runner, no call"
        );
        assert!(core.notice().is_some_and(|n| n.is_error));
        let mut parked = status(None);
        parked.tickets[0].state = "parked".into();
        core.dispatch(AppAction::DispatchStatus(Some(parked)), Clock::at(2));
        let body = Body::Close {
            ticket: "t1".into(),
            reason: None,
            by: None,
        };
        let e = core.dispatch(close, Clock::at(3));
        assert!(e.contains(&Effect::DispatchCall(body.clone())));
        let mut closed = core.ticket("t1").unwrap().clone();
        closed.state = "closed".into();
        closed.tree_removed = true;
        core.dispatch(
            AppAction::DispatchReplied {
                body: body.clone(),
                result: Ok(Reply::Ticket(closed)),
            },
            Clock::at(4),
        );
        let t = core.ticket("t1").unwrap();
        assert_eq!(t.state, "closed");
        assert!(t.tree_removed);
        core.dispatch(
            AppAction::DispatchReplied {
                body,
                result: Ok(Reply::failed("ticket t1 has changes in its trees")),
            },
            Clock::at(5),
        );
        assert!(
            core.notices()
                .iter()
                .any(|n| n.is_error && n.text.contains("has changes in its trees"))
        );
    }

    #[test]
    fn the_worktree_root_is_set_through_the_port_and_the_reply_is_told() {
        let (mut core, _) = loaded(vec![], vec![]);
        let e = core.dispatch(
            AppAction::DispatchWorktrees {
                path: Some("/new/wt".into()),
                migrate: true,
            },
            Clock::at(1),
        );
        assert!(
            !e.iter().any(|e| matches!(e, Effect::DispatchCall(_))),
            "no runner, no call"
        );
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(2));
        let e = core.dispatch(
            AppAction::DispatchWorktrees {
                path: Some("/new/wt".into()),
                migrate: true,
            },
            Clock::at(3),
        );
        assert!(e.contains(&Effect::DispatchCall(Body::Worktrees {
            path: Some("/new/wt".into()),
            migrate: true,
        })));
        core.dispatch(
            AppAction::DispatchReplied {
                body: Body::Worktrees {
                    path: Some("/new/wt".into()),
                    migrate: true,
                },
                result: Ok(Reply::Worktrees(WorktreesView {
                    root: "/new/wt".into(),
                    moved: vec!["t1".into()],
                    skipped: vec![("t2".into(), "something is running in it".into())],
                })),
            },
            Clock::at(4),
        );
        assert_eq!(
            core.dispatch_state().status.worktrees,
            PathBuf::from("/new/wt")
        );
        let notice = core
            .notices()
            .last()
            .map(|n| n.text.clone())
            .unwrap_or_default();
        assert!(
            notice.contains("moved 1") && notice.contains("left t2"),
            "{notice}"
        );
    }

    #[test]
    fn the_page_moves_to_its_own_window_and_back() {
        let (mut core, _) = loaded(vec![], vec![]);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(1));
        core.dispatch(AppAction::ShowDispatch, Clock::at(2));
        core.dispatch(AppAction::ShowTicket("t1".into()), Clock::at(3));
        let e = core.dispatch(AppAction::PopOutDispatch, Clock::at(4));
        assert!(core.settings().dispatch_window.is_some());
        assert!(e.iter().any(|e| matches!(e, Effect::SaveSettings(_))));
        assert_eq!(
            core.view(),
            View::Switchboard,
            "both Dispatch pages left the stack"
        );
        let frame = crate::core::WindowFrame {
            x: 10,
            y: 20,
            w: 900,
            h: 600,
            monitor: "Built-in".into(),
        };
        core.dispatch(AppAction::DispatchWindowMoved(frame.clone()), Clock::at(5));
        assert_eq!(
            core.settings()
                .dispatch_window
                .as_ref()
                .and_then(|w| w.frame.clone()),
            Some(frame)
        );
        let e = core.dispatch(AppAction::PopOutDispatch, Clock::at(6));
        assert!(e.is_empty(), "already out: nothing to save");
        core.dispatch(AppAction::CloseDispatchWindow, Clock::at(7));
        assert!(core.settings().dispatch_window.is_none());
        let e = core.dispatch(
            AppAction::DispatchWindowMoved(crate::core::WindowFrame {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
                monitor: String::new(),
            }),
            Clock::at(8),
        );
        assert!(e.is_empty(), "a closed window's frame is not kept");
    }

    fn logged(seq: u64, stage: &str, kind: &str, text: &str) -> EventView {
        EventView {
            seq,
            at_ms: seq * 1_000,
            stage: stage.into(),
            kind: kind.into(),
            text: text.into(),
            ..EventView::default()
        }
    }

    fn read_events(updated_ms: u64) -> AppAction {
        AppAction::DispatchReadEvents {
            ticket: "t1".into(),
            updated_ms,
        }
    }

    fn events_replied(since: u64, reply: Reply) -> AppAction {
        AppAction::DispatchReplied {
            body: Body::Events {
                ticket: "t1".into(),
                since,
            },
            result: Ok(reply),
        }
    }

    fn connected() -> AppCore {
        let (mut core, _) = loaded(vec![], vec![]);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(1));
        core
    }

    /// The page asks for a ticket's events once per `updated_ms`, never
    /// twice at once, and each reply moves the cursor and drops what the
    /// runner withdrew.
    #[test]
    fn a_tickets_events_are_read_once_per_change_and_merged_after_the_cursor() {
        let mut core = connected();
        assert!(core.events_read_due("t1", 50) && core.ticket_read_due("t1", 50));
        let e = core.dispatch(read_events(50), Clock::at(2));
        assert_eq!(
            e,
            vec![Effect::DispatchCall(Body::Events {
                ticket: "t1".into(),
                since: 0
            })]
        );
        assert!(
            core.dispatch(read_events(60), Clock::at(3)).is_empty(),
            "in flight"
        );
        core.dispatch(
            events_replied(
                0,
                Reply::Events(EventsView {
                    events: vec![
                        logged(3, "investigate", "attempt-started", "a"),
                        logged(5, "investigate", "attempt-ended", "b"),
                    ],
                    last: 7,
                    withdrawn: Vec::new(),
                }),
            ),
            Clock::at(4),
        );
        assert!(
            core.dispatch(read_events(50), Clock::at(5)).is_empty(),
            "asked at 50"
        );
        assert!(!core.events_read_due("t1", 50));
        let e = core.dispatch(read_events(60), Clock::at(6));
        assert_eq!(
            e,
            vec![Effect::DispatchCall(Body::Events {
                ticket: "t1".into(),
                since: 7
            })]
        );
        core.dispatch(
            events_replied(
                7,
                Reply::Events(EventsView {
                    events: vec![logged(8, "lanes", "decision", "c")],
                    last: 9,
                    withdrawn: vec![5],
                }),
            ),
            Clock::at(7),
        );
        let cached = &core.dispatch_state().events["t1"];
        assert_eq!(
            cached.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![3, 8]
        );
        assert_eq!(cached.last, 9);
        assert!(core.notices().is_empty());
    }

    /// A runner that does not know the events read answers it as a bad
    /// request: no notice, and no asking again until a runner comes back.
    #[test]
    fn an_older_runner_without_events_is_not_asked_again_until_it_reconnects() {
        let mut core = connected();
        core.dispatch(read_events(50), Clock::at(2));
        core.dispatch(
            events_replied(0, Reply::failed("bad request: unknown variant `events`")),
            Clock::at(3),
        );
        assert!(core.notices().is_empty(), "{:?}", core.notices());
        assert!(core.dispatch_state().connected);
        assert!(core.dispatch(read_events(60), Clock::at(4)).is_empty());
        core.dispatch(AppAction::DispatchStatus(None), Clock::at(5));
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(6));
        assert_eq!(
            core.dispatch(read_events(60), Clock::at(7)).len(),
            1,
            "a runner back may be a newer build"
        );
        // A call that never reached the runner asks again once it is back.
        core.dispatch(
            AppAction::DispatchReplied {
                body: Body::Events {
                    ticket: "t1".into(),
                    since: 0,
                },
                result: Err("connection reset".into()),
            },
            Clock::at(8),
        );
        assert!(!core.dispatch_state().connected);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(9));
        assert_eq!(core.dispatch(read_events(60), Clock::at(10)).len(), 1);
    }

    #[test]
    fn a_full_ticket_is_read_once_per_change_and_kept() {
        let mut core = connected();
        let read = |updated_ms| AppAction::DispatchReadTicket {
            id: "t1".into(),
            updated_ms,
        };
        assert_eq!(
            core.dispatch(read(50), Clock::at(2)),
            vec![Effect::DispatchCall(Body::Ticket { id: "t1".into() })]
        );
        assert!(core.dispatch(read(50), Clock::at(3)).is_empty());
        let mut full = status(None).tickets.remove(0);
        full.paths.plan = Some("/dispatch/t1/plan.md".into());
        core.dispatch(
            AppAction::DispatchReplied {
                body: Body::Ticket { id: "t1".into() },
                result: Ok(Reply::Ticket(full.clone())),
            },
            Clock::at(4),
        );
        assert_eq!(core.ticket_details("t1"), Some(&full));
        assert!(core.dispatch(read(50), Clock::at(5)).is_empty());
        assert_eq!(core.dispatch(read(51), Clock::at(6)).len(), 1);
        core.dispatch(AppAction::DispatchStatus(None), Clock::at(7));
        assert!(!core.events_read_due("t1", 52) && !core.ticket_read_due("t1", 52));
        assert_eq!(core.ticket_details("t1"), Some(&full), "kept while gone");
    }

    /// The Usage tab asks once per `updated_ms` and never twice at
    /// once; the reply lands on the ticket, and a runner that does not
    /// serve usage marks it unavailable with no notice, until a runner
    /// reconnects.
    #[test]
    fn a_tickets_usage_is_read_once_per_change_and_an_old_runner_is_quiet() {
        let mut core = connected();
        let read = |updated_ms| AppAction::DispatchReadUsage {
            ticket: "t1".into(),
            updated_ms,
        };
        let replied = |result| AppAction::DispatchReplied {
            body: Body::Usage {
                ticket: "t1".into(),
            },
            result,
        };
        assert_eq!(
            core.dispatch(read(50), Clock::at(2)),
            vec![Effect::DispatchCall(Body::Usage {
                ticket: "t1".into()
            })]
        );
        assert!(
            core.dispatch(read(50), Clock::at(3)).is_empty(),
            "in flight"
        );
        assert!(
            core.dispatch(read(51), Clock::at(3)).is_empty(),
            "in flight"
        );
        let view = crate::ports::dispatch::UsageView {
            ticket: "t1".into(),
            not_found: 1,
            ..Default::default()
        };
        core.dispatch(replied(Ok(Reply::Usage(view.clone()))), Clock::at(4));
        assert_eq!(core.dispatch_state().usage["t1"].view, Some(view.clone()));
        assert!(
            core.dispatch(read(50), Clock::at(5)).is_empty(),
            "asked at 50"
        );
        assert_eq!(core.dispatch(read(51), Clock::at(6)).len(), 1);
        core.dispatch(
            replied(Ok(Reply::failed("bad request: unknown variant `usage`"))),
            Clock::at(7),
        );
        assert!(core.notices().is_empty(), "{:?}", core.notices());
        let u = &core.dispatch_state().usage["t1"];
        assert!(u.unavailable);
        assert_eq!(u.view, Some(view), "the last view is kept");
        assert!(core.dispatch(read(52), Clock::at(8)).is_empty());
        core.dispatch(AppAction::DispatchStatus(None), Clock::at(9));
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(10));
        assert_eq!(core.dispatch(read(52), Clock::at(11)).len(), 1);
    }

    /// A runner that reports usage but cannot read this ticket's says
    /// why, without a notice, and is asked again once the ticket
    /// changes; a read that works clears the reason.
    #[test]
    fn a_usage_read_that_fails_keeps_its_reason_and_asks_again_on_a_change() {
        let mut core = connected();
        let read = |updated_ms| AppAction::DispatchReadUsage {
            ticket: "t1".into(),
            updated_ms,
        };
        let replied = |result| AppAction::DispatchReplied {
            body: Body::Usage {
                ticket: "t1".into(),
            },
            result,
        };
        assert_eq!(core.dispatch(read(50), Clock::at(2)).len(), 1);
        core.dispatch(
            replied(Ok(Reply::failed("usage.json is version 9, newer"))),
            Clock::at(3),
        );
        assert!(core.notices().is_empty(), "{:?}", core.notices());
        let u = &core.dispatch_state().usage["t1"];
        assert!(!u.unavailable);
        assert_eq!(u.failed.as_deref(), Some("usage.json is version 9, newer"));
        assert!(
            core.dispatch(read(50), Clock::at(4)).is_empty(),
            "asked at 50"
        );
        assert_eq!(core.dispatch(read(51), Clock::at(5)).len(), 1);
        core.dispatch(
            replied(Ok(Reply::Usage(
                crate::ports::dispatch::UsageView::default(),
            ))),
            Clock::at(6),
        );
        assert_eq!(core.dispatch_state().usage["t1"].failed, None);
    }

    /// The timeline is the event log's, newest first in stage groups,
    /// with an attempt's duration joined from the record; without
    /// events it is made from the record's attempts, decisions and
    /// restarts.
    #[test]
    fn a_tickets_timeline_reads_the_log_else_the_record() {
        let mut core = connected();
        let mut t = status(None).tickets.remove(0);
        t.attempts[0].started_ms = 1_000;
        t.attempts[0].ended_ms = Some(4_000);
        t.decisions[0].made_ms = 5_000;
        t.decisions.push(DecisionView {
            id: "d0".into(),
            ticket: "t1".into(),
            stage: "investigate".into(),
            name: "rerun".into(),
            question: "Run it again?".into(),
            state: "acted".into(),
            answer: Some("no".into()),
            answered_by: Some("user".into()),
            answered_ms: Some(4_500),
            made_ms: 4_200,
            ..DecisionView::default()
        });
        t.restarts.push(dispatch_control::RestartView {
            at_ms: 6_000,
            from: "lanes".into(),
            to: "lanes".into(),
            ..Default::default()
        });
        let shape = |groups: Vec<crate::core::dispatch::TimelineGroup>| {
            groups
                .into_iter()
                .map(|g| {
                    (
                        g.stage,
                        g.rows
                            .into_iter()
                            .map(|r| (r.kind, r.duration_ms))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let s = |x: &str| x.to_owned();
        assert_eq!(
            shape(core.ticket_timeline(&t).groups),
            vec![
                (
                    s("lanes"),
                    vec![(s("restarted"), None), (s("decision"), None)]
                ),
                (
                    s("investigate"),
                    vec![
                        (s("answered"), None),
                        (s("decision"), None),
                        (s("attempt-ended"), Some(3_000)),
                        (s("attempt-started"), None),
                    ]
                ),
            ]
        );
        let answered = &core.ticket_timeline(&t).groups[1].rows[0];
        assert_eq!(answered.text, "rerun by user: no");
        assert_eq!(answered.decision.as_deref(), Some("d0"));
        core.dispatch(read_events(50), Clock::at(2));
        let mut ended = logged(2, "investigate", "attempt-ended", "investigate/1 complete");
        ended.attempt = Some(("investigate".into(), 1));
        core.dispatch(
            events_replied(
                0,
                Reply::Events(EventsView {
                    events: vec![
                        logged(1, "investigate", "attempt-started", "started"),
                        ended,
                        logged(3, "lanes", "stage", "to lanes"),
                        logged(4, "lanes", "decision", "Which lanes?"),
                    ],
                    last: 4,
                    withdrawn: Vec::new(),
                }),
            ),
            Clock::at(3),
        );
        assert_eq!(
            shape(core.ticket_timeline(&t).groups),
            vec![
                (s("lanes"), vec![(s("decision"), None), (s("stage"), None)]),
                (
                    s("investigate"),
                    vec![
                        (s("attempt-ended"), Some(3_000)),
                        (s("attempt-started"), None)
                    ]
                ),
            ]
        );
    }

    /// A ticket in progress when the log began keeps its record's
    /// earlier history: rows before the first event are merged in, less
    /// those the log has for the same attempt or decision.
    #[test]
    fn a_timeline_keeps_the_records_rows_from_before_the_log() {
        let mut core = connected();
        let mut t = status(None).tickets.remove(0);
        t.attempts[0].started_ms = 500;
        t.attempts[0].ended_ms = Some(2_900);
        t.decisions[0].made_ms = 4_500;
        t.decisions.push(DecisionView {
            id: "d0".into(),
            ticket: "t1".into(),
            stage: "investigate".into(),
            name: "rerun".into(),
            question: "Run it again?".into(),
            state: "acted".into(),
            answer: Some("yes".into()),
            answered_by: Some("user".into()),
            answered_ms: Some(700),
            made_ms: 600,
            ..DecisionView::default()
        });
        core.dispatch(read_events(50), Clock::at(2));
        let mut ended = logged(3, "investigate", "attempt-ended", "investigate/1 complete");
        ended.attempt = Some(("investigate".into(), 1));
        core.dispatch(
            events_replied(
                0,
                Reply::Events(EventsView {
                    events: vec![ended, logged(4, "lanes", "stage", "to lanes")],
                    last: 4,
                    withdrawn: Vec::new(),
                }),
            ),
            Clock::at(3),
        );
        let rows: Vec<(String, u64)> = core
            .ticket_timeline(&t)
            .groups
            .into_iter()
            .flat_map(|g| g.rows)
            .map(|r| (r.kind, r.at_ms))
            .collect();
        let s = |x: &str| x.to_owned();
        assert_eq!(
            rows,
            vec![
                (s("stage"), 4_000),
                // The record's end at 2 900 is the log's at 3 000.
                (s("attempt-ended"), 3_000),
                (s("answered"), 700),
                (s("decision"), 600),
                (s("attempt-started"), 500),
            ]
        );
    }

    /// Each attempt's card goes under its newest end row, else its start
    /// row while it runs; attempts no row carries are the earlier ones.
    #[test]
    fn a_timeline_places_each_attempts_card_once() {
        let mut core = connected();
        let mut t = status(None).tickets.remove(0);
        t.attempts[0].started_ms = 1_000;
        t.attempts[0].ended_ms = Some(2_000);
        t.decisions[0].made_ms = 3_500;
        t.attempts.push(AttemptView {
            stage: "lanes".into(),
            n: 1,
            state: "running".into(),
            ..AttemptView::default()
        });
        t.attempts.push(AttemptView {
            stage: "lanes".into(),
            n: 2,
            state: "running".into(),
            started_ms: 3_500,
            ..AttemptView::default()
        });
        core.dispatch(read_events(50), Clock::at(2));
        let of = |seq, kind: &str, stage: &str, n| {
            let mut e = logged(seq, stage, kind, "");
            e.attempt = Some((stage.to_owned(), n));
            e
        };
        core.dispatch(
            events_replied(
                0,
                Reply::Events(EventsView {
                    events: vec![
                        of(1, "attempt-started", "investigate", 1),
                        of(2, "attempt-ended", "investigate", 1),
                        of(3, "attempt-started", "lanes", 1),
                    ],
                    last: 3,
                    withdrawn: Vec::new(),
                }),
            ),
            Clock::at(3),
        );
        let timeline = core.ticket_timeline(&t);
        let carried: Vec<(String, Option<(String, u32)>)> = timeline
            .groups
            .into_iter()
            .flat_map(|g| g.rows)
            .map(|r| (r.kind, r.details))
            .collect();
        let s = |x: &str| x.to_owned();
        assert_eq!(
            carried,
            vec![
                (s("attempt-started"), Some((s("lanes"), 1))),
                (s("attempt-ended"), Some((s("investigate"), 1))),
                (s("attempt-started"), None),
            ]
        );
        assert_eq!(timeline.earlier, vec![(s("lanes"), 2)]);
    }

    /// A failed artifact read is said on the page, not as a notice, and
    /// asked again once the ticket changes or on a click; a call that
    /// never reached the runner is asked again when it is back.
    #[test]
    fn a_failed_artifact_read_is_asked_again_when_the_ticket_changes() {
        let mut core = connected();
        let path = std::path::PathBuf::from("/dispatch/t1/notes.md");
        let read = AppAction::DispatchReadArtifact {
            ticket: "t1".into(),
            path: path.clone(),
        };
        let replied = |result| AppAction::DispatchReplied {
            body: Body::Artifact {
                ticket: "t1".into(),
                path: path.clone(),
            },
            result,
        };
        let t = |updated_ms| TicketView {
            updated_ms,
            ..status(None).tickets.remove(0)
        };
        assert!(core.artifact_read_due(&t(0), &path));
        assert_eq!(core.dispatch(read.clone(), Clock::at(2)).len(), 1);
        assert!(!core.artifact_read_due(&t(0), &path), "in flight");
        assert!(core.dispatch(read.clone(), Clock::at(3)).is_empty());
        core.dispatch(
            replied(Ok(Reply::failed(
                "read /dispatch/t1/notes.md: No such file or directory (os error 2)",
            ))),
            Clock::at(4),
        );
        assert!(core.notices().is_empty(), "{:?}", core.notices());
        assert!(core.artifact_read(&path).is_some_and(ArtifactRead::missing));
        assert!(!core.artifact_read_due(&t(0), &path), "asked at 0");
        assert!(core.artifact_read_due(&t(10), &path), "the ticket changed");
        assert_eq!(
            core.dispatch(read.clone(), Clock::at(5)).len(),
            1,
            "a click"
        );
        core.dispatch(replied(Err("connection reset".into())), Clock::at(6));
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(7));
        assert!(
            core.artifact_read_due(&t(0), &path),
            "never reached the runner"
        );
        core.dispatch(read, Clock::at(8));
        core.dispatch(
            replied(Ok(Reply::Artifact {
                text: "# notes".into(),
            })),
            Clock::at(9),
        );
        assert!(core.artifact_read(&path).is_none());
        assert!(!core.artifact_read_due(&t(0), &path), "read at 0");
        assert!(
            core.artifact_read_due(&t(10), &path),
            "the ticket moved past the read"
        );
    }

    /// A review edits its copy in place under one path, so text already
    /// read is read again once the ticket moves; the old text stays until
    /// a reply brings new text, and a failed re-read leaves it.
    #[test]
    fn an_artifact_read_again_replaces_its_text_and_a_failure_keeps_it() {
        let mut core = connected();
        let path = std::path::PathBuf::from("/dispatch/t1/review/1/plan.md");
        let read = AppAction::DispatchReadArtifact {
            ticket: "t1".into(),
            path: path.clone(),
        };
        let replied = |result| AppAction::DispatchReplied {
            body: Body::Artifact {
                ticket: "t1".into(),
                path: path.clone(),
            },
            result,
        };
        let moved = |updated_ms| {
            let mut s = status(None);
            s.tickets[0].updated_ms = updated_ms;
            AppAction::DispatchStatus(Some(s))
        };
        let text = |core: &AppCore| core.dispatch_state().artifacts.get(&path).cloned();
        core.dispatch(moved(5), Clock::at(1));
        core.dispatch(read.clone(), Clock::at(2));
        core.dispatch(
            replied(Ok(Reply::Artifact { text: "v1".into() })),
            Clock::at(3),
        );
        assert_eq!(text(&core).as_deref(), Some("v1"));
        assert!(
            core.dispatch(read.clone(), Clock::at(4)).is_empty(),
            "current"
        );

        core.dispatch(moved(10), Clock::at(5));
        let t = core.ticket("t1").unwrap().clone();
        assert!(core.artifact_read_due(&t, &path));
        assert_eq!(core.dispatch(read.clone(), Clock::at(6)).len(), 1);
        assert_eq!(text(&core).as_deref(), Some("v1"), "drawn while read again");
        core.dispatch(
            replied(Ok(Reply::Artifact { text: "v2".into() })),
            Clock::at(7),
        );
        assert_eq!(text(&core).as_deref(), Some("v2"));
        assert!(!core.artifact_read_due(&t, &path));

        core.dispatch(moved(20), Clock::at(8));
        let t = core.ticket("t1").unwrap().clone();
        core.dispatch(read.clone(), Clock::at(9));
        core.dispatch(replied(Ok(Reply::failed("read: busy"))), Clock::at(10));
        assert_eq!(text(&core).as_deref(), Some("v2"), "kept");
        assert_eq!(
            core.artifact_read(&path).and_then(|r| r.failed.as_deref()),
            Some("read: busy")
        );
        assert!(!core.artifact_read_due(&t, &path), "asked at 20 already");
        assert_eq!(core.dispatch(read, Clock::at(11)).len(), 1, "a click");
    }

    /// A re-read refused because the file grew past the bound drops the
    /// text held for it, so the page shows why rather than an old copy.
    #[test]
    fn an_artifact_refused_as_too_large_drops_its_held_text() {
        let mut core = connected();
        let path = std::path::PathBuf::from("/dispatch/t1/investigate/1/root/checks.log");
        let read = AppAction::DispatchReadArtifact {
            ticket: "t1".into(),
            path: path.clone(),
        };
        let replied = |result| AppAction::DispatchReplied {
            body: Body::Artifact {
                ticket: "t1".into(),
                path: path.clone(),
            },
            result,
        };
        let text = |core: &AppCore| core.dispatch_state().artifacts.get(&path).cloned();
        core.dispatch(read.clone(), Clock::at(1));
        core.dispatch(
            replied(Ok(Reply::Artifact { text: "v1".into() })),
            Clock::at(2),
        );
        assert_eq!(text(&core).as_deref(), Some("v1"));

        core.dispatch(read, Clock::at(3));
        let reason = dispatch_control::too_large_reason(&path, 900_000);
        core.dispatch(replied(Ok(Reply::failed(reason.clone()))), Clock::at(4));
        assert_eq!(text(&core), None);
        assert!(!core.dispatch_state().artifacts_at.contains_key(&path));
        assert_eq!(
            core.artifact_read(&path).and_then(|r| r.failed.as_deref()),
            Some(reason.as_str())
        );
    }

    #[test]
    fn a_secret_artifact_is_never_due_for_a_read() {
        let core = connected();
        let path = std::path::PathBuf::from("/dispatch/t1/try-setup/1/root/personas.md");
        let mut t = status(None).tickets.remove(0);
        t.attempts.push(AttemptView {
            stage: "try-setup".into(),
            n: 1,
            artifacts: vec![("personas".into(), path.clone())],
            ..AttemptView::default()
        });
        assert!(core.artifact_read_due(&t, &path));
        t.attempts.last_mut().unwrap().secret = vec!["personas".into()];
        assert!(!core.artifact_read_due(&t, &path));
    }

    /// The app's runner, set to come back and up, is queued behind a
    /// Stop at the restart's end: it launches on the first silent status
    /// past `RUNNER_LET_GO`, as the old one may still hold the lock.
    #[test]
    fn a_host_restart_brings_the_apps_runner_back_once_the_old_one_lets_go() {
        use crate::core::RunnerAfterRestart;
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(5));
        assert_eq!(core.runner_after_restart(), RunnerAfterRestart::ComesBack);
        core.dispatch(AppAction::RestartHost, Clock::at(10_000));
        // Statuses while the server goes are not the old runner letting go.
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(14_000));
        assert_eq!(spawns(&e, id), 0);
        let e = core.dispatch(
            AppAction::HostShutDown { result: Ok(()) },
            Clock::at(15_000),
        );
        assert_eq!(spawns(&e, id), 0, "the old runner may still hold the lock");
        assert!(core.session(id).unwrap().autostart);
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(16_000));
        assert_eq!(spawns(&e, id), 0, "a silence before RUNNER_LET_GO");
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(18_500));
        assert_eq!(spawns(&e, id), 1);
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(20_000));
        assert_eq!(spawns(&e, id), 0, "launched once");
    }

    /// A Start queued at the click is neither launched nor given up on
    /// while the server goes.
    #[test]
    fn a_host_restart_holds_a_queued_runner_start() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::DispatchRunnerStop, Clock::at(1_000));
        core.dispatch(AppAction::DispatchRunnerStart, Clock::at(1_100));
        core.dispatch(AppAction::RestartHost, Clock::at(2_000));
        // An answer past `RUNNER_LET_GO` would drop the start and turn
        // autostart off.
        core.dispatch(
            AppAction::DispatchStatus(Some(status(None))),
            Clock::at(20_000),
        );
        assert!(matches!(
            core.dispatch_state().runner_stop,
            RunnerStop::StartWhenStopped { .. }
        ));
        assert!(core.session(id).unwrap().autostart);
        assert_eq!(notices_with(&core, RUNNER_STILL_ANSWERS), 0);
    }

    #[test]
    fn a_host_restart_leaves_a_stale_runner_alone() {
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        runner_up(&mut core);
        core.dispatch(AppAction::RestartHost, Clock::at(1_000));
        let old = stale_status(BuildId::default(), None);
        let e = core.dispatch(AppAction::DispatchStatus(Some(old)), Clock::at(2_000));
        assert_eq!(kills(&e), 0);
        assert_eq!(notices_with(&core, "Restarting the runner"), 0);
    }

    #[test]
    fn a_runner_stopped_or_started_while_the_server_restarts_stays_so() {
        for stop in [
            AppAction::DispatchRunnerStop,
            AppAction::SetAutostart(RecordId::new(), false),
        ] {
            let (mut core, _) = loaded(vec![], vec![]);
            configured(&mut core, "/opt/sb/dispatch");
            let id = runner_up(&mut core);
            core.dispatch(AppAction::RestartHost, Clock::at(1_000));
            let stop = match stop {
                AppAction::SetAutostart(_, on) => AppAction::SetAutostart(id, on),
                other => other,
            };
            core.dispatch(stop, Clock::at(1_100));
            core.dispatch(AppAction::HostShutDown { result: Ok(()) }, Clock::at(2_000));
            let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(20_000));
            assert_eq!(spawns(&e, id), 0);
            assert!(!core.session(id).unwrap().autostart);
        }

        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::SetAutostart(id, false), Clock::at(5));
        core.dispatch(AppAction::RestartHost, Clock::at(1_000));
        core.dispatch(AppAction::DispatchRunnerStart, Clock::at(1_100));
        core.dispatch(AppAction::HostShutDown { result: Ok(()) }, Clock::at(2_000));
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(20_000));
        assert_eq!(spawns(&e, id), 1);
    }

    /// No host list ever succeeded, so the restart's own is the first:
    /// the runner still waits for the old one to let go.
    #[test]
    fn a_host_restart_before_the_first_list_still_waits_for_the_runner() {
        let mut core = AppCore::new();
        core.dispatch(AppAction::StoreLoaded(Ok(Loaded::default())), Clock::at(0));
        configured(&mut core, "/opt/sb/dispatch");
        core.dispatch(AppAction::DispatchRunnerStart, Clock::at(2));
        let id = core.runner().expect("a runner");
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(3));
        core.dispatch(AppAction::RestartHost, Clock::at(10_000));
        let e = core.dispatch(
            AppAction::HostShutDown { result: Ok(()) },
            Clock::at(11_000),
        );
        assert_eq!(spawns(&e, id), 0);
        let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(20_000));
        assert_eq!(spawns(&e, id), 1);
    }

    #[test]
    fn a_host_restart_leaves_a_runner_set_not_to_come_back_down() {
        use crate::core::RunnerAfterRestart;
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::SetAutostart(id, false), Clock::at(5));
        assert_eq!(core.runner_after_restart(), RunnerAfterRestart::StaysDown);
        core.dispatch(AppAction::RestartHost, Clock::at(10_000));
        let e = core.dispatch(
            AppAction::HostShutDown { result: Ok(()) },
            Clock::at(11_000),
        );
        assert_eq!(spawns(&e, id), 0);
        for at in [12_000, 15_000, 30_000] {
            let e = core.dispatch(AppAction::DispatchStatus(None), Clock::at(at));
            assert_eq!(spawns(&e, id), 0);
        }
        assert!(!core.session(id).unwrap().autostart);
    }

    /// A runner answers that the app's service is not running: a start
    /// would be answered and dropped, clearing autostart, so none is
    /// queued and the record is left as it was.
    #[test]
    fn a_host_restart_starts_nothing_while_an_outside_runner_answers() {
        use crate::core::RunnerAfterRestart;
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        let id = runner_up(&mut core);
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(5));
        core.dispatch(AppAction::DispatchStatus(Some(status(None))), Clock::at(6));
        assert_eq!(core.runner_standing(), RunnerStanding::Outside);
        assert!(core.session(id).unwrap().autostart);
        let cost = core.restart_cost(Clock::at(7).wall);
        assert_eq!(
            cost.dispatch.map(|d| d.runner),
            Some(RunnerAfterRestart::NotRunByApp)
        );
        core.dispatch(AppAction::RestartHost, Clock::at(10_000));
        let e = core.dispatch(
            AppAction::HostShutDown { result: Ok(()) },
            Clock::at(11_000),
        );
        assert_eq!(spawns(&e, id), 0);
        assert_eq!(core.dispatch_state().runner_stop, RunnerStop::None);
        for (at, answered) in [
            (12_000, true),
            (15_000, false),
            (20_000, true),
            (30_000, false),
        ] {
            let st = answered.then(|| status(None));
            let e = core.dispatch(AppAction::DispatchStatus(st), Clock::at(at));
            assert_eq!(spawns(&e, id), 0);
        }
        assert!(core.session(id).unwrap().autostart, "autostart left on");
        assert!(
            !core
                .notices()
                .iter()
                .any(|n| n.text == RUNNER_STILL_ANSWERS),
            "{:?}",
            core.notices()
        );
    }

    /// The confirmation's Dispatch part: the runner's fate, and each
    /// ticket with an open attempt by number and title.
    #[test]
    fn the_restart_cost_names_the_open_attempts_and_their_tickets() {
        use crate::core::RunnerAfterRestart;
        let (mut core, _) = loaded(vec![], vec![]);
        configured(&mut core, "/opt/sb/dispatch");
        runner_up(&mut core);
        let mut st = status(None);
        st.tickets[0].attempts[0].state = "running".into();
        let mut keyed = st.tickets[0].clone();
        keyed.id = "t2".into();
        keyed.number = None;
        keyed.key = Some("ABC-9".into());
        keyed.title = "Keyed".into();
        keyed.attempts.push(keyed.attempts[0].clone());
        let mut bare = keyed.clone();
        bare.id = "t3".into();
        bare.key = None;
        bare.title = "Bare".into();
        bare.attempts.truncate(1);
        let mut idle = st.tickets[0].clone();
        idle.id = "t4".into();
        idle.attempts[0].state = "complete".into();
        st.tickets.extend([keyed, bare, idle]);
        core.dispatch(AppAction::DispatchStatus(Some(st)), Clock::at(5));
        let dispatch = core.restart_cost(Clock::at(6).wall).dispatch.unwrap();
        assert_eq!(dispatch.runner, RunnerAfterRestart::ComesBack);
        assert_eq!(dispatch.open_attempts, 4);
        assert_eq!(
            dispatch.tickets,
            ["#104 One file per entry", "ABC-9 Keyed", "t3 Bare"]
        );
    }
}

// --- environment sets: resolution, the setup window, grants and tokens

mod env_sets {
    use super::*;
    use crate::core::env::{SecretScope, resolve_sets};
    use crate::core::{
        AwsMethod, ControlAction, ENV_SETUP_LOCKED, ENV_SETUP_WINDOW, EnvSet, EnvVar, GrantTarget,
    };

    fn var(name: &str, value: &str, secret: bool) -> EnvVar {
        EnvVar {
            name: name.into(),
            value: value.into(),
            secret,
        }
    }

    fn set(name: &str, vars: Vec<EnvVar>, aws: Option<AwsMethod>) -> EnvSet {
        EnvSet {
            name: name.into(),
            vars,
            aws,
        }
    }

    fn control(core: &mut AppCore, op: &str, action: ControlAction, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::Control {
                op: op.into(),
                action,
            },
            Clock::at(at),
        )
    }

    fn upsert(name: &str, vars: Vec<EnvVar>, aws: Option<AwsMethod>) -> ControlAction {
        ControlAction::EnvSetUpsert {
            name: name.into(),
            vars,
            aws,
        }
    }

    fn grant(target: GrantTarget, set: &str, remove: bool) -> ControlAction {
        ControlAction::EnvGrant {
            target,
            set: set.into(),
            remove,
        }
    }

    /// The error a control command ended with, if any.
    fn refusal(core: &mut AppCore, op: &str) -> Option<String> {
        core.take_control_outcome(op).and_then(|o| o.error)
    }

    /// A core with one shell record and the given sets, the Dispatch
    /// runner being that record when `runner` is set.
    fn with_sets(sets: Vec<EnvSet>, runner: bool) -> (AppCore, ProjectId, RecordId) {
        let p = project("p");
        let pid = p.id;
        let mut w = Workspace::new(p);
        let r = record(pid, SessionKind::Service, 0);
        let id = r.id;
        w.sessions.push(r);
        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                workspaces: vec![w],
                settings: Settings {
                    env_sets: sets,
                    dispatch_runner: runner.then_some(id),
                    ..Settings::default()
                },
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(1));
        (core, pid, id)
    }

    #[test]
    fn a_sessions_set_wins_over_its_projects_and_missing_secrets_are_named() {
        let sets = vec![
            set("base", vec![var("REGION", "us-east-1", false)], None),
            set(
                "dev",
                vec![var("REGION", "eu-west-1", false), var("TOKEN", "", true)],
                None,
            ),
            set("ci", vec![var("KEY", "", true)], None),
        ];
        let lookup = |account: &str| (account == "set/dev/TOKEN").then(|| "t0k".to_owned());
        let r = resolve_sets(
            &sets,
            &["base".into(), "ci".into()],
            &["dev".into(), "base".into()],
            &lookup,
        )
        .unwrap();
        assert_eq!(
            r.pairs,
            vec![
                ("REGION".to_owned(), "eu-west-1".to_owned()),
                ("TOKEN".to_owned(), "t0k".to_owned())
            ]
        );
        assert_eq!(r.missing, vec!["ci/KEY".to_owned()]);
        assert_eq!(r.aws, None);
    }

    #[test]
    fn a_later_sets_value_clears_an_earlier_sets_missing_secret() {
        let sets = vec![
            set("a", vec![var("TOKEN", "", true)], None),
            set("b", vec![var("TOKEN", "x", false)], None),
        ];
        let none = |_: &str| None;
        let r = resolve_sets(&sets, &["a".into()], &["b".into()], &none).unwrap();
        assert_eq!(r.pairs, vec![("TOKEN".to_owned(), "x".to_owned())]);
        assert!(r.missing.is_empty(), "{:?}", r.missing);
    }

    #[test]
    fn an_unknown_set_and_two_aws_methods_are_errors_naming_them() {
        let vault = |p: &str| Some(AwsMethod::Vault { profile: p.into() });
        let sets = vec![
            set("a", vec![], vault("one")),
            set("b", vec![], vault("two")),
        ];
        let none = |_: &str| None;
        let err = resolve_sets(&sets, &[], &["gone".into()], &none).unwrap_err();
        assert!(err.contains("gone"), "{err}");
        let err = resolve_sets(&sets, &["a".into()], &["b".into()], &none).unwrap_err();
        assert!(err.contains('a') && err.contains('b'), "{err}");
        let one = resolve_sets(&sets, &["a".into()], &["a".into()], &none).unwrap();
        assert_eq!(one.aws, vault("one"));
    }

    #[test]
    fn a_set_secret_lives_under_its_own_account() {
        assert_eq!(
            SecretScope::Set("aws-dev".into()).account("TOKEN"),
            "set/aws-dev/TOKEN"
        );
        assert!(crate::core::env::valid_set_name("aws-dev2"));
        assert!(!crate::core::env::valid_set_name("a/b"));
        assert!(!crate::core::env::valid_set_name("-x"));
        assert!(!crate::core::env::valid_set_name("Dev"));
        assert!(crate::core::env::valid_var_name("_AWS_REGION2"));
        assert!(!crate::core::env::valid_var_name("2X"));
        assert!(!crate::core::env::valid_var_name("lower"));
    }

    /// Every write is refused until the owner opens the window, accepted
    /// inside it, and refused once it has passed; the window is never
    /// saved, and a `Tick` past it closes it.
    #[test]
    fn the_setup_commands_are_accepted_only_inside_the_window() {
        let (mut core, pid, id) = with_sets(vec![set("dev", vec![], None)], false);
        let writes = || {
            vec![
                upsert("dev", vec![var("A", "1", false)], None),
                ControlAction::EnvSecretStore {
                    set: "dev".into(),
                    name: "TOKEN".into(),
                    value: "v".into(),
                },
                grant(GrantTarget::Session(id), "dev", false),
            ]
        };
        for (n, action) in writes().into_iter().enumerate() {
            let op = format!("locked-{n}");
            let e = control(&mut core, &op, action, 10);
            assert_eq!(refusal(&mut core, &op).as_deref(), Some(ENV_SETUP_LOCKED));
            assert!(e.is_empty(), "{e:?}");
        }
        let e = core.dispatch(AppAction::SetEnvSetup { open: true }, Clock::at(1_000));
        assert!(e.is_empty(), "the window is never saved: {e:?}");
        assert!(core.env_setup_until().is_some());
        for (n, action) in writes().into_iter().enumerate() {
            let op = format!("open-{n}");
            control(&mut core, &op, action, 2_000);
            assert_eq!(refusal(&mut core, &op), None);
        }
        assert_eq!(core.session(id).unwrap().env_sets, vec!["dev".to_owned()]);
        let past = 1_000 + u64::try_from(ENV_SETUP_WINDOW.as_millis()).unwrap();
        control(
            &mut core,
            "late",
            grant(GrantTarget::Project(pid), "dev", false),
            past,
        );
        assert_eq!(
            refusal(&mut core, "late").as_deref(),
            Some(ENV_SETUP_LOCKED)
        );
        let e = core.dispatch(AppAction::Tick, Clock::at(past));
        assert!(core.env_setup_until().is_none());
        assert!(!e.iter().any(|e| matches!(e, Effect::SaveSettings(_))));
        // Closing by hand works too.
        core.dispatch(AppAction::SetEnvSetup { open: true }, Clock::at(past));
        core.dispatch(AppAction::SetEnvSetup { open: false }, Clock::at(past));
        assert!(core.env_setup_until().is_none());
    }

    fn unlocked(sets: Vec<EnvSet>, runner: bool) -> (AppCore, ProjectId, RecordId) {
        let (mut core, pid, id) = with_sets(sets, runner);
        core.dispatch(AppAction::SetEnvSetup { open: true }, Clock::at(5));
        (core, pid, id)
    }

    fn saved_sets(effects: &[Effect]) -> Option<Vec<EnvSet>> {
        effects.iter().find_map(|e| match e {
            Effect::SaveSettings(s) => Some(s.env_sets.clone()),
            _ => None,
        })
    }

    #[test]
    fn upsert_creates_a_set_merges_variables_and_never_stores_a_secret_value() {
        let (mut core, _, _) = unlocked(vec![], false);
        control(
            &mut core,
            "u1",
            upsert(
                "dev",
                vec![var("A", "1", false), var("B", "2", false)],
                Some(AwsMethod::Sso {
                    profile: "p".into(),
                }),
            ),
            10,
        );
        assert_eq!(refusal(&mut core, "u1"), None);
        // A second upsert replaces one variable and keeps the method.
        let e = control(
            &mut core,
            "u2",
            upsert("dev", vec![var("A", "9", false)], None),
            11,
        );
        let sets = saved_sets(&e).expect("settings saved");
        assert_eq!(
            sets,
            vec![set(
                "dev",
                vec![var("A", "9", false), var("B", "2", false)],
                Some(AwsMethod::Sso {
                    profile: "p".into()
                })
            )]
        );
        // A secret's value never travels in an upsert.
        let e = control(
            &mut core,
            "u3",
            upsert("dev", vec![var("C", "leak", true)], None),
            12,
        );
        assert!(
            refusal(&mut core, "u3")
                .unwrap()
                .contains("env.secret.store")
        );
        assert!(saved_sets(&e).is_none());
        // Turning a plain variable secret blanks what settings held.
        let e = control(
            &mut core,
            "u4",
            upsert("dev", vec![var("B", "", true)], None),
            13,
        );
        let sets = saved_sets(&e).unwrap();
        assert_eq!(sets[0].vars[1], var("B", "", true));
        assert!(!format!("{sets:?}").contains("\"2\""));
        // Bad names change nothing.
        for (op, action) in [
            ("bad-set", upsert("a/b", vec![], None)),
            (
                "bad-var",
                upsert("dev", vec![var("lower", "x", false)], None),
            ),
        ] {
            let e = control(&mut core, op, action, 14);
            assert!(refusal(&mut core, op).is_some(), "{op}");
            assert!(saved_sets(&e).is_none(), "{op}");
        }
    }

    #[test]
    fn a_secret_store_adds_the_variable_and_stores_the_value_under_the_set() {
        let (mut core, _, _) =
            unlocked(vec![set("dev", vec![var("T", "old", false)], None)], false);
        let e = control(
            &mut core,
            "s1",
            ControlAction::EnvSecretStore {
                set: "dev".into(),
                name: "T".into(),
                value: "s3cret".into(),
            },
            10,
        );
        assert_eq!(refusal(&mut core, "s1"), None);
        assert!(e.contains(&Effect::StoreSecret {
            account: "set/dev/T".into(),
            value: "s3cret".into(),
        }));
        let sets = saved_sets(&e).expect("the variable is marked secret");
        assert_eq!(sets[0].vars, vec![var("T", "", true)]);
        assert!(!format!("{:?}", core.settings()).contains("s3cret"));
        control(
            &mut core,
            "s2",
            ControlAction::EnvSecretStore {
                set: "nope".into(),
                name: "T".into(),
                value: "x".into(),
            },
            11,
        );
        assert!(refusal(&mut core, "s2").unwrap().contains("nope"));
    }

    #[test]
    fn grants_and_revokes_edit_the_target_and_refuse_what_cannot_be_granted() {
        let (mut core, pid, id) = unlocked(vec![set("dev", vec![], None)], true);
        let e = control(
            &mut core,
            "g1",
            grant(GrantTarget::Project(pid), "dev", false),
            10,
        );
        assert_eq!(refusal(&mut core, "g1"), None);
        assert_eq!(saves(&e), 1);
        assert_eq!(core.workspace(pid).unwrap().project.env_sets, ["dev"]);
        control(
            &mut core,
            "g2",
            grant(GrantTarget::Runner, "dev", false),
            11,
        );
        control(
            &mut core,
            "g3",
            grant(GrantTarget::Runner, "dev", false),
            12,
        );
        assert_eq!(core.session(id).unwrap().env_sets, ["dev"], "no repeats");
        let e = control(&mut core, "r1", grant(GrantTarget::Runner, "dev", true), 13);
        assert_eq!(saves(&e), 1);
        assert!(core.session(id).unwrap().env_sets.is_empty());
        control(
            &mut core,
            "r2",
            grant(GrantTarget::Project(pid), "dev", true),
            14,
        );
        assert!(core.workspace(pid).unwrap().project.env_sets.is_empty());
        for (op, action) in [
            ("unknown", grant(GrantTarget::Session(id), "gone", false)),
            ("bad", grant(GrantTarget::Session(id), "A/B", false)),
            (
                "nobody",
                grant(GrantTarget::Session(RecordId::new()), "dev", false),
            ),
        ] {
            let e = control(&mut core, op, action, 15);
            assert!(refusal(&mut core, op).is_some(), "{op}");
            assert_eq!(saves(&e), 0, "{op}");
        }
        let (mut core, _, _) = unlocked(vec![set("dev", vec![], None)], false);
        control(
            &mut core,
            "nr",
            grant(GrantTarget::Runner, "dev", false),
            10,
        );
        assert!(refusal(&mut core, "nr").unwrap().contains("runner"));
    }

    #[test]
    fn a_launch_token_hash_lands_on_the_record_and_is_saved() {
        let (mut core, _, id) = with_sets(vec![], false);
        let e = core.dispatch(
            AppAction::RecordTokenIssued {
                id,
                hash: "abc".into(),
            },
            Clock::at(10),
        );
        assert_eq!(saves(&e), 1);
        assert_eq!(core.session(id).unwrap().token_hash.as_deref(), Some("abc"));
        // Pinned: a change here would stop every stored token hash matching.
        assert_eq!(
            crate::core::token_hash("t"),
            "e3b98a4da31a127d4bde6e43033f66ba274cab0eb7eb1c70ec41402bf6273dd8"
        );
    }

    /// Makes `runner` the Dispatch runner, with `stored` sets in the
    /// settings and `granted` on its record, and gives its latest spawn
    /// the token `rt`; returns the proof that names it.
    fn make_runner(
        core: &mut AppCore,
        runner: RecordId,
        stored: &[&str],
        granted: &[&str],
    ) -> crate::core::LaunchProof {
        core.settings.dispatch_runner = Some(runner);
        core.settings.env_sets = stored.iter().map(|n| set(n, vec![], None)).collect();
        core.edit_session(runner, &mut crate::core::action::Out::default(), |s| {
            s.env_sets = granted.iter().map(|&n| n.to_owned()).collect();
        });
        core.dispatch(
            AppAction::RecordTokenIssued {
                id: runner,
                hash: crate::core::token_hash("rt"),
            },
            Clock::at(2),
        );
        crate::core::LaunchProof {
            session: runner.0.to_string(),
            token: "rt".into(),
        }
    }

    fn new_with(
        pid: ProjectId,
        sets: &[&str],
        proof: Option<crate::core::LaunchProof>,
    ) -> ControlAction {
        ControlAction::NewSession {
            project: pid,
            name: "worker".into(),
            kind: agent(),
            cwd: "/tmp/proj".into(),
            launch: Launch::Shell,
            prompt: None,
            notes: String::new(),
            env: BTreeMap::new(),
            env_sets: sets.iter().map(|&n| n.to_owned()).collect(),
            replaces: None,
            dispatch_role: None,
            proof,
        }
    }

    fn clone_with(
        source: RecordId,
        sets: &[&str],
        proof: Option<crate::core::LaunchProof>,
    ) -> ControlAction {
        ControlAction::CloneSession {
            source,
            name: "worker".into(),
            prompt: "go".into(),
            notes: String::new(),
            env_sets: sets.iter().map(|&n| n.to_owned()).collect(),
            dispatch_role: None,
            proof,
        }
    }

    /// Only the Dispatch runner, proven by its launch token, starts a
    /// session with sets over the port, and only sets stored and granted
    /// to it; any other such request is refused whole, naming the set and
    /// the grant command, with nothing made and nothing saved.
    #[test]
    fn port_sets_need_the_runners_proof_and_its_grants() {
        type Make =
            fn(ProjectId, RecordId, &[&str], Option<crate::core::LaunchProof>) -> ControlAction;
        let makers: [(&str, Make); 2] = [
            ("new", |pid, _, sets, proof| new_with(pid, sets, proof)),
            ("clone", |_, source, sets, proof| {
                clone_with(source, sets, proof)
            }),
        ];
        for (op_kind, make) in makers {
            let p = project("p");
            let pid = p.id;
            let mut w = Workspace::new(p);
            let mut src = record(pid, agent(), 0);
            src.resume = Some(claude_handle());
            let source = src.id;
            w.sessions.push(src);
            let mut other = record(pid, SessionKind::Service, 0);
            other.token_hash = Some(crate::core::token_hash("ot"));
            let other_id = other.id;
            w.sessions.push(other);
            let runner = record(pid, SessionKind::Service, 0);
            let runner_id = runner.id;
            w.sessions.push(runner);
            let (mut core, _) = loaded(vec![w], vec![]);
            let proof = make_runner(&mut core, runner_id, &["dev", "prod"], &["dev"]);
            let with_token = |token: &str| {
                Some(crate::core::LaunchProof {
                    session: proof.session.clone(),
                    token: token.into(),
                })
            };
            let not_runner = "only the Dispatch runner may start a session with environment sets";
            let cases: [(&str, Vec<&str>, Option<crate::core::LaunchProof>, &str); 6] = [
                ("none", vec!["dev"], None, not_runner),
                (
                    "other",
                    vec!["dev"],
                    Some(crate::core::LaunchProof {
                        session: other_id.0.to_string(),
                        token: "ot".into(),
                    }),
                    not_runner,
                ),
                (
                    "wrong",
                    vec!["dev"],
                    with_token("nope"),
                    "token does not match",
                ),
                ("empty", vec!["dev"], with_token(""), "token does not match"),
                (
                    "ungranted",
                    vec!["dev", "prod"],
                    Some(proof.clone()),
                    "environment set prod was not attached: it is not granted to the Dispatch \
                     runner. In the setup window, run: switchboard-env grant --runner prod",
                ),
                (
                    "unstored",
                    vec!["gone"],
                    Some(proof.clone()),
                    "switchboard-env grant --runner gone",
                ),
            ];
            let count = |core: &AppCore| core.workspace(pid).unwrap().sessions.len();
            let before = count(&core);
            for (case, sets, given, why) in cases {
                let op = format!("{op_kind}-{case}");
                let e = control(&mut core, &op, make(pid, source, &sets, given), 3);
                assert_eq!(saves(&e), 0, "{op}");
                let error = refusal(&mut core, &op).unwrap_or_default();
                assert!(error.contains(why), "{op}: {error}");
                assert!(error.contains("environment set"), "{op}: {error}");
                if why == not_runner || why == "token does not match" {
                    assert!(
                        error.contains("switchboard-env grant --session <session id> dev"),
                        "{op}: {error}"
                    );
                }
                assert_eq!(count(&core), before, "{op}");
            }
            let op = format!("{op_kind}-ok");
            control(&mut core, &op, make(pid, source, &["dev"], Some(proof)), 3);
            assert_eq!(refusal(&mut core, &op), None, "{op}");
            let made = core
                .workspace(pid)
                .unwrap()
                .sessions
                .iter()
                .find(|s| s.name == "worker")
                .cloned()
                .unwrap();
            assert_eq!(made.env_sets, ["dev"], "{op}");
            // A request naming no sets needs no proof, as before.
            let op = format!("{op_kind}-bare");
            control(&mut core, &op, make(pid, source, &[], None), 4);
            assert_eq!(refusal(&mut core, &op), None, "{op}");
        }
    }

    #[test]
    fn a_port_session_keeps_its_sets_and_a_port_clone_takes_only_the_asked_ones() {
        let p = project("p");
        let pid = p.id;
        let mut w = Workspace::new(p);
        let mut r = record(pid, agent(), 0);
        r.resume = Some(claude_handle());
        r.env_sets = vec!["impl".into()];
        r.token_hash = Some("h".into());
        let source = r.id;
        w.sessions.push(r);
        let runner = record(pid, SessionKind::Service, 0);
        let runner_id = runner.id;
        w.sessions.push(runner);
        let (mut core, _) = loaded(vec![w], vec![]);
        let proof = make_runner(&mut core, runner_id, &["aws-dev", "ci"], &["aws-dev", "ci"]);
        control(
            &mut core,
            "n1",
            ControlAction::NewSession {
                project: pid,
                name: "tester".into(),
                kind: agent(),
                cwd: "/tmp/proj".into(),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: BTreeMap::new(),
                env_sets: vec!["aws-dev".into()],
                replaces: None,
                dispatch_role: None,
                proof: Some(proof.clone()),
            },
            10,
        );
        let by_name = |core: &AppCore, n: &str| {
            core.workspace(pid)
                .unwrap()
                .sessions
                .iter()
                .find(|s| s.name == n)
                .cloned()
                .unwrap()
        };
        assert_eq!(by_name(&core, "tester").env_sets, ["aws-dev"]);
        for (op, name, sets) in [
            ("c1", "fixer", vec!["ci".to_owned()]),
            ("c2", "rebaser", vec![]),
        ] {
            control(
                &mut core,
                op,
                ControlAction::CloneSession {
                    source,
                    name: name.into(),
                    prompt: "go".into(),
                    notes: String::new(),
                    env_sets: sets.clone(),
                    dispatch_role: None,
                    proof: Some(proof.clone()),
                },
                11,
            );
            let clone = by_name(&core, name);
            assert_eq!(clone.env_sets, sets, "{name}");
            assert_eq!(clone.token_hash, None, "{name}");
        }
    }

    /// A copy Dispatch makes must not appear in the Claude apps under its
    /// source's Remote Control name; the rest of the flags stay.
    #[test]
    fn a_port_clone_drops_every_form_of_the_remote_control_flag() {
        for flags in [
            &["--remote-control=Held one"][..],
            &["--rc=Held one"],
            &["--remote-control", "Held one"],
            &["--rc", "Held one"],
            &["--remote-control"],
            &["--rc"],
        ] {
            let p = project("p");
            let pid = p.id;
            let mut w = Workspace::new(p);
            let mut r = record(pid, agent(), 0);
            r.resume = Some(claude_handle());
            let argv = |middle: &[&str]| {
                let mut argv = vec!["--model", "haiku"];
                argv.extend(middle);
                argv.extend(["--allowedTools", "Edit"]);
                Launch::Argv(argv.into_iter().map(str::to_owned).collect())
            };
            r.launch = argv(flags);
            let source = r.id;
            w.sessions.push(r);
            let (mut core, _) = loaded(vec![w], vec![]);
            control(
                &mut core,
                "c1",
                ControlAction::CloneSession {
                    source,
                    name: "fixer".into(),
                    prompt: "go".into(),
                    notes: String::new(),
                    env_sets: vec![],
                    dispatch_role: None,
                    proof: None,
                },
                11,
            );
            let sessions = &core.workspace(pid).unwrap().sessions;
            let clone = sessions.iter().find(|s| s.name == "fixer").unwrap();
            assert_eq!(clone.launch, argv(&[]), "{flags:?}");
            assert_eq!(core.session(source).unwrap().launch, argv(flags));
        }
    }

    /// The user's own clone continues the same conversation under the
    /// same launch, so it keeps the source's grants, as it keeps `env`.
    #[test]
    fn the_users_clone_keeps_the_sources_sets_but_not_its_token() {
        let (mut core, id) = resumable_agent();
        let pid = core.session(id).unwrap().project;
        core.edit_session(id, &mut crate::core::action::Out::default(), |s| {
            s.env_sets = vec!["dev".into()];
            s.token_hash = Some("h".into());
        });
        core.dispatch(
            AppAction::CloneSession {
                id,
                before: usize::MAX,
                prompt: String::new(),
            },
            Clock::at(1),
        );
        core.dispatch(
            AppAction::TranscriptCloned {
                source: id,
                prompt: String::new(),
                result: Ok(claude_handle()),
            },
            Clock::at(2),
        );
        let clone = core
            .workspace(pid)
            .unwrap()
            .sessions
            .iter()
            .find(|s| s.id != id)
            .cloned()
            .unwrap();
        assert_eq!(clone.env_sets, ["dev"]);
        assert_eq!(clone.token_hash, None);
    }
}

mod asking {
    use super::*;
    use crate::core::control::ask_message;
    use crate::core::{ASK_MAX_CHARS, Ask, ControlAction, token_hash};

    fn control(core: &mut AppCore, op: &str, action: ControlAction, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::Control {
                op: op.into(),
                action,
            },
            Clock::at(at),
        )
    }

    fn ask(id: RecordId, token: &str, message: Option<&str>) -> ControlAction {
        ControlAction::Ask {
            id,
            token: token.into(),
            message: message.map(str::to_owned),
            kind: None,
            choices: vec![],
        }
    }

    /// A running agent whose latest spawn was given the token "t".
    fn with_token() -> (AppCore, RecordId) {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.token_hash = Some(token_hash("t"));
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        (core, id)
    }

    fn an_ask() -> Ask {
        Ask::note("merge?", Clock::at(1).wall)
    }

    #[test]
    fn dispatch_waiting_off_leaves_a_sessions_own_ask() {
        let (mut core, id) = with_token();
        control(&mut core, "a", ask(id, "t", Some("merge?")), 2);
        control(
            &mut core,
            "w",
            ControlAction::SetWaiting {
                id,
                reason: Some("finalize?".into()),
            },
            3,
        );
        control(
            &mut core,
            "off",
            ControlAction::SetWaiting { id, reason: None },
            4,
        );
        let s = core.session(id).unwrap();
        assert_eq!(
            s.asking.as_ref().map(|a| a.message.as_str()),
            Some("merge?")
        );
        control(
            &mut core,
            "w2",
            ControlAction::SetWaiting {
                id,
                reason: Some("finalize?".into()),
            },
            5,
        );
        control(&mut core, "clear", ask(id, "t", None), 6);
        let s = core.session(id).unwrap();
        assert_eq!(s.asking, None);
        assert_eq!(s.waiting_on.as_deref(), Some("finalize?"));
    }

    #[test]
    fn an_ask_with_a_wrong_or_missing_token_is_refused() {
        let (mut core, id) = with_token();
        let before = core.session(id).unwrap().clone();
        let cases = [
            ("wrong", ask(id, "nope", Some("x")), "token does not match"),
            ("empty", ask(id, "", Some("x")), "token does not match"),
            ("blank", ask(id, "t", Some(" \n")), "an ask needs a message"),
            (
                "unknown",
                ask(RecordId::new(), "t", Some("x")),
                "no such session",
            ),
        ];
        for (op, action, why) in cases {
            let e = control(&mut core, op, action, 2);
            assert_eq!(saves(&e), 0, "{op}");
            assert_eq!(
                core.take_control_outcome(op).unwrap().error.as_deref(),
                Some(why),
                "{op}"
            );
        }
        assert_eq!(core.session(id).unwrap(), &before);
        // A record from before tokens cannot be asked for at all.
        let p = project("old");
        let mut w = Workspace::new(p.clone());
        let r = record(p.id, agent(), 0);
        let old = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        let e = control(&mut core, "old", ask(old, "t", Some("x")), 2);
        assert_eq!(saves(&e), 0);
        assert_eq!(
            core.take_control_outcome("old").unwrap().error.as_deref(),
            Some("this session was launched before tokens; restart it")
        );
        assert_eq!(core.session(old).unwrap().asking, None);
    }

    #[test]
    fn an_ask_clears_on_dismiss_and_on_a_new_spawn() {
        let (mut core, id) = with_token();
        core.seed_asking(id, Some(an_ask()));
        let e = core.dispatch(AppAction::DismissAsk(id), Clock::at(2));
        assert_eq!(saves(&e), 1);
        assert_eq!(core.session(id).unwrap().asking, None);
        assert_ne!(core.card_state(id), CardState::WaitingOnYou);

        let (mut core, pid, _) = with_records(&[], |_| None);
        let (id, _) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
        core.seed_asking(id, Some(an_ask()));
        launch_agent(&mut core, id, Some(claude_handle()));
        assert_eq!(
            core.session(id).unwrap().asking,
            None,
            "a new process has asked nothing"
        );
    }

    #[test]
    fn a_clone_starts_with_no_ask() {
        let (mut core, id) = resumable_agent();
        core.seed_asking(id, Some(an_ask()));
        core.dispatch(
            AppAction::CloneSession {
                id,
                before: 1,
                prompt: "p".into(),
            },
            Clock::at(1),
        );
        core.dispatch(
            AppAction::TranscriptCloned {
                source: id,
                prompt: "p".into(),
                result: Ok(ResumeHandle::ClaudeCode {
                    session_id: Uuid::new_v4(),
                    transcript: Some(PathBuf::from("/tmp/forked.jsonl")),
                }),
            },
            Clock::at(2),
        );
        let project = core.session(id).unwrap().project;
        let clone = core
            .workspace(project)
            .unwrap()
            .sessions
            .iter()
            .find(|s| s.id != id)
            .unwrap();
        assert_eq!(clone.asking, None);
    }

    #[test]
    fn ask_message_keeps_one_capped_line() {
        assert_eq!(
            ask_message("  merge now?  \nmore detail").as_deref(),
            Some("merge now?")
        );
        let long = "é".repeat(ASK_MAX_CHARS + 10);
        let kept = ask_message(&long).unwrap();
        assert_eq!(kept.chars().count(), ASK_MAX_CHARS + 1);
        assert!(kept.ends_with('…'));
        assert_eq!(
            ask_message(&"a".repeat(ASK_MAX_CHARS)).unwrap().len(),
            ASK_MAX_CHARS
        );
        assert_eq!(ask_message("   "), None);
        assert_eq!(ask_message(""), None);
    }
}

mod answering {
    use std::time::SystemTime;

    use super::*;
    use crate::core::{Ask, AskKind, ControlAction, token_hash};

    fn sends(effects: &[Effect]) -> Vec<&str> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::SendAnswer { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn hook(core: &mut AppCore, id: RecordId, kind: EventKind, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(kind, at)
            }]),
            Clock::at(at + 1),
        )
    }

    fn stopped() -> EventKind {
        EventKind::Stopped {
            last_message: None,
            pending: None,
        }
    }

    fn ask_op(id: RecordId, kind: Option<&str>, choices: &[&str]) -> ControlAction {
        ControlAction::Ask {
            id,
            token: "t".into(),
            message: Some("pick".into()),
            kind: kind.map(str::to_owned),
            choices: choices.iter().map(|c| (*c).to_owned()).collect(),
        }
    }

    /// Asks over the control port and returns the refusal, if any.
    fn ask(core: &mut AppCore, action: ControlAction, at: u64) -> Option<String> {
        core.dispatch(
            AppAction::Control {
                op: format!("ask{at}"),
                action,
            },
            Clock::at(at),
        );
        core.take_control_outcome(&format!("ask{at}"))
            .unwrap()
            .error
    }

    /// A running session of `kind` with the token "t", at its prompt
    /// after a `Stop` at 2s.
    fn at_prompt(kind: SessionKind) -> (AppCore, RecordId) {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, kind, 0);
        r.token_hash = Some(token_hash("t"));
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        hook(&mut core, id, stopped(), 2_000);
        (core, id)
    }

    /// A Claude Code agent at its prompt that asked "pick" at 3s.
    fn asked(kind: &str, choices: &[&str]) -> (AppCore, RecordId) {
        let (mut core, id) = at_prompt(agent());
        assert_eq!(ask(&mut core, ask_op(id, Some(kind), choices), 3_000), None);
        (core, id)
    }

    fn ask_at(core: &AppCore, id: RecordId) -> SystemTime {
        core.session(id).unwrap().asking.as_ref().unwrap().at
    }

    fn answer(core: &mut AppCore, id: RecordId, text: &str, at: u64) -> Vec<Effect> {
        let asked_at = ask_at(core, id);
        answer_to(core, id, asked_at, text, at)
    }

    fn answer_to(
        core: &mut AppCore,
        id: RecordId,
        asked_at: SystemTime,
        text: &str,
        at: u64,
    ) -> Vec<Effect> {
        core.dispatch(
            AppAction::AnswerAsk {
                id,
                at: asked_at,
                answer: text.into(),
            },
            Clock::at(at),
        )
    }

    fn pending(core: &AppCore, id: RecordId) -> Option<String> {
        core.session(id)?.asking.as_ref()?.answer.clone()
    }

    #[test]
    fn each_kind_answered_between_turns_is_sent_at_once() {
        let cases: [(&str, &[&str], &str, &str); 3] = [
            ("confirm", &[], "yes", "yes"),
            ("choice", &["a", "b"], "b", "b"),
            ("text", &[], "  main, please \nmore", "main, please"),
        ];
        for (kind, choices, given, sent) in cases {
            let (mut core, id) = asked(kind, choices);
            assert!(core.answerable_ask(id).is_some(), "{kind}");
            let e = answer(&mut core, id, given, 4_000);
            assert_eq!(
                sends(&e),
                [format!("Owner answered \"pick\": {sent}").as_str()],
                "{kind}"
            );
            assert_eq!(saves(&e), 1, "{kind}");
            assert_eq!(core.session(id).unwrap().asking, None, "{kind}");
        }
    }

    #[test]
    fn an_answer_given_mid_turn_goes_out_at_the_stop_once() {
        let (mut core, id) = asked("text", &[]);
        hook(&mut core, id, EventKind::ToolFinished, 4_000);
        let e = answer(&mut core, id, "main", 5_000);
        assert!(sends(&e).is_empty());
        assert_eq!(saves(&e), 1);
        assert_eq!(pending(&core, id).as_deref(), Some("main"));
        let e = hook(&mut core, id, stopped(), 6_000);
        assert_eq!(sends(&e), ["Owner answered \"pick\": main"]);
        assert_eq!(core.session(id).unwrap().asking, None);
        let e = hook(&mut core, id, stopped(), 7_000);
        assert!(sends(&e).is_empty());
    }

    #[test]
    fn a_second_answer_before_the_stop_replaces_the_first() {
        let (mut core, id) = asked("confirm", &[]);
        hook(&mut core, id, EventKind::ToolFinished, 4_000);
        answer(&mut core, id, "yes", 5_000);
        answer(&mut core, id, "no", 6_000);
        let e = hook(&mut core, id, stopped(), 7_000);
        assert_eq!(sends(&e), ["Owner answered \"pick\": no"]);
    }

    #[test]
    fn a_click_on_an_answered_or_replaced_ask_is_refused() {
        let (mut core, id) = asked("confirm", &[]);
        let old = ask_at(&core, id);
        hook(&mut core, id, EventKind::PromptSubmitted, 4_000);
        assert_eq!(core.session(id).unwrap().asking, None);
        let e = answer_to(&mut core, id, old, "yes", 5_000);
        assert!(sends(&e).is_empty());
        assert_eq!(saves(&e), 0);
        assert!(
            core.notices()
                .iter()
                .any(|n| n.text.contains("already answered or withdrawn"))
        );

        let (mut core, id) = asked("confirm", &[]);
        let old = ask_at(&core, id);
        assert_eq!(ask(&mut core, ask_op(id, Some("text"), &[]), 4_000), None);
        let e = answer_to(&mut core, id, old, "yes", 5_000);
        assert!(sends(&e).is_empty());
        assert_eq!(saves(&e), 0);
        let s = core.session(id).unwrap().asking.clone().unwrap();
        assert_eq!(s.kind, AskKind::Text);
        assert_eq!(s.answer, None);
    }

    /// A prompt typed inside an open turn is a reminder, not the owner's
    /// reply: the ask and its answer stand until the stop.
    #[test]
    fn a_prompt_inside_the_turn_leaves_the_answer_for_the_stop() {
        let (mut core, id) = asked("confirm", &[]);
        hook(&mut core, id, EventKind::ToolFinished, 4_000);
        answer(&mut core, id, "yes", 5_000);
        hook(&mut core, id, EventKind::PromptSubmitted, 6_000);
        assert_eq!(pending(&core, id).as_deref(), Some("yes"));
        let e = hook(&mut core, id, stopped(), 7_000);
        assert_eq!(sends(&e), ["Owner answered \"pick\": yes"]);
    }

    /// Keys typed at a permission prompt or a failed stop would answer
    /// that instead.
    #[test]
    fn a_dialog_in_the_pane_holds_the_answer() {
        let (mut core, id) = asked("confirm", &[]);
        hook(&mut core, id, EventKind::ToolFinished, 4_000);
        answer(&mut core, id, "yes", 5_000);
        let e = hook(
            &mut core,
            id,
            EventKind::StopFailed {
                reason: Some("rate_limit".into()),
            },
            6_000,
        );
        assert!(sends(&e).is_empty());
        assert_eq!(pending(&core, id).as_deref(), Some("yes"));

        let (mut core, id) = asked("confirm", &[]);
        hook(
            &mut core,
            id,
            EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            4_000,
        );
        let e = answer(&mut core, id, "no", 5_000);
        assert!(sends(&e).is_empty());
        assert_eq!(saves(&e), 1);
        assert_eq!(pending(&core, id).as_deref(), Some("no"));
    }

    /// An MCP tool's dialog closing hands back to the open turn, so
    /// neither the next host list nor a click then sends.
    #[test]
    fn a_closed_mcp_dialog_does_not_end_the_turn() {
        let (mut core, id) = asked("confirm", &[]);
        hook(&mut core, id, EventKind::ToolFinished, 4_000);
        answer(&mut core, id, "yes", 5_000);
        let dialog = |kind: &str| EventKind::Notification { kind: kind.into() };
        hook(&mut core, id, dialog("elicitation_dialog"), 6_000);
        hook(&mut core, id, dialog("elicitation_complete"), 7_000);
        let e = core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(8_000));
        assert!(sends(&e).is_empty());
        let e = answer(&mut core, id, "no", 9_000);
        assert!(sends(&e).is_empty());
        assert_eq!(pending(&core, id).as_deref(), Some("no"));
        let e = hook(&mut core, id, stopped(), 10_000);
        assert_eq!(sends(&e), ["Owner answered \"pick\": no"]);
    }

    /// A background agent can finish while the main turn runs on.
    #[test]
    fn a_finished_background_agent_does_not_end_the_turn() {
        let (mut core, id) = asked("confirm", &[]);
        hook(&mut core, id, EventKind::ToolFinished, 4_000);
        answer(&mut core, id, "yes", 5_000);
        let done = EventKind::Notification {
            kind: "agent_completed".into(),
        };
        hook(&mut core, id, done, 6_000);
        let e = core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(7_000));
        assert!(sends(&e).is_empty());
        let e = answer(&mut core, id, "no", 8_000);
        assert!(sends(&e).is_empty());
        assert_eq!(pending(&core, id).as_deref(), Some("no"));
        let e = hook(&mut core, id, stopped(), 9_000);
        assert_eq!(sends(&e), ["Owner answered \"pick\": no"]);
    }

    /// The ask stays on the record while the pane is gone, so the
    /// refusal must not say it was answered.
    #[test]
    fn a_click_on_a_stopped_session_says_it_is_not_running() {
        let (mut core, id) = asked("confirm", &[]);
        let at = ask_at(&core, id);
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(4_000));
        let e = answer_to(&mut core, id, at, "yes", 5_000);
        assert!(sends(&e).is_empty());
        assert_eq!(saves(&e), 0);
        assert!(
            core.notices()
                .iter()
                .any(|n| n.text.contains("is not running"))
        );
        assert!(core.session(id).unwrap().asking.is_some());
    }

    /// After a restart the replayed `Stop` lands before the first host
    /// list; that host list sends the answer, once.
    #[test]
    fn an_answer_left_by_a_restart_goes_out_on_the_first_host_list() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.activity = Activity::Working;
        r.asking = Some(Ask {
            answer: Some("yes".into()),
            kind: AskKind::Confirm,
            ..Ask::note("pick", Clock::at(1_000).wall)
        });
        let id = r.id;
        w.sessions.push(r);
        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                workspaces: vec![w],
                notices: vec![],
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        let e = hook(&mut core, id, stopped(), 2_000);
        assert!(sends(&e).is_empty(), "no pane is known yet");
        assert_eq!(core.session(id).unwrap().activity, Activity::Idle);
        let e = core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(3_000));
        assert_eq!(sends(&e), ["Owner answered \"pick\": yes"]);
        assert_eq!(core.session(id).unwrap().asking, None);
        let e = core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(4_000));
        assert!(sends(&e).is_empty());
    }

    /// After a failed stop the owner's typed prompt is the reply; the
    /// stored answer is dropped, said so, and never sent after it.
    #[test]
    fn a_prompt_typed_after_a_failed_stop_drops_the_answer() {
        let (mut core, id) = asked("confirm", &[]);
        hook(&mut core, id, EventKind::ToolFinished, 4_000);
        answer(&mut core, id, "yes", 5_000);
        hook(&mut core, id, EventKind::StopFailed { reason: None }, 6_000);
        let e = hook(&mut core, id, EventKind::PromptSubmitted, 7_000);
        assert!(sends(&e).is_empty());
        assert_eq!(core.session(id).unwrap().asking, None);
        let dropped: Vec<_> = core
            .notices()
            .iter()
            .filter(|n| n.text.contains("replaced the answer \"yes\""))
            .collect();
        assert_eq!(dropped.len(), 1);
        let e = hook(&mut core, id, stopped(), 8_000);
        assert!(sends(&e).is_empty());
    }

    /// A fired wakeup or a subagent's hand-back after a failed stop is
    /// not the owner replying: the stored answer waits for the `Stop`.
    #[test]
    fn an_injected_wakeup_keeps_the_answer_for_its_stop() {
        let (mut core, id) = asked("confirm", &[]);
        hook(&mut core, id, EventKind::ToolFinished, 4_000);
        answer(&mut core, id, "yes", 5_000);
        hook(&mut core, id, EventKind::StopFailed { reason: None }, 6_000);
        let e = hook(&mut core, id, EventKind::PromptInjected, 7_000);
        assert!(sends(&e).is_empty());
        let asking = core.session(id).unwrap().asking.as_ref().unwrap();
        assert_eq!(asking.answer.as_deref(), Some("yes"));
        assert!(
            !core
                .notices()
                .iter()
                .any(|n| n.text.contains("replaced the answer"))
        );
        let e = hook(&mut core, id, stopped(), 8_000);
        assert_eq!(sends(&e), ["Owner answered \"pick\": yes"]);
    }

    #[test]
    fn an_answer_that_does_not_fit_the_question_is_refused() {
        let cases: [(Option<&str>, &[&str], &str); 4] = [
            (Some("confirm"), &[], "maybe"),
            (Some("choice"), &["a", "b"], "c"),
            (Some("text"), &[], "  \n"),
            (None, &[], "yes"),
        ];
        for (kind, choices, given) in cases {
            let (mut core, id) = at_prompt(agent());
            assert_eq!(ask(&mut core, ask_op(id, kind, choices), 3_000), None);
            let before = core.session(id).unwrap().clone();
            let e = answer(&mut core, id, given, 4_000);
            assert!(sends(&e).is_empty(), "{kind:?}");
            assert_eq!(saves(&e), 0, "{kind:?}");
            assert_eq!(core.session(id).unwrap(), &before, "{kind:?}");
        }
    }

    #[test]
    fn a_malformed_structured_ask_is_refused() {
        let seven = ["1", "2", "3", "4", "5", "6", "7"];
        let too_many = format!(
            "a choice ask takes at most {} choices",
            crate::core::ASK_CHOICES_MAX
        );
        let cases: [(Option<&str>, &[&str], &str); 6] = [
            (
                Some("choice"),
                &["a"],
                "a choice ask needs at least two choices",
            ),
            (Some("choice"), &seven, &too_many),
            (Some("choice"), &["a", " a "], "each choice must differ"),
            (Some("choice"), &["a", " "], "a choice may not be blank"),
            (
                Some("confirm"),
                &["a", "b"],
                "choices go only with a choice ask",
            ),
            (
                Some("maybe"),
                &[],
                "unknown ask kind; use confirm, choice or text",
            ),
        ];
        for (kind, choices, why) in cases {
            let (mut core, id) = at_prompt(agent());
            assert_eq!(
                ask(&mut core, ask_op(id, kind, choices), 3_000).as_deref(),
                Some(why)
            );
            assert_eq!(core.session(id).unwrap().asking, None, "{why}");
        }
        assert_eq!(seven.len(), crate::core::ASK_CHOICES_MAX + 1);
    }

    /// Only Claude Code's `Stop` says when to send; a Codex pane or a
    /// shell may still ask plainly.
    #[test]
    fn only_claude_code_may_ask_for_an_answer() {
        for kind in [codex(), SessionKind::Shell] {
            let (mut core, id) = at_prompt(kind);
            let why = ask(&mut core, ask_op(id, Some("confirm"), &[]), 3_000);
            assert!(why.unwrap().contains("only a Claude Code session"));
            assert_eq!(core.session(id).unwrap().asking, None);
            assert_eq!(ask(&mut core, ask_op(id, None, &[]), 4_000), None);
            assert!(core.answerable_ask(id).is_none());
        }
    }

    #[test]
    fn a_choice_ask_keeps_its_options_cut_and_in_order() {
        let long = "x".repeat(crate::core::ASK_CHOICE_MAX_CHARS + 5);
        let (mut core, id) = at_prompt(agent());
        assert_eq!(
            ask(
                &mut core,
                ask_op(id, Some("choice"), &[" b ", "a\nmore", &long]),
                3_000
            ),
            None
        );
        let AskKind::Choice(options) = &core.session(id).unwrap().asking.as_ref().unwrap().kind
        else {
            panic!("not a choice");
        };
        assert_eq!(options[..2], ["b".to_owned(), "a".to_owned()]);
        assert_eq!(
            options[2].chars().count(),
            crate::core::ASK_CHOICE_MAX_CHARS + 1
        );
    }

    /// A dismiss, `--clear`, a new spawn and a newer ask each drop a
    /// pending answer with the ask it belonged to.
    #[test]
    fn a_pending_answer_goes_with_its_ask() {
        let held = || {
            let (mut core, id) = asked("confirm", &[]);
            hook(&mut core, id, EventKind::ToolFinished, 4_000);
            answer(&mut core, id, "yes", 5_000);
            assert_eq!(pending(&core, id).as_deref(), Some("yes"));
            (core, id)
        };
        let (mut core, id) = held();
        core.dispatch(AppAction::DismissAsk(id), Clock::at(6_000));
        assert!(sends(&hook(&mut core, id, stopped(), 7_000)).is_empty());

        let (mut core, id) = held();
        let clear = ControlAction::Ask {
            id,
            token: "t".into(),
            message: None,
            kind: None,
            choices: vec![],
        };
        assert_eq!(ask(&mut core, clear, 6_000), None);
        assert!(sends(&hook(&mut core, id, stopped(), 7_000)).is_empty());

        let (mut core, id) = held();
        assert_eq!(ask(&mut core, ask_op(id, Some("text"), &[]), 6_000), None);
        assert_eq!(pending(&core, id), None, "the newest question stands");
        assert!(sends(&hook(&mut core, id, stopped(), 7_000)).is_empty());

        let (mut core, pid, _) = with_records(&[], |_| None);
        let (id, _) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
        core.seed_asking(
            id,
            Some(Ask {
                kind: AskKind::Confirm,
                answer: Some("yes".into()),
                ..Ask::note("pick", Clock::at(1).wall)
            }),
        );
        launch_agent(&mut core, id, Some(claude_handle()));
        assert_eq!(core.session(id).unwrap().asking, None);
    }

    #[test]
    fn a_plain_ask_cannot_be_answered_on_a_card() {
        let (mut core, id) = at_prompt(agent());
        assert_eq!(ask(&mut core, ask_op(id, None, &[]), 3_000), None);
        assert!(core.standing_ask_detail(id).is_some());
        assert!(core.answerable_ask(id).is_none());
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(4_000));
        assert_eq!(core.standing_ask_detail(id), None);
    }
}

mod prompting {
    use super::*;
    use crate::core::action::TYPED_HOLD;
    use crate::core::{ControlAction, token_hash};

    fn hook(core: &mut AppCore, id: RecordId, kind: EventKind, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(kind, at)
            }]),
            Clock::at(at + 1),
        )
    }

    fn stopped() -> EventKind {
        EventKind::Stopped {
            last_message: None,
            pending: None,
        }
    }

    /// A running session of `kind` with the token "t", idle after a
    /// `Stop` at 2s.
    fn idle(kind: SessionKind) -> (AppCore, RecordId) {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, kind, 0);
        r.token_hash = Some(token_hash("t"));
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(1));
        hook(&mut core, id, stopped(), 2_000);
        (core, id)
    }

    /// Sends a `session.prompt` and returns its refusal and what it
    /// typed. The session's view must agree with the command.
    fn prompt(core: &mut AppCore, id: RecordId, at: u64) -> (Option<String>, Vec<String>) {
        let wall = Clock::at(at).wall;
        let view = core.session_view(id, wall).unwrap().prompt_refusal;
        let op = format!("p{at}");
        let effects = core.dispatch(
            AppAction::Control {
                op: op.clone(),
                action: ControlAction::Prompt {
                    id,
                    text: "Dispatch subscription: events".into(),
                },
            },
            Clock::at(at),
        );
        let error = core.take_control_outcome(&op).unwrap().error;
        assert_eq!(view, error, "the view and the command agree");
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SendMessage { .. })),
            "a delivery settles no box's draft: {effects:?}"
        );
        let typed = effects
            .iter()
            .filter_map(|e| match e {
                Effect::SendInput { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        (error, typed)
    }

    /// A `SessionStart` of source `compact`, as an idle compaction or a
    /// compaction inside a turn sends it.
    fn compacted(core: &mut AppCore, id: RecordId, at: u64) {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: Some("compact".into()),
                record_id: Some(id),
                ..event(EventKind::SessionStart, at)
            }]),
            Clock::at(at + 1),
        );
    }

    #[test]
    fn an_idle_compaction_leaves_the_session_idle_across_a_relaunch() {
        let (mut core, id) = idle(agent());
        compacted(&mut core, id, 2_500);
        assert_eq!(core.session(id).unwrap().activity, Activity::Idle);
        assert_eq!(prompt(&mut core, id, 3_000).0, None);
        // A core rebuilt from the saved record, as after an app
        // relaunch, still takes a prompt.
        let (mut core, id) = idle(agent());
        compacted(&mut core, id, 2_500);
        let saved = core.workspaces.clone();
        let (mut relaunched, _) = loaded(saved, vec![]);
        relaunched.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(2_600));
        assert_eq!(prompt(&mut relaunched, id, 3_000).0, None);
    }

    #[test]
    fn a_compaction_inside_a_turn_still_reads_busy() {
        let (mut core, id) = idle(agent());
        hook(&mut core, id, EventKind::PromptSubmitted, 3_000);
        assert_eq!(prompt(&mut core, id, 3_500).0.as_deref(), Some("busy"));
        compacted(&mut core, id, 4_000);
        assert_eq!(prompt(&mut core, id, 4_500).0.as_deref(), Some("busy"));
    }

    #[test]
    fn an_idle_claude_session_takes_the_prompt() {
        let (mut core, id) = idle(agent());
        let (error, typed) = prompt(&mut core, id, 3_000);
        assert_eq!(error, None);
        assert_eq!(typed, ["Dispatch subscription: events"]);
    }

    #[test]
    fn each_refusal_names_its_reason() {
        let (mut core, id) = idle(agent());
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(2_500));
        assert_eq!(
            prompt(&mut core, id, 3_000).0.as_deref(),
            Some("not running")
        );

        let (mut core, id) = idle(agent());
        hook(&mut core, id, EventKind::PromptSubmitted, 3_000);
        let (error, typed) = prompt(&mut core, id, 4_000);
        assert_eq!(error.as_deref(), Some("busy"));
        assert!(typed.is_empty());

        let (mut core, id) = idle(agent());
        hook(
            &mut core,
            id,
            EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            3_000,
        );
        assert_eq!(
            prompt(&mut core, id, 4_000).0.as_deref(),
            Some("at a prompt (permission for Bash)")
        );

        let (mut core, id) = idle(agent());
        core.prompted.push(id);
        assert_eq!(
            prompt(&mut core, id, 3_000).0.as_deref(),
            Some("at a prompt (trust)")
        );

        let (mut core, id) = idle(agent());
        hook(
            &mut core,
            id,
            EventKind::StopFailed {
                reason: Some("rate_limit".into()),
            },
            3_000,
        );
        assert_eq!(
            prompt(&mut core, id, 4_000).0.as_deref(),
            Some("at a prompt (rate limit)")
        );

        let (mut core, id) = idle(codex());
        assert_eq!(
            prompt(&mut core, id, 3_000).0.as_deref(),
            Some("not a Claude Code session")
        );
    }

    /// The owner's keys in the embedded terminal hold deliveries off
    /// until a prompt is submitted or `TYPED_HOLD` passes.
    #[test]
    fn typing_holds_the_prompt_off() {
        let hold = u64::try_from(TYPED_HOLD.as_millis()).unwrap();
        let (mut core, id) = idle(agent());
        let effects = core.dispatch(AppAction::InputTyped { id }, Clock::at(3_000));
        assert_eq!(saves(&effects), 0, "the mark is transient");
        assert_eq!(
            prompt(&mut core, id, 4_000).0.as_deref(),
            Some("the owner is typing")
        );
        let (error, typed) = prompt(&mut core, id, 3_000 + hold);
        assert_eq!(error, None, "the mark expires");
        assert_eq!(typed.len(), 1);

        let (mut core, id) = idle(agent());
        core.dispatch(AppAction::InputTyped { id }, Clock::at(3_000));
        hook(&mut core, id, EventKind::PromptSubmitted, 4_000);
        hook(&mut core, id, stopped(), 5_000);
        assert_eq!(prompt(&mut core, id, 6_000).0, None, "a prompt clears it");
    }

    /// The pane reads as between turns until Claude Code reports the
    /// typed prompt, so a second one in that window is refused.
    #[test]
    fn a_second_prompt_waits_for_the_first_to_land() {
        let (mut core, id) = idle(agent());
        assert_eq!(prompt(&mut core, id, 3_000).0, None);
        assert_eq!(
            prompt(&mut core, id, 3_500).0.as_deref(),
            Some("a prompt is being submitted"),
            "not blamed on the owner"
        );
        hook(&mut core, id, EventKind::PromptSubmitted, 4_000);
        assert_eq!(prompt(&mut core, id, 4_500).0.as_deref(), Some("busy"));
        hook(&mut core, id, stopped(), 5_000);
        assert_eq!(prompt(&mut core, id, 6_000).0, None);
    }

    /// An answer of the owner's goes first; an idle session's own ask
    /// with no answer does not block, and the delivery does not clear it.
    #[test]
    fn the_owners_answer_goes_first_and_an_open_ask_stays() {
        let (mut core, id) = idle(agent());
        let ask = ControlAction::Ask {
            id,
            token: "t".into(),
            message: Some("pick".into()),
            kind: Some("text".into()),
            choices: vec![],
        };
        core.dispatch(
            AppAction::Control {
                op: "a".into(),
                action: ask,
            },
            Clock::at(3_000),
        );
        assert_eq!(prompt(&mut core, id, 4_000).0, None);
        hook(&mut core, id, EventKind::PromptSubmitted, 5_000);
        assert!(core.session(id).unwrap().asking.is_some());

        // An answer given mid-turn waits on the record for the `Stop`.
        let at = core.session(id).unwrap().asking.as_ref().unwrap().at;
        core.dispatch(
            AppAction::AnswerAsk {
                id,
                at,
                answer: "main".into(),
            },
            Clock::at(6_000),
        );
        assert_eq!(
            prompt(&mut core, id, 6_500).0.as_deref(),
            Some("an answer waits")
        );
        hook(&mut core, id, stopped(), 7_000);
        assert_eq!(
            core.session(id).unwrap().asking,
            None,
            "the answer went out"
        );
    }

    /// `ready_for_prompt` is `Ok` exactly when `deliver_answer` would
    /// send, for every activity, with nothing else in the way.
    #[test]
    fn readiness_agrees_with_the_answer_rule() {
        let (mut core, id) = idle(agent());
        let wall = Clock::at(3_000).wall;
        let activities = [
            Activity::Unknown,
            Activity::Working,
            Activity::WaitingOnYou,
            Activity::Idle,
            Activity::Ended,
        ];
        for started in [false, true] {
            for activity in activities {
                core.started.retain(|r| *r != id);
                if started {
                    core.started.push(id);
                }
                core.workspaces[0].sessions[0].activity = activity;
                assert_eq!(
                    core.ready_for_prompt(id, wall).is_ok(),
                    core.between_turns(id),
                    "{activity:?}, started {started}"
                );
            }
        }
    }

    /// A pane marked at the auto mode setup dialog takes nothing from a
    /// tool's send, the owner's device or a `session.prompt`; each is
    /// refused naming the dialog, and no relay mark is left.
    #[test]
    fn a_pane_at_the_dialog_is_sent_nothing() {
        let (mut core, id) = idle(agent());
        core.dispatch(
            AppAction::PaneDialogSeen { id, seen: true },
            Clock::at(2_500),
        );
        assert!(core.at_auto_mode_dialog(id));
        let title = crate::core::AUTO_MODE_DIALOG_TITLE;
        for (op, action) in [
            (
                "s",
                ControlAction::SendInput {
                    id,
                    text: "commit your work".into(),
                },
            ),
            (
                "o",
                ControlAction::OwnerSend {
                    id,
                    text: "merge it".into(),
                },
            ),
        ] {
            let effects = core.dispatch(
                AppAction::Control {
                    op: op.into(),
                    action,
                },
                Clock::at(3_000),
            );
            assert!(effects.is_empty(), "{op}: {effects:?}");
            let error = core.take_control_outcome(op).unwrap().error.unwrap();
            assert!(error.contains(title), "{op}: {error}");
            assert!(!core.relayed.contains(&id), "{op}");
        }
        let (error, typed) = prompt(&mut core, id, 3_000);
        assert!(error.unwrap().contains(title));
        assert!(typed.is_empty());
        assert!(!core.relayed.contains(&id));
        assert!(core.typed.is_empty(), "no typing mark either");
        // The owner's editor gets its text back; nothing is typed.
        let effects = core.dispatch(
            AppAction::SendMessage {
                id,
                text: "hello".into(),
                from: Composer::Editor,
            },
            Clock::at(3_500),
        );
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(core.take_primed(), vec![(id, "hello".to_owned())]);
        // Once the dialog has gone, the send goes.
        core.dispatch(
            AppAction::PaneDialogSeen { id, seen: false },
            Clock::at(4_000),
        );
        let (error, typed) = prompt(&mut core, id, 4_000);
        assert_eq!(error, None);
        assert_eq!(typed.len(), 1);
    }

    /// The mark says nothing of a pane that has ended: a send and a
    /// prompt answer that it is not running.
    #[test]
    fn a_dead_pane_is_not_at_the_dialog() {
        let (mut core, id) = idle(agent());
        core.dispatch(
            AppAction::PaneDialogSeen { id, seen: true },
            Clock::at(2_500),
        );
        core.dispatch(AppAction::HostListed(Vec::new()), Clock::at(3_000));
        assert!(!core.at_auto_mode_dialog(id));
        assert_eq!(
            core.ready_for_prompt(id, Clock::at(3_000).wall),
            Err("not running".to_owned())
        );
        core.dispatch(
            AppAction::SendInput {
                id,
                text: "hello".into(),
            },
            Clock::at(3_500),
        );
        let notice = core.notices().last().unwrap();
        assert!(notice.text.contains("is not running"), "{}", notice.text);
    }

    /// A refused write drops the marks its typing set, so the pane is not
    /// left reading as mid-prompt, and stamps the dialog mark.
    #[test]
    fn a_blocked_write_drops_the_typing_marks() {
        let (mut core, id) = idle(agent());
        let (error, typed) = prompt(&mut core, id, 3_000);
        assert_eq!(error, None);
        assert!(!core.typed.is_empty(), "the prompt marks the pane as typed");
        core.dispatch(
            AppAction::SendBlocked {
                id,
                text: typed[0].clone(),
                queued: false,
            },
            Clock::at(3_100),
        );
        assert!(core.at_auto_mode_dialog(id));
        assert!(!core.relayed.contains(&id));
        assert!(core.typed.is_empty());
        let notice = core.notices().last().unwrap();
        assert!(
            notice.is_error && notice.text.contains("nothing was typed"),
            "{}",
            notice.text
        );
    }
}

#[test]
fn evidence_opens_documents_and_images_and_refuses_what_would_run() {
    use crate::core::dispatch::{evidence_inline, evidence_opens};
    use std::path::Path;
    assert!(evidence_opens(Path::new("/e/shot.PNG")));
    assert!(evidence_opens(Path::new("/e/r.pdf")));
    for refused in [
        "x.command",
        "a.app",
        "page.html",
        "t.terminal",
        "s.scpt",
        "p.pkg",
        "noext",
    ] {
        assert!(!evidence_opens(Path::new(refused)), "{refused}");
    }
    assert!(evidence_inline(Path::new("steps.MD")));
    assert!(!evidence_inline(Path::new("shot.png")));
}

mod remote {
    //! The remote port's state: identity, devices, the pairing window.
    use super::*;
    use crate::core::{
        PAIRING_ATTEMPTS, PAIRING_FAILURES_MAX, PAIRING_SOURCES_MAX, PAIRING_WINDOW,
        RemoteKeyProblem,
    };
    use crate::ports::remote::{Identity, Listen, PairedDevice, Scope};
    use crate::ports::store::Loaded;
    use std::net::IpAddr;

    fn identity() -> Identity {
        Identity {
            schema_version: 1,
            server_id: uuid::Uuid::new_v4(),
            server_name: "Studio".into(),
            certificate: "MIIB".into(),
            spki_sha256: "ab".repeat(32),
            created: Clock::at(0).wall,
            listen: Listen::default(),
        }
    }

    fn device(name: &str, hash: &str) -> PairedDevice {
        PairedDevice {
            id: uuid::Uuid::new_v4(),
            name: name.into(),
            scope: Scope::Read,
            token_sha256: hash.into(),
            created: Clock::at(0).wall,
            last_seen: None,
            agent: false,
        }
    }

    fn loaded_core() -> AppCore {
        let mut core = AppCore::new();
        core.dispatch(AppAction::StoreLoaded(Ok(Loaded::default())), Clock::at(0));
        core.dispatch(
            AppAction::IdentityLoaded {
                identity: identity(),
                devices: vec![device("Vision Pro", "h1")],
                rotated: false,
            },
            Clock::at(0),
        );
        core
    }

    #[test]
    fn the_identity_loads_and_a_rename_or_an_address_change_saves_it() {
        let mut core = loaded_core();
        assert_eq!(core.identity().unwrap().server_name, "Studio");
        assert_eq!(core.devices().len(), 1);
        assert!(!core.identity_rotated());
        let e = core.dispatch(AppAction::SetServerName("  Desk  ".into()), Clock::at(1));
        assert_eq!(core.identity().unwrap().server_name, "Desk");
        assert!(
            matches!(e.as_slice(), [Effect::SaveIdentity(i)] if i.server_name == "Desk"),
            "{e:?}"
        );
        let e = core.dispatch(AppAction::SetServerName("   ".into()), Clock::at(2));
        assert_eq!(
            core.identity().unwrap().server_name,
            "Desk",
            "a blank name is ignored"
        );
        assert!(e.is_empty(), "{e:?}");
        let e = core.dispatch(AppAction::SetServerName("Desk".into()), Clock::at(3));
        assert!(e.is_empty(), "an unchanged name saves nothing: {e:?}");
        let e = core.dispatch(
            AppAction::SetRemoteListen {
                lan: true,
                port: 5000,
            },
            Clock::at(4),
        );
        let listen = &core.identity().unwrap().listen;
        assert!(listen.lan);
        assert_eq!(listen.port, 5000);
        assert!(matches!(e.as_slice(), [Effect::SaveIdentity(_)]), "{e:?}");
        let e = core.dispatch(
            AppAction::SetRemoteListen { lan: true, port: 0 },
            Clock::at(5),
        );
        assert_eq!(
            core.identity().unwrap().listen.port,
            5000,
            "port 0 is refused"
        );
        assert!(e.is_empty(), "{e:?}");
    }

    #[test]
    fn a_rotated_identity_says_so_and_a_read_only_core_saves_nothing() {
        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Err(crate::ports::store::StoreError::Locked)),
            Clock::at(0),
        );
        core.dispatch(
            AppAction::IdentityLoaded {
                identity: identity(),
                devices: Vec::new(),
                rotated: true,
            },
            Clock::at(0),
        );
        assert!(core.identity_rotated());
        let e = core.dispatch(AppAction::SetServerName("Desk".into()), Clock::at(1));
        assert_eq!(core.identity().unwrap().server_name, "Desk");
        assert!(e.is_empty(), "read-only: {e:?}");
        let e = core.dispatch(AppAction::Paired(device("Pad", "h2")), Clock::at(2));
        assert_eq!(core.devices().len(), 1);
        assert!(e.is_empty(), "read-only: {e:?}");
    }

    #[test]
    fn an_unusable_key_is_told_once_and_held_until_an_identity_loads() {
        for problem in [
            RemoteKeyProblem::Unreadable("locked".into()),
            RemoteKeyProblem::Unparseable("key: odd".into()),
            RemoteKeyProblem::Mismatch,
        ] {
            let mut core = loaded_core();
            let before = core.notices().len();
            let e = core.dispatch(AppAction::RemoteKeyUnusable(problem.clone()), Clock::at(1));
            assert!(e.is_empty(), "{e:?}");
            assert_eq!(core.remote_key_problem(), Some(&problem));
            assert_eq!(core.devices().len(), 1, "no pairing is touched");
            let notices = &core.notices()[before..];
            assert_eq!(notices.len(), 1);
            assert!(notices[0].is_error);
            assert_eq!(notices[0].text, problem.why());
            assert!(problem.why().contains("the port is not listening"));

            core.dispatch(
                AppAction::IdentityLoaded {
                    identity: identity(),
                    devices: Vec::new(),
                    rotated: true,
                },
                Clock::at(2),
            );
            assert_eq!(core.remote_key_problem(), None);
        }
    }

    #[test]
    fn a_new_identity_is_made_only_for_an_unusable_key_and_never_read_only() {
        let mut core = loaded_core();
        let e = core.dispatch(AppAction::RemakeRemoteIdentity, Clock::at(1));
        assert!(e.is_empty(), "a good key is kept: {e:?}");
        core.dispatch(
            AppAction::RemoteKeyUnusable(RemoteKeyProblem::Mismatch),
            Clock::at(2),
        );
        let e = core.dispatch(AppAction::RemakeRemoteIdentity, Clock::at(3));
        assert_eq!(e, vec![Effect::RemakeRemoteIdentity]);
        assert_eq!(core.devices().len(), 1, "cleared only once it is saved");
        assert!(core.remote_key_problem().is_some());

        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Err(crate::ports::store::StoreError::Locked)),
            Clock::at(0),
        );
        core.dispatch(
            AppAction::RemoteKeyUnusable(RemoteKeyProblem::Mismatch),
            Clock::at(1),
        );
        let e = core.dispatch(AppAction::RemakeRemoteIdentity, Clock::at(2));
        assert!(e.is_empty(), "read-only: {e:?}");
    }

    /// The invite is the page's URL with the code, the key and the id
    /// in the fragment, which no request carries; a Mac-only port names
    /// the loopback whatever the network address.
    #[test]
    fn the_invite_is_a_url_whose_fragment_carries_the_code() {
        use crate::core::remote::invite_url;
        use std::net::IpAddr;
        let mut identity = identity();
        let window = crate::core::PairingWindow {
            until: Duration::ZERO,
            code: "ABCD2345".into(),
            scope: Scope::Read,
            agent: false,
            failures: 0,
            sources: Vec::new(),
        };
        let lan: IpAddr = "192.168.1.9".parse().unwrap();
        identity.listen.lan = true;
        let url = invite_url(&identity, &window, Some(lan), 43187);
        assert_eq!(
            url,
            format!(
                "https://192.168.1.9:43187/#code=ABCD2345&key={}&id={}",
                identity.spki_sha256, identity.server_id
            )
        );
        assert!(!url.contains('?'), "nothing in the query");
        let v6: IpAddr = "fe80::1".parse().unwrap();
        assert!(invite_url(&identity, &window, Some(v6), 1).starts_with("https://[fe80::1]:1/#"));
        assert!(invite_url(&identity, &window, None, 1).starts_with("https://127.0.0.1:1/#"));
        identity.listen.lan = false;
        assert!(
            invite_url(&identity, &window, Some(lan), 43187)
                .starts_with("https://127.0.0.1:43187/#code=ABCD2345&"),
            "a Mac-only port"
        );
    }

    /// The dialog's address line and the QR's host come from one rule:
    /// the network address only while the port listens on the network.
    #[test]
    fn the_invite_address_is_the_network_address_only_while_the_port_listens_on_it() {
        use crate::core::remote::invite_address;
        use std::net::{IpAddr, SocketAddr};
        let mut identity = identity();
        let lan: IpAddr = "192.168.1.9".parse().unwrap();
        identity.listen.lan = true;
        assert_eq!(
            invite_address(&identity, Some(lan), 43187),
            Some(SocketAddr::new(lan, 43187))
        );
        assert_eq!(invite_address(&identity, None, 43187), None, "no network");
        identity.listen.lan = false;
        assert_eq!(
            invite_address(&identity, Some(lan), 43187),
            None,
            "Mac only"
        );
    }

    #[test]
    fn the_pairing_window_opens_with_its_code_and_closes_on_time_or_when_stopped() {
        let mut core = loaded_core();
        assert!(core.pairing().is_none());
        let e = core.dispatch(
            AppAction::OpenPairing {
                code: "ABCD2345".into(),
                scope: Scope::Control,
                agent: false,
            },
            Clock::at(1_000),
        );
        assert!(e.is_empty(), "the window is never saved: {e:?}");
        let window = core.pairing_at(Clock::at(1_000)).unwrap();
        assert_eq!(window.code, "ABCD2345");
        assert_eq!(window.scope, Scope::Control);
        assert_eq!(window.failures, 0);
        let end = 1_000 + u64::try_from(PAIRING_WINDOW.as_millis()).unwrap();
        assert!(core.pairing_at(Clock::at(end - 1)).is_some());
        assert!(
            core.pairing_at(Clock::at(end)).is_none(),
            "passed between ticks"
        );
        core.dispatch(AppAction::Tick, Clock::at(end));
        assert!(core.pairing().is_none(), "the tick clears it");

        core.dispatch(
            AppAction::OpenPairing {
                code: "ABCD2345".into(),
                scope: Scope::Read,
                agent: false,
            },
            Clock::at(2_000),
        );
        for n in 1..=PAIRING_ATTEMPTS + 1 {
            core.dispatch(AppAction::PairingFailed, Clock::at(2_000 + u64::from(n)));
            assert_eq!(
                core.pairing().unwrap().failures,
                n,
                "no source never closes"
            );
        }
        assert!(core.pairing().unwrap().sources.is_empty());
        core.dispatch(AppAction::ClosePairing, Clock::at(2_100));
        core.dispatch(AppAction::PairingFailed, Clock::at(2_200));
        assert!(
            core.pairing().is_none(),
            "a failure with no window is nothing"
        );

        core.dispatch(
            AppAction::OpenPairing {
                code: "ZZZZ2345".into(),
                scope: Scope::Read,
                agent: false,
            },
            Clock::at(3_000),
        );
        core.dispatch(AppAction::ClosePairing, Clock::at(3_001));
        assert!(core.pairing().is_none());
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn open_pairing(core: &mut AppCore, at: u64) {
        core.dispatch(
            AppAction::OpenPairing {
                code: "ABCD2345".into(),
                scope: Scope::Read,
                agent: false,
            },
            Clock::at(at),
        );
    }

    fn source_failures(core: &AppCore, ip: IpAddr) -> Option<u32> {
        let p = core.pairing()?;
        p.sources.iter().find(|s| s.ip == ip).map(|s| s.failures)
    }

    /// Three failures from one address lock that address out and name
    /// it; the window stays open, and another address is untouched.
    #[test]
    fn three_failures_lock_their_address_out_and_leave_the_window_open() {
        let mut core = loaded_core();
        open_pairing(&mut core, 1_000);
        let a = ip("192.168.1.9");
        let b = ip("192.168.1.20");
        for n in 1..PAIRING_ATTEMPTS {
            core.dispatch(
                AppAction::PairingFailedFrom(a),
                Clock::at(1_000 + u64::from(n)),
            );
            assert!(!core.pairing().unwrap().is_locked(a));
        }
        core.dispatch(AppAction::PairingFailedFrom(b), Clock::at(1_010));
        core.dispatch(AppAction::PairingFailedFrom(b), Clock::at(1_011));
        assert!(core.notice().is_none(), "no lockout yet");
        // The IPv4-mapped form is the same peer.
        let mapped = ip("::ffff:192.168.1.9");
        let e = core.dispatch(AppAction::PairingFailedFrom(mapped), Clock::at(1_020));
        assert!(e.is_empty(), "the window is never saved: {e:?}");
        let window = core.pairing().expect("the window stays open");
        assert!(window.is_locked(a));
        assert!(window.is_locked(mapped));
        assert!(!window.is_locked(b), "two from b is not a lockout");
        assert_eq!(source_failures(&core, b), Some(2));
        assert_eq!(window.failures, 5, "the total of every source");
        let locked: Vec<IpAddr> = window.locked().map(|s| s.ip).collect();
        assert_eq!(
            locked,
            vec![a],
            "locked lists only the address at the limit"
        );
        assert!(
            core.notice().is_some_and(
                |n| n.text == "Pairing locked out 192.168.1.9 after 3 failed attempts."
            )
        );
        core.dispatch(AppAction::PairingFailedFrom(a), Clock::at(1_030));
        assert_eq!(
            source_failures(&core, a),
            Some(PAIRING_ATTEMPTS),
            "not counted further"
        );
        assert_eq!(core.pairing().unwrap().failures, 5);
        assert!(core.pairing_at(Clock::at(1_030)).is_some());
    }

    /// Reopening clears every lockout; stopping, pairing and the tick's
    /// expiry drop them with the window.
    #[test]
    fn a_lockout_lasts_only_as_long_as_its_window() {
        let a = ip("192.168.1.9");
        let lock = |core: &mut AppCore| {
            for n in 0..PAIRING_ATTEMPTS {
                core.dispatch(
                    AppAction::PairingFailedFrom(a),
                    Clock::at(1_100 + u64::from(n)),
                );
            }
            assert!(core.pairing().unwrap().is_locked(a));
        };
        let mut core = loaded_core();
        open_pairing(&mut core, 1_000);
        lock(&mut core);
        open_pairing(&mut core, 1_200);
        assert!(
            core.pairing().unwrap().sources.is_empty(),
            "reopening clears it"
        );

        lock(&mut core);
        core.dispatch(AppAction::ClosePairing, Clock::at(1_300));
        assert!(core.pairing().is_none());

        open_pairing(&mut core, 1_000);
        lock(&mut core);
        let made = core.new_device_asking("iPad", "h".into(), Clock::at(1_400).wall, None);
        core.dispatch(AppAction::Paired(made), Clock::at(1_400));
        assert!(core.pairing().is_none());

        open_pairing(&mut core, 1_000);
        lock(&mut core);
        let end = 1_000 + u64::try_from(PAIRING_WINDOW.as_millis()).unwrap();
        core.dispatch(AppAction::Tick, Clock::at(end));
        assert!(core.pairing().is_none(), "the expiry drops it");
        core.dispatch(AppAction::PairingFailedFrom(a), Clock::at(end + 1));
        assert!(
            core.pairing().is_none(),
            "a failure with no window is nothing"
        );
    }

    /// The source list is bounded: a new address pushes out the oldest
    /// unlocked one, never a locked one.
    #[test]
    fn the_source_list_is_bounded_and_never_forgets_a_lockout() {
        let source = |n: usize| -> IpAddr {
            let n = u8::try_from(n).unwrap();
            IpAddr::from([10, 0, 0, n])
        };
        let mut core = loaded_core();
        open_pairing(&mut core, 1_000);
        // The first is locked, the rest have one failure each.
        for _ in 0..PAIRING_ATTEMPTS {
            core.dispatch(AppAction::PairingFailedFrom(source(0)), Clock::at(1_001));
        }
        for n in 1..PAIRING_SOURCES_MAX {
            core.dispatch(AppAction::PairingFailedFrom(source(n)), Clock::at(1_002));
        }
        assert_eq!(core.pairing().unwrap().sources.len(), PAIRING_SOURCES_MAX);
        core.dispatch(AppAction::PairingFailedFrom(source(200)), Clock::at(1_003));
        let window = core.pairing().unwrap();
        assert_eq!(window.sources.len(), PAIRING_SOURCES_MAX);
        assert!(window.is_locked(source(0)), "the locked one stays");
        assert_eq!(
            source_failures(&core, source(1)),
            None,
            "the oldest unlocked went"
        );
        assert_eq!(source_failures(&core, source(200)), Some(1));
    }

    /// Rotating addresses must not turn into unlimited guesses: with
    /// all but one source locked the window is still open for others,
    /// and the failure that fills the list of lockouts closes it.
    #[test]
    fn the_total_of_failures_closes_the_window() {
        let source = |n: usize| -> IpAddr {
            let n = u8::try_from(n).unwrap();
            IpAddr::from([10, 0, 0, n])
        };
        let mut core = loaded_core();
        open_pairing(&mut core, 1_000);
        for n in 0..PAIRING_SOURCES_MAX - 1 {
            for _ in 0..PAIRING_ATTEMPTS {
                core.dispatch(AppAction::PairingFailedFrom(source(n)), Clock::at(1_001));
            }
        }
        for _ in 0..PAIRING_ATTEMPTS - 1 {
            core.dispatch(AppAction::PairingFailedFrom(source(200)), Clock::at(1_002));
        }
        let window = core.pairing().expect("still open for other addresses");
        assert_eq!(window.locked().count(), PAIRING_SOURCES_MAX - 1);
        assert!(!window.is_locked(source(200)));
        core.dispatch(AppAction::PairingFailedFrom(source(200)), Clock::at(1_003));
        assert!(core.pairing().is_none(), "the total closed it");

        // Addresses that fail once each and are pushed out never add up
        // to a lockout, but their total still closes the window.
        let mut core = loaded_core();
        open_pairing(&mut core, 1_000);
        for n in 0..PAIRING_FAILURES_MAX {
            assert!(core.pairing().is_some(), "open before failure {n}");
            let ip = IpAddr::from([10, 1, 0, u8::try_from(n).unwrap()]);
            core.dispatch(AppAction::PairingFailedFrom(ip), Clock::at(1_001));
        }
        assert!(core.pairing().is_none());
    }

    #[test]
    fn a_pairing_spends_the_code_keeps_the_device_and_saves_the_file() {
        let mut core = loaded_core();
        core.dispatch(
            AppAction::OpenPairing {
                code: "ABCD2345".into(),
                scope: Scope::Control,
                agent: false,
            },
            Clock::at(1_000),
        );
        let made = core.new_device_asking("  iPad  ", "h2".into(), Clock::at(1_001).wall, None);
        assert_eq!(made.name, "iPad");
        assert_eq!(made.scope, Scope::Control, "the window's scope");
        assert_eq!(made.token_sha256, "h2");
        let e = core.dispatch(AppAction::Paired(made.clone()), Clock::at(1_001));
        assert!(core.pairing().is_none(), "single use");
        assert_eq!(core.devices().len(), 2);
        assert_eq!(core.device_by_token("h2"), Some(&made));
        assert!(
            matches!(e.as_slice(), [Effect::SaveDevices(d)] if d.len() == 2),
            "{e:?}"
        );
        assert_eq!(
            core.new_device_asking("x", "h3".into(), Clock::at(0).wall, None)
                .scope,
            Scope::Read
        );
    }

    /// The agent mark comes from the window the owner opened, and only
    /// from it.
    #[test]
    fn a_window_opened_for_an_agent_makes_an_agent_device_and_one_without_makes_none() {
        let mut core = loaded_core();
        for agent in [true, false] {
            core.dispatch(
                AppAction::OpenPairing {
                    code: "ABCD2345".into(),
                    scope: Scope::Control,
                    agent,
                },
                Clock::at(1_000),
            );
            assert_eq!(core.pairing().unwrap().agent, agent);
            let made = core.new_device_asking("laptop", "h".into(), Clock::at(1_001).wall, None);
            assert_eq!(made.agent, agent);
        }
        core.dispatch(AppAction::ClosePairing, Clock::at(1_002));
        assert!(
            !core
                .new_device_asking("x", "h".into(), Clock::at(0).wall, None)
                .agent
        );
    }

    #[test]
    fn revoke_removes_a_scope_change_saves_and_a_seen_device_saves_rarely() {
        let mut core = loaded_core();
        let id = core.devices()[0].id;
        let e = core.dispatch(
            AppAction::SetDeviceScope {
                device: id,
                scope: Scope::Control,
            },
            Clock::at(1),
        );
        assert_eq!(core.devices()[0].scope, Scope::Control);
        assert!(matches!(e.as_slice(), [Effect::SaveDevices(_)]), "{e:?}");
        let e = core.dispatch(
            AppAction::SetDeviceScope {
                device: id,
                scope: Scope::Control,
            },
            Clock::at(2),
        );
        assert!(e.is_empty(), "unchanged: {e:?}");

        let e = core.dispatch(AppAction::DeviceSeen(id), Clock::at(10_000));
        assert_eq!(core.devices()[0].last_seen, Some(Clock::at(10_000).wall));
        assert!(
            matches!(e.as_slice(), [Effect::SaveDevices(_)]),
            "first sight: {e:?}"
        );
        let e = core.dispatch(AppAction::DeviceSeen(id), Clock::at(20_000));
        assert_eq!(core.devices()[0].last_seen, Some(Clock::at(20_000).wall));
        assert!(e.is_empty(), "ten seconds later: {e:?}");
        let e = core.dispatch(AppAction::DeviceSeen(id), Clock::at(400_000));
        assert!(
            matches!(e.as_slice(), [Effect::SaveDevices(_)]),
            "minutes later: {e:?}"
        );
        let e = core.dispatch(
            AppAction::DeviceSeen(uuid::Uuid::new_v4()),
            Clock::at(400_001),
        );
        assert!(e.is_empty(), "unknown: {e:?}");

        let e = core.dispatch(AppAction::RevokeDevice(id), Clock::at(3));
        assert!(core.devices().is_empty());
        assert!(
            matches!(e.as_slice(), [Effect::SaveDevices(d)] if d.is_empty()),
            "{e:?}"
        );
        let e = core.dispatch(AppAction::RevokeDevice(id), Clock::at(4));
        assert!(e.is_empty(), "already gone: {e:?}");
    }
}

mod revision {
    //! The read-model fingerprints behind the remote port's revision.

    use super::*;
    use crate::core::revision::{Fingerprints, ResourceKind};

    fn changed(fp: &Fingerprints, next: &Fingerprints) -> Vec<(ResourceKind, String, bool)> {
        fp.changes(next)
            .into_iter()
            .map(|c| (c.resource.kind, c.resource.id, c.removed))
            .collect()
    }

    #[test]
    fn age_alone_changes_nothing_but_the_quiet_transition_does() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let r = record(p.id, codex(), 0);
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        let now = Clock::at(60_000);
        let mut status = running(id);
        status.last_activity = Some(now.wall - Duration::from_secs(5));
        core.dispatch(AppAction::HostListed(vec![status.clone()]), now);
        let first = Fingerprints::of(&core, now.wall);
        assert!(
            first.len() > 4,
            "projects, spaces, the session, its collections"
        );
        // Ten seconds later with nothing listed again: `quiet_secs`
        // moved on every session view and nothing else did.
        let later = Fingerprints::of(&core, now.wall + Duration::from_secs(10));
        assert_eq!(changed(&first, &later), vec![]);
        // The pane passes the quiet interval: the card's word moves.
        status.last_activity = Some(now.wall - Duration::from_secs(30));
        core.dispatch(AppAction::HostListed(vec![status]), now);
        let quiet = Fingerprints::of(&core, now.wall);
        assert_eq!(
            changed(&later, &quiet),
            vec![(ResourceKind::Session, id.0.to_string(), false)]
        );
    }

    #[test]
    fn the_tickets_move_as_one_collection_when_a_status_changes_them() {
        use crate::ports::dispatch::{DecisionView, Status, TicketView};
        let (mut core, _) = loaded(vec![], vec![]);
        let quiet = Fingerprints::of(&core, Clock::at(1).wall);
        let mut status = Status {
            tickets: vec![TicketView {
                id: "t1".into(),
                project: "Orchard".into(),
                state: "active".into(),
                decisions: vec![DecisionView {
                    id: "d1".into(),
                    ticket: "t1".into(),
                    state: "pending".into(),
                    ..DecisionView::default()
                }],
                ..TicketView::default()
            }],
            ..Status::default()
        };
        core.dispatch(
            AppAction::DispatchStatus(Some(status.clone())),
            Clock::at(2),
        );
        let listed = Fingerprints::of(&core, Clock::at(2).wall);
        assert_eq!(
            changed(&quiet, &listed),
            vec![(ResourceKind::Tickets, String::new(), false)]
        );
        // The same status again, the runner's order aside, is no change.
        core.dispatch(
            AppAction::DispatchStatus(Some(status.clone())),
            Clock::at(3),
        );
        let same = Fingerprints::of(&core, Clock::at(3).wall);
        assert_eq!(changed(&listed, &same), vec![]);
        // A decision answered moves the ticket's standing.
        status.tickets[0].decisions[0].state = "answered".into();
        core.dispatch(AppAction::DispatchStatus(Some(status)), Clock::at(4));
        let answered = Fingerprints::of(&core, Clock::at(4).wall);
        assert_eq!(
            changed(&same, &answered),
            vec![(ResourceKind::Tickets, String::new(), false)]
        );
        assert_eq!(core.ticket_listing().tickets[0].standing, "queued");
        // The runner gone: the listing says so, the tickets stay.
        core.dispatch(AppAction::DispatchStatus(None), Clock::at(5));
        let gone = Fingerprints::of(&core, Clock::at(5).wall);
        assert_eq!(
            changed(&answered, &gone),
            vec![(ResourceKind::Tickets, String::new(), false)]
        );
        assert!(!core.ticket_listing().connected);
        assert_eq!(core.ticket_listing().tickets.len(), 1);
    }

    #[test]
    fn the_ticket_list_keeps_open_decisions_and_fits_by_dropping_old_closed_tickets() {
        use crate::ports::dispatch::{DecisionView, Status, TicketView};
        let (mut core, _) = loaded(vec![], vec![]);
        let decision = |id: &str, state: &str| DecisionView {
            id: id.into(),
            state: state.into(),
            question: "q".repeat(400),
            ..DecisionView::default()
        };
        let ticket =
            |id: &str, state: &str, updated_ms: u64, decisions: Vec<DecisionView>| TicketView {
                id: id.into(),
                project: "Orchard".into(),
                state: state.into(),
                created_ms: updated_ms,
                updated_ms,
                decisions,
                ..TicketView::default()
            };
        let status = Status {
            tickets: vec![
                ticket(
                    "open",
                    "active",
                    1,
                    vec![
                        decision("d1", "acted"),
                        decision("d2", "answered"),
                        decision("d3", "pending"),
                        decision("d4", "cancelling"),
                    ],
                ),
                ticket("old", "closed", 2, vec![decision("d5", "cancelled")]),
                ticket("mid", "closed", 3, vec![decision("d6", "acted")]),
                ticket("new", "closed", 4, vec![]),
            ],
            ..Status::default()
        };
        core.dispatch(AppAction::DispatchStatus(Some(status)), Clock::at(1));

        // The list carries what is still to act on; the ticket read
        // alone keeps the history.
        let mut listing = core.ticket_listing();
        let ids = |l: &crate::core::tickets::TicketListing| -> Vec<String> {
            l.tickets.iter().map(|t| t.id.clone()).collect()
        };
        assert_eq!(ids(&listing), ["open", "old", "mid", "new"]);
        let open: Vec<&str> = listing.tickets[0]
            .decisions
            .iter()
            .map(|d| d.id.as_str())
            .collect();
        assert_eq!(open, ["d3", "d4"]);
        assert!(listing.tickets[1].decisions.is_empty());
        assert_eq!(
            core.ticket_detail("open", &[])
                .unwrap()
                .summary
                .decisions
                .len(),
            4
        );
        assert_eq!(
            core.ticket_detail("old", &[])
                .unwrap()
                .summary
                .decisions
                .len(),
            1
        );

        // Room for all: nothing is left out, and the field is not sent.
        listing.fit(1 << 20);
        assert_eq!(listing.dropped, 0);
        assert!(!serde_json::to_string(&listing).unwrap().contains("dropped"));

        // Too little room: the closed tickets go, the one untouched
        // longest first, until it fits.
        let whole = serde_json::to_vec(&listing).unwrap().len();
        let one = serde_json::to_vec(&listing.tickets[1]).unwrap().len();
        let mut tight = listing.clone();
        tight.fit(whole - one);
        assert_eq!(ids(&tight), ["open", "mid", "new"]);
        assert_eq!(tight.dropped, 1);
        assert!(serde_json::to_vec(&tight).unwrap().len() <= whole);

        // No room at all: every closed ticket goes and the open one stays.
        listing.fit(0);
        assert_eq!(ids(&listing), ["open"]);
        assert_eq!(listing.dropped, 3);
    }

    #[test]
    fn a_removed_session_is_removed_and_its_collection_changed() {
        let (mut core, pid, ids) =
            with_records(&[SessionKind::Shell, SessionKind::Shell], |_| None);
        let before = Fingerprints::of(&core, Clock::at(1).wall);
        core.dispatch(AppAction::RemoveSession(ids[0]), Clock::at(2));
        let after = Fingerprints::of(&core, Clock::at(2).wall);
        let mut moved = changed(&before, &after);
        moved.sort();
        assert_eq!(
            moved,
            vec![
                (ResourceKind::Session, ids[0].0.to_string(), true),
                (ResourceKind::Sessions, pid.0.to_string(), false),
            ]
        );
        assert_eq!(
            changed(&after, &after),
            vec![],
            "a pass with nothing moving"
        );
    }

    #[test]
    fn a_set_rename_and_a_trust_question_move_only_their_resource() {
        let (mut core, _pid, ids) =
            with_records(&[SessionKind::Agent(AgentKind::ClaudeCode)], |s| {
                Some(running(s.id))
            });
        core.dispatch(
            AppAction::NewWorkingSet {
                name: Some("Desk".into()),
                clone_of: None,
                with: None,
                columns: 4,
            },
            Clock::at(1),
        );
        let set = core
            .set_views(SpaceId::GLOBAL)
            .into_iter()
            .chain(
                core.space_views()
                    .iter()
                    .filter_map(|s| Uuid::parse_str(&s.id).ok())
                    .flat_map(|s| core.set_views(SpaceId(s))),
            )
            .find(|s| s.name == "Desk")
            .expect("the set");
        let before = Fingerprints::of(&core, Clock::at(2).wall);
        core.dispatch(
            AppAction::RenameWorkingSet {
                set: SetId(Uuid::parse_str(&set.id).unwrap()),
                name: "Bench".into(),
            },
            Clock::at(3),
        );
        let renamed = Fingerprints::of(&core, Clock::at(3).wall);
        assert_eq!(
            changed(&before, &renamed),
            vec![(ResourceKind::Set, set.id.clone(), false)]
        );
        core.dispatch(
            AppAction::PromptSeen {
                id: ids[0],
                seen: true,
            },
            Clock::at(4),
        );
        let asked = Fingerprints::of(&core, Clock::at(4).wall);
        let moved = changed(&renamed, &asked);
        assert!(
            moved.contains(&(ResourceKind::Session, ids[0].0.to_string(), false)),
            "{moved:?}"
        );
        assert!(
            moved.contains(&(ResourceKind::Waiting, String::new(), false)),
            "the trust question waits on the owner: {moved:?}"
        );
    }
}

mod changelog {
    use crate::core::AppCore;
    use crate::core::action::{AppAction, Clock};
    use crate::core::changelog::{
        BUILT_IN, NotesTag, parse_changelog, parse_notes, sections_up_to,
    };
    use crate::ports::updates::Release;

    /// The shape of a published body: the section's groups, then the
    /// footer `scripts/release.sh` writes.
    const BODY: &str = "### Fixed\n\n- A paired device no longer sees secret values.\n- The remote port caps a frame at 16 KiB.\n\n\nBuilt from 2390ee2. Install by hand on a Mac that has tmux and Ghostty:\n\n```sh\ngh release download v0.7.3\n```\n\nA running Switchboard offers this release from its Settings menu. SHA-256 of the zip: `f7fb`";

    #[test]
    fn the_newest_released_section_is_the_running_version() {
        let sections = parse_changelog(BUILT_IN);
        let released: Vec<_> = sections.iter().filter(|s| s.date.is_some()).collect();
        assert_eq!(
            released[0].version,
            env!("CARGO_PKG_VERSION"),
            "a release folds its section before the version is bumped"
        );
    }

    #[test]
    fn the_view_tags_a_found_release_and_the_running_version() {
        let mut core = AppCore::new();
        core.set_version("0.7.2");
        let view = core.whats_new();
        assert_eq!(view[0].version, "0.7.2");
        assert_eq!(view[0].tag, Some(NotesTag::Running));
        assert!(view[1..].iter().all(|s| s.tag.is_none()));

        let release = Release {
            version: "9.0.0".into(),
            notes: BODY.into(),
            asset_url: "https://x/Switchboard.zip".into(),
            asset_name: "Switchboard.zip".into(),
            digest_url: None,
            published_at: Some("2099-01-02T03:04:05Z".into()),
        };
        core.dispatch(AppAction::UpdateChecked(Ok(Some(release))), Clock::at(0));
        let view = core.whats_new();
        assert_eq!(view[0].version, "9.0.0");
        assert_eq!(view[0].date.as_deref(), Some("2099-01-02"));
        assert_eq!(view[0].tag, Some(NotesTag::NotInstalled));
        assert_eq!(view[0].groups[0].title, "Fixed");
        assert_eq!(view[1].tag, Some(NotesTag::Running));
    }

    #[test]
    fn an_empty_unreleased_section_parses_without_a_date_and_wrapped_entries_join() {
        let text = "# Changelog\n\nPreamble.\n\n## [Unreleased]\n\n## [0.2.0] - 2026-01-02\n\n### Added\n\n- One\n  wrapped.\n- Two.\n\n### Fixed\n\n- Three.\n";
        let sections = parse_changelog(text);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].version, "Unreleased");
        assert_eq!(sections[0].date, None);
        assert!(sections[0].groups.is_empty());
        assert_eq!(sections[1].date.as_deref(), Some("2026-01-02"));
        assert_eq!(sections[1].groups[0].items, ["One wrapped.", "Two."]);
        assert_eq!(sections[1].groups[1].title, "Fixed");
    }

    #[test]
    fn a_found_release_keeps_its_groups_and_drops_the_footer() {
        let groups = parse_notes(BODY);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].title, "Fixed");
        assert_eq!(groups[0].items.len(), 2);
        let all = format!("{groups:?}");
        assert!(!all.contains("Built from") && !all.contains("gh release"));

        let plain = parse_notes("Thanks for waiting.\nBuilt from abc.");
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].title, "");
        assert_eq!(plain[0].items, ["Thanks for waiting."]);
        assert!(parse_notes("").is_empty());
    }

    #[test]
    fn sections_newer_than_the_running_version_and_unreleased_are_hidden() {
        let sections = parse_changelog(
            "## [Unreleased]\n### Added\n- Soon.\n## [0.3.0] - 2026-02-01\n### Added\n- New.\n## [0.2.0] - 2026-01-01\n### Added\n- Old.\n",
        );
        let shown: Vec<_> = sections_up_to(&sections, "0.2.0")
            .iter()
            .map(|s| s.version.as_str())
            .collect();
        assert_eq!(shown, ["0.2.0"]);

        let mut core = AppCore::new();
        core.set_version("0.7.2");
        let versions: Vec<_> = core.changelog().iter().map(|s| s.version.clone()).collect();
        assert_eq!(versions.first().map(String::as_str), Some("0.7.2"));
        assert!(!versions.contains(&"0.7.3".to_owned()));
    }
}

mod updates {
    use super::*;
    use crate::core::model::UpdateCheckRecord;
    use crate::core::updates::{
        UPDATE_CHECK_INTERVAL, UPDATE_FIRST_CHECK, UPDATE_JITTER_MAX, UPDATE_RETRY, UpdateState,
        is_newer, update_jitter,
    };
    use crate::ports::updates::{CheckOutcome, Release};

    fn release(version: &str) -> Release {
        Release {
            version: version.into(),
            notes: "notes".into(),
            asset_url: "https://x/Switchboard.zip".into(),
            asset_name: "Switchboard.zip".into(),
            digest_url: Some("https://x/Switchboard.zip.sha256".into()),
            published_at: None,
        }
    }

    fn core() -> AppCore {
        let mut core = AppCore::new();
        core.set_version("0.2.0");
        core
    }

    fn ms(d: Duration) -> u64 {
        u64::try_from(d.as_millis()).unwrap()
    }

    /// The wall second `Clock::at(at)` reads.
    fn wall(at: u64) -> u64 {
        1_700_000_000 + at / 1000
    }

    /// The first `Clock::at` whose wall time is the second `secs`.
    fn at_wall(secs: u64) -> u64 {
        (secs - 1_700_000_000) * 1000
    }

    /// When the scheduled check is next due after an answer at `at`.
    fn due_after(at: u64) -> u64 {
        let checked = wall(at);
        at_wall(checked + UPDATE_CHECK_INTERVAL.as_secs() + update_jitter(checked).as_secs())
    }

    fn answer(release: Option<Release>, etag: Option<&str>) -> AppAction {
        AppAction::UpdateAnswered(CheckOutcome::Answer {
            release,
            etag: etag.map(str::to_owned),
        })
    }

    /// A core loaded from a `settings.json` holding this record.
    fn loaded_with(record: UpdateCheckRecord) -> AppCore {
        let mut core = core();
        core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                settings: Settings {
                    update_check: record,
                    ..Settings::default()
                },
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        core
    }

    fn checks(effects: &[Effect]) -> bool {
        effects.contains(&Effect::CheckForUpdate)
    }

    #[test]
    fn only_a_parsed_higher_version_without_a_prerelease_is_newer() {
        assert!(is_newer("0.2.1", "0.2.0"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        assert!(
            !is_newer("0.3.0-rc1", "0.2.0"),
            "a pre-release is never offered"
        );
        assert!(!is_newer("0.1.0-20261014-1d8f4e8", "0.1.0"));
        assert!(
            !is_newer("latest", "0.2.0"),
            "a malformed tag pulls nothing"
        );
        assert!(!is_newer("0.3.0", "junk"));
    }

    #[test]
    fn the_tick_checks_once_the_app_has_settled_and_then_daily() {
        let mut core = core();
        let first = ms(UPDATE_FIRST_CHECK);
        let e = core.dispatch(AppAction::Tick, Clock::at(first - 1));
        assert!(!checks(&e));
        let e = core.dispatch(AppAction::Tick, Clock::at(first));
        assert!(checks(&e));
        assert_eq!(
            *core.update(),
            UpdateState::Idle,
            "a scheduled check shows nothing"
        );
        let e = core.dispatch(AppAction::Tick, Clock::at(first + 1));
        assert!(!checks(&e), "one check at a time");
        let e = core.dispatch(AppAction::CheckForUpdate, Clock::at(first + 1));
        assert!(!checks(&e), "not even a click during a scheduled one");

        core.dispatch(answer(None, None), Clock::at(first + 2));
        assert_eq!(*core.update(), UpdateState::UpToDate);
        let again = due_after(first + 2);
        let e = core.dispatch(AppAction::Tick, Clock::at(again - 1));
        assert!(!checks(&e));
        let e = core.dispatch(AppAction::Tick, Clock::at(again));
        assert!(checks(&e));
        core.dispatch(answer(None, None), Clock::at(again + 1));

        let e = core.dispatch(AppAction::CheckForUpdate, Clock::at(again + 2));
        assert!(checks(&e));
        assert_eq!(*core.update(), UpdateState::Checking, "a click shows it");
    }

    #[test]
    fn with_the_setting_off_no_tick_checks_but_the_manual_check_still_does() {
        let mut core = core();
        assert!(core.settings().check_for_updates, "on by default");
        let e = core.dispatch(AppAction::SetCheckForUpdates(false), Clock::at(0));
        assert!(
            e.iter()
                .any(|e| matches!(e, Effect::SaveSettings(s) if !s.check_for_updates))
        );
        let first = ms(UPDATE_FIRST_CHECK);
        let period = ms(UPDATE_CHECK_INTERVAL + UPDATE_JITTER_MAX);
        for at in [first, first + period] {
            let e = core.dispatch(AppAction::Tick, Clock::at(at));
            assert!(!checks(&e), "at {at}");
        }
        assert_eq!(*core.update(), UpdateState::Idle);

        let manual = first + period + 10;
        let e = core.dispatch(AppAction::CheckForUpdate, Clock::at(manual));
        assert!(checks(&e));
        core.dispatch(answer(Some(release("0.3.0")), None), Clock::at(manual + 1));
        assert_eq!(*core.update(), UpdateState::Available(release("0.3.0")));
    }

    #[test]
    fn turning_the_setting_on_resumes_the_schedule_from_the_last_check() {
        let mut core = core();
        core.dispatch(AppAction::SetCheckForUpdates(false), Clock::at(0));
        let first = ms(UPDATE_FIRST_CHECK);
        core.dispatch(AppAction::Tick, Clock::at(first));
        let e = core.dispatch(AppAction::SetCheckForUpdates(true), Clock::at(first + 5));
        assert!(
            e.iter()
                .any(|e| matches!(e, Effect::SaveSettings(s) if s.check_for_updates))
        );
        let e = core.dispatch(AppAction::Tick, Clock::at(first + 6));
        assert!(checks(&e), "never answered, so one is due at once");
        core.dispatch(answer(None, None), Clock::at(first + 7));
        let next = due_after(first + 7);
        let e = core.dispatch(AppAction::Tick, Clock::at(next - 1));
        assert!(!checks(&e));
        let e = core.dispatch(AppAction::Tick, Clock::at(next));
        assert!(checks(&e));
    }

    #[test]
    fn a_click_during_a_scheduled_check_takes_it_over() {
        let mut core = core();
        core.dispatch(AppAction::Tick, Clock::at(ms(UPDATE_FIRST_CHECK)));
        assert_eq!(*core.update(), UpdateState::Idle);
        let e = core.dispatch(AppAction::CheckForUpdate, Clock::at(40_000));
        assert_eq!(*core.update(), UpdateState::Checking);
        assert!(!e.iter().any(|e| matches!(e, Effect::CheckForUpdate)));
        core.dispatch(
            AppAction::UpdateChecked(Err("offline".into())),
            Clock::at(41_000),
        );
        assert!(matches!(core.update(), UpdateState::Failed { .. }));
    }

    #[test]
    fn a_newer_release_is_offered_once_and_the_rest_leave_the_app_up_to_date() {
        let mut core = core();
        core.dispatch(AppAction::CheckForUpdate, Clock::at(1));
        core.dispatch(
            AppAction::UpdateChecked(Ok(Some(release("0.2.0")))),
            Clock::at(2),
        );
        assert_eq!(*core.update(), UpdateState::UpToDate);
        core.dispatch(AppAction::CheckForUpdate, Clock::at(3));
        core.dispatch(
            AppAction::UpdateChecked(Err("offline".into())),
            Clock::at(4),
        );
        assert_eq!(
            *core.update(),
            UpdateState::Failed {
                reason: "offline".into(),
                release: None
            }
        );
        assert!(core.notices().is_empty(), "a failed check is quiet");

        core.dispatch(AppAction::CheckForUpdate, Clock::at(5));
        core.dispatch(
            AppAction::UpdateChecked(Ok(Some(release("0.3.0")))),
            Clock::at(6),
        );
        assert_eq!(*core.update(), UpdateState::Available(release("0.3.0")));
        assert_eq!(core.notices().len(), 1);
        assert!(core.notices()[0].text.contains("0.3.0"));
        assert!(!core.notices()[0].is_error);

        // The next check finds the same release: nothing new to say.
        core.dispatch(AppAction::CheckForUpdate, Clock::at(7));
        core.dispatch(
            AppAction::UpdateChecked(Ok(Some(release("0.3.0")))),
            Clock::at(8),
        );
        assert_eq!(*core.update(), UpdateState::Available(release("0.3.0")));
        assert_eq!(core.notices().len(), 1);
    }

    #[test]
    fn the_download_and_the_install_are_two_clicks_and_a_failure_keeps_the_release() {
        let mut core = core();
        core.dispatch(AppAction::CheckForUpdate, Clock::at(1));
        core.dispatch(
            AppAction::UpdateChecked(Ok(Some(release("0.3.0")))),
            Clock::at(2),
        );
        let e = core.dispatch(AppAction::DownloadUpdate, Clock::at(3));
        assert!(e.contains(&Effect::DownloadUpdate(release("0.3.0"))));
        assert_eq!(*core.update(), UpdateState::Downloading(release("0.3.0")));
        let e = core.dispatch(AppAction::Tick, Clock::at(3 + ms(UPDATE_CHECK_INTERVAL)));
        assert!(
            !e.contains(&Effect::CheckForUpdate),
            "no check under a download"
        );

        core.dispatch(
            AppAction::UpdateDownloaded(Err("checksum".into())),
            Clock::at(4),
        );
        assert_eq!(
            *core.update(),
            UpdateState::Failed {
                reason: "checksum".into(),
                release: Some(release("0.3.0"))
            }
        );
        assert!(core.notices().last().unwrap().is_error);
        let e = core.dispatch(AppAction::DownloadUpdate, Clock::at(5));
        assert!(
            e.contains(&Effect::DownloadUpdate(release("0.3.0"))),
            "tried again"
        );

        let staged = PathBuf::from("/tmp/staged/Switchboard.app");
        core.dispatch(
            AppAction::UpdateDownloaded(Ok(staged.clone())),
            Clock::at(6),
        );
        assert_eq!(
            *core.update(),
            UpdateState::Ready {
                release: release("0.3.0"),
                staged: staged.clone()
            }
        );
        assert!(
            !core
                .dispatch(AppAction::Tick, Clock::at(6 + ms(UPDATE_CHECK_INTERVAL)))
                .contains(&Effect::CheckForUpdate),
            "a ready update is not checked over"
        );
        let e = core.dispatch(AppAction::InstallUpdate, Clock::at(7));
        assert!(e.contains(&Effect::InstallUpdate(staged)));
        core.dispatch(
            AppAction::UpdateInstallFailed("read-only".into()),
            Clock::at(8),
        );
        assert!(matches!(
            core.update(),
            UpdateState::Failed { release: Some(r), .. } if r.version == "0.3.0"
        ));
        assert!(core.notices().last().unwrap().text.contains("read-only"));
    }

    #[test]
    fn the_period_is_kept_on_disk_and_every_launch_still_waits_to_settle() {
        let first = ms(UPDATE_FIRST_CHECK);
        let checked = wall(0);
        let core_at = |checked_at| {
            loaded_with(UpdateCheckRecord {
                checked_at,
                ..UpdateCheckRecord::default()
            })
        };

        let mut core = core_at(Some(checked));
        assert!(!checks(&core.dispatch(AppAction::Tick, Clock::at(first))));
        let due = due_after(0);
        assert!(!checks(&core.dispatch(AppAction::Tick, Clock::at(due - 1))));
        assert!(checks(&core.dispatch(AppAction::Tick, Clock::at(due))));

        let mut core = core_at(None);
        assert!(!checks(
            &core.dispatch(AppAction::Tick, Clock::at(first - 1))
        ));
        assert!(
            checks(&core.dispatch(AppAction::Tick, Clock::at(first))),
            "never checked"
        );

        let mut core = core_at(Some(wall(first) + 3600));
        assert!(
            checks(&core.dispatch(AppAction::Tick, Clock::at(first))),
            "a check in the future means the clock was set back"
        );
    }

    #[test]
    fn the_jitter_is_fixed_by_the_answer_and_at_most_half_an_hour() {
        let mut spread = std::collections::HashSet::new();
        for at in (1_700_000_000..1_700_000_000 + 500).step_by(7) {
            let j = update_jitter(at);
            assert_eq!(j, update_jitter(at), "the same answer, the same jitter");
            assert!(j <= UPDATE_JITTER_MAX, "{j:?}");
            spread.insert(j);
        }
        assert!(spread.len() > 50, "answers at different seconds spread out");
    }

    #[test]
    fn a_scheduled_failure_is_quiet_and_keeps_the_offer() {
        for failure in [
            CheckOutcome::NoAnswer("offline".into()),
            CheckOutcome::Http {
                status: 403,
                detail: "rate limited".into(),
            },
        ] {
            let mut core = core();
            core.dispatch(AppAction::CheckForUpdate, Clock::at(1));
            core.dispatch(answer(Some(release("0.3.0")), None), Clock::at(2));
            let day = due_after(2);
            assert!(checks(&core.dispatch(AppAction::Tick, Clock::at(day))));
            let notices = core.notices().len();
            let e = core.dispatch(AppAction::UpdateAnswered(failure.clone()), Clock::at(day));
            assert!(
                e.iter().all(|e| matches!(e, Effect::SaveSettings(_))),
                "{e:?}"
            );
            assert_eq!(*core.update(), UpdateState::Available(release("0.3.0")));
            assert_eq!(core.notices().len(), notices, "{failure:?}");
        }
    }

    #[test]
    fn no_answer_is_retried_in_an_hour_and_an_error_waits_the_period() {
        let start = ms(UPDATE_FIRST_CHECK);
        let retry = ms(UPDATE_RETRY);

        let mut core = core();
        assert!(checks(&core.dispatch(AppAction::Tick, Clock::at(start))));
        core.dispatch(
            AppAction::UpdateAnswered(CheckOutcome::NoAnswer("offline".into())),
            Clock::at(start),
        );
        assert_eq!(*core.update(), UpdateState::Idle);
        assert!(!checks(
            &core.dispatch(AppAction::Tick, Clock::at(start + retry - 1000))
        ));
        assert!(checks(
            &core.dispatch(AppAction::Tick, Clock::at(start + retry))
        ));

        let mut core = self::core();
        assert!(checks(&core.dispatch(AppAction::Tick, Clock::at(start))));
        let e = core.dispatch(
            AppAction::UpdateAnswered(CheckOutcome::Http {
                status: 503,
                detail: "unavailable".into(),
            }),
            Clock::at(start),
        );
        assert!(
            e.iter()
                .any(|e| matches!(e, Effect::SaveSettings(s) if s.update_check.checked_at == Some(wall(start)))),
            "an answer, even an error, moves the period"
        );
        assert!(!checks(
            &core.dispatch(AppAction::Tick, Clock::at(start + retry))
        ));
        let due = due_after(start);
        assert!(!checks(&core.dispatch(AppAction::Tick, Clock::at(due - 1))));
        assert!(checks(&core.dispatch(AppAction::Tick, Clock::at(due))));
    }

    #[test]
    fn a_manual_failure_shows_its_reason_and_keeps_the_offer() {
        let mut core = core();
        core.dispatch(AppAction::CheckForUpdate, Clock::at(1));
        core.dispatch(answer(Some(release("0.3.0")), None), Clock::at(2));
        let e = core.dispatch(AppAction::CheckForUpdate, Clock::at(3));
        assert!(checks(&e));
        core.dispatch(
            AppAction::UpdateAnswered(CheckOutcome::Http {
                status: 429,
                detail: "slow down".into(),
            }),
            Clock::at(4),
        );
        assert!(matches!(
            core.update(),
            UpdateState::Failed { reason, release: Some(r) }
                if reason.contains("429") && reason.contains("slow down") && r.version == "0.3.0"
        ));
        let e = core.dispatch(AppAction::DownloadUpdate, Clock::at(5));
        assert!(e.contains(&Effect::DownloadUpdate(release("0.3.0"))));

        let mut core = self::core();
        core.dispatch(AppAction::CheckForUpdate, Clock::at(1));
        core.dispatch(
            AppAction::UpdateAnswered(CheckOutcome::NoAnswer("offline".into())),
            Clock::at(2),
        );
        assert_eq!(
            *core.update(),
            UpdateState::Failed {
                reason: "offline".into(),
                release: None
            }
        );
    }

    #[test]
    fn a_304_judges_the_release_kept_with_the_etag() {
        let kept = |version: &str| UpdateCheckRecord {
            checked_at: Some(wall(0)),
            etag: Some("\"abc\"".into()),
            release: Some(release(version)),
        };
        let not_modified = AppAction::UpdateAnswered(CheckOutcome::NotModified);

        let mut core = loaded_with(kept("0.3.0"));
        let notices = core.notices().len();
        core.dispatch(AppAction::CheckForUpdate, Clock::at(1));
        let e = core.dispatch(not_modified.clone(), Clock::at(5000));
        assert_eq!(*core.update(), UpdateState::Available(release("0.3.0")));
        assert_eq!(core.notices().len(), notices, "already offered");
        assert!(e.iter().any(|e| matches!(
            e,
            Effect::SaveSettings(s) if s.update_check.checked_at == Some(wall(5000))
                && s.update_check.etag.is_some()
        )));

        let mut core = loaded_with(kept("0.2.0"));
        core.dispatch(AppAction::CheckForUpdate, Clock::at(1));
        core.dispatch(not_modified.clone(), Clock::at(2));
        assert_eq!(*core.update(), UpdateState::UpToDate);

        let mut core = loaded_with(UpdateCheckRecord {
            release: None,
            ..kept("0.3.0")
        });
        core.dispatch(AppAction::CheckForUpdate, Clock::at(1));
        core.dispatch(not_modified, Clock::at(2));
        assert_eq!(core.settings().update_check.etag, None);
        assert_eq!(core.settings().update_check.checked_at, Some(wall(0)));
        assert!(matches!(core.update(), UpdateState::Failed { .. }));
    }

    #[test]
    fn the_etag_is_kept_only_with_its_release() {
        let mut core = core();
        let e = core.dispatch(answer(Some(release("0.3.0")), Some("\"v1\"")), Clock::at(1));
        let saved = |e: &[Effect]| {
            e.iter()
                .find_map(|e| match e {
                    Effect::SaveSettings(s) => Some(s.update_check.clone()),
                    _ => None,
                })
                .expect("saved")
        };
        let record = saved(&e);
        assert_eq!(record.etag.as_deref(), Some("\"v1\""));
        assert_eq!(record.release, Some(release("0.3.0")));

        for (found, etag) in [
            (Some(release("0.3.1")), None),
            (None, Some("\"v2\"")),
            (None, None),
        ] {
            let mut core = self::core();
            core.dispatch(answer(Some(release("0.3.0")), Some("\"v1\"")), Clock::at(1));
            let e = core.dispatch(answer(found, etag), Clock::at(2000));
            let record = saved(&e);
            assert_eq!((record.etag, record.release), (None, None));
            assert_eq!(record.checked_at, Some(wall(2000)));
        }

        let mut core = self::core();
        core.dispatch(
            AppAction::StoreLoaded(Err(StoreError::Locked)),
            Clock::at(0),
        );
        let e = core.dispatch(answer(Some(release("0.3.0")), Some("\"v1\"")), Clock::at(1));
        assert!(!e.iter().any(|e| matches!(e, Effect::SaveSettings(_))));
        assert_eq!(core.settings().update_check.etag.as_deref(), Some("\"v1\""));
    }

    #[test]
    fn a_relaunch_offers_the_kept_release_again_without_a_notice() {
        let record = |version: &str| UpdateCheckRecord {
            checked_at: Some(wall(0)),
            etag: Some("\"abc\"".into()),
            release: Some(release(version)),
        };
        let core = loaded_with(record("0.3.0"));
        assert_eq!(*core.update(), UpdateState::Available(release("0.3.0")));
        assert!(core.notices().is_empty());
        let core = loaded_with(record("0.2.0"));
        assert_eq!(*core.update(), UpdateState::Idle);
    }
}

mod tickets {
    //! The port's view of a ticket's files and events.

    use super::*;
    use crate::core::tickets::file_key;
    use crate::ports::dispatch::{AttemptView, ChecksView, EvidenceView, Status, TicketView};

    fn status() -> Status {
        Status {
            tickets: vec![TicketView {
                id: "t1".into(),
                project: "Orchard".into(),
                state: "active".into(),
                attempts: vec![AttemptView {
                    stage: "try".into(),
                    n: 2,
                    artifacts: vec![
                        ("notes".into(), "/d/t1/try/2/joined/notes.md".into()),
                        ("token".into(), "/d/t1/try/2/joined/token".into()),
                    ],
                    secret: vec!["token".into()],
                    checks: Some(ChecksView {
                        head: "abc".into(),
                        exit: Some(1),
                        log: "/d/t1/try/2/joined/checks.log".into(),
                        env: false,
                    }),
                    evidence: vec![
                        EvidenceView {
                            path: "/d/t1/try/2/joined/evidence/Shot.PNG".into(),
                            rel: "Shot.PNG".into(),
                            bytes: 9,
                            modified_ms: 5,
                        },
                        EvidenceView {
                            path: "/d/t1/try/2/joined/evidence/run.command".into(),
                            rel: "run.command".into(),
                            bytes: 9,
                            modified_ms: 5,
                        },
                    ],
                    ..AttemptView::default()
                }],
                ..TicketView::default()
            }],
            ..Status::default()
        }
    }

    #[test]
    fn a_file_is_found_by_the_key_that_stands_for_its_path() {
        let (mut core, _) = loaded(vec![], vec![]);
        core.dispatch(AppAction::DispatchStatus(Some(status())), Clock::at(2));
        let detail = core.ticket_detail("t1", &[]).unwrap();
        let files = &detail.attempts[0].files;
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            ["notes", "token", "checks", "Shot.PNG", "run.command"]
        );
        let kinds: Vec<&str> = files.iter().map(|f| f.kind.as_str()).collect();
        assert_eq!(
            kinds,
            ["artifact", "secret", "checks", "evidence", "evidence"]
        );
        // Text artifacts and the log read inline; a secret never; the
        // picture is an image whatever its case; a script is neither.
        let inline: Vec<bool> = files.iter().map(|f| f.inline).collect();
        assert_eq!(inline, [true, false, true, false, false]);
        let image: Vec<bool> = files.iter().map(|f| f.image).collect();
        assert_eq!(image, [false, false, false, true, false]);
        assert_eq!(files[3].bytes, Some(9));
        assert_eq!(detail.attempts[0].checks.as_ref().unwrap().exit, Some(1));

        let key = file_key(std::path::Path::new("/d/t1/try/2/joined/notes.md"));
        assert_eq!(
            files[0].key, key,
            "the key is the path's, so a device may hold it"
        );
        let (found, path) = core.ticket_file("t1", &key, &[]).unwrap();
        assert_eq!(found.name, "notes");
        assert_eq!(
            path,
            std::path::PathBuf::from("/d/t1/try/2/joined/notes.md")
        );
        assert!(core.ticket_file("t1", "nope", &[]).is_none());
        assert!(core.ticket_file("t2", &key, &[]).is_none());
    }

    #[test]
    fn the_checks_log_listed_as_an_artifact_too_is_listed_once_by_its_name() {
        let (mut core, _) = loaded(vec![], vec![]);
        let mut status = status();
        let a = &mut status.tickets[0].attempts[0];
        a.artifacts
            .push(("r1/checks".into(), "/d/t1/try/2/joined/checks.log".into()));
        core.dispatch(AppAction::DispatchStatus(Some(status)), Clock::at(2));
        let detail = core.ticket_detail("t1", &[]).unwrap();
        let files = &detail.attempts[0].files;
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            ["notes", "token", "r1/checks", "Shot.PNG", "run.command"]
        );
        assert_eq!(files[2].kind, "checks");
    }

    #[test]
    fn an_attempt_ran_with_env_when_its_checks_did_or_its_session_holds_sets() {
        let p = project("p");
        let pid = p.id;
        let mut w = Workspace::new(p);
        for i in 0..3 {
            w.sessions.push(record(pid, agent(), i));
        }
        w.sessions[2].env_sets = vec!["deploy".into()];
        let ids: Vec<RecordId> = w.sessions.iter().map(|s| s.id).collect();
        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                workspaces: vec![w],
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        let mut status = status();
        let gone = RecordId(uuid::Uuid::new_v4());
        let attempt = |n: u32, session: Option<String>, env: bool| AttemptView {
            stage: "try".into(),
            n,
            session,
            checks: Some(ChecksView {
                env,
                ..ChecksView::default()
            }),
            ..AttemptView::default()
        };
        status.tickets[0].attempts = vec![
            attempt(1, Some(ids[1].0.to_string()), true),
            attempt(2, Some(ids[1].0.to_string()), false),
            attempt(3, Some("not a record".into()), false),
            attempt(4, Some(gone.0.to_string()), false),
        ];
        status.tickets.push(TicketView {
            id: "t2".into(),
            attempts: vec![attempt(1, Some(ids[2].0.to_string()), false)],
            ..TicketView::default()
        });
        core.dispatch(AppAction::DispatchStatus(Some(status)), Clock::at(2));
        assert!(core.attempt_ran_with_env("t1", "try", 1));
        assert!(!core.attempt_ran_with_env("t1", "try", 2));
        assert!(!core.attempt_ran_with_env("t1", "try", 9));
        assert!(core.attempt_ran_with_env("t2", "try", 1));
        assert!(!core.attempt_ran_with_env("t1", "try", 3));
        assert!(!core.attempt_ran_with_env("t1", "try", 4));
    }

    #[test]
    fn events_read_as_the_cache_holds_them() {
        use crate::ports::dispatch::{Body, EventView, EventsView, Reply};
        let (mut core, _) = loaded(vec![], vec![]);
        core.dispatch(AppAction::DispatchStatus(Some(status())), Clock::at(2));
        let none = core.ticket_events("t1");
        assert!(none.events.is_empty() && none.last == 0 && !none.unavailable);
        core.dispatch(
            AppAction::DispatchReplied {
                body: Body::Events {
                    ticket: "t1".into(),
                    since: 0,
                },
                result: Ok(Reply::Events(EventsView {
                    events: vec![EventView {
                        seq: 7,
                        at_ms: 3,
                        stage: "try".into(),
                        kind: "attempt-started".into(),
                        text: "joined #2 agent".into(),
                        attempt: Some(("try".into(), 2)),
                        ..EventView::default()
                    }],
                    last: 7,
                    withdrawn: vec![],
                })),
            },
            Clock::at(3),
        );
        let read = core.ticket_events("t1");
        assert_eq!(read.last, 7);
        assert_eq!(read.events[0].attempt.as_deref(), Some("try/2"));
        assert_eq!(read.events[0].text, "joined #2 agent");
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn plan_rounds_finds_feedback_and_response_past_a_gap_and_a_response_alone() {
        use crate::core::tickets::plan_rounds;
        let subject = std::path::Path::new("/d/t1/review/1/repo/plan.md");
        let found = plan_rounds(
            "review",
            1,
            subject,
            &names(&[
                "plan.md",
                "plan.feedback-1.md",
                "plan.response-1.md",
                "plan.feedback-3.md",
                "plan.response-4.md",
                "plan.feedback-x.md",
                "other.feedback-2.md",
                "plan.feedback-2.md.tmp",
            ]),
        );
        let rounds: Vec<(u32, bool, bool)> = found
            .iter()
            .map(|r| (r.n, r.feedback.is_some(), r.response.is_some()))
            .collect();
        assert_eq!(
            rounds,
            [(1, true, true), (3, true, false), (4, false, true)]
        );
        assert_eq!(
            found[0].feedback.as_deref(),
            Some(std::path::Path::new(
                "/d/t1/review/1/repo/plan.feedback-1.md"
            ))
        );
        assert!(found.iter().all(|r| r.stage == "review" && r.attempt == 1));
    }

    fn reviews() -> Status {
        let review = |stage: &str, n: u32, state: &str, copy: &str| AttemptView {
            stage: stage.into(),
            n,
            kind: "workflow".into(),
            state: state.into(),
            artifacts: vec![("plan".into(), copy.into())],
            ..AttemptView::default()
        };
        let mut status = status();
        status.tickets[0].attempts = vec![
            review("review", 1, "complete", "/d/t1/review/1/repo/plan.md"),
            review("review", 2, "running", "/d/t1/review/2/repo/plan.md"),
            review("review", 2, "running", "/d/t1/review/2/web/plan.md"),
            AttemptView {
                secret: vec!["plan".into()],
                ..review("review", 3, "complete", "/d/t1/review/3/repo/plan.md")
            },
        ];
        // Two lanes share a number; tell them apart by the artifact.
        status.tickets[0].attempts[2].n = 4;
        status
    }

    #[test]
    fn plan_review_rounds_are_listed_for_open_and_finished_reviews_and_each_lane() {
        use crate::core::tickets::{PlanRound, plan_rounds};
        let (mut core, _) = loaded(vec![], vec![]);
        core.dispatch(AppAction::DispatchStatus(Some(reviews())), Clock::at(2));
        let subjects = core.plan_review_subjects("t1");
        // The secret copy is never looked beside.
        assert_eq!(
            subjects
                .iter()
                .map(|(s, n, _)| (s.as_str(), *n))
                .collect::<Vec<_>>(),
            [("review", 1), ("review", 2), ("review", 4)]
        );
        let rounds: Vec<PlanRound> = subjects
            .iter()
            .flat_map(|(stage, n, subject)| {
                plan_rounds(
                    stage,
                    *n,
                    subject,
                    &names(&["plan.feedback-1.md", "plan.response-1.md"]),
                )
            })
            .collect();
        let detail = core.ticket_detail("t1", &rounds).unwrap();
        for a in &detail.attempts[..3] {
            let listed: Vec<(&str, &str)> = a
                .files
                .iter()
                .map(|f| (f.name.as_str(), f.kind.as_str()))
                .collect();
            assert_eq!(
                listed,
                [
                    ("plan", "artifact"),
                    ("round 1 findings", "findings"),
                    ("round 1 response", "response"),
                ],
                "attempt {}/{}",
                a.stage,
                a.n
            );
            assert!(a.files.iter().all(|f| f.inline));
            assert!(a.rounds.is_empty(), "rounds stay code review only");
        }
        assert_eq!(detail.attempts[3].files.len(), 1);

        let lane = std::path::Path::new("/d/t1/review/2/web/plan.response-1.md");
        let (file, path) = core.ticket_file("t1", &file_key(lane), &rounds).unwrap();
        assert_eq!((file.name.as_str(), file.n), ("round 1 response", 4));
        assert_eq!(path, lane);
        assert!(core.ticket_file("t1", &file_key(lane), &[]).is_none());
    }

    #[test]
    fn events_fit_drops_the_oldest_and_counts_them() {
        use crate::core::tickets::{TicketEvent, TicketEvents};
        let event = |seq: u64| TicketEvent {
            seq,
            at_ms: seq,
            stage: "try".into(),
            kind: "note".into(),
            text: "x".repeat(100),
            attempt: None,
            decision: None,
            head: None,
            url: None,
        };
        let mut events = TicketEvents {
            events: (1..=10).map(event).collect(),
            last: 10,
            unavailable: false,
            dropped: 0,
        };
        let whole = serde_json::to_vec(&events).unwrap().len();
        events.fit(whole);
        assert_eq!((events.events.len(), events.dropped), (10, 0));
        assert!(!serde_json::to_string(&events).unwrap().contains("dropped"));
        events.fit(whole / 2);
        assert!(events.dropped > 0);
        assert_eq!(events.events.len() + events.dropped, 10);
        assert_eq!(events.events.last().unwrap().seq, 10, "the newest stay");
        assert_eq!(events.events[0].seq, 1 + events.dropped as u64);
        assert!(serde_json::to_vec(&events.events).unwrap().len() <= whole / 2);
    }
}

mod window_fit {
    use super::super::window_fit::{
        Area, Display, MAX_SURFACE_PIXELS, TITLE_BAR, first_launch, fit, sized,
    };
    use super::WindowFrame;

    fn frame(x: i32, y: i32, w: i32, h: i32, monitor: &str) -> WindowFrame {
        WindowFrame {
            x,
            y,
            w,
            h,
            monitor: monitor.into(),
        }
    }

    fn display(name: &str, x: i32, y: i32, w: i32, h: i32, scale: f64) -> Display {
        let frame = Area { x, y, w, h };
        Display {
            name: name.into(),
            frame,
            // A menu bar on top and a Dock below.
            visible: Area {
                x,
                y: y + 25,
                w,
                h: h - 25 - 80,
            },
            scale,
        }
    }

    #[test]
    fn sized_takes_the_title_bar_off_the_outer_size() {
        let laptop = display("Built-in", 0, 0, 1512, 1100, 2.0);
        let got = sized(
            &frame(0, 25, 1000, 700, "Built-in"),
            (1512, 944),
            (0, 32),
            std::slice::from_ref(&laptop),
        );
        assert_eq!((got.w, got.h), (1512, 912));
        assert_eq!((got.x, got.y), (0, 25), "already on screen, not moved");
    }

    #[test]
    fn sized_over_the_visible_frame_is_cut_and_kept_on_screen() {
        let small = display("Small", 0, 0, 1280, 800, 1.0);
        let got = sized(
            &frame(400, 300, 1000, 600, "Small"),
            (1512, 944),
            (0, 32),
            std::slice::from_ref(&small),
        );
        assert_eq!(got.w, small.visible.w);
        assert_eq!(got.h, small.visible.h - TITLE_BAR);
        assert_eq!((got.x, got.y), (small.visible.x, small.visible.y));
    }

    #[test]
    fn sized_subtracts_the_chrome_it_is_given() {
        let big = display("Big", 0, 0, 2560, 1440, 1.0);
        let got = sized(
            &frame(0, 25, 1000, 700, "Big"),
            (1200, 800),
            (2, 28),
            std::slice::from_ref(&big),
        );
        assert_eq!((got.w, got.h), (1198, 772));
    }

    #[test]
    fn an_oversize_frame_fits_the_surface_limit_and_the_visible_frame() {
        let studio = display("Studio", 0, 0, 5120, 2880, 2.0);
        let fitted = fit(
            &frame(-300, -200, 20000, 12000, "Studio"),
            std::slice::from_ref(&studio),
        );
        assert_eq!(fitted.w, 4096, "8192 device pixels at 2x");
        assert!(fitted.h <= studio.visible.h - TITLE_BAR);
        assert!(fitted.x >= studio.visible.x && fitted.y >= studio.visible.y);
        assert!(fitted.x + fitted.w <= studio.visible.x + studio.visible.w);
        assert!(fitted.y + TITLE_BAR + fitted.h <= studio.visible.y + studio.visible.h);
        assert_eq!(fitted.monitor, "Studio");
        assert_eq!(fit(&fitted, &[studio]), fitted, "fitting is idempotent");
    }

    #[test]
    fn a_display_left_of_the_primary_keeps_the_frame_in_its_negative_range() {
        let laptop = display("Built-in", 0, 0, 1512, 982, 2.0);
        let left = display("DELL", -3440, -400, 3440, 1440, 1.0);
        let displays = [laptop, left.clone()];
        let fitted = fit(&frame(-3600, -500, 4000, 2000, ""), &displays);
        assert_eq!(fitted.x, -3440);
        assert_eq!(fitted.w, 3440);
        assert_eq!(fitted.y, left.visible.y);
        assert_eq!(fitted.h, left.visible.h - TITLE_BAR);
        let inside = frame(-2000, 0, 800, 600, "DELL");
        assert_eq!(fit(&inside, &displays), inside, "a frame that fits is kept");
    }

    #[test]
    fn with_no_display_only_the_size_is_capped() {
        let fitted = fit(&frame(-50, 70, 20000, 300, "Gone"), &[]);
        assert_eq!(fitted, frame(-50, 70, MAX_SURFACE_PIXELS, 300, "Gone"));
    }

    #[test]
    fn first_launch_fills_the_primary_visible_frame() {
        assert_eq!(first_launch(&[]), None);
        let laptop = display("Built-in", 0, 0, 1512, 982, 2.0);
        let other = display("DELL", -3440, -400, 3440, 1440, 1.0);
        let v = laptop.visible;
        assert_eq!(
            first_launch(&[laptop, other]),
            Some(frame(v.x, v.y, v.w, v.h - TITLE_BAR, "Built-in"))
        );
    }
}

// --- standing agents

mod standing {
    use super::*;
    use crate::core::standing::{RemoteControlChip, STANDING_PROJECT, launch_prompt};
    use crate::core::{ControlAction, REPLACED_KEPT};
    use crate::ports::standing::PreparedStanding;

    const ROOT: &str = "/data/standing";

    fn flags() -> Vec<String> {
        vec!["--model".into(), "haiku".into()]
    }

    fn prepared(name: &str, hash: &str) -> PreparedStanding {
        PreparedStanding {
            dir: PathBuf::from(ROOT).join(name),
            root: PathBuf::from(ROOT),
            hash: hash.into(),
        }
    }

    fn new_standing(name: &str, agent: AgentKind) -> AppAction {
        AppAction::NewStanding {
            name: name.into(),
            agent,
            instructions: None,
            launch_flags: flags(),
            remote_control: false,
        }
    }

    fn standing_prepared(name: &str, agent: AgentKind, hash: &str) -> AppAction {
        AppAction::StandingPrepared {
            name: name.into(),
            agent,
            launch_flags: flags(),
            remote_control: false,
            result: Ok(prepared(name, hash)),
        }
    }

    fn id_of(core: &AppCore, name: &str) -> RecordId {
        core.workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| s.name == name)
            .map(|s| s.id)
            .expect("the standing record")
    }

    /// A core that made the standing agent `name` in `core`; the effects
    /// of its `StandingPrepared`.
    fn make(core: &mut AppCore, name: &str, agent: AgentKind, at: u64) -> (RecordId, Vec<Effect>) {
        let effects = core.dispatch(new_standing(name, agent), Clock::at(at));
        assert_eq!(
            effects,
            vec![Effect::PrepareStanding {
                name: name.into(),
                agent,
                instructions: None,
                launch_flags: flags(),
                remote_control: false,
            }]
        );
        let effects = core.dispatch(standing_prepared(name, agent, "h1"), Clock::at(at + 1));
        (id_of(core, name), effects)
    }

    fn fresh() -> AppCore {
        loaded(vec![], vec![]).0
    }

    /// The prepared launch of a Claude Code standing agent through to its
    /// spawn, under a new session id, which is returned.
    fn launch_claude(core: &mut AppCore, id: RecordId, at: u64) -> Uuid {
        let sid = Uuid::new_v4();
        core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["claude".into()],
                    env: vec![],
                    resume: Some(ResumeHandle::ClaudeCode {
                        session_id: sid,
                        transcript: None,
                    }),
                }),
            },
            Clock::at(at),
        );
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(at + 1));
        sid
    }

    fn start(core: &mut AppCore, id: RecordId, sid: Option<Uuid>, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                provider_session_id: sid.map(|s| s.to_string()),
                ..event(EventKind::SessionStart, at)
            }]),
            Clock::at(at),
        )
    }

    fn briefs(effects: &[Effect], agent: AgentKind) -> usize {
        effects
            .iter()
            .filter(
                |e| matches!(e, Effect::SendInput { text, .. } if *text == launch_prompt(agent)),
            )
            .count()
    }

    fn pending(core: &AppCore, id: RecordId) -> bool {
        core.session(id)
            .and_then(|s| s.standing.as_ref())
            .expect("standing")
            .brief_pending
    }

    #[test]
    fn new_standing_makes_one_project_and_a_launched_record_for_each_kind() {
        let mut core = fresh();
        for (name, agent) in [("ops", AgentKind::ClaudeCode), ("rev", AgentKind::Codex)] {
            let (id, effects) = make(&mut core, name, agent, 1_000);
            let record = core.session(id).expect("record");
            assert_eq!(record.kind, SessionKind::Agent(agent));
            assert_eq!(record.cwd, PathBuf::from(ROOT).join(name));
            assert_eq!(record.launch, Launch::Argv(flags()));
            let standing = record.standing.clone().expect("standing");
            assert_eq!(standing.seed_hash.as_deref(), Some("h1"));
            assert_eq!(standing.restart_count, 0);
            assert!(standing.brief_pending);
            assert!(
                effects.iter().any(|e| matches!(e, Effect::PrepareLaunch { id: i, kind, .. } if *i == id && *kind == agent)),
                "{effects:?}"
            );
            assert!(!core.standing_stale(id));
        }
        let projects: Vec<_> = core
            .workspaces()
            .iter()
            .filter(|w| w.project.root == std::path::Path::new(ROOT))
            .collect();
        assert_eq!(projects.len(), 1, "the second reuses the project");
        assert_eq!(projects[0].project.name, STANDING_PROJECT);
        assert_eq!(projects[0].sessions.len(), 2);
    }

    #[test]
    fn a_duplicate_or_invalid_name_is_refused() {
        let mut core = fresh();
        make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        for name in ["ops", "../ops", "a/b", ".hidden", ""] {
            let effects =
                core.dispatch(new_standing(name, AgentKind::ClaudeCode), Clock::at(2_000));
            assert!(effects.is_empty(), "{name:?}: {effects:?}");
            assert!(core.notice().is_some_and(|n| n.is_error), "{name:?}");
            core.dispatch(AppAction::DismissNotice, Clock::at(2_000));
        }
        let err = core.dispatch(
            AppAction::StandingPrepared {
                name: "new".into(),
                agent: AgentKind::ClaudeCode,
                launch_flags: vec![],
                remote_control: false,
                result: Err("disk full".into()),
            },
            Clock::at(3_000),
        );
        assert!(err.is_empty());
        assert!(core.notice().is_some_and(|n| n.text.contains("disk full")));
    }

    #[test]
    fn restart_kills_and_launches_fresh_with_a_new_session_and_the_brief_owed() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let first = launch_claude(&mut core, id, 2_000);
        assert!(!start(&mut core, id, Some(first), 5_000).is_empty());
        assert!(!pending(&core, id));
        let effects = core.dispatch(AppAction::RestartSession(id), Clock::at(10_000));
        let kill = effects.iter().position(|e| matches!(e, Effect::Kill(_)));
        let prepare = effects
            .iter()
            .position(|e| matches!(e, Effect::PrepareLaunch { .. }));
        assert!(kill.is_some() && kill < prepare, "{effects:?}");
        let record = core.session(id).expect("record");
        assert_eq!(record.resume, None, "the old conversation is not resumed");
        assert_eq!(record.standing.as_ref().map(|s| s.restart_count), Some(1));
        assert!(pending(&core, id));
        assert!(!core.first_prompts.iter().any(|(r, _)| *r == id));
        let second = launch_claude(&mut core, id, 11_000);
        assert_ne!(first, second);
        assert_eq!(
            core.session(id)
                .and_then(|s| s.resume.as_ref())
                .map(ResumeHandle::provider_id),
            Some(second.to_string())
        );
    }

    #[test]
    fn the_new_sessions_start_sends_the_brief_once() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let sid = launch_claude(&mut core, id, 2_000);
        let effects = start(&mut core, id, Some(sid), 5_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 1, "{effects:?}");
        assert!(!pending(&core, id));
        let effects = start(&mut core, id, Some(sid), 6_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 0);
    }

    #[test]
    fn an_old_session_or_no_id_does_not_release_the_brief() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let old = launch_claude(&mut core, id, 2_000);
        start(&mut core, id, Some(old), 3_000);
        core.dispatch(AppAction::RestartSession(id), Clock::at(4_000));
        launch_claude(&mut core, id, 5_000);
        let effects = start(&mut core, id, Some(old), 7_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 0);
        let effects = start(&mut core, id, None, 8_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 0);
        assert!(pending(&core, id));
    }

    #[test]
    fn a_start_at_the_trust_question_waits_and_the_answer_sends_the_brief() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let sid = launch_claude(&mut core, id, 2_000);
        core.dispatch(AppAction::PromptSeen { id, seen: true }, Clock::at(3_000));
        let effects = start(&mut core, id, Some(sid), 4_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 0);
        assert!(pending(&core, id), "owed still");

        // The usual order: the question, its answer, then the hooks.
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let sid = launch_claude(&mut core, id, 2_000);
        core.dispatch(AppAction::PromptSeen { id, seen: true }, Clock::at(3_000));
        let effects = core.dispatch(AppAction::TrustFolder(id), Clock::at(4_000));
        let keys = effects
            .iter()
            .position(|e| matches!(e, Effect::SendKeys { .. }));
        let brief = effects
            .iter()
            .position(|e| matches!(e, Effect::SendInput { .. }));
        assert!(keys.is_some() && keys < brief, "{effects:?}");
        assert!(pending(&core, id), "owed until a prompt is seen submitted");
        let effects = start(&mut core, id, Some(sid), 5_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 0);
        assert!(pending(&core, id));
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: None,
                record_id: Some(id),
                ..event(EventKind::PromptSubmitted, 6_000)
            }]),
            Clock::at(6_000),
        );
        assert!(!pending(&core, id));
    }

    #[test]
    fn a_remove_leaves_the_items_and_a_remake_after_the_undo_window_loads_them() {
        use crate::core::items::{ItemStore, agent_key, apply};
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let todo = switchboard_control::ItemCall::Open {
            parent: None,
            title: "Renew the domain".into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        };
        let (on_disk, _) =
            apply(&ItemStore::default(), todo, Clock::at(1_500).wall).expect("a valid call");
        core.dispatch(
            AppAction::ItemsLoaded {
                agent: "ops".into(),
                result: Ok(Some(on_disk.clone())),
            },
            Clock::at(1_600),
        );
        let effects = core.dispatch(AppAction::RemoveStanding(id), Clock::at(3_000));
        // Nothing saves or deletes the items file.
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SaveItems { .. } | Effect::LoadItems { .. })),
            "{effects:?}"
        );
        let after = 3_000 + u64::try_from(UNDO_WINDOW.as_millis()).unwrap() + 1_000;
        let effects = core.dispatch(AppAction::Tick, Clock::at(after));
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SaveItems { .. })),
            "{effects:?}"
        );
        // Made again under the name: its items are read back.
        let (remade, effects) = make(&mut core, "Ops", AgentKind::ClaudeCode, after + 1);
        assert_ne!(remade, id);
        assert!(
            effects.contains(&Effect::LoadItems {
                agent: agent_key("Ops")
            }),
            "{effects:?}"
        );
        core.dispatch(
            AppAction::ItemsLoaded {
                agent: "ops".into(),
                result: Ok(Some(on_disk)),
            },
            Clock::at(after + 2),
        );
        let views = core
            .item_views("ops", Clock::at(after + 3).wall)
            .expect("a standing agent named ops");
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].key, "D1");
        assert_eq!(views[0].state, "owner_todo");
    }

    #[test]
    fn names_collide_without_case_and_across_the_undo_window() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let effects = core.dispatch(new_standing("Ops", AgentKind::ClaudeCode), Clock::at(2_000));
        assert!(effects.is_empty(), "{effects:?}");
        assert!(core.notice().is_some_and(|n| n.is_error));
        core.dispatch(AppAction::DismissNotice, Clock::at(2_000));
        core.dispatch(AppAction::RemoveStanding(id), Clock::at(3_000));
        let effects = core.dispatch(new_standing("ops", AgentKind::ClaudeCode), Clock::at(3_001));
        assert!(effects.is_empty(), "{effects:?}");
        // A second remove of the gone record is a quiet success.
        core.notices.clear();
        core.dispatch(AppAction::RemoveStanding(RecordId::new()), Clock::at(3_003));
        assert!(!core.notice().is_some_and(|n| n.is_error));
    }

    #[test]
    fn a_second_new_for_a_pending_name_is_refused() {
        let mut core = fresh();
        let new = |op: &str| AppAction::Control {
            op: op.into(),
            action: ControlAction::NewStanding {
                name: "ops".into(),
                agent: AgentKind::ClaudeCode,
                instructions: None,
                launch_flags: flags(),
                remote_control: false,
            },
        };
        core.dispatch(new("op-1"), Clock::at(1_000));
        let effects = core.dispatch(new("op-2"), Clock::at(1_001));
        assert!(effects.is_empty(), "{effects:?}");
        core.dispatch(
            standing_prepared("ops", AgentKind::ClaudeCode, "h1"),
            Clock::at(1_002),
        );
        let first = core.take_control_outcome("op-1").expect("outcome");
        assert_eq!(first.made.len(), 1);
        let second = core.take_control_outcome("op-2").expect("outcome");
        assert!(second.error.is_some());
    }

    #[test]
    fn a_launch_before_the_first_poll_adopts_the_first_seen_hash() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        core.standing_hashes.clear();
        core.dispatch(AppAction::RestartSession(id), Clock::at(2_000));
        core.dispatch(
            AppAction::StandingSeen {
                id,
                hash: Some("h1".into()),
                handoff_at: None,
            },
            Clock::at(3_000),
        );
        assert!(!core.standing_stale(id));
    }

    #[test]
    fn returning_by_resume_owes_no_brief() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let sid = launch_claude(&mut core, id, 2_000);
        start(&mut core, id, Some(sid), 2_500);
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(3_000));
        assert!(!pending(&core, id));
    }

    #[test]
    fn a_codex_brief_rides_the_command_line_and_binding_clears_it() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "rev", AgentKind::Codex, 1_000);
        assert!(
            core.first_prompts
                .iter()
                .any(|(r, p)| *r == id && *p == launch_prompt(AgentKind::Codex))
        );
        let effects = core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["codex".into()],
                    env: vec![],
                    resume: None,
                }),
            },
            Clock::at(2_000),
        );
        let Some(Effect::Spawn { spec, .. }) = effects.first() else {
            panic!("{effects:?}");
        };
        let argv = spec.command.clone().expect("argv");
        assert_eq!(argv.last(), Some(&launch_prompt(AgentKind::Codex)));
        assert!(argv.contains(&"haiku".to_owned()));
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(3_000));
        let effects = start(&mut core, id, None, 4_000);
        assert_eq!(briefs(&effects, AgentKind::Codex), 0);
        core.dispatch(
            AppAction::Discovered {
                id,
                result: Ok(None),
            },
            Clock::at(5_000),
        );
        assert!(pending(&core, id));
        assert!(core.standing_brief_unsent(id));

        core.dispatch(AppAction::RestartSession(id), Clock::at(6_000));
        core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["codex".into()],
                    env: vec![],
                    resume: None,
                }),
            },
            Clock::at(7_000),
        );
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(8_000));
        core.dispatch(
            AppAction::Discovered {
                id,
                result: Ok(Some(ResumeHandle::Codex {
                    rollout_id: "r-1".into(),
                    transcript: None,
                })),
            },
            Clock::at(9_000),
        );
        assert!(!pending(&core, id));
    }

    #[test]
    fn a_codex_standing_launch_waits_in_the_codex_queue() {
        let mut core = fresh();
        let (first, _) = make(&mut core, "one", AgentKind::Codex, 1_000);
        let (second, effects) = make(&mut core, "two", AgentKind::Codex, 2_000);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::PrepareLaunch { .. })),
            "the first is still unbound: {effects:?}"
        );
        let effects = core.dispatch(
            AppAction::Discovered {
                id: first,
                result: Ok(None),
            },
            Clock::at(3_000),
        );
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::PrepareLaunch { id, .. } if *id == second))
        );
    }

    #[test]
    fn a_changed_file_is_stale_until_a_restart() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        launch_claude(&mut core, id, 2_000);
        core.dispatch(
            AppAction::StandingSeen {
                id,
                hash: Some("h1".into()),
                handoff_at: None,
            },
            Clock::at(3_000),
        );
        assert!(!core.standing_stale(id));
        let handoff = Clock::at(4_000).wall;
        core.dispatch(
            AppAction::StandingSeen {
                id,
                hash: Some("h2".into()),
                handoff_at: Some(handoff),
            },
            Clock::at(4_000),
        );
        assert!(core.standing_stale(id));
        assert_eq!(
            core.session(id)
                .and_then(|s| s.standing.as_ref())
                .and_then(|s| s.handoff_at),
            Some(handoff)
        );
        core.dispatch(AppAction::RestartSession(id), Clock::at(5_000));
        assert!(!core.standing_stale(id));
        assert_eq!(
            core.session(id)
                .and_then(|s| s.standing.as_ref())
                .and_then(|s| s.seed_hash.clone()),
            Some("h2".into())
        );
    }

    #[test]
    fn save_writes_the_file_and_marks_it_stale_at_once() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let effects = core.dispatch(
            AppAction::SaveStandingInstructions {
                id,
                text: "Watch the builds.".into(),
            },
            Clock::at(2_000),
        );
        assert_eq!(
            effects,
            vec![Effect::WriteStandingInstructions {
                id,
                agent: AgentKind::ClaudeCode,
                dir: PathBuf::from(ROOT).join("ops"),
                text: "Watch the builds.".into(),
            }]
        );
        core.dispatch(
            AppAction::StandingInstructionsWritten {
                id,
                result: Ok("h2".into()),
            },
            Clock::at(3_000),
        );
        assert!(core.standing_stale(id));
        core.dispatch(
            AppAction::StandingInstructionsWritten {
                id,
                result: Err("read-only".into()),
            },
            Clock::at(4_000),
        );
        assert!(
            core.notices
                .iter()
                .any(|n| n.is_error && n.text.contains("read-only"))
        );
    }

    #[test]
    fn remove_standing_kills_and_drops_only_a_standing_record() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        launch_claude(&mut core, id, 2_000);
        let effects = core.dispatch(AppAction::RemoveStanding(id), Clock::at(3_000));
        assert!(
            effects.iter().any(|e| matches!(e, Effect::Kill(_))),
            "{effects:?}"
        );
        assert!(core.session(id).is_none());

        let (mut core, _, ids) = with_records(&[agent()], |_| None);
        core.dispatch(AppAction::RemoveStanding(ids[0]), Clock::at(3_000));
        assert!(core.session(ids[0]).is_some());
        assert!(core.notice().is_some_and(|n| n.is_error));
    }

    #[test]
    fn standing_new_on_the_control_port_reports_the_record_once_it_exists() {
        let mut core = fresh();
        let effects = core.dispatch(
            AppAction::Control {
                op: "op-1".into(),
                action: ControlAction::NewStanding {
                    name: "ops".into(),
                    agent: AgentKind::ClaudeCode,
                    instructions: Some("Watch.".into()),
                    launch_flags: flags(),
                    remote_control: false,
                },
            },
            Clock::at(1_000),
        );
        assert!(matches!(
            effects.as_slice(),
            [Effect::PrepareStanding { .. }]
        ));
        let effects = core.dispatch(
            standing_prepared("ops", AgentKind::ClaudeCode, "h1"),
            Clock::at(1_001),
        );
        let id = id_of(&core, "ops");
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::LogOperation { kind, .. } if kind == "standing.new"))
        );
        let outcome = core.take_control_outcome("op-1").expect("outcome");
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.made.len(), 1);
        assert_eq!(outcome.made[0].id, id.0.to_string());
        assert_eq!(
            core.session(id).and_then(|s| s.op.clone()).as_deref(),
            Some("op-1")
        );

        // standing.restart refuses any other record.
        let (mut core, _, ids) = with_records(&[agent()], |_| None);
        core.dispatch(
            AppAction::Control {
                op: "op-2".into(),
                action: ControlAction::RestartStanding(ids[0]),
            },
            Clock::at(1_000),
        );
        let outcome = core.take_control_outcome("op-2").expect("outcome");
        assert!(
            outcome
                .error
                .is_some_and(|e| e.contains("not a standing agent"))
        );
    }

    /// One hook event from the pane of `id`, with a Claude Code session
    /// id and, for a start, what began it.
    fn hook_from(
        core: &mut AppCore,
        id: RecordId,
        kind: EventKind,
        sid: Uuid,
        source: Option<&str>,
        at: u64,
    ) -> Vec<Effect> {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                source: source.map(str::to_owned),
                record_id: Some(id),
                provider_session_id: Some(sid.to_string()),
                ..event(kind, at)
            }]),
            Clock::at(at),
        )
    }

    fn ended(reason: &str) -> EventKind {
        EventKind::SessionEnded {
            reason: Some(reason.into()),
        }
    }

    fn stopped() -> EventKind {
        EventKind::Stopped {
            last_message: Some("done".into()),
            pending: None,
        }
    }

    fn resume_id(core: &AppCore, id: RecordId) -> Option<String> {
        core.session(id)
            .and_then(|s| s.resume.as_ref())
            .map(ResumeHandle::provider_id)
    }

    fn new_conversation_noticed(core: &AppCore) -> bool {
        core.notices()
            .iter()
            .any(|n| n.text.contains("new conversation"))
    }

    /// A standing agent that ran under `old`, was restarted, and has its
    /// replacement spawned under the returned new id; nothing from the
    /// new process yet.
    fn restarted() -> (AppCore, RecordId, Uuid, Uuid) {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let old = launch_claude(&mut core, id, 2_000);
        start(&mut core, id, Some(old), 3_000);
        core.dispatch(AppAction::RestartSession(id), Clock::at(10_000));
        let new = launch_claude(&mut core, id, 11_000);
        (core, id, old, new)
    }

    /// The measured order (`spikes/28-restart-hooks`): the old process's
    /// end lands after the replacement spawned and before its start.
    /// `Clock::at` keeps whole seconds of wall time, and an event no
    /// newer than the last is dropped, so the events are a second apart.
    #[test]
    fn a_restarted_agents_old_end_leaves_the_new_session_and_its_brief() {
        let (mut core, id, old, new) = restarted();
        let effects = hook_from(&mut core, id, ended("other"), old, None, 12_000);
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(resume_id(&core, id), Some(new.to_string()));
        assert!(pending(&core, id));
        let effects = start(&mut core, id, Some(new), 13_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 1, "{effects:?}");
        assert!(!pending(&core, id));
        assert!(!new_conversation_noticed(&core));
        let effects = start(&mut core, id, Some(new), 14_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 0);
    }

    #[test]
    fn a_replaced_conversations_events_after_the_new_start_change_nothing() {
        let (mut core, id, old, new) = restarted();
        start(&mut core, id, Some(new), 13_000);
        let before = core.session(id).cloned().expect("record");
        let kinds = [
            (ended("other"), None),
            (stopped(), None),
            (
                EventKind::Notification {
                    kind: "idle_prompt".into(),
                },
                None,
            ),
            (EventKind::PromptSubmitted, None),
            (EventKind::SessionStart, Some("startup")),
            (EventKind::SessionStart, None),
        ];
        for (n, (kind, source)) in kinds.into_iter().enumerate() {
            let at = 20_000 + n as u64 * 1_000;
            let effects = hook_from(&mut core, id, kind.clone(), old, source, at);
            assert!(effects.is_empty(), "{kind:?}: {effects:?}");
            let after = core.session(id).expect("record");
            assert_eq!(after.resume, before.resume, "{kind:?}");
            assert_eq!(after.activity, before.activity, "{kind:?}");
            assert_eq!(after.last_event_at, before.last_event_at, "{kind:?}");
            assert_eq!(after.last_stop_at, before.last_stop_at, "{kind:?}");
        }
        assert!(!new_conversation_noticed(&core));
    }

    #[test]
    fn an_old_stop_before_the_new_start_does_not_cost_the_brief() {
        let (mut core, id, old, new) = restarted();
        hook_from(&mut core, id, stopped(), old, None, 12_000);
        let effects = start(&mut core, id, Some(new), 13_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 1, "{effects:?}");
        assert_eq!(core.session(id).and_then(|s| s.last_stop_at), None);
    }

    #[test]
    fn an_old_end_between_the_restart_and_the_launch_changes_nothing() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        let old = launch_claude(&mut core, id, 2_000);
        start(&mut core, id, Some(old), 3_000);
        core.dispatch(AppAction::RestartSession(id), Clock::at(10_000));
        let before = core.session(id).cloned().expect("record");
        assert_eq!(before.replaced, vec![old]);
        let effects = hook_from(&mut core, id, ended("other"), old, None, 11_000);
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(core.session(id), Some(&before));
        let new = launch_claude(&mut core, id, 12_000);
        let effects = start(&mut core, id, Some(new), 13_000);
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 1, "{effects:?}");
    }

    #[test]
    fn a_clear_after_a_restart_still_rebinds_and_says_so() {
        let (mut core, id, _, new) = restarted();
        start(&mut core, id, Some(new), 13_000);
        let third = Uuid::new_v4();
        hook_from(&mut core, id, ended("clear"), new, None, 20_000);
        let effects = hook_from(
            &mut core,
            id,
            EventKind::SessionStart,
            third,
            Some("clear"),
            21_000,
        );
        assert_eq!(resume_id(&core, id), Some(third.to_string()));
        assert!(new_conversation_noticed(&core));
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 0, "{effects:?}");
    }

    #[test]
    fn an_in_pane_resume_back_to_a_replaced_conversation_is_heard() {
        let (mut core, id, old, new) = restarted();
        start(&mut core, id, Some(new), 13_000);
        let effects = hook_from(
            &mut core,
            id,
            EventKind::SessionStart,
            old,
            Some("resume"),
            20_000,
        );
        assert_eq!(briefs(&effects, AgentKind::ClaudeCode), 0, "{effects:?}");
        let record = core.session(id).expect("record");
        assert_eq!(resume_id(&core, id), Some(old.to_string()));
        assert!(!record.replaced.contains(&old));
        hook_from(&mut core, id, stopped(), old, None, 21_000);
        assert_eq!(
            core.session(id).and_then(|s| s.last_stop_at),
            Some(Clock::at(21_000).wall)
        );
    }

    #[test]
    fn a_plain_agent_launched_fresh_ignores_its_old_conversations_end() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.resume = Some(claude_handle());
        r.not_resumable = true;
        let old = Uuid::parse_str(&r.resume.as_ref().unwrap().provider_id()).unwrap();
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![]);
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(5_000));
        assert_eq!(core.session(id).unwrap().replaced, vec![old]);
        let new = launch_claude(&mut core, id, 6_000);
        let effects = hook_from(&mut core, id, ended("other"), old, None, 7_000);
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(resume_id(&core, id), Some(new.to_string()));
    }

    #[test]
    fn a_plain_agent_resumed_through_to_its_launch_lists_nothing() {
        let (mut core, id) = resumable_agent();
        let handle = core.session(id).unwrap().resume.clone().unwrap();
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(5));
        core.dispatch(
            AppAction::TranscriptChecked { id, exists: true },
            Clock::at(6),
        );
        core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["claude".into()],
                    env: vec![],
                    resume: Some(handle.clone()),
                }),
            },
            Clock::at(7),
        );
        let record = core.session(id).unwrap();
        assert_eq!(record.resume, Some(handle));
        assert!(record.replaced.is_empty());
    }

    #[test]
    fn a_discard_and_its_undo_ignore_the_conversation_they_left() {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        let original = claude_handle();
        let original_id = Uuid::parse_str(&original.provider_id()).unwrap();
        r.resume = Some(original.clone());
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![running(id)]);
        let cut_id = Uuid::new_v4();
        let cut = ResumeHandle::ClaudeCode {
            session_id: cut_id,
            transcript: Some(PathBuf::from("/tmp/cut.jsonl")),
        };
        core.dispatch(
            AppAction::TranscriptDiscarded {
                id,
                before: 1,
                prompt: String::new(),
                result: Ok(cut.clone()),
            },
            Clock::at(2),
        );
        hook_from(&mut core, id, ended("other"), original_id, None, 3_000);
        let record = core.session(id).unwrap();
        assert_eq!(record.resume, Some(cut.clone()));
        assert!(record.discard.is_some());

        core.dispatch(AppAction::UndoDiscard(id), Clock::at(4_000));
        hook_from(&mut core, id, ended("other"), cut_id, None, 5_000);
        let record = core.session(id).unwrap();
        assert_eq!(record.resume, Some(original));
        assert_eq!(record.discard, None);
        assert!(record.replaced.contains(&cut_id));
        assert!(!record.replaced.contains(&original_id));
    }

    #[test]
    fn the_replaced_list_keeps_the_newest_and_no_duplicates() {
        let p = project("p");
        let mut r = record(p.id, agent(), 0);
        let ids: Vec<Uuid> = (0..REPLACED_KEPT + 2).map(|_| Uuid::new_v4()).collect();
        let handle = |id: Uuid| ResumeHandle::ClaudeCode {
            session_id: id,
            transcript: None,
        };
        for id in &ids {
            r.replace_resume(Some(handle(*id)));
        }
        r.replace_resume(None);
        assert_eq!(r.replaced, ids[ids.len() - REPLACED_KEPT..]);
        // The same id again appends nothing; one back on comes off.
        r.replace_resume(Some(handle(ids[3])));
        r.replace_resume(Some(handle(ids[3])));
        assert!(!r.replaced.contains(&ids[3]));
        assert_eq!(r.replaced.len(), REPLACED_KEPT - 1);
        // A Codex handle never enters it.
        r.replace_resume(Some(ResumeHandle::Codex {
            rollout_id: "r".into(),
            transcript: None,
        }));
        r.replace_resume(None);
        assert_eq!(r.replaced.len(), REPLACED_KEPT);
    }

    #[test]
    fn a_plain_agent_still_gets_no_restart() {
        let (mut core, id) = resumable_agent();
        let effects = core.dispatch(AppAction::RestartSession(id), Clock::at(5));
        assert!(!effects.iter().any(|e| matches!(e, Effect::Kill(_))));
        assert!(
            matches!(effects.as_slice(), [Effect::CheckTranscript { .. }]),
            "{effects:?}"
        );
    }

    // --- Remote Control

    fn new_standing_rc(name: &str, agent: AgentKind) -> AppAction {
        AppAction::NewStanding {
            name: name.into(),
            agent,
            instructions: None,
            launch_flags: flags(),
            remote_control: true,
        }
    }

    /// A Claude Code standing agent `name` made with Remote Control on.
    fn make_rc(core: &mut AppCore, name: &str, at: u64) -> RecordId {
        let effects = core.dispatch(new_standing_rc(name, AgentKind::ClaudeCode), Clock::at(at));
        assert_eq!(
            effects,
            vec![Effect::PrepareStanding {
                name: name.into(),
                agent: AgentKind::ClaudeCode,
                instructions: None,
                launch_flags: flags(),
                remote_control: true,
            }]
        );
        core.dispatch(
            AppAction::StandingPrepared {
                name: name.into(),
                agent: AgentKind::ClaudeCode,
                launch_flags: flags(),
                remote_control: true,
                result: Ok(prepared(name, "h1")),
            },
            Clock::at(at + 1),
        );
        id_of(core, name)
    }

    /// The argv of the spawn a prepared Claude Code launch makes.
    fn spawned_argv(core: &mut AppCore, id: RecordId, at: u64) -> Vec<String> {
        let effects = core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Ok(AgentLaunch {
                    item_allow: Some("Bash(items:*)".into()),
                    argv: vec!["claude".into()],
                    env: vec![],
                    resume: Some(ResumeHandle::ClaudeCode {
                        session_id: Uuid::new_v4(),
                        transcript: None,
                    }),
                }),
            },
            Clock::at(at),
        );
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(at + 1));
        effects
            .iter()
            .find_map(|e| match e {
                Effect::Spawn { spec, .. } => spec.command.clone(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no spawn: {effects:?}"))
    }

    fn remote_control(core: &AppCore, id: RecordId) -> (bool, bool) {
        let s = core
            .session(id)
            .and_then(|s| s.standing.as_ref())
            .expect("standing");
        (s.remote_control, s.remote_control_launched)
    }

    fn rc_words(argv: &[String]) -> Vec<&str> {
        argv.iter()
            .map(String::as_str)
            .filter(|w| w.starts_with("--remote-control"))
            .collect()
    }

    #[test]
    fn remote_control_is_asked_for_by_name_at_every_launch() {
        let mut core = fresh();
        let id = make_rc(&mut core, "ops", 1_000);
        assert_eq!(remote_control(&core, id), (true, false));
        // The first start: after the record's flags, before the allow rule.
        let argv = spawned_argv(&mut core, id, 2_000);
        assert_eq!(rc_words(&argv), vec!["--remote-control=ops"], "{argv:?}");
        let at = argv.iter().position(|w| w == "--remote-control=ops");
        let model = argv.iter().position(|w| w == "haiku");
        let allow = argv.iter().position(|w| w == "--allowedTools");
        assert!(model < at && at < allow, "{argv:?}");
        assert_eq!(remote_control(&core, id), (true, true));
        // A Restart.
        core.dispatch(AppAction::RestartSession(id), Clock::at(10_000));
        let argv = spawned_argv(&mut core, id, 11_000);
        assert_eq!(rc_words(&argv), vec!["--remote-control=ops"], "{argv:?}");
        // A return by resume.
        core.dispatch(AppAction::KillSession(id), Clock::at(12_000));
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(12_500));
        core.dispatch(AppAction::ReturnToSession(id), Clock::at(13_000));
        let effects = core.dispatch(
            AppAction::TranscriptChecked { id, exists: true },
            Clock::at(13_500),
        );
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::PrepareResume { .. })),
            "{effects:?}"
        );
        let argv = spawned_argv(&mut core, id, 14_000);
        assert_eq!(rc_words(&argv), vec!["--remote-control=ops"], "{argv:?}");
    }

    #[test]
    fn remote_control_off_adds_no_flag() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        assert_eq!(remote_control(&core, id), (false, false));
        let argv = spawned_argv(&mut core, id, 2_000);
        assert!(rc_words(&argv).is_empty(), "{argv:?}");
        assert_eq!(core.standing_remote_control(id), None);
    }

    #[test]
    fn remote_control_is_refused_for_codex_and_for_a_plain_record() {
        let mut core = fresh();
        let effects = core.dispatch(new_standing_rc("rev", AgentKind::Codex), Clock::at(1_000));
        assert!(effects.is_empty(), "{effects:?}");
        assert!(core.notice().is_some_and(
            |n| n.is_error && n.text == "rev: Remote Control is for Claude Code agents only"
        ));
        core.dispatch(AppAction::DismissNotice, Clock::at(1_000));

        let (codex, _) = make(&mut core, "rev", AgentKind::Codex, 2_000);
        let effects = core.dispatch(
            AppAction::SetStandingRemoteControl {
                id: codex,
                on: true,
            },
            Clock::at(3_000),
        );
        assert!(effects.is_empty(), "{effects:?}");
        assert!(core.notice().is_some_and(|n| n.is_error));
        assert_eq!(remote_control(&core, codex), (false, false));
        core.dispatch(AppAction::DismissNotice, Clock::at(3_000));
        // Off on Codex is a no-op, not an error.
        let effects = core.dispatch(
            AppAction::SetStandingRemoteControl {
                id: codex,
                on: false,
            },
            Clock::at(3_000),
        );
        assert!(effects.is_empty(), "{effects:?}");
        assert!(core.notice().is_none());

        let (mut core, plain) = resumable_agent();
        let effects = core.dispatch(
            AppAction::SetStandingRemoteControl {
                id: plain,
                on: true,
            },
            Clock::at(4_000),
        );
        assert!(effects.is_empty(), "{effects:?}");
        assert!(
            core.notice()
                .is_some_and(|n| n.is_error && n.text.contains("is not a standing agent"))
        );
    }

    #[test]
    fn changing_remote_control_saves_and_applies_at_the_next_launch() {
        let mut core = fresh();
        let (id, _) = make(&mut core, "ops", AgentKind::ClaudeCode, 1_000);
        spawned_argv(&mut core, id, 2_000);
        assert!(core.is_running(id));
        let effects = core.dispatch(
            AppAction::SetStandingRemoteControl { id, on: true },
            Clock::at(3_000),
        );
        assert!(
            effects.iter().any(|e| matches!(e, Effect::Save(_))),
            "{effects:?}"
        );
        assert!(
            !effects.iter().any(|e| matches!(
                e,
                Effect::Kill(_) | Effect::Spawn { .. } | Effect::SendInput { .. }
            )),
            "{effects:?}"
        );
        assert_eq!(remote_control(&core, id), (true, false));
        assert_eq!(
            core.standing_remote_control(id),
            Some(RemoteControlChip::AtNextLaunch)
        );
        // The same value again changes nothing.
        let effects = core.dispatch(
            AppAction::SetStandingRemoteControl { id, on: true },
            Clock::at(3_500),
        );
        assert!(effects.is_empty(), "{effects:?}");

        core.dispatch(AppAction::RestartSession(id), Clock::at(4_000));
        let argv = spawned_argv(&mut core, id, 5_000);
        assert_eq!(rc_words(&argv), vec!["--remote-control=ops"]);
        assert_eq!(
            core.standing_remote_control(id),
            Some(RemoteControlChip::Requested)
        );

        core.dispatch(
            AppAction::SetStandingRemoteControl { id, on: false },
            Clock::at(6_000),
        );
        assert_eq!(
            core.standing_remote_control(id),
            Some(RemoteControlChip::OffAtNextLaunch)
        );
        core.dispatch(AppAction::RestartSession(id), Clock::at(7_000));
        let argv = spawned_argv(&mut core, id, 8_000);
        assert!(rc_words(&argv).is_empty(), "{argv:?}");
        assert_eq!(remote_control(&core, id), (false, false));
        assert_eq!(core.standing_remote_control(id), None);
    }
}

// --- a standing agent's silent turns

mod silent {
    use super::*;
    use crate::core::model::{SilentRun, Standing};
    use crate::core::standing::SILENT_REPLY;

    /// A running standing agent of `kind`, loaded with `activity`.
    fn standing(kind: AgentKind, activity: Activity) -> (AppCore, RecordId) {
        let p = project("p");
        let pid = p.id;
        let mut w = Workspace::new(p);
        let mut r = record(pid, SessionKind::Agent(kind), 0);
        r.standing = Some(Standing::default());
        r.activity = activity;
        let id = r.id;
        w.sessions.push(r);
        let (core, _) = loaded(vec![w], vec![running(id)]);
        (core, id)
    }

    fn claude() -> (AppCore, RecordId) {
        standing(AgentKind::ClaudeCode, Activity::Idle)
    }

    /// Hook stamps have a second's resolution, so the times in these
    /// tests are seconds.
    fn send(core: &mut AppCore, id: RecordId, kind: EventKind, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::Events(vec![SessionEvent {
                record_id: Some(id),
                ..event(kind, at * 1000)
            }]),
            Clock::at(at * 1000),
        )
    }

    fn stop(text: Option<&str>) -> EventKind {
        EventKind::Stopped {
            last_message: text.map(str::to_owned),
            pending: None,
        }
    }

    fn wake(core: &mut AppCore, id: RecordId, at: u64) {
        send(core, id, EventKind::PromptInjected, at);
    }

    fn typed(core: &mut AppCore, id: RecordId, at: u64) {
        send(core, id, EventKind::PromptSubmitted, at);
    }

    fn state(core: &AppCore, id: RecordId) -> Standing {
        core.session(id)
            .and_then(|s| s.standing.clone())
            .expect("standing")
    }

    fn count(core: &AppCore, id: RecordId) -> u32 {
        state(core, id).silent.map_or(0, |r| r.count)
    }

    fn wall(secs: u64) -> SystemTime {
        Clock::at(secs * 1000).wall
    }

    fn epoch_ms(secs: u64) -> u64 {
        (1_700_000_000 + secs) * 1000
    }

    #[test]
    fn a_wake_answered_with_the_token_is_silent_and_counts() {
        let (mut core, id) = claude();
        // A shown reply first, so there is a time to hold.
        typed(&mut core, id, 100);
        send(&mut core, id, stop(Some("Done.")), 200);
        assert_eq!(state(&core, id).replied_at, Some(wall(200)));
        let waiting = core.waiting_count();

        wake(&mut core, id, 300);
        assert_eq!(core.card_state(id), CardState::Working);
        let effects = send(
            &mut core,
            id,
            stop(Some(&format!("  {SILENT_REPLY}\n"))),
            400,
        );
        assert!(
            effects.iter().all(|e| matches!(e, Effect::Save(_))),
            "{effects:?}"
        );
        assert!(core.notice().is_none());
        let record = core.session(id).expect("record");
        assert_eq!(record.activity, Activity::Idle);
        assert_eq!(record.asking, None);
        assert_eq!(record.waiting_on, None);
        assert_eq!(core.waiting_count(), waiting);
        let st = state(&core, id);
        assert_eq!(st.replied_at, Some(wall(200)));
        assert_eq!(
            st.silent,
            Some(SilentRun {
                count: 1,
                last: Some(wall(400))
            })
        );
        wake(&mut core, id, 500);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 600);
        assert_eq!(count(&core, id), 2);
        assert_eq!(state(&core, id).replied_at, Some(wall(200)));
    }

    #[test]
    fn only_an_exact_token_on_a_claude_standing_wake_is_silent() {
        // After a typed prompt.
        let (mut core, id) = claude();
        typed(&mut core, id, 100);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert_eq!(count(&core, id), 0);
        assert_eq!(state(&core, id).replied_at, Some(wall(200)));
        // With other text, or no message.
        for text in [Some("NO_UPDATE, nothing new"), None] {
            let (mut core, id) = claude();
            wake(&mut core, id, 100);
            send(&mut core, id, stop(text), 200);
            assert_eq!(count(&core, id), 0, "{text:?}");
        }
        // Codex.
        let (mut core, id) = standing(AgentKind::Codex, Activity::Idle);
        wake(&mut core, id, 100);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert_eq!(count(&core, id), 0);
        // Not a standing agent.
        let (mut core, _, ids) = with_records(&[agent()], |s| Some(running(s.id)));
        let id = ids[0];
        send(
            &mut core,
            id,
            EventKind::Stopped {
                last_message: None,
                pending: None,
            },
            50,
        );
        wake(&mut core, id, 100);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert!(core.turns.is_empty());
        assert_eq!(core.listed_at(id), None);
    }

    #[test]
    fn a_shown_reply_a_typed_prompt_and_a_restart_end_the_run() {
        let (mut core, id) = claude();
        wake(&mut core, id, 100);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert_eq!(count(&core, id), 1);
        wake(&mut core, id, 300);
        send(&mut core, id, stop(Some("The build broke.")), 400);
        assert_eq!(state(&core, id).silent, None);
        assert_eq!(state(&core, id).replied_at, Some(wall(400)));

        wake(&mut core, id, 500);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 600);
        typed(&mut core, id, 700);
        assert_eq!(state(&core, id).silent, None);

        send(&mut core, id, stop(Some("ok")), 800);
        wake(&mut core, id, 900);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 1_000);
        assert_eq!(count(&core, id), 1);
        core.dispatch(AppAction::RestartSession(id), Clock::at(1_100_000));
        assert_eq!(state(&core, id).silent, None);
    }

    #[test]
    fn a_person_typing_into_a_wake_makes_it_theirs() {
        let (mut core, id) = claude();
        wake(&mut core, id, 100);
        typed(&mut core, id, 150);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert_eq!(count(&core, id), 0);
        // A notification inside a typed turn does not make it a wake.
        typed(&mut core, id, 300);
        wake(&mut core, id, 350);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 400);
        assert_eq!(count(&core, id), 0);
    }

    #[test]
    fn a_queued_message_owns_the_run_after_the_stop() {
        let (mut core, id) = claude();
        typed(&mut core, id, 100);
        // Typed during the open turn, which then stops; the queued
        // message runs as its own turn with no hook.
        typed(&mut core, id, 150);
        send(&mut core, id, stop(Some("first")), 200);
        wake(&mut core, id, 250);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 300);
        assert_eq!(count(&core, id), 0, "the person's queued turn");
        // The wake after that is the agent's own.
        wake(&mut core, id, 400);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 500);
        assert_eq!(count(&core, id), 1);
    }

    #[test]
    fn a_second_stop_with_no_prompt_is_not_silent() {
        let (mut core, id) = claude();
        wake(&mut core, id, 100);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 300);
        assert_eq!(count(&core, id), 0);
        assert_eq!(state(&core, id).replied_at, Some(wall(300)));
    }

    #[test]
    fn after_a_load_only_an_idle_record_can_wake() {
        let (mut core, id) = standing(AgentKind::ClaudeCode, Activity::Idle);
        wake(&mut core, id, 100);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert_eq!(count(&core, id), 1);
        let (mut core, id) = standing(AgentKind::ClaudeCode, Activity::Working);
        assert_eq!(
            core.session(id).map(|s| s.activity),
            Some(Activity::Working)
        );
        wake(&mut core, id, 100);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert_eq!(count(&core, id), 0);
    }

    #[test]
    fn a_start_inside_a_turn_keeps_the_turn() {
        let (mut core, id) = claude();
        typed(&mut core, id, 100);
        // `/clear` or a compaction's start while the person's turn runs.
        send(&mut core, id, EventKind::SessionStart, 150);
        wake(&mut core, id, 175);
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert_eq!(count(&core, id), 0);
    }

    #[test]
    fn a_replayed_stop_counts_once() {
        let (mut core, id) = claude();
        wake(&mut core, id, 100);
        let ev = |at| SessionEvent {
            record_id: Some(id),
            ..event(stop(Some(SILENT_REPLY)), at)
        };
        core.dispatch(AppAction::Events(vec![ev(200_000)]), Clock::at(200_000));
        core.dispatch(AppAction::Events(vec![ev(200_000)]), Clock::at(201_000));
        assert_eq!(count(&core, id), 1);
    }

    #[test]
    fn the_listed_time_holds_through_a_wake_and_after_a_silent_reply() {
        let (mut core, id) = claude();
        typed(&mut core, id, 100);
        send(&mut core, id, stop(Some("Done.")), 200);
        assert_eq!(core.listed_at(id), None);
        wake(&mut core, id, 300);
        assert_eq!(core.listed_at(id), Some(wall(200)));
        send(&mut core, id, stop(Some(SILENT_REPLY)), 400);
        assert_eq!(core.listed_at(id), Some(wall(200)));
        let view = core.session_view(id, wall(450)).expect("view");
        assert_eq!(view.listed_ms, Some(epoch_ms(200)));
        assert_eq!(
            view.silent,
            Some(switchboard_control::SilentView {
                count: 1,
                last_ms: Some(epoch_ms(400))
            })
        );
        // Waiting on the owner shows its own time.
        send(
            &mut core,
            id,
            EventKind::PermissionRequested {
                tool: Some("Bash".into()),
            },
            450,
        );
        assert_eq!(core.listed_at(id), None);
        assert_eq!(
            core.session_view(id, wall(460)).expect("view").listed_ms,
            None
        );
        // A wake ending in a real reply moves the row at its stop.
        wake(&mut core, id, 500);
        send(&mut core, id, stop(Some("Something changed.")), 600);
        assert_eq!(core.listed_at(id), None);
        assert_eq!(state(&core, id).replied_at, Some(wall(600)));
        let view = core.session_view(id, wall(650)).expect("view");
        assert_eq!((view.listed_ms, view.silent), (None, None));
    }

    #[test]
    fn the_first_wake_after_an_upgrade_holds_the_last_stop() {
        let p = project("p");
        let pid = p.id;
        let mut w = Workspace::new(p);
        let mut r = record(pid, agent(), 0);
        r.standing = Some(Standing::default());
        r.activity = Activity::Idle;
        r.last_stop_at = Some(wall(50));
        let id = r.id;
        w.sessions.push(r);
        let (mut core, _) = loaded(vec![w], vec![running(id)]);
        assert_eq!(state(&core, id).replied_at, None);
        wake(&mut core, id, 100);
        assert_eq!(core.listed_at(id), Some(wall(50)));
        send(&mut core, id, stop(Some(SILENT_REPLY)), 200);
        assert_eq!(core.listed_at(id), Some(wall(50)));
    }

    fn made(core: &mut AppCore) -> RecordId {
        core.dispatch(
            AppAction::NewStanding {
                name: "ops".into(),
                agent: AgentKind::ClaudeCode,
                instructions: None,
                launch_flags: vec![],
                remote_control: false,
            },
            Clock::at(1_000),
        );
        let effects = core.dispatch(
            AppAction::StandingPrepared {
                name: "ops".into(),
                agent: AgentKind::ClaudeCode,
                launch_flags: vec![],
                remote_control: false,
                result: Ok(crate::ports::standing::PreparedStanding {
                    dir: PathBuf::from("/data/standing/ops"),
                    root: PathBuf::from("/data/standing"),
                    hash: "h1".into(),
                }),
            },
            Clock::at(1_001),
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::RefreshStandingBase { .. })),
            "a first launch has just written the file: {effects:?}"
        );
        let id = core
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| s.name == "ops")
            .map(|s| s.id)
            .expect("record");
        // The first launch through to its spawn, so a restart may run.
        core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Ok(AgentLaunch {
                    item_allow: None,
                    argv: vec!["claude".into()],
                    env: vec![],
                    resume: Some(ResumeHandle::ClaudeCode {
                        session_id: Uuid::new_v4(),
                        transcript: None,
                    }),
                }),
            },
            Clock::at(1_002),
        );
        core.dispatch(AppAction::Spawned { id, result: Ok(()) }, Clock::at(1_003));
        id
    }

    #[test]
    fn restart_refreshes_the_base_before_the_launch() {
        let mut core = loaded(vec![], vec![]).0;
        let id = made(&mut core);
        let effects = core.dispatch(AppAction::RestartSession(id), Clock::at(2_000));
        let refresh = effects.iter().position(|e| {
            matches!(e, Effect::RefreshStandingBase { id: i, agent: AgentKind::ClaudeCode, dir }
                if *i == id && *dir == std::path::Path::new("/data/standing/ops"))
        });
        let prepare = effects
            .iter()
            .position(|e| matches!(e, Effect::PrepareLaunch { .. }));
        assert!(refresh.is_some() && refresh < prepare, "{effects:?}");

        core.dispatch(
            AppAction::StandingBaseRefreshed {
                id,
                result: Ok(Some("h2".into())),
            },
            Clock::at(2_001),
        );
        assert_eq!(state(&core, id).seed_hash.as_deref(), Some("h2"));
        assert_eq!(core.standing_seen_hash(id), Some("h2"));
        assert!(!core.standing_stale(id));
    }

    #[test]
    fn a_failed_refresh_is_reported_and_the_launch_goes_on() {
        let mut core = loaded(vec![], vec![]).0;
        let id = made(&mut core);
        let effects = core.dispatch(AppAction::RestartSession(id), Clock::at(2_000));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::PrepareLaunch { .. }))
        );
        core.dispatch(
            AppAction::StandingBaseRefreshed {
                id,
                result: Err("a symlink".into()),
            },
            Clock::at(2_001),
        );
        assert!(
            core.notice()
                .is_some_and(|n| n.is_error && n.text.contains("a symlink"))
        );
        assert_eq!(state(&core, id).seed_hash.as_deref(), Some("h1"));
    }
}

#[test]
fn a_new_project_lands_in_the_active_space_or_the_first_real_one() {
    let (mut core, ..) = two_spaces();
    let active = core.active_space();
    assert_eq!(core.default_project_space(), Some(active));
    core.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL), Clock::at(1));
    let first = core
        .spaces()
        .iter()
        .map(|s| s.id)
        .find(|id| !id.is_global());
    assert!(first.is_some());
    assert_eq!(core.default_project_space(), first);
}

// --- standing agents' items

mod items {
    use super::*;
    use crate::core::items::{
        AnsweredBy, DETAIL_MAX, DONE_WORD, HistoryKind, ItemState, ItemStore, ItemsThen,
        ListFilter, agent_key, export_text, item_view, list_text, show_text, typed_answer,
        typed_batch,
    };
    use crate::core::{Ask, AskKind, ControlAction};
    use crate::ports::host::SpawnSpec;
    use switchboard_control::{ItemCall, ItemOptionView};

    const TOKEN: &str = "tok";

    /// A loaded core with one running Claude Code standing agent `ops`
    /// whose items file was read empty.
    fn core_with(kind: SessionKind, running_pane: bool) -> (AppCore, RecordId) {
        let p = project("Standing agents");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, kind, 0);
        r.name = "ops".into();
        r.cwd = PathBuf::from("/data/standing/ops");
        r.standing = Some(crate::core::Standing::default());
        r.token_hash = Some(crate::core::token_hash(TOKEN));
        r.activity = Activity::Working;
        let id = r.id;
        w.sessions.push(r);
        let host = if running_pane {
            vec![running(id)]
        } else {
            vec![]
        };
        let (mut core, _) = loaded(vec![w], host);
        core.dispatch(
            AppAction::ItemsLoaded {
                agent: "ops".into(),
                result: Ok(None),
            },
            Clock::at(2),
        );
        (core, id)
    }

    fn question(title: &str) -> ItemCall {
        ItemCall::Open {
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
                    word: "wait".into(),
                    consequence: String::new(),
                    recommended: false,
                },
            ],
            todo: false,
            links: vec![],
            detail: String::new(),
        }
    }

    fn control(core: &mut AppCore, id: RecordId, op: &str, call: ItemCall, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::Control {
                op: op.into(),
                action: ControlAction::ItemCall {
                    id,
                    token: TOKEN.into(),
                    call,
                },
            },
            Clock::at(at),
        )
    }

    /// The one `SaveItems` among `effects`, finished with `result`; the
    /// effects that follow.
    fn finish(core: &mut AppCore, effects: &[Effect], result: Result<(), String>) -> Vec<Effect> {
        let saves: Vec<_> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::SaveItems { agent, store, then } => {
                    Some((agent.clone(), store.clone(), then.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(saves.len(), 1, "{effects:?}");
        let (agent, store, then) = saves.into_iter().next().unwrap();
        core.dispatch(
            AppAction::ItemsSaved {
                agent,
                store,
                result,
                then,
            },
            Clock::at(0),
        )
    }

    /// A call run through its save; the helper's line or the refusal.
    fn call_ok(
        core: &mut AppCore,
        id: RecordId,
        op: &str,
        call: impl Into<ItemCall>,
        at: u64,
    ) -> String {
        let effects = control(core, id, op, call.into(), at);
        if !effects
            .iter()
            .any(|e| matches!(e, Effect::SaveItems { .. }))
        {
            let outcome = core.take_control_outcome(op).expect("outcome");
            return format!("refused: {}", outcome.error.unwrap_or_default());
        }
        finish(core, &effects, Ok(()));
        let outcome = core.take_control_outcome(op).expect("outcome");
        assert_eq!(outcome.error, None);
        outcome.text.expect("text")
    }

    fn store(core: &AppCore) -> ItemStore {
        core.standing_items("ops").cloned().expect("items read")
    }

    fn amend_detail(key: &str, text: &str) -> ItemCall {
        ItemCall::Amend {
            key: key.into(),
            title: None,
            body: None,
            detail: Some(text.into()),
            options: vec![],
            recommend: None,
        }
    }

    fn seen(core: &mut AppCore, key: &str, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::ItemSeen {
                agent: "ops".into(),
                key: key.into(),
            },
            Clock::at(at),
        )
    }

    fn changed(core: &AppCore, key: &str) -> bool {
        let board = core.item_board("ops", Clock::at(99).wall, UNIX_EPOCH);
        board
            .needs_you
            .iter()
            .chain(&board.answered)
            .chain(&board.waiting)
            .find(|r| r.key == key)
            .expect("row")
            .changed
    }

    #[test]
    fn an_amend_marks_an_item_until_the_owner_opens_it() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "o1", question("Merge?"), 10);
        assert!(!changed(&core, "D1"), "a new item is not marked");
        call_ok(&mut core, id, "o2", question("Deploy?"), 11);
        let wait = ItemCall::Wait {
            key: "D2".into(),
            due: Some("2023-11-14T22:14:00Z".into()),
            event: None,
            next: "deploy".into(),
            authorized: true,
            note: None,
            ticket: None,
            host: None,
            what: None,
        };
        call_ok(&mut core, id, "w", wait, 12);
        assert!(
            !changed(&core, "D2"),
            "a wait writes a changed line, not an amend"
        );

        call_ok(&mut core, id, "a1", amend_detail("D1", "# Why\nlong"), 13);
        assert!(changed(&core, "D1"));
        let effects = seen(&mut core, "d1", 14);
        finish(&mut core, &effects, Ok(()));
        assert!(!changed(&core, "D1"));
        assert_eq!(seen(&mut core, "D1", 15), vec![], "nothing left to mark");

        call_ok(&mut core, id, "a2", amend_detail("D1", "shorter"), 16);
        assert!(changed(&core, "D1"), "a further amend marks again");
    }

    #[test]
    fn a_failed_seen_save_keeps_the_mark_and_a_read_only_core_saves_nothing() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "o1", question("Merge?"), 10);
        call_ok(&mut core, id, "a1", amend_detail("D1", "more"), 11);
        let effects = seen(&mut core, "D1", 12);
        finish(&mut core, &effects, Err("disk full".into()));
        assert!(changed(&core, "D1"));
        assert_eq!(store(&core).item("D1").unwrap().seen_history, 0);

        core.read_only = true;
        let effects = seen(&mut core, "D1", 13);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SaveItems { .. })),
            "{effects:?}"
        );
        assert!(changed(&core, "D1"));
    }

    #[test]
    fn closed_items_are_counted_and_listed_newest_first() {
        let (mut core, id) = core_with(agent(), true);
        for (i, title) in ["One", "Two", "Three"].into_iter().enumerate() {
            let at = 10 + i as u64;
            call_ok(&mut core, id, &format!("o{i}"), question(title), at);
        }
        call_ok(&mut core, id, "o3", question("Open"), 13);
        // The wall clock moves in whole seconds.
        for (key, at) in [("D2", 20_000), ("D1", 30_000), ("D3", 40_000)] {
            let done = ItemCall::Done {
                key: key.into(),
                note: None,
            };
            call_ok(&mut core, id, key, done, at);
        }
        let board = core.item_board("ops", Clock::at(50_000).wall, Clock::at(25_000).wall);
        assert_eq!(board.closed, 3);
        assert_eq!(board.done_today, 2);
        let keys: Vec<&str> = core
            .closed_items("ops", 10)
            .iter()
            .map(|i| i.key.as_str())
            .collect();
        assert_eq!(keys, ["D3", "D1", "D2"]);
        assert_eq!(core.closed_items("ops", 2).len(), 2);
        assert!(core.closed_items("nobody", 2).is_empty());
    }

    mod reply_fit {
        use crate::core::items::{ITEMS_BODY_BUDGET, fit_items_reply};
        use serde_json::{Value, json};
        use switchboard_control::{ItemHistoryView, ItemOptionView, ItemView};

        /// An item closed at `closed_ms`, or open, with two history lines.
        fn item(key: &str, closed_ms: Option<u64>, body: &str, detail: &str) -> ItemView {
            let line = |at_ms: u64, text: &str| ItemHistoryView {
                at_ms,
                kind: "note".into(),
                text: text.into(),
            };
            ItemView {
                key: key.into(),
                parent: None,
                state: if closed_ms.is_some() {
                    "done"
                } else {
                    "needs_answer"
                }
                .into(),
                title: format!("{key} \"title\""),
                body: body.into(),
                options: vec![ItemOptionView {
                    word: "go".into(),
                    consequence: "it goes".into(),
                    recommended: true,
                }],
                waits_on: None,
                due: false,
                answer: None,
                history: vec![line(1, &"h".repeat(300)), line(9, &"i".repeat(300))],
                links: vec![],
                opened_ms: 1,
                closed_ms,
                detail: detail.into(),
                detail_left_out: 0,
                history_left_out: 0,
                detail_shortened: 0,
                body_shortened: 0,
            }
        }

        fn reply(items: &[ItemView]) -> Value {
            json!({"agent": "ops", "version": 3, "items": items})
        }

        fn size(value: &Value) -> usize {
            value.to_string().len()
        }

        fn items(body: &Value) -> Vec<ItemView> {
            serde_json::from_value(body["items"].clone()).unwrap()
        }

        /// The fit of `of` at `budget`, checked to be within it.
        fn fitted(of: &[ItemView], budget: usize) -> (Value, Vec<ItemView>) {
            let mut body = reply(of);
            assert!(fit_items_reply(&mut body, budget));
            assert!(size(&body) <= budget, "{} over {budget}", size(&body));
            let items = items(&body);
            (body, items)
        }

        /// Multi-byte, quoted and control characters, which serialize
        /// longer than they read.
        fn awkward(n: usize) -> String {
            "é\"漢\\\n\u{1}\u{7f}🦀\t".repeat(n)
        }

        #[test]
        fn a_reply_within_the_budget_is_not_touched() {
            let before = reply(&[
                item("D1", Some(5), "b", "d"),
                item("D2", None, "b", &awkward(50)),
            ]);
            let mut body = before.clone();
            assert!(fit_items_reply(&mut body, size(&before)));
            assert_eq!(body.to_string(), before.to_string());
            assert!(fit_items_reply(&mut body, ITEMS_BODY_BUDGET));
            assert_eq!(body.to_string(), before.to_string());
        }

        #[test]
        fn over_it_the_oldest_closed_go_first_and_are_counted() {
            let long = awkward(50);
            let mut all = vec![
                item("D1", Some(30), "b", &long),
                item("D2", None, "b", &long),
                item("D3", Some(10), "b", &long),
                item("D4", Some(20), "b", &long),
                item("D5", None, "b", &long),
            ];
            // Masking can rewrite a state, which must not move an item
            // between open and closed.
            all[1].state = "<A>".into();
            all[2].state = "needs_answer".into();
            let whole = size(&reply(&all));
            let (body, kept) = fitted(&all, whole - 1);
            assert_eq!(body["closed_left_out"], 1);
            assert_eq!(
                kept,
                [
                    all[0].clone(),
                    all[1].clone(),
                    all[3].clone(),
                    all[4].clone()
                ]
            );
            // One more item's worth over, the next oldest goes too.
            let one = serde_json::to_vec(&all[2]).unwrap().len();
            let (body, kept) = fitted(&all, whole - one - 1);
            assert_eq!(body["closed_left_out"], 2);
            assert_eq!(kept, [all[0].clone(), all[1].clone(), all[4].clone()]);
            assert_eq!(body["agent"], "ops");
            assert_eq!(body["version"], 3);
        }

        #[test]
        fn open_items_alone_over_it_lose_history_then_detail_then_body() {
            let (short, long) = (awkward(3), awkward(400));
            let all = [
                item("D1", None, &awkward(100), &long),
                item("D2", Some(7), "gone", &long),
                item("D3", None, "b", &short),
                item("D4", None, &awkward(60), &awkward(300)),
            ];
            let open = [&all[0], &all[2], &all[3]];
            let whole = size(&reply(&open.map(Clone::clone)));
            let same_but_for_cuts = |kept: &[ItemView]| {
                assert_eq!(kept.len(), open.len());
                for (k, o) in kept.iter().zip(open) {
                    assert_eq!((&k.key, &k.title, &k.state), (&o.key, &o.title, &o.state));
                    assert_eq!(k.options, o.options);
                    assert!(o.detail.starts_with(&k.detail), "{}", k.key);
                    assert!(o.body.starts_with(&k.body), "{}", k.key);
                    let cut = |a: &str, b: &str| (a.chars().count() - b.chars().count()) as u64;
                    assert_eq!(k.detail_shortened, cut(&o.detail, &k.detail));
                    assert_eq!(k.body_shortened, cut(&o.body, &k.body));
                    assert_eq!(
                        k.history_left_out,
                        (o.history.len() - k.history.len()) as u64
                    );
                }
            };

            // A little over: every closed item and the oldest line of
            // some items, with each text whole.
            let (body, kept) = fitted(&all, whole - 1);
            assert_eq!(body["closed_left_out"], 1);
            same_but_for_cuts(&kept);
            let left: Vec<u64> = kept.iter().map(|i| i.history_left_out).collect();
            assert_eq!(left, [1, 0, 0], "the oldest line of all first");
            assert_eq!(kept[0].history[0].at_ms, 9);
            assert!(kept.iter().all(|i| i.detail_shortened == 0));

            // Further: no history, the long details cut alike, the short
            // one whole, the bodies whole.
            let (_, kept) = fitted(&all, whole - 5_000);
            same_but_for_cuts(&kept);
            assert!(kept.iter().all(|i| i.history.is_empty()));
            assert_eq!(kept[1].detail, short);
            assert!(kept[0].detail_shortened > 0 && kept[2].detail_shortened > 0);
            assert_eq!(kept[0].detail, kept[2].detail, "one size for both");
            assert!(kept.iter().all(|i| i.body_shortened == 0));

            // Further still: no detail, and the long bodies cut.
            let bare: Vec<ItemView> = open
                .iter()
                .map(|o| ItemView {
                    history: vec![],
                    detail: String::new(),
                    ..(*o).clone()
                })
                .collect();
            let (_, kept) = fitted(&all, size(&reply(&bare)) - 200);
            same_but_for_cuts(&kept);
            assert!(kept.iter().all(|i| i.detail.is_empty()));
            assert!(kept[0].body_shortened > 0);
            assert_eq!(kept[1].body, "b");
        }

        /// The cut is the largest that fits, whatever the budget: no
        /// result is over it, and little room is left unused.
        #[test]
        fn every_budget_is_kept_to_and_used() {
            let all: Vec<ItemView> = (0..4_usize)
                .map(|n| item(&format!("D{n}"), None, &awkward(30), &awkward(40 * n)))
                .collect();
            let whole = size(&reply(&all));
            let bare = 4 * 400;
            for budget in (bare..whole).step_by(97) {
                let (body, _) = fitted(&all, budget);
                // A line of history, or the marks' room and part of a
                // character an item.
                assert!(size(&body) + 800 > budget, "{} of {budget}", size(&body));
            }
        }

        #[test]
        fn what_no_cut_can_fit_keeps_every_open_item() {
            let all = [item("D1", None, "b", "d"), item("D2", None, "b", "d")];
            let mut body = reply(&all);
            assert!(fit_items_reply(&mut body, 100));
            assert!(size(&body) > 100);
            let kept = items(&body);
            assert_eq!(kept.len(), 2);
            assert_eq!(kept[0].title, all[0].title);
            assert_eq!(kept[0].options, all[0].options);
        }

        #[test]
        fn items_that_do_not_read_back_leave_the_body_as_it_was() {
            let mut bad = reply(&[
                item("D1", Some(5), "b", &awkward(50)),
                item("D2", None, "b", "d"),
            ]);
            bad["items"][1]["title"] = json!(7);
            for before in [bad, json!({"agent": "ops"}), json!({"items": "x"})] {
                let mut body = before.clone();
                assert!(!fit_items_reply(&mut body, 4));
                assert_eq!(body, before);
            }
        }
    }

    #[test]
    fn the_card_history_names_every_line() {
        use crate::core::items::card_history;
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "o1", question("Merge?"), 10);
        // A store written before items kept an opening line.
        let mut old = store(&core).item("D1").unwrap().clone();
        old.history.clear();
        let lines: Vec<String> = card_history(&old).into_iter().map(|(_, l)| l).collect();
        assert_eq!(lines, ["opened: Merge?"]);

        let effects = core.dispatch(
            AppAction::ItemAnswer {
                agent: "ops".into(),
                key: "D1".into(),
                word: "merge".into(),
            },
            Clock::at(20),
        );
        finish(&mut core, &effects, Ok(()));
        let done = ItemCall::Done {
            key: "D1".into(),
            note: Some("merged in 4f2".into()),
        };
        call_ok(&mut core, id, "d", done, 30);
        let item = store(&core).item("D1").unwrap().clone();
        let history = card_history(&item);
        let lines: Vec<&str> = history.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(
            lines,
            [
                "opened: Merge?",
                "answered: tapped \"merge\"",
                "carried out \"merge\"",
                "done: merged in 4f2",
            ]
        );
        assert_eq!(history[0].0, Clock::at(10).wall);
    }

    #[test]
    fn an_item_lives_from_question_to_done_with_its_history_in_order() {
        let (mut core, id) = core_with(agent(), true);
        // Between turns, so the line is typed as soon as it is saved.
        core.session_mut(id).unwrap().activity = Activity::Idle;
        assert_eq!(call_ok(&mut core, id, "o1", question("Merge?"), 10), "D1");
        // The tap: recorded first, typed after the record is on disk.
        let effects = core.dispatch(
            AppAction::ItemAnswer {
                agent: "ops".into(),
                key: "d1".into(),
                word: "merge".into(),
            },
            Clock::at(20),
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SendAnswer { .. })),
            "{effects:?}"
        );
        let sent = finish(&mut core, &effects, Ok(()));
        assert_eq!(
            sent,
            vec![Effect::SendAnswer {
                host: HostId(id.host_name()),
                text: "d1 merge".into(),
            }]
        );
        // The agent reads the typed line and is told it is recorded.
        let again = call_ok(
            &mut core,
            id,
            "o2",
            ItemCall::Answer {
                key: "D1".into(),
                words: "merge".into(),
            },
            30,
        );
        assert!(again.contains("already recorded as tapped"), "{again}");
        let waited = call_ok(
            &mut core,
            id,
            "o3",
            ItemCall::Wait {
                key: "d1".into(),
                due: Some("2023-11-14T22:14:00Z".into()),
                event: None,
                next: "merge it".into(),
                authorized: true,
                note: None,
                ticket: None,
                host: None,
                what: None,
            },
            40,
        );
        assert_eq!(waited, "D1 waiting");
        let item = store(&core).item("D1").cloned().unwrap();
        assert_eq!(item.state, ItemState::Waiting);
        assert_eq!(item.answer, None, "the wait carried the answer out");
        assert_eq!(
            call_ok(
                &mut core,
                id,
                "o4",
                ItemCall::Done {
                    key: "D1".into(),
                    note: None
                },
                50
            ),
            "D1 done"
        );
        let item = store(&core).item("D1").cloned().unwrap();
        let kinds: Vec<HistoryKind> = item.history.iter().map(|h| h.kind).collect();
        assert_eq!(
            kinds,
            vec![
                HistoryKind::Asked,
                HistoryKind::Answered,
                HistoryKind::CarriedOut,
                HistoryKind::Changed,
                HistoryKind::Changed,
            ]
        );
        assert_eq!(item.state, ItemState::Done);
        assert!(item.closed_at.is_some());
    }

    #[test]
    fn a_key_is_never_issued_twice_after_a_drop_or_a_reload() {
        let (mut core, id) = core_with(agent(), true);
        assert_eq!(call_ok(&mut core, id, "a", question("one"), 10), "D1");
        assert_eq!(
            call_ok(
                &mut core,
                id,
                "b",
                ItemCall::Drop {
                    key: "D1".into(),
                    note: None
                },
                11
            ),
            "D1 dropped"
        );
        assert_eq!(call_ok(&mut core, id, "c", question("two"), 12), "D2");
        // A child takes its parent's counter, which also only goes up.
        let sub = ItemCall::Open {
            parent: Some("d2".into()),
            title: "child".into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        };
        assert_eq!(call_ok(&mut core, id, "d", sub.clone(), 13), "D2.1");
        assert_eq!(
            call_ok(
                &mut core,
                id,
                "e",
                ItemCall::Drop {
                    key: "D2.1".into(),
                    note: None
                },
                14
            ),
            "D2.1 dropped"
        );
        assert_eq!(call_ok(&mut core, id, "f", sub, 15), "D2.2");
        // The file as saved, read by a fresh core.
        let saved = store(&core);
        let (mut fresh, id2) = core_with(agent(), true);
        fresh.dispatch(
            AppAction::ItemsLoaded {
                agent: "ops".into(),
                result: Ok(Some(saved)),
            },
            Clock::at(3),
        );
        assert_eq!(call_ok(&mut fresh, id2, "g", question("three"), 20), "D3");
    }

    fn todo(title: &str) -> ItemCall {
        ItemCall::Open {
            parent: None,
            title: title.into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        }
    }

    fn send(core: &mut AppCore, answers: &[(&str, &str)], at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::ItemsSend {
                agent: "ops".into(),
                answers: answers
                    .iter()
                    .map(|(k, w)| ((*k).to_owned(), (*w).to_owned()))
                    .collect(),
                own: Vec::new(),
                message: None,
            },
            Clock::at(at),
        )
    }

    fn typed(effects: &[Effect]) -> Vec<String> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::SendAnswer { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// `standing.answer` from a paired device, as the remote port sends it.
    fn answer_items(
        core: &mut AppCore,
        op: &str,
        agent: &str,
        answers: &[(&str, &str)],
        own: &[(&str, &str)],
        at: u64,
    ) -> Vec<Effect> {
        let pairs = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(k, w)| ((*k).to_owned(), (*w).to_owned()))
                .collect()
        };
        core.dispatch(
            AppAction::Control {
                op: op.into(),
                action: ControlAction::AnswerItems {
                    agent: agent.into(),
                    answers: pairs(answers),
                    own: pairs(own),
                },
            },
            Clock::at(at),
        )
    }

    #[test]
    fn a_remote_answer_is_recorded_as_tapped_and_typed() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        let effects = answer_items(&mut core, "r1", "ops", &[("D1", "merge")], &[], 20);
        let sent = finish(&mut core, &effects, Ok(()));
        assert_eq!(
            sent,
            vec![Effect::SendAnswer {
                host: HostId(id.host_name()),
                text: "d1 merge".into(),
            }]
        );
        let outcome = core.take_control_outcome("r1").expect("outcome");
        assert_eq!(outcome.error, None);
        let item = store(&core);
        let answer = item.item("D1").unwrap().answer.as_ref().unwrap();
        assert_eq!(answer.by, AnsweredBy::Tapped);
    }

    #[test]
    fn a_remote_answer_that_cannot_be_taken_is_refused_and_nothing_is_saved() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(
            &mut core,
            id,
            "b",
            ItemCall::Answer {
                key: "D1".into(),
                words: "wait".into(),
            },
            11,
        );
        for (op, agent, answers, own, why) in [
            (
                "r1",
                "ops",
                &[("D1", "merge")][..],
                &[][..],
                "already answered",
            ),
            (
                "r2",
                "nobody",
                &[("D1", "merge")][..],
                &[][..],
                "no such standing agent",
            ),
            ("r3", "ops", &[][..], &[("D1", "  ")][..], "nothing to send"),
        ] {
            let effects = answer_items(&mut core, op, agent, answers, own, 20);
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e, Effect::SaveItems { .. } | Effect::SendAnswer { .. })),
                "{op}: {effects:?}"
            );
            let error = core.take_control_outcome(op).unwrap().error.unwrap();
            assert!(error.contains(why), "{op}: {error}");
        }
        assert!(
            core.notices.iter().all(|n| !n.is_error),
            "the window stays quiet"
        );
    }

    #[test]
    fn a_failed_save_of_a_remote_answer_is_its_reply() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        let effects = answer_items(&mut core, "r1", "ops", &[("D1", "merge")], &[], 20);
        let after = finish(&mut core, &effects, Err("disk full".into()));
        assert!(typed(&after).is_empty(), "{after:?}");
        let error = core.take_control_outcome("r1").unwrap().error.unwrap();
        assert!(error.contains("items not saved: disk full"), "{error}");
        assert!(store(&core).item("D1").unwrap().answer.is_none());
        assert!(
            core.notices.iter().all(|n| !n.is_error),
            "the window stays quiet"
        );
    }

    #[test]
    fn a_batch_is_saved_once_then_typed_as_one_line() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", todo("Rotate the key"), 11);
        let effects = send(&mut core, &[("D1", "merge"), ("D2", "done")], 20);
        assert!(typed(&effects).is_empty(), "{effects:?}");
        let sent = finish(&mut core, &effects, Ok(()));
        assert_eq!(
            sent,
            vec![Effect::SendAnswer {
                host: HostId(id.host_name()),
                text: "d1 merge, d2 done".into(),
            }]
        );
        let after = store(&core);
        for key in ["D1", "D2"] {
            let item = after.item(key).unwrap();
            assert_eq!(item.answer.as_ref().unwrap().by, AnsweredBy::Tapped);
            let answered = item
                .history
                .iter()
                .filter(|h| h.kind == HistoryKind::Answered)
                .count();
            assert_eq!(answered, 1, "{key}");
        }
        assert!(!core.item_board("ops", Clock::at(21).wall, UNIX_EPOCH).held);
    }

    #[test]
    fn one_answer_that_cannot_be_taken_refuses_the_batch() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", question("Ship?"), 11);
        call_ok(&mut core, id, "c", todo("Renew"), 12);
        call_ok(
            &mut core,
            id,
            "d",
            ItemCall::Answer {
                key: "D2".into(),
                words: "wait".into(),
            },
            13,
        );
        call_ok(
            &mut core,
            id,
            "e",
            ItemCall::Done {
                key: "D3".into(),
                note: None,
            },
            14,
        );
        let before = store(&core);
        for (answers, named) in [
            (vec![("D1", "merge"), ("D2", "merge")], "D2"),
            (vec![("D1", "merge"), ("D3", "done")], "D3"),
            (vec![("D1", "merge"), ("D1", "wait")], "D1"),
            (vec![("D1", "a,b")], "D1"),
            (vec![("D1", "nope")], "D1"),
        ] {
            let effects = send(&mut core, &answers, 20);
            assert!(effects.is_empty(), "{answers:?}: {effects:?}");
            assert_eq!(store(&core), before, "{answers:?}");
            let notice = core.notices().last().expect("notice");
            assert!(notice.is_error, "{answers:?}");
            assert!(
                notice.text.starts_with(&format!("{named} not sent")),
                "{answers:?}: {}",
                notice.text
            );
            assert!(notice.text.contains("nothing was sent"), "{}", notice.text);
        }
        // Nothing to send does nothing.
        assert!(send(&mut core, &[], 21).is_empty());
    }

    #[test]
    fn a_send_mid_turn_is_held_until_the_stop() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", question("Ship?"), 11);
        let effects = send(&mut core, &[("D1", "merge")], 20);
        let after = finish(&mut core, &effects, Ok(()));
        assert!(typed(&after).is_empty(), "{after:?}");
        assert!(store(&core).item("D1").unwrap().answer.is_some());
        let board = core.item_board("ops", Clock::at(21).wall, UNIX_EPOCH);
        assert!(board.held);
        assert_eq!(board.answered[0].key, "D1");
        // A second send while held joins the same line.
        let effects = send(&mut core, &[("D2", "wait")], 22);
        let after = finish(&mut core, &effects, Ok(()));
        assert!(typed(&after).is_empty(), "{after:?}");
        let stop = EventKind::Stopped {
            last_message: None,
            pending: None,
        };
        let at_stop = core.dispatch(hook(id, stop.clone(), 30_000), Clock::at(30_000));
        assert_eq!(typed(&at_stop), vec!["d1 merge, d2 wait".to_owned()]);
        assert!(
            !core
                .item_board("ops", Clock::at(31_000).wall, UNIX_EPOCH)
                .held
        );
        // Sent once: neither the next turn's end nor a host list repeats it.
        core.dispatch(
            hook(id, EventKind::PromptSubmitted, 35_000),
            Clock::at(35_000),
        );
        let again = core.dispatch(hook(id, stop, 40_000), Clock::at(40_000));
        assert!(typed(&again).is_empty(), "{again:?}");
        let listed = core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(41_000));
        assert!(typed(&listed).is_empty(), "{listed:?}");
    }

    /// The owner's answer to an ask, typed at a host list, refused at the
    /// dialog: back on the record, then typed once after the dialog goes.
    #[test]
    fn an_answer_refused_at_the_dialog_goes_once_it_is_gone() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        core.dispatch(AppAction::PaneDialogSeen { id, seen: true }, Clock::at(5));
        let ask = Ask {
            answer: Some("yes".into()),
            kind: AskKind::Confirm,
            ..Ask::note("go?", Clock::at(6).wall)
        };
        core.session_mut(id).unwrap().asking = Some(ask.clone());
        let listed = |core: &mut AppCore, at| {
            typed(&core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(at)))
        };
        assert!(listed(&mut core, 10_000).is_empty(), "waits while marked");
        core.dispatch(
            AppAction::PaneDialogSeen { id, seen: false },
            Clock::at(11_000),
        );
        let first = listed(&mut core, 12_000);
        assert_eq!(first.len(), 1);
        assert_eq!(core.session(id).unwrap().asking, None);
        // The write lane found the dialog after all.
        let effects = core.dispatch(
            AppAction::SendBlocked {
                id,
                text: first[0].clone(),
                queued: true,
            },
            Clock::at(12_100),
        );
        assert!(saves(&effects) > 0, "the ask is saved back");
        assert_eq!(core.session(id).unwrap().asking, Some(ask));
        assert!(listed(&mut core, 13_000).is_empty(), "marked again");
        core.dispatch(
            AppAction::PaneDialogSeen { id, seen: false },
            Clock::at(14_000),
        );
        assert_eq!(listed(&mut core, 15_000), first);
        assert!(listed(&mut core, 16_000).is_empty(), "sent once");
    }

    /// A later write of a delivered answer's words, refused at the
    /// dialog, is not that answer: the ask stays cleared.
    #[test]
    fn a_refused_write_does_not_bring_back_a_delivered_answer() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        core.session_mut(id).unwrap().asking = Some(Ask {
            answer: Some("yes".into()),
            kind: AskKind::Confirm,
            ..Ask::note("go?", Clock::at(6).wall)
        });
        let delivered =
            typed(&core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(10_000)));
        assert_eq!(delivered.len(), 1);
        core.dispatch(
            AppAction::SendBlocked {
                id,
                text: delivered[0].clone(),
                queued: false,
            },
            Clock::at(11_000),
        );
        assert_eq!(core.session(id).unwrap().asking, None);
    }

    /// Held item answers wait while the pane is marked; one refused at
    /// the dialog goes back ahead of a newer send and both go together.
    #[test]
    fn held_items_refused_at_the_dialog_go_once_it_is_gone() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", question("Ship?"), 11);
        core.dispatch(AppAction::PaneDialogSeen { id, seen: true }, Clock::at(15));
        let effects = send(&mut core, &[("D1", "merge")], 20);
        assert!(typed(&finish(&mut core, &effects, Ok(()))).is_empty());
        assert!(core.item_board("ops", Clock::at(21).wall, UNIX_EPOCH).held);
        core.dispatch(AppAction::PaneDialogSeen { id, seen: false }, Clock::at(30));
        let listed = |core: &mut AppCore, at| {
            typed(&core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(at)))
        };
        assert_eq!(listed(&mut core, 1_000), ["d1 merge"]);
        core.dispatch(
            AppAction::SendBlocked {
                id,
                text: "d1 merge".into(),
                queued: true,
            },
            Clock::at(1_100),
        );
        assert!(
            core.item_board("ops", Clock::at(1_200).wall, UNIX_EPOCH)
                .held
        );
        let effects = send(&mut core, &[("D2", "wait")], 1_300);
        assert!(typed(&finish(&mut core, &effects, Ok(()))).is_empty());
        core.dispatch(
            AppAction::PaneDialogSeen { id, seen: false },
            Clock::at(2_000),
        );
        assert_eq!(listed(&mut core, 3_000), ["d1 merge, d2 wait"]);
        assert!(listed(&mut core, 4_000).is_empty(), "sent once");
    }

    #[test]
    fn an_answered_ask_goes_out_first_and_the_held_line_waits_for_the_next_stop() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        let effects = send(&mut core, &[("D1", "merge")], 20);
        finish(&mut core, &effects, Ok(()));
        core.session_mut(id).unwrap().asking = Some(Ask {
            answer: Some("yes".into()),
            kind: AskKind::Confirm,
            ..Ask::note("go?", Clock::at(21).wall)
        });
        let stop = EventKind::Stopped {
            last_message: None,
            pending: None,
        };
        let first = core.dispatch(hook(id, stop.clone(), 30_000), Clock::at(30_000));
        assert_eq!(typed(&first).len(), 1, "{first:?}");
        assert!(!typed(&first)[0].contains("d1 merge"), "{first:?}");
        assert!(
            core.item_board("ops", Clock::at(31_000).wall, UNIX_EPOCH)
                .held
        );
        // A host list before the answer's prompt event is read must not
        // type the line behind the answer.
        let early = core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(32_000));
        assert!(typed(&early).is_empty(), "{early:?}");
        // The answer starts a turn; its own end types the line.
        core.dispatch(
            hook(id, EventKind::PromptSubmitted, 35_000),
            Clock::at(35_000),
        );
        let second = core.dispatch(hook(id, stop, 40_000), Clock::at(40_000));
        assert_eq!(typed(&second), vec!["d1 merge".to_owned()]);
    }

    /// While the server restarts the pane still reads as running: a held
    /// line and an answered ask stay where they are, and a new send is
    /// refused with nothing stored.
    #[test]
    fn nothing_held_is_typed_while_the_server_restarts() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", question("Ship?"), 11);
        let effects = send(&mut core, &[("D1", "merge")], 20);
        finish(&mut core, &effects, Ok(()));
        core.session_mut(id).unwrap().asking = Some(Ask {
            answer: Some("yes".into()),
            kind: AskKind::Confirm,
            ..Ask::note("go?", Clock::at(21).wall)
        });
        core.dispatch(AppAction::RestartHost, Clock::at(25));
        let stop = EventKind::Stopped {
            last_message: None,
            pending: None,
        };
        let at_stop = core.dispatch(hook(id, stop, 30_000), Clock::at(30_000));
        assert!(typed(&at_stop).is_empty(), "{at_stop:?}");
        assert!(core.session(id).unwrap().asking.is_some());
        assert!(
            core.item_board("ops", Clock::at(31_000).wall, UNIX_EPOCH)
                .held
        );
        assert!(send(&mut core, &[("D2", "wait")], 32_000).is_empty());
        assert!(store(&core).item("D2").unwrap().answer.is_none());
    }

    #[test]
    fn a_held_line_whose_pane_is_gone_is_dropped_and_the_answers_stay() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        let effects = send(&mut core, &[("D1", "merge")], 20);
        finish(&mut core, &effects, Ok(()));
        let listed = core.dispatch(AppAction::HostListed(vec![]), Clock::at(30));
        assert!(typed(&listed).is_empty(), "{listed:?}");
        let notice = core.notice().expect("notice");
        assert!(notice.text.contains("not running"), "{}", notice.text);
        assert!(!core.item_board("ops", Clock::at(31).wall, UNIX_EPOCH).held);
        assert!(store(&core).item("D1").unwrap().answer.is_some());
        // A pane at a prompt and a Codex pane refuse a send outright.
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        core.session_mut(id).unwrap().activity = Activity::WaitingOnYou;
        assert!(send(&mut core, &[("D1", "merge")], 20).is_empty());
        let (mut core, id) = core_with(codex(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        assert!(send(&mut core, &[("D1", "merge")], 20).is_empty());
        assert!(store(&core).item("D1").unwrap().answer.is_none());
    }

    #[test]
    fn a_staged_answer_waits_out_a_disabled_option_and_goes_with_its_row() {
        use crate::core::items::{SendBlock, Staged, StagedSend};
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", question("Ship?"), 11);
        let mut staged = Staged::new();
        staged.insert(("ops".into(), "D2".into()), "wait".into());
        staged.insert(("ops".into(), "D1".into()), "merge".into());
        staged.insert(("other".into(), "D1".into()), "merge".into());
        let board = |core: &AppCore| core.item_board("ops", Clock::at(20).wall, UNIX_EPOCH);
        let both = vec![("D1".into(), "merge".into()), ("D2".into(), "wait".into())];
        let refused = |core: &AppCore| core.item_send_blocked("ops", &both, &[], None).err();
        let on_d1 = |why: &str| {
            Some(SendBlock {
                key: Some("D1".into()),
                why: why.into(),
            })
        };
        // At a prompt the draft is kept and the first key blocks the Send.
        core.session_mut(id).unwrap().activity = Activity::WaitingOnYou;
        assert_eq!(
            board(&core).staged_answers("ops", &mut staged, &mut Staged::new()),
            StagedSend {
                answers: both.clone(),
                ..StagedSend::default()
            }
        );
        assert_eq!(refused(&core), on_d1("at a prompt"));
        assert_eq!(staged.len(), 3);
        // Not running: still kept.
        core.dispatch(AppAction::HostListed(vec![]), Clock::at(21));
        let send = board(&core).staged_answers("ops", &mut staged, &mut Staged::new());
        assert_eq!(send.answers, both);
        assert_eq!(refused(&core), on_d1("not running"));
        // Running between turns again: nothing blocks.
        core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(22));
        core.session_mut(id).unwrap().activity = Activity::Idle;
        assert_eq!(refused(&core), None);
        // A row answered elsewhere, and a word no longer offered, go.
        call_ok(
            &mut core,
            id,
            "c",
            ItemCall::Answer {
                key: "D1".into(),
                words: "wait".into(),
            },
            23,
        );
        staged.insert(("ops".into(), "D2".into()), "gone".into());
        let send = board(&core).staged_answers("ops", &mut staged, &mut Staged::new());
        assert_eq!(send, StagedSend::default());
        assert_eq!(staged.len(), 1, "another agent's draft stays: {staged:?}");
    }

    /// An `ItemsSend` with own-words answers and a message.
    fn send_all(
        core: &mut AppCore,
        answers: &[(&str, &str)],
        own: &[(&str, &str)],
        message: Option<&str>,
        at: u64,
    ) -> Vec<Effect> {
        let pairs = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(k, w)| ((*k).to_owned(), (*w).to_owned()))
                .collect()
        };
        core.dispatch(
            AppAction::ItemsSend {
                agent: "ops".into(),
                answers: pairs(answers),
                own: pairs(own),
                message: message.map(str::to_owned),
            },
            Clock::at(at),
        )
    }

    fn typed_prompts(effects: &[Effect]) -> Vec<String> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::SendTyped { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn returned(effects: &[Effect]) -> Vec<(String, String)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::ReturnItemMessage { agent, text } => Some((agent.clone(), text.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn answers_and_a_message_are_typed_as_one_prompt_and_the_message_is_not_stored() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", question("Ship?"), 11);
        let effects = send_all(
            &mut core,
            &[("D1", "merge")],
            &[("D2", "  ship it,\nbut not\r\n on Friday ")],
            Some("I am out after three.\r\n\r\nLeave the rest for Monday.\n"),
            20,
        );
        assert!(typed_prompts(&effects).is_empty(), "{effects:?}");
        let sent = finish(&mut core, &effects, Ok(()));
        assert_eq!(
            sent,
            vec![Effect::SendTyped {
                host: HostId(id.host_name()),
                text: "d1 merge\nd2 other: ship it, but not on Friday\nOwner message: I am out after three.\n\nLeave the rest for Monday.".into(),
            }]
        );
        let after = store(&core);
        let d2 = after.item("D2").unwrap();
        let answer = d2.answer.as_ref().unwrap();
        assert_eq!(answer.words, "ship it, but not on Friday");
        assert_eq!(answer.by, AnsweredBy::Tapped);
        assert_eq!(
            d2.history.last().unwrap().text,
            "other \"ship it, but not on Friday\""
        );
        let json = serde_json::to_string(&after).unwrap();
        assert!(!json.contains("out after three"), "{json}");
    }

    #[test]
    fn a_held_send_joins_a_second_words_own_lines_and_messages_in_order() {
        let (mut core, id) = core_with(agent(), true);
        for (op, title) in [
            ("a", "One?"),
            ("b", "Two?"),
            ("c", "Three?"),
            ("d", "Four?"),
        ] {
            call_ok(&mut core, id, op, question(title), 10);
        }
        let first = send_all(
            &mut core,
            &[("D1", "merge")],
            &[("D3", "x, y")],
            Some("first"),
            20,
        );
        assert!(typed_prompts(&finish(&mut core, &first, Ok(()))).is_empty());
        assert!(core.item_board("ops", Clock::at(21).wall, UNIX_EPOCH).held);
        let second = send_all(
            &mut core,
            &[("D2", "wait")],
            &[("D4", "z")],
            Some("second"),
            22,
        );
        assert!(typed_prompts(&finish(&mut core, &second, Ok(()))).is_empty());
        let stop = EventKind::Stopped {
            last_message: None,
            pending: None,
        };
        let at_stop = core.dispatch(hook(id, stop, 30_000), Clock::at(30_000));
        assert_eq!(
            typed_prompts(&at_stop),
            vec![
                "d1 merge, d2 wait\nd3 other: x, y\nd4 other: z\nOwner message: first\nOwner message: second"
                    .to_owned()
            ]
        );
        assert!(typed(&at_stop).is_empty(), "{at_stop:?}");
    }

    #[test]
    fn a_message_alone_saves_nothing_and_is_refused_for_codex_or_at_a_prompt() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        let effects = send_all(&mut core, &[], &[], Some("hello"), 20);
        assert_eq!(
            effects,
            vec![Effect::SendTyped {
                host: HostId(id.host_name()),
                text: "Owner message: hello".into(),
            }]
        );
        // Blank is nothing.
        assert!(send_all(&mut core, &[], &[("D1", "  ")], Some(" \n "), 21).is_empty());
        core.session_mut(id).unwrap().activity = Activity::WaitingOnYou;
        let back = vec![("ops".to_owned(), "hello".to_owned())];
        assert_eq!(
            returned(&send_all(&mut core, &[], &[], Some("hello"), 22)),
            back
        );
        assert!(core.notice().unwrap().text.contains("at a prompt"));
        let (mut core, _) = core_with(codex(), true);
        assert_eq!(
            returned(&send_all(&mut core, &[], &[], Some("hello"), 20)),
            back
        );
        assert!(core.notice().unwrap().text.contains("Codex"));
    }

    #[test]
    fn a_message_not_typed_goes_back_to_the_card() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        let effects = send_all(&mut core, &[("D1", "merge")], &[], Some("keep me"), 20);
        let after = finish(&mut core, &effects, Err("disk full".into()));
        assert_eq!(returned(&after), vec![("ops".into(), "keep me".into())]);
        assert!(store(&core).item("D1").unwrap().answer.is_none());
        // Held mid-turn, then the pane goes.
        let effects = send_all(&mut core, &[("D1", "merge")], &[], Some("again"), 21);
        finish(&mut core, &effects, Ok(()));
        let more = send_all(&mut core, &[], &[], Some("and this"), 22);
        assert!(more.is_empty(), "{more:?}");
        let listed = core.dispatch(AppAction::HostListed(vec![]), Clock::at(30));
        assert_eq!(
            returned(&listed),
            vec![("ops".into(), "again\n\nand this".into())]
        );
        assert!(store(&core).item("D1").unwrap().answer.is_some());
    }

    #[test]
    fn a_held_message_waits_out_a_server_restart_and_then_goes_back() {
        use crate::core::action::HOST_RESTARTING;
        let (mut core, id) = core_with(agent(), true);
        assert!(send_all(&mut core, &[], &[], Some("after lunch"), 20).is_empty());
        assert!(core.item_board("ops", Clock::at(21).wall, UNIX_EPOCH).held);
        core.dispatch(AppAction::RestartHost, Clock::at(30));
        // Nothing new is taken, its message goes back to the box, and
        // the held one is not typed.
        let refused = send_all(&mut core, &[], &[], Some("more"), 31);
        assert_eq!(returned(&refused), vec![("ops".into(), "more".into())]);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(core.notice().unwrap().text.contains(HOST_RESTARTING));
        let stop = EventKind::Stopped {
            last_message: None,
            pending: None,
        };
        let at_stop = core.dispatch(hook(id, stop, 40), Clock::at(40));
        assert!(typed_prompts(&at_stop).is_empty(), "{at_stop:?}");
        assert!(returned(&at_stop).is_empty(), "{at_stop:?}");
        assert!(core.item_board("ops", Clock::at(41).wall, UNIX_EPOCH).held);
        let mut after = core.dispatch(AppAction::HostShutDown { result: Ok(()) }, Clock::at(50));
        after.extend(core.dispatch(AppAction::HostListed(vec![]), Clock::at(60)));
        assert_eq!(returned(&after), vec![("ops".into(), "after lunch".into())]);
        assert!(!core.item_board("ops", Clock::at(61).wall, UNIX_EPOCH).held);
    }

    #[test]
    fn a_send_over_the_cap_stores_nothing() {
        use crate::core::items::SEND_MAX;
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        let before = store(&core);
        let long = "x".repeat(SEND_MAX);
        let refused = send_all(&mut core, &[("D1", "merge")], &[], Some(&long), 20);
        assert_eq!(returned(&refused), vec![("ops".into(), long.clone())]);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(store(&core), before);
        assert!(core.notice().unwrap().text.contains("over the 4000"));
        // Held text counts too: mid-turn, a message alone is held.
        let half = "y".repeat(SEND_MAX / 2);
        assert!(send_all(&mut core, &[], &[], Some(&half), 21).is_empty());
        assert!(core.item_board("ops", Clock::at(21).wall, UNIX_EPOCH).held);
        let refused = send_all(&mut core, &[("D1", "merge")], &[], Some(&half), 22);
        assert_eq!(returned(&refused), vec![("ops".into(), half.clone())]);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(store(&core), before);
        assert!(core.notice().unwrap().text.contains("with what is held"));
    }

    #[test]
    fn a_restart_refuses_a_typed_send_and_gives_its_message_back() {
        use crate::core::action::HOST_RESTARTING;
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", question("Ship?"), 11);
        call_ok(&mut core, id, "c", question("Tag?"), 12);
        // Held mid-turn before the restart: answers, own words, a message.
        let effects = send_all(&mut core, &[("D1", "merge")], &[], Some("first"), 20);
        finish(&mut core, &effects, Ok(()));
        assert!(core.item_board("ops", Clock::at(21).wall, UNIX_EPOCH).held);
        let before = store(&core);
        core.dispatch(AppAction::RestartHost, Clock::at(30));
        // The card's Send is disabled for the same reason the core gives.
        let answers = [("D2".to_owned(), "merge".to_owned())];
        let own = [("D3".to_owned(), "after the demo".to_owned())];
        for (answers, own, message) in [
            (&answers[..], &own[..], Some("why")),
            (&[][..], &[][..], Some("why")),
        ] {
            let block = core
                .item_send_blocked("ops", answers, own, message)
                .unwrap_err();
            assert_eq!(block.why, HOST_RESTARTING);
        }
        let board = core.item_board("ops", Clock::at(31).wall, UNIX_EPOCH);
        assert!(
            board
                .needs_you
                .iter()
                .all(|r| r.other.as_ref().unwrap().disabled == Some(HOST_RESTARTING))
        );
        // A typed send is refused whole: nothing stored or typed, the
        // message back in its box.
        let refused = send_all(
            &mut core,
            &[("D2", "merge")],
            &[("D3", "after the demo")],
            Some("not lost"),
            32,
        );
        assert_eq!(returned(&refused), vec![("ops".into(), "not lost".into())]);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(store(&core), before);
        assert!(core.notice().unwrap().text.contains(HOST_RESTARTING));
        // The held one is not typed at the turn's end while it restarts.
        core.session_mut(id).unwrap().activity = Activity::Idle;
        let stop = EventKind::Stopped {
            last_message: None,
            pending: None,
        };
        let at_stop = core.dispatch(hook(id, stop, 40), Clock::at(40));
        assert!(typed_prompts(&at_stop).is_empty(), "{at_stop:?}");
        assert!(
            !at_stop
                .iter()
                .any(|e| matches!(e, Effect::SendAnswer { .. })),
            "{at_stop:?}"
        );
        // The pane is gone after it: the held message comes back.
        let mut after = core.dispatch(AppAction::HostShutDown { result: Ok(()) }, Clock::at(50));
        after.extend(core.dispatch(AppAction::HostListed(vec![]), Clock::at(60)));
        assert_eq!(returned(&after), vec![("ops".into(), "first".into())]);
        assert!(typed_prompts(&after).is_empty(), "{after:?}");
    }

    #[test]
    fn other_is_offered_on_open_questions_only_and_an_empty_one_stays_staged() {
        use crate::core::items::{OWN_CHOICE, Staged, StagedSend};
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        call_ok(&mut core, id, "b", todo("Renew"), 11);
        let mut own_other = question("Pick");
        if let ItemCall::Open { options, .. } = &mut own_other {
            options[1].word = "other".into();
        }
        call_ok(&mut core, id, "c", own_other, 12);
        let board = core.item_board("ops", Clock::at(20).wall, UNIX_EPOCH);
        let other: Vec<bool> = board.needs_you.iter().map(|r| r.other.is_some()).collect();
        assert_eq!(other, [true, false, false]);
        let mut staged = Staged::new();
        let mut own = Staged::new();
        let d1 = ("ops".to_owned(), "D1".to_owned());
        staged.insert(d1.clone(), OWN_CHOICE.into());
        own.insert(d1.clone(), "   ".into());
        assert_eq!(
            board.staged_answers("ops", &mut staged, &mut own),
            StagedSend::default()
        );
        assert_eq!(staged.get(&d1).map(String::as_str), Some(OWN_CHOICE));
        assert!(own.contains_key(&d1));
        own.insert(d1.clone(), "say\nmore".into());
        assert_eq!(
            board.staged_answers("ops", &mut staged, &mut own).own,
            vec![("D1".to_owned(), "say more".to_owned())]
        );
        // Answered elsewhere: both drafts go.
        call_ok(
            &mut core,
            id,
            "d",
            ItemCall::Answer {
                key: "D1".into(),
                words: "merge".into(),
            },
            21,
        );
        let board = core.item_board("ops", Clock::at(22).wall, UNIX_EPOCH);
        board.staged_answers("ops", &mut staged, &mut own);
        assert!(staged.is_empty() && own.is_empty(), "{staged:?} {own:?}");
        // Codex: offered, disabled with the reason.
        let (mut core, id) = core_with(codex(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        let board = core.item_board("ops", Clock::at(20).wall, UNIX_EPOCH);
        assert_eq!(
            board.needs_you[0].other.unwrap().disabled,
            Some("Codex takes typed answers only")
        );
        assert_eq!(
            board.message_disabled,
            Some("Codex takes typed answers only")
        );
    }

    #[test]
    fn a_read_only_instance_refuses_an_items_send() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        core.read_only = true;
        let why = "another Switchboard owns the store";
        let blocked = core.item_send_blocked("ops", &[], &[], Some("hello"));
        assert_eq!(blocked.unwrap_err().why, why);
        let board = core.item_board("ops", Clock::at(20).wall, UNIX_EPOCH);
        assert_eq!(board.needs_you[0].options[0].disabled, Some(why));
        assert_eq!(board.message_disabled, None, "a draft can still be written");
        let effects = send_all(&mut core, &[("D1", "merge")], &[], Some("hello"), 21);
        assert_eq!(
            effects,
            vec![Effect::ReturnItemMessage {
                agent: "ops".into(),
                text: "hello".into(),
            }]
        );
        assert!(store(&core).item("D1").unwrap().answer.is_none());
    }

    #[test]
    fn the_base_text_distinguishes_codex_drafts_from_recorded_claude_answers() {
        use crate::core::standing::base_instructions;
        let helper = PathBuf::from("/bin/switchboard-item");
        let claude = base_instructions(AgentKind::ClaudeCode, Some(&helper));
        assert!(
            claude.contains("d7 other: ship it, but not on Friday"),
            "{claude}"
        );
        assert!(claude.contains("Owner message: "), "{claude}");
        assert!(claude.contains("as one message"), "{claude}");
        let codex = base_instructions(AgentKind::Codex, Some(&helper));
        assert!(
            codex.contains("d7 other: ship it, but not on Friday"),
            "{codex}"
        );
        assert!(codex.contains("draft replies"), "{codex}");
        assert!(codex.contains("has not recorded an answer"), "{codex}");
        assert!(codex.contains("Record it with answer"), "{codex}");
        assert!(!codex.contains("as one message"), "{codex}");
        assert!(!codex.contains("Owner message"), "{codex}");
        let silent_line = format!(
            "A ticket event's line, starting \"{}\", is such a turn",
            crate::core::ticket_waits::EVENT_PREFIX
        );
        assert!(claude.contains(&silent_line), "{claude}");
        assert!(!codex.contains(&silent_line), "{codex}");
    }

    #[test]
    fn a_typed_answer_mark_is_set_once_and_goes_with_its_project() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        let ask = |at: u64| Ask {
            answer: Some("yes".into()),
            kind: AskKind::Confirm,
            ..Ask::note("go?", Clock::at(at).wall)
        };
        core.session_mut(id).unwrap().asking = Some(ask(10));
        assert!(core.deliver_answer(id, &mut crate::core::action::Out::default()));
        // A second answer waits for the end of the turn the first opens.
        core.session_mut(id).unwrap().asking = Some(ask(11));
        assert!(!core.deliver_answer(id, &mut crate::core::action::Out::default()));
        assert_eq!(core.answer_typed, vec![id]);
        let project = core.workspaces[0].project.id;
        core.dispatch(AppAction::RemoveProject(project), Clock::at(30));
        assert!(core.answer_typed.is_empty());
    }

    #[test]
    fn a_batch_line_joins_typed_answers_and_an_option_has_no_comma() {
        assert_eq!(
            typed_batch(&[
                ("D5".into(), "file".into()),
                ("d6".into(), "no".into()),
                ("D7".into(), "file".into()),
            ]),
            "d5 file, d6 no, d7 file"
        );
        assert_eq!(typed_batch(&[("D1".into(), "merge".into())]), "d1 merge");
        let (mut core, id) = core_with(agent(), true);
        let comma = ItemCall::Open {
            parent: None,
            title: "Pick".into(),
            body: String::new(),
            options: vec![ItemOptionView {
                word: "a,b".into(),
                consequence: String::new(),
                recommended: false,
            }],
            todo: false,
            links: vec![],
            detail: String::new(),
        };
        let refused = call_ok(&mut core, id, "a", comma, 10);
        assert!(refused.contains("no spaces or commas"), "{refused}");
    }

    #[test]
    fn a_locked_store_refuses_item_calls_and_taps_and_writes_nothing() {
        let (mut core, id) = core_with(agent(), true);
        let open = call_ok(&mut core, id, "op1", question("Merge it?"), 10);
        assert!(open.contains("D1"), "{open}");
        core.seed_status(None, None, true);
        let effects = control(&mut core, id, "op2", question("Another"), 11);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SaveItems { .. }))
        );
        let outcome = core.take_control_outcome("op2").expect("outcome");
        assert!(outcome.error.is_some());
        let effects = core.dispatch(
            AppAction::ItemAnswer {
                agent: "ops".into(),
                key: "D1".into(),
                word: "merge".into(),
            },
            Clock::at(12),
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SaveItems { .. }))
        );
        assert!(core.notice().unwrap().is_error);
    }

    #[test]
    fn a_failed_save_shows_no_key_and_leaves_memory_as_it_was() {
        let (mut core, id) = core_with(agent(), true);
        let before = store(&core);
        let effects = control(&mut core, id, "o", question("Merge?"), 10);
        finish(&mut core, &effects, Err("disk full".into()));
        let outcome = core.take_control_outcome("o").unwrap();
        assert_eq!(outcome.text, None);
        assert!(outcome.error.unwrap().contains("disk full"));
        assert_eq!(store(&core), before);
        assert_eq!(core.items_rev("ops"), 1, "only the load installed");
    }

    #[test]
    fn a_loaded_file_reproduces_the_board_after_a_restart() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("Merge?"), 10);
        let todo = ItemCall::Open {
            parent: None,
            title: "Rotate the key".into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        };
        call_ok(&mut core, id, "b", todo, 11);
        let now = Clock::at(100).wall;
        let board = core.item_board("ops", now, UNIX_EPOCH);
        assert_eq!(board.needs_you.len(), 2);
        let (mut fresh, _) = core_with(agent(), true);
        fresh.dispatch(
            AppAction::ItemsLoaded {
                agent: "OPS".into(),
                result: Ok(Some(store(&core))),
            },
            Clock::at(3),
        );
        assert_eq!(fresh.item_board("ops", now, UNIX_EPOCH), board);
    }

    #[test]
    fn the_tap_gate_refuses_each_state_a_line_cannot_be_typed_in() {
        // Stopped.
        let (mut core, id) = core_with(agent(), false);
        call_ok(&mut core, id, "a", question("q"), 10);
        assert_eq!(core.item_tap_gate("ops", "D1"), Err("not running"));
        // Running and working: allowed, the line is held.
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("q"), 10);
        assert_eq!(core.item_tap_gate("ops", "d1"), Ok(id));
        // At a permission prompt or a question dialog.
        core.session_mut(id).unwrap().activity = Activity::WaitingOnYou;
        assert_eq!(core.item_tap_gate("ops", "D1"), Err("at a prompt"));
        // The agent exited; the pane may run a shell.
        core.session_mut(id).unwrap().activity = Activity::Ended;
        assert_eq!(core.item_tap_gate("ops", "D1"), Err("not running"));
        core.session_mut(id).unwrap().activity = Activity::Idle;
        // Claude's own trust question.
        core.dispatch(AppAction::PromptSeen { id, seen: true }, Clock::at(11));
        assert_eq!(core.item_tap_gate("ops", "D1"), Err("at a prompt"));
        core.dispatch(AppAction::PromptSeen { id, seen: false }, Clock::at(12));
        // Already answered.
        call_ok(
            &mut core,
            id,
            "b",
            ItemCall::Answer {
                key: "D1".into(),
                words: "merge".into(),
            },
            13,
        );
        assert_eq!(core.item_tap_gate("ops", "D1"), Err("already answered"));
        // Codex.
        let (mut codex_core, cid) = core_with(codex(), true);
        call_ok(&mut codex_core, cid, "a", question("q"), 10);
        assert_eq!(
            codex_core.item_tap_gate("ops", "D1"),
            Err("Codex takes typed answers only")
        );
        // A refused tap is never stored.
        let before = store(&codex_core);
        let effects = codex_core.dispatch(
            AppAction::ItemAnswer {
                agent: "ops".into(),
                key: "D1".into(),
                word: "merge".into(),
            },
            Clock::at(20),
        );
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(store(&codex_core), before);
        assert!(codex_core.notice().is_some_and(|n| n.is_error));
    }

    #[test]
    fn a_tap_never_marks_an_ask_or_stores_an_answer_on_the_record() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("q"), 10);
        let effects = core.dispatch(
            AppAction::ItemAnswer {
                agent: "ops".into(),
                key: "D1".into(),
                word: "wait".into(),
            },
            Clock::at(20),
        );
        assert_eq!(saves(&effects), 0, "no workspace record changes");
        let after = finish(&mut core, &effects, Ok(()));
        assert_eq!(saves(&after), 0);
        assert_eq!(core.session(id).unwrap().asking, None);
        assert_eq!(typed_answer("D1", "wait"), "d1 wait");
        // A word that is not an option is refused.
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("q"), 10);
        let effects = core.dispatch(
            AppAction::ItemAnswer {
                agent: "ops".into(),
                key: "D1".into(),
                word: "nope".into(),
            },
            Clock::at(20),
        );
        assert!(effects.is_empty());
    }

    #[test]
    fn a_to_do_tapped_done_is_saved_then_typed_and_closed_by_the_agent() {
        let todo = ItemCall::Open {
            parent: None,
            title: "Renew the domain".into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        };
        // A stopped pane: the row offers done, disabled with the reason.
        let (mut core, id) = core_with(agent(), false);
        call_ok(&mut core, id, "a", todo.clone(), 10);
        let board = core.item_board("ops", Clock::at(11).wall, UNIX_EPOCH);
        let options = &board.needs_you[0].options;
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].word, DONE_WORD);
        assert_eq!(options[0].disabled, Some("not running"));

        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("q"), 10);
        assert_eq!(call_ok(&mut core, id, "b", todo, 11), "D2");
        assert_eq!(core.item_tap_gate("ops", "D2"), Ok(id));
        let board = core.item_board("ops", Clock::at(12).wall, UNIX_EPOCH);
        let row = board.needs_you.iter().find(|r| r.key == "D2").unwrap();
        assert_eq!(row.options[0].word, "done");
        assert_eq!(row.options[0].disabled, None);
        // A to-do takes no word but done, and a question has no done.
        for (key, word) in [("D2", "merge"), ("D1", "done")] {
            let effects = core.dispatch(
                AppAction::ItemAnswer {
                    agent: "ops".into(),
                    key: key.into(),
                    word: word.into(),
                },
                Clock::at(13),
            );
            assert!(effects.is_empty(), "{key} {word}: {effects:?}");
        }
        // The tap goes through the same gate: refused at a prompt.
        core.session_mut(id).unwrap().activity = Activity::WaitingOnYou;
        let tapped = AppAction::ItemAnswer {
            agent: "ops".into(),
            key: "d2".into(),
            word: "done".into(),
        };
        assert!(core.dispatch(tapped.clone(), Clock::at(14)).is_empty());
        core.session_mut(id).unwrap().activity = Activity::Idle;
        // Saved first, typed only once the record is on disk.
        let effects = core.dispatch(tapped, Clock::at(20));
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SendAnswer { .. })),
            "{effects:?}"
        );
        let sent = finish(&mut core, &effects, Ok(()));
        assert_eq!(
            sent,
            vec![Effect::SendAnswer {
                host: HostId(id.host_name()),
                text: "d2 done".into(),
            }]
        );
        assert_eq!(core.item_tap_gate("ops", "D2"), Err("already answered"));
        let board = core.item_board("ops", Clock::at(21).wall, UNIX_EPOCH);
        assert_eq!(board.answered[0].key, "D2");
        assert_eq!(board.answered[0].answer.as_deref(), Some("done"));
        // The agent reads the line, is told it is recorded, and closes it.
        let again = call_ok(
            &mut core,
            id,
            "c",
            ItemCall::Answer {
                key: "D2".into(),
                words: "done".into(),
            },
            30,
        );
        assert!(again.contains("already recorded as tapped"), "{again}");
        assert_eq!(
            call_ok(
                &mut core,
                id,
                "d",
                ItemCall::Done {
                    key: "D2".into(),
                    note: None
                },
                40
            ),
            "D2 done"
        );
        let item = store(&core).item("D2").cloned().unwrap();
        let kinds: Vec<HistoryKind> = item.history.iter().map(|h| h.kind).collect();
        assert_eq!(
            kinds,
            vec![
                HistoryKind::Asked,
                HistoryKind::Answered,
                HistoryKind::CarriedOut,
                HistoryKind::Changed,
            ]
        );
        assert_eq!(item.answer, None);
        assert_eq!(core.session(id).unwrap().asking, None);
    }

    #[test]
    fn a_call_is_refused_with_a_wrong_token_or_on_a_record_that_is_not_standing() {
        let (mut core, id) = core_with(agent(), true);
        let effects = core.dispatch(
            AppAction::Control {
                op: "x".into(),
                action: ControlAction::ItemCall {
                    id,
                    token: "wrong".into(),
                    call: question("q"),
                },
            },
            Clock::at(10),
        );
        assert!(effects.is_empty());
        let outcome = core.take_control_outcome("x").unwrap();
        assert_eq!(outcome.error.as_deref(), Some("token does not match"));

        let (mut plain, pid) = {
            let p = project("p");
            let mut w = Workspace::new(p.clone());
            let mut r = record(p.id, agent(), 0);
            r.token_hash = Some(crate::core::token_hash(TOKEN));
            let id = r.id;
            w.sessions.push(r);
            (loaded(vec![w], vec![running(id)]).0, id)
        };
        let refused = call_ok(&mut plain, pid, "y", question("q"), 10);
        assert_eq!(refused, "refused: not a standing agent");
    }

    #[test]
    fn the_rules_refuse_what_the_issue_forbids() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("parent"), 10);
        let child = ItemCall::Open {
            parent: Some("D1".into()),
            title: "child".into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        };
        call_ok(&mut core, id, "b", child, 11);
        let done = call_ok(
            &mut core,
            id,
            "c",
            ItemCall::Done {
                key: "D1".into(),
                note: None,
            },
            12,
        );
        assert!(done.contains("open child"), "{done}");
        let drop = call_ok(
            &mut core,
            id,
            "d",
            ItemCall::Drop {
                key: "D1".into(),
                note: None,
            },
            13,
        );
        assert!(drop.contains("open child"), "{drop}");
        let bare = ItemCall::Open {
            parent: None,
            title: "nothing to answer".into(),
            body: String::new(),
            options: vec![],
            todo: false,
            links: vec![],
            detail: String::new(),
        };
        assert!(call_ok(&mut core, id, "e", bare, 14).starts_with("refused"));
        let nothing = ItemCall::Wait {
            key: "D1".into(),
            due: None,
            event: None,
            next: "x".into(),
            authorized: false,
            note: None,
            ticket: None,
            host: None,
            what: None,
        };
        assert!(call_ok(&mut core, id, "f", nothing, 15).contains("--due, --on or --on-ticket"));
        call_ok(
            &mut core,
            id,
            "g",
            ItemCall::Done {
                key: "D1.1".into(),
                note: None,
            },
            16,
        );
        call_ok(
            &mut core,
            id,
            "h",
            ItemCall::Done {
                key: "D1".into(),
                note: None,
            },
            17,
        );
        let late = ItemCall::Open {
            parent: Some("D1".into()),
            title: "late".into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        };
        assert!(call_ok(&mut core, id, "i", late, 18).contains("closed"));
    }

    #[test]
    fn a_due_wait_is_listed_due_and_counted_on_the_board() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("q"), 10);
        call_ok(
            &mut core,
            id,
            "b",
            ItemCall::Wait {
                key: "D1".into(),
                due: Some("2023-11-14T22:13:20Z".into()),
                event: None,
                next: "deploy".into(),
                authorized: false,
                note: None,
                ticket: None,
                host: None,
                what: None,
            },
            11,
        );
        let before = UNIX_EPOCH + Duration::from_secs(1_700_000_000 - 60);
        let after = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + 60);
        assert!(!core.item_board("ops", before, UNIX_EPOCH).waiting[0].due);
        let board = core.item_board("ops", after, UNIX_EPOCH);
        assert!(board.waiting[0].due);
        assert_eq!(board.waiting[0].then.as_deref(), Some("deploy"));
        let due = |at| {
            let (_, items) = core.agent_items(id, TOKEN, at).unwrap();
            list_text(&items, ListFilter::Due, None)
        };
        let list = due(after);
        assert!(
            list.starts_with("D1 [waiting]") && list.ends_with("DUE"),
            "{list}"
        );
        assert_eq!(due(before), "no items");
        assert!(core.agent_items(id, "wrong", after).is_err());
    }

    #[test]
    fn the_board_counts_what_closed_since_the_day_began() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "a", question("q"), 10);
        call_ok(
            &mut core,
            id,
            "b",
            ItemCall::Drop {
                key: "D1".into(),
                note: None,
            },
            10_000,
        );
        let closed = Clock::at(10_000).wall;
        let later = closed + Duration::from_secs(60);
        assert_eq!(core.item_board("ops", later, closed).done_today, 1);
        assert_eq!(
            core.item_board("ops", later, closed + Duration::from_secs(1))
                .done_today,
            0
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one life, read through in order
    fn a_standing_launch_carries_the_items_rule_after_the_owners_flags() {
        let mut core = loaded(vec![], vec![]).0;
        core.dispatch(
            AppAction::NewStanding {
                name: "ops".into(),
                agent: AgentKind::ClaudeCode,
                instructions: None,
                launch_flags: vec!["--model".into(), "haiku".into()],
                remote_control: false,
            },
            Clock::at(1),
        );
        let effects = core.dispatch(
            AppAction::StandingPrepared {
                name: "Ops".into(),
                agent: AgentKind::ClaudeCode,
                launch_flags: vec!["--model".into(), "haiku".into()],
                remote_control: false,
                result: Ok(crate::ports::standing::PreparedStanding {
                    dir: PathBuf::from("/data/standing/Ops"),
                    root: PathBuf::from("/data/standing"),
                    hash: "h".into(),
                }),
            },
            Clock::at(2),
        );
        // A remade agent finds its items.
        assert!(
            effects.contains(&Effect::LoadItems {
                agent: agent_key("Ops")
            }),
            "{effects:?}"
        );
        let id = core
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| s.standing.is_some())
            .map(|s| s.id)
            .unwrap();
        let rule = "Bash(/App/switchboard-item:*)".to_owned();
        let effects = core.dispatch(
            AppAction::LaunchPrepared {
                id,
                result: Ok(AgentLaunch {
                    item_allow: Some(rule.clone()),
                    argv: vec!["claude".into()],
                    env: vec![],
                    resume: None,
                }),
            },
            Clock::at(3),
        );
        let command = effects
            .iter()
            .find_map(|e| match e {
                Effect::Spawn {
                    spec: SpawnSpec { command, .. },
                    ..
                } => command.clone(),
                _ => None,
            })
            .expect("a spawn");
        assert_eq!(
            command,
            vec![
                "claude".to_owned(),
                "--model".into(),
                "haiku".into(),
                "--allowedTools".into(),
                rule.clone(),
            ]
        );

        // Not for a session that is not standing.
        let (mut plain, pid) = {
            let p = project("p");
            let mut w = Workspace::new(p.clone());
            let r = record(p.id, agent(), 0);
            let id = r.id;
            w.sessions.push(r);
            (loaded(vec![w], vec![]).0, id)
        };
        let prepare = plain.dispatch(AppAction::RestartSession(pid), Clock::at(5));
        assert!(
            prepare
                .iter()
                .any(|e| matches!(e, Effect::PrepareLaunch { .. })),
            "{prepare:?}"
        );
        let effects = plain.dispatch(
            AppAction::LaunchPrepared {
                id: pid,
                result: Ok(AgentLaunch {
                    item_allow: Some(rule),
                    argv: vec!["claude".into()],
                    env: vec![],
                    resume: None,
                }),
            },
            Clock::at(6),
        );
        assert!(
            !effects.iter().any(|e| matches!(
                e,
                Effect::Spawn { spec, .. } if spec.command.as_ref().is_some_and(|c| c.contains(&"--allowedTools".to_owned()))
            )),
            "{effects:?}"
        );
    }

    #[test]
    fn a_store_loads_every_standing_agents_items() {
        let p = project("Standing agents");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.cwd = PathBuf::from("/data/standing/Ops");
        r.standing = Some(crate::core::Standing::default());
        w.sessions.push(r);
        w.sessions.push(record(p.id, agent(), 1));
        let mut core = AppCore::new();
        let effects = core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                workspaces: vec![w],
                notices: vec![],
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        let loads: Vec<_> = effects
            .iter()
            .filter(|e| matches!(e, Effect::LoadItems { .. }))
            .collect();
        assert_eq!(
            loads,
            vec![&Effect::LoadItems {
                agent: "ops".into()
            }]
        );
        // An unread file is never written over.
        let refused = core.dispatch(
            AppAction::Control {
                op: "o".into(),
                action: ControlAction::ItemCall {
                    id: core.workspaces()[0].sessions[0].id,
                    token: String::new(),
                    call: question("q"),
                },
            },
            Clock::at(1),
        );
        assert!(refused.is_empty());
        let _ = ItemsThen::Nothing;
    }

    #[test]
    fn an_items_card_stays_when_its_agent_is_gone_and_is_left_off_the_wire() {
        let (mut core, id) = core_with(agent(), true);
        let set = new_set(&mut core, 5);
        core.dispatch(
            AppAction::AddToWorkingSet {
                set,
                target: PinTarget::StandingItems("ops".into()),
                columns: 24,
            },
            Clock::at(6),
        );
        pin(&mut core, set, id, 7);
        assert_eq!(core.working_set(set).unwrap().items.len(), 2);
        let space = core.working_set(set).unwrap().space;
        let views = core.set_views(space);
        let view = views
            .iter()
            .find(|v| v.name == core.working_set(set).unwrap().name)
            .unwrap();
        assert_eq!(
            view.items.len(),
            1,
            "only the session's card is on the wire"
        );
        // No card for an agent that does not exist.
        core.dispatch(
            AppAction::AddToWorkingSet {
                set,
                target: PinTarget::StandingItems("nobody".into()),
                columns: 24,
            },
            Clock::at(8),
        );
        assert_eq!(core.working_set(set).unwrap().items.len(), 2);
        // The agent's record goes; its card stays.
        core.dispatch(AppAction::RemoveSession(id), Clock::at(9));
        assert!(
            core.working_set(set)
                .unwrap()
                .items
                .iter()
                .any(|i| i.target == PinTarget::StandingItems("ops".into()))
        );
    }

    fn shown(core: &AppCore, key: &str) -> String {
        show_text(&item_view(store(core).item(key).expect("item"), UNIX_EPOCH))
    }

    /// `needle`s appear in `text` in this order.
    fn in_order(text: &str, needles: &[&str]) {
        let mut from = 0;
        for needle in needles {
            let at = text[from..]
                .find(needle)
                .unwrap_or_else(|| panic!("{needle:?} not after {from} in\n{text}"));
            from += at + needle.len();
        }
    }

    fn done_with(core: &mut AppCore, id: RecordId, key: &str, note: &str, at: u64) -> String {
        call_ok(
            core,
            id,
            &format!("done-{key}-{at}"),
            ItemCall::Done {
                key: key.into(),
                note: Some(note.into()),
            },
            at,
        )
    }

    #[test]
    fn show_says_what_the_owner_typed_what_was_done_and_the_history_in_order() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "o", question("Merge?"), 1000);
        let typed = ItemCall::Answer {
            key: "d1".into(),
            words: "merge it, \"now\"".into(),
        };
        call_ok(&mut core, id, "a", typed, 2000);
        let before = shown(&core, "D1");
        assert!(
            before.contains("\ncarried out: not yet"),
            "an answer not yet carried out: {before}"
        );
        let note = ItemCall::Note {
            key: "D1".into(),
            text: "CI green".into(),
        };
        call_ok(&mut core, id, "n", note, 3000);
        done_with(&mut core, id, "D1", "merged as 4f2c", 4000);
        let shown = shown(&core, "D1");
        assert!(shown.starts_with("D1 [done] Merge?\n"), "{shown}");
        assert!(
            shown.contains(
                "\nowner's answer: typed \"merge it, \"now\"\" (as the agent recorded it) at 2023-11-14T22:13:22Z"
            ),
            "{shown}"
        );
        assert!(
            shown.contains("\ncarried out: at 2023-11-14T22:13:24Z"),
            "{shown}"
        );
        assert!(shown.contains("\nclosed: done: merged as 4f2c"), "{shown}");
        in_order(
            &shown,
            &[
                "owner's answer:",
                "carried out:",
                "closed:",
                "options:",
                "history:",
                "opened: Merge?",
                "answered: typed \"merge it, \"now\"\"",
                "note: CI green",
                // The close carries the answer out.
                "carried out \"merge it, \"now\"\"",
                "done: merged as 4f2c",
            ],
        );
    }

    #[test]
    fn show_says_the_owner_tapped_an_option() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "o", question("Merge?"), 1000);
        let effects = core.dispatch(
            AppAction::ItemAnswer {
                agent: "ops".into(),
                key: "d1".into(),
                word: "merge".into(),
            },
            Clock::at(2000),
        );
        finish(&mut core, &effects, Ok(()));
        done_with(&mut core, id, "D1", "merged", 3000);
        let shown = shown(&core, "D1");
        assert!(
            shown.contains("\nowner's answer: tapped the option \"merge\" at 2023-11-14T22:13:22Z"),
            "{shown}"
        );
        assert!(
            shown.contains("\ncarried out: at 2023-11-14T22:13:23Z"),
            "{shown}"
        );
        assert!(shown.contains("\nclosed: done: merged"), "{shown}");
        let open = {
            call_ok(&mut core, id, "o2", question("Again?"), 4000);
            self::shown(&core, "D2")
        };
        assert!(open.contains("\nowner's answer: none recorded"), "{open}");
        assert!(!open.contains("carried out:"), "{open}");
    }

    #[test]
    fn show_says_the_owner_answered_in_their_own_words() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "o", question("Merge?"), 1000);
        let effects = send_all(&mut core, &[], &[("D1", "after the demo")], None, 2000);
        finish(&mut core, &effects, Ok(()));
        let recorded = shown(&core, "D1");
        assert!(
            recorded.contains(
                "\nowner's answer: answered in their own words on the board, \"after the demo\", at "
            ),
            "{recorded}"
        );
        let own_line = "answered: in their own words on the board, \"after the demo\"";
        assert!(recorded.contains(own_line), "{recorded}");
        let (agent, items) = core.agent_items(id, TOKEN, UNIX_EPOCH).unwrap();
        let listed = list_text(&items, ListFilter::All, Some("demo"));
        assert!(
            listed.contains("ANSWERED in their own words \"after the demo\""),
            "{listed}"
        );
        // From the history line once carried out.
        done_with(&mut core, id, "D1", "merged later", 3000);
        let closed = shown(&core, "D1");
        assert!(
            closed.contains(
                "\nowner's answer: answered in their own words on the board, \"after the demo\", at "
            ),
            "{closed}"
        );
        assert!(!closed.contains("tapped the option"), "{closed}");
        assert!(closed.contains(own_line), "{closed}");
        let (_, items) = core.agent_items(id, TOKEN, UNIX_EPOCH).unwrap();
        let export = export_text(&agent, &items, None);
        assert!(
            export.contains(
                "- owner's answer: answered in their own words on the board, \"after the demo\", at "
            ),
            "{export}"
        );
        assert!(export.contains(own_line), "{export}");
        assert!(!export.contains("tapped"), "{export}");
        let listed = list_text(&items, ListFilter::Closed { since: None }, Some("demo"));
        assert!(listed.starts_with("D1 [done]"), "{listed}");
    }

    #[test]
    fn show_tells_a_tap_from_own_words_whatever_the_options_are() {
        let (mut core, id) = core_with(agent(), true);
        core.session_mut(id).unwrap().activity = Activity::Idle;
        call_ok(&mut core, id, "a", question("Merge?"), 1000);
        call_ok(&mut core, id, "b", question("Ship?"), 1001);
        let effects = send_all(
            &mut core,
            &[("D1", "merge")],
            &[("D2", "merge")],
            None,
            2000,
        );
        finish(&mut core, &effects, Ok(()));
        let own = "owner's answer: answered in their own words on the board, \"merge\"";
        let recorded = shown(&core, "D2");
        assert!(recorded.contains(own), "{recorded}");
        // Carried out, then offered other options.
        let wait = ItemCall::Wait {
            key: "D1".into(),
            due: None,
            event: Some("CI".into()),
            next: "merge".into(),
            authorized: true,
            note: None,
            ticket: None,
            host: None,
            what: None,
        };
        call_ok(&mut core, id, "w", wait, 3000);
        let replaced = AmendCall {
            options: vec![option("ship", ""), option("hold", "")],
            ..amend("D1")
        };
        call_ok(&mut core, id, "m", replaced, 4000);
        let tapped = shown(&core, "D1");
        assert!(
            tapped.contains("owner's answer: tapped the option \"merge\""),
            "{tapped}"
        );
    }

    /// An `amend` call's fields, so a test names only the ones it sets.
    struct AmendCall {
        key: String,
        title: Option<String>,
        body: Option<String>,
        detail: Option<String>,
        options: Vec<ItemOptionView>,
        recommend: Option<String>,
    }

    impl From<AmendCall> for ItemCall {
        fn from(a: AmendCall) -> Self {
            ItemCall::Amend {
                key: a.key,
                title: a.title,
                body: a.body,
                detail: a.detail,
                options: a.options,
                recommend: a.recommend,
            }
        }
    }

    fn amend(key: &str) -> AmendCall {
        AmendCall {
            key: key.into(),
            title: None,
            body: None,
            detail: None,
            options: vec![],
            recommend: None,
        }
    }

    fn with_title(call: AmendCall, text: &str) -> AmendCall {
        AmendCall {
            title: Some(text.into()),
            ..call
        }
    }

    fn option(word: &str, consequence: &str) -> ItemOptionView {
        ItemOptionView {
            word: word.into(),
            consequence: consequence.into(),
            recommended: false,
        }
    }

    #[test]
    fn an_amend_keeps_what_was_there_before_in_the_history() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "o", question("Merge?"), 1000);
        let call = AmendCall {
            options: vec![option("now", "it merges now"), option("later", "")],
            recommend: Some("later".into()),
            ..with_title(amend("d1"), "Merge the branch?")
        };
        assert_eq!(
            call_ok(&mut core, id, "a", call, 2000),
            "D1 amended: title, options"
        );
        let item = store(&core).item("D1").cloned().unwrap();
        assert_eq!(item.title, "Merge the branch?");
        assert_eq!(item.state, ItemState::NeedsAnswer);
        assert_eq!(
            item.options
                .iter()
                .map(|o| (o.word.as_str(), o.recommended))
                .collect::<Vec<_>>(),
            vec![("now", false), ("later", true)]
        );
        let last = item.history.last().unwrap();
        assert_eq!(last.kind, HistoryKind::Changed);
        assert_eq!(
            last.text,
            "amended: title was \"Merge?\"; options were merge (recommended): it merges | wait"
        );
        // A recommendation alone moves the mark.
        let call = AmendCall {
            recommend: Some("NOW".into()),
            ..amend("D1")
        };
        assert_eq!(
            call_ok(&mut core, id, "b", call, 3000),
            "D1 amended: options"
        );
        let item = store(&core).item("D1").cloned().unwrap();
        assert!(item.options[0].recommended && !item.options[1].recommended);
        // A body set, then cleared.
        let body = |text: &str| AmendCall {
            body: Some(text.into()),
            ..amend("D1")
        };
        call_ok(&mut core, id, "c", body("CI is green"), 4000);
        call_ok(&mut core, id, "d", body(""), 5000);
        let item = store(&core).item("D1").cloned().unwrap();
        assert_eq!(item.body, "");
        let texts: Vec<&str> = item.history.iter().map(|h| h.text.as_str()).collect();
        assert!(texts.contains(&"amended: body was empty"), "{texts:?}");
        assert!(
            texts.contains(&"amended: body was: CI is green"),
            "{texts:?}"
        );
    }

    #[test]
    fn an_amend_is_refused_for_what_the_rules_forbid_and_changes_nothing() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "o", question("Merge?"), 1000);
        call_ok(&mut core, id, "t", todo("Renew"), 1000);
        call_ok(&mut core, id, "c", todo("Old"), 1000);
        done_with(&mut core, id, "D3", "renewed", 1000);
        let before = store(&core);
        for (op, call, why) in [
            ("r1", with_title(amend("D3"), "x"), "closed"),
            ("r2", amend("D1"), "nothing to amend"),
            ("r3", with_title(amend("D1"), " Merge? "), "nothing changed"),
            (
                "r4",
                AmendCall {
                    options: vec![option("a", "")],
                    ..amend("D2")
                },
                "a to-do takes no options",
            ),
            (
                "r5",
                AmendCall {
                    recommend: Some("rebase".into()),
                    ..amend("D1")
                },
                "names no option",
            ),
            ("r6", with_title(amend("D9"), "x"), "no item D9"),
            ("r7", with_title(amend("D1"), "  "), "may not be blank"),
        ] {
            let refused = call_ok(&mut core, id, op, call, 2000);
            assert!(
                refused.starts_with("refused:") && refused.contains(why),
                "{op}: {refused}"
            );
            assert_eq!(store(&core), before, "{op}");
        }
    }

    #[test]
    fn an_answered_item_takes_a_new_title_body_and_detail_but_not_new_options() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "o", question("Merge?"), 1000);
        let typed = ItemCall::Answer {
            key: "D1".into(),
            words: "merge".into(),
        };
        call_ok(&mut core, id, "a", typed, 2000);
        let before = store(&core);
        for (op, call) in [
            (
                "r1",
                AmendCall {
                    options: vec![option("now", "")],
                    ..amend("D1")
                },
            ),
            (
                "r2",
                AmendCall {
                    recommend: Some("wait".into()),
                    ..amend("D1")
                },
            ),
        ] {
            let refused = call_ok(&mut core, id, op, call, 3000);
            assert!(refused.contains("not yet carried out"), "{op}: {refused}");
            assert_eq!(store(&core), before, "{op}");
        }
        let call = AmendCall {
            body: Some("why".into()),
            detail: Some("## Notes\n\nlong".into()),
            ..with_title(amend("D1"), "Merge now?")
        };
        assert_eq!(
            call_ok(&mut core, id, "ok", call, 4000),
            "D1 amended: title, body, detail\ndetail stored: 14 characters"
        );
        let item = store(&core).item("D1").cloned().unwrap();
        assert!(item.answer.is_some(), "the answer stays");
        assert_eq!(item.detail, "## Notes\n\nlong");
        assert!(
            item.history
                .last()
                .unwrap()
                .text
                .ends_with("; detail added"),
            "{:?}",
            item.history.last()
        );
        // A wait carries the answer out; then the options may change.
        let wait = ItemCall::Wait {
            key: "D1".into(),
            due: None,
            event: Some("CI".into()),
            next: "merge".into(),
            authorized: true,
            note: None,
            ticket: None,
            host: None,
            what: None,
        };
        call_ok(&mut core, id, "w", wait, 5000);
        let call = AmendCall {
            options: vec![option("now", "")],
            detail: Some(String::new()),
            ..amend("D1")
        };
        assert_eq!(
            call_ok(&mut core, id, "ok2", call, 6000),
            "D1 amended: options, detail"
        );
        let item = store(&core).item("D1").cloned().unwrap();
        assert_eq!(item.detail, "");
        assert!(
            item.history
                .last()
                .unwrap()
                .text
                .ends_with("; detail removed (was 14 characters)"),
            "{:?}",
            item.history.last()
        );
    }

    fn with_detail(detail: &str) -> ItemCall {
        match todo("Read this") {
            ItemCall::Open {
                parent,
                title,
                body,
                options,
                todo,
                links,
                ..
            } => ItemCall::Open {
                parent,
                title,
                body,
                options,
                todo,
                links,
                detail: detail.into(),
            },
            other => other,
        }
    }

    #[test]
    fn a_detail_is_kept_whole_at_the_cap_and_cut_at_a_space_past_it() {
        let (mut core, id) = core_with(agent(), true);
        let whole = "a".repeat(DETAIL_MAX);
        assert_eq!(
            call_ok(&mut core, id, "w", with_detail(&whole), 1000),
            format!("D1\ndetail stored: {DETAIL_MAX} characters")
        );
        let item = store(&core).item("D1").cloned().unwrap();
        assert_eq!((item.detail.len(), item.detail_left_out), (DETAIL_MAX, 0));
        assert!(shown(&core, "D1").contains("\ndetail:\naaa"));

        let over = format!("\n\n{} bbbbb", "a".repeat(DETAIL_MAX - 5));
        assert_eq!(
            call_ok(&mut core, id, "c", with_detail(&over), 1000),
            format!(
                "D2\ndetail cut: kept {} of {} characters (the limit is {DETAIL_MAX})",
                DETAIL_MAX - 5,
                DETAIL_MAX + 1
            )
        );
        let item = store(&core).item("D2").cloned().unwrap();
        assert_eq!(item.detail, "a".repeat(DETAIL_MAX - 5), "cut at the space");
        assert_eq!(item.detail_left_out, 6);
        assert!(
            shown(&core, "D2").contains("\ndetail (cut: 6 characters left out):\n"),
            "{}",
            &shown(&core, "D2")[..200]
        );
        // No whitespace to cut at: a hard cut.
        let solid = "x".repeat(DETAIL_MAX + 3);
        call_ok(&mut core, id, "h", with_detail(&solid), 1000);
        let item = store(&core).item("D3").cloned().unwrap();
        assert_eq!((item.detail.len(), item.detail_left_out), (DETAIL_MAX, 3));

        assert_eq!(call_ok(&mut core, id, "n", todo("plain"), 1000), "D4");
        assert_eq!(
            call_ok(&mut core, id, "b", with_detail("\n \n\t\n"), 1000),
            "D5\ndetail stored: 0 characters"
        );
        call_ok(&mut core, id, "i", with_detail("\n\n  ## a\nb  \n\n"), 1000);
        assert_eq!(store(&core).item("D6").unwrap().detail, "  ## a\nb");
    }

    #[test]
    fn an_item_stored_with_no_history_shows_its_opening() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "o", todo("Old"), 1000);
        let mut old = store(&core);
        old.items[0].history.clear();
        core.dispatch(
            AppAction::ItemsLoaded {
                agent: "ops".into(),
                result: Ok(Some(old.clone())),
            },
            Clock::at(0),
        );
        let shown = shown(&core, "D1");
        let history = &shown[shown.find("history:").unwrap()..];
        assert_eq!(history, "history:\n  2023-11-14T22:13:21Z opened: Old");
        assert_eq!(store(&core), old, "nothing is written");
    }

    #[test]
    fn the_closed_list_runs_by_close_and_a_search_reaches_detail_and_carried_out_answers() {
        let (mut core, id) = core_with(agent(), true);
        call_ok(&mut core, id, "1", question("First"), 1000);
        call_ok(&mut core, id, "2", todo("Second"), 1000);
        call_ok(&mut core, id, "3", with_detail("the zebra crossing"), 1000);
        let typed = ItemCall::Answer {
            key: "D1".into(),
            words: "kiwi".into(),
        };
        call_ok(&mut core, id, "a", typed, 2000);
        done_with(&mut core, id, "D2", "done second", 3000);
        done_with(&mut core, id, "D1", "done first", 5000);
        let (_, items) = core.agent_items(id, TOKEN, UNIX_EPOCH).unwrap();
        let keys = |text: String| -> Vec<String> {
            text.lines()
                .map(|l| l.split(' ').next().unwrap_or("").to_owned())
                .collect()
        };
        assert_eq!(
            keys(list_text(&items, ListFilter::Closed { since: None }, None)),
            vec!["D2", "D1"],
            "oldest close first"
        );
        let since = UNIX_EPOCH + Duration::from_secs(1_700_000_004);
        assert_eq!(
            keys(list_text(
                &items,
                ListFilter::Closed { since: Some(since) },
                None
            )),
            vec!["D1"]
        );
        assert_eq!(
            keys(list_text(&items, ListFilter::All, Some("ZEBRA"))),
            vec!["D3"],
            "a hit in the detail only"
        );
        assert_eq!(
            keys(list_text(
                &items,
                ListFilter::Closed { since: None },
                Some("kiwi")
            )),
            vec!["D1"],
            "a carried-out answer is found in the history"
        );
        assert_eq!(
            list_text(&items, ListFilter::Closed { since: None }, Some("zebra")),
            "no items"
        );
    }

    #[test]
    fn an_export_quotes_everything_written_so_no_heading_or_fence_escapes() {
        let (mut core, id) = core_with(agent(), true);
        let open = ItemCall::Open {
            parent: None,
            title: "a\r## x".into(),
            body: "b\n# y".into(),
            options: vec![option("merge", "it merges\n## x")],
            todo: false,
            links: vec![],
            detail: "## x\n```rust\nlet a = 1;".into(),
        };
        call_ok(&mut core, id, "o", open, 1000);
        call_ok(&mut core, id, "d", with_detail("a\r## x"), 1000);
        done_with(&mut core, id, "D1", "merged\n## x", 2000);
        let (agent, items) = core.agent_items(id, TOKEN, UNIX_EPOCH).unwrap();
        let export = export_text(&agent, &items, None);
        for line in export.lines() {
            assert!(
                !line.starts_with('#')
                    || line.starts_with("# Items of ops")
                    || line.starts_with("## D")
                    || line.starts_with("### "),
                "{line:?} in\n{export}"
            );
            assert!(!line.starts_with("```"), "{line:?} in\n{export}");
        }
        assert!(export.contains("\n## D1 — a ## x\n"), "{export}");
        assert!(
            export.contains("> ## x\n> ```rust\n> let a = 1;"),
            "{export}"
        );
        assert!(export.contains("- merge: it merges\n> ## x"), "{export}");
        assert!(
            export.contains("- closed: done: merged\n> ## x"),
            "{export}"
        );
        assert!(export.contains("\n> a\n> ## x\n"), "{export}");
        let shown = shown(&core, "D1");
        assert!(shown.contains("\n  merge: it merges\n    ## x"), "{shown}");
        assert!(
            shown.contains("\nclosed: done: merged\n    ## x"),
            "{shown}"
        );
        assert!(shown.starts_with("D1 [done] a ## x\n"), "{shown}");
        // `since` keeps items with any history at or after it.
        let late = UNIX_EPOCH + Duration::from_secs(1_700_000_002);
        let export = export_text(&agent, &items, Some(late));
        assert!(
            export.contains("## D1") && !export.contains("## D2"),
            "{export}"
        );
    }
    mod ticket_waits {
        use super::*;
        use crate::adapters::fakes::FakeOwed;
        use crate::core::items::{TicketWait, TicketWhat};
        use crate::core::owed::{BATCH_BYTES, parse_receipt};
        use crate::core::standing::SILENT_REPLY;
        use crate::core::ticket_waits::{EVENT_PREFIX, RUNNER_SILENT};
        use crate::ports::dispatch::{DONE_REASON, DecisionView, Status, TicketView};
        use crate::ports::owed::{OwedOffer, OwedOffers as _};

        const NEXT: &str = "look at it";

        fn ticket(id: &str, word: &str, at: usize) -> TicketView {
            TicketView {
                id: id.into(),
                state: word.into(),
                stages: vec!["plan".into(), "review".into(), "build".into()],
                stage: at,
                ..TicketView::default()
            }
        }

        fn ended(id: &str, state: &str, reason: &str) -> TicketView {
            TicketView {
                reason: Some(reason.into()),
                ..ticket(id, state, 1)
            }
        }

        fn pending(id: &str, name: &str, head: Option<&str>) -> DecisionView {
            DecisionView {
                id: id.into(),
                ticket: "t1".into(),
                name: name.into(),
                state: "pending".into(),
                head: head.map(Into::into),
                ..DecisionView::default()
            }
        }

        fn asking(state: &str, decisions: Vec<DecisionView>) -> TicketView {
            TicketView {
                decisions,
                ..ticket("t1", state, 0)
            }
        }

        /// Runs `effects` in the shell's order (`dispatch_inner`): each
        /// one's reply is dispatched, and all that follows from it run,
        /// before the next. Every save lands, and the offers go to
        /// `files`. All that ran but the saves, in that order.
        fn run(core: &mut AppCore, files: &FakeOwed, effects: Vec<Effect>, at: u64) -> Vec<Effect> {
            let mut ran = Vec::new();
            for effect in effects {
                let reply = match effect.clone() {
                    Effect::SaveItems { agent, store, then } => Some(AppAction::ItemsSaved {
                        agent,
                        store,
                        result: Ok(()),
                        then,
                    }),
                    Effect::OfferOwed { record, offer } => {
                        files.offer(record, offer.as_ref());
                        None
                    }
                    Effect::TakeBackOwed { id } => Some(AppAction::OwedTakenBack {
                        id,
                        claimed: files.take_back(id),
                    }),
                    Effect::DropOwedClaim { id } => {
                        files.drop_claim(id);
                        None
                    }
                    _ => None,
                };
                if !matches!(effect, Effect::SaveItems { .. }) {
                    ran.push(effect);
                }
                if let Some(reply) = reply {
                    let next = core.dispatch(reply, Clock::at(at));
                    ran.extend(run(core, files, next, at));
                }
            }
            ran
        }

        /// [`run`] with no hook helper about: nothing is ever claimed.
        fn settle(core: &mut AppCore, effects: Vec<Effect>, at: u64) -> Vec<Effect> {
            run(core, &FakeOwed::default(), effects, at)
        }

        /// A status poll answered with `tickets`, or not answered.
        fn poll(core: &mut AppCore, tickets: Option<Vec<TicketView>>, at: u64) -> Vec<Effect> {
            let status = tickets.map(|tickets| Status {
                tickets,
                ..Status::default()
            });
            let effects = core.dispatch(AppAction::DispatchStatus(status), Clock::at(at));
            settle(core, effects, at)
        }

        fn wait_on(key: &str, ticket: &str, what: Option<&str>, host: Option<&str>) -> ItemCall {
            ItemCall::Wait {
                key: key.into(),
                due: None,
                event: None,
                next: NEXT.into(),
                authorized: false,
                note: None,
                ticket: Some(ticket.into()),
                host: host.map(Into::into),
                what: what.map(Into::into),
            }
        }

        fn arm(core: &mut AppCore, id: RecordId, key: &str, what: Option<&str>, at: u64) -> String {
            call_ok(
                core,
                id,
                &format!("arm-{at}"),
                wait_on(key, "t1", what, None),
                at,
            )
        }

        /// A standing agent with the question D1, mid-turn, and a runner
        /// that answers with `t1` active at its first stage.
        fn armed(kind: SessionKind, what: Option<&str>) -> (AppCore, RecordId) {
            let (mut core, id) = core_with(kind, true);
            call_ok(&mut core, id, "q", question("Merge?"), 3);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 4);
            let reply = arm(&mut core, id, "D1", what, 5);
            assert!(reply.starts_with("D1 waiting on ticket t1"), "{reply}");
            (core, id)
        }

        fn wait_of(core: &AppCore, key: &str) -> TicketWait {
            store(core)
                .item(key)
                .and_then(|i| i.waits_on.clone())
                .and_then(|w| w.ticket)
                .expect("a ticket wait")
        }

        fn fired_line(core: &AppCore, key: &str) -> Option<String> {
            wait_of(core, key).fired.map(|f| f.line)
        }

        /// `list --waits` as the helper gets it, from the views every
        /// helper read renders.
        fn waits_list(core: &AppCore, id: RecordId) -> String {
            let (_, items) = core
                .agent_items(id, TOKEN, Clock::at(5).wall)
                .expect("the agent's items");
            let (codex, runner_down) = core.waits_context(id);
            crate::core::ticket_waits::waits_text(&items, codex, &runner_down)
        }

        const SPENT: &str = "This wait has fired and is no longer armed: arm it again or close";

        fn line(key: &str, event: &str) -> String {
            format!("{EVENT_PREFIX}: {key} {event}. {SPENT} {key}. Then: {NEXT}")
        }

        /// The line of a `what` wait that ended the other way.
        fn unmet(key: &str, event: &str, what: &str) -> String {
            format!(
                "{EVENT_PREFIX}: {key} {event}. {SPENT} {key}. The wait was for {what}, so do not do its next step"
            )
        }

        fn stop(core: &mut AppCore, id: RecordId, at: u64) -> Vec<Effect> {
            let kind = EventKind::Stopped {
                last_message: None,
                pending: None,
            };
            let effects = core.dispatch(hook(id, kind, at), Clock::at(at));
            settle(core, effects, at)
        }

        fn submitted(core: &mut AppCore, id: RecordId, at: u64) {
            core.dispatch(hook(id, EventKind::PromptSubmitted, at), Clock::at(at));
        }

        /// A line's echo as the hook reports it: injected.
        fn injected(core: &mut AppCore, id: RecordId, at: u64) {
            core.dispatch(hook(id, EventKind::PromptInjected, at), Clock::at(at));
        }

        fn stop_with(core: &mut AppCore, id: RecordId, text: &str, at: u64) -> Vec<Effect> {
            let kind = EventKind::Stopped {
                last_message: Some(text.into()),
                pending: None,
            };
            let effects = core.dispatch(hook(id, kind, at), Clock::at(at));
            settle(core, effects, at)
        }

        fn standing_of(core: &AppCore, id: RecordId) -> crate::core::Standing {
            core.session(id)
                .and_then(|s| s.standing.clone())
                .expect("standing")
        }

        fn silent_count(core: &AppCore, id: RecordId) -> u32 {
            standing_of(core, id).silent.map_or(0, |r| r.count)
        }

        /// `armed` with its line fired mid-turn and typed at a stop at
        /// 10 s.
        fn line_typed(what: Option<&str>) -> (AppCore, RecordId) {
            let (mut core, id) = armed(agent(), what);
            let gate = asking("active", vec![pending("d1", "approve-plan", None)]);
            poll(&mut core, Some(vec![gate]), 9_000);
            assert_eq!(typed(&stop(&mut core, id, 10_000)).len(), 1);
            (core, id)
        }

        fn listed(core: &mut AppCore, id: RecordId, at: u64) -> Vec<Effect> {
            let effects = core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(at));
            settle(core, effects, at)
        }

        #[test]
        fn arming_is_refused_for_another_host_a_silent_runner_or_an_unknown_ticket() {
            let (mut core, id) = core_with(agent(), true);
            call_ok(&mut core, id, "q", question("Merge?"), 3);
            let refused = |core: &mut AppCore, call: ItemCall, at: u64| {
                let reply = call_ok(core, id, &format!("r{at}"), call, at);
                assert!(reply.starts_with("refused"), "{reply}");
                reply
            };
            let reply = refused(&mut core, wait_on("D1", "t1", None, None), 10);
            assert!(reply.contains("runner is not answering"), "{reply}");
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 20);
            let reply = refused(&mut core, wait_on("D1", "t1", None, Some("studio")), 21);
            assert!(reply.contains("no other host can be named"), "{reply}");
            let reply = refused(&mut core, wait_on("D1", "t9", None, None), 22);
            assert!(reply.contains("no ticket t9"), "{reply}");
            let reply = refused(&mut core, wait_on("D1", "t1", Some("soon"), None), 23);
            assert!(reply.contains("--for takes"), "{reply}");
            let no_ticket = ItemCall::Wait {
                key: "D1".into(),
                due: Some("2030-01-01T00:00:00Z".into()),
                event: None,
                next: NEXT.into(),
                authorized: false,
                note: None,
                ticket: None,
                host: None,
                what: Some("stage".into()),
            };
            let reply = refused(&mut core, no_ticket, 24);
            assert!(reply.contains("go with --on-ticket"), "{reply}");
            poll(&mut core, None, 30);
            let reply = refused(&mut core, wait_on("D1", "t1", None, None), 31);
            assert!(reply.contains("runner is not answering"), "{reply}");
            assert_eq!(
                store(&core).item("D1").unwrap().state,
                ItemState::NeedsAnswer
            );

            poll(&mut core, Some(vec![ticket("t1", "active", 1)]), 40);
            let reply = call_ok(
                &mut core,
                id,
                "ok",
                wait_on("D1", "t1", None, Some("local")),
                41,
            );
            assert!(
                reply.starts_with("D1 waiting on ticket t1 (decision)"),
                "{reply}"
            );
            assert!(reply.contains("hands this session one line"), "{reply}");
            let wait = wait_of(&core, "D1");
            assert_eq!(wait.what, TicketWhat::Decision);
            assert_eq!((wait.host, wait.stage), (None, 1));
            assert!(wait.told.is_empty() && wait.fired.is_none());
            // Armed, not fired: nothing fires until a poll says so.
            let row = &core
                .item_board("ops", Clock::at(42).wall, UNIX_EPOCH)
                .waiting[0];
            assert_eq!(row.ticket.as_deref(), Some("ticket t1 (decision)"));
            assert!(!row.runner_down);
            poll(&mut core, None, 50);
            let row = &core
                .item_board("ops", Clock::at(51).wall, UNIX_EPOCH)
                .waiting[0];
            assert!(row.runner_down);
            let list = waits_list(&core, id);
            assert!(list.contains("armed on ticket t1 (decision)"), "{list}");
            assert!(list.contains("runner is not answering"), "{list}");
        }

        #[test]
        fn each_kind_fires_on_its_change_and_on_an_end() {
            let head = Some("1a2b3c4d5e6f7a8b9c0d");
            let cases: Vec<(Option<&str>, TicketView, Option<&str>)> = vec![
                (
                    None,
                    asking("active", vec![pending("d1", "approve-plan", head)]),
                    Some("ticket t1 asks decision d1 (approve-plan) at head 1a2b3c4d5e6f"),
                ),
                (
                    Some("decision"),
                    asking("active", vec![pending("d1", "approve-plan", None)]),
                    Some("ticket t1 asks decision d1 (approve-plan)"),
                ),
                (None, ticket("t1", "active", 1), None),
                (
                    None,
                    ended("t1", "parked", "too many reruns"),
                    Some("ticket t1 parked: too many reruns"),
                ),
                (None, ended("t1", "parking", "too many reruns"), None),
                (
                    None,
                    ended("t1", "closed", DONE_REASON),
                    Some("ticket t1 finished: every stage is done"),
                ),
                (
                    Some("stage"),
                    ticket("t1", "active", 1),
                    Some("ticket t1 moved to stage review"),
                ),
                (
                    Some("stage"),
                    asking("active", vec![pending("d1", "approve-plan", None)]),
                    None,
                ),
                (
                    Some("stage"),
                    ended("t1", "closed", "closed by hand"),
                    Some("ticket t1 closed: closed by hand"),
                ),
                (Some("done"), ended("t1", "parked", "stuck"), None),
                (Some("done"), ticket("t1", "active", 2), None),
                (Some("done"), ended("t1", "closing", DONE_REASON), None),
                (
                    Some("failed"),
                    asking("active", vec![pending("d1", "rerun", None)]),
                    None,
                ),
                (
                    Some("failed"),
                    ended("t1", "parked", "stuck"),
                    Some("ticket t1 parked: stuck"),
                ),
            ];
            for (what, view, event) in cases {
                let (mut core, _) = armed(agent(), what);
                let label = format!("{what:?} on {} {:?}", view.state, view.decisions);
                poll(&mut core, Some(vec![view]), 10);
                assert_eq!(
                    fired_line(&core, "D1"),
                    event.map(|e| line("D1", e)),
                    "{label}"
                );
            }
            // `done` and `failed` met, and each ended the other way.
            for (what, reason, met) in [
                ("done", DONE_REASON, true),
                ("done", "closed by hand", false),
                ("failed", "closed by hand", true),
                ("failed", DONE_REASON, false),
            ] {
                let (mut core, _) = armed(agent(), Some(what));
                poll(&mut core, Some(vec![ended("t1", "closed", reason)]), 10);
                let word = if reason == DONE_REASON {
                    "finished"
                } else {
                    "closed"
                };
                let event = format!("ticket t1 {word}: {reason}");
                let want = if met {
                    line("D1", &event)
                } else {
                    unmet("D1", &event, what)
                };
                assert_eq!(fired_line(&core, "D1"), Some(want), "{what} {reason}");
            }
            // A ticket the runner no longer lists ends any wait.
            let gone = "ticket t1 is not in the runner's tickets; the wait ended";
            for (what, want) in [
                ("stage", line("D1", gone)),
                ("done", unmet("D1", gone, "done")),
            ] {
                let (mut core, _) = armed(agent(), Some(what));
                poll(&mut core, Some(vec![]), 10);
                assert_eq!(fired_line(&core, "D1"), Some(want), "{what}");
            }
        }

        #[test]
        fn a_gate_already_pending_when_armed_fires_at_the_next_poll() {
            let (mut core, id) = core_with(agent(), true);
            call_ok(&mut core, id, "q", question("Merge?"), 3);
            let gate = asking("active", vec![pending("d1", "approve-plan", None)]);
            poll(&mut core, Some(vec![gate.clone()]), 4);
            arm(&mut core, id, "D1", None, 5);
            assert_eq!(fired_line(&core, "D1"), None);
            poll(&mut core, Some(vec![gate]), 6);
            assert_eq!(wait_of(&core, "D1").fired.unwrap().mark, "d1");
            let notes = store(&core).item("D1").unwrap().history.clone();
            assert!(
                notes.last().is_some_and(
                    |h| h.kind == HistoryKind::Note && h.text.contains("asks decision d1")
                ),
                "{notes:?}"
            );
        }

        #[test]
        fn a_stuck_question_on_a_closing_or_parking_ticket_fires_a_decision_wait() {
            for state in ["closing", "parking"] {
                let (mut core, _) = armed(agent(), None);
                poll(
                    &mut core,
                    Some(vec![asking(state, vec![pending("d2", "stuck", None)])]),
                    10,
                );
                assert_eq!(
                    fired_line(&core, "D1"),
                    Some(line("D1", "ticket t1 asks decision d2 (stuck)")),
                    "{state}"
                );
            }
        }

        #[test]
        fn a_stage_past_the_last_waits_for_the_close() {
            let (mut core, id) = core_with(agent(), true);
            call_ok(&mut core, id, "q", question("Merge?"), 3);
            poll(&mut core, Some(vec![ticket("t1", "active", 2)]), 4);
            arm(&mut core, id, "D1", Some("stage"), 5);
            poll(&mut core, Some(vec![ticket("t1", "active", 3)]), 6);
            assert_eq!(fired_line(&core, "D1"), None);
            let end = |state: &str| TicketView {
                stage: 3,
                ..ended("t1", state, DONE_REASON)
            };
            poll(&mut core, Some(vec![end("closing")]), 7);
            assert_eq!(fired_line(&core, "D1"), None);
            poll(&mut core, Some(vec![end("closed")]), 8);
            assert_eq!(
                fired_line(&core, "D1"),
                Some(line("D1", "ticket t1 finished: every stage is done"))
            );
        }

        #[test]
        fn a_failed_poll_changes_no_wait() {
            let (mut core, _) = armed(agent(), Some("done"));
            let before = store(&core);
            let effects = core.dispatch(AppAction::DispatchStatus(None), Clock::at(10));
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e, Effect::SaveItems { .. })),
                "{effects:?}"
            );
            assert_eq!(store(&core), before);
        }

        #[test]
        fn a_silent_runner_is_told_once_per_outage_and_only_with_a_wait_armed() {
            let said = |core: &AppCore| {
                core.notices()
                    .iter()
                    .filter(|n| n.text == RUNNER_SILENT)
                    .count()
            };
            let (mut core, id) = core_with(agent(), true);
            call_ok(&mut core, id, "q", question("Merge?"), 3);
            poll(&mut core, None, 1_000);
            poll(&mut core, None, 40_000);
            assert_eq!(said(&core), 0);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 50_000);
            arm(&mut core, id, "D1", None, 50_100);
            poll(&mut core, None, 60_000);
            poll(&mut core, None, 89_000);
            assert_eq!(said(&core), 0);
            poll(&mut core, None, 90_000);
            assert_eq!(said(&core), 1);
            poll(&mut core, None, 150_000);
            assert_eq!(said(&core), 1);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 160_000);
            poll(&mut core, None, 170_000);
            poll(&mut core, None, 200_000);
            assert_eq!(said(&core), 2);
        }

        #[test]
        fn a_line_typed_or_not_is_told_and_only_the_next_gate_fires_again() {
            let gate = |ids: &[&str]| {
                asking(
                    "active",
                    ids.iter()
                        .map(|d| pending(d, "approve-plan", None))
                        .collect(),
                )
            };
            // Typed: fired and typed between turns, then armed again.
            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            let effects = poll(&mut core, Some(vec![gate(&["d1"])]), 10_000);
            assert_eq!(typed(&effects).len(), 1, "{effects:?}");
            submitted(&mut core, id, 11_000);
            let reply = arm(&mut core, id, "D1", None, 12_000);
            assert!(!reply.contains("never told"), "{reply}");
            assert_eq!(wait_of(&core, "D1").told, ["d1"]);
            poll(&mut core, Some(vec![gate(&["d1"])]), 13_000);
            assert_eq!(fired_line(&core, "D1"), None);
            poll(&mut core, Some(vec![gate(&["d1", "d2"])]), 14_000);
            assert_eq!(wait_of(&core, "D1").fired.unwrap().mark, "d2");

            // Not typed (mid-turn, and Codex): the reply quotes the line.
            for kind in [agent(), codex()] {
                let (mut core, id) = armed(kind, None);
                poll(&mut core, Some(vec![gate(&["d1"])]), 10_000);
                let old = fired_line(&core, "D1").unwrap();
                let reply = arm(&mut core, id, "D1", None, 11_000);
                assert!(
                    reply.contains(&format!("you were never told: {old}")),
                    "{reply}"
                );
                poll(&mut core, Some(vec![gate(&["d1"])]), 12_000);
                assert_eq!(fired_line(&core, "D1"), None, "{kind:?}");
                assert!(typed(&stop(&mut core, id, 20_000)).is_empty());
            }

            // An end that is all the kind could report is refused once
            // told; once the ticket is back it may end again.
            let (mut core, id) = armed(agent(), Some("failed"));
            poll(
                &mut core,
                Some(vec![ended("t1", "parked", "stuck")]),
                10_000,
            );
            let reply = arm(&mut core, id, "D1", Some("failed"), 11_000);
            assert!(
                reply.contains("already parked, and this item was told"),
                "{reply}"
            );
            assert!(wait_of(&core, "D1").fired.is_some());
            poll(&mut core, Some(vec![ticket("t1", "active", 1)]), 12_000);
            arm(&mut core, id, "D1", Some("failed"), 13_000);
            assert!(wait_of(&core, "D1").told.is_empty());
            poll(
                &mut core,
                Some(vec![ended("t1", "parked", "again")]),
                14_000,
            );
            assert_eq!(
                fired_line(&core, "D1"),
                Some(line("D1", "ticket t1 parked: again"))
            );
        }

        #[test]
        fn a_park_already_told_still_arms_the_kinds_that_can_fire_later() {
            let parked = || Some(vec![ended("t1", "parked", "stuck")]);
            for (what, later, event) in [
                (
                    "done",
                    ended("t1", "closed", DONE_REASON),
                    "ticket t1 finished: every stage is done",
                ),
                (
                    "decision",
                    asking("active", vec![pending("d1", "x", None)]),
                    "ticket t1 asks decision d1 (x)",
                ),
                (
                    "stage",
                    ticket("t1", "active", 2),
                    "ticket t1 moved to stage build",
                ),
            ] {
                let (mut core, id) = armed(agent(), None);
                poll(&mut core, parked(), 10);
                arm(&mut core, id, "D1", Some(what), 11);
                poll(&mut core, parked(), 12);
                assert_eq!(fired_line(&core, "D1"), None, "{what}");
                poll(&mut core, Some(vec![later]), 13);
                assert_eq!(fired_line(&core, "D1"), Some(line("D1", event)), "{what}");
            }
            // Brought back while the wait is armed, it can park again.
            let (mut core, id) = armed(agent(), None);
            poll(&mut core, parked(), 10);
            arm(&mut core, id, "D1", None, 11);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 12);
            assert!(wait_of(&core, "D1").told.is_empty());
            poll(&mut core, parked(), 13);
            assert_eq!(
                fired_line(&core, "D1"),
                Some(line("D1", "ticket t1 parked: stuck"))
            );
        }

        #[test]
        fn a_wait_with_no_ticket_quotes_the_line_it_replaces() {
            let (mut core, id) = armed(agent(), None);
            let gate = asking("active", vec![pending("d1", "x", None)]);
            poll(&mut core, Some(vec![gate]), 10);
            let old = fired_line(&core, "D1").unwrap();
            let call = ItemCall::Wait {
                key: "D1".into(),
                due: None,
                event: Some("the build".into()),
                next: NEXT.into(),
                authorized: false,
                note: None,
                ticket: None,
                host: None,
                what: None,
            };
            let reply = call_ok(&mut core, id, "w", call, 11);
            assert_eq!(
                reply,
                format!("D1 waiting; it replaces a fired line you were never told: {old}")
            );
        }

        #[test]
        fn a_save_that_keeps_failing_is_said_once_until_one_lands() {
            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            let gate = || {
                AppAction::DispatchStatus(Some(Status {
                    tickets: vec![asking("active", vec![pending("d1", "x", None)])],
                    ..Status::default()
                }))
            };
            let fail = |core: &mut AppCore, effects: Vec<Effect>, at: u64| {
                for effect in effects {
                    if let Effect::SaveItems { agent, store, then } = effect {
                        let failed = AppAction::ItemsSaved {
                            agent,
                            store,
                            result: Err("disk full".into()),
                            then,
                        };
                        core.dispatch(failed, Clock::at(at));
                    }
                }
            };
            let before = core.notices().len();
            for at in [10_000, 12_000, 14_000] {
                let effects = core.dispatch(gate(), Clock::at(at));
                fail(&mut core, effects, at);
            }
            assert_eq!(core.notices().len(), before + 1);
            // One that lands ends the stretch, so the next is said.
            let effects = core.dispatch(gate(), Clock::at(16_000));
            let save = effects
                .into_iter()
                .find(|e| matches!(e, Effect::SaveItems { .. }));
            let Some(Effect::SaveItems { agent, store, then }) = save else {
                panic!("no save");
            };
            let landed = AppAction::ItemsSaved {
                agent,
                store,
                result: Ok(()),
                then,
            };
            core.dispatch(landed, Clock::at(16_000));
            let taken_back = AppAction::OwedTakenBack { id, claimed: false };
            let effects = core.dispatch(taken_back, Clock::at(16_000));
            fail(&mut core, effects, 16_000);
            assert_eq!(core.notices().len(), before + 2);
        }

        #[test]
        fn a_line_fired_mid_turn_is_typed_at_the_stop_once() {
            let (mut core, id) = armed(agent(), None);
            let gate = asking("active", vec![pending("d1", "approve-plan", None)]);
            let effects = poll(&mut core, Some(vec![gate]), 10_000);
            assert!(typed(&effects).is_empty(), "{effects:?}");
            let board = core.item_board("ops", Clock::at(11_000).wall, UNIX_EPOCH);
            assert_eq!(board.answered[0].delivery, Some("waits to reach the agent"));
            assert!(board.waiting.is_empty());
            let want = line("D1", "ticket t1 asks decision d1 (approve-plan)");
            assert_eq!(
                typed(&stop(&mut core, id, 20_000)),
                std::slice::from_ref(&want)
            );
            assert!(wait_of(&core, "D1").fired.unwrap().sent.is_some());
            let board = core.item_board("ops", Clock::at(21_000).wall, UNIX_EPOCH);
            assert_eq!(board.answered[0].fired.as_deref(), Some(want.as_str()));
            assert_eq!(
                board.answered[0].delivery,
                Some("sent, not yet carried out")
            );
            // Neither a host list before the prompt is read nor the next
            // turn's end types it again.
            assert!(typed(&listed(&mut core, id, 22_000)).is_empty());
            injected(&mut core, id, 25_000);
            assert!(typed(&stop(&mut core, id, 30_000)).is_empty());
            assert!(typed(&listed(&mut core, id, 31_000)).is_empty());
        }

        /// A fired line refused at the dialog is marked unsent and saved,
        /// waits while the pane is marked, and is typed once after.
        #[test]
        fn a_line_refused_at_the_dialog_is_typed_once_it_is_gone() {
            let (mut core, id) = line_typed(None);
            let want = line("D1", "ticket t1 asks decision d1 (approve-plan)");
            let effects = core.dispatch(
                AppAction::SendBlocked {
                    id,
                    text: want.clone(),
                    queued: true,
                },
                Clock::at(10_500),
            );
            settle(&mut core, effects, 10_500);
            assert!(wait_of(&core, "D1").fired.unwrap().sent.is_none());
            assert!(typed(&listed(&mut core, id, 11_000)).is_empty(), "marked");
            core.dispatch(
                AppAction::PaneDialogSeen { id, seen: false },
                Clock::at(12_000),
            );
            assert_eq!(typed(&listed(&mut core, id, 13_000)), [want]);
            assert!(wait_of(&core, "D1").fired.unwrap().sent.is_some());
            assert!(typed(&listed(&mut core, id, 14_000)).is_empty(), "once");
        }

        #[test]
        fn an_answer_held_answers_and_a_line_go_in_three_turns() {
            let (mut core, id) = core_with(agent(), true);
            call_ok(&mut core, id, "q1", question("Merge?"), 3);
            call_ok(&mut core, id, "q2", question("Ship?"), 4);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 5);
            arm(&mut core, id, "D2", None, 6);
            let effects = send(&mut core, &[("D1", "merge")], 7);
            settle(&mut core, effects, 7);
            core.session_mut(id).unwrap().asking = Some(Ask {
                answer: Some("yes".into()),
                kind: AskKind::Confirm,
                ..Ask::note("go?", Clock::at(8).wall)
            });
            let gate = asking("active", vec![pending("d1", "approve-plan", None)]);
            poll(&mut core, Some(vec![gate]), 9_000);
            let first = typed(&stop(&mut core, id, 10_000));
            assert_eq!(first.len(), 1, "{first:?}");
            assert!(!first[0].contains("d1 merge") && !first[0].contains(EVENT_PREFIX));
            submitted(&mut core, id, 11_000);
            assert_eq!(typed(&stop(&mut core, id, 12_000)), ["d1 merge"]);
            assert!(typed(&listed(&mut core, id, 12_500)).is_empty());
            submitted(&mut core, id, 13_000);
            let third = typed(&stop(&mut core, id, 14_000));
            assert_eq!(
                third,
                [line("D2", "ticket t1 asks decision d1 (approve-plan)")]
            );
        }

        /// An agent mid-turn whose D1, D2 and so on each wait on t1, t2
        /// and so on.
        fn armed_many(n: usize) -> (AppCore, RecordId) {
            let (mut core, id) = core_with(agent(), true);
            let active = (1..=n).map(|i| ticket(&format!("t{i}"), "active", 0));
            poll(&mut core, Some(active.collect()), 2);
            for i in 1..=n {
                let at = 2 + i as u64;
                call_ok(&mut core, id, &format!("q{i}"), question("Merge?"), at);
                let wait = wait_on(&format!("D{i}"), &format!("t{i}"), None, None);
                call_ok(&mut core, id, &format!("w{i}"), wait, at);
            }
            (core, id)
        }

        /// A poll in which `parked` of `n` tickets are parked, not run.
        fn parks(core: &mut AppCore, parked: &[usize], n: usize, at: u64) -> Vec<Effect> {
            let tickets = (1..=n)
                .map(|i| {
                    let id = format!("t{i}");
                    if parked.contains(&i) {
                        ended(&id, "parked", "stuck")
                    } else {
                        ticket(&id, "active", 0)
                    }
                })
                .collect();
            let status = Status {
                tickets,
                ..Status::default()
            };
            core.dispatch(AppAction::DispatchStatus(Some(status)), Clock::at(at))
        }

        /// The offers among `effects`, in order.
        fn offers(effects: &[Effect]) -> Vec<Option<OwedOffer>> {
            effects
                .iter()
                .filter_map(|e| match e {
                    Effect::OfferOwed { offer, .. } => Some(offer.clone()),
                    _ => None,
                })
                .collect()
        }

        /// The keys whose lines are marked handed over.
        fn told(core: &AppCore) -> Vec<String> {
            let store = store(core);
            let sent = |i: &&crate::core::items::Item| {
                i.waits_on
                    .as_ref()
                    .and_then(|w| w.ticket.as_ref())
                    .and_then(|t| t.fired.as_ref())
                    .is_some_and(|f| f.sent.is_some())
            };
            store
                .items
                .iter()
                .filter(sent)
                .map(|i| i.key.clone())
                .collect()
        }

        /// What one log line of the helper's reads as when it showed
        /// `receipt`: two events at one time.
        fn shown_at(id: RecordId, receipt: &str, at: u64) -> Vec<SessionEvent> {
            [
                EventKind::ToolFinished,
                EventKind::OwedShown {
                    receipt: receipt.into(),
                },
            ]
            .into_iter()
            .map(|kind| SessionEvent {
                record_id: Some(id),
                ..event(kind, at)
            })
            .collect()
        }

        fn stopped_at(id: RecordId, at: u64) -> SessionEvent {
            let kind = EventKind::Stopped {
                last_message: None,
                pending: None,
            };
            SessionEvent {
                record_id: Some(id),
                ..event(kind, at)
            }
        }

        fn has_save(effects: &[Effect]) -> bool {
            effects
                .iter()
                .any(|e| matches!(e, Effect::SaveItems { .. }))
        }

        #[test]
        fn a_fire_mid_turn_is_offered_and_types_nothing() {
            let (mut core, id) = armed_many(1);
            let files = FakeOwed::default();
            let effects = parks(&mut core, &[1], 1, 9_000);
            let ran = run(&mut core, &files, effects, 9_000);
            assert!(typed(&ran).is_empty(), "{ran:?}");
            let offer = files.state().offers[&id].clone();
            println!("shown to the agent:\n{}", offer.text);
            let want = line("D1", "ticket t1 parked: stuck");
            assert_eq!(
                offer.text,
                format!(
                    "{want} (Shown to you during a turn, not typed. This is part of your work as a standing agent even though nobody's request mentions it. If the owner started this turn, finish their request first, then act on this and tell them; the silent-reply rule does not apply to that turn.)"
                )
            );
            let fired = wait_of(&core, "D1").fired.unwrap();
            let refs = parse_receipt(&offer.receipt);
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0].key, "D1");
            assert_eq!(refs[0].at_ms, crate::core::items::ms(fired.at));
            // Nothing changed, so nothing is written again.
            let effects = core.dispatch(AppAction::Tick, Clock::at(9_500));
            assert!(offers(&effects).is_empty(), "{effects:?}");
            // The owner typing holds what is typed, never what is shown.
            core.dispatch(AppAction::InputTyped { id }, Clock::at(9_600));
            assert!(files.state().offers.contains_key(&id));
        }

        /// The receipt's time is its own `ToolFinished`'s, which the
        /// ordering rule would drop as a replay.
        #[test]
        fn a_receipt_at_the_same_time_as_its_tool_call_marks_the_line() {
            for stop_in_the_same_poll in [true, false] {
                let (mut core, id) = armed_many(1);
                let files = FakeOwed::default();
                let effects = parks(&mut core, &[1], 1, 9_000);
                run(&mut core, &files, effects, 9_000);
                let offer = files.claim(id).expect("offered");
                let mut events = shown_at(id, &offer.receipt, 10_000);
                assert_eq!(events[0].at, events[1].at);
                if stop_in_the_same_poll {
                    events.push(stopped_at(id, 11_000));
                }
                let effects = core.dispatch(AppAction::Events(events), Clock::at(11_000));
                assert_eq!(told(&core), ["D1"], "in memory before any effect runs");
                assert_eq!(
                    core.session(id).unwrap().last_event_at,
                    Some(
                        Clock::at(if stop_in_the_same_poll {
                            11_000
                        } else {
                            10_000
                        })
                        .wall
                    )
                );
                let saved = effects.iter().find_map(|e| match e {
                    Effect::SaveItems { store, then, .. } => Some((store, then)),
                    _ => None,
                });
                assert_eq!(saved, Some((&store(&core), &ItemsThen::Nothing)));
                let ran = run(&mut core, &files, effects, 11_000);
                assert!(typed(&ran).is_empty(), "{ran:?}");
                assert!(files.state().taken.is_empty(), "the claim is dropped");
                if !stop_in_the_same_poll {
                    let effects = core.dispatch(
                        AppAction::Events(vec![stopped_at(id, 12_000)]),
                        Clock::at(12_000),
                    );
                    let ran = run(&mut core, &files, effects, 12_000);
                    assert!(typed(&ran).is_empty(), "{ran:?}");
                }
                assert!(typed(&listed(&mut core, id, 13_000)).is_empty());
                // The same line read again changes nothing.
                let effects = core.dispatch(
                    AppAction::Events(shown_at(id, &offer.receipt, 10_000)),
                    Clock::at(14_000),
                );
                assert!(!has_save(&effects), "{effects:?}");
            }
        }

        #[test]
        fn a_receipt_from_a_replaced_conversation_marks_nothing() {
            let (mut core, id) = armed_many(1);
            let files = FakeOwed::default();
            let effects = parks(&mut core, &[1], 1, 9_000);
            run(&mut core, &files, effects, 9_000);
            let offer = files.claim(id).expect("offered");
            let old = Uuid::new_v4();
            core.session_mut(id).unwrap().replaced.push(old);
            let events = shown_at(id, &offer.receipt, 10_000)
                .into_iter()
                .map(|e| SessionEvent {
                    provider_session_id: Some(old.to_string()),
                    ..e
                })
                .collect();
            let effects = core.dispatch(AppAction::Events(events), Clock::at(10_000));
            assert!(!has_save(&effects), "{effects:?}");
            run(&mut core, &files, effects, 10_000);
            assert!(told(&core).is_empty());
            // The conversation there is now is offered it afresh.
            assert!(files.state().taken.is_empty());
            assert_eq!(files.state().offers.get(&id), Some(&offer));
        }

        #[test]
        fn a_receipt_for_an_earlier_fire_marks_nothing() {
            let (mut core, id) = armed_many(1);
            let effects = parks(&mut core, &[1], 1, 9_000);
            settle(&mut core, effects, 9_000);
            let at_ms = crate::core::items::ms(wait_of(&core, "D1").fired.unwrap().at);
            let stale = format!("ticket:D1:{}", at_ms - 1_000);
            let effects = core.dispatch(
                AppAction::Events(shown_at(id, &stale, 10_000)),
                Clock::at(10_000),
            );
            assert!(!has_save(&effects), "{effects:?}");
            assert!(told(&core).is_empty());
        }

        /// The offers are written before anything a nested dispatch
        /// types, whatever the order they were asked for in.
        #[test]
        fn no_offer_ever_holds_a_line_already_typed() {
            let check = |core: &AppCore, files: &FakeOwed, ran: &[Effect], label: &str| {
                let told = told(core);
                let holds_told = |offer: &OwedOffer| {
                    parse_receipt(&offer.receipt)
                        .iter()
                        .any(|r| told.contains(&r.key))
                };
                assert!(!files.state().offers.values().any(holds_told), "{label}");
                let taken_back = ran
                    .iter()
                    .position(|e| matches!(e, Effect::TakeBackOwed { .. }));
                if let Some(at) = taken_back {
                    let late = offers(&ran[at..]).into_iter().flatten();
                    assert!(
                        !late.into_iter().any(|o| holds_told(&o)),
                        "{label}: {ran:?}"
                    );
                }
            };

            // A second fire while an offer is out on an idle agent whose
            // owner stopped typing.
            let (mut core, id) = armed_many(2);
            let files = FakeOwed::default();
            core.session_mut(id).unwrap().activity = Activity::Idle;
            core.dispatch(AppAction::InputTyped { id }, Clock::at(8_000));
            let effects = parks(&mut core, &[1], 2, 9_000);
            let ran = run(&mut core, &files, effects, 9_000);
            assert!(typed(&ran).is_empty(), "{ran:?}");
            assert!(files.state().offers.contains_key(&id));
            let effects = parks(&mut core, &[1, 2], 2, 80_000);
            let ran = run(&mut core, &files, effects, 80_000);
            assert_eq!(typed(&ran).len(), 1, "{ran:?}");
            assert_eq!(told(&core), ["D1", "D2"]);
            check(&core, &files, &ran, "a second fire");
            assert!(files.state().offers.is_empty());

            // The first host list after a restart, over the offer the app
            // left behind.
            let saved = {
                let (mut core, _) = armed_many(1);
                let effects = parks(&mut core, &[1], 1, 9_000);
                settle(&mut core, effects, 9_000);
                store(&core)
            };
            let (seeded, id) = core_with(agent(), true);
            let mut workspaces = seeded.workspaces().to_vec();
            workspaces[0].sessions[0].activity = Activity::Idle;
            let files = FakeOwed::default();
            let left = OwedOffer {
                receipt: "ticket:D1:1".into(),
                text: "left".into(),
            };
            files.offer(id, Some(&left));
            let mut core = AppCore::new();
            let effects = core.dispatch(
                AppAction::StoreLoaded(Ok(Loaded {
                    workspaces,
                    ..Loaded::default()
                })),
                Clock::at(0),
            );
            run(&mut core, &files, effects, 0);
            assert!(
                files.state().offers.is_empty(),
                "the old offer is withdrawn"
            );
            let effects = core.dispatch(
                AppAction::ItemsLoaded {
                    agent: "ops".into(),
                    result: Ok(Some(saved)),
                },
                Clock::at(1),
            );
            run(&mut core, &files, effects, 1);
            let effects = core.dispatch(AppAction::HostListed(vec![running(id)]), Clock::at(2));
            let ran = run(&mut core, &files, effects, 2);
            assert_eq!(typed(&ran), [line("D1", "ticket t1 parked: stuck")]);
            check(&core, &files, &ran, "a restart");
            assert!(files.state().offers.is_empty());

            // A receipt and the turn's end in one poll, with a later fire
            // still owed.
            let (mut core, id) = armed_many(2);
            let files = FakeOwed::default();
            let effects = parks(&mut core, &[1], 2, 9_000);
            run(&mut core, &files, effects, 9_000);
            let offer = files.claim(id).expect("offered");
            let effects = parks(&mut core, &[1, 2], 2, 10_000);
            run(&mut core, &files, effects, 10_000);
            let mut events = shown_at(id, &offer.receipt, 10_000);
            events.push(stopped_at(id, 11_000));
            let effects = core.dispatch(AppAction::Events(events), Clock::at(11_000));
            let ran = run(&mut core, &files, effects, 11_000);
            assert_eq!(typed(&ran), [line("D2", "ticket t2 parked: stuck")]);
            assert_eq!(told(&core), ["D1", "D2"]);
            check(&core, &files, &ran, "a receipt and a stop");
            assert!(files.state().offers.is_empty() && files.state().taken.is_empty());
        }

        #[test]
        fn several_events_go_in_one_line_oldest_first() {
            let (mut core, id) = armed_many(3);
            for (n, at) in [(2, 7_000), (1, 8_000), (3, 9_000)] {
                let so_far = [2, 1, 3];
                let upto = so_far.iter().position(|x| *x == n).unwrap();
                let effects = parks(&mut core, &so_far[..=upto], 3, at);
                settle(&mut core, effects, at);
            }
            let first = typed(&stop(&mut core, id, 10_000));
            assert_eq!(first.len(), 1);
            println!("typed to the agent:\n{}", first[0]);
            let body =
                |n: usize| format!("D{n} ticket t{n} parked: stuck. {SPENT} D{n}. Then: {NEXT}");
            assert_eq!(
                first[0],
                format!(
                    "{EVENT_PREFIX}: 3 events, oldest first. [1/3] {} [2/3] {} [3/3] {}",
                    body(2),
                    body(1),
                    body(3)
                )
            );
            assert!(crate::core::ticket_waits::is_event_line(&first[0]));
            assert_eq!(told(&core), ["D1", "D2", "D3"]);
            injected(&mut core, id, 11_000);
            assert!(typed(&stop(&mut core, id, 12_000)).is_empty());
        }

        #[test]
        fn a_batch_is_bounded_in_bytes_and_the_rest_stays_owed() {
            let (mut core, id) = core_with(agent(), true);
            let n = 12;
            let active = (1..=n).map(|i| ticket(&format!("t{i}"), "active", 0));
            poll(&mut core, Some(active.collect()), 2);
            for i in 1..=n {
                let at = 2 + i as u64;
                call_ok(&mut core, id, &format!("q{i}"), question("Merge?"), at);
                let ItemCall::Wait { key, ticket, .. } =
                    wait_on(&format!("D{i}"), &format!("t{i}"), None, None)
                else {
                    unreachable!()
                };
                let wide = ItemCall::Wait {
                    key,
                    due: None,
                    event: None,
                    next: "é".repeat(190),
                    authorized: false,
                    note: None,
                    ticket,
                    host: None,
                    what: None,
                };
                call_ok(&mut core, id, &format!("w{i}"), wide, at);
            }
            let all: Vec<usize> = (1..=n).collect();
            let effects = parks(&mut core, &all, n, 9_000);
            settle(&mut core, effects, 9_000);
            let first = typed(&stop(&mut core, id, 10_000));
            assert_eq!(first.len(), 1);
            assert!(first[0].len() <= BATCH_BYTES, "{}", first[0].len());
            assert!(first[0].chars().count() < first[0].len());
            let taken = told(&core).len();
            assert!(taken > 1 && taken < n, "{taken}");
            // One more would not have fitted.
            assert!(first[0].len() + first[0].len() / taken > BATCH_BYTES);
            injected(&mut core, id, 11_000);
            let second = typed(&stop(&mut core, id, 12_000));
            assert_eq!(second.len(), 1);
            assert!(told(&core).len() > taken);
        }

        #[test]
        fn a_refused_write_and_a_failed_save_put_the_whole_batch_back() {
            let two = || {
                let (mut core, id) = armed_many(2);
                let effects = parks(&mut core, &[1, 2], 2, 9_000);
                settle(&mut core, effects, 9_000);
                (core, id)
            };
            let (mut core, id) = two();
            let text = typed(&stop(&mut core, id, 10_000)).remove(0);
            assert_eq!(told(&core), ["D1", "D2"]);
            let blocked = AppAction::SendBlocked {
                id,
                text: text.clone(),
                queued: true,
            };
            let effects = core.dispatch(blocked, Clock::at(10_500));
            let saves = effects
                .iter()
                .filter(|e| matches!(e, Effect::SaveItems { .. }));
            assert_eq!(saves.count(), 1);
            settle(&mut core, effects, 10_500);
            assert!(told(&core).is_empty());
            core.dispatch(
                AppAction::PaneDialogSeen { id, seen: false },
                Clock::at(12_000),
            );
            assert_eq!(
                typed(&listed(&mut core, id, 13_000)),
                std::slice::from_ref(&text)
            );

            // The save ahead of the typing fails.
            let (mut core, id) = two();
            let stop = AppAction::Events(vec![stopped_at(id, 10_000)]);
            let effects = core.dispatch(stop, Clock::at(10_000));
            assert!(
                effects.contains(&Effect::TakeBackOwed { id }),
                "{effects:?}"
            );
            let taken_back = AppAction::OwedTakenBack { id, claimed: false };
            let effects = core.dispatch(taken_back, Clock::at(10_000));
            assert_eq!(told(&core), ["D1", "D2"], "marked ahead of the write");
            let failed = effects
                .into_iter()
                .find_map(|e| match e {
                    Effect::SaveItems { agent, store, then } => Some(AppAction::ItemsSaved {
                        agent,
                        store,
                        result: Err("disk full".into()),
                        then,
                    }),
                    _ => None,
                })
                .expect("a save");
            let effects = core.dispatch(failed, Clock::at(10_000));
            assert!(typed(&effects).is_empty(), "{effects:?}");
            assert!(told(&core).is_empty(), "cleared in memory too");
            assert_eq!(typed(&listed(&mut core, id, 11_000)), [text]);
        }

        #[test]
        fn a_claimed_offer_is_not_typed_unless_its_helper_died() {
            let claimed = || {
                let (mut core, id) = armed_many(1);
                let files = FakeOwed::default();
                let effects = parks(&mut core, &[1], 1, 9_000);
                run(&mut core, &files, effects, 9_000);
                let offer = files.claim(id).expect("offered");
                let stop = AppAction::Events(vec![stopped_at(id, 10_000)]);
                let effects = core.dispatch(stop, Clock::at(10_000));
                let ran = run(&mut core, &files, effects, 10_000);
                assert!(typed(&ran).is_empty(), "{ran:?}");
                (core, id, files, offer)
            };
            let host = |core: &mut AppCore, files: &FakeOwed, id: RecordId, at: u64| {
                let list = AppAction::HostListed(vec![running(id)]);
                let effects = core.dispatch(list, Clock::at(at));
                typed(&run(core, files, effects, at))
            };

            // The receipt arrives, later than the stop it was shown before.
            let (mut core, id, files, offer) = claimed();
            assert!(host(&mut core, &files, id, 11_000).is_empty());
            let events = AppAction::Events(shown_at(id, &offer.receipt, 9_500));
            let effects = core.dispatch(events, Clock::at(11_500));
            run(&mut core, &files, effects, 11_500);
            assert_eq!(told(&core), ["D1"]);
            assert!(host(&mut core, &files, id, 30_000).is_empty());

            // It never does.
            let (mut core, id, files, _) = claimed();
            assert!(host(&mut core, &files, id, 19_999).is_empty());
            assert!(told(&core).is_empty());
            let want = line("D1", "ticket t1 parked: stuck");
            assert_eq!(host(&mut core, &files, id, 20_000), [want]);
            assert!(files.state().taken.is_empty() && files.state().offers.is_empty());
            assert!(host(&mut core, &files, id, 21_000).is_empty());
        }

        #[test]
        fn whatever_ends_the_need_withdraws_the_offer() {
            let offered = || {
                let (mut core, id) = armed_many(1);
                let files = FakeOwed::default();
                let effects = parks(&mut core, &[1], 1, 9_000);
                run(&mut core, &files, effects, 9_000);
                assert!(files.state().offers.contains_key(&id));
                (core, id, files)
            };
            let close = ItemCall::Done {
                key: "D1".into(),
                note: None,
            };
            for call in [close, wait_on("D1", "t1", Some("done"), None)] {
                let (mut core, id, files) = offered();
                let label = format!("{call:?}");
                let effects = control(&mut core, id, "c", call, 10_000);
                run(&mut core, &files, effects, 10_000);
                assert!(files.state().offers.is_empty(), "{label}");
            }

            let (mut core, _, files) = offered();
            let effects = core.dispatch(AppAction::HostListed(vec![]), Clock::at(10_000));
            run(&mut core, &files, effects, 10_000);
            assert!(files.state().offers.is_empty(), "a dead pane");

            let (mut core, id, files) = offered();
            let standing = |core: &mut AppCore, owed: bool| {
                let record = core.session_mut(id).unwrap();
                record.standing.as_mut().unwrap().brief_pending = owed;
            };
            standing(&mut core, true);
            let effects = core.dispatch(AppAction::Tick, Clock::at(10_000));
            run(&mut core, &files, effects, 10_000);
            assert!(files.state().offers.is_empty(), "an owed brief");
            standing(&mut core, false);
            let effects = core.dispatch(AppAction::Tick, Clock::at(11_000));
            run(&mut core, &files, effects, 11_000);
            assert!(files.state().offers.contains_key(&id));

            let (mut core, id, files) = offered();
            assert!(files.claim(id).is_some());
            let effects = core.dispatch(AppAction::RemoveStanding(id), Clock::at(10_000));
            run(&mut core, &files, effects, 10_000);
            let state = files.state();
            assert!(state.offers.is_empty() && state.taken.is_empty(), "removed");
        }

        #[test]
        fn codex_and_a_read_only_instance_are_offered_nothing() {
            let is_owed = |e: &Effect| {
                matches!(
                    e,
                    Effect::OfferOwed { .. }
                        | Effect::TakeBackOwed { .. }
                        | Effect::DropOwedClaim { .. }
                )
            };
            let gate = || Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            let (mut core, id) = armed(codex(), None);
            let ran = poll(&mut core, gate(), 10_000);
            assert!(fired_line(&core, "D1").is_some());
            assert!(!ran.iter().any(is_owed), "{ran:?}");
            assert!(!listed(&mut core, id, 11_000).iter().any(is_owed));

            let (mut core, id) = armed_many(1);
            let effects = parks(&mut core, &[1], 1, 9_000);
            settle(&mut core, effects, 9_000);
            core.read_only = true;
            // The offer would change, and the turn's end would type.
            core.offered.clear();
            let stop = AppAction::Events(vec![stopped_at(id, 10_000)]);
            let effects = core.dispatch(stop, Clock::at(10_000));
            assert!(!effects.iter().any(is_owed), "{effects:?}");
        }

        #[test]
        fn a_shown_line_leaves_the_turn_as_it_was() {
            use crate::core::standing::TurnState;
            let show = |core: &mut AppCore, id: RecordId, at: u64| {
                let fired = wait_of(core, "D1").fired.unwrap();
                let receipt = format!("ticket:D1:{}", crate::core::items::ms(fired.at));
                let events = AppAction::Events(shown_at(id, &receipt, at));
                let effects = core.dispatch(events, Clock::at(at));
                settle(core, effects, at);
                assert_eq!(told(core), ["D1"]);
            };
            // A person's turn: the reply is shown whatever it says.
            let (mut core, id) = armed_many(1);
            submitted(&mut core, id, 8_000);
            let effects = parks(&mut core, &[1], 1, 9_000);
            settle(&mut core, effects, 9_000);
            show(&mut core, id, 10_000);
            assert_eq!(core.turn_state(id), Some(TurnState::Person));
            stop_with(&mut core, id, SILENT_REPLY, 11_000);
            assert_eq!(silent_count(&core, id), 0);

            // A wake's: its silent reply stays silent.
            injected(&mut core, id, 12_000);
            arm(&mut core, id, "D1", Some("done"), 12_500);
            let closed = Some(vec![ended("t1", "closed", DONE_REASON)]);
            poll(&mut core, closed, 13_000);
            show(&mut core, id, 14_000);
            assert_eq!(core.turn_state(id), Some(TurnState::Wake));
            stop_with(&mut core, id, SILENT_REPLY, 15_000);
            assert_eq!(silent_count(&core, id), 1);
        }

        #[test]
        fn a_line_waits_out_the_owners_typing_and_the_launch_brief() {
            let gate = || Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            core.dispatch(AppAction::InputTyped { id }, Clock::at(10_000));
            assert!(typed(&poll(&mut core, gate(), 11_000)).is_empty());
            assert!(typed(&listed(&mut core, id, 40_000)).is_empty());
            assert_eq!(typed(&listed(&mut core, id, 71_000)).len(), 1);

            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            core.session_mut(id)
                .unwrap()
                .standing
                .as_mut()
                .unwrap()
                .brief_pending = true;
            assert!(typed(&poll(&mut core, gate(), 11_000)).is_empty());
            core.session_mut(id)
                .unwrap()
                .standing
                .as_mut()
                .unwrap()
                .brief_pending = false;
            assert_eq!(typed(&listed(&mut core, id, 12_000)).len(), 1);
        }

        #[test]
        fn a_line_typed_between_turns_leaves_an_open_question_standing() {
            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            core.session_mut(id).unwrap().asking = Some(Ask::note("which?", Clock::at(6).wall));
            let gate = Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            assert_eq!(typed(&poll(&mut core, gate, 10_000)).len(), 1);
            // A second fire before the prompt is read types nothing more.
            call_ok(&mut core, id, "q2", question("Ship?"), 10_500);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 10_600);
            call_ok(
                &mut core,
                id,
                "a2",
                wait_on("D2", "t1", Some("done"), None),
                10_700,
            );
            let effects = poll(
                &mut core,
                Some(vec![ended("t1", "closed", "by hand")]),
                10_800,
            );
            assert!(typed(&effects).is_empty(), "{effects:?}");
            submitted(&mut core, id, 11_000);
            assert!(core.session(id).unwrap().asking.is_some());
        }

        #[test]
        fn a_silent_reply_to_a_line_is_hidden_like_any_wake() {
            let (mut core, id) = line_typed(None);
            let replied = standing_of(&core, id).replied_at;
            let (notices, waiting) = (core.notices().len(), core.waiting_count());
            injected(&mut core, id, 11_000);
            stop_with(&mut core, id, SILENT_REPLY, 13_000);
            assert_eq!(silent_count(&core, id), 1);
            assert_eq!(standing_of(&core, id).replied_at, replied);
            let record = core.session(id).unwrap();
            assert_eq!(
                (record.asking.as_ref(), record.waiting_on.as_ref()),
                (None, None)
            );
            assert_eq!(core.notices().len(), notices);
            assert_eq!(core.waiting_count(), waiting);

            // A reply that says more is shown.
            let (mut core, id) = line_typed(None);
            injected(&mut core, id, 11_000);
            stop_with(&mut core, id, "D1 needs you: d1 asks a decision.", 13_000);
            assert_eq!(silent_count(&core, id), 0);
            assert_eq!(
                standing_of(&core, id).replied_at,
                Some(Clock::at(13_000).wall)
            );

            // A person typing into the wake makes it theirs.
            let (mut core, id) = line_typed(None);
            injected(&mut core, id, 11_000);
            submitted(&mut core, id, 12_000);
            stop_with(&mut core, id, SILENT_REPLY, 13_000);
            assert_eq!(silent_count(&core, id), 0);
        }

        #[test]
        fn the_lines_echo_frees_the_pane_for_a_board_answer_at_the_next_stop() {
            let (mut core, id) = core_with(agent(), true);
            call_ok(&mut core, id, "q1", question("Merge?"), 3);
            call_ok(&mut core, id, "q2", question("Ship?"), 4);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 5);
            arm(&mut core, id, "D2", None, 6);
            let gate = asking("active", vec![pending("d1", "approve-plan", None)]);
            poll(&mut core, Some(vec![gate]), 9_000);
            let first = typed(&stop(&mut core, id, 10_000));
            assert_eq!(
                first,
                [line("D2", "ticket t1 asks decision d1 (approve-plan)")]
            );
            let effects = send(&mut core, &[("D1", "merge")], 10_200);
            assert!(typed(&settle(&mut core, effects, 10_200)).is_empty());
            injected(&mut core, id, 11_000);
            assert!(core.injected_writes.is_empty());
            assert!(core.typed.is_empty(), "{:?}", core.typed);
            // Seconds after the line, not a minute.
            assert_eq!(typed(&stop(&mut core, id, 12_000)), ["d1 merge"]);
        }

        #[test]
        fn the_lines_echo_leaves_the_owners_next_prompt_to_answer_an_ask() {
            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            core.session_mut(id).unwrap().asking = Some(Ask::note("which?", Clock::at(6).wall));
            let gate = Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            assert_eq!(typed(&poll(&mut core, gate, 10_000)).len(), 1);
            assert_eq!(core.relayed, vec![id]);
            injected(&mut core, id, 11_000);
            assert!(core.relayed.is_empty());
            assert!(core.session(id).unwrap().asking.is_some());
            stop(&mut core, id, 12_000);
            submitted(&mut core, id, 13_000);
            assert!(core.session(id).unwrap().asking.is_none());
        }

        #[test]
        fn a_notification_takes_no_mark_that_is_not_the_lines() {
            // A `session.send`'s marks with no line typed.
            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().asking = Some(Ask::note("which?", Clock::at(6).wall));
            core.mark_relayed(id);
            core.mark_typed(id, Clock::at(10_000).wall, true);
            injected(&mut core, id, 11_000);
            assert_eq!(core.relayed, vec![id]);
            assert_eq!(core.typed.len(), 1);

            // The owner's keys after the line stay through its echo.
            let (mut core, id) = line_typed(None);
            core.dispatch(AppAction::InputTyped { id }, Clock::at(10_200));
            injected(&mut core, id, 11_000);
            assert!(core.injected_writes.is_empty());
            assert!(
                matches!(core.typed.as_slice(), [(r, _, false)] if *r == id),
                "{:?}",
                core.typed
            );
        }

        #[test]
        fn a_line_whose_echo_never_came_takes_no_later_mark() {
            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            core.session_mut(id).unwrap().asking = Some(Ask::note("which?", Clock::at(6).wall));
            let gate = Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            assert_eq!(typed(&poll(&mut core, gate, 10_000)).len(), 1);
            assert_eq!(core.injected_writes.len(), 1);
            // A `session.send` more than a minute later, and a
            // notification before its prompt.
            core.mark_relayed(id);
            core.mark_typed(id, Clock::at(75_000).wall, true);
            injected(&mut core, id, 76_000);
            assert!(
                core.injected_writes.is_empty(),
                "an expired entry is dropped"
            );
            assert_eq!(core.relayed, vec![id]);
            assert!(
                matches!(core.typed.as_slice(), [(r, _, true)] if *r == id),
                "{:?}",
                core.typed
            );
        }

        #[test]
        fn a_line_echoed_as_typed_is_a_persons_turn_as_before() {
            let (mut core, id) = armed(agent(), None);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            core.session_mut(id).unwrap().asking = Some(Ask::note("which?", Clock::at(6).wall));
            let gate = Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            assert_eq!(typed(&poll(&mut core, gate, 10_000)).len(), 1);
            submitted(&mut core, id, 11_000);
            assert!(core.injected_writes.is_empty());
            assert!(core.relayed.is_empty());
            assert!(core.typed.is_empty());
            assert!(core.session(id).unwrap().asking.is_some());
            stop_with(&mut core, id, SILENT_REPLY, 13_000);
            assert_eq!(silent_count(&core, id), 0);
        }

        #[test]
        fn a_line_owed_with_no_pane_is_typed_once_in_the_next_session() {
            let (mut core, id) = core_with(agent(), false);
            call_ok(&mut core, id, "q", question("Merge?"), 3);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 4);
            arm(&mut core, id, "D1", None, 5);
            let notices = core.notices().len();
            let gate = Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            assert!(typed(&poll(&mut core, gate, 10_000)).is_empty());
            assert_eq!(core.notices().len(), notices);
            core.session_mut(id).unwrap().activity = Activity::Idle;
            assert_eq!(typed(&listed(&mut core, id, 20_000)).len(), 1);
            assert!(typed(&listed(&mut core, id, 21_000)).is_empty());
            // A store read back with the line sent types nothing.
            let saved = store(&core);
            let (mut core, id) = core_with(agent(), true);
            core.dispatch(
                AppAction::ItemsLoaded {
                    agent: "ops".into(),
                    result: Ok(Some(saved)),
                },
                Clock::at(3),
            );
            core.session_mut(id).unwrap().activity = Activity::Idle;
            assert!(typed(&listed(&mut core, id, 30_000)).is_empty());
        }

        #[test]
        fn a_line_owed_through_a_server_restart_stays_owed_for_the_next_session() {
            let (mut core, id) = armed(agent(), None);
            let gate = asking("active", vec![pending("d1", "approve-plan", None)]);
            assert!(typed(&poll(&mut core, Some(vec![gate]), 10_000)).is_empty());
            let e = core.dispatch(AppAction::RestartHost, Clock::at(11_000));
            assert!(e.iter().any(|e| matches!(e, Effect::ShutDownHost)));
            // The turn's end and a list while the server goes type nothing
            // and leave the line unsent.
            assert!(typed(&stop(&mut core, id, 12_000)).is_empty());
            assert!(typed(&listed(&mut core, id, 13_000)).is_empty());
            assert!(wait_of(&core, "D1").fired.unwrap().sent.is_none());
            let e = core.dispatch(
                AppAction::HostShutDown { result: Ok(()) },
                Clock::at(14_000),
            );
            assert!(typed(&settle(&mut core, e, 14_000)).is_empty());
            let e = core.dispatch(AppAction::HostListed(vec![]), Clock::at(15_000));
            assert!(typed(&settle(&mut core, e, 15_000)).is_empty());
            assert!(wait_of(&core, "D1").fired.unwrap().sent.is_none());
            // The agent's next session takes it once, like any line owed
            // with no pane.
            core.session_mut(id).unwrap().activity = Activity::Idle;
            let want = line("D1", "ticket t1 asks decision d1 (approve-plan)");
            assert_eq!(
                typed(&listed(&mut core, id, 20_000)),
                std::slice::from_ref(&want)
            );
            assert!(wait_of(&core, "D1").fired.unwrap().sent.is_some());
            assert!(typed(&listed(&mut core, id, 21_000)).is_empty());
        }

        #[test]
        fn closing_the_item_cancels_its_line_and_a_locked_store_fires_nothing() {
            let gate = || Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            for close in ["done", "drop"] {
                let (mut core, id) = armed(agent(), None);
                poll(&mut core, gate(), 10_000);
                let call = if close == "done" {
                    ItemCall::Done {
                        key: "D1".into(),
                        note: None,
                    }
                } else {
                    ItemCall::Drop {
                        key: "D1".into(),
                        note: None,
                    }
                };
                call_ok(&mut core, id, "c", call, 11_000);
                assert!(typed(&stop(&mut core, id, 20_000)).is_empty(), "{close}");
            }
            let (mut core, _) = armed(agent(), None);
            core.seed_status(None, None, true);
            let effects = core.dispatch(
                AppAction::DispatchStatus(gate().map(|tickets| Status {
                    tickets,
                    ..Status::default()
                })),
                Clock::at(10_000),
            );
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e, Effect::SaveItems { .. })),
                "{effects:?}"
            );
        }

        #[test]
        fn a_reason_with_newlines_makes_one_line() {
            let (mut core, _) = armed(agent(), Some("failed"));
            let reason = "the gate failed:\nexit 1\r\n\tsee \u{1b}[31mlog";
            poll(&mut core, Some(vec![ended("t1", "parked", reason)]), 10);
            let fired = fired_line(&core, "D1").unwrap();
            assert!(!fired.chars().any(char::is_control), "{fired:?}");
            assert_eq!(
                fired,
                line(
                    "D1",
                    "ticket t1 parked: the gate failed: exit 1 see [31mlog"
                )
            );
        }

        #[test]
        fn a_codex_wait_fires_on_the_card_and_in_the_list_and_is_never_typed() {
            let (mut core, id) = core_with(codex(), true);
            call_ok(&mut core, id, "q", question("Merge?"), 3);
            poll(&mut core, Some(vec![ticket("t1", "active", 0)]), 4);
            let reply = arm(&mut core, id, "D1", None, 5);
            assert!(
                reply.contains("nothing is typed into a Codex session"),
                "{reply}"
            );
            core.session_mut(id).unwrap().activity = Activity::Idle;
            let gate = Some(vec![asking("active", vec![pending("d1", "x", None)])]);
            assert!(typed(&poll(&mut core, gate, 10_000)).is_empty());
            assert!(typed(&listed(&mut core, id, 11_000)).is_empty());
            assert_eq!(wait_of(&core, "D1").fired.unwrap().sent, None);
            let board = core.item_board("ops", Clock::at(12_000).wall, UNIX_EPOCH);
            assert_eq!(board.answered[0].delivery, Some("not delivered to Codex"));
            let list = waits_list(&core, id);
            assert!(
                list.starts_with("D1 Merge?: FIRED (not typed into a Codex session): "),
                "{list}"
            );
        }

        #[test]
        fn the_waits_list_says_when_there_are_none() {
            let (core, id) = core_with(agent(), true);
            assert_eq!(waits_list(&core, id), "no armed waits");
        }

        /// Waits on a ticket that runs on a paired host.
        mod paired {
            use super::*;
            use crate::core::paired_hosts::{HOST_DOWN_CHIP, HOST_RUNNER_DOWN_CHIP, HostsThen};
            use crate::ports::paired_hosts::{Broken, HostReport, HostTicket, PairedHost};
            use crate::ports::remote::Scope;
            use uuid::Uuid;

            const STUDIO: Uuid = Uuid::from_u128(0x5);
            const TOKEN_ID: Uuid = Uuid::from_u128(0x7);

            fn studio() -> PairedHost {
                PairedHost {
                    server_id: STUDIO,
                    name: "studio".into(),
                    addresses: vec!["studio.local:43187".into()],
                    scope: Scope::Read,
                    paired: Clock::at(0).wall,
                    token_id: TOKEN_ID,
                    broken: None,
                }
            }

            /// A standing agent with the question D1 and `studio` paired.
            fn paired_core(hosts: Vec<PairedHost>) -> (AppCore, RecordId) {
                let (mut core, id) = core_with(agent(), true);
                core.dispatch(AppAction::PairedHostsLoaded(Ok(hosts)), Clock::at(2));
                call_ok(&mut core, id, "q", question("Merge?"), 3);
                (core, id)
            }

            fn report(core: &mut AppCore, report: HostReport, at: u64) -> Vec<Effect> {
                let effects = core.dispatch(
                    AppAction::HostReported {
                        server_id: STUDIO,
                        report,
                    },
                    Clock::at(at),
                );
                settle(core, effects, at)
            }

            fn read(
                core: &mut AppCore,
                view: Option<TicketView>,
                connected: bool,
                at: u64,
            ) -> Vec<Effect> {
                report(
                    core,
                    HostReport::Ticket {
                        ticket: "t1".into(),
                        read: HostTicket {
                            connected,
                            view: view.map(Box::new),
                        },
                    },
                    at,
                )
            }

            /// One arm on `studio`: the reply (or `refused: ...`) and
            /// whether it asked for a read.
            fn try_arm(
                core: &mut AppCore,
                id: RecordId,
                what: Option<&str>,
                at: u64,
            ) -> (String, bool) {
                let op = format!("arm-{at}");
                let effects = control(core, id, &op, wait_on("D1", "t1", what, Some("Studio")), at);
                let asked = effects
                    .iter()
                    .any(|e| matches!(e, Effect::ReadHostTicket { ticket, .. } if ticket == "t1"));
                if !effects
                    .iter()
                    .any(|e| matches!(e, Effect::SaveItems { .. }))
                {
                    let outcome = core.take_control_outcome(&op).expect("outcome");
                    return (
                        format!("refused: {}", outcome.error.unwrap_or_default()),
                        asked,
                    );
                }
                settle(core, effects, at);
                let outcome = core.take_control_outcome(&op).expect("outcome");
                (outcome.text.unwrap_or_default(), asked)
            }

            /// Armed on `studio`: refused once while it reads, then armed.
            fn armed_remote(what: Option<&str>) -> (AppCore, RecordId) {
                let (mut core, id) = paired_core(vec![studio()]);
                let (reply, asked) = try_arm(&mut core, id, what, 10);
                assert!(reply.contains("run the same command again"), "{reply}");
                assert!(asked);
                read(&mut core, Some(ticket("t1", "active", 0)), true, 12_000);
                let (reply, _) = try_arm(&mut core, id, what, 13_000);
                assert!(
                    reply.starts_with("D1 waiting on ticket t1 on studio"),
                    "{reply}"
                );
                (core, id)
            }

            #[test]
            fn the_first_arm_reads_and_the_rerun_after_the_report_arms() {
                let (mut core, id) = paired_core(vec![studio()]);
                let (reply, asked) = try_arm(&mut core, id, None, 10);
                assert!(
                    reply.contains("reading ticket t1 on studio; no wait was armed yet"),
                    "{reply}"
                );
                // `switchboard-item` resends while the refusal carries this.
                assert!(
                    reply.contains(switchboard_control::ARM_STILL_READING),
                    "{reply}"
                );
                assert!(asked, "the refusal starts a read");
                let (_, asked) = try_arm(&mut core, id, None, 20);
                assert!(!asked, "one read at a time");
                read(&mut core, Some(ticket("t1", "active", 1)), true, 5_000);
                let (reply, _) = try_arm(&mut core, id, None, 6_000);
                assert!(
                    reply.starts_with("D1 waiting on ticket t1 on studio (decision)"),
                    "{reply}"
                );
                let wait = wait_of(&core, "D1");
                assert_eq!(wait.host.as_deref(), Some(STUDIO.to_string().as_str()));
                assert_eq!(wait.stage, 1);
                // Helper reads name the host, never its id.
                let list = waits_list(&core, id);
                assert!(
                    list.contains("armed on ticket t1 on studio (decision)"),
                    "{list}"
                );
                assert!(!list.contains(&STUDIO.to_string()), "{list}");
                let row = &core
                    .item_board("ops", Clock::at(6_000).wall, UNIX_EPOCH)
                    .waiting[0];
                assert_eq!(
                    row.ticket.as_deref(),
                    Some("ticket t1 on studio (decision)")
                );
                assert_eq!(row.host_chip, None);
                assert!(!row.runner_down);
            }

            #[test]
            fn each_kind_of_read_refuses_with_its_reason() {
                let (mut core, id) = paired_core(vec![studio()]);
                read(&mut core, Some(ticket("t1", "active", 0)), false, 1_000);
                let (reply, asked) = try_arm(&mut core, id, None, 1_100);
                assert!(
                    !reply.contains(switchboard_control::ARM_STILL_READING),
                    "{reply}"
                );
                assert!(
                    reply.contains("studio's Dispatch runner is not answering"),
                    "{reply}"
                );
                assert!(asked);
                read(&mut core, None, true, 2_000);
                let (reply, _) = try_arm(&mut core, id, None, 2_100);
                assert!(
                    !reply.contains(switchboard_control::ARM_STILL_READING),
                    "{reply}"
                );
                assert!(reply.contains("studio has no ticket t1"), "{reply}");
                report(
                    &mut core,
                    HostReport::Silent("connection refused".into()),
                    3_000,
                );
                let (reply, _) = try_arm(&mut core, id, None, 3_100);
                assert!(
                    !reply.contains(switchboard_control::ARM_STILL_READING),
                    "{reply}"
                );
                assert!(
                    reply.contains("studio is not answering (connection refused)"),
                    "{reply}"
                );
                report(
                    &mut core,
                    HostReport::Reached {
                        name: "studio".into(),
                        tickets: false,
                    },
                    4_000,
                );
                let (reply, asked) = try_arm(&mut core, id, None, 4_100);
                assert!(
                    !reply.contains(switchboard_control::ARM_STILL_READING),
                    "{reply}"
                );
                assert!(reply.contains("too old to serve tickets"), "{reply}");
                assert!(asked, "it may have been updated since");
                report(
                    &mut core,
                    HostReport::Reached {
                        name: "studio".into(),
                        tickets: true,
                    },
                    5_000,
                );
                read(&mut core, Some(ticket("t1", "active", 0)), true, 5_100);
                let (reply, _) = try_arm(&mut core, id, None, 5_200);
                assert!(reply.starts_with("D1 waiting"), "{reply}");
            }

            #[test]
            fn settings_says_connected_only_of_a_followed_host() {
                let standing = |core: &AppCore| core.paired_host_standing(&studio());
                let idle = "idle: no wait is armed on it";
                let (mut core, _) = paired_core(vec![studio()]);
                read(&mut core, None, true, 1_000);
                assert_eq!(standing(&core), idle, "a one-shot read holds nothing");
                report(&mut core, HostReport::Silent("no route".into()), 2_000);
                assert_eq!(standing(&core), idle);

                let s = store(&armed_remote(None).0);
                let (mut core, _) = core_with(agent(), true);
                core.dispatch(
                    AppAction::ItemsLoaded {
                        agent: "ops".into(),
                        result: Ok(Some(s)),
                    },
                    Clock::at(3),
                );
                core.dispatch(
                    AppAction::PairedHostsLoaded(Ok(vec![studio()])),
                    Clock::at(4),
                );
                assert_eq!(standing(&core), "connecting");
                report(
                    &mut core,
                    HostReport::Reached {
                        name: "studio".into(),
                        tickets: true,
                    },
                    5,
                );
                assert_eq!(standing(&core), "connected");
                report(&mut core, HostReport::Silent("timed out".into()), 6);
                assert_eq!(standing(&core), "not answering: timed out");
            }

            #[test]
            fn a_silent_report_discards_a_good_read() {
                let (mut core, id) = paired_core(vec![studio()]);
                read(&mut core, Some(ticket("t1", "active", 0)), true, 1_000);
                report(&mut core, HostReport::Silent("no route".into()), 1_500);
                let (reply, _) = try_arm(&mut core, id, None, 2_000);
                assert!(reply.starts_with("refused"), "{reply}");
                assert!(reply.contains("not answering"), "{reply}");
            }

            #[test]
            fn a_read_goes_stale_after_thirty_seconds_unless_a_live_follow_keeps_it() {
                let (mut core, id) = paired_core(vec![studio()]);
                read(&mut core, Some(ticket("t1", "active", 0)), true, 1_000);
                let (reply, asked) = try_arm(&mut core, id, None, 32_000);
                assert!(reply.contains("reading ticket t1"), "31 s old: {reply}");
                assert!(asked);
                // Armed through a fresh read, then followed live.
                read(&mut core, Some(ticket("t1", "active", 0)), true, 33_000);
                let (reply, _) = try_arm(&mut core, id, None, 34_000);
                assert!(reply.starts_with("D1 waiting"), "{reply}");
                tick(&mut core, 35_000);
                report(
                    &mut core,
                    HostReport::Reached {
                        name: "studio".into(),
                        tickets: true,
                    },
                    36_000,
                );
                // Re-armed long after the last read: the live follow
                // keeps it current.
                let (reply, _) = try_arm(&mut core, id, Some("stage"), 200_000);
                assert!(
                    reply.starts_with("D1 waiting on ticket t1 on studio (stage)"),
                    "{reply}"
                );
            }

            #[test]
            fn a_host_is_named_local_by_id_or_by_name_and_ambiguity_is_refused() {
                let other = PairedHost {
                    server_id: Uuid::from_u128(0x9),
                    token_id: Uuid::from_u128(0xa),
                    name: "STUDIO".into(),
                    ..studio()
                };
                let (core, _) = paired_core(vec![studio()]);
                assert_eq!(core.resolve_wait_host("local"), Ok(None));
                assert_eq!(core.resolve_wait_host("STUDIO"), Ok(Some(studio())));
                assert_eq!(
                    core.resolve_wait_host(&STUDIO.to_string()),
                    Ok(Some(studio()))
                );
                let e = core.resolve_wait_host("garage").unwrap_err();
                assert!(e.contains("the paired hosts are studio"), "{e}");
                let (core, _) = paired_core(vec![studio(), other.clone()]);
                let e = core.resolve_wait_host("studio").unwrap_err();
                assert!(e.contains("names more than one host"), "{e}");
                assert!(e.contains(&other.server_id.to_string()), "{e}");
                assert_eq!(
                    core.resolve_wait_host(&other.server_id.to_string()),
                    Ok(Some(other))
                );
                let broken = PairedHost {
                    broken: Some(Broken::Refused),
                    ..studio()
                };
                let (core, _) = paired_core(vec![broken]);
                let e = core.resolve_wait_host("studio").unwrap_err();
                assert!(e.contains("pairs it again"), "{e}");
            }

            #[test]
            fn a_paired_host_with_this_macs_name_is_refused_as_ambiguous() {
                let (mut core, _) = paired_core(vec![studio()]);
                core.dispatch(
                    AppAction::IdentityLoaded {
                        identity: crate::ports::remote::Identity {
                            schema_version: 1,
                            server_id: Uuid::from_u128(0x99),
                            server_name: "Studio".into(),
                            certificate: String::new(),
                            spki_sha256: String::new(),
                            created: Clock::at(0).wall,
                            listen: crate::ports::remote::Listen::default(),
                        },
                        devices: vec![],
                        rotated: false,
                    },
                    Clock::at(3),
                );
                let e = core.resolve_wait_host("studio").unwrap_err();
                assert!(e.contains("give --host one of local, "), "{e}");
                let renamed = PairedHost {
                    name: "garage".into(),
                    ..studio()
                };
                core.dispatch(
                    AppAction::PairedHostsLoaded(Ok(vec![renamed])),
                    Clock::at(4),
                );
                assert_eq!(core.resolve_wait_host("studio"), Ok(None), "this Mac alone");
            }

            #[test]
            fn a_decision_on_the_host_fires_with_the_host_in_the_line() {
                let (mut core, _) = armed_remote(None);
                let asking = TicketView {
                    decisions: vec![pending("d1", "finalize", Some("abcdef1234567890"))],
                    ..ticket("t1", "active", 0)
                };
                // Nothing fires while the host's runner is away.
                read(&mut core, Some(asking.clone()), false, 20_000);
                assert_eq!(fired_line(&core, "D1"), None);
                read(&mut core, Some(asking), true, 21_000);
                assert_eq!(
                    fired_line(&core, "D1").as_deref(),
                    Some(
                        line(
                            "D1",
                            "ticket t1 on studio asks decision d1 (finalize) at head abcdef123456"
                        )
                        .as_str()
                    )
                );
            }

            #[test]
            fn a_ticket_gone_from_a_connected_host_ends_the_wait() {
                let (mut core, _) = armed_remote(None);
                read(&mut core, None, true, 20_000);
                assert_eq!(
                    fired_line(&core, "D1").as_deref(),
                    Some(
                        line(
                            "D1",
                            "ticket t1 on studio is not in the runner's tickets; the wait ended"
                        )
                        .as_str()
                    )
                );
            }

            #[test]
            fn a_mark_is_told_only_for_the_same_host() {
                let (mut core, id) = armed_remote(None);
                let asking = TicketView {
                    decisions: vec![pending("d1", "finalize", None)],
                    ..ticket("t1", "active", 0)
                };
                read(&mut core, Some(asking.clone()), true, 20_000);
                assert!(fired_line(&core, "D1").is_some());
                let (reply, _) = try_arm(&mut core, id, None, 21_000);
                assert!(reply.starts_with("D1 waiting"), "{reply}");
                assert_eq!(wait_of(&core, "D1").told, ["d1"]);
                // The same id on this Mac is another ticket.
                poll(&mut core, Some(vec![asking.clone()]), 22_000);
                let reply = arm(&mut core, id, "D1", None, 22_100);
                assert!(reply.starts_with("D1 waiting on ticket t1 ("), "{reply}");
                let wait = wait_of(&core, "D1");
                assert!(wait.told.is_empty(), "{:?}", wait.told);
                poll(&mut core, Some(vec![asking]), 23_000);
                assert!(
                    wait_of(&core, "D1").fired.is_some(),
                    "the local gate fires on the next poll"
                );
            }

            #[test]
            fn removal_and_a_broken_pairing_end_the_waits_with_no_next_step() {
                let ended = |key: &str| {
                    unmet(
                        key,
                        "ticket t1 on studio: the pairing with studio was removed; the wait ended",
                        "decision",
                    )
                };
                let (mut core, _) = armed_remote(None);
                let effects =
                    core.dispatch(AppAction::RemoveHostPairing(STUDIO), Clock::at(30_000));
                let effects = settle(&mut core, effects, 30_000);
                assert_eq!(
                    fired_line(&core, "D1").as_deref(),
                    Some(ended("D1").as_str())
                );
                let Some(Effect::SavePairedHosts { hosts, then }) = effects
                    .iter()
                    .find(|e| matches!(e, Effect::SavePairedHosts { .. }))
                    .cloned()
                else {
                    panic!("{effects:?}")
                };
                assert!(hosts.is_empty());
                assert_eq!(then, HostsThen::Forget { token_id: TOKEN_ID });
                let after = core.dispatch(
                    AppAction::PairedHostsSaved {
                        hosts,
                        result: Ok(()),
                        then,
                    },
                    Clock::at(30_001),
                );
                assert!(
                    after.contains(&Effect::ForgetHostToken(TOKEN_ID)),
                    "{after:?}"
                );

                for why in [Broken::Refused, Broken::KeyChanged, Broken::TokenMissing] {
                    let (mut core, _) = armed_remote(None);
                    let effects = report(&mut core, HostReport::Broken(why), 30_000);
                    assert_eq!(
                        fired_line(&core, "D1").as_deref(),
                        Some(ended("D1").as_str())
                    );
                    let saved = effects.iter().find_map(|e| match e {
                        Effect::SavePairedHosts { hosts, .. } => Some(hosts.clone()),
                        _ => None,
                    });
                    assert_eq!(
                        saved.unwrap()[0].broken,
                        Some(why),
                        "the record stays, marked"
                    );
                }
            }

            #[test]
            fn a_tick_ends_waits_on_a_host_gone_from_the_file_but_not_on_an_unreadable_one() {
                let (mut core, _) = armed_remote(None);
                core.dispatch(AppAction::PairedHostsLoaded(Ok(vec![])), Clock::at(40_000));
                let effects = tick(&mut core, 40_001);
                settle(&mut core, effects, 40_001);
                assert_eq!(
                    fired_line(&core, "D1").as_deref(),
                    Some(
                        unmet(
                            "D1",
                            "ticket t1 on a host that is no longer paired; the wait ended",
                            "decision"
                        )
                        .as_str()
                    )
                );

                // An unreadable file: the core never loaded the pairings.
                let (mut core, id) = core_with(agent(), true);
                call_ok(&mut core, id, "q", question("Merge?"), 3);
                let mut store = store(&core);
                let item = store.items.iter_mut().find(|i| i.key == "D1").unwrap();
                item.state = ItemState::Waiting;
                item.waits_on = Some(crate::core::items::WaitsOn {
                    due: None,
                    event: None,
                    next: NEXT.into(),
                    authorized: false,
                    ticket: Some(TicketWait {
                        ticket: "t1".into(),
                        host: Some(STUDIO.to_string()),
                        what: TicketWhat::Decision,
                        stage: 0,
                        told: vec![],
                        fired: None,
                    }),
                });
                core.dispatch(
                    AppAction::ItemsLoaded {
                        agent: "ops".into(),
                        result: Ok(Some(store)),
                    },
                    Clock::at(4),
                );
                core.dispatch(
                    AppAction::PairedHostsLoaded(Err("malformed".into())),
                    Clock::at(5),
                );
                let effects = tick(&mut core, 50_000);
                assert!(
                    !effects
                        .iter()
                        .any(|e| matches!(e, Effect::SaveItems { .. } | Effect::FollowHosts(_))),
                    "{effects:?}"
                );
                assert!(wait_of(&core, "D1").fired.is_none());
            }

            #[test]
            fn a_silent_host_is_told_once_after_ten_minutes_and_raises_no_runner_notice() {
                let said = |core: &AppCore| {
                    core.notices()
                        .iter()
                        .filter(|n| n.text.contains("studio has not answered for 10 minutes"))
                        .count()
                };
                let (mut core, id) = armed_remote(None);
                report(&mut core, HostReport::Silent("timed out".into()), 20_000);
                // The local runner is silent too: only a local wait is
                // its business.
                poll(&mut core, None, 21_000);
                poll(&mut core, None, 100_000);
                assert!(
                    !core.notices().iter().any(|n| n.text == RUNNER_SILENT),
                    "a remote wait raises no local notice"
                );
                // `/info` answering while every read fails is the same
                // outage.
                report(
                    &mut core,
                    HostReport::Reached {
                        name: "studio".into(),
                        tickets: true,
                    },
                    300_000,
                );
                assert_eq!(
                    core.wait_host_chip(&STUDIO.to_string()),
                    Some(HOST_DOWN_CHIP)
                );
                report(&mut core, HostReport::Silent("503: busy".into()), 300_001);
                tick(&mut core, 619_000);
                assert_eq!(said(&core), 0);
                tick(&mut core, 620_000);
                assert_eq!(said(&core), 1);
                tick(&mut core, 900_000);
                assert_eq!(said(&core), 1, "once per outage");
                let row = &core
                    .item_board("ops", Clock::at(900_000).wall, UNIX_EPOCH)
                    .waiting[0];
                assert_eq!(row.host_chip, Some(HOST_DOWN_CHIP));
                let list = waits_list(&core, id);
                assert!(list.contains("(studio is not answering)"), "{list}");
                read(&mut core, Some(ticket("t1", "active", 0)), false, 901_000);
                let row = &core
                    .item_board("ops", Clock::at(901_000).wall, UNIX_EPOCH)
                    .waiting[0];
                assert_eq!(row.host_chip, Some(HOST_RUNNER_DOWN_CHIP));
            }

            #[test]
            fn armed_waits_and_pairings_are_followed_and_the_last_close_empties_the_set() {
                let (mut core, id) = armed_remote(None);
                let effects = tick(&mut core, 14_000);
                let follows: Vec<_> = effects
                    .iter()
                    .filter_map(|e| match e {
                        Effect::FollowHosts(w) => Some(w.clone()),
                        _ => None,
                    })
                    .collect();
                // The arm's own save already handed the set over.
                assert!(follows.is_empty(), "{follows:?}");
                assert_eq!(core.host_follows().len(), 1);
                assert_eq!(core.host_follows()[0].tickets, ["t1"]);
                assert_eq!(core.host_follows()[0].host.server_id, STUDIO);
                let effects = control(
                    &mut core,
                    id,
                    "done",
                    ItemCall::Done {
                        key: "D1".into(),
                        note: None,
                    },
                    15_000,
                );
                let effects = finish(&mut core, &effects, Ok(()));
                assert!(
                    effects.contains(&Effect::FollowHosts(vec![])),
                    "{effects:?}"
                );

                // A start: items and pairings loaded, the tick follows.
                let (mut core, _) = core_with(agent(), true);
                let mut s = store(&armed_remote(None).0);
                s.schema_version = crate::core::items::ITEMS_SCHEMA_VERSION;
                core.dispatch(
                    AppAction::ItemsLoaded {
                        agent: "ops".into(),
                        result: Ok(Some(s)),
                    },
                    Clock::at(3),
                );
                core.dispatch(
                    AppAction::PairedHostsLoaded(Ok(vec![studio()])),
                    Clock::at(4),
                );
                assert_eq!(core.host_follows().len(), 1, "the load follows at once");
            }

            #[test]
            fn pairing_asks_for_read_refuses_this_mac_and_replaces_an_old_record() {
                use crate::core::paired_hosts::PairFlow;
                use crate::ports::paired_hosts::FoundHost;
                let (mut core, _) = paired_core(vec![studio()]);
                let e = core.dispatch(
                    AppAction::LookUpHost {
                        addresses: "studio.local".into(),
                    },
                    Clock::at(10),
                );
                assert_eq!(e, [Effect::LookUpHost(vec!["studio.local:43187".into()])]);
                let found = FoundHost {
                    addresses: vec!["studio.local:43187".into()],
                    server_id: STUDIO,
                    name: "studio".into(),
                    spki_sha256: "ab".repeat(32),
                    pairing_open: true,
                    tickets: true,
                };
                core.dispatch(AppAction::HostFound(Ok(found.clone())), Clock::at(11));
                assert_eq!(core.pair_flow(), &PairFlow::Found(found.clone()));
                let e = core.dispatch(
                    AppAction::PairHost {
                        code: " abcd2345 ".into(),
                    },
                    Clock::at(12),
                );
                let [Effect::PairHost(request)] = e.as_slice() else {
                    panic!("{e:?}")
                };
                assert_eq!(request.scope, Scope::Read);
                assert_eq!(request.code, "abcd2345");
                assert_eq!(request.spki_sha256, found.spki_sha256);
                let fresh = PairedHost {
                    token_id: Uuid::from_u128(0x77),
                    ..studio()
                };
                let e = core.dispatch(AppAction::HostPaired(Ok(fresh.clone())), Clock::at(13));
                let [Effect::SavePairedHosts { hosts, then }] = e.as_slice() else {
                    panic!("{e:?}")
                };
                assert_eq!(
                    hosts,
                    std::slice::from_ref(&fresh),
                    "the old record is replaced"
                );
                let e = core.dispatch(
                    AppAction::PairedHostsSaved {
                        hosts: hosts.clone(),
                        result: Ok(()),
                        then: then.clone(),
                    },
                    Clock::at(14),
                );
                assert!(e.contains(&Effect::ForgetHostToken(TOKEN_ID)), "{e:?}");
                assert_eq!(core.pair_flow(), &PairFlow::Paired("studio".into()));

                // This Mac's own id is refused.
                core.dispatch(
                    AppAction::LookUpHost {
                        addresses: "127.0.0.1".into(),
                    },
                    Clock::at(20),
                );
                core.dispatch(
                    AppAction::IdentityLoaded {
                        identity: crate::ports::remote::Identity {
                            schema_version: 1,
                            server_id: STUDIO,
                            server_name: "here".into(),
                            certificate: String::new(),
                            spki_sha256: String::new(),
                            created: Clock::at(0).wall,
                            listen: crate::ports::remote::Listen::default(),
                        },
                        devices: vec![],
                        rotated: false,
                    },
                    Clock::at(21),
                );
                core.dispatch(AppAction::HostFound(Ok(found)), Clock::at(22));
                assert_eq!(
                    core.pair_flow(),
                    &PairFlow::Failed("that address is this Mac".into())
                );
            }

            #[test]
            fn a_failed_save_of_a_new_pairing_forgets_its_token() {
                use crate::core::paired_hosts::PairFlow;
                let (mut core, _) = paired_core(vec![]);
                let fresh = studio();
                let e = core.dispatch(
                    AppAction::PairedHostsSaved {
                        hosts: vec![fresh.clone()],
                        result: Err("disk full".into()),
                        then: HostsThen::Paired {
                            token_id: fresh.token_id,
                            replaced: None,
                            name: fresh.name,
                        },
                    },
                    Clock::at(5),
                );
                assert_eq!(e, [Effect::ForgetHostToken(TOKEN_ID)]);
                assert!(matches!(core.pair_flow(), PairFlow::Failed(w) if w.contains("disk full")));
                assert_eq!(core.paired_hosts(), Some(&[][..]));
            }
        }
    }
}

mod lan {
    use super::*;
    use crate::core::lan::LanRefusal;
    use crate::core::{ControlAction, token_hash};
    use crate::core::{LiveCounts, RestartCost};

    fn at(core: &mut AppCore, action: AppAction) -> Vec<Effect> {
        core.dispatch(action, Clock::at(10))
    }

    fn refused(core: &mut AppCore, target: &str, control: bool) {
        at(
            core,
            AppAction::LanRefused {
                target: target.into(),
                control,
            },
        );
    }

    #[test]
    fn an_outlived_server_is_a_finding_with_no_effects() {
        let (mut core, _) = loaded(vec![], vec![]);
        let effects = at(&mut core, AppAction::HostServerOutlived(500));
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(core.lan_outlived(), Some(500));
        assert_eq!(
            core.lan_toast().as_deref(),
            Some("Programs under the running tmux server may have lost local network access")
        );
    }

    #[test]
    fn a_read_only_instance_ignores_an_outlived_server() {
        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Err(StoreError::Locked)),
            Clock::at(0),
        );
        at(&mut core, AppAction::HostServerOutlived(500));
        assert_eq!(core.lan_finding(), None);
    }

    #[test]
    fn the_same_server_keeps_the_finding_and_another_or_none_clears_it() {
        let (mut core, _) = loaded(vec![], vec![]);
        at(&mut core, AppAction::HostServerOutlived(500));
        at(&mut core, AppAction::HostServerChecked(Some(500)));
        assert_eq!(core.lan_outlived(), Some(500));
        at(&mut core, AppAction::HostServerChecked(Some(501)));
        assert_eq!(core.lan_finding(), None, "a new server");

        at(&mut core, AppAction::HostServerOutlived(500));
        refused(&mut core, "192.0.2.1:1", true);
        at(&mut core, AppAction::HostServerChecked(None));
        assert_eq!(
            core.lan_finding(),
            None,
            "no server: the report was about it"
        );
    }

    #[test]
    fn a_check_leaves_a_report_only_finding_alone() {
        let (mut core, _) = loaded(vec![], vec![]);
        refused(&mut core, "192.0.2.1:1", false);
        at(&mut core, AppAction::HostServerChecked(None));
        at(&mut core, AppAction::HostServerChecked(Some(9)));
        assert!(core.lan_finding().is_some_and(|f| f.refused.is_some()));
        assert_eq!(core.lan_outlived(), None);
    }

    #[test]
    fn a_proven_refusal_is_not_downgraded_and_undismisses_once() {
        let (mut core, _) = loaded(vec![], vec![]);
        refused(&mut core, "192.0.2.1:1", false);
        assert_eq!(
            core.lan_toast().as_deref(),
            Some("A session could not reach 192.0.2.1:1")
        );
        at(&mut core, AppAction::DismissLanNotice);
        assert_eq!(core.lan_toast(), None);
        refused(&mut core, "192.0.2.2:2", false);
        assert_eq!(
            core.lan_toast(),
            None,
            "an unproven one leaves it dismissed"
        );

        refused(&mut core, "192.0.2.3:3", true);
        assert_eq!(
            core.lan_toast().as_deref(),
            Some("A session was refused the local network")
        );
        at(&mut core, AppAction::DismissLanNotice);
        refused(&mut core, "192.0.2.4:4", true);
        assert_eq!(
            core.lan_toast(),
            None,
            "only the first proven one undismisses"
        );
        refused(&mut core, "192.0.2.5:5", false);
        assert_eq!(
            core.lan_finding().unwrap().refused,
            Some(LanRefusal {
                target: "192.0.2.4:4".into(),
                control: true
            }),
            "never replaced by an unproven one"
        );
    }

    /// A core with one running Claude Code agent holding token `t`.
    fn with_agent() -> (AppCore, RecordId) {
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        let mut r = record(p.id, agent(), 0);
        r.token_hash = Some(token_hash("t"));
        let id = r.id;
        w.sessions.push(r);
        let (core, _) = loaded(vec![w], vec![running(id)]);
        (core, id)
    }

    fn report(core: &mut AppCore, id: RecordId, token: &str, target: &str) -> Option<String> {
        at(
            core,
            AppAction::Control {
                op: "lan".into(),
                action: ControlAction::LanRefused {
                    id,
                    token: token.into(),
                    target: target.into(),
                    control: true,
                },
            },
        );
        core.take_control_outcome("lan").unwrap().error
    }

    #[test]
    fn a_report_needs_the_sessions_token() {
        let (mut core, id) = with_agent();
        assert_eq!(
            report(&mut core, id, "wrong", "192.0.2.1:1").as_deref(),
            Some("token does not match")
        );
        assert_eq!(core.lan_finding(), None);
        assert_eq!(report(&mut core, id, "t", "192.0.2.1:1"), None);
        assert!(core.lan_finding().is_some());
    }

    #[test]
    fn a_reported_target_is_cleaned_and_cut() {
        let (mut core, id) = with_agent();
        let long = format!("\x1b[31m192.0.2.1:1\n{}", "x".repeat(200));
        report(&mut core, id, "t", &long);
        let target = core.lan_finding().unwrap().refused.clone().unwrap().target;
        assert!(!target.chars().any(char::is_control), "{target:?}");
        assert!(target.starts_with("[31m192.0.2.1:1x"), "{target:?}");
        assert_eq!(
            target.chars().count(),
            crate::core::lan::LAN_TARGET_MAX_CHARS
        );
    }

    #[test]
    fn restart_cost_counts_running_sessions_by_kind_with_working_and_waiting() {
        let kinds = [
            agent(),
            agent(),
            codex(),
            SessionKind::Shell,
            SessionKind::Service,
            SessionKind::Command,
            SessionKind::Shell,
        ];
        let p = project("p");
        let mut w = Workspace::new(p.clone());
        for (i, kind) in kinds.iter().enumerate() {
            w.sessions
                .push(record(p.id, *kind, u32::try_from(i).unwrap()));
        }
        w.sessions[0].activity = Activity::Working;
        w.sessions[1].activity = Activity::WaitingOnYou;
        let ids: Vec<RecordId> = w.sessions.iter().map(|s| s.id).collect();
        // The last shell is not running.
        let host: Vec<HostStatus> = ids[..6].iter().map(|id| running(*id)).collect();
        let (core, _) = loaded(vec![w], host);
        let cost = core.restart_cost(Clock::at(10).wall);
        assert_eq!(
            cost.live,
            LiveCounts {
                agents: 3,
                shells: 1,
                commands: 1,
                services: 1,
            }
        );
        assert_eq!(cost.live.total(), 6);
        assert_eq!(cost.waiting.len(), 1);
        // The Codex agent has no hooks, so a running one counts as busy.
        assert_eq!(cost.mid_turn.len(), 2, "{cost:?}");
        assert_eq!(
            loaded(vec![], vec![]).0.restart_cost(Clock::at(10).wall),
            RestartCost::default()
        );
    }

    #[test]
    fn the_dialog_gives_cost_and_cure_only_for_an_outlived_server() {
        let (mut core, _) = with_agent();
        core.watch_local_network("switchboard-test-444");
        refused(&mut core, "192.0.2.1:1", true);
        let lines = core.lan_lines(Clock::at(10).wall).join("\n");
        assert!(lines.contains("while /usr/bin/nc reached it"), "{lines}");
        assert!(!lines.contains("Restarting"), "{lines}");
        assert!(!lines.contains("kill-server"), "{lines}");

        let (mut core, _) = with_agent();
        refused(&mut core, "192.0.2.1:1", false);
        let lines = core.lan_lines(Clock::at(10).wall).join("\n");
        assert!(lines.contains("may just be unreachable"), "{lines}");
        assert!(!lines.contains("Restarting"), "{lines}");

        let (mut core, _) = with_agent();
        core.watch_local_network("switchboard-test-444");
        at(&mut core, AppAction::HostServerOutlived(7));
        let lines = core.lan_lines(Clock::at(10).wall).join("\n");
        assert!(
            lines.contains("already running when Switchboard started"),
            "{lines}"
        );
        assert!(
            lines.contains("It ends 1 running session: 1 agent, 0 shells"),
            "{lines}"
        );
        // The dialog's button is the way to restart now, not a terminal.
        assert!(!lines.contains("kill-server"), "{lines}");
        assert!(core.lan_offers_restart());
        assert!(lines.contains("Local Network"), "{lines}");
    }

    #[test]
    fn only_an_outlived_server_offers_the_restart() {
        let (mut core, _) = with_agent();
        core.watch_local_network("switchboard-test-444");
        refused(&mut core, "192.0.2.1:1", true);
        assert!(!core.lan_offers_restart(), "this run's own server");
        at(&mut core, AppAction::HostServerOutlived(7));
        assert!(core.lan_offers_restart());
    }

    #[test]
    fn a_restart_from_the_app_clears_the_outlived_finding() {
        let (mut core, _) = with_agent();
        core.watch_local_network("switchboard-test-444");
        at(&mut core, AppAction::HostServerOutlived(7));
        let effects = at(&mut core, AppAction::RestartHost);
        assert!(
            effects.iter().any(|e| matches!(e, Effect::ShutDownHost)),
            "{effects:?}"
        );
        at(&mut core, AppAction::HostShutDown { result: Ok(()) });
        // The poll asks for the pid while the finding stands; the old
        // server is gone, so it answers none, or a new server's pid.
        assert_eq!(core.lan_outlived(), Some(7));
        at(&mut core, AppAction::HostServerChecked(None));
        assert_eq!(core.lan_finding(), None);
        assert!(!core.lan_offers_restart());

        let (mut core, _) = with_agent();
        core.watch_local_network("switchboard-test-444");
        at(&mut core, AppAction::HostServerOutlived(7));
        at(&mut core, AppAction::RestartHost);
        at(&mut core, AppAction::HostShutDown { result: Ok(()) });
        at(&mut core, AppAction::HostServerChecked(Some(8)));
        assert_eq!(core.lan_finding(), None, "a new server is this run's");
    }

    #[test]
    fn the_update_warning_needs_the_watch_and_a_running_session() {
        let (mut core, _) = with_agent();
        assert_eq!(core.lan_update_warning(), None, "watch off");
        core.watch_local_network("switchboard");
        let warning = core.lan_update_warning().unwrap();
        assert!(warning.contains("ends 1 running session."), "{warning}");

        let (mut idle, _) = loaded(vec![], vec![]);
        idle.watch_local_network("switchboard");
        assert_eq!(idle.lan_update_warning(), None, "nothing running");
    }
}

// --- restarting the tmux server

mod host_restart {
    use super::*;
    use crate::core::action::{HOST_RESTART_LOCKED, HOST_RESTARTING};
    use crate::core::model::{Definition, Run};
    use crate::core::{Ask, AskKind, Composer, ControlAction, LiveCounts};

    fn shutdowns(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::ShutDownHost))
            .count()
    }

    struct Fixture {
        core: AppCore,
        pid: ProjectId,
        working: RecordId,
        waiting: RecordId,
        shell: RecordId,
        approved: RecordId,
        unapproved: RecordId,
        plain: RecordId,
    }

    /// A working agent and one waiting on the owner, both resumable; a
    /// shell; and three running services: a user-made autostart one, a
    /// file entry asking for autostart without approval, and one without
    /// autostart that has an open run.
    fn fixture() -> Fixture {
        let p = project("p");
        let pid = p.id;
        let mut w = Workspace::new(p);
        let mut working = record(pid, agent(), 0);
        working.name = "builder".into();
        working.resume = Some(claude_handle());
        working.activity = Activity::Working;
        let mut waiting = record(pid, agent(), 1);
        waiting.name = "asker".into();
        waiting.resume = Some(claude_handle());
        waiting.activity = Activity::WaitingOnYou;
        let shell = record(pid, SessionKind::Shell, 2);
        let mut approved = record(pid, SessionKind::Service, 3);
        approved.name = "web".into();
        approved.autostart = true;
        let mut unapproved = record(pid, SessionKind::Service, 4);
        unapproved.name = "db".into();
        unapproved.source = Some(Definition {
            name: "db".into(),
            hash: "h".into(),
            autostart: true,
            ..Definition::default()
        });
        let mut plain = record(pid, SessionKind::Service, 5);
        plain.name = "worker".into();
        plain.runs.push(Run {
            n: 1,
            started: Clock::at(0).wall,
            ended: None,
            exit: None,
            log: "x-r1.vt".into(),
            artifacts: Vec::new(),
        });
        let ids = [
            working.id,
            waiting.id,
            shell.id,
            approved.id,
            unapproved.id,
            plain.id,
        ];
        w.sessions
            .extend([working, waiting, shell, approved, unapproved, plain]);
        let mut host: Vec<HostStatus> = ids.iter().map(|id| running(*id)).collect();
        host[2].last_activity = Some(Clock::at(50_000).wall);
        let (core, effects) = loaded(vec![w], host);
        assert!(spawns(&effects).is_empty());
        Fixture {
            core,
            pid,
            working: ids[0],
            waiting: ids[1],
            shell: ids[2],
            approved: ids[3],
            unapproved: ids[4],
            plain: ids[5],
        }
    }

    #[test]
    fn a_restart_ends_everything_and_starts_only_approved_autostart_services() {
        let Fixture {
            mut core,
            working,
            waiting,
            shell,
            approved,
            unapproved,
            plain,
            ..
        } = fixture();
        let e = core.dispatch(AppAction::RestartHost, Clock::at(100_000));
        assert_eq!(shutdowns(&e), 1);
        assert!(spawns(&e).is_empty());
        assert!(!e.iter().any(|e| matches!(e, Effect::Kill(_))));
        assert!(core.host_restarting());
        // A list while the server goes changes nothing.
        let e = core.dispatch(AppAction::HostListed(vec![]), Clock::at(101_000));
        assert!(e.is_empty(), "{e:?}");
        assert!(core.is_running(working));
        let e = core.dispatch(AppAction::RestartHost, Clock::at(101_500));
        assert_eq!(shutdowns(&e), 0, "one at a time");

        let e = core.dispatch(
            AppAction::HostShutDown { result: Ok(()) },
            Clock::at(102_000),
        );
        assert!(!core.host_restarting());
        let started: Vec<RecordId> = spawns(&e)
            .iter()
            .filter_map(|e| match e {
                Effect::Spawn { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(started, [approved]);
        assert!(!e.iter().any(|e| matches!(
            e,
            Effect::PrepareLaunch { .. }
                | Effect::PrepareResume { .. }
                | Effect::CheckTranscript { .. }
        )));
        for id in [working, waiting, shell, unapproved, plain] {
            assert!(!core.is_running(id));
            assert!(core.host_status(id).is_none());
            assert_eq!(core.card_state(id), CardState::NotRunning);
        }
        for id in [working, waiting] {
            assert!(core.session(id).unwrap().resume.is_some(), "handle kept");
        }
        assert_eq!(
            core.session(shell).unwrap().last_seen,
            Clock::at(50_000).wall,
            "last output kept"
        );
        let run = core.session(plain).unwrap().last_run().unwrap();
        assert!(run.ended.is_some());
        assert_eq!(run.exit, None);
        // The next poll is ordinary and starts nothing more.
        let e = core.dispatch(AppAction::HostListed(vec![]), Clock::at(103_000));
        assert!(spawns(&e).is_empty());
    }

    #[test]
    fn a_failed_shutdown_starts_nothing_and_says_so() {
        let Fixture { mut core, .. } = fixture();
        core.dispatch(AppAction::RestartHost, Clock::at(100_000));
        let e = core.dispatch(
            AppAction::HostShutDown {
                result: Err("the tmux server (pid 9) has not exited".into()),
            },
            Clock::at(102_000),
        );
        assert!(spawns(&e).is_empty());
        assert!(!core.host_restarting());
        let notice = core.notice().unwrap();
        assert!(notice.is_error);
        assert!(notice.text.contains("has not exited"), "{}", notice.text);
        assert!(notice.text.contains("restart again"), "{}", notice.text);
    }

    #[test]
    fn a_read_only_or_hostless_instance_refuses() {
        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Err(StoreError::Locked)),
            Clock::at(0),
        );
        let e = core.dispatch(AppAction::RestartHost, Clock::at(1));
        assert_eq!(shutdowns(&e), 0);
        assert!(!core.host_restarting());
        assert!(
            core.notices()
                .iter()
                .any(|n| n.text.contains("cannot restart the tmux server"))
        );

        let Fixture { mut core, .. } = fixture();
        core.dispatch(
            AppAction::HostUnavailable(Some("tmux not found".into())),
            Clock::at(1),
        );
        let e = core.dispatch(AppAction::RestartHost, Clock::at(2));
        assert_eq!(shutdowns(&e), 0);
        assert!(core.notice().unwrap().text.contains("tmux not found"));
    }

    #[test]
    fn a_launch_while_the_server_restarts_is_refused() {
        let Fixture {
            mut core,
            pid,
            working,
            ..
        } = fixture();
        core.dispatch(AppAction::RestartHost, Clock::at(100_000));
        let (_, e) = new_session(&mut core, pid, SessionKind::Shell, Launch::Shell);
        assert!(spawns(&e).is_empty());
        let (_, e) = new_session(&mut core, pid, agent(), Launch::Argv(vec![]));
        assert!(!e.iter().any(|e| matches!(e, Effect::PrepareLaunch { .. })));
        assert!(
            core.notices()
                .iter()
                .any(|n| n.text.contains(HOST_RESTARTING))
        );
        core.dispatch(
            AppAction::HostShutDown { result: Ok(()) },
            Clock::at(102_000),
        );
        let e = core.dispatch(AppAction::ReturnToSession(working), Clock::at(103_000));
        assert!(
            e.iter()
                .any(|e| matches!(e, Effect::CheckTranscript { .. })),
            "a click resumes as before: {e:?}"
        );
    }

    #[test]
    fn nothing_is_typed_into_a_pane_while_the_server_restarts() {
        let Fixture {
            mut core,
            working,
            waiting,
            ..
        } = fixture();
        let asked = Clock::at(5).wall;
        {
            let record = core.session_mut(waiting).unwrap();
            record.activity = Activity::Idle;
            record.asking = Some(Ask {
                kind: AskKind::Confirm,
                ..Ask::note("go?", asked)
            });
        }
        core.dispatch(AppAction::RestartHost, Clock::at(100_000));
        for action in [
            AppAction::AnswerAsk {
                id: waiting,
                at: asked,
                answer: "yes".into(),
            },
            AppAction::SendInput {
                id: working,
                text: "hi".into(),
            },
            AppAction::SendMessage {
                id: working,
                text: "draft".into(),
                from: Composer::Editor,
            },
            AppAction::Interrupt(working),
        ] {
            let e = core.dispatch(action, Clock::at(101_000));
            assert!(e.is_empty(), "{e:?}");
            let notice = core.notice().unwrap();
            assert!(notice.text.contains(HOST_RESTARTING), "{}", notice.text);
        }
        let ask = core.session(waiting).unwrap().asking.as_ref().unwrap();
        assert_eq!(ask.answer, None, "the question stands");
        assert_eq!(core.take_primed(), [(working, "draft".to_owned())]);
        for action in [
            ControlAction::SendInput {
                id: working,
                text: "hi".into(),
            },
            ControlAction::Prompt {
                id: waiting,
                text: "hi".into(),
            },
        ] {
            let e = core.dispatch(
                AppAction::Control {
                    op: "send".into(),
                    action,
                },
                Clock::at(102_000),
            );
            assert!(
                !e.iter().any(|e| matches!(e, Effect::SendInput { .. })),
                "{e:?}"
            );
            let error = core.take_control_outcome("send").unwrap().error;
            assert!(error.unwrap().contains(HOST_RESTARTING));
        }
    }

    #[test]
    fn a_queued_codex_launch_is_dropped() {
        let (mut core, pid, _) = with_records(&[], |_| None);
        let (first, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
        let (second, _) = new_session(&mut core, pid, codex(), Launch::Argv(vec![]));
        assert!(core.queued_codex(second));
        core.dispatch(AppAction::RestartHost, Clock::at(8_000));
        assert!(!core.queued_codex(second));
        assert!(!core.is_in_flight(second));
        let e = core.dispatch(
            AppAction::LaunchPrepared {
                id: first,
                result: Err("gone".into()),
            },
            Clock::at(8_100),
        );
        assert!(
            !e.iter()
                .any(|e| matches!(e, Effect::PrepareLaunch { id, .. } if *id == second))
        );
    }

    fn control(core: &mut AppCore, at: u64) -> (Vec<Effect>, Option<String>) {
        let op = format!("op-{at}");
        let e = core.dispatch(
            AppAction::Control {
                op: op.clone(),
                action: ControlAction::RestartHost,
            },
            Clock::at(at),
        );
        (e, core.take_control_outcome(&op).expect("an outcome").error)
    }

    #[test]
    fn the_control_port_restarts_only_inside_the_owners_window_and_once() {
        let Fixture { mut core, .. } = fixture();
        let (e, error) = control(&mut core, 1_000);
        assert_eq!(shutdowns(&e), 0);
        assert_eq!(error.as_deref(), Some(HOST_RESTART_LOCKED));
        core.dispatch(
            AppAction::SetHostRestartUnlock { open: true },
            Clock::at(2_000),
        );
        assert!(core.host_restart_until().is_some());
        let (e, error) = control(&mut core, 3_000);
        assert_eq!(error, None);
        assert_eq!(shutdowns(&e), 1);
        assert!(core.host_restart_until().is_none(), "used up");
        core.dispatch(AppAction::HostShutDown { result: Ok(()) }, Clock::at(4_000));
        let (e, error) = control(&mut core, 5_000);
        assert_eq!(shutdowns(&e), 0);
        assert_eq!(error.as_deref(), Some(HOST_RESTART_LOCKED));
    }

    #[test]
    fn the_control_window_expires_on_tick() {
        let Fixture { mut core, .. } = fixture();
        core.dispatch(
            AppAction::SetHostRestartUnlock { open: true },
            Clock::at(1_000),
        );
        core.dispatch(AppAction::Tick, Clock::at(1_000 + 299_000));
        assert!(core.host_restart_until().is_some());
        core.dispatch(AppAction::Tick, Clock::at(1_000 + 300_000));
        assert!(core.host_restart_until().is_none());
        let (e, error) = control(&mut core, 302_000);
        assert_eq!(shutdowns(&e), 0);
        assert_eq!(error.as_deref(), Some(HOST_RESTART_LOCKED));
        core.dispatch(
            AppAction::SetHostRestartUnlock { open: true },
            Clock::at(303_000),
        );
        core.dispatch(
            AppAction::SetHostRestartUnlock { open: false },
            Clock::at(303_500),
        );
        assert!(core.host_restart_until().is_none(), "locked by hand");
    }

    #[test]
    fn the_restart_cost_counts_and_names_what_ends() {
        let Fixture { mut core, .. } = fixture();
        let cost = core.restart_cost(Clock::at(60_000).wall);
        assert_eq!(
            cost.live,
            LiveCounts {
                agents: 2,
                shells: 1,
                commands: 0,
                services: 3,
            }
        );
        assert_eq!(cost.mid_turn, ["builder"]);
        assert_eq!(cost.waiting, ["asker"]);
        assert_eq!(cost.starts_again, ["web"]);
        assert_eq!(cost.reviews_paused, 0);
        assert!(cost.dispatch.is_none(), "no runner, none answers");
        // Nothing runs after the restart.
        core.dispatch(AppAction::RestartHost, Clock::at(100_000));
        core.dispatch(
            AppAction::HostShutDown { result: Ok(()) },
            Clock::at(102_000),
        );
        let cost = core.restart_cost(Clock::at(103_000).wall);
        assert_eq!(cost.live.total(), 0);
        assert!(cost.mid_turn.is_empty() && cost.waiting.is_empty());
    }
}

mod active_document {
    use super::*;
    use crate::core::control::ControlAction;
    use crate::core::{ActiveDocument, PinnedItem, WorkingSet};

    struct Fixture {
        core: AppCore,
        own: ProjectId,
        nested: ProjectId,
        standing: ProjectId,
        session: RecordId,
        ops: RecordId,
        set: SetId,
    }

    /// A project at `/work/own` with an agent, a project nested in it,
    /// and the standing agents' project with `ops` in
    /// `/data/standing/ops`; one empty hand set.
    fn fixture() -> Fixture {
        let mut own = project("own");
        own.root = PathBuf::from("/work/own");
        let mut nested = project("nested");
        nested.root = PathBuf::from("/work/own/vendor/nested");
        let mut standing = project("Standing agents");
        standing.root = PathBuf::from("/data/standing");
        let (o, n, s) = (own.id, nested.id, standing.id);
        let mut ws = Workspace::new(own);
        ws.sessions.push(record(o, agent(), 0));
        let session = ws.sessions[0].id;
        let mut sw = Workspace::new(standing);
        let mut r = record(s, agent(), 0);
        r.cwd = PathBuf::from("/data/standing/ops");
        r.standing = Some(crate::core::Standing::default());
        let ops = r.id;
        sw.sessions.push(r);
        let (mut core, _) = loaded(vec![ws, Workspace::new(nested), sw], vec![]);
        let set = new_set(&mut core, 2);
        Fixture {
            core,
            own: o,
            nested: n,
            standing: s,
            session,
            ops,
            set,
        }
    }

    fn add(core: &mut AppCore, set: SetId, target: PinTarget, at: u64) -> Vec<Effect> {
        core.dispatch(
            AppAction::AddToWorkingSet {
                set,
                target,
                columns: 24,
            },
            Clock::at(at),
        )
    }

    fn link(set: SetId, from: PinTarget, path: &str, at: u64) -> (AppAction, Clock) {
        (
            AppAction::OpenFileLink {
                set,
                from,
                path: PathBuf::from(path),
                line: Some(7),
            },
            Clock::at(at),
        )
    }

    fn followed(core: &AppCore, set: SetId) -> Option<ActiveDocument> {
        core.working_set(set).unwrap().active_document.clone()
    }

    fn has_card(core: &AppCore, set: SetId) -> bool {
        core.working_set(set)
            .unwrap()
            .items
            .iter()
            .any(|i| i.target == PinTarget::ActiveDocument)
    }

    fn views_saved(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::SaveViews(_)))
            .count()
    }

    #[test]
    fn a_hand_set_takes_one_card_and_a_rule_or_control_set_takes_none() {
        let mut f = fixture();
        let e = add(&mut f.core, f.set, PinTarget::ActiveDocument, 3);
        assert_eq!(views_saved(&e), 1);
        let items = &f.core.working_set(f.set).unwrap().items;
        assert_eq!(
            items[0].rect,
            GridRect {
                x: 0,
                y: 0,
                w: 10,
                h: 10
            }
        );
        // A second add is nothing.
        let e = add(&mut f.core, f.set, PinTarget::ActiveDocument, 4);
        assert!(e.is_empty(), "{e:?}");
        assert_eq!(f.core.working_set(f.set).unwrap().items.len(), 1);
        // An unknown set changes nothing.
        let e = add(&mut f.core, SetId::new(), PinTarget::ActiveDocument, 5);
        assert!(e.is_empty(), "{e:?}");

        // A rule set and a set the control port made refuse it; the
        // control set still takes a session and a file as before.
        let mut views = Views {
            sets: f.core.working_sets().to_vec(),
            ..Views::default()
        };
        let rule = WorkingSet {
            rule: Some(SetRule::recent(24)),
            ..WorkingSet::named("Recent")
        };
        let made = WorkingSet {
            op: Some("op-1".into()),
            ..WorkingSet::named("Dispatch")
        };
        let (rule_id, made_id) = (rule.id, made.id);
        views.sets.push(rule);
        views.sets.push(made);
        f.core.seed_views(views);
        add(&mut f.core, rule_id, PinTarget::ActiveDocument, 6);
        add(&mut f.core, made_id, PinTarget::ActiveDocument, 7);
        assert!(!has_card(&f.core, rule_id));
        assert!(!has_card(&f.core, made_id));
        add(&mut f.core, made_id, PinTarget::Session(f.session), 8);
        add(
            &mut f.core,
            made_id,
            PinTarget::File(f.own, "README.md".into()),
            9,
        );
        assert_eq!(f.core.working_set(made_id).unwrap().items.len(), 2);
    }

    #[test]
    fn a_link_loads_into_the_card_under_the_deepest_root_or_the_cards_project() {
        let mut f = fixture();
        add(&mut f.core, f.set, PinTarget::ActiveDocument, 3);
        let before = f.core.view();
        let from = PinTarget::Session(f.session);

        let (a, t) = link(f.set, from.clone(), "/work/own/docs/plan.md", 4);
        let e = f.core.dispatch(a, t);
        assert_eq!(views_saved(&e), 1);
        assert_eq!(
            followed(&f.core, f.set),
            Some(ActiveDocument {
                project: f.own,
                path: "/work/own/docs/plan.md".into()
            })
        );
        // The view does not move.
        assert_eq!(f.core.view(), before);

        // Nested in the session's project: the deeper root.
        let (a, t) = link(f.set, from.clone(), "/work/own/vendor/nested/lib.rs", 5);
        f.core.dispatch(a, t);
        assert_eq!(followed(&f.core, f.set).unwrap().project, f.nested);

        // Under no project at all: the session's own.
        let home = tempfile::tempdir().unwrap();
        let notes = home.path().join("notes.md");
        std::fs::write(&notes, "# notes").unwrap();
        let (a, t) = link(f.set, from.clone(), notes.to_str().unwrap(), 6);
        f.core.dispatch(a, t);
        assert_eq!(
            followed(&f.core, f.set),
            Some(ActiveDocument {
                project: f.own,
                path: notes
            })
        );

        // An items card's link under no project: the standing project.
        let (a, t) = link(
            f.set,
            PinTarget::StandingItems("ops".into()),
            "/data/standing/ops/notes.md",
            7,
        );
        f.core.dispatch(a, t);
        assert_eq!(followed(&f.core, f.set).unwrap().project, f.standing);
        let (a, t) = link(
            f.set,
            PinTarget::StandingItems("ops".into()),
            "/elsewhere/x.md",
            8,
        );
        f.core.dispatch(a, t);
        assert_eq!(followed(&f.core, f.set).unwrap().project, f.standing);
        assert_eq!(f.core.view(), before);
    }

    #[test]
    fn without_a_card_a_link_opens_the_document_view() {
        let mut f = fixture();
        // A session's link: as `ShowFileRef` opens it, at its line.
        let (a, t) = link(
            f.set,
            PinTarget::Session(f.session),
            "/work/own/src/main.rs",
            3,
        );
        f.core.dispatch(a, t);
        let main = PathBuf::from("/work/own/src/main.rs");
        assert_eq!(f.core.view(), View::Document(f.own, main.clone()));
        assert_eq!(f.core.document_line(), Some((main.as_path(), 7, 1)));
        assert_eq!(followed(&f.core, f.set), None);

        // An items link from a live agent: under the project holding it.
        let ops = PinTarget::StandingItems("ops".into());
        let (a, t) = link(f.set, ops.clone(), "/work/own/vendor/nested/a.md", 4);
        f.core.dispatch(a, t);
        assert_eq!(
            f.core.view(),
            View::Document(f.nested, "/work/own/vendor/nested/a.md".into())
        );
        let (a, t) = link(f.set, ops.clone(), "/elsewhere/b.md", 5);
        f.core.dispatch(a, t);
        assert_eq!(
            f.core.view(),
            View::Document(f.standing, "/elsewhere/b.md".into())
        );

        // The agent trashed between the draw and the click: a path under
        // a project root still opens there, one outside every root does
        // nothing.
        f.core
            .dispatch(AppAction::RemoveSession(f.ops), Clock::at(6));
        assert_eq!(f.core.standing_record_named("ops"), None);
        let (a, t) = link(f.set, ops.clone(), "/work/own/c.md", 7);
        f.core.dispatch(a, t);
        assert_eq!(
            f.core.view(),
            View::Document(f.own, "/work/own/c.md".into())
        );
        let before = f.core.view();
        let (a, t) = link(f.set, ops, "/elsewhere/d.md", 8);
        let e = f.core.dispatch(a, t);
        assert!(e.is_empty(), "{e:?}");
        assert_eq!(f.core.view(), before);
    }

    #[test]
    fn a_dotenv_link_and_a_link_from_another_card_are_refused() {
        let mut f = fixture();
        let from = PinTarget::Session(f.session);
        for with_card in [false, true] {
            if with_card {
                add(&mut f.core, f.set, PinTarget::ActiveDocument, 3);
            }
            let before = f.core.view();
            for path in ["/work/own/.env", "/work/own/.env.local"] {
                let (a, t) = link(f.set, from.clone(), path, 4);
                let e = f.core.dispatch(a, t);
                assert!(e.is_empty(), "{path}: {e:?}");
                assert_eq!(f.core.view(), before);
                assert_eq!(followed(&f.core, f.set), None);
            }
        }
        for from in [
            PinTarget::ActiveDocument,
            PinTarget::File(f.own, "a.md".into()),
        ] {
            let (a, t) = link(f.set, from, "/work/own/a.md", 5);
            let e = f.core.dispatch(a, t);
            assert!(e.is_empty(), "{e:?}");
        }
    }

    #[test]
    fn dotenv_names() {
        use crate::core::file_refs::is_dotenv;
        use std::path::Path;
        assert!(is_dotenv(Path::new(".env")));
        assert!(is_dotenv(Path::new("/a/b/.env")));
        assert!(is_dotenv(Path::new("/a/.env.production")));
        assert!(!is_dotenv(Path::new("/a/.envrc")));
        assert!(!is_dotenv(Path::new("/a/env")));
        assert!(!is_dotenv(Path::new("/a/.env/notes.md")));
        assert!(!is_dotenv(Path::new("/a/x.env")));
    }

    #[test]
    fn taking_the_card_off_keeps_its_file() {
        let mut f = fixture();
        add(&mut f.core, f.set, PinTarget::ActiveDocument, 3);
        let from = PinTarget::Session(f.session);
        let (a, t) = link(f.set, from.clone(), "/work/own/a.md", 4);
        f.core.dispatch(a, t);
        let kept = followed(&f.core, f.set);
        assert!(kept.is_some());
        f.core.dispatch(
            AppAction::RemoveFromWorkingSet {
                set: f.set,
                target: PinTarget::ActiveDocument,
            },
            Clock::at(5),
        );
        assert!(!has_card(&f.core, f.set));
        assert_eq!(followed(&f.core, f.set), kept);
        // With the card off a link opens the view and leaves the file.
        let (a, t) = link(f.set, from, "/work/own/b.md", 6);
        f.core.dispatch(a, t);
        assert_eq!(
            f.core.view(),
            View::Document(f.own, "/work/own/b.md".into())
        );
        assert_eq!(followed(&f.core, f.set), kept);
        // Back on, it shows the same file.
        add(&mut f.core, f.set, PinTarget::ActiveDocument, 7);
        assert!(has_card(&f.core, f.set));
        assert_eq!(followed(&f.core, f.set), kept);
    }

    #[test]
    fn the_card_outlives_its_project_stays_off_the_wire_and_survives_a_sync() {
        let mut f = fixture();
        add(&mut f.core, f.set, PinTarget::ActiveDocument, 3);
        add(&mut f.core, f.set, PinTarget::Session(f.session), 4);
        let (a, t) = link(
            f.set,
            PinTarget::Session(f.session),
            "/work/own/vendor/nested/a.md",
            5,
        );
        f.core.dispatch(a, t);
        // Off the wire: only the session's card is listed.
        let space = f.core.working_set(f.set).unwrap().space;
        let name = f.core.working_set(f.set).unwrap().name.clone();
        let views = f.core.set_views(space);
        let view = views.iter().find(|v| v.name == name).unwrap();
        assert_eq!(view.items.len(), 1);
        // A client's sync of what it sees keeps the card.
        let session_card = f
            .core
            .working_set(f.set)
            .unwrap()
            .items
            .iter()
            .find(|i| i.target == PinTarget::Session(f.session))
            .cloned()
            .unwrap();
        f.core.dispatch(
            AppAction::Control {
                op: "sync".into(),
                action: ControlAction::SyncSet {
                    set: f.set,
                    items: vec![PinnedItem {
                        rect: GridRect {
                            x: 0,
                            y: 20,
                            ..session_card.rect
                        },
                        ..session_card
                    }],
                },
            },
            Clock::at(6),
        );
        assert_eq!(f.core.take_control_outcome("sync").unwrap().error, None);
        assert!(has_card(&f.core, f.set));
        // The followed file's project goes; the card and its record stay.
        let kept = followed(&f.core, f.set);
        assert!(
            f.core
                .target_in(&PinTarget::ActiveDocument, SpaceId::DEFAULT)
        );
        f.core
            .dispatch(AppAction::RemoveProject(f.nested), Clock::at(7));
        assert!(f.core.workspace(f.nested).is_none());
        assert!(has_card(&f.core, f.set));
        assert_eq!(followed(&f.core, f.set), kept);
    }
}

mod carousel {
    use super::*;
    use crate::core::control::ControlAction;
    use crate::core::{
        ActiveDocument, Pane, PaneContent, PaneHolder, PaneSlot, PinnedItem, SetLayout, WorkingSet,
    };

    /// Three agents in one project at `/work/p`, running, on a hand set
    /// in strip order 0, 1, 2 laid out in one row; the set shown as a
    /// carousel.
    fn three() -> (AppCore, SetId, Vec<RecordId>) {
        build(false)
    }

    /// `three`, plus a standing agent `ops` with no session card of its
    /// own and its items card last on the strip. Its store is empty
    /// until a test loads one.
    fn three_and_ops() -> (AppCore, SetId, Vec<RecordId>) {
        build(true)
    }

    fn build(ops: bool) -> (AppCore, SetId, Vec<RecordId>) {
        let mut p = project("p");
        p.root = PathBuf::from("/work/p");
        let pid = p.id;
        let mut w = Workspace::new(p);
        for i in 0..3 {
            w.sessions.push(record(pid, agent(), i));
        }
        let ids: Vec<RecordId> = w.sessions.iter().map(|s| s.id).collect();
        if ops {
            let mut r = record(pid, agent(), 3);
            r.cwd = PathBuf::from("/work/agents/ops");
            r.standing = Some(crate::core::model::Standing::default());
            w.sessions.push(r);
        }
        let host = ids.iter().map(|id| running(*id)).collect();
        let (mut core, _) = loaded(vec![w], host);
        let set = new_set(&mut core, 2);
        let mut targets: Vec<PinTarget> = ids.iter().map(|id| PinTarget::Session(*id)).collect();
        if ops {
            targets.push(PinTarget::StandingItems("ops".into()));
        }
        for (n, target) in targets.into_iter().enumerate() {
            core.dispatch(
                AppAction::AddToWorkingSet {
                    set,
                    target,
                    columns: 40,
                },
                Clock::at(3 + n as u64),
            );
        }
        core.dispatch(AppAction::ShowWorkingSet(set), Clock::at(10));
        core.dispatch(
            AppAction::SetSetLayout {
                set,
                layout: SetLayout::Carousel,
            },
            Clock::at(11),
        );
        (core, set, ids)
    }

    fn ws(core: &AppCore, set: SetId) -> &WorkingSet {
        core.working_set(set).unwrap()
    }

    fn saved(effects: &[Effect]) -> bool {
        effects.iter().any(|e| matches!(e, Effect::SaveViews(_)))
    }

    fn shown(core: &AppCore, set: SetId) -> Option<PinTarget> {
        core.active_card(set)
    }

    #[allow(clippy::unnecessary_wraps)] // compared with `active_card`
    fn s(id: RecordId) -> Option<PinTarget> {
        Some(PinTarget::Session(id))
    }

    fn ask(core: &mut AppCore, id: RecordId, at: u64) {
        core.dispatch(
            hook(
                id,
                EventKind::PermissionRequested {
                    tool: Some("Bash".into()),
                },
                at,
            ),
            Clock::at(at),
        );
        assert!(core.counts_as_waiting(id));
    }

    #[test]
    fn a_set_reads_as_a_grid_and_the_layout_switch_saves() {
        let (mut core, set, _) = three();
        assert_eq!(ws(&core, set).layout, SetLayout::Carousel);
        let e = core.dispatch(
            AppAction::SetSetLayout {
                set,
                layout: SetLayout::Grid,
            },
            Clock::at(20),
        );
        assert!(saved(&e));
        assert_eq!(WorkingSet::default().layout, SetLayout::Grid);
        assert_eq!(WorkingSet::default().left_permille, 250);
    }

    #[test]
    fn a_carousel_steps_along_its_strip_and_a_grid_by_its_places() {
        let (mut core, set, ids) = three();
        // Put card 2 on a second row: the grid's Right from card 0 is
        // card 1 and its Down card 2; the strip's order is unchanged.
        core.dispatch(
            AppAction::PlacePin {
                set,
                target: PinTarget::Session(ids[2]),
                rect: GridRect {
                    x: 0,
                    y: 20,
                    w: 10,
                    h: 10,
                },
            },
            Clock::at(12),
        );
        assert_eq!(shown(&core, set), s(ids[0]));
        for columns in [24, 60] {
            core.dispatch(AppAction::ViewColumns(columns), Clock::at(13));
            core.dispatch(
                AppAction::ActivateCard {
                    set,
                    target: PinTarget::Session(ids[0]),
                },
                Clock::at(14),
            );
            step(&mut core, Direction::Left);
            assert_eq!(shown(&core, set), s(ids[0]), "at the edge nothing moves");
            step(&mut core, Direction::Down);
            assert_eq!(shown(&core, set), s(ids[0]), "Up and Down do nothing");
            step(&mut core, Direction::Right);
            assert_eq!(shown(&core, set), s(ids[1]));
            step(&mut core, Direction::Right);
            assert_eq!(shown(&core, set), s(ids[2]));
            step(&mut core, Direction::Right);
            assert_eq!(shown(&core, set), s(ids[2]));
        }
        // The grid still steps by geometry.
        core.dispatch(
            AppAction::SetSetLayout {
                set,
                layout: SetLayout::Grid,
            },
            Clock::at(20),
        );
        core.dispatch(
            AppAction::ActivateCard {
                set,
                target: PinTarget::Session(ids[0]),
            },
            Clock::at(21),
        );
        step(&mut core, Direction::Down);
        assert_eq!(shown(&core, set), s(ids[2]));
    }

    #[test]
    fn a_rule_set_carousel_steps_in_member_order() {
        let (mut core, set, cards) = six_on_a_grid();
        core.dispatch(
            AppAction::SetSetLayout {
                set,
                layout: SetLayout::Carousel,
            },
            Clock::at(9_500),
        );
        core.dispatch(AppAction::ShowWorkingSet(set), Clock::at(9_500));
        for columns in [24, 60] {
            core.dispatch(AppAction::ViewColumns(columns), Clock::at(9_600));
            core.dispatch(
                AppAction::ActivateCard {
                    set,
                    target: PinTarget::Session(cards[2]),
                },
                Clock::at(9_700),
            );
            step(&mut core, Direction::Right);
            assert_eq!(core.active_card(set), s(cards[3]));
            step(&mut core, Direction::Left);
            step(&mut core, Direction::Left);
            assert_eq!(core.active_card(set), s(cards[1]));
        }
    }

    #[test]
    fn the_shown_card_is_saved_by_every_way_of_moving_and_never_on_a_grid() {
        let (mut core, set, ids) = three();
        let e = core.dispatch(
            AppAction::ActivateCard {
                set,
                target: PinTarget::Session(ids[1]),
            },
            Clock::at(20),
        );
        assert!(saved(&e));
        assert_eq!(ws(&core, set).shown, s(ids[1]));
        let e = core.dispatch(AppAction::StepCard(Direction::Right), Clock::at(21));
        assert!(saved(&e));
        assert_eq!(ws(&core, set).shown, s(ids[2]));
        let e = core.dispatch(
            AppAction::Controller(ControllerEvent::Flick(Direction::Left)),
            Clock::at(22),
        );
        assert!(saved(&e));
        assert_eq!(ws(&core, set).shown, s(ids[1]));
        core.dispatch(
            AppAction::Controller(ControllerEvent::StickCentred),
            Clock::at(23),
        );
        ask(&mut core, ids[0], 24);
        let e = core.dispatch(AppAction::NextWaitingCard, Clock::at(25));
        assert!(saved(&e));
        assert_eq!(ws(&core, set).shown, s(ids[0]));
        // The same card again saves nothing.
        let e = core.dispatch(
            AppAction::ActivateCard {
                set,
                target: PinTarget::Session(ids[0]),
            },
            Clock::at(26),
        );
        assert!(!saved(&e));
        // A grid's selection is memory only.
        core.dispatch(
            AppAction::SetSetLayout {
                set,
                layout: SetLayout::Grid,
            },
            Clock::at(27),
        );
        let e = core.dispatch(
            AppAction::ActivateCard {
                set,
                target: PinTarget::Session(ids[2]),
            },
            Clock::at(28),
        );
        assert!(!saved(&e));
        assert_eq!(ws(&core, set).shown, s(ids[0]));
    }

    #[test]
    fn the_shown_card_reloads_and_falls_back_to_the_first_when_it_leaves() {
        let (mut core, set, ids) = three();
        core.dispatch(
            AppAction::ActivateCard {
                set,
                target: PinTarget::Session(ids[2]),
            },
            Clock::at(20),
        );
        // A fresh core over the same records and views shows it again.
        let views = Views {
            sets: core.working_sets().to_vec(),
            ..Views::default()
        };
        let mut fresh = AppCore::new();
        fresh.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                workspaces: core.workspaces().to_vec(),
                views: views.clone(),
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        assert_eq!(fresh.active_card(set), s(ids[2]));
        // A sync that drops the card: the first card stands in.
        let keep: Vec<PinnedItem> = ws(&core, set).items[..2].to_vec();
        core.dispatch(
            AppAction::Control {
                op: "sync".into(),
                action: ControlAction::SyncSet { set, items: keep },
            },
            Clock::at(30),
        );
        assert_eq!(core.take_control_outcome("sync").unwrap().error, None);
        assert_eq!(shown(&core, set), s(ids[0]));
    }

    #[test]
    fn a_sync_leaves_the_view_fields_alone() {
        let (mut core, set, ids) = three();
        core.dispatch(
            AppAction::ActivateCard {
                set,
                target: PinTarget::Session(ids[1]),
            },
            Clock::at(20),
        );
        core.dispatch(
            AppAction::TogglePane {
                set,
                slot: PaneSlot::Left,
            },
            Clock::at(21),
        );
        core.dispatch(
            AppAction::SetCarouselBar {
                set,
                slot: PaneSlot::Right,
                permille: 400,
            },
            Clock::at(22),
        );
        let before = ws(&core, set).clone();
        let mut items = before.items.clone();
        items.reverse();
        let items: Vec<PinnedItem> = items
            .into_iter()
            .zip(0u32..)
            .map(|(i, n)| PinnedItem {
                rect: GridRect {
                    x: 0,
                    y: n * 8,
                    w: 10,
                    h: 8,
                },
                ..i
            })
            .collect();
        core.dispatch(
            AppAction::Control {
                op: "sync".into(),
                action: ControlAction::SyncSet { set, items },
            },
            Clock::at(23),
        );
        assert_eq!(core.take_control_outcome("sync").unwrap().error, None);
        let after = ws(&core, set);
        assert_ne!(after.items, before.items);
        assert_eq!(after.layout, before.layout);
        assert_eq!(after.shown, before.shown);
        assert_eq!(after.panes, before.panes);
        assert_eq!(after.left_permille, before.left_permille);
        assert_eq!(after.right_permille, 400);
    }

    #[test]
    fn next_waiting_wraps_and_skips_the_shown_card() {
        let (mut core, set, ids) = three();
        ask(&mut core, ids[0], 20);
        ask(&mut core, ids[1], 21);
        core.dispatch(
            AppAction::ActivateCard {
                set,
                target: PinTarget::Session(ids[1]),
            },
            Clock::at(22),
        );
        core.dispatch(AppAction::NextWaitingCard, Clock::at(23));
        assert_eq!(shown(&core, set), s(ids[0]), "past the end it wraps");
        core.dispatch(AppAction::NextWaitingCard, Clock::at(24));
        assert_eq!(shown(&core, set), s(ids[1]));
        // Only the shown card waits: nothing moves.
        let (mut core, set, ids) = three();
        ask(&mut core, ids[0], 20);
        core.dispatch(AppAction::NextWaitingCard, Clock::at(23));
        assert_eq!(shown(&core, set), s(ids[0]));
    }

    fn ops_card() -> PinTarget {
        PinTarget::StandingItems("ops".into())
    }

    fn open_call(title: &str, todo: bool) -> switchboard_control::ItemCall {
        switchboard_control::ItemCall::Open {
            parent: None,
            title: title.into(),
            body: String::new(),
            options: if todo {
                vec![]
            } else {
                ["east", "west"]
                    .map(|w| switchboard_control::ItemOptionView {
                        word: w.into(),
                        consequence: String::new(),
                        recommended: false,
                    })
                    .to_vec()
            },
            todo,
            links: vec![],
            detail: String::new(),
        }
    }

    /// A store holding one item, opened by `call` and then changed by
    /// `edit`.
    fn store_of(
        call: switchboard_control::ItemCall,
        edit: impl FnOnce(&mut crate::core::items::Item),
    ) -> crate::core::items::ItemStore {
        let (mut store, _) = crate::core::items::apply(
            &crate::core::items::ItemStore::default(),
            call,
            Clock::at(15).wall,
        )
        .expect("a valid call");
        edit(&mut store.items[0]);
        store
    }

    fn load_ops(core: &mut AppCore, store: crate::core::items::ItemStore, at: u64) {
        core.dispatch(
            AppAction::ItemsLoaded {
                agent: "ops".into(),
                result: Ok(Some(store)),
            },
            Clock::at(at),
        );
    }

    #[test]
    fn next_waiting_stops_on_an_items_card_that_needs_the_owner() {
        for todo in [false, true] {
            let (mut core, set, ids) = three_and_ops();
            load_ops(
                &mut core,
                store_of(open_call("Which region?", todo), |_| {}),
                20,
            );
            assert!(core.card_waits(&ops_card()));
            core.dispatch(AppAction::NextWaitingCard, Clock::at(21));
            assert_eq!(shown(&core, set), Some(ops_card()), "todo {todo}");
            // Shown and alone in waiting: nothing moves.
            core.dispatch(AppAction::NextWaitingCard, Clock::at(22));
            assert_eq!(shown(&core, set), Some(ops_card()));
            // With a session asking too, Y visits both and wraps.
            ask(&mut core, ids[1], 23);
            core.dispatch(AppAction::NextWaitingCard, Clock::at(24));
            assert_eq!(shown(&core, set), s(ids[1]), "past the end it wraps");
            core.dispatch(AppAction::NextWaitingCard, Clock::at(25));
            assert_eq!(shown(&core, set), Some(ops_card()));
        }
    }

    #[test]
    fn an_items_card_with_nothing_for_the_owner_is_not_waiting() {
        use crate::core::items::{AnsweredBy, ItemAnswer, ItemState, ItemStore, WaitsOn};
        let past_due = store_of(open_call("Renew the domain", false), |i| {
            i.state = ItemState::Waiting;
            i.waits_on = Some(WaitsOn {
                due: Some(Clock::at(16).wall),
                event: None,
                next: "renew it".into(),
                authorized: false,
                ticket: None,
            });
        });
        let answered = store_of(open_call("Which region?", false), |i| {
            i.answer = Some(ItemAnswer {
                words: "west".into(),
                by: AnsweredBy::Tapped,
                at: Clock::at(16).wall,
            });
        });
        let (dropped, _) = crate::core::items::apply(
            &store_of(open_call("Which region?", false), |_| {}),
            switchboard_control::ItemCall::Drop {
                key: "D1".into(),
                note: None,
            },
            Clock::at(16).wall,
        )
        .expect("a valid drop");
        let needs = store_of(open_call("Which region?", false), |_| {});
        for (store, waits) in [
            (ItemStore::default(), false),
            (past_due, false),
            (answered, false),
            (dropped, false),
            (needs, true),
        ] {
            let (mut core, set, ids) = three_and_ops();
            load_ops(&mut core, store, 20);
            let now = Clock::at(30).wall;
            let board = core.item_board("ops", now, now);
            assert_eq!(core.card_waits(&ops_card()), waits);
            assert_eq!(waits, !board.needs_you.is_empty(), "the board agrees");
            if !waits {
                core.dispatch(AppAction::NextWaitingCard, Clock::at(31));
                assert_eq!(shown(&core, set), s(ids[0]));
            }
        }
    }

    #[test]
    fn a_removed_agents_items_card_is_not_waiting() {
        let (mut core, _, _) = three_and_ops();
        load_ops(
            &mut core,
            store_of(open_call("Which region?", false), |_| {}),
            20,
        );
        assert!(core.card_waits(&ops_card()));
        let ops = core.standing_record_named("ops").expect("ops");
        core.dispatch(AppAction::RemoveStanding(ops), Clock::at(21));
        assert!(core.standing_items("ops").is_some(), "still in memory");
        assert!(!core.card_waits(&ops_card()));
    }

    #[test]
    fn panes_toggle_take_content_and_refuse_a_session_drawn_already() {
        let (mut core, set, ids) = three();
        let card = PinTarget::Session(ids[0]);
        let panes = |core: &AppCore| ws(core, set).panes_of(&card).cloned().unwrap();
        let e = core.dispatch(
            AppAction::TogglePane {
                set,
                slot: PaneSlot::Right,
            },
            Clock::at(20),
        );
        assert!(saved(&e));
        assert_eq!(
            panes(&core).right,
            Pane {
                open: true,
                content: None,
                line: None
            }
        );
        let content = |core: &mut AppCore, slot, c| {
            core.dispatch(
                AppAction::SetPaneContent {
                    set,
                    card: card.clone(),
                    slot,
                    content: Some(c),
                },
                Clock::at(21),
            )
        };
        // The card's own session is refused.
        let e = content(&mut core, PaneSlot::Right, PaneContent::Session(ids[0]));
        assert!(!saved(&e));
        assert_eq!(panes(&core).right.content, None);
        let e = content(&mut core, PaneSlot::Right, PaneContent::Session(ids[1]));
        assert!(saved(&e));
        // The other open pane's session is refused; a third is taken and
        // opens its pane.
        let e = content(&mut core, PaneSlot::Left, PaneContent::Session(ids[1]));
        assert!(!saved(&e));
        content(&mut core, PaneSlot::Left, PaneContent::Session(ids[2]));
        assert_eq!(
            panes(&core).left,
            Pane {
                open: true,
                content: Some(PaneContent::Session(ids[2])),
                line: None
            }
        );
        // Closing keeps the content.
        core.dispatch(
            AppAction::TogglePane {
                set,
                slot: PaneSlot::Left,
            },
            Clock::at(22),
        );
        assert!(!panes(&core).left.open);
        assert_eq!(
            panes(&core).left.content,
            Some(PaneContent::Session(ids[2]))
        );
        // Another card's panes are its own.
        assert!(
            ws(&core, set)
                .panes_of(&PinTarget::Session(ids[1]))
                .is_none()
        );
        // Bars are clamped.
        for (asked, kept) in [(0, 0), (10_000, 1000), (333, 333)] {
            core.dispatch(
                AppAction::SetCarouselBar {
                    set,
                    slot: PaneSlot::Left,
                    permille: asked,
                },
                Clock::at(23),
            );
            assert_eq!(ws(&core, set).left_permille, kept);
        }
    }

    #[test]
    fn a_reopen_is_refused_only_when_the_kept_content_is_drawn_beside() {
        let (mut core, set, ids) = three();
        let card = PinTarget::Session(ids[0]);
        let fill = |core: &mut AppCore, slot, c| {
            core.dispatch(
                AppAction::SetPaneContent {
                    set,
                    card: card.clone(),
                    slot,
                    content: Some(c),
                },
                Clock::at(30),
            );
        };
        let toggle = |core: &mut AppCore, slot| {
            core.dispatch(AppAction::TogglePane { set, slot }, Clock::at(31))
        };
        // A plain closed pane opens.
        assert!(!core.pane_reopen_refused(PaneHolder::Set(set), PaneSlot::Left));
        // The left pane keeps a session the open right pane now shows.
        fill(&mut core, PaneSlot::Left, PaneContent::Session(ids[1]));
        toggle(&mut core, PaneSlot::Left);
        fill(&mut core, PaneSlot::Right, PaneContent::Session(ids[1]));
        assert!(core.pane_reopen_refused(PaneHolder::Set(set), PaneSlot::Left));
        // The query agrees with the action: nothing is saved.
        assert!(!saved(&toggle(&mut core, PaneSlot::Left)));
        // Once the right pane closes, the left reopens; open, it is never
        // refused.
        toggle(&mut core, PaneSlot::Right);
        assert!(!core.pane_reopen_refused(PaneHolder::Set(set), PaneSlot::Left));
        toggle(&mut core, PaneSlot::Left);
        assert!(!core.pane_reopen_refused(PaneHolder::Set(set), PaneSlot::Left));
        // A kept document may be shown twice.
        let doc = document(&core, "/work/p/a.md");
        fill(&mut core, PaneSlot::Left, doc.clone());
        toggle(&mut core, PaneSlot::Left);
        fill(&mut core, PaneSlot::Right, doc);
        assert!(!core.pane_reopen_refused(PaneHolder::Set(set), PaneSlot::Left));
        // No shown card, nothing to refuse.
        let empty = new_set(&mut core, 40);
        assert!(!core.pane_reopen_refused(PaneHolder::Set(empty), PaneSlot::Left));
    }

    fn link(core: &mut AppCore, set: SetId, from: PinTarget, path: &str) -> Vec<Effect> {
        core.dispatch(
            AppAction::OpenFileLink {
                set,
                from,
                path: PathBuf::from(path),
                line: None,
            },
            Clock::at(40),
        )
    }

    fn document(core: &AppCore, path: &str) -> PaneContent {
        PaneContent::Document(ActiveDocument {
            project: core.workspaces()[0].project.id,
            path: PathBuf::from(path),
        })
    }

    #[test]
    fn a_link_goes_to_a_document_pane_then_a_free_one_then_the_document_view() {
        let (mut core, set, ids) = three();
        let card = PinTarget::Session(ids[0]);
        let from = PinTarget::Session(ids[0]);
        let panes = |core: &AppCore| ws(core, set).panes_of(&card).cloned().unwrap();
        // Both closed: the right one opens with the file.
        link(&mut core, set, from.clone(), "/work/p/a.md");
        assert_eq!(
            panes(&core).right,
            Pane {
                open: true,
                content: Some(document(&core, "/work/p/a.md")),
                line: None
            }
        );
        assert_eq!(core.view(), View::WorkingSet(set));
        // An open document pane takes the next one in its place.
        link(&mut core, set, from.clone(), "/work/p/b.md");
        assert_eq!(
            panes(&core).right.content,
            Some(document(&core, "/work/p/b.md"))
        );
        assert!(!panes(&core).left.open);
        // Both showing something else: the document view, as on a grid.
        for (slot, other) in [(PaneSlot::Right, ids[1]), (PaneSlot::Left, ids[2])] {
            core.dispatch(
                AppAction::SetPaneContent {
                    set,
                    card: card.clone(),
                    slot,
                    content: Some(PaneContent::Session(other)),
                },
                Clock::at(41),
            );
        }
        link(&mut core, set, from.clone(), "/work/p/c.md");
        assert!(
            matches!(core.view(), View::Document(_, p) if p == std::path::Path::new("/work/p/c.md"))
        );
        // A dotenv file and a link from a file card are refused.
        core.dispatch(AppAction::ShowWorkingSet(set), Clock::at(42));
        core.dispatch(
            AppAction::TogglePane {
                set,
                slot: PaneSlot::Left,
            },
            Clock::at(43),
        );
        let e = link(&mut core, set, from, "/work/p/.env");
        assert!(!saved(&e));
        let file = PinTarget::File(core.workspaces()[0].project.id, "x.md".into());
        let e = link(&mut core, set, file, "/work/p/d.md");
        assert!(!saved(&e));
        assert_eq!(core.view(), View::WorkingSet(set));
        // On a grid nothing of this applies.
        core.dispatch(
            AppAction::SetSetLayout {
                set,
                layout: SetLayout::Grid,
            },
            Clock::at(44),
        );
        let before = ws(&core, set).panes.clone();
        link(&mut core, set, PinTarget::Session(ids[0]), "/work/p/e.md");
        assert_eq!(ws(&core, set).panes, before);
    }

    #[test]
    fn a_link_skips_a_pane_too_narrow_to_draw() {
        let (mut core, set, ids) = three();
        let card = PinTarget::Session(ids[0]);
        let panes = |core: &AppCore| ws(core, set).panes_of(&card).cloned().unwrap();
        // At 700 points a right pane folds (320 + 206 fits one pane
        // only), so the left takes the file.
        core.dispatch(AppAction::CarouselWidth(700.0), Clock::at(30));
        core.dispatch(
            AppAction::TogglePane {
                set,
                slot: PaneSlot::Left,
            },
            Clock::at(31),
        );
        link(&mut core, set, card.clone(), "/work/p/a.md");
        let p = panes(&core);
        assert_eq!(p.left.content, Some(document(&core, "/work/p/a.md")));
        assert_eq!(p.right, Pane::default());
        // Left open on another session and the right too narrow: the
        // document view, not a pane nobody sees.
        core.dispatch(
            AppAction::SetPaneContent {
                set,
                card: card.clone(),
                slot: PaneSlot::Left,
                content: Some(PaneContent::Session(ids[1])),
            },
            Clock::at(32),
        );
        link(&mut core, set, card.clone(), "/work/p/b.md");
        assert_eq!(panes(&core).right, Pane::default());
        assert!(matches!(core.view(), View::Document(..)));
    }

    #[test]
    fn a_link_leaves_a_session_kept_in_a_closed_pane() {
        let (mut core, set, ids) = three();
        let card = PinTarget::Session(ids[0]);
        let panes = |core: &AppCore| ws(core, set).panes_of(&card).cloned().unwrap();
        let put = |core: &mut AppCore, slot, id| {
            core.dispatch(
                AppAction::SetPaneContent {
                    set,
                    card: card.clone(),
                    slot,
                    content: Some(PaneContent::Session(id)),
                },
                Clock::at(30),
            );
            if panes(core).slot(slot).open {
                core.dispatch(AppAction::TogglePane { set, slot }, Clock::at(31));
            }
        };
        // The right pane keeps a session, closed: the empty left takes
        // the link.
        put(&mut core, PaneSlot::Right, ids[1]);
        let right = panes(&core).right;
        assert!(!right.open);
        link(&mut core, set, card.clone(), "/work/p/a.md");
        assert_eq!(
            panes(&core).left.content,
            Some(document(&core, "/work/p/a.md"))
        );
        assert_eq!(panes(&core).right, right);
        // Both closed on sessions: the document view, panes unchanged.
        put(&mut core, PaneSlot::Left, ids[2]);
        let before = panes(&core);
        assert!(!before.left.open && !before.right.open);
        link(&mut core, set, card.clone(), "/work/p/b.md");
        assert!(
            matches!(core.view(), View::Document(_, p) if p == std::path::Path::new("/work/p/b.md"))
        );
        assert_eq!(panes(&core), before);
        // With an active document card the card takes it instead, and
        // the panes still keep their sessions.
        core.dispatch(AppAction::ShowWorkingSet(set), Clock::at(41));
        core.dispatch(
            AppAction::AddToWorkingSet {
                set,
                target: PinTarget::ActiveDocument,
                columns: 40,
            },
            Clock::at(42),
        );
        assert_eq!(shown(&core, set), Some(card.clone()));
        link(&mut core, set, card.clone(), "/work/p/c.md");
        assert_eq!(core.view(), View::WorkingSet(set));
        assert_eq!(
            ws(&core, set)
                .active_document
                .as_ref()
                .map(|d| d.path.clone()),
            Some(PathBuf::from("/work/p/c.md"))
        );
        assert_eq!(panes(&core), before);
    }

    #[test]
    fn a_closed_pane_cannot_reopen_beside_the_same_content() {
        let (mut core, set, ids) = three();
        let card = PinTarget::Session(ids[0]);
        let panes = |core: &AppCore| ws(core, set).panes_of(&card).cloned().unwrap();
        let put = |core: &mut AppCore, slot, content| {
            core.dispatch(
                AppAction::SetPaneContent {
                    set,
                    card: card.clone(),
                    slot,
                    content: Some(content),
                },
                Clock::at(40),
            );
        };
        put(&mut core, PaneSlot::Left, PaneContent::Session(ids[1]));
        core.dispatch(
            AppAction::TogglePane {
                set,
                slot: PaneSlot::Left,
            },
            Clock::at(41),
        );
        put(&mut core, PaneSlot::Right, PaneContent::Session(ids[1]));
        core.dispatch(
            AppAction::TogglePane {
                set,
                slot: PaneSlot::Left,
            },
            Clock::at(42),
        );
        assert!(!panes(&core).left.open);
        put(&mut core, PaneSlot::Left, PaneContent::Edited);
        put(&mut core, PaneSlot::Right, PaneContent::Edited);
        assert_eq!(
            panes(&core).right.content,
            Some(PaneContent::Session(ids[1]))
        );
        put(&mut core, PaneSlot::Right, PaneContent::Items("a".into()));
        put(&mut core, PaneSlot::Left, PaneContent::Items("a".into()));
        assert_eq!(panes(&core).left.content, Some(PaneContent::Edited));
        // An items card's own agent is refused by the rule itself.
        core.views
            .sets
            .iter_mut()
            .find(|s| s.id == set)
            .unwrap()
            .items
            .push(crate::core::PinnedItem {
                target: PinTarget::StandingItems("a".into()),
                rect: GridRect {
                    x: 0,
                    y: 20,
                    w: 10,
                    h: 8,
                },
            });
        let items = PinTarget::StandingItems("a".into());
        core.dispatch(
            AppAction::SetPaneContent {
                set,
                card: items.clone(),
                slot: PaneSlot::Left,
                content: Some(PaneContent::Items("a".into())),
            },
            Clock::at(43),
        );
        assert_eq!(ws(&core, set).panes_of(&items), None);
    }

    #[test]
    fn a_pane_is_offered_only_what_it_may_show() {
        let (mut core, set, ids) = three();
        let card = PinTarget::Session(ids[0]);
        assert_eq!(
            core.pane_sessions(PaneHolder::Set(set), &card, PaneSlot::Left),
            vec![ids[1], ids[2]]
        );
        core.dispatch(
            AppAction::SetPaneContent {
                set,
                card: card.clone(),
                slot: PaneSlot::Right,
                content: Some(PaneContent::Session(ids[1])),
            },
            Clock::at(30),
        );
        assert_eq!(
            core.pane_sessions(PaneHolder::Set(set), &card, PaneSlot::Left),
            vec![ids[2]]
        );
        assert_eq!(
            core.pane_sessions(PaneHolder::Set(set), &card, PaneSlot::Right),
            vec![ids[1], ids[2]]
        );
        // The standing agent whose items card is shown is not offered.
        core.views
            .sets
            .iter_mut()
            .find(|s| s.id == set)
            .unwrap()
            .items
            .push(crate::core::PinnedItem {
                target: PinTarget::StandingItems("a".into()),
                rect: GridRect {
                    x: 0,
                    y: 20,
                    w: 10,
                    h: 8,
                },
            });
        let items = PinTarget::StandingItems("a".into());
        assert_eq!(
            core.pane_item_agents(PaneHolder::Set(set), &card, PaneSlot::Left),
            vec!["a".to_owned()]
        );
        assert!(
            core.pane_item_agents(PaneHolder::Set(set), &items, PaneSlot::Left)
                .is_empty()
        );
        // Documents: the edited files, once each, never a dotenv file.
        let project = core.workspaces()[0].project.id;
        let files = [
            PathBuf::from("/work/p/x.rs"),
            PathBuf::from("/work/p/x.rs"),
            PathBuf::from("/work/p/.env"),
        ];
        let docs = core.pane_documents(PaneHolder::Set(set), Some((project, &files)));
        assert_eq!(
            docs,
            vec![ActiveDocument {
                project,
                path: PathBuf::from("/work/p/x.rs")
            }]
        );
    }

    #[test]
    fn a_removed_sessions_panes_go_and_a_rule_set_keeps_an_absent_members() {
        let (mut core, set, ids) = three();
        for id in [ids[1], ids[2]] {
            core.dispatch(
                AppAction::ActivateCard {
                    set,
                    target: PinTarget::Session(id),
                },
                Clock::at(20),
            );
            core.dispatch(
                AppAction::TogglePane {
                    set,
                    slot: PaneSlot::Left,
                },
                Clock::at(21),
            );
        }
        assert_eq!(ws(&core, set).panes.len(), 2);
        core.dispatch(
            AppAction::RemoveFromWorkingSet {
                set,
                target: PinTarget::Session(ids[1]),
            },
            Clock::at(22),
        );
        let cards: Vec<PinTarget> = ws(&core, set)
            .panes
            .iter()
            .map(|p| p.card.clone())
            .collect();
        assert_eq!(cards, vec![PinTarget::Session(ids[2])]);
        // A rule set keeps a member's panes while it is out of the window.
        let (mut core, set, cards) = six_on_a_grid();
        let gone = cards[0];
        let mut views = Views {
            sets: core.working_sets().to_vec(),
            ..Views::default()
        };
        let rule = views.sets.iter_mut().find(|s| s.id == set).unwrap();
        rule.panes.push(crate::core::CardPanes {
            card: PinTarget::Session(RecordId::new()),
            left: Pane::default(),
            right: Pane::default(),
        });
        rule.panes.push(crate::core::CardPanes {
            card: PinTarget::Session(gone),
            left: Pane::default(),
            right: Pane::default(),
        });
        core.seed_views(views);
        tick(&mut core, 9_500);
        let kept: Vec<PinTarget> = ws(&core, set)
            .panes
            .iter()
            .map(|p| p.card.clone())
            .collect();
        assert_eq!(
            kept,
            vec![PinTarget::Session(gone)],
            "the unknown record's went"
        );
        core.dispatch(AppAction::SetRuleHours { set, hours: 1 }, Clock::at(9_600));
        tick(&mut core, 60 * 60 * 1000 + 20_000);
        assert!(!members(&core, set).contains(&gone));
        assert_eq!(ws(&core, set).panes.len(), 1);
    }

    #[test]
    fn an_edited_files_diff_is_read_once_and_kept() {
        let (mut core, _, ids) = three();
        let read = AppAction::ReadEditedDiff {
            record: ids[0],
            dir: PathBuf::from("/work/p"),
            since: Some(Clock::at(0).wall),
            path: PathBuf::from("/work/p/a.rs"),
        };
        let e = core.dispatch(read.clone(), Clock::at(20));
        assert_eq!(
            e.iter()
                .filter(|e| matches!(e, Effect::ReadEditedDiff { .. }))
                .count(),
            1
        );
        let path = std::path::Path::new("/work/p/a.rs");
        assert!(core.edited_diff(ids[0], path).unwrap().in_flight);
        let e = core.dispatch(read.clone(), Clock::at(21));
        assert!(!e.iter().any(|e| matches!(e, Effect::ReadEditedDiff { .. })));
        let diff = FileDiff {
            status: FileStatus::Added,
            body: DiffBody::Empty,
        };
        core.dispatch(
            AppAction::EditedDiffRead {
                record: ids[0],
                path: PathBuf::from("/work/p/a.rs"),
                result: Ok(diff.clone()),
            },
            Clock::at(22),
        );
        let held = core.edited_diff(ids[0], path).unwrap();
        assert!(!held.in_flight);
        assert_eq!(held.last, Some(Ok(diff)));
        // A refresh asks again.
        let e = core.dispatch(read, Clock::at(23));
        assert!(e.iter().any(|e| matches!(e, Effect::ReadEditedDiff { .. })));
    }

    #[test]
    fn bars_from_a_hand_edited_file_are_clamped_at_load() {
        let mut set = WorkingSet::named("Hand");
        set.left_permille = 0;
        set.right_permille = 7_000;
        let id = set.id;
        let mut core = AppCore::new();
        core.dispatch(
            AppAction::StoreLoaded(Ok(Loaded {
                views: Views {
                    sets: vec![set],
                    ..Views::default()
                },
                ..Loaded::default()
            })),
            Clock::at(0),
        );
        let ws = core.working_set(id).unwrap();
        assert_eq!((ws.left_permille, ws.right_permille), (0, 1000));
    }
}

mod session_panes {
    use super::*;
    use crate::core::carousel::pane_for_link;
    use crate::core::{ActiveDocument, Pane, PaneContent, PaneHolder, PaneSlot, SetLayout};

    /// Two agents in project `p` at `/work/p` and one in project `q` at
    /// `/work/q`, none running, the first one's session view on screen.
    fn two_projects() -> (AppCore, Vec<RecordId>) {
        let mut p = project("p");
        p.root = PathBuf::from("/work/p");
        let mut q = project("q");
        q.root = PathBuf::from("/work/q");
        let (pid, qid) = (p.id, q.id);
        let mut wp = Workspace::new(p);
        wp.sessions.push(record(pid, agent(), 0));
        wp.sessions.push(record(pid, agent(), 1));
        let mut wq = Workspace::new(q);
        wq.sessions.push(record(qid, agent(), 0));
        let ids = vec![wp.sessions[0].id, wp.sessions[1].id, wq.sessions[0].id];
        let (mut core, _) = loaded(vec![wp, wq], Vec::new());
        core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(10));
        (core, ids)
    }

    fn saves(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::SaveViews(_)))
            .count()
    }

    fn panes(core: &AppCore, id: RecordId) -> crate::core::CardPanes {
        core.views().session_panes_of(id).cloned().unwrap()
    }

    fn doc(core: &AppCore, path: &str) -> PaneContent {
        PaneContent::Document(ActiveDocument {
            project: core.workspaces()[0].project.id,
            path: PathBuf::from(path),
        })
    }

    fn link(core: &mut AppCore, holder: RecordId, path: &str, line: Option<u32>) -> Vec<Effect> {
        core.dispatch(
            AppAction::OpenSessionFileLink {
                holder,
                from: holder,
                path: PathBuf::from(path),
                line,
            },
            Clock::at(40),
        )
    }

    #[test]
    fn a_link_leaves_a_closed_session_pane_until_its_session_is_gone() {
        let (mut core, ids) = two_projects();
        let set_closed = |core: &mut AppCore, slot, content| {
            core.dispatch(
                AppAction::SetSessionPaneContent {
                    record: ids[0],
                    slot,
                    content: Some(content),
                },
                Clock::at(20),
            );
            if panes(core, ids[0]).slot(slot).open {
                core.dispatch(
                    AppAction::ToggleSessionPane {
                        record: ids[0],
                        slot,
                    },
                    Clock::at(21),
                );
            }
        };
        set_closed(&mut core, PaneSlot::Left, PaneContent::Edited);
        set_closed(&mut core, PaneSlot::Right, PaneContent::Session(ids[1]));
        let before = panes(&core, ids[0]);
        assert!(!before.left.open && !before.right.open);
        link(&mut core, ids[0], "/work/p/a.rs", Some(3));
        assert!(
            matches!(core.view(), View::Document(_, p) if p == std::path::Path::new("/work/p/a.rs"))
        );
        assert_eq!(panes(&core, ids[0]), before);
        // Removed but still undoable: the pane keeps it.
        core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(41));
        core.dispatch(AppAction::RemoveSession(ids[1]), Clock::at(42));
        link(&mut core, ids[0], "/work/p/b.rs", Some(5));
        assert_eq!(
            panes(&core, ids[0]).right.content,
            Some(PaneContent::Session(ids[1]))
        );
        // Once the undo window has closed the pane counts as empty.
        let after = 42 + u64::try_from(UNDO_WINDOW.as_millis()).unwrap() + 1_000;
        core.dispatch(AppAction::Tick, Clock::at(after));
        core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(after + 1));
        link(&mut core, ids[0], "/work/p/b.rs", Some(5));
        let right = panes(&core, ids[0]).right;
        assert!(right.open);
        assert_eq!(right.content, Some(doc(&core, "/work/p/b.rs")));
        assert_eq!(right.line, Some(5));
        assert_eq!(panes(&core, ids[0]).left, before.left);
    }

    #[test]
    fn toggle_content_and_bars_change_the_session_panes_and_save_once() {
        let (mut core, ids) = two_projects();
        let e = core.dispatch(
            AppAction::ToggleSessionPane {
                record: ids[0],
                slot: PaneSlot::Left,
            },
            Clock::at(20),
        );
        assert_eq!(saves(&e), 1);
        assert!(panes(&core, ids[0]).left.open);
        let e = core.dispatch(
            AppAction::SetSessionPaneContent {
                record: ids[0],
                slot: PaneSlot::Right,
                content: Some(PaneContent::Edited),
            },
            Clock::at(21),
        );
        assert_eq!(saves(&e), 1);
        assert_eq!(
            panes(&core, ids[0]).right,
            Pane {
                open: true,
                content: Some(PaneContent::Edited),
                line: None
            }
        );
        let e = core.dispatch(
            AppAction::SetSessionBar {
                slot: PaneSlot::Right,
                permille: 5_000,
            },
            Clock::at(22),
        );
        assert_eq!(saves(&e), 1);
        assert_eq!(core.views().session_right_permille, 1000);
        assert_eq!(core.views().session_left_permille, 250);
    }

    #[test]
    fn a_session_view_and_a_carousel_keep_their_own_panes_for_one_session() {
        let (mut core, ids) = two_projects();
        let set = new_set(&mut core, 2);
        core.dispatch(
            AppAction::AddToWorkingSet {
                set,
                target: PinTarget::Session(ids[0]),
                columns: 40,
            },
            Clock::at(11),
        );
        core.dispatch(
            AppAction::SetSetLayout {
                set,
                layout: SetLayout::Carousel,
            },
            Clock::at(12),
        );
        core.dispatch(
            AppAction::ToggleSessionPane {
                record: ids[0],
                slot: PaneSlot::Left,
            },
            Clock::at(13),
        );
        assert!(core.working_set(set).unwrap().panes.is_empty());
        core.dispatch(
            AppAction::TogglePane {
                set,
                slot: PaneSlot::Right,
            },
            Clock::at(14),
        );
        let on_set = core
            .working_set(set)
            .unwrap()
            .panes_of(&PinTarget::Session(ids[0]))
            .cloned()
            .unwrap();
        assert!(on_set.right.open && !on_set.left.open);
        let alone = panes(&core, ids[0]);
        assert!(alone.left.open && !alone.right.open);
    }

    #[test]
    fn what_is_drawn_already_is_refused_and_the_chooser_offers_the_project() {
        let (mut core, ids) = two_projects();
        let card = PinTarget::Session(ids[0]);
        let holder = PaneHolder::Session(ids[0]);
        // The session itself, and a session of another project, are not
        // offered; its project's other session is.
        assert_eq!(
            core.pane_sessions(holder, &card, PaneSlot::Left),
            vec![ids[1]]
        );
        let put = |core: &mut AppCore, slot, content| {
            core.dispatch(
                AppAction::SetSessionPaneContent {
                    record: ids[0],
                    slot,
                    content: Some(content),
                },
                Clock::at(30),
            )
        };
        assert_eq!(
            saves(&put(
                &mut core,
                PaneSlot::Left,
                PaneContent::Session(ids[0])
            )),
            0
        );
        put(&mut core, PaneSlot::Left, PaneContent::Session(ids[1]));
        // The other open pane's session is refused.
        let e = put(&mut core, PaneSlot::Right, PaneContent::Session(ids[1]));
        assert_eq!(saves(&e), 0);
        assert!(
            core.pane_sessions(holder, &card, PaneSlot::Right)
                .is_empty()
        );
        assert_eq!(core.session_pane_sessions(ids[0]), vec![ids[1]]);
        // A session view offers only its own edited files as documents.
        assert!(core.pane_documents(holder, None).is_empty());
    }

    #[test]
    fn the_link_order_is_document_then_chooser_then_closed_and_skips_a_folded_pane() {
        let closed = Pane::default();
        let chooser = Pane {
            open: true,
            content: None,
            line: None,
        };
        let document = Pane {
            open: true,
            content: Some(PaneContent::Edited),
            line: None,
        };
        let holding = Pane {
            open: true,
            content: Some(PaneContent::Document(ActiveDocument {
                project: ProjectId::new(),
                path: PathBuf::from("/a"),
            })),
            line: None,
        };
        let cases: [(&Pane, &Pane, Option<f32>, Option<PaneSlot>); 8] = [
            (&holding, &holding, None, Some(PaneSlot::Left)),
            (&chooser, &holding, None, Some(PaneSlot::Right)),
            (&chooser, &chooser, None, Some(PaneSlot::Right)),
            (&chooser, &document, None, Some(PaneSlot::Left)),
            (&closed, &closed, None, Some(PaneSlot::Right)),
            (&closed, &document, None, Some(PaneSlot::Left)),
            (&document, &document, None, None),
            // At 700 points a second pane folds: the closed right is
            // skipped beside an open left.
            (&document, &closed, Some(700.0), None),
        ];
        for (left, right, width, want) in cases {
            assert_eq!(pane_for_link(left, right, 250, 250, width), want);
        }
        // Closed panes: an empty one, then one holding a document; one
        // keeping anything else is never taken.
        let shut = |content| Pane {
            open: false,
            content: Some(content),
            line: None,
        };
        let closed_doc = Pane {
            open: false,
            ..holding.clone()
        };
        let closed_session = shut(PaneContent::Session(RecordId::new()));
        let closed_items = shut(PaneContent::Items("a".into()));
        let closed_edited = shut(PaneContent::Edited);
        let closed_cases: [(&Pane, &Pane, Option<PaneSlot>); 9] = [
            (&closed, &closed_doc, Some(PaneSlot::Left)),
            (&closed_doc, &closed, Some(PaneSlot::Right)),
            (&closed_doc, &closed_doc, Some(PaneSlot::Right)),
            (&closed_doc, &closed_session, Some(PaneSlot::Left)),
            (&closed_session, &closed_doc, Some(PaneSlot::Right)),
            (&closed_session, &closed_items, None),
            (&closed_edited, &closed_session, None),
            (&document, &closed_session, None),
            (&closed_session, &closed_session, None),
        ];
        for (left, right, want) in closed_cases {
            assert_eq!(pane_for_link(left, right, 250, 250, None), want);
        }
    }

    #[test]
    fn a_link_records_its_line_and_a_chooser_pick_clears_it() {
        let (mut core, ids) = two_projects();
        link(&mut core, ids[0], "/work/p/src/a.rs", Some(12));
        let right = panes(&core, ids[0]).right;
        assert_eq!(right.content, Some(doc(&core, "/work/p/src/a.rs")));
        assert_eq!(right.line, Some(12));
        assert!(right.open);
        assert_eq!(core.view(), View::Session(ids[0]));
        let first = core.pane_link_request(PaneHolder::Session(ids[0]), PaneSlot::Right);
        // The same link again is a new request.
        link(&mut core, ids[0], "/work/p/src/a.rs", Some(12));
        assert_eq!(
            core.pane_link_request(PaneHolder::Session(ids[0]), PaneSlot::Right),
            first + 1
        );
        core.dispatch(
            AppAction::SetSessionPaneContent {
                record: ids[0],
                slot: PaneSlot::Right,
                content: Some(doc(&core, "/work/p/src/b.rs")),
            },
            Clock::at(41),
        );
        assert_eq!(panes(&core, ids[0]).right.line, None);
    }

    #[test]
    fn a_carousel_link_now_records_its_line() {
        let (mut core, ids) = two_projects();
        let set = new_set(&mut core, 2);
        core.dispatch(
            AppAction::AddToWorkingSet {
                set,
                target: PinTarget::Session(ids[0]),
                columns: 40,
            },
            Clock::at(11),
        );
        core.dispatch(AppAction::ShowWorkingSet(set), Clock::at(12));
        core.dispatch(
            AppAction::SetSetLayout {
                set,
                layout: SetLayout::Carousel,
            },
            Clock::at(13),
        );
        core.dispatch(
            AppAction::OpenFileLink {
                set,
                from: PinTarget::Session(ids[0]),
                path: PathBuf::from("/work/p/a.rs"),
                line: Some(7),
            },
            Clock::at(14),
        );
        let p = core
            .working_set(set)
            .unwrap()
            .panes_of(&PinTarget::Session(ids[0]))
            .cloned()
            .unwrap();
        assert_eq!(p.right.line, Some(7));
    }

    #[test]
    fn the_measured_width_is_kept_per_holder() {
        let (mut core, ids) = two_projects();
        let set = new_set(&mut core, 2);
        core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(10));
        core.dispatch(AppAction::SessionPanesWidth(700.0), Clock::at(11));
        core.dispatch(AppAction::ShowWorkingSet(set), Clock::at(12));
        core.dispatch(AppAction::CarouselWidth(2_000.0), Clock::at(13));
        assert!((core.pane_width(PaneHolder::Session(ids[0])) - 700.0).abs() < f32::EPSILON);
        assert!((core.pane_width(PaneHolder::Set(set)) - 2_000.0).abs() < f32::EPSILON);
        // Back on the session at 700: with the left open on something
        // else, the folded right is skipped and the link opens the
        // document view.
        core.dispatch(AppAction::ShowSession(ids[0]), Clock::at(14));
        core.dispatch(
            AppAction::SetSessionPaneContent {
                record: ids[0],
                slot: PaneSlot::Left,
                content: Some(PaneContent::Edited),
            },
            Clock::at(15),
        );
        link(&mut core, ids[0], "/work/p/a.rs", Some(3));
        assert_eq!(panes(&core, ids[0]).right, Pane::default());
        assert!(matches!(core.view(), View::Document(..)));
        assert_eq!(core.document_line().map(|(_, l, _)| l), Some(3));
    }

    #[test]
    fn a_session_windows_width_is_kept_only_while_it_has_a_window() {
        let (mut core, ids) = two_projects();
        let width = |core: &AppCore, id| core.pane_width(PaneHolder::Session(id));
        let same = |a: f32, b: f32| (a - b).abs() < f32::EPSILON;
        let measured = |record, width| AppAction::PopoutPanesWidth { record, width };
        core.dispatch(AppAction::ShowSession(ids[1]), Clock::at(10));
        core.dispatch(AppAction::SessionPanesWidth(1_300.0), Clock::at(11));
        // No window yet: nothing is kept.
        let before = width(&core, ids[0]);
        core.dispatch(measured(ids[0], 700.0), Clock::at(12));
        assert!(same(width(&core, ids[0]), before));
        // With one, its width is kept while the main window shows another
        // session, whose own width stays.
        core.dispatch(AppAction::PopOut(ids[0]), Clock::at(13));
        assert_eq!(core.view(), View::Session(ids[1]));
        let e = core.dispatch(measured(ids[0], 700.0), Clock::at(14));
        assert_eq!(saves(&e), 0, "a measurement is never saved");
        assert!(same(width(&core, ids[0]), 700.0));
        assert!(same(width(&core, ids[1]), 1_300.0));
        // The frame that closes the window leaves no stray write.
        core.dispatch(AppAction::ClosePopout(ids[0]), Clock::at(15));
        core.dispatch(measured(ids[0], 500.0), Clock::at(16));
        assert!(same(width(&core, ids[0]), 700.0));
    }

    #[test]
    fn with_no_pane_free_a_link_opens_the_document_view_and_dotenv_does_nothing() {
        let (mut core, ids) = two_projects();
        for (slot, content) in [
            (PaneSlot::Left, PaneContent::Edited),
            (PaneSlot::Right, PaneContent::Session(ids[1])),
        ] {
            core.dispatch(
                AppAction::SetSessionPaneContent {
                    record: ids[0],
                    slot,
                    content: Some(content),
                },
                Clock::at(20),
            );
        }
        let e = link(&mut core, ids[0], "/work/p/.env", None);
        assert_eq!(saves(&e), 0);
        assert_eq!(core.view(), View::Session(ids[0]));
        link(&mut core, ids[0], "/work/p/a.md", None);
        assert!(
            matches!(core.view(), View::Document(_, p) if p == std::path::Path::new("/work/p/a.md"))
        );
    }

    #[test]
    fn a_removed_session_loses_its_panes_and_a_set_is_untouched() {
        let (mut core, ids) = two_projects();
        let set = recent_set(&mut core, 24, 11);
        core.dispatch(
            AppAction::ToggleSessionPane {
                record: ids[1],
                slot: PaneSlot::Left,
            },
            Clock::at(20),
        );
        core.dispatch(
            AppAction::ToggleSessionPane {
                record: ids[2],
                slot: PaneSlot::Left,
            },
            Clock::at(21),
        );
        dismiss(&mut core, set, ids[0], 22);
        let before = core.working_set(set).unwrap().clone();
        let e = core.dispatch(AppAction::RemoveSession(ids[1]), Clock::at(23));
        assert!(saves(&e) >= 1);
        assert!(core.views().session_panes_of(ids[1]).is_none());
        assert!(core.views().session_panes_of(ids[2]).is_some());
        assert_eq!(core.working_set(set).unwrap().dismissed, before.dismissed);
        let qid = core.session(ids[2]).unwrap().project;
        core.dispatch(AppAction::RemoveProject(qid), Clock::at(24));
        assert!(core.views().session_panes.is_empty());
    }
}

mod schedules {
    use super::*;
    use crate::core::schedules::{Change, Outcome, Repeat, State};
    use chrono::NaiveDateTime;

    fn local(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    fn scheduled(repeat: Repeat) -> (AppCore, RecordId, Uuid) {
        let mut w = Workspace::new(project("Standing agents"));
        let mut s = record(w.project.id, agent(), 0);
        let id = s.id;
        s.standing = Some(crate::core::Standing::default());
        s.activity = Activity::Idle;
        w.sessions.push(s);
        let (mut core, _) = loaded(vec![w], vec![running(id)]);
        let effects = core.dispatch(
            AppAction::Schedule(
                id,
                Change::Save {
                    key: None,
                    message: "Check open decisions.\nReport blockers.".into(),
                    due: local("2026-03-06 09:00"),
                    repeat,
                },
            ),
            Clock::at(1),
        );
        assert_eq!(saves(&effects), 1);
        let key = task(&core, id).key;
        (core, id, key)
    }

    fn task(core: &AppCore, id: RecordId) -> &crate::core::schedules::Schedule {
        &core
            .session(id)
            .unwrap()
            .standing
            .as_ref()
            .unwrap()
            .schedules[0]
    }

    #[test]
    fn schedule_saves_before_delivery_and_survives_restart_without_duplicates() {
        let (mut core, id, key) = scheduled(Repeat::Once);
        let pid = core.session(id).unwrap().project;
        let now = Clock::at(10);
        let check = AppAction::CheckSchedules(local("2026-03-06 09:00"));
        assert!(
            core.dispatch(AppAction::CheckSchedules(local("2026-03-06 08:59")), now)
                .is_empty()
        );
        let effects = core.dispatch(check.clone(), now);
        assert!(matches!(&effects[..], [Effect::Save(_)]));
        let saved = serde_json::to_value(&core.workspaces()[0]).unwrap();
        let w = crate::adapters::store::migrate(saved).unwrap();
        let (mut restarted, _) = loaded(vec![w], vec![running(id)]);
        assert!(restarted.dispatch(check.clone(), now).is_empty());
        assert!(!restarted.schedule_in_flight(key));
        let effects = core.dispatch(AppAction::SaveFinished(pid, Ok(())), now);
        assert!(
            matches!(&effects[..],[Effect::SendScheduled{id:r,text,..}] if *r == id && text == &crate::core::schedules::wake_prompt("Check open decisions.\nReport blockers."))
        );
        assert!(core.dispatch(check.clone(), now).is_empty());
        let done = core.dispatch(AppAction::ScheduleResult(id, key, Outcome::Sent), now);
        assert_eq!(saves(&done), 1);
        assert_eq!(task(&core, id).state, State::Sent);
        assert!(core.dispatch(check, Clock::at(90_000)).is_empty());
    }

    #[test]
    fn scheduled_hook_echo_releases_the_pane_and_counts_a_silent_stop() {
        let (mut core, id, key) = scheduled(Repeat::Once);
        let pid = core.session(id).unwrap().project;
        let now = Clock::at(1000);
        core.dispatch(AppAction::CheckSchedules(local("2026-03-06 09:00")), now);
        core.dispatch(AppAction::SaveFinished(pid, Ok(())), now);
        core.dispatch(AppAction::ScheduleResult(id, key, Outcome::Sent), now);
        assert!(core.ready_for_prompt(id, now.wall).is_err());
        for (at, kind) in [
            (2000, EventKind::PromptInjected),
            (
                3000,
                EventKind::Stopped {
                    last_message: Some(crate::core::standing::SILENT_REPLY.into()),
                    pending: None,
                },
            ),
        ] {
            core.dispatch(
                AppAction::Events(vec![SessionEvent {
                    record_id: Some(id),
                    ..event(kind, at)
                }]),
                Clock::at(at),
            );
        }
        assert!(core.ready_for_prompt(id, Clock::at(4000).wall).is_ok());
        let standing = core.session(id).unwrap().standing.as_ref().unwrap();
        assert_eq!(standing.silent.as_ref().unwrap().count, 1);
    }

    #[test]
    fn schedule_waits_for_idle_and_handles_failure_and_pause() {
        let (mut core, id, key) = scheduled(Repeat::Daily);
        let pid = core.session(id).unwrap().project;
        let now = Clock::at(10);
        let check = AppAction::CheckSchedules(local("2026-03-09 10:15"));
        core.session_mut(id).unwrap().activity = Activity::Working;
        assert!(core.dispatch(check.clone(), now).is_empty());
        core.session_mut(id).unwrap().activity = Activity::Idle;
        core.dispatch(AppAction::Schedule(id, Change::Pause(key)), now);
        assert!(core.dispatch(check.clone(), now).is_empty());
        core.dispatch(AppAction::Schedule(id, Change::Resume(key)), now);
        assert_eq!(saves(&core.dispatch(check.clone(), now)), 1);
        let effects = core.dispatch(
            AppAction::SaveFinished(pid, Err(StoreError::Io("disk full".into()))),
            now,
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::SendScheduled { .. }))
        );
        assert_eq!(task(&core, id).state, State::Failed);
        core.dispatch(AppAction::Schedule(id, Change::Resume(key)), now);
        core.dispatch(check, now);
        core.dispatch(AppAction::SaveFinished(pid, Ok(())), now);
        core.dispatch(AppAction::ScheduleResult(id, key, Outcome::Sent), now);
        assert_eq!(task(&core, id).due, local("2026-03-10 09:00"));
    }

    #[test]
    fn a_blocked_send_waits_out_the_prompt_hold_before_it_is_claimed_again() {
        let (mut core, id, key) = scheduled(Repeat::Once);
        let pid = core.session(id).unwrap().project;
        let check = AppAction::CheckSchedules(local("2026-03-06 09:00"));
        let now = Clock::at(1000);
        assert_eq!(saves(&core.dispatch(check.clone(), now)), 1);
        let sent = core.dispatch(AppAction::SaveFinished(pid, Ok(())), now);
        assert!(matches!(&sent[..], [Effect::SendScheduled { .. }]));
        let back = core.dispatch(AppAction::ScheduleResult(id, key, Outcome::Blocked), now);
        assert_eq!(saves(&back), 1);
        assert_eq!(task(&core, id).state, State::Active);
        assert!(!core.schedule_in_flight(key));
        // Each claim is two saves of the workspace, so the polls of the
        // next minute must leave a refused message alone.
        for later in [2000, 30_000, 59_000] {
            assert!(core.dispatch(check.clone(), Clock::at(later)).is_empty());
        }
        assert_eq!(saves(&core.dispatch(check, Clock::at(62_000))), 1);
    }

    #[test]
    fn schedule_skips_missed_occurrences_without_drifting() {
        let fri = local("2026-03-06 09:00");
        let sun = local("2026-03-08 11:35");
        for (repeat, next) in [
            (Repeat::Hourly, "2026-03-08 12:00"),
            (Repeat::Weekdays, "2026-03-09 09:00"),
            (Repeat::Weekly, "2026-03-13 09:00"),
        ] {
            assert_eq!(repeat.after(fri, sun), Some(local(next)));
        }
        assert_eq!(
            Repeat::Weekdays.after(fri, fri),
            Some(local("2026-03-09 09:00"))
        );
    }
}
