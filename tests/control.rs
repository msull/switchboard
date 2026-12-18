//! The control port end to end inside one process: a real socket in a
//! temp directory, the wire crate's client on a thread, the app with
//! fakes answering on its "frame". What another process (Dispatch) relies
//! on is checked here: records carry the op, replies are logged and
//! repeated from the log, the window is left alone, and a crash between
//! the log line and the launch reads as interrupted afterwards.

// Tests assert emptiness with `assert!` throughout.
#![allow(clippy::assert_is_empty)]

use std::path::PathBuf;
use std::time::Duration;

use switchboard::SwitchboardApp;
use switchboard::adapters::fakes::{
    self, FakeHost, FakeOpener, FakeOperations, FakeSecrets, MemoryStore,
};
use switchboard::app::Services;
use switchboard::core::{AppAction, Composer, View};
use switchboard::ports::control::OpLine;
use switchboard::ports::host::{HostId, HostStatus, Liveness as HostLiveness};
use switchboard::ports::store::Loaded;
use switchboard_control::{
    AwsMethod, Body, Client, EnvVarView, Launch, LaunchProof, Liveness, OpStatus, RecordKind,
    Reply, Request, SessionKind,
};

struct Port {
    app: SwitchboardApp,
    path: PathBuf,
    opener: FakeOpener,
    operations: FakeOperations,
    _dir: tempfile::TempDir,
}

/// A started app listening on a socket of its own. `initial` is what the
/// store loads; the operations log is shared so a test can pre-fill it.
fn port(initial: Loaded, operations: FakeOperations) -> Port {
    port_on(initial, operations, FakeHost::default())
}

/// A port whose host the test keeps a handle to.
fn port_on(initial: Loaded, operations: FakeOperations, host: FakeHost) -> Port {
    port_with(initial, operations, host, FakeSecrets::default())
}

/// A port whose host and secret store the test keeps handles to.
fn port_with(
    initial: Loaded,
    operations: FakeOperations,
    host: FakeHost,
    secrets: FakeSecrets,
) -> Port {
    port_from(
        Services {
            secrets: std::sync::Arc::new(secrets),
            store: Box::new(MemoryStore {
                initial,
                ..MemoryStore::default()
            }),
            host: std::sync::Arc::new(host),
            ..fakes::services()
        },
        operations,
    )
}

/// A port on `services`, with an opener and the `operations` log the
/// test keeps handles to.
fn port_from(services: Services, operations: FakeOperations) -> Port {
    let opener = FakeOpener::default();
    let services = Services {
        opener: Box::new(opener.clone()),
        operations: Box::new(operations.clone()),
        ..services
    };
    let mut app = SwitchboardApp::with_services(services);
    app.start();
    // A short path: the socket's is capped near 100 bytes.
    let dir = tempfile::Builder::new()
        .prefix("sbc")
        .tempdir_in("/tmp")
        .expect("temp dir");
    let path = app.listen_at(dir.path(), || {}).expect("listen");
    Port {
        app,
        path,
        opener,
        operations,
        _dir: dir,
    }
}

/// One call from a client thread, served by the app on this thread.
fn call(port: &mut Port, request: Request) -> Reply {
    call_with(port, request, SwitchboardApp::serve_pending)
}

/// Send `request` from a client thread and run `turn` on the app until
/// the reply arrives, failing after five seconds. Whatever the request
/// queued for a pane has reached it on return.
fn call_with(
    port: &mut Port,
    request: Request,
    mut turn: impl FnMut(&mut SwitchboardApp),
) -> Reply {
    let path = port.path.clone();
    let client = std::thread::spawn(move || {
        let mut client = Client::connect(&path).expect("connect");
        client.call(&request).expect("reply")
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !client.is_finished() {
        assert!(std::time::Instant::now() < deadline, "no reply");
        turn(&mut port.app);
        std::thread::sleep(Duration::from_millis(2));
    }
    port.app.settle_host();
    client.join().expect("client thread")
}

fn made_id(reply: &Reply, kind: RecordKind) -> String {
    reply
        .made()
        .iter()
        .find(|m| m.kind == kind)
        .unwrap_or_else(|| panic!("no {kind:?} in {reply:?}"))
        .id
        .clone()
}

fn session_new(project: &str, prompt: Option<&str>) -> Body {
    Body::SessionNew {
        project: project.into(),
        name: "investigator".into(),
        session_kind: SessionKind::Claude,
        cwd: PathBuf::from("/tmp"),
        launch: Launch::Shell,
        prompt: prompt.map(str::to_owned),
        notes: "Dispatch ticket 1".into(),
        env: std::collections::BTreeMap::new(),
        env_sets: Vec::new(),
        replaces: None,
        dispatch_role: None,
        proof: None,
    }
}

fn lines_of(operations: &FakeOperations) -> Vec<OpLine> {
    operations.lines.lock().unwrap().clone()
}

#[test]
fn a_space_a_project_and_a_session_are_made_found_and_the_window_is_left_alone() {
    let mut port = port(Loaded::default(), FakeOperations::default());
    port.app.dispatch(AppAction::SetOpenTerminalOnLaunch(true));
    let view = port.app.core().view();
    assert_eq!(view, View::Switchboard);

    let reply = call(
        &mut port,
        Request::new(
            "sp",
            Body::SpaceNew {
                name: "Dispatch · Switchboard".into(),
            },
        ),
    );
    let space = made_id(&reply, RecordKind::Space);
    assert!(matches!(reply, Reply::Persisted { .. }));
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space: space.clone(),
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let reply = call(
        &mut port,
        Request::new("se", session_new(&project, Some("Investigate issue 1"))),
    );
    assert!(matches!(reply, Reply::Launched { .. }), "{reply:?}");
    let session = made_id(&reply, RecordKind::Session);

    // Found by its op, running, carrying the op and the notes.
    let reply = call(
        &mut port,
        Request::new(
            "q1",
            Body::Find {
                operation: "se".into(),
            },
        ),
    );
    let Reply::Found { records } = reply else {
        panic!("{reply:?}")
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, session);
    assert!(!records[0].removed);
    let view_of = records[0].session.as_ref().expect("a session view");
    assert_eq!(view_of.liveness, Liveness::Running);
    assert_eq!(view_of.op.as_deref(), Some("se"));
    assert_eq!(view_of.notes, "Dispatch ticket 1");
    assert_eq!(view_of.kind, SessionKind::Claude);

    // The queries see the same things.
    let reply = call(
        &mut port,
        Request::new(
            "q2",
            Body::Projects {
                space: Some(space.clone()),
            },
        ),
    );
    assert!(
        matches!(&reply, Reply::Projects { projects } if projects.len() == 1 && projects[0].id == project)
    );
    let reply = call(
        &mut port,
        Request::new(
            "q3",
            Body::Sessions {
                project: project.clone(),
            },
        ),
    );
    assert!(matches!(&reply, Reply::Sessions { sessions } if sessions.len() == 1));

    // Nothing moved on screen and no terminal window opened, though the
    // setting asks for one on every launch.
    assert_eq!(port.app.core().view(), view);
    assert!(port.opener.0.lock().unwrap().terminals.is_empty());
    assert!(port.app.core().notice().is_none());

    // The log has a request line then a reply line per creation, and
    // nothing for the queries.
    let lines = lines_of(&port.operations);
    let ops: Vec<&str> = lines.iter().map(OpLine::op).collect();
    assert_eq!(ops, ["sp", "sp", "pj", "pj", "se", "se"]);
    assert!(
        matches!(&lines[4], OpLine::Requested { kind, ids, .. } if kind == "session.new" && ids == std::slice::from_ref(&session))
    );
    assert!(matches!(&lines[5], OpLine::Replied { .. }));
}

#[test]
fn a_repeated_op_is_answered_from_the_log_and_runs_nothing_again() {
    let mut port = port(Loaded::default(), FakeOperations::default());
    let reply = call(
        &mut port,
        Request::new("sp", Body::SpaceNew { name: "D".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space,
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let first = call(&mut port, Request::new("se", session_new(&project, None)));
    let again = call(&mut port, Request::new("se", session_new(&project, None)));
    assert_eq!(first, again);
    assert_eq!(port.app.core().workspaces()[0].sessions.len(), 1);
    // A non-replayable command is deduplicated the same way: the second
    // send never reaches the pane.
    let session = made_id(&first, RecordKind::Session);
    let sent = call(
        &mut port,
        Request::new(
            "tx",
            Body::SessionSend {
                session: session.clone(),
                text: "hello".into(),
            },
        ),
    );
    assert!(matches!(sent, Reply::Persisted { .. }), "{sent:?}");
    let sent_again = call(
        &mut port,
        Request::new(
            "tx",
            Body::SessionSend {
                session,
                text: "hello".into(),
            },
        ),
    );
    assert_eq!(sent, sent_again);
    let lines = lines_of(&port.operations);
    assert_eq!(
        lines.iter().filter(|l| l.op() == "tx").count(),
        2,
        "the request line before the run and the reply after: {lines:?}"
    );
    assert!(
        matches!(
            lines.iter().find(|l| l.op() == "tx"),
            Some(OpLine::Requested { .. })
        ),
        "{lines:?}"
    );
}

/// A non-replayable command whose reply line never landed (the app died
/// after the keys went in): the retry with the same op is answered
/// `interrupted` and nothing is sent twice; a failed request-line
/// append refuses the command before anything runs; an op never seen
/// is `unknown`.
#[test]
fn an_interrupted_send_is_never_run_again_and_its_status_says_so() {
    let operations = FakeOperations::default();
    let host = FakeHost::default();
    let mut port = port_on(Loaded::default(), operations.clone(), host.clone());
    let reply = call(
        &mut port,
        Request::new("sp", Body::SpaceNew { name: "D".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space,
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let made = call(&mut port, Request::new("se", session_new(&project, None)));
    let session = made_id(&made, RecordKind::Session);
    let record = switchboard::core::RecordId(uuid::Uuid::parse_str(&session).unwrap());
    host.state().statuses.push(HostStatus {
        id: HostId(record.host_name()),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    port.app.poll_now();
    operations
        .fail_replies
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let send = |session: &str| {
        Request::new(
            "tx",
            Body::SessionSend {
                session: session.to_owned(),
                text: "hello".into(),
            },
        )
    };
    let first = call(&mut port, send(&session));
    assert!(matches!(first, Reply::Persisted { .. }), "{first:?}");
    assert_eq!(host.state().written.len(), 1, "the keys went in");
    operations
        .fail_replies
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let again = call(&mut port, send(&session));
    match again {
        Reply::Failed { reason } => assert!(reason.starts_with("interrupted"), "{reason}"),
        other => panic!("ran again: {other:?}"),
    }
    assert_eq!(host.state().written.len(), 1, "nothing was sent twice");
    let status = call(
        &mut port,
        Request::new(
            "q1",
            Body::OpStatus {
                operation: "tx".into(),
            },
        ),
    );
    assert!(
        matches!(
            status,
            Reply::OpStatus {
                status: OpStatus::Interrupted
            }
        ),
        "{status:?}"
    );
    let unknown = call(
        &mut port,
        Request::new(
            "q2",
            Body::OpStatus {
                operation: "never".into(),
            },
        ),
    );
    assert!(
        matches!(
            unknown,
            Reply::OpStatus {
                status: OpStatus::Unknown
            }
        ),
        "{unknown:?}"
    );
    let lines = lines_of(&operations);
    assert_eq!(
        lines.iter().filter(|l| l.op() == "tx").count(),
        1,
        "the request line alone: {lines:?}"
    );
}

#[test]
fn a_record_removed_in_the_window_is_still_reported_as_made() {
    let mut port = port(Loaded::default(), FakeOperations::default());
    let reply = call(
        &mut port,
        Request::new("sp", Body::SpaceNew { name: "D".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space,
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let reply = call(&mut port, Request::new("se", session_new(&project, None)));
    let session = made_id(&reply, RecordKind::Session);
    // The user removes it from the board.
    port.app
        .dispatch(AppAction::RemoveSession(switchboard::core::RecordId(
            uuid::Uuid::parse_str(&session).unwrap(),
        )));
    let reply = call(
        &mut port,
        Request::new(
            "q",
            Body::Find {
                operation: "se".into(),
            },
        ),
    );
    let Reply::Found { records } = reply else {
        panic!("{reply:?}")
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, session);
    assert!(records[0].removed);
    assert_eq!(records[0].kind, RecordKind::Session);
    assert!(records[0].session.is_none());
    // An op never seen finds nothing.
    let reply = call(
        &mut port,
        Request::new(
            "q2",
            Body::Find {
                operation: "never".into(),
            },
        ),
    );
    assert!(matches!(reply, Reply::Found { records } if records.is_empty()));
}

#[test]
fn op_status_tells_a_lost_reply_from_a_launch_the_app_died_in() {
    let operations = FakeOperations::default();
    let mut port = port(Loaded::default(), operations.clone());
    let reply = call(
        &mut port,
        Request::new("sp", Body::SpaceNew { name: "D".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space,
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let launched = call(&mut port, Request::new("se", session_new(&project, None)));
    let status = |port: &mut Port, op: &str| match call(
        port,
        Request::new(
            "q",
            Body::OpStatus {
                operation: op.into(),
            },
        ),
    ) {
        Reply::OpStatus { status } => status,
        other => panic!("{other:?}"),
    };
    assert_eq!(status(&mut port, "never"), OpStatus::Unknown);
    assert_eq!(
        status(&mut port, "se"),
        OpStatus::Done {
            reply: Box::new(launched)
        }
    );

    // The app dies. Two things can be left behind: a request line with
    // no reply (it died running the command), and a record saved with
    // its launch pending (it died between the save and the spawn).
    let mut workspaces = port.app.core().workspaces().to_vec();
    workspaces[0].sessions[0].pending_launch = true;
    let views = switchboard::core::Views {
        spaces: port.app.core().spaces().to_vec(),
        sets: port.app.core().working_sets().to_vec(),
        ..switchboard::core::Views::default()
    };
    drop(port);
    operations.lines.lock().unwrap().push(OpLine::Requested {
        op: "lost".into(),
        kind: "session.new".into(),
        ids: vec!["x".into()],
        at: std::time::SystemTime::UNIX_EPOCH,
    });
    let mut port = crate::port(
        Loaded {
            workspaces,
            views,
            ..Loaded::default()
        },
        operations,
    );
    assert_eq!(status(&mut port, "lost"), OpStatus::Interrupted);
    assert_eq!(status(&mut port, "se"), OpStatus::Interrupted);
    assert_eq!(status(&mut port, "never"), OpStatus::Unknown);
    // `find` for the lost one names the id from the log as removed:
    // nothing on disk carries it.
    let reply = call(
        &mut port,
        Request::new(
            "q",
            Body::Find {
                operation: "lost".into(),
            },
        ),
    );
    assert!(matches!(&reply, Reply::Found { records } if records.len() == 1 && records[0].removed));
}

/// The global space's fixed id, as the wire spells it.
const GLOBAL: &str = "00000000-0000-0000-0000-000000000002";

/// A session made to replace another takes its card's place on a set;
/// an id that does not parse refuses the request.
#[test]
fn session_new_with_replaces_moves_the_pin() {
    let mut port = port(Loaded::default(), FakeOperations::default());
    let reply = call(
        &mut port,
        Request::new("sp", Body::SpaceNew { name: "s".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space: space.clone(),
                name: "p".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let mut sessions = Vec::new();
    for n in ["a", "b"] {
        let reply = call(
            &mut port,
            Request::new(format!("se-{n}"), session_new(&project, None)),
        );
        sessions.push(made_id(&reply, RecordKind::Session));
    }
    let reply = call(
        &mut port,
        Request::new(
            "set",
            Body::SetNew {
                space: space.clone(),
                name: "queue".into(),
            },
        ),
    );
    let set = made_id(&reply, RecordKind::Set);
    let pin = |session: &str, x: u32| switchboard_control::Pin {
        target: switchboard_control::PinTarget::Session {
            session: session.to_owned(),
        },
        rect: switchboard_control::Rect {
            x,
            y: 0,
            w: 10,
            h: 8,
        },
    };
    let items = vec![pin(&sessions[0], 0), pin(&sessions[1], 10)];
    let reply = call(
        &mut port,
        Request::new("sync", Body::SetSync { set, items }),
    );
    assert!(matches!(reply, Reply::Persisted { .. }), "{reply:?}");

    let mut body = session_new(&project, None);
    if let Body::SessionNew { replaces, .. } = &mut body {
        *replaces = Some(sessions[0].clone());
    }
    let reply = call(&mut port, Request::new("se-new", body));
    let new = made_id(&reply, RecordKind::Session);
    let Reply::Sets { sets } = call(&mut port, Request::new("sets", Body::Sets { space })) else {
        panic!("sets");
    };
    assert_eq!(sets[0].items, vec![pin(&new, 0), pin(&sessions[1], 10)]);

    let mut body = session_new(&project, None);
    if let Body::SessionNew { replaces, .. } = &mut body {
        *replaces = Some("not-an-id".into());
    }
    let reply = call(&mut port, Request::new("se-bad", body));
    assert!(matches!(reply, Reply::Failed { .. }), "{reply:?}");
}

#[test]
fn a_global_set_takes_cards_from_two_spaces_and_holds_no_project() {
    let mut port = port(Loaded::default(), FakeOperations::default());
    let mut sessions = Vec::new();
    for n in ["a", "b"] {
        let reply = call(
            &mut port,
            Request::new(format!("sp-{n}"), Body::SpaceNew { name: n.into() }),
        );
        let space = made_id(&reply, RecordKind::Space);
        let reply = call(
            &mut port,
            Request::new(
                format!("pj-{n}"),
                Body::ProjectAdd {
                    space,
                    name: n.into(),
                    root: PathBuf::from("/tmp"),
                },
            ),
        );
        let project = made_id(&reply, RecordKind::Project);
        let reply = call(
            &mut port,
            Request::new(format!("se-{n}"), session_new(&project, None)),
        );
        sessions.push(made_id(&reply, RecordKind::Session));
    }
    let reply = call(
        &mut port,
        Request::new(
            "set",
            Body::SetNew {
                space: GLOBAL.into(),
                name: "everything".into(),
            },
        ),
    );
    let set = made_id(&reply, RecordKind::Set);
    let items = sessions
        .iter()
        .enumerate()
        .map(|(i, session)| switchboard_control::Pin {
            target: switchboard_control::PinTarget::Session {
                session: session.clone(),
            },
            rect: switchboard_control::Rect {
                x: 0,
                y: u32::try_from(i).unwrap() * 8,
                w: 10,
                h: 8,
            },
        })
        .collect();
    let reply = call(
        &mut port,
        Request::new("sync", Body::SetSync { set, items }),
    );
    assert!(matches!(reply, Reply::Persisted { .. }), "{reply:?}");
    let global = &port.app.core().working_sets()[0];
    assert!(global.space.is_global());
    assert_eq!(global.items.len(), 2);

    // A client walking the listed spaces finds the global set too.
    let Reply::Spaces { spaces } = call(&mut port, Request::new("ls", Body::Spaces)) else {
        panic!("spaces");
    };
    let listed: Vec<_> = spaces.iter().filter(|s| s.view).collect();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, GLOBAL);
    assert_eq!(spaces.iter().filter(|s| !s.view).count(), 3);
    let Reply::Sets { sets } = call(
        &mut port,
        Request::new(
            "sets",
            Body::Sets {
                space: listed[0].id.clone(),
            },
        ),
    ) else {
        panic!("sets");
    };
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].items.len(), 2);

    let reply = call(
        &mut port,
        Request::new(
            "pj-g",
            Body::ProjectAdd {
                space: GLOBAL.into(),
                name: "g".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    assert!(
        matches!(&reply, Reply::Failed { reason } if reason.contains("holds no projects")),
        "{reply:?}"
    );
    assert_eq!(port.app.core().workspaces().len(), 2);
}

#[test]
fn bad_input_is_failed_and_changes_nothing() {
    let mut port = port(Loaded::default(), FakeOperations::default());
    let reply = call(
        &mut port,
        Request::new(
            "a",
            Body::ProjectAdd {
                space: "nope".into(),
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    assert!(matches!(&reply, Reply::Failed { reason } if reason.contains("uuid")));
    let reply = call(
        &mut port,
        Request::new(
            "b",
            Body::ProjectAdd {
                space: uuid::Uuid::new_v4().to_string(),
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    assert!(matches!(&reply, Reply::Failed { reason } if reason.contains("space")));
    assert!(port.app.core().workspaces().is_empty());
    let reply = call(
        &mut port,
        Request::new(
            "c",
            Body::SessionSend {
                session: uuid::Uuid::new_v4().to_string(),
                text: "hi".into(),
            },
        ),
    );
    assert!(matches!(reply, Reply::Failed { .. }), "{reply:?}");
    let reply = call(
        &mut port,
        Request::new("", Body::SpaceNew { name: "D".into() }),
    );
    assert!(matches!(&reply, Reply::Failed { reason } if reason.contains("op")));
    // A failed creation leaves no request line: nothing was made. A
    // non-replayable command's request line goes down before the run
    // whatever the outcome, and its reply follows it.
    let lines = lines_of(&port.operations);
    assert!(
        lines
            .iter()
            .filter(|l| l.op() != "c")
            .all(|l| matches!(l, OpLine::Replied { .. })),
        "{lines:?}"
    );
    let send_lines: Vec<&OpLine> = lines.iter().filter(|l| l.op() == "c").collect();
    assert!(
        matches!(
            send_lines.as_slice(),
            [OpLine::Requested { .. }, OpLine::Replied { .. }]
        ),
        "{send_lines:?}"
    );
    assert!(
        port.app.core().notice().is_none(),
        "errors went to the asker"
    );
}

#[test]
fn a_read_only_instance_does_not_listen() {
    let services = Services {
        store: Box::new(MemoryStore {
            lock_result: Some(false),
            ..MemoryStore::default()
        }),
        ..fakes::services()
    };
    let mut app = SwitchboardApp::with_services(services);
    app.start();
    let dir = tempfile::Builder::new()
        .prefix("sbc")
        .tempdir_in("/tmp")
        .unwrap();
    assert!(app.listen_at(dir.path(), || {}).is_err());
    assert!(!dir.path().join("control.sock").exists());
}

/// Claude Code's folder trust question comes before any hook, so the
/// app reads it off the pane: the session waits on the user while the
/// question shows, and not once it is gone.
#[test]
fn a_pane_at_claudes_trust_question_waits_on_the_user_until_it_is_answered() {
    let host = FakeHost::default();
    let mut port = port_on(Loaded::default(), FakeOperations::default(), host.clone());
    let reply = call(
        &mut port,
        Request::new("sp", Body::SpaceNew { name: "D".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space,
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let reply = call(&mut port, Request::new("se", session_new(&project, None)));
    let session = made_id(&reply, RecordKind::Session);
    let record = switchboard::core::RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let pane = HostId(record.host_name());
    host.state().statuses.push(HostStatus {
        id: pane.clone(),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    host.state().snapshots.insert(
        pane.clone(),
        "Quick safety check: Is this a project you created or one you trust?\n\
         \u{276f} No, exit\n  Yes, I trust this folder\n"
            .into(),
    );
    port.app.poll_now();
    let waiting = call(&mut port, Request::new("w1", Body::Waiting));
    let Reply::Waiting { sessions } = waiting else {
        panic!("{waiting:?}");
    };
    assert_eq!(
        sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec![session.as_str()],
        "the question is the user's turn"
    );
    host.state().snapshots.insert(pane, "> \n".into());
    port.app.poll_now();
    let waiting = call(&mut port, Request::new("w2", Body::Waiting));
    assert!(
        matches!(&waiting, Reply::Waiting { sessions } if sessions.is_empty()),
        "{waiting:?}"
    );
}

/// Claude Code's auto mode setup dialog as a pane shows it.
const DIALOG: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
     Teach auto mode about your environment?\n\
     Auto mode works better when it knows your environment.\n\
     \u{276f} 1. Yes\n  2. Not now\n  3. Don't show again\n\
     Enter to confirm \u{b7} Esc to cancel\n";

/// A new project to put panes in.
fn dialog_project(port: &mut Port) -> String {
    let reply = call(
        port,
        Request::new("sp", Body::SpaceNew { name: "D".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = call(
        port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space,
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    made_id(&reply, RecordKind::Project)
}

/// A new session of `kind` whose pane `host` lists as running: its wire
/// id, its record and its pane.
fn running_pane(
    port: &mut Port,
    host: &FakeHost,
    project: &str,
    op: &str,
    kind: SessionKind,
) -> (String, switchboard::core::RecordId, HostId) {
    let mut body = session_new(project, None);
    if let Body::SessionNew { session_kind, .. } = &mut body {
        *session_kind = kind;
    }
    let reply = call(port, Request::new(op, body));
    let session = made_id(&reply, RecordKind::Session);
    let record = switchboard::core::RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let pane = HostId(record.host_name());
    host.state().statuses.push(HostStatus {
        id: pane.clone(),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    (session, record, pane)
}

/// A Claude Code pane the poll found at the auto mode setup dialog is
/// typed nothing: `session.send` answers `Failed` naming the dialog, and
/// the pane gets neither the text nor an Enter.
#[test]
fn a_send_to_a_pane_at_the_auto_mode_dialog_fails() {
    use switchboard::ports::events::{EventKind, SessionEvent};
    let host = FakeHost::default();
    let mut port = port_on(Loaded::default(), FakeOperations::default(), host.clone());
    let project = dialog_project(&mut port);
    let (session, record, pane) =
        running_pane(&mut port, &host, &project, "se", SessionKind::Claude);
    port.app.dispatch(AppAction::Events(vec![SessionEvent {
        at: std::time::SystemTime::now(),
        seq: 0,
        record_id: Some(record),
        provider_session_id: None,
        cwd: None,
        transcript_path: None,
        kind: EventKind::Stopped {
            last_message: None,
            pending: None,
        },
        source: None,
    }]));
    host.state().snapshots.insert(pane, DIALOG.into());
    port.app.poll_now();
    assert!(port.app.core().at_auto_mode_dialog(record));
    let sent = call(
        &mut port,
        Request::new(
            "tx",
            Body::SessionSend {
                session,
                text: "hello".into(),
            },
        ),
    );
    assert!(
        matches!(&sent, Reply::Failed { reason } if reason.contains("Teach auto mode")),
        "{sent:?}"
    );
    assert!(host.state().written.is_empty(), "nothing was typed");
    assert!(host.state().keys.is_empty(), "no Enter either");
}

/// A dialog no poll has seen yet is found by the read in front of the
/// write: the pane is typed nothing and is marked, and the editor gets
/// its text back. Raw keys, and a pane that is not Claude Code, are
/// written as ever.
#[test]
fn a_write_reads_the_pane_for_the_auto_mode_dialog_first() {
    let host = FakeHost::default();
    let mut port = port_on(Loaded::default(), FakeOperations::default(), host.clone());
    let project = dialog_project(&mut port);
    let (_, claude, claude_pane) =
        running_pane(&mut port, &host, &project, "se", SessionKind::Claude);
    let (_, shell, shell_pane) = running_pane(&mut port, &host, &project, "sh", SessionKind::Shell);
    port.app.poll_now();
    for pane in [&claude_pane, &shell_pane] {
        host.state().snapshots.insert(pane.clone(), DIALOG.into());
    }
    assert!(!port.app.core().at_auto_mode_dialog(claude));

    port.app.dispatch(AppAction::SendMessage {
        id: claude,
        text: "hello".into(),
        from: Composer::Editor,
    });
    port.app.settle_host();
    assert!(host.state().written.is_empty(), "nothing was typed");
    assert!(host.state().keys.is_empty(), "no Enter either");
    assert!(port.app.core().at_auto_mode_dialog(claude));
    assert_eq!(
        port.app.ui_state.primed.get(&claude).map(String::as_str),
        Some("hello")
    );

    port.app.dispatch(AppAction::Interrupt(claude));
    port.app.dispatch(AppAction::SendInput {
        id: shell,
        text: "ls".into(),
    });
    port.app.settle_host();
    assert_eq!(host.state().written, [(shell_pane, "ls".to_owned())]);
    assert!(
        host.state()
            .keys
            .iter()
            .any(|(pane, keys)| *pane == claude_pane && keys == b"\x1b")
    );
}

/// `session.screen` reads a running pane's last lines, refuses a
/// session that is not running, and never lets a project secret's value
/// through: Dispatch hands the text to an agent as a tool result.
#[test]
fn a_screen_is_the_panes_tail_with_secret_values_named() {
    let host = FakeHost::default();
    let secrets = FakeSecrets::default();
    let mut port = port_with(
        Loaded::default(),
        FakeOperations::default(),
        host.clone(),
        secrets.clone(),
    );
    let reply = call(
        &mut port,
        Request::new("sp", Body::SpaceNew { name: "D".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space,
                name: "#1".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let pid = switchboard::core::ProjectId(uuid::Uuid::parse_str(&project).unwrap());
    port.app.dispatch(AppAction::SetProjectEnv(
        pid,
        switchboard::core::ProjectEnv {
            vars: vec![switchboard::core::EnvVar {
                name: "API_TOKEN".into(),
                value: String::new(),
                secret: true,
            }],
            ..Default::default()
        },
    ));
    secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "tok-5e3cr3t".into(),
    );
    let reply = call(&mut port, Request::new("se", session_new(&project, None)));
    let session = made_id(&reply, RecordKind::Session);
    let screen = |port: &mut Port, op: &str, lines: Option<u32>| {
        call(
            port,
            Request::new(
                op,
                Body::SessionScreen {
                    session: session.clone(),
                    lines,
                },
            ),
        )
    };
    // The host lists no pane for it: a session that is not running.
    port.app.poll_now();
    assert_eq!(screen(&mut port, "q0", None), Reply::failed("not running"));

    let record = switchboard::core::RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let pane = HostId(record.host_name());
    host.state().statuses.push(HostStatus {
        id: pane.clone(),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    host.state().snapshots.insert(
        pane,
        "one\ntwo\n$ env | grep TOKEN\nAPI_TOKEN=tok-5e3cr3t\n\n\n".into(),
    );
    port.app.poll_now();
    let reply = screen(&mut port, "q1", Some(2));
    assert_eq!(
        reply,
        Reply::Screen {
            text: "$ env | grep TOKEN\nAPI_TOKEN=<API_TOKEN>".into()
        }
    );
    let Reply::Screen { text } = screen(&mut port, "q2", None) else {
        panic!("a running session has a screen");
    };
    assert!(text.starts_with("one\ntwo"), "{text}");
    assert!(!text.contains("tok-5e3cr3t"), "{text}");

    // A value the pane wrapped, its first half above the asked-for line.
    host.state().snapshots.insert(
        HostId(record.host_name()),
        "ok\nAPI_TOKEN=tok-5e\n3cr3t\n".into(),
    );
    assert_eq!(
        screen(&mut port, "q3", Some(1)),
        Reply::Screen {
            text: "API_TOKEN=<API_TOKEN>".into()
        }
    );
}

/// eframe calls only `logic` while the window is occluded or minimized,
/// so a request must be answered with no `ui` frame at all.
#[test]
fn served_while_the_window_is_hidden() {
    let mut port = port(Loaded::default(), FakeOperations::default());
    let ctx = egui::Context::default();
    let mut frame = eframe::Frame::_new_kittest();
    let reply = call_with(
        &mut port,
        Request::new("q", Body::Projects { space: None }),
        |app| eframe::App::logic(app, &ctx, &mut frame),
    );
    assert!(matches!(reply, Reply::Projects { .. }), "{reply:?}");
}

// --- environment sets: `env.*` over the real socket, and the binary

/// A port with a real operations log in its own temp dir, so a test can
/// read the file every reply line went to.
struct EnvPort {
    port: Port,
    host: FakeHost,
    secrets: FakeSecrets,
    log_dir: tempfile::TempDir,
}

fn env_port() -> EnvPort {
    let host = FakeHost::default();
    let secrets = FakeSecrets::default();
    let log_dir = tempfile::tempdir().expect("log dir");
    let operations = switchboard::adapters::control::OperationsLog::open(log_dir.path())
        .expect("operations log");
    let services = Services {
        secrets: std::sync::Arc::new(secrets.clone()),
        host: std::sync::Arc::new(host.clone()),
        operations: Box::new(operations),
        ..fakes::services()
    };
    let mut app = SwitchboardApp::with_services(services);
    app.start();
    let dir = tempfile::Builder::new()
        .prefix("sbe")
        .tempdir_in("/tmp")
        .expect("temp dir");
    let path = app.listen_at(dir.path(), || {}).expect("listen");
    EnvPort {
        port: Port {
            app,
            path,
            opener: FakeOpener::default(),
            operations: FakeOperations::default(),
            _dir: dir,
        },
        host,
        secrets,
        log_dir,
    }
}

const SECRET: &str = "s3cr3t-v4lue-0042";

/// The Dispatch runner started as the overview starts it; returns its
/// record id and the token its pane was given.
fn start_runner(env: &mut EnvPort) -> (String, String) {
    let app = &mut env.port.app;
    app.dispatch(AppAction::DispatchConfigured {
        command: PathBuf::from("/usr/bin/true"),
        data_dir: PathBuf::from("/tmp"),
        switchboard_data_dir: PathBuf::from("/tmp"),
    });
    app.dispatch(AppAction::DispatchRunnerStart);
    let runner = app
        .core()
        .settings()
        .dispatch_runner
        .expect("a runner record")
        .0
        .to_string();
    (runner, last_token(&env.host))
}

/// A shell session launched through the port with the `dev` set granted
/// to it; returns its id and the token its pane was given. Only the
/// Dispatch runner may name sets on `session.new`, so the runner is
/// started, granted `dev`, and its own id and token are the proof; the
/// same request without the proof is refused whole.
fn granted_session(env: &mut EnvPort) -> (String, String) {
    let port = &mut env.port;
    let space = made_id(
        &call(
            port,
            Request::new("sp", Body::SpaceNew { name: "D".into() }),
        ),
        RecordKind::Space,
    );
    let project = made_id(
        &call(
            port,
            Request::new(
                "pj",
                Body::ProjectAdd {
                    space,
                    name: "#1".into(),
                    root: PathBuf::from("/tmp"),
                },
            ),
        ),
        RecordKind::Project,
    );
    let (runner, runner_token) = start_runner(env);
    let port = &mut env.port;
    port.app.dispatch(AppAction::SetEnvSetup { open: true });
    for (op, body) in [
        (
            "up",
            Body::EnvSetUpsert {
                name: "dev".into(),
                vars: vec![EnvVarView {
                    name: "REGION".into(),
                    value: "us-east-1".into(),
                    secret: false,
                }],
                aws: None,
            },
        ),
        (
            "sec",
            Body::EnvSecretStore {
                set: "dev".into(),
                name: "API_KEY".into(),
                value: SECRET.into(),
            },
        ),
        (
            "gr",
            Body::EnvGrant {
                project: None,
                session: None,
                runner: true,
                set: "dev".into(),
                remove: false,
            },
        ),
    ] {
        let reply = call(port, Request::new(op, body));
        assert!(matches!(reply, Reply::Persisted { .. }), "{op}: {reply:?}");
    }
    let new = |proof: Option<LaunchProof>| Body::SessionNew {
        project: project.clone(),
        name: "shell".into(),
        session_kind: SessionKind::Shell,
        cwd: PathBuf::from("/tmp"),
        launch: Launch::Shell,
        prompt: None,
        notes: String::new(),
        env: std::collections::BTreeMap::new(),
        env_sets: vec!["dev".into()],
        replaces: None,
        dispatch_role: None,
        proof,
    };
    let sessions = port.app.core().all_sessions_sorted().len();
    let refused = call(port, Request::new("se0", new(None)));
    let Reply::Failed { reason } = &refused else {
        panic!("{refused:?}");
    };
    assert!(
        reason.contains("environment set dev") && reason.contains("grant --session"),
        "{reason}"
    );
    assert_eq!(port.app.core().all_sessions_sorted().len(), sessions);
    let reply = call(
        port,
        Request::new(
            "se",
            new(Some(LaunchProof {
                session: runner,
                token: runner_token.clone(),
            })),
        ),
    );
    let session = made_id(&reply, RecordKind::Session);
    let token = last_token(&env.host);
    // Nothing the app logs holds the runner's token.
    let log = std::fs::read_to_string(env.log_dir.path().join("operations.log")).unwrap();
    assert!(!log.contains(&runner_token), "{log}");
    (session, token)
}

fn resolve(port: &mut Port, op: &str, session: &str, token: &str) -> Reply {
    call(
        port,
        Request::new(
            op,
            Body::EnvResolve {
                session: session.into(),
                token: token.into(),
            },
        ),
    )
}

/// Only the holder of the pane's token resolves its sets; nothing the
/// app keeps or logs holds a value or the token.
#[test]
fn env_resolve_answers_only_the_token_holder_and_nothing_keeps_a_value() {
    let mut env = env_port();
    let (session, token) = granted_session(&mut env);
    assert_eq!(
        env.secrets
            .state()
            .get("set/dev/API_KEY")
            .map(String::as_str),
        Some(SECRET)
    );
    let reply = resolve(&mut env.port, "r1", &session, &token);
    let Reply::Env {
        pairs,
        aws,
        missing,
    } = reply
    else {
        panic!("{reply:?}");
    };
    assert_eq!(
        pairs,
        vec![
            ("REGION".to_owned(), "us-east-1".to_owned()),
            ("API_KEY".to_owned(), SECRET.to_owned())
        ]
    );
    assert_eq!((aws, missing), (None, Vec::new()));
    for (op, bad) in [("r2", ""), ("r3", "not-the-token")] {
        assert_eq!(
            resolve(&mut env.port, op, &session, bad),
            Reply::failed("token does not match"),
            "{op}"
        );
    }

    // The sets as listed carry no secret value.
    let listed = call(&mut env.port, Request::new("ls", Body::EnvSets));
    let text = format!("{listed:?}");
    assert!(text.contains("API_KEY") && !text.contains(SECRET), "{text}");
    let view = call(
        &mut env.port,
        Request::new(
            "s",
            Body::Session {
                session: session.clone(),
            },
        ),
    );
    assert!(!format!("{view:?}").contains(SECRET));

    // The operations log: no value, no token, no resolve line, and the
    // secret store's reply is a bare `persisted`.
    let log = std::fs::read_to_string(env.log_dir.path().join("operations.log")).unwrap();
    assert!(!log.contains(SECRET), "{log}");
    assert!(!log.contains(&token), "{log}");
    assert!(!log.contains("env.resolve"), "{log}");
    let stored = log
        .lines()
        .find(|l| l.contains("\"op\":\"sec\"") && l.contains("replied"))
        .expect("the secret store's reply line");
    assert!(stored.contains("persisted"), "{stored}");

    // Nothing the store would write holds the value or the token.
    let kept = format!(
        "{:?}{:?}",
        env.port.app.core().workspaces(),
        env.port.app.core().settings()
    );
    assert!(!kept.contains(SECRET) && !kept.contains(&token));
}

/// `env.runner` answers the runner record's granted set names, and
/// nothing with no runner record: never a value or a variable name.
#[test]
fn env_runner_answers_the_runners_set_names_only() {
    let mut env = env_port();
    assert_eq!(
        call(&mut env.port, Request::new("q0", Body::EnvRunner)),
        Reply::EnvRunner { sets: None }
    );
    granted_session(&mut env);
    let reply = call(&mut env.port, Request::new("q1", Body::EnvRunner));
    assert_eq!(
        reply,
        Reply::EnvRunner {
            sets: Some(vec!["dev".into()])
        }
    );
    let text = format!("{reply:?}");
    assert!(
        !text.contains("REGION") && !text.contains("us-east-1") && !text.contains(SECRET),
        "{text}"
    );
}

#[test]
fn a_setup_command_is_refused_while_locked_and_persisted_once_unlocked() {
    let mut env = env_port();
    let body = || Body::EnvSetUpsert {
        name: "dev".into(),
        vars: Vec::new(),
        aws: None,
    };
    let reply = call(&mut env.port, Request::new("u1", body()));
    assert_eq!(reply, Reply::failed(switchboard::core::ENV_SETUP_LOCKED));
    env.port.app.dispatch(AppAction::SetEnvSetup { open: true });
    let reply = call(&mut env.port, Request::new("u2", body()));
    assert!(matches!(reply, Reply::Persisted { .. }), "{reply:?}");
}

#[test]
fn session_screen_redacts_a_set_secret_too() {
    let mut env = env_port();
    let (session, _) = granted_session(&mut env);
    let record = switchboard::core::RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let pane = HostId(record.host_name());
    env.host.state().statuses.push(HostStatus {
        id: pane.clone(),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "zsh".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    env.host
        .state()
        .snapshots
        .insert(pane, format!("$ env\nAPI_KEY={SECRET}\nREGION=us-east-1\n"));
    env.port.app.poll_now();
    let reply = call(
        &mut env.port,
        Request::new(
            "q",
            Body::SessionScreen {
                session,
                lines: None,
            },
        ),
    );
    assert_eq!(
        reply,
        Reply::Screen {
            text: "$ env\nAPI_KEY=<API_KEY>\nREGION=us-east-1".into()
        }
    );
}

/// Run `switchboard-env` against the port, serving the app until it
/// exits. `vars` are set on the binary's own environment.
fn run_env(port: &mut Port, args: &[&str], vars: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_switchboard-env"));
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("SWITCHBOARD_DATA_DIR", port.path.parent().unwrap())
        .stdin(std::process::Stdio::null());
    for (k, v) in vars {
        cmd.env(k, v);
    }
    let child = std::thread::spawn(move || cmd.output().expect("run switchboard-env"));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !child.is_finished() {
        assert!(std::time::Instant::now() < deadline, "switchboard-env hung");
        port.app.serve_pending();
        std::thread::sleep(Duration::from_millis(2));
    }
    child.join().expect("binary thread")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A directory holding one executable shell script named `name`.
fn fake_bin(name: &str, script: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn set_aws(port: &mut Port, op: &str, aws: AwsMethod) {
    let reply = call(
        port,
        Request::new(
            op,
            Body::EnvSetUpsert {
                name: "dev".into(),
                vars: Vec::new(),
                aws: Some(aws),
            },
        ),
    );
    assert!(matches!(reply, Reply::Persisted { .. }), "{reply:?}");
}

#[test]
fn the_binary_runs_a_child_with_the_pairs_and_without_the_token() {
    let mut env = env_port();
    let (session, token) = granted_session(&mut env);
    let ids = [
        ("SWITCHBOARD_RECORD_ID", session.as_str()),
        ("SWITCHBOARD_RECORD_TOKEN", token.as_str()),
    ];
    let out = run_env(&mut env.port, &["exec", "--", "env"], &ids);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let printed = text(&out.stdout);
    assert!(printed.contains(&format!("API_KEY={SECRET}")), "{printed}");
    assert!(printed.contains("REGION=us-east-1"), "{printed}");
    assert!(!printed.contains("SWITCHBOARD_RECORD_TOKEN"), "{printed}");

    // vault: the command runs under aws-vault.
    set_aws(
        &mut env.port,
        "v",
        AwsMethod::Vault {
            profile: "dev-admin".into(),
        },
    );
    let bin = fake_bin("aws-vault", r#"echo "argv: $*""#);
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let mut vars = ids.to_vec();
    vars.push(("PATH", &path));
    let out = run_env(&mut env.port, &["exec", "--", "echo", "hi"], &vars);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "argv: exec dev-admin -- echo hi");

    // sso: an expired session stops with the login line.
    set_aws(
        &mut env.port,
        "s",
        AwsMethod::Sso {
            profile: "dev-sso".into(),
        },
    );
    let bin = fake_bin("aws", "exit 255");
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let mut vars = ids.to_vec();
    vars.push(("PATH", &path));
    let out = run_env(&mut env.port, &["exec", "--", "true"], &vars);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("aws sso login --profile dev-sso"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn the_binary_refuses_without_credentials_and_while_setup_is_locked() {
    let mut env = env_port();
    let out = run_env(&mut env.port, &["exec", "--", "true"], &[]);
    assert_eq!(out.status.code(), Some(64), "{}", text(&out.stderr));
    let out = run_env(
        &mut env.port,
        &["exec", "--", "true"],
        &[("SWITCHBOARD_RECORD_ID", "x")],
    );
    assert_eq!(out.status.code(), Some(64));
    let out = run_env(&mut env.port, &["exec"], &[]);
    assert_eq!(out.status.code(), Some(64));
    let out = run_env(&mut env.port, &["grant", "--runner", "dev"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains(switchboard::core::ENV_SETUP_LOCKED),
        "{}",
        text(&out.stderr)
    );
}

/// The binary links only std and the wire crate, so it never grows the
/// app's start-up or its dependencies.
#[test]
fn the_binary_never_uses_the_app_crate() {
    let source = include_str!("../src/bin/switchboard-env.rs");
    assert!(!source.contains(concat!("switchboard", "::")));
}

/// The token the last spawn's pane was given.
fn last_token(host: &FakeHost) -> String {
    host.state()
        .spawned
        .last()
        .and_then(|s| {
            s.env
                .iter()
                .find(|(k, _)| k == "SWITCHBOARD_RECORD_TOKEN")
                .map(|(_, v)| v.clone())
        })
        .expect("the pane's token")
}

fn item(session: &str, token: &str, call: switchboard_control::ItemCall) -> Body {
    Body::SessionItem {
        session: session.into(),
        token: token.into(),
        call,
    }
}

fn reply_text(reply: &Reply) -> &str {
    match reply {
        Reply::Text { text } => text,
        other => panic!("{other:?}"),
    }
}

/// A standing agent opens, lists, waits on and closes an item through
/// `session.item` with its own token; a repeated op is answered from the
/// log with the same key; a wrong token and a record that is not a
/// standing agent are refused.
#[test]
#[allow(clippy::too_many_lines)] // one life, read through in order
fn a_standing_agent_keeps_its_items_through_the_port() {
    use switchboard_control::{ItemCall, ItemOptionView};
    let host = FakeHost::default();
    let mut port = port_on(Loaded::default(), FakeOperations::default(), host.clone());
    let reply = call(
        &mut port,
        Request::new(
            "sn",
            Body::StandingNew {
                name: "ops".into(),
                agent: None,
                instructions: None,
                launch_flags: Vec::new(),
                remote_control: false,
            },
        ),
    );
    let session = made_id(&reply, RecordKind::Session);
    let token = last_token(&host);
    let open = ItemCall::Open {
        parent: None,
        title: "Merge the branch?".into(),
        body: String::new(),
        options: vec![ItemOptionView {
            word: "merge".into(),
            consequence: "it merges".into(),
            recommended: true,
        }],
        todo: false,
        links: vec![],
        detail: String::new(),
    };
    let first = call(
        &mut port,
        Request::new("i1", item(&session, &token, open.clone())),
    );
    assert_eq!(reply_text(&first), "D1");
    // The same op again: the logged reply, not a second item.
    let again = call(&mut port, Request::new("i1", item(&session, &token, open)));
    assert_eq!(again, first);
    let list = call(
        &mut port,
        Request::new(
            "l1",
            Body::SessionItems {
                session: session.clone(),
                token: token.clone(),
                filter: Some("open".into()),
            },
        ),
    );
    assert_eq!(reply_text(&list).lines().count(), 1, "{list:?}");
    assert!(
        reply_text(&list).starts_with("D1 [needs_answer]"),
        "{list:?}"
    );
    for (op, call_, want) in [
        (
            "i2",
            ItemCall::Answer {
                key: "d1".into(),
                words: "merge".into(),
            },
            "D1 answered \"merge\"; carry it out",
        ),
        (
            "i3",
            ItemCall::Wait {
                key: "D1".into(),
                due: None,
                event: Some("CI passes".into()),
                next: "merge".into(),
                authorized: true,
                note: None,
                ticket: None,
                host: None,
                what: None,
            },
            "D1 waiting",
        ),
        (
            "i4",
            ItemCall::Done {
                key: "D1".into(),
                note: Some("merged".into()),
            },
            "D1 done",
        ),
    ] {
        let reply = call(&mut port, Request::new(op, item(&session, &token, call_)));
        assert_eq!(reply_text(&reply), want, "{op}");
    }
    let read = call(
        &mut port,
        Request::new("r1", Body::StandingItems { name: "OPS".into() }),
    );
    let Reply::StandingItems { items } = read else {
        panic!("{read:?}")
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].state, "done");
    assert_eq!(items[0].history.len(), 5);

    // A wrong token.
    let refused = call(
        &mut port,
        Request::new(
            "i5",
            item(
                &session,
                "not-the-token",
                ItemCall::Note {
                    key: "D1".into(),
                    text: "x".into(),
                },
            ),
        ),
    );
    assert_eq!(refused, Reply::failed("token does not match"));
    // A session that is not a standing agent, with its own token.
    let Reply::Spaces { spaces } = call(&mut port, Request::new("q", Body::Spaces)) else {
        panic!("spaces")
    };
    let reply = call(
        &mut port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space: spaces[0].id.clone(),
                name: "p".into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let reply = call(&mut port, Request::new("se", session_new(&project, None)));
    let plain = made_id(&reply, RecordKind::Session);
    let plain_token = last_token(&host);
    let refused = call(
        &mut port,
        Request::new(
            "i6",
            item(
                &plain,
                &plain_token,
                ItemCall::Note {
                    key: "D1".into(),
                    text: "x".into(),
                },
            ),
        ),
    );
    assert_eq!(refused, Reply::failed("not a standing agent"));
    let missing = call(
        &mut port,
        Request::new(
            "r2",
            Body::StandingItems {
                name: "nobody".into(),
            },
        ),
    );
    assert_eq!(missing, Reply::failed("no such standing agent"));
}

fn items_read(session: &str, token: &str, read: switchboard_control::ItemRead) -> Body {
    Body::SessionItemsRead {
        session: session.into(),
        token: token.into(),
        read,
    }
}

/// A standing agent with a granted secret keeps a detail, amends an item
/// and reads it back with `show`, `list` and both exports over the
/// socket; the secret's value, put in the detail and in a quoted answer,
/// reaches none of them, nor `standing.items`. A wrong token is refused.
#[test]
#[allow(clippy::too_many_lines)] // one life, read through in order
fn a_standing_agent_reads_its_items_back_masked() {
    use switchboard_control::{ItemCall, ItemOptionView, ItemRead};
    let mut env = env_port();
    let port = &mut env.port;
    port.app.dispatch(AppAction::SetEnvSetup { open: true });
    for (op, body) in [
        (
            "up",
            Body::EnvSetUpsert {
                name: "dev".into(),
                vars: vec![],
                aws: None,
            },
        ),
        (
            "sec",
            Body::EnvSecretStore {
                set: "dev".into(),
                name: "API_KEY".into(),
                value: SECRET.into(),
            },
        ),
    ] {
        let reply = call(port, Request::new(op, body));
        assert!(matches!(reply, Reply::Persisted { .. }), "{op}: {reply:?}");
    }
    let reply = call(
        port,
        Request::new(
            "sn",
            Body::StandingNew {
                name: "ops".into(),
                agent: None,
                instructions: None,
                launch_flags: Vec::new(),
                remote_control: false,
            },
        ),
    );
    let session = made_id(&reply, RecordKind::Session);
    let token = last_token(&env.host);
    let granted = call(
        port,
        Request::new(
            "gr",
            Body::EnvGrant {
                project: None,
                session: Some(session.clone()),
                runner: false,
                set: "dev".into(),
                remove: false,
            },
        ),
    );
    assert!(!matches!(granted, Reply::Failed { .. }), "{granted:?}");

    let open = ItemCall::Open {
        parent: None,
        title: "Rotate the key?".into(),
        body: String::new(),
        options: vec![ItemOptionView {
            word: "rotate".into(),
            consequence: "a new key".into(),
            recommended: true,
        }],
        todo: false,
        links: vec![],
        detail: format!("## Why\n\nThe old key is {SECRET} and it leaked.\n"),
    };
    let opened = call(port, Request::new("i1", item(&session, &token, open)));
    assert_eq!(
        reply_text(&opened),
        "D1\ndetail stored: 55 characters",
        "{opened:?}"
    );
    let amended = call(
        port,
        Request::new(
            "i2",
            item(
                &session,
                &token,
                ItemCall::Amend {
                    key: "d1".into(),
                    title: Some("Rotate the API key?".into()),
                    body: None,
                    detail: None,
                    options: vec![],
                    recommend: None,
                },
            ),
        ),
    );
    assert_eq!(reply_text(&amended), "D1 amended: title");
    let answered = call(
        port,
        Request::new(
            "i3",
            item(
                &session,
                &token,
                ItemCall::Answer {
                    key: "D1".into(),
                    words: format!("rotate {SECRET} today"),
                },
            ),
        ),
    );
    assert!(!matches!(answered, Reply::Failed { .. }), "{answered:?}");

    let mut texts = Vec::new();
    for (op, read) in [
        ("r1", ItemRead::Show { key: "d1".into() }),
        (
            "r2",
            ItemRead::List {
                closed: false,
                since: None,
                search: Some("leaked".into()),
            },
        ),
        (
            "r3",
            ItemRead::Export {
                since: Some("2020-01-01".into()),
                json: false,
            },
        ),
        (
            "r4",
            ItemRead::Export {
                since: None,
                json: true,
            },
        ),
    ] {
        let reply = call(port, Request::new(op, items_read(&session, &token, read)));
        texts.push((op, reply_text(&reply).to_owned()));
    }
    let list = call(
        port,
        Request::new(
            "l1",
            Body::SessionItems {
                session: session.clone(),
                token: token.clone(),
                filter: None,
            },
        ),
    );
    texts.push(("list", reply_text(&list).to_owned()));
    let Reply::StandingItems { items } = call(
        port,
        Request::new("si", Body::StandingItems { name: "ops".into() }),
    ) else {
        panic!("standing.items");
    };
    texts.push(("standing.items", serde_json::to_string(&items).unwrap()));
    for (op, text) in &texts {
        assert!(!text.contains(SECRET), "{op}: {text}");
        assert!(text.contains("<API_KEY>"), "{op}: {text}");
    }
    let show = &texts[0].1;
    assert!(
        show.starts_with("D1 [needs_answer] Rotate the API key?\n"),
        "{show}"
    );
    assert!(
        show.contains(
            "owner's answer: typed \"rotate <API_KEY> today\" (as the agent recorded it)"
        ),
        "{show}"
    );
    assert!(
        show.contains("amended: title was \"Rotate the key?\""),
        "{show}"
    );
    assert!(
        show.ends_with("detail:\n## Why\n\nThe old key is <API_KEY> and it leaked."),
        "{show}"
    );
    assert!(
        texts[1].1.starts_with("D1 [needs_answer]"),
        "{:?}",
        texts[1]
    );
    assert!(texts[2].1.starts_with("# Items of ops\n"), "{:?}", texts[2]);
    let json: serde_json::Value = serde_json::from_str(&texts[3].1).expect("json");
    assert_eq!(json["agent"], "ops");
    assert_eq!(json["items"][0]["key"], "D1");

    // A bad date, and a wrong token.
    let bad = call(
        port,
        Request::new(
            "r5",
            items_read(
                &session,
                &token,
                ItemRead::Export {
                    since: Some("yesterday".into()),
                    json: false,
                },
            ),
        ),
    );
    assert!(matches!(bad, Reply::Failed { .. }), "{bad:?}");
    let refused = call(
        port,
        Request::new(
            "r6",
            items_read(
                &session,
                "not-the-token",
                ItemRead::Show { key: "D1".into() },
            ),
        ),
    );
    assert_eq!(refused, Reply::failed("token does not match"));
}

/// `standing.remove` leaves the agent's items file where it is, and an
/// agent made again under the same name reads it back: its open item is
/// listed and the next key follows the old ones. The name stays taken
/// through the remove's undo window, so the remake runs in a second app
/// on the same data directory, as it would after a restart.
#[test]
fn a_removed_standing_agent_keeps_its_items_for_one_remade_under_its_name() {
    use switchboard::adapters::items::ItemFiles;
    use switchboard_control::ItemCall;
    let data = tempfile::tempdir().expect("data dir");
    let start = |host: &FakeHost| {
        port_from(
            Services {
                host: std::sync::Arc::new(host.clone()),
                items: Box::new(ItemFiles::new(data.path())),
                ..fakes::services()
            },
            FakeOperations::default(),
        )
    };
    let standing_new = |op: &str| {
        Request::new(
            op,
            Body::StandingNew {
                name: "ops".into(),
                agent: None,
                instructions: None,
                launch_flags: Vec::new(),
                remote_control: false,
            },
        )
    };
    let todo = || ItemCall::Open {
        parent: None,
        title: "Renew the domain".into(),
        body: String::new(),
        options: vec![],
        todo: true,
        links: vec![],
        detail: String::new(),
    };
    let host = FakeHost::default();
    let mut port = start(&host);
    let reply = call(&mut port, standing_new("sn1"));
    let session = made_id(&reply, RecordKind::Session);
    let token = last_token(&host);
    let opened = call(
        &mut port,
        Request::new("i1", item(&session, &token, todo())),
    );
    assert_eq!(reply_text(&opened), "D1");
    let file = data.path().join("standing-items").join("ops.json");
    let before = std::fs::read(&file).expect("the items file");

    let removed = call(
        &mut port,
        Request::new(
            "rm",
            Body::StandingRemove {
                session: session.clone(),
            },
        ),
    );
    assert!(!matches!(removed, Reply::Failed { .. }), "{removed:?}");
    drop(port);
    assert_eq!(
        std::fs::read(&file).expect("still there after the remove"),
        before
    );

    let host = FakeHost::default();
    let mut port = start(&host);
    let reply = call(&mut port, standing_new("sn2"));
    let remade = made_id(&reply, RecordKind::Session);
    assert_ne!(remade, session);
    let token = last_token(&host);
    let list = call(
        &mut port,
        Request::new(
            "l1",
            Body::SessionItems {
                session: remade.clone(),
                token: token.clone(),
                filter: Some("open".into()),
            },
        ),
    );
    assert!(reply_text(&list).starts_with("D1 [owner_todo]"), "{list:?}");
    let next = call(&mut port, Request::new("i2", item(&remade, &token, todo())));
    assert_eq!(reply_text(&next), "D2");
}

/// `standing.new` carries the Remote Control request onto the record,
/// `standing.remote-control` changes it, and Codex is refused with the
/// reason in the reply.
#[test]
fn a_standing_agents_remote_control_is_set_through_the_port() {
    let host = FakeHost::default();
    let mut port = port_on(Loaded::default(), FakeOperations::default(), host);
    let standing_new = |op: &str, name: &str, agent, remote_control| {
        Request::new(
            op,
            Body::StandingNew {
                name: name.into(),
                agent,
                instructions: None,
                launch_flags: Vec::new(),
                remote_control,
            },
        )
    };
    let reply = call(&mut port, standing_new("sn", "ops", None, true));
    let session = made_id(&reply, RecordKind::Session);
    let asked = |port: &Port| {
        port.app
            .core()
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| s.id.0.to_string() == session)
            .and_then(|s| s.standing.as_ref())
            .map(|s| s.remote_control)
    };
    assert_eq!(asked(&port), Some(true));
    let off = call(
        &mut port,
        Request::new(
            "rc",
            Body::StandingRemoteControl {
                session: session.clone(),
                on: false,
            },
        ),
    );
    assert!(!matches!(off, Reply::Failed { .. }), "{off:?}");
    assert_eq!(asked(&port), Some(false));

    let codex = call(
        &mut port,
        standing_new(
            "sc",
            "rev",
            Some(switchboard_control::AgentKind::Codex),
            true,
        ),
    );
    assert!(
        matches!(&codex, Reply::Failed { reason } if reason.contains("Claude Code agents only")),
        "{codex:?}"
    );
}
