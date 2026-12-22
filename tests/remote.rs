//! The remote port end to end inside one process: the real TLS listener
//! on a loopback port, a pinned client on a thread, the app with fakes
//! answering on its "frame". What a device relies on is checked here:
//! `/info` to anyone and nothing else, pairing inside the window with
//! the host's own key, a token that reads every view, revocation and
//! scope from the dialog's side, the allowlist, the bounds, and a
//! screen with the project's secret values named rather than shown.

// Tests assert emptiness with `assert!` throughout.
#![allow(clippy::assert_is_empty)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use switchboard::SwitchboardApp;
use switchboard::adapters::fakes::{
    self, FakeAdvertiser, FakeDispatch, FakeHost, FakeOperations, FakeRemoteStore, FakeSecrets,
    FakeTranscripts, FakeWorking, MemoryStore,
};
use switchboard::adapters::remote::{
    self, MAX_UNAUTHENTICATED, MAX_UNAUTHENTICATED_PER_SOURCE, pinned_client,
};
use switchboard::app::Services;
use switchboard::content::ContentKey;
use switchboard::core::{AppAction, Ask, RecordId, RemoteKeyProblem, SpaceId};
use switchboard::ports::changes::WorkingChanges;
use switchboard::ports::events::{EventKind, SessionEvent};
use switchboard::ports::host::{HostId, HostStatus, Liveness as HostLiveness};
use switchboard::ports::remote::{Identity, Listen, PairedDevice, Scope};
use switchboard::ports::transcript::{Conversation, Turn};
use switchboard_control::{
    Body, Client, Launch, Made, Pin, PinTarget, RecordKind, Rect, Reply, Request, SessionKind,
};
use tungstenite::client::IntoClientRequest as _;

struct Port {
    app: SwitchboardApp,
    addr: SocketAddr,
    client: Arc<ClientConfig>,
    control: PathBuf,
    host: FakeHost,
    secrets: FakeSecrets,
    remote: FakeRemoteStore,
    advertiser: FakeAdvertiser,
    transcripts: FakeTranscripts,
    _dir: tempfile::TempDir,
}

/// A started app with the remote port on a free loopback port and the
/// control socket beside it (the tests make records through the latter).
fn port() -> Port {
    port_with(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
    )
}

fn port_with(host: FakeHost, secrets: FakeSecrets, remote: FakeRemoteStore) -> Port {
    port_built(host, secrets, remote, FakeDispatch::default())
}

/// A port whose Dispatch runner answers `status`, which the app is
/// handed as its last poll.
fn port_dispatching(status: switchboard::ports::dispatch::Status) -> Port {
    use switchboard::ports::dispatch::EventView;
    let mut port = port_built(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        FakeDispatch {
            status: Some(status.clone()),
            artifacts: [(NOTES_PATH.into(), "Found it: one file each.\n".to_owned())]
                .into_iter()
                .collect(),
            events: vec![
                EventView {
                    seq: 1,
                    at_ms: 3,
                    stage: "investigate".into(),
                    kind: "stage".into(),
                    text: "queued → investigate".into(),
                    ..EventView::default()
                },
                EventView {
                    seq: 2,
                    at_ms: 3,
                    stage: "investigate".into(),
                    kind: "attempt-started".into(),
                    text: "root #1 agent".into(),
                    attempt: Some(("investigate".into(), 1)),
                    ..EventView::default()
                },
            ],
            ..FakeDispatch::default()
        },
    );
    port.app.dispatch(AppAction::DispatchStatus(Some(status)));
    port
}

fn port_built(
    host: FakeHost,
    secrets: FakeSecrets,
    remote: FakeRemoteStore,
    dispatch: FakeDispatch,
) -> Port {
    port_working(
        host,
        secrets,
        remote,
        dispatch,
        Arc::new(FakeWorking::default()),
    )
}

/// A port whose working copy reads as `working` says.
fn port_working(
    host: FakeHost,
    secrets: FakeSecrets,
    remote: FakeRemoteStore,
    dispatch: FakeDispatch,
    working: Arc<dyn WorkingChanges>,
) -> Port {
    port_full(
        host,
        secrets,
        remote,
        dispatch,
        working,
        Box::new(fakes::FakeRoundFiles),
    )
}

/// A port whose round files are `round_files`: the disk, for a test
/// that lists a plan review's rounds.
fn port_full(
    host: FakeHost,
    secrets: FakeSecrets,
    remote: FakeRemoteStore,
    dispatch: FakeDispatch,
    working: Arc<dyn WorkingChanges>,
    round_files: Box<dyn switchboard::ports::round_files::RoundFiles>,
) -> Port {
    let advertiser = FakeAdvertiser::default();
    let transcripts = FakeTranscripts::default();
    let services = Services {
        secrets: std::sync::Arc::new(secrets.clone()),
        host: Arc::new(host.clone()),
        remote: Box::new(remote.clone()),
        advertiser: Box::new(advertiser.clone()),
        operations: Box::new(FakeOperations::default()),
        transcripts: Arc::new(transcripts.clone()),
        dispatch: Some(Box::new(dispatch)),
        working,
        round_files,
        ..fakes::services()
    };
    let mut app = SwitchboardApp::with_services(services);
    // The editors a draft is read from save through a fake dialog.
    app.ui_state.prompt_boxes.native = false;
    app.start();
    let dir = tempfile::Builder::new()
        .prefix("sbr")
        .tempdir_in("/tmp")
        .expect("temp dir");
    let control = app.listen_at(dir.path(), || {}).expect("control socket");
    app.set_remote_port_override(Some(0));
    let addr = app.listen_remote(|| {}).expect("remote port");
    let spki = remote
        .state()
        .identity
        .as_ref()
        .unwrap()
        .spki_sha256
        .clone();
    Port {
        app,
        addr,
        client: pinned_client(&spki).unwrap(),
        control,
        host,
        secrets,
        remote,
        advertiser,
        transcripts,
        _dir: dir,
    }
}

/// A conversation of `n` turns; the last answer names a token.
fn conversation(n: usize) -> Conversation {
    let mut c = Conversation {
        title: Some("explain-repo".into()),
        model: Some("claude-fable-5-1".into()),
        branch: Some("main".into()),
        ..Conversation::default()
    };
    for i in 1..=n {
        c.turns.push(Turn {
            n: i,
            user: format!("prompt {i}"),
            final_text: if i == n {
                "the token is tok-5e3cr3t".into()
            } else {
                format!("answer {i}")
            },
            assistant_msgs: 1,
            activity: vec![switchboard::ports::transcript::Activity {
                kind: switchboard::ports::transcript::ActivityKind::Tool,
                line: "Read README.md".into(),
                at: None,
                error: false,
                detail: Some(switchboard::ports::transcript::ToolDetail {
                    name: "Read".into(),
                    input: r#"{"file_path": "README.md"}"#.into(),
                    result: "# Switchboard\n".repeat(i * 40),
                    path: None,
                }),
                text: None,
            }],
            tools: 1,
            ..Turn::default()
        });
    }
    c
}

/// The browser test's Markdown conversation: a first turn with a
/// heading, a nested list, a fenced block with a long line, a wide
/// table, markup and a `javascript:` link; a second over
/// `TURN_BYTES_CAP` that opens a fence early, so the host keeps only
/// its end, inside the fence; and a third with a long-lined code block.
/// `grown` adds a step to the first turn and a line to the third's
/// block, as a working session would.
fn markdown_conversation(grown: bool) -> Conversation {
    use std::fmt::Write as _;
    let wide = "x".repeat(300);
    let columns = (1..=8)
        .map(|i| format!("column {i} heading"))
        .collect::<Vec<_>>();
    let first = format!(
        "## A heading\n\nSome *emphasis*, **strong** and `code`.\n\n\
         - outer item\n  - inner item\n- second item\n\n\
         ```rust\nlet first = \"{wide}\";\n```\n\n\
         | {} |\n|{}\n| {} |\n\n\
         <script>window.__pwned=1</script>\n\n\
         {MARKUP_IMG}\n\n\
         [run me](javascript:window.__pwned=1) and [a page](https://example.invalid/page)",
        columns.join(" | "),
        "---|".repeat(columns.len()),
        columns
            .iter()
            .map(|_| "a long table cell")
            .collect::<Vec<_>>()
            .join(" | "),
    );
    // Every line is over 20 bytes, so the answer alone passes the cap.
    let mut block = String::new();
    for i in 1..=switchboard::content::TURN_BYTES_CAP / 20 {
        let _ = writeln!(block, "line {i} of the long block");
    }
    let cut = format!("Before the block.\n\n```text\n{block}```\nafter the block");
    let mut block = format!("let third = \"{wide}\";\n");
    if grown {
        block.push_str("let grown = true;\n");
    }
    let third = format!("The last answer.\n\n```\n{block}```");
    let step = |line: &str| switchboard::ports::transcript::Activity {
        kind: switchboard::ports::transcript::ActivityKind::Tool,
        line: line.into(),
        at: None,
        error: false,
        detail: None,
        text: None,
    };
    let mut c = Conversation {
        title: Some("markdown".into()),
        model: Some("claude-fable-5-1".into()),
        branch: Some("main".into()),
        ..Conversation::default()
    };
    for (n, final_text) in [first, cut, third].into_iter().enumerate() {
        let mut activity = vec![step("Read README.md")];
        if grown && n == 0 {
            activity.push(step("Read web/app.js"));
        }
        c.turns.push(Turn {
            n: n + 1,
            user: format!("markdown prompt {}", n + 1),
            final_text,
            assistant_msgs: 1,
            tools: activity.len(),
            activity,
            ..Turn::default()
        });
    }
    c
}

/// Launch the session so the fake agent launcher binds a Claude Code
/// handle to it (the transcript fake serves every handle).
fn launched(port: &mut Port, session: &str) -> RecordId {
    let id = RecordId(uuid::Uuid::parse_str(session).unwrap());
    port.app.dispatch(AppAction::ReturnToSession(id));
    port.app.poll_now();
    id
}

/// A command session with its first run opened, and the run's log
/// written with `text`.
fn command_with_run(port: &mut Port, project: &str, text: &str) -> (String, RecordId) {
    let session = new_command(port, project, "build");
    let id = launched(port, &session);
    write_last_log(port, id, text);
    (session, id)
}

/// A command session named `name` that has never run.
fn new_command(port: &mut Port, project: &str, name: &str) -> String {
    let reply = control(
        port,
        Request::new(
            format!("cmd-{name}"),
            Body::SessionNew {
                project: project.to_owned(),
                name: name.into(),
                session_kind: SessionKind::Command,
                cwd: PathBuf::from("/tmp"),
                launch: Launch::Command {
                    command: "make".into(),
                    shell: "sh".into(),
                },
                prompt: None,
                notes: String::new(),
                env: std::collections::BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        ),
    );
    made_id(&reply, RecordKind::Session)
}

/// Write `text` as the log of `id`'s last run.
fn write_last_log(port: &Port, id: RecordId, text: &str) {
    let run = port
        .app
        .core()
        .session(id)
        .unwrap()
        .runs
        .last()
        .unwrap()
        .log
        .clone();
    let dir =
        switchboard::adapters::scrollback::scrollback_dir(&fakes::services().store.data_dir());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(run), text).unwrap();
}

/// Make the fake host list `id`'s pane as exited with `code`, so the
/// next poll closes its open run with that code.
fn exited(port: &mut Port, id: RecordId, code: i32) {
    let pane = HostId(id.host_name());
    let mut host = port.host.state();
    host.statuses.retain(|s| s.id != pane);
    host.statuses.push(HostStatus {
        id: pane,
        liveness: HostLiveness::Exited { code: Some(code) },
        cwd: None,
        last_activity: None,
        title: None,
    });
}

/// A command run twice, the first run exiting 2 and the second 0 with
/// a file found, each with its own log.
fn finished_command(port: &mut Port, project: &str) -> RecordId {
    let session = new_command(port, project, "finished build");
    let id = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    for (code, text) in [(2, "first run failed\n"), (0, "second run ok\n")] {
        port.app.dispatch(AppAction::ReturnToSession(id));
        write_last_log(port, id, text);
        exited(port, id, code);
        port.app.poll_now();
    }
    port.app.dispatch(AppAction::ArtifactsFound {
        id,
        n: 2,
        paths: vec![PathBuf::from("/tmp/out/report.txt")],
    });
    id
}

/// A command whose pane runs, showing `screen`, its run open.
fn running_command(port: &mut Port, project: &str, screen: &str) -> RecordId {
    let session = new_command(port, project, "live build");
    let id = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    port.app.dispatch(AppAction::ReturnToSession(id));
    write_last_log(port, id, "log text\n");
    running(port, &session, screen);
    id
}

/// One HTTP request over a fresh pinned TLS connection: the status and
/// the body.
fn http(
    addr: SocketAddr,
    config: &Arc<ClientConfig>,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &str,
) -> std::io::Result<(u16, String)> {
    let tcp = TcpStream::connect(addr)?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    let conn = ClientConnection::new(
        Arc::clone(config),
        ServerName::try_from("localhost").unwrap(),
    )
    .map_err(std::io::Error::other)?;
    let mut s = StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock)?;
    }
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    s.flush()?;
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let status: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, line.clone()))?;
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some(v) = h.strip_prefix("Content-Length:") {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut out = vec![0; length];
    reader.read_exact(&mut out)?;
    Ok((status, String::from_utf8_lossy(&out).into_owned()))
}

/// A request from a client thread, served by the app on this thread.
fn call(
    port: &mut Port,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &str,
) -> (u16, serde_json::Value) {
    let addr = port.addr;
    let config = Arc::clone(&port.client);
    let (method, path, bearer, body) = (
        method.to_owned(),
        path.to_owned(),
        bearer.map(str::to_owned),
        body.to_owned(),
    );
    let client =
        std::thread::spawn(move || http(addr, &config, &method, &path, bearer.as_deref(), &body));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !client.is_finished() {
        assert!(std::time::Instant::now() < deadline, "no reply");
        port.app.serve_pending();
        std::thread::sleep(Duration::from_millis(2));
    }
    let (status, text) = client.join().unwrap().expect("http");
    let value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    (status, value)
}

fn get(port: &mut Port, path: &str, bearer: Option<&str>) -> (u16, serde_json::Value) {
    call(port, "GET", path, bearer, "")
}

/// The error code of a refusal.
fn code(value: &serde_json::Value) -> &str {
    value["error"]["code"].as_str().unwrap_or("")
}

/// One call on the control socket, for making records.
fn control(port: &mut Port, request: Request) -> Reply {
    let path = port.control.clone();
    let client = std::thread::spawn(move || {
        let mut client = Client::connect(&path).expect("connect");
        client.call(&request).expect("reply")
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !client.is_finished() {
        assert!(std::time::Instant::now() < deadline, "no reply");
        port.app.serve_pending();
        std::thread::sleep(Duration::from_millis(2));
    }
    client.join().unwrap()
}

fn made_id(reply: &Reply, kind: RecordKind) -> String {
    reply
        .made()
        .iter()
        .find(|m: &&Made| m.kind == kind)
        .unwrap_or_else(|| panic!("no {kind:?} in {reply:?}"))
        .id
        .clone()
}

/// A space, a project in it, and a session in that, with `notes`.
fn seed(port: &mut Port, notes: &str) -> (String, String, String) {
    seed_at(port, notes, std::path::Path::new("/tmp"))
}

/// [`seed`], with the project and the session at `root`.
fn seed_at(port: &mut Port, notes: &str, root: &std::path::Path) -> (String, String, String) {
    let reply = control(
        port,
        Request::new("sp", Body::SpaceNew { name: "D".into() }),
    );
    let space = made_id(&reply, RecordKind::Space);
    let reply = control(
        port,
        Request::new(
            "pj",
            Body::ProjectAdd {
                space: space.clone(),
                name: "#1".into(),
                root: root.to_path_buf(),
            },
        ),
    );
    let project = made_id(&reply, RecordKind::Project);
    let reply = control(
        port,
        Request::new(
            "se",
            Body::SessionNew {
                project: project.clone(),
                name: "investigator".into(),
                session_kind: SessionKind::Claude,
                cwd: root.to_path_buf(),
                launch: Launch::Shell,
                prompt: None,
                notes: notes.into(),
                env: std::collections::BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        ),
    );
    let session = made_id(&reply, RecordKind::Session);
    // The host lists no pane for it: a session that is not running.
    port.app.poll_now();
    (space, project, session)
}

/// Another session named `name` in `project`: its id.
fn add_session(port: &mut Port, project: &str, name: &str, kind: SessionKind) -> String {
    let reply = control(
        port,
        Request::new(
            format!("se-{name}"),
            Body::SessionNew {
                project: project.into(),
                name: name.into(),
                session_kind: kind,
                cwd: PathBuf::from("/tmp"),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: std::collections::BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        ),
    );
    made_id(&reply, RecordKind::Session)
}

/// Open the pairing window with `code` and pair as `name`: the token.
fn pair(port: &mut Port, code: &str, scope: Scope, name: &str) -> String {
    pair_marked(port, code, scope, name, false)
}

/// `pair`, with the window's agent mark set to `agent`.
fn pair_marked(port: &mut Port, code: &str, scope: Scope, name: &str, agent: bool) -> String {
    port.app.dispatch(AppAction::OpenPairing {
        code: code.into(),
        scope,
        agent,
    });
    let spki = port
        .remote
        .state()
        .identity
        .as_ref()
        .unwrap()
        .spki_sha256
        .clone();
    let body = serde_json::json!({ "code": code, "device_name": name, "spki_sha256": spki });
    let (status, reply) = call(port, "POST", "/api/v1/pair", None, &body.to_string());
    assert_eq!(status, 200, "{reply}");
    reply["body"]["token"].as_str().unwrap().to_owned()
}

/// A pairing may ask for a scope: it gets the narrower of that and the
/// window's, an unknown word reads as `read`, and no field keeps the
/// window's. The agent mark stays as the window set it.
#[test]
fn a_pairing_asks_for_a_narrower_scope_and_never_gets_a_wider_one() {
    let cases = [
        (Scope::Control, None, "control"),
        (Scope::Control, Some("read"), "read"),
        (Scope::Control, Some("control"), "control"),
        (Scope::Control, Some("admin"), "read"),
        (Scope::Read, Some("control"), "read"),
        (Scope::Read, None, "read"),
    ];
    for (window, asked, granted) in cases {
        let mut port = port();
        port.app.dispatch(AppAction::OpenPairing {
            code: "ABCD2345".into(),
            scope: window,
            agent: true,
        });
        let spki = port
            .remote
            .state()
            .identity
            .as_ref()
            .unwrap()
            .spki_sha256
            .clone();
        let mut body =
            serde_json::json!({ "code": "ABCD2345", "device_name": "desk", "spki_sha256": spki });
        if let Some(asked) = asked {
            body["scope"] = asked.into();
        }
        let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &body.to_string());
        assert_eq!(status, 200, "{reply}");
        assert_eq!(
            reply["body"]["scope"], granted,
            "{window:?} asked {asked:?}"
        );
        let device = port.remote.state().devices.last().cloned().unwrap();
        assert_eq!(device.scope.word(), granted);
        assert!(device.agent, "the window's mark stays");
    }
}

#[test]
fn info_is_served_to_anyone_and_every_other_read_is_refused_unpaired() {
    let mut port = port();
    let (status, info) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200, "{info}");
    let identity = port.remote.state().identity.clone().unwrap();
    let body = &info["body"];
    assert_eq!(body["server_id"], identity.server_id.to_string());
    assert_eq!(body["server_name"], identity.server_name);
    assert_eq!(body["spki_sha256"], identity.spki_sha256);
    assert_eq!(body["protocol"], 1);
    assert_eq!(body["pairing_open"], false);
    assert_eq!(body["limits"]["screen_lines"], 200);
    assert!(info["epoch"].is_string());
    assert_eq!(info["revision"], 0);
    assert!(
        !info.to_string().contains("remote-key"),
        "no key material in /info"
    );

    for path in [
        "/api/v1/projects",
        "/api/v1/spaces",
        "/api/v1/waiting",
        "/api/v1/sessions/x",
    ] {
        let (status, reply) = get(&mut port, path, None);
        assert_eq!(
            (status, code(&reply)),
            (401, "unauthorized"),
            "{path}: {reply}"
        );
        let (status, reply) = get(&mut port, path, Some("not-a-token"));
        assert_eq!(
            (status, code(&reply)),
            (401, "unauthorized"),
            "{path}: {reply}"
        );
    }
    let (status, reply) = get(&mut port, "/other", None);
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/pair",
        None,
        r#"{"code":"AAAAAAAA","spki_sha256":"x"}"#,
    );
    assert_eq!((status, code(&reply)), (403, "pairing_closed"), "{reply}");
}

#[test]
fn a_pairing_inside_the_window_gives_a_token_that_reads_every_view() {
    let mut port = port();
    let (space, project, session) = seed(&mut port, "ticket 1");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    assert_eq!(token.len(), 43);
    assert!(port.app.core().pairing().is_none(), "the code is spent");
    {
        let saved = port.remote.state();
        assert_eq!(saved.devices.len(), 1);
        assert_eq!(saved.devices[0].name, "Vision Pro");
        assert_eq!(saved.devices[0].scope, Scope::Read);
        assert_eq!(saved.devices[0].token_sha256, remote::token_sha256(&token));
        let text = serde_json::to_string(&saved.devices).unwrap();
        assert!(!text.contains(&token), "the token itself is never stored");
    }
    let t = Some(token.as_str());
    let (status, reply) = get(&mut port, "/api/v1/projects", t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["projects"][0]["id"], project);
    assert!(reply["epoch"].is_string());
    let (status, reply) = get(&mut port, &format!("/api/v1/projects?space={space}"), t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["projects"].as_array().unwrap().len(), 1);
    let (status, reply) = get(&mut port, "/api/v1/spaces", t);
    assert_eq!(status, 200, "{reply}");
    assert!(
        reply["body"]["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == space)
    );
    let (status, reply) = get(&mut port, &format!("/api/v1/spaces/{space}/sets"), t);
    assert_eq!(status, 200, "{reply}");
    assert!(reply["body"]["sets"].is_array());
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/projects/{project}/sessions"),
        t,
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["sessions"][0]["id"], session);
    assert_eq!(reply["body"]["sessions"][0]["notes"], "ticket 1");
    let (status, reply) = get(&mut port, &format!("/api/v1/sessions/{session}"), t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["session"]["name"], "investigator");
    let (status, reply) = get(&mut port, "/api/v1/waiting", t);
    assert_eq!(status, 200, "{reply}");
    assert!(reply["body"]["sessions"].is_array());
    let (status, reply) = get(&mut port, &format!("/api/v1/sessions/{session}/screen"), t);
    assert_eq!(
        (status, code(&reply)),
        (400, "failed"),
        "not running: {reply}"
    );
    let (status, reply) = get(&mut port, "/api/v1/sessions/not-a-uuid", t);
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/sessions/{}", uuid::Uuid::nil()),
        t,
    );
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
    let (status, reply) = get(&mut port, "/api/v1/info", t);
    assert_eq!(status, 200, "{reply}");
    assert!(
        port.app.core().devices()[0].last_seen.is_some(),
        "an authenticated request marks the device seen"
    );
}

/// A working set made through the control port is read whole with its
/// pins through `/sets/{id}`, found across the spaces.
#[test]
fn a_set_is_read_by_its_id_across_spaces() {
    let mut port = port();
    let (space, _, session) = seed(&mut port, "");
    let reply = control(
        &mut port,
        Request::new(
            "st",
            Body::SetNew {
                space: space.clone(),
                name: "Deploy".into(),
            },
        ),
    );
    let set = made_id(&reply, RecordKind::Set);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let (status, reply) = get(&mut port, &format!("/api/v1/sets/{set}"), Some(&token));
    assert_eq!(status, 200, "{reply}");
    let view = &reply["body"]["sets"][0];
    assert_eq!(view["id"], set);
    assert_eq!(view["name"], "Deploy");
    assert!(view["items"].is_array(), "{view}");
    assert_ne!(session, "");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/sets/{}", uuid::Uuid::nil()),
        Some(&token),
    );
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
}

#[test]
fn a_pairing_with_another_hosts_key_or_the_wrong_code_counts_and_three_lock_the_address_out() {
    let mut port = port();
    port.app.dispatch(AppAction::OpenPairing {
        code: "ABCD2345".into(),
        scope: Scope::Read,
        agent: false,
    });
    let spki = port
        .remote
        .state()
        .identity
        .as_ref()
        .unwrap()
        .spki_sha256
        .clone();
    let (status, info) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200);
    assert_eq!(info["body"]["pairing_open"], true);
    // The right code through a substituted certificate: refused.
    let relayed = serde_json::json!({ "code": "ABCD2345", "device_name": "x", "spki_sha256": "ff".repeat(32) });
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/pair",
        None,
        &relayed.to_string(),
    );
    assert_eq!((status, code(&reply)), (403, "wrong_key"), "{reply}");
    assert_eq!(port.app.core().pairing().unwrap().failures, 1);
    let wrong = serde_json::json!({ "code": "ZZZZZZZZ", "device_name": "x", "spki_sha256": spki });
    let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &wrong.to_string());
    assert_eq!((status, code(&reply)), (403, "wrong_code"), "{reply}");
    let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, "not json");
    assert_eq!((status, code(&reply)), (400, "bad_request"), "{reply}");
    assert_eq!(
        port.app.core().pairing().unwrap().failures,
        2,
        "a bad body is not an attempt"
    );
    let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &wrong.to_string());
    assert_eq!((status, code(&reply)), (403, "wrong_code"), "{reply}");
    let window = port
        .app
        .core()
        .pairing()
        .expect("three failures leave the window open")
        .clone();
    let locked: Vec<_> = window.locked().map(|s| (s.ip, s.failures)).collect();
    assert_eq!(locked, vec![(IpAddr::from([127, 0, 0, 1]), 3)]);
    // The right code, from the locked address.
    let right = serde_json::json!({ "code": "abcd2345", "device_name": "x", "spki_sha256": spki });
    let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &right.to_string());
    assert_eq!((status, code(&reply)), (403, "pairing_locked"), "{reply}");
    assert!(port.remote.state().devices.is_empty());
    assert!(port.app.core().devices().is_empty());
    let (status, info) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200);
    assert_eq!(info["body"]["pairing_open"], true, "still open for others");
}

/// A body with no key never saw the QR: it is refused without
/// spending an attempt, so empty knocks cannot lock an address out.
#[test]
fn a_pair_body_with_no_key_is_refused_and_not_counted() {
    let mut port = port();
    port.app.dispatch(AppAction::OpenPairing {
        code: "ABCD2345".into(),
        scope: Scope::Read,
        agent: false,
    });
    for body in [
        serde_json::json!({}),
        serde_json::json!({ "code": "ZZZZZZZZ", "spki_sha256": "  " }),
        serde_json::json!({ "code": "ZZZZZZZZ", "spki_sha256": 7 }),
    ] {
        let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &body.to_string());
        assert_eq!((status, code(&reply)), (400, "bad_request"), "{reply}");
    }
    let window = port.app.core().pairing().unwrap();
    assert_eq!(window.failures, 0);
    assert!(window.sources.is_empty());
}

/// Reopening pairing clears a lockout: the owner's own mistyped codes
/// cost them a reopen, no more.
#[test]
fn reopening_pairing_lets_a_locked_address_pair() {
    let mut port = port();
    let open = |port: &mut Port| {
        port.app.dispatch(AppAction::OpenPairing {
            code: "ABCD2345".into(),
            scope: Scope::Read,
            agent: false,
        });
    };
    open(&mut port);
    let spki = port
        .remote
        .state()
        .identity
        .as_ref()
        .unwrap()
        .spki_sha256
        .clone();
    let wrong = serde_json::json!({ "code": "ZZZZZZZZ", "device_name": "x", "spki_sha256": spki });
    for _ in 0..3 {
        let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &wrong.to_string());
        assert_eq!((status, code(&reply)), (403, "wrong_code"), "{reply}");
    }
    let right = serde_json::json!({ "code": "ABCD2345", "device_name": "x", "spki_sha256": spki });
    let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &right.to_string());
    assert_eq!((status, code(&reply)), (403, "pairing_locked"), "{reply}");
    open(&mut port);
    let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &right.to_string());
    assert_eq!(status, 200, "{reply}");
    assert_eq!(port.app.core().devices().len(), 1);
}

#[test]
fn a_consumed_code_is_refused_and_the_window_grants_its_scope() {
    let mut port = port();
    let token = pair(&mut port, "ABCD2345", Scope::Control, "Pad");
    assert_eq!(port.app.core().devices()[0].scope, Scope::Control);
    let spki = port
        .remote
        .state()
        .identity
        .as_ref()
        .unwrap()
        .spki_sha256
        .clone();
    let again = serde_json::json!({ "code": "ABCD2345", "device_name": "y", "spki_sha256": spki });
    let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, &again.to_string());
    assert_eq!((status, code(&reply)), (403, "pairing_closed"), "{reply}");
    assert_eq!(port.app.core().devices().len(), 1);
    // The code is matched case-insensitively: it is typed by hand.
    let token2 = pair(&mut port, "wxyz6789", Scope::Read, "Phone");
    assert_ne!(token, token2);
    assert_eq!(port.app.core().devices().len(), 2);
}

#[test]
fn revoke_and_a_scope_change_take_effect_on_the_next_request() {
    let mut port = port();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let id = port.app.core().devices()[0].id;
    let (status, _) = get(&mut port, "/api/v1/spaces", Some(&token));
    assert_eq!(status, 200);
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Control,
    });
    assert_eq!(
        port.remote.state().devices[0].scope,
        Scope::Control,
        "saved"
    );
    port.app.dispatch(AppAction::RevokeDevice(id));
    assert!(port.remote.state().devices.is_empty(), "saved");
    let (status, reply) = get(&mut port, "/api/v1/spaces", Some(&token));
    assert_eq!((status, code(&reply)), (401, "unauthorized"), "{reply}");
}

/// Nothing a device sends changes the host in this milestone, and what
/// is not on the table is refused by name, before translation.
#[test]
fn the_allowlist_refuses_everything_else_with_no_side_effect() {
    let mut port = port();
    let (_, project, session) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Control, "Pad");
    let t = Some(token.as_str());
    for (method, path) in [
        ("POST", format!("/api/v1/sessions/{session}/kill")),
        ("POST", format!("/api/v1/sessions/{session}/notes")),
        ("GET", format!("/api/v1/sessions/{session}/env")),
        ("GET", "/api/v1/env/resolve".into()),
        ("DELETE", format!("/api/v1/projects/{project}")),
        ("DELETE", format!("/api/v1/sessions/{session}")),
        ("GET", "/api/v2/projects".into()),
    ] {
        let (status, reply) = call(&mut port, method, &path, t, r#"{"text":"hi"}"#);
        assert_eq!(
            (status, code(&reply)),
            (404, "not_found"),
            "{method} {path}: {reply}"
        );
    }
    // A file the project does not hold is refused by name, with
    // nothing read.
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/projects/{project}/files/no-such-file.md"),
        t,
    );
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    port.app.settle_host();
    assert!(
        port.host.state().written.is_empty(),
        "nothing reached a pane"
    );
    assert_eq!(
        port.app
            .core()
            .session(RecordId(uuid::Uuid::parse_str(&session).unwrap()))
            .unwrap()
            .notes,
        ""
    );
}

/// Make the fake host list `session` as a running Claude pane showing
/// `screen`.
fn running(port: &mut Port, session: &str, screen: &str) {
    let record = RecordId(uuid::Uuid::parse_str(session).unwrap());
    let pane = HostId(record.host_name());
    port.host.state().statuses.push(HostStatus {
        id: pane.clone(),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    port.host.state().snapshots.insert(pane, screen.into());
    port.app.poll_now();
}

/// A session's draft is its Prompt Box editor on the host (§4.5): a
/// device's speech events land in it as the host's recognizer's do,
/// utterance by utterance, the editor's tools work on it, and `send`
/// takes its text to the pane under the device's op and clears it.
/// Any paired device reads it; only the control scope changes it.
#[test]
#[allow(clippy::too_many_lines)]
fn a_draft_is_the_sessions_editor_fed_by_dictation_and_worked_by_its_tools() {
    let mut port = port();
    let (_, project, session) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let draft = format!("/api/v1/sessions/{session}/draft");
    let dictation = format!("/api/v1/sessions/{session}/dictation");

    let (status, reply) = get(&mut port, &draft, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["draft"]["text"], "");
    assert_eq!(reply["body"]["draft"]["status"], "idle");
    assert_eq!(reply["body"]["draft"]["can_undo"], false);
    assert_eq!(reply["body"]["draft"]["ai"], false);
    let (status, reply) = call(
        &mut port,
        "POST",
        &dictation,
        t,
        r#"{"session":7,"events":[]}"#,
    );
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    let (status, reply) = call(&mut port, "POST", &draft, t, r#"{"action":"undo"}"#);
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");

    let id = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Control,
    });
    let s = subscribe(&mut port, &token);
    let _hello = next_frame(&mut port, &s, 5);

    // An utterance revises in place and commits on its final; the
    // next one goes after it, spaced by the editor.
    let (status, reply) = call(
        &mut port,
        "POST",
        &dictation,
        t,
        r#"{"session":7,"events":[
            {"sequence":1,"kind":"started"},
            {"sequence":2,"kind":"voice_started","utterance":1},
            {"sequence":3,"kind":"partial","utterance":1,"revision":1,"text":"fix the"},
            {"sequence":4,"kind":"partial","utterance":1,"revision":2,"text":"fix the test"},
            {"sequence":5,"kind":"final","utterance":1,"text":"Fix the test."}]}"#,
    );
    assert_eq!(status, 200, "{reply}");
    let view = &reply["body"]["draft"];
    assert_eq!(view["text"], "Fix the test.");
    assert_eq!(view["status"], "listening");
    assert_eq!(view["live"], serde_json::Value::Null);
    assert_eq!(view["can_undo"], true);
    let (_, reply) = call(
        &mut port,
        "POST",
        &dictation,
        t,
        r#"{"session":7,"events":[
            {"sequence":6,"kind":"voice_started","utterance":2},
            {"sequence":7,"kind":"partial","utterance":2,"revision":1,"text":"and run"}]}"#,
    );
    let view = &reply["body"]["draft"];
    assert_eq!(view["text"], "Fix the test. and run");
    assert_eq!(view["live"], serde_json::json!([13, 21]));
    let (_, reply) = call(
        &mut port,
        "POST",
        &dictation,
        t,
        r#"{"session":7,"events":[
            {"sequence":8,"kind":"final","utterance":2,"text":"and run it"},
            {"sequence":9,"kind":"stopped"}]}"#,
    );
    let view = &reply["body"]["draft"];
    assert_eq!(view["text"], "Fix the test. and run it");
    assert_eq!(view["status"], "idle");
    let seen = resources(&events(&mut port, &s));
    assert!(
        seen.contains(&("changed".into(), "draft".into(), session.clone())),
        "{seen:?}"
    );

    // The editor's tools: undo takes the last utterance back, replace
    // is what a device typed, the AI pass needs a key.
    let (_, reply) = call(&mut port, "POST", &draft, t, r#"{"action":"undo"}"#);
    assert_eq!(reply["body"]["draft"]["text"], "Fix the test.");
    assert_eq!(reply["body"]["draft"]["can_redo"], true);
    let (_, reply) = call(
        &mut port,
        "POST",
        &draft,
        t,
        r#"{"action":"replace","text":"ship it"}"#,
    );
    assert_eq!(reply["body"]["draft"]["text"], "ship it");
    let (status, reply) = call(&mut port, "POST", &draft, t, r#"{"action":"clean_up"}"#);
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    let (status, reply) = call(&mut port, "POST", &draft, t, r#"{"action":"shout"}"#);
    assert_eq!((status, code(&reply)), (400, "bad_request"), "{reply}");
    let (status, reply) = call(&mut port, "POST", &draft, t, r#"{"action":"send"}"#);
    assert_eq!((status, code(&reply)), (400, "bad_request"), "{reply}");

    // Send goes to the pane under the op, once, and clears the draft;
    // a session that is not running refuses and keeps it.
    let (status, reply) = call(
        &mut port,
        "POST",
        &draft,
        t,
        r#"{"action":"send","op":"d1"}"#,
    );
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    port.app.settle_host();
    assert!(port.host.state().written.is_empty());
    let (_, reply) = get(&mut port, &draft, t);
    assert_eq!(reply["body"]["draft"]["text"], "ship it");
    running(&mut port, &session, "");
    let (status, reply) = call(
        &mut port,
        "POST",
        &draft,
        t,
        r#"{"action":"send","op":"d2"}"#,
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["draft"]["text"], "");
    port.app.settle_host();
    assert_eq!(port.host.state().written.len(), 1);
    let (status, _) = call(
        &mut port,
        "POST",
        &draft,
        t,
        r#"{"action":"send","op":"d2"}"#,
    );
    assert_eq!(status, 200);
    port.app.settle_host();
    assert_eq!(port.host.state().written.len(), 1, "the op is the key");

    // Only an agent session has a prompt.
    let (_, shell) = command_with_run(&mut port, &project, "echo");
    let (status, reply) = get(&mut port, &format!("/api/v1/sessions/{}/draft", shell.0), t);
    assert_eq!((status, code(&reply)), (400, "no_draft"), "{reply}");
}

/// A project with a root of its own on disk, for the file reads.
/// One drawn frame, as the app has while its window is on screen.
fn drawn_frame(port: &mut Port) {
    let ctx = egui::Context::default();
    switchboard::ui::theme::install(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        eframe::App::ui(&mut port.app, ui, &mut frame);
    });
    output.textures_delta.clear();
}

/// eframe calls only `logic` while the window is occluded or minimized,
/// as it is on a locked Mac, so a device's spoken send has to reach the
/// pane with no frame drawn after it. Otherwise the editor clears the
/// draft on the strength of a queued send and the prompt is gone.
#[test]
fn a_spoken_send_reaches_the_pane_while_the_window_is_hidden() {
    spoken_send_while_hidden(true);
}

/// The same for an editor first made while hidden, which no frame has
/// ever told that its pane is running.
#[test]
fn a_spoken_send_reaches_the_pane_from_an_editor_made_while_hidden() {
    spoken_send_while_hidden(false);
}

fn spoken_send_while_hidden(drawn_before: bool) {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "");
    running(&mut port, &session, "\u{276f} ");
    let token = pair(&mut port, "ABCD2345", Scope::Control, "Vision Pro");
    let t = Some(token.as_str());
    let (status, reply) = get(&mut port, &format!("/api/v1/sessions/{session}/draft"), t);
    assert_eq!(status, 200, "{reply}");
    // The window was last drawn with the editor already open; now it is
    // hidden, and the words and the command arrive.
    if drawn_before {
        drawn_frame(&mut port);
    }
    let mut settings = port.app.core().settings().voice.clone();
    settings.trigger = "Computer".into();
    port.app.dispatch(AppAction::SetVoiceSettings(settings));
    let (status, reply) = call(
        &mut port,
        "POST",
        &format!("/api/v1/sessions/{session}/dictation"),
        t,
        r#"{"session":7,"events":[
            {"sequence":1,"kind":"started"},
            {"sequence":2,"kind":"voice_started","utterance":1},
            {"sequence":3,"kind":"final","utterance":1,"text":"Fix the test."},
            {"sequence":4,"kind":"voice_started","utterance":2},
            {"sequence":5,"kind":"final","utterance":2,"text":"Computer, send."},
            {"sequence":6,"kind":"stopped"}]}"#,
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["draft"]["text"], "", "the command took it");

    let ctx = egui::Context::default();
    let mut frame = eframe::Frame::_new_kittest();
    eframe::App::logic(&mut port.app, &ctx, &mut frame);
    eframe::App::logic(&mut port.app, &ctx, &mut frame);
    port.app.settle_host();
    let written = port.host.state().written.clone();
    assert_eq!(written.len(), 1, "{written:?}");
    assert_eq!(written[0].1, "Fix the test.");
}

/// One chunk spoken from a device while the window is hidden, sent
/// `times` over as a device resending a batch would: what stays in the
/// draft and what reached the pane.
fn spoken_chunk(text: &str, times: usize) -> (String, Vec<String>) {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "");
    running(&mut port, &session, "\u{276f} ");
    let token = pair(&mut port, "ABCD2345", Scope::Control, "Vision Pro");
    let t = Some(token.as_str());
    let (status, reply) = get(&mut port, &format!("/api/v1/sessions/{session}/draft"), t);
    assert_eq!(status, 200, "{reply}");
    let mut settings = port.app.core().settings().voice.clone();
    settings.trigger = "Computer".into();
    port.app.dispatch(AppAction::SetVoiceSettings(settings));
    let body = serde_json::json!({"session": 7, "events": [
        {"sequence": 1, "kind": "started"},
        {"sequence": 2, "kind": "voice_started", "utterance": 1},
        {"sequence": 3, "kind": "final", "utterance": 1, "text": text},
    ]})
    .to_string();
    let path = format!("/api/v1/sessions/{session}/dictation");
    let mut draft = String::new();
    for sent in (0..times).map(|n| n == 0) {
        let (status, reply) = call(&mut port, "POST", &path, t, &body);
        assert_eq!(status, 200, "{reply}");
        reply["body"]["draft"]["text"]
            .as_str()
            .unwrap()
            .clone_into(&mut draft);
        // The device stops listening on this, as its Send button does; a
        // draft left alone says nothing, nor does a batch resent.
        let says = reply["body"]["draft"].get("sent").is_some();
        assert_eq!(says, sent && draft.is_empty(), "{reply}");
    }
    let ctx = egui::Context::default();
    let mut frame = eframe::Frame::_new_kittest();
    eframe::App::logic(&mut port.app, &ctx, &mut frame);
    eframe::App::logic(&mut port.app, &ctx, &mut frame);
    // The send runs on the host worker; wait for it as the other tests do.
    port.app.settle_host();
    let written = port.host.state().written.clone();
    (draft, written.into_iter().map(|w| w.1).collect())
}

/// The recognizer decides where a chunk ends, so the phrase can land on
/// the end of the sentence before it.
#[test]
fn a_chunk_closing_on_the_spoken_send_sends_its_words_without_the_phrase() {
    for spoken in [
        "Fix the test computer send",
        "Fix the test computer. Send.",
        "Fix the test, Computer, send.",
    ] {
        let (draft, written) = spoken_chunk(spoken, 1);
        assert_eq!(draft, "", "{spoken}");
        assert_eq!(written, ["Fix the test"], "{spoken}");
    }
}

#[test]
fn a_resent_chunk_closing_on_the_spoken_send_sends_once() {
    let (_, written) = spoken_chunk("Fix the test computer send", 2);
    assert_eq!(written, ["Fix the test"]);
}

/// Only the very last words, and only the send: anything else with the
/// trigger inside a chunk stays what was said.
#[test]
fn the_trigger_inside_a_chunk_stays_dictation() {
    for spoken in [
        "Say computer send to me later",
        "The computer send button is broken",
        "Fix the test computer delete",
        "Fix the test computer please send",
        "Send it to the computer",
    ] {
        let (draft, written) = spoken_chunk(spoken, 1);
        assert_eq!(draft, spoken);
        assert!(written.is_empty(), "{spoken}: {written:?}");
    }
}

fn project_with_root(port: &mut Port, space: &str, root: &std::path::Path) -> String {
    let reply = control(
        port,
        Request::new(
            "pj2",
            Body::ProjectAdd {
                space: space.to_owned(),
                name: "#2".into(),
                root: root.to_path_buf(),
            },
        ),
    );
    made_id(&reply, RecordKind::Project)
}

/// A control device opens a session in a project: an agent with its
/// first prompt on its command line, or a shell, in the root or a
/// directory under it; the op is the key, so a repeat opens nothing
/// more. A read device, a directory outside the project or missing,
/// another kind, no name and an unknown project are refused by name.
#[test]
fn a_control_device_opens_a_session_in_a_project_and_nowhere_else() {
    use switchboard::core::{AgentKind, SessionKind as Kind};
    let mut port = port();
    let (space, _, _) = seed(&mut port, "");
    let root = tempfile::Builder::new()
        .prefix("sbnew")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir(root.path().join("sub")).unwrap();
    let project = project_with_root(&mut port, &space, root.path());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let path = format!("/api/v1/projects/{project}/sessions");
    let agent = r#"{"op":"ns1","name":"explorer","kind":"claude","prompt":"Look around."}"#;
    let (status, reply) = call(&mut port, "POST", &path, t, agent);
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    let id = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Control,
    });

    let spawned = port.host.state().spawned.len();
    let (status, reply) = call(&mut port, "POST", &path, t, agent);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["made"][0]["kind"], "session");
    let made = |reply: &serde_json::Value| {
        let id = reply["body"]["made"][0]["id"].as_str().unwrap();
        RecordId(uuid::Uuid::parse_str(id).unwrap())
    };
    let record = port.app.core().session(made(&reply)).unwrap();
    assert_eq!(record.name, "explorer");
    assert_eq!(record.kind, Kind::Agent(AgentKind::ClaudeCode));
    assert_eq!(record.cwd, root.path(), "the project's root by default");
    let spawns = port.host.state().spawned.clone();
    assert_eq!(spawns.len(), spawned + 1, "launched");
    let argv = spawns.last().unwrap().command.clone().unwrap_or_default();
    assert_eq!(argv.last().map(String::as_str), Some("Look around."));
    let (status, _) = call(&mut port, "POST", &path, t, agent);
    assert_eq!(status, 200);
    assert_eq!(
        port.host.state().spawned.len(),
        spawned + 1,
        "a repeat of the op opens nothing more"
    );

    let shell = r#"{"op":"ns2","name":"sub shell","kind":"shell","cwd":"sub"}"#;
    let (status, reply) = call(&mut port, "POST", &path, t, shell);
    assert_eq!(status, 200, "{reply}");
    let record = port.app.core().session(made(&reply)).unwrap();
    assert_eq!(record.kind, Kind::Shell);
    assert_eq!(record.cwd, root.path().join("sub"));
    assert_eq!(port.host.state().spawned.len(), spawned + 2);

    for body in [
        r#"{"op":"ns3","name":"x","kind":"shell","cwd":"../"}"#,
        r#"{"op":"ns4","name":"x","kind":"shell","cwd":"/etc"}"#,
        r#"{"op":"ns5","name":"x","kind":"shell","cwd":"nowhere"}"#,
        r#"{"op":"ns6","name":"x","kind":"service"}"#,
        r#"{"op":"ns7","kind":"shell"}"#,
        r#"{"name":"x","kind":"shell"}"#,
        "nope",
    ] {
        let (status, reply) = call(&mut port, "POST", &path, t, body);
        assert_eq!(
            (status, code(&reply)),
            (400, "bad_request"),
            "{body}: {reply}"
        );
    }
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/projects/00000000-0000-0000-0000-000000000000/sessions",
        t,
        shell,
    );
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
    assert_eq!(
        port.host.state().spawned.len(),
        spawned + 2,
        "nothing else ran"
    );
}

/// A working set "Desk" in `space` pinning `paths` of `project`.
fn pin_files(port: &mut Port, space: &str, project: &str, paths: &[&str]) -> String {
    let targets = paths
        .iter()
        .zip((0..).step_by(2))
        .map(|(path, y)| {
            let target = PinTarget::File {
                project: project.to_owned(),
                path: PathBuf::from(path),
            };
            (target, y)
        })
        .collect();
    pin_set(port, "st", space, "Desk", targets)
}

/// A working set `name` in `space` holding `targets` in one column, each
/// at its `y`. `op` heads the two control requests' ops, so a test
/// making several sets on one port gives each its own.
fn pin_set(
    port: &mut Port,
    op: &str,
    space: &str,
    name: &str,
    targets: Vec<(PinTarget, u32)>,
) -> String {
    let reply = control(
        port,
        Request::new(
            format!("{op}-new"),
            Body::SetNew {
                space: space.to_owned(),
                name: name.into(),
            },
        ),
    );
    let set = made_id(&reply, RecordKind::Set);
    sync_pins(port, &format!("{op}-sync"), &set, targets);
    set
}

/// `set` made to hold `targets` in one column, each at its `y`, under
/// `op`.
fn sync_pins(port: &mut Port, op: &str, set: &str, targets: Vec<(PinTarget, u32)>) {
    let items = targets
        .into_iter()
        .map(|(target, y)| Pin {
            target,
            rect: Rect {
                x: 0,
                y,
                w: 2,
                h: 2,
            },
        })
        .collect();
    let reply = control(
        port,
        Request::new(
            op,
            Body::SetSync {
                set: set.to_owned(),
                items,
            },
        ),
    );
    assert!(
        !matches!(reply, Reply::Failed { .. }),
        "set.sync: {reply:?}"
    );
}

/// The spellings of a path both routes refuse `400 bad_request`: an
/// encoded slash, a dot or empty segment in either spelling, a NUL, and
/// an escape that is cut, not hex or not UTF-8. `docs/plan.md` and
/// `plan.md` exist where they are sent, so none is refused for missing.
const REFUSED_PATHS: &[&str] = &[
    "docs%2Fplan.md",
    "%2e%2e/plan.md",
    "docs/%2e%2e/plan.md",
    "%2E%2E",
    "%2e",
    "docs//plan.md",
    "docs/./plan.md",
    "plan.md/",
    "a%00b.md",
    "%zz",
    "cut%2",
    "%+f",
    "%ff",
];

/// The spellings of a path both routes read, each with the file it
/// names: every segment is decoded once, a plus is a plus, and a
/// backslash is an ordinary character.
const DECODED_PATHS: &[(&str, &str)] = &[
    ("docs/plan.md", "docs/plan.md"),
    ("plan.md", "plan.md"),
    ("my%20notes.md", "my notes.md"),
    ("caf%C3%A9.md", "café.md"),
    ("50%25.md", "50%.md"),
    ("a%2Bb.md", "a+b.md"),
    ("a+b.md", "a+b.md"),
    ("%252e", "%2e"),
    #[cfg(unix)]
    ("docs%5Ca.md", "docs\\a.md"),
];

/// `file.read` decodes each segment of the path once and checks the
/// decoded names: a name with a space or an accent is read, an encoded
/// slash or dot segment is refused, and a dotenv name or a symlink is
/// answered as its plain spelling is.
#[test]
fn a_files_path_is_percent_decoded_once_per_segment() {
    let mut port = port();
    let (space, _, _) = seed(&mut port, "");
    let dir = tempfile::Builder::new()
        .prefix("sbpath")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    for (_, name) in DECODED_PATHS {
        std::fs::write(dir.path().join(name), format!("text of {name}\n")).unwrap();
    }
    std::fs::write(dir.path().join(".env"), "API_TOKEN=tok-5e3cr3t\n").unwrap();
    let project = project_with_root(&mut port, &space, dir.path());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let mut read = |path: &str| {
        get(
            &mut port,
            &format!("/api/v1/projects/{project}/files/{path}"),
            t,
        )
    };

    for (sent, name) in DECODED_PATHS {
        let (status, reply) = read(sent);
        assert_eq!(status, 200, "{sent}: {reply}");
        assert_eq!(reply["body"]["path"], *name, "{sent}");
        assert_eq!(reply["body"]["text"], format!("text of {name}\n"), "{sent}");
    }
    for sent in REFUSED_PATHS {
        let (status, reply) = read(sent);
        assert_eq!(
            (status, code(&reply)),
            (400, "bad_request"),
            "{sent}: {reply}"
        );
    }

    let (status, plain) = read(".env");
    assert_eq!((status, code(&plain)), (400, "failed"), "{plain}");
    let (status, decoded) = read("%2eenv");
    assert_eq!((status, code(&decoded)), (400, "failed"), "{decoded}");
    assert_eq!(decoded["error"], plain["error"]);
    assert!(!decoded.to_string().contains("tok-5e3cr3t"), "{decoded}");

    // A symlink, as a directory or as the file, is refused by the walk
    // through its decoded name as through its plain one.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(dir.path().join("docs"), dir.path().join("sub")).unwrap();
        symlink(dir.path().join("plan.md"), dir.path().join("link.md")).unwrap();
        for (plain, encoded) in [("sub/plan.md", "%73ub/plan.md"), ("link.md", "%6cink.md")] {
            let (status, through_plain) = read(plain);
            assert_eq!(status, 400, "{plain}: {through_plain}");
            let (status, through_encoded) = read(encoded);
            assert_eq!(status, 400, "{encoded}: {through_encoded}");
            assert_eq!(
                through_encoded["error"], through_plain["error"],
                "{encoded}"
            );
        }
    }
}

/// The message a refused dotenv file answers, on every route.
const DOTENV_REFUSED: &str = "dotenv files are never served";

/// A dotenv name is refused on `file.read` whatever its case, with an
/// ignored character in it and in an encoded spelling, and a watch of
/// one sends nothing of it. An ordinary file beside it is served.
#[test]
fn a_dotenv_file_is_refused_by_name_whatever_its_case_and_its_watch_sends_nothing() {
    let mut port = port();
    let (space, _, _) = seed(&mut port, "");
    let dir = tempfile::Builder::new()
        .prefix("sbdot")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::write(dir.path().join(".env"), "MADE_UP=orange-boat\n").unwrap();
    std::fs::write(dir.path().join(".env.local"), "MADE_UP=orange-boat\n").unwrap();
    std::fs::write(dir.path().join("plan.md"), "the plan\n").unwrap();
    let project = project_with_root(&mut port, &space, dir.path());
    port.app.set_watch_poll(Duration::from_millis(50));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());

    for name in [
        ".env",
        ".ENV",
        ".Env",
        ".env.local",
        ".ENV.LOCAL",
        "%2Eenv",
        ".e%E2%80%8Cnv",
    ] {
        let (status, reply) = get(
            &mut port,
            &format!("/api/v1/projects/{project}/files/{name}"),
            t,
        );
        assert_eq!((status, code(&reply)), (400, "failed"), "{name}: {reply}");
        assert_eq!(reply["error"]["message"], DOTENV_REFUSED, "{name}");
        assert!(!reply.to_string().contains("orange-boat"), "{reply}");
    }
    let plan = format!("/api/v1/projects/{project}/files/plan.md");
    let (status, reply) = get(&mut port, &plan, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["text"], "the plan\n");

    // The watched name is written itself, so that there is a file to
    // report on a disk that tells case apart too.
    std::fs::write(dir.path().join(".ENV"), "MADE_UP=orange-boat\n").unwrap();
    let sub = subscribe(&mut port, &token);
    sub.send("watch", "file", &format!("{project}/.ENV"));
    let mut got = events(&mut port, &sub);
    std::fs::write(dir.path().join(".ENV"), "MADE_UP=orange-boat-2\n").unwrap();
    std::thread::sleep(Duration::from_millis(80));
    got.extend(events(&mut port, &sub));
    assert!(
        !resources(&got).iter().any(|(what, ..)| what == "changed"),
        "{got:?}"
    );
    assert!(
        got.iter().all(|e| !e.to_string().contains("orange-boat")),
        "{got:?}"
    );
}

/// `file.read` (§4.3): a file some working set pins is read whole,
/// masked of the project's secrets, with its size and modification
/// time; a dotenv file is refused though pinned, a file over the
/// limit is refused with its size, and a watched file moves on the
/// poll when it is edited. The policy is resolved on the worker.
#[test]
#[allow(clippy::too_many_lines)]
fn a_pinned_file_is_read_masked_and_watched_and_only_when_pinned() {
    let mut port = port();
    let (space, _, _) = seed(&mut port, "");
    let dir = tempfile::Builder::new()
        .prefix("sbfile")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    let plan = "# Plan\nuse tok-5e3cr3t here\n";
    std::fs::write(dir.path().join("docs/plan.md"), plan).unwrap();
    std::fs::write(dir.path().join(".env"), "API_TOKEN=tok-5e3cr3t\n").unwrap();
    std::fs::write(dir.path().join("docs/big.txt"), "x".repeat(800 * 1024)).unwrap();
    let project = project_with_root(&mut port, &space, dir.path());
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
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "tok-5e3cr3t".into(),
    );
    port.app.set_watch_poll(Duration::from_millis(50));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let path = format!("/api/v1/projects/{project}/files/docs/plan.md");

    // Any file under the root is served, pinned or not; the pins
    // below only make the set the test's other reads look through.
    let (status, reply) = get(&mut port, &path, t);
    assert_eq!(status, 200, "{reply}");
    pin_files(
        &mut port,
        &space,
        &project,
        &["docs/plan.md", ".env", "docs/big.txt", "docs/missing.md"],
    );
    let (status, reply) = get(&mut port, &path, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["text"], "# Plan\nuse <API_TOKEN> here\n");
    assert_eq!(reply["body"]["path"], "docs/plan.md");
    assert_eq!(reply["body"]["size"], plan.len());
    assert!(reply["body"]["modified_ms"].is_u64(), "{reply}");
    assert!(!reply.to_string().contains("tok-5e3cr3t"), "{reply}");
    let first = reply["revision"].as_u64().unwrap();
    let (_, again) = get(&mut port, &path, t);
    assert_eq!(
        again["revision"], first,
        "an unchanged file keeps its revision"
    );

    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/projects/{project}/files/.env"),
        t,
    );
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    assert!(!reply.to_string().contains("tok-5e3cr3t"), "{reply}");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/projects/{project}/files/docs/big.txt"),
        t,
    );
    assert_eq!((status, code(&reply)), (413, "too_large"), "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("819200"),
        "{reply}"
    );
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/projects/{project}/files/docs/missing.md"),
        t,
    );
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/projects/{project}/files/docs/../plan.md"),
        t,
    );
    assert_eq!((status, code(&reply)), (400, "bad_request"), "{reply}");
    let (status, reply) = get(&mut port, &format!("/api/v1/projects/{project}/files"), t);
    assert_eq!(status, 404, "{reply}");

    // Watched: an edit moves it on the poll, with a new revision.
    let sub = subscribe(&mut port, &token);
    let id = format!("{project}/docs/plan.md");
    sub.send("watch", "file", &id);
    let seen = resources(&events(&mut port, &sub));
    assert!(
        seen.contains(&("watching".into(), "file".into(), id.clone())),
        "{seen:?}"
    );
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(dir.path().join("docs/plan.md"), "# Plan\nrevised\n").unwrap();
    let got = events(&mut port, &sub);
    let seen = resources(&got);
    assert!(
        seen.contains(&("changed".into(), "file".into(), id.clone())),
        "{seen:?}"
    );
    let (_, reply) = get(&mut port, &path, t);
    assert_eq!(reply["body"]["text"], "# Plan\nrevised\n");
    assert!(reply["revision"].as_u64().unwrap() > first);

    // A secret store that fails refuses rather than answers unmasked:
    // the policy is read again after any save, and the store is asked.
    port.secrets.set_failing(true);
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
    let (status, reply) = get(&mut port, &path, t);
    assert_eq!((status, code(&reply)), (503, "policy"), "{reply}");
}

/// The control scope (§4.5): `send`, `resume` and `trust` go through
/// the control socket's `serve`, so the device's op is the idempotency
/// key and a repeat is answered from the log without reaching the pane
/// again; a read device is refused by name and nothing runs.
#[test]
fn the_control_scope_sends_with_the_op_as_the_key_and_a_read_device_is_refused() {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let send = format!("/api/v1/sessions/{session}/send");
    let hello = r#"{"op":"tx1","text":"hello"}"#;
    let (status, reply) = call(&mut port, "POST", &send, t, hello);
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    port.app.settle_host();
    assert!(port.host.state().written.is_empty());

    let id = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Control,
    });
    // A resume on the not-running session launches it once; the op is
    // the key, so a repeat does not spend a second turn.
    let spawned = port.host.state().spawned.len();
    let resume = format!("/api/v1/sessions/{session}/resume");
    let (status, reply) = call(&mut port, "POST", &resume, t, r#"{"op":"rs0"}"#);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(port.host.state().spawned.len(), spawned + 1, "launched");
    let (status, _) = call(&mut port, "POST", &resume, t, r#"{"op":"rs0"}"#);
    assert_eq!(status, 200);
    assert_eq!(port.host.state().spawned.len(), spawned + 1, "once");

    running(&mut port, &session, "\u{276f} ");
    let (status, reply) = call(&mut port, "POST", &send, t, hello);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["made"], serde_json::json!([]));
    port.app.settle_host();
    let written = port.host.state().written.clone();
    assert_eq!(written.len(), 1, "{written:?}");
    assert_eq!(written[0].1, "hello");
    let (status, again) = call(&mut port, "POST", &send, t, hello);
    assert_eq!(status, 200, "{again}");
    port.app.settle_host();
    assert_eq!(
        port.host.state().written.len(),
        1,
        "a repeat never types twice"
    );
    let (_, done) = get(&mut port, "/api/v1/ops/tx1", t);
    assert_eq!(done["body"]["status"]["status"], "done");

    for body in [
        r#"{"text":"hi"}"#,
        r#"{"op":"tx3"}"#,
        r#"{"op":"","text":"x"}"#,
        "nope",
    ] {
        let (status, reply) = call(&mut port, "POST", &send, t, body);
        assert_eq!(
            (status, code(&reply)),
            (400, "bad_request"),
            "{body}: {reply}"
        );
    }
    port.app.settle_host();
    assert_eq!(port.host.state().written.len(), 1);

    // A resume while running is accepted and launches nothing; trust
    // with no question asked is refused by name; an unknown session is
    // not found.
    let (status, reply) = call(&mut port, "POST", &resume, t, r#"{"op":"rs1"}"#);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(port.host.state().spawned.len(), spawned + 1);
    let trust = format!("/api/v1/sessions/{session}/trust");
    let (status, reply) = call(&mut port, "POST", &trust, t, r#"{"op":"tr1"}"#);
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    port.app.settle_host();
    assert_eq!(port.host.state().written.len(), 1);
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/sessions/00000000-0000-0000-0000-000000000000/send",
        t,
        r#"{"op":"tx9","text":"x"}"#,
    );
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");

    // Lowered again, the next command is refused.
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Read,
    });
    let (status, reply) = call(
        &mut port,
        "POST",
        &send,
        t,
        r#"{"op":"tx4","text":"hello"}"#,
    );
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
}

/// A device restarts a standing agent that stopped, once per op, and
/// nothing else: not an ordinary session, and not an agent that is
/// running, whose session a restart would end.
#[test]
fn a_control_device_restarts_a_stopped_standing_agent_and_nothing_else() {
    let mut port = port();
    let (_, project, standing) = seed(&mut port, "");
    let ordinary = add_session(&mut port, &project, "plain", SessionKind::Claude);
    let id = RecordId(uuid::Uuid::parse_str(&standing).expect("id"));
    let mut workspaces = port.app.core().workspaces().to_vec();
    for s in workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
        if s.id == id {
            s.standing = Some(switchboard::core::Standing::default());
        }
    }
    port.app.core_mut_for_seeding().seed(workspaces, Vec::new());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let restart = format!("/api/v1/sessions/{standing}/restart");

    let (status, reply) = call(&mut port, "POST", &restart, t, r#"{"op":"st0"}"#);
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    let device = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device,
        scope: Scope::Control,
    });

    let spawned = port.host.state().spawned.len();
    let (status, reply) = call(&mut port, "POST", &restart, t, r#"{"op":"st1"}"#);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(port.host.state().spawned.len(), spawned + 1, "launched");
    let (status, _) = call(&mut port, "POST", &restart, t, r#"{"op":"st1"}"#);
    assert_eq!(status, 200);
    assert_eq!(port.host.state().spawned.len(), spawned + 1, "once an op");

    // Running now: a second restart would end the session it is in.
    running(&mut port, &standing, "\u{276f} ");
    let (status, reply) = call(&mut port, "POST", &restart, t, r#"{"op":"st2"}"#);
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    assert_eq!(port.host.state().spawned.len(), spawned + 1);

    let other = format!("/api/v1/sessions/{ordinary}/restart");
    let (status, reply) = call(&mut port, "POST", &other, t, r#"{"op":"st3"}"#);
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/sessions/00000000-0000-0000-0000-000000000000/restart",
        t,
        r#"{"op":"st4"}"#,
    );
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    assert_eq!(port.host.state().spawned.len(), spawned + 1);
}

/// A control device answers a standing agent's items: the answer is
/// recorded as the owner's tap and typed into the pane once, a repeat
/// of its op is answered from the log without typing, and a new op for
/// the answered item is refused. A read device, a device paired as an
/// agent, and `standing.answer` on the control socket are refused, and
/// none of them records or types anything.
#[test]
#[allow(clippy::too_many_lines)] // one life, read through in order
fn a_control_device_answers_a_standing_agents_items_and_nothing_else_does() {
    use switchboard_control::{ItemCall, ItemOptionView, ItemPick};
    let mut port = port();
    let reply = control(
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
    let id = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let token = port
        .host
        .state()
        .spawned
        .last()
        .and_then(|s| {
            s.env
                .iter()
                .find(|(k, _)| k == "SWITCHBOARD_RECORD_TOKEN")
                .map(|(_, v)| v.clone())
        })
        .expect("the pane's token");
    running(&mut port, &session, "\u{276f} ");
    hook(&mut port, id, stopped());
    let reply = control(
        &mut port,
        Request::new(
            "i1",
            Body::SessionItem {
                session: session.clone(),
                token,
                call: ItemCall::Open {
                    parent: None,
                    title: "Merge?".into(),
                    body: String::new(),
                    options: vec![ItemOptionView {
                        word: "merge".into(),
                        consequence: String::new(),
                        recommended: true,
                    }],
                    todo: false,
                    links: vec![],
                    detail: String::new(),
                },
            },
        ),
    );
    assert_eq!(reply, Reply::Text { text: "D1".into() });
    let answer = "/api/v1/standing/ops/items/answer";
    let body = |op: &str| {
        serde_json::json!({ "op": op, "answers": [{ "key": "D1", "word": "merge" }] }).to_string()
    };
    let typed = |port: &mut Port| {
        port.app.settle_host();
        port.host.state().written.clone()
    };

    let read = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let (status, reply) = call(&mut port, "POST", answer, Some(&read), &body("a0"));
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    let agent = pair_marked(&mut port, "ABCD2346", Scope::Control, "Desk agent", true);
    let (status, reply) = call(&mut port, "POST", answer, Some(&agent), &body("a1"));
    assert_eq!((status, code(&reply)), (403, "owner_only"), "{reply}");
    let reply = control(
        &mut port,
        Request::new(
            "a2",
            Body::StandingAnswer {
                name: "ops".into(),
                answers: vec![ItemPick {
                    key: "D1".into(),
                    word: "merge".into(),
                }],
                own: Vec::new(),
            },
        ),
    );
    assert!(matches!(reply, Reply::Failed { .. }), "{reply:?}");
    assert!(typed(&mut port).is_empty());
    let item = port.app.core().standing_items("ops").unwrap().item("D1");
    assert!(item.unwrap().answer.is_none(), "nothing recorded");

    let owner = pair(&mut port, "ABCD2347", Scope::Control, "Phone");
    let t = Some(owner.as_str());
    for bad in [
        r#"{"op":"b1","answers":"D1 merge"}"#,
        r#"{"op":"b2","answers":[{"key":"D1"}]}"#,
        r#"{"answers":[]}"#,
    ] {
        let (status, reply) = call(&mut port, "POST", answer, t, bad);
        assert_eq!(
            (status, code(&reply)),
            (400, "bad_request"),
            "{bad}: {reply}"
        );
    }
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/standing/nobody/items/answer",
        t,
        &body("n1"),
    );
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");

    let (status, reply) = call(&mut port, "POST", answer, t, &body("a3"));
    assert_eq!(status, 200, "{reply}");
    let lines = typed(&mut port);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].1, "d1 merge");
    let (status, items) = get(&mut port, "/api/v1/standing/ops/items", t);
    assert_eq!(status, 200, "{items}");
    assert_eq!(
        items["body"]["items"][0]["answer"]["by"], "tapped",
        "{items}"
    );

    let (status, reply) = call(&mut port, "POST", answer, t, &body("a3"));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(typed(&mut port).len(), 1, "a repeat never types twice");
    let (status, reply) = call(&mut port, "POST", answer, t, &body("a4"));
    assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
    assert!(reply.to_string().contains("already answered"), "{reply}");
    assert_eq!(typed(&mut port).len(), 1);

    let (status, info) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200);
    assert!(
        info["body"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "standing_answer"),
        "{info}"
    );
}

/// Puts a standing ask on `id` as `session.ask` would; the test holds
/// no launch token to call it with.
fn seed_ask(port: &mut Port, id: RecordId) {
    let ask = Ask::note("merge now?", SystemTime::now());
    port.app.core_mut_for_seeding().seed_asking(id, Some(ask));
}

/// One hook event for `id`, as the helper would log it.
fn hook(port: &mut Port, id: RecordId, kind: EventKind) {
    port.app.dispatch(AppAction::Events(vec![SessionEvent {
        source: None,
        at: SystemTime::now(),
        seq: 0,
        record_id: Some(id),
        provider_session_id: None,
        cwd: None,
        transcript_path: None,
        kind,
    }]));
}

fn stopped() -> EventKind {
    EventKind::Stopped {
        last_message: None,
        pending: None,
    }
}

/// The owner's reply from a paired device, by `/send` or by the
/// draft's Send, answers a standing ask as one typed in the app does.
/// The same `session.send` on the control socket is a tool's, even
/// from the pane itself, and leaves the ask standing.
#[test]
fn a_devices_send_answers_the_ask_and_a_socket_send_does_not() {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "");
    let id = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let token = pair(&mut port, "ABCD2345", Scope::Control, "Vision Pro");
    let t = Some(token.as_str());
    running(&mut port, &session, "\u{276f} ");
    let asking = |port: &Port| port.app.core().session(id).unwrap().asking.is_some();

    seed_ask(&mut port, id);
    hook(&mut port, id, stopped());
    let send = format!("/api/v1/sessions/{session}/send");
    let body = r#"{"op":"tx1","text":"merge it"}"#;
    let (status, reply) = call(&mut port, "POST", &send, t, body);
    assert_eq!(status, 200, "{reply}");
    hook(&mut port, id, EventKind::PromptSubmitted);
    assert!(!asking(&port), "the device's send answered");
    let (status, _) = call(&mut port, "POST", &send, t, body);
    assert_eq!(status, 200);
    port.app.settle_host();
    assert_eq!(
        port.host.state().written.len(),
        1,
        "a repeat never types twice"
    );

    seed_ask(&mut port, id);
    hook(&mut port, id, stopped());
    let draft = format!("/api/v1/sessions/{session}/draft");
    call(
        &mut port,
        "POST",
        &draft,
        t,
        r#"{"action":"replace","text":"merge it"}"#,
    );
    let (status, reply) = call(
        &mut port,
        "POST",
        &draft,
        t,
        r#"{"action":"send","op":"d1"}"#,
    );
    assert_eq!(status, 200, "{reply}");
    hook(&mut port, id, EventKind::PromptSubmitted);
    assert!(!asking(&port), "the draft's Send answered");
    let (status, _) = call(
        &mut port,
        "POST",
        &draft,
        t,
        r#"{"action":"send","op":"d1"}"#,
    );
    assert_eq!(status, 200);
    port.app.settle_host();
    assert_eq!(
        port.host.state().written.len(),
        2,
        "a repeat never types twice"
    );

    seed_ask(&mut port, id);
    hook(&mut port, id, stopped());
    let reply = control(
        &mut port,
        Request::new(
            "s1",
            Body::SessionSend {
                session: session.clone(),
                text: "commit your work".into(),
            },
        ),
    );
    assert!(!matches!(reply, Reply::Failed { .. }), "{reply:?}");
    port.app.settle_host();
    assert_eq!(port.host.state().written.len(), 3);
    hook(&mut port, id, EventKind::PromptSubmitted);
    assert!(asking(&port), "a tool's send is not the owner's answer");
}

/// A pane at Claude Code's folder question: the session view says so,
/// `trust` answers it, and the answer reaches the pane once.
#[test]
fn trust_answers_the_folder_question_the_session_view_carries() {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Control, "Vision Pro");
    let t = Some(token.as_str());
    running(
        &mut port,
        &session,
        "Quick safety check: Is this a project you created or one you trust?\n\
         \u{276f} No, exit\n  Yes, I trust this folder\n",
    );
    let (_, view) = get(&mut port, &format!("/api/v1/sessions/{session}"), t);
    assert_eq!(view["body"]["session"]["trust_question"], true, "{view}");
    let trust = format!("/api/v1/sessions/{session}/trust");
    let (status, reply) = call(&mut port, "POST", &trust, t, r#"{"op":"tr1"}"#);
    assert_eq!(status, 200, "{reply}");
    port.app.settle_host();
    let keys = port.host.state().keys.len();
    assert!(keys >= 1, "the answer reached the pane");
    let (status, _) = call(&mut port, "POST", &trust, t, r#"{"op":"tr1"}"#);
    assert_eq!(status, 200);
    port.app.settle_host();
    assert_eq!(port.host.state().keys.len(), keys, "once");
}

#[test]
fn a_screen_is_read_with_the_projects_secret_values_named() {
    let mut port = port();
    let (_, project, session) = seed(&mut port, "");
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
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "tok-5e3cr3t".into(),
    );
    let record = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let pane = HostId(record.host_name());
    port.host.state().statuses.push(HostStatus {
        id: pane.clone(),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    port.host.state().snapshots.insert(
        pane,
        "one\ntwo\n$ env | grep TOKEN\nAPI_TOKEN=tok-5e3cr3t\n\n\n".into(),
    );
    port.app.poll_now();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/screen?lines=2"),
        Some(&token),
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["body"]["text"],
        "$ env | grep TOKEN\nAPI_TOKEN=<API_TOKEN>"
    );
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/screen"),
        Some(&token),
    );
    assert_eq!(status, 200);
    let text = reply["body"]["text"].as_str().unwrap();
    assert!(text.starts_with("one\ntwo"), "{text}");
    assert!(!reply.to_string().contains("tok-5e3cr3t"), "{reply}");
}

/// Every string in a collection is bounded and the cut ones are named;
/// a session read alone carries its notes whole.
#[test]
fn strings_are_bounded_in_a_collection_and_whole_alone() {
    let mut port = port();
    let notes = "n".repeat(10_000);
    let (_, project, session) = seed(&mut port, &notes);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/projects/{project}/sessions"),
        Some(&token),
    );
    assert_eq!(status, 200);
    let view = &reply["body"]["sessions"][0];
    assert_eq!(view["notes"].as_str().unwrap().len(), 4096);
    assert_eq!(view["truncated"], serde_json::json!(["notes"]));
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}"),
        Some(&token),
    );
    assert_eq!(status, 200);
    let view = &reply["body"]["session"];
    assert_eq!(view["notes"].as_str().unwrap().len(), 10_000);
    assert!(view.get("truncated").is_none(), "{view}");
}

#[test]
fn a_wrong_pin_fails_at_the_handshake_before_any_request() {
    let mut port = port();
    let other = pinned_client(&"00".repeat(32)).unwrap();
    let result = http(port.addr, &other, "GET", "/api/v1/info", None, "");
    assert!(result.is_err(), "{result:?}");
    // The right pin is still served.
    let (status, _) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200);
}

#[test]
fn pair_is_rate_limited_per_source() {
    let mut port = port();
    for _ in 0..6 {
        let (status, _) = call(&mut port, "POST", "/api/v1/pair", None, "{}");
        assert_eq!(status, 403);
    }
    let (status, head, _) = call_head(&mut port, "POST", "/api/v1/pair", &[], "{}");
    assert_eq!(status, 429);
    let wait: u64 = header(&head, "retry-after").unwrap().parse().unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    let (status, reply) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200, "info has its own limit: {reply}");
}

/// A paired device's requests count in a window of its own: with its
/// address's spent by tokens the host does not know, it is still
/// answered, by bearer and by a page's cookie, until it is revoked.
#[test]
fn a_paired_device_is_answered_while_its_address_is_over_the_limit() {
    let mut port = port();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let (set_cookie, _) = pair_cookie(&mut port, "WXYZ6789", Scope::Read);
    let cookie = cookie_pair(&set_cookie);
    let path = "/api/v1/waiting";
    // Refused as unknown by the frame, until the address is over.
    let mut spent = 0;
    loop {
        let wrong = [("Authorization", "Bearer wrong")];
        let (status, head, _) = call_head(&mut port, "GET", path, &wrong, "");
        if status == 429 {
            assert!(header(&head, "retry-after").is_some());
            break;
        }
        assert_eq!(status, 401);
        spent += 1;
        assert!(spent <= remote::API_PER_MINUTE, "never over the limit");
    }
    assert_eq!(get(&mut port, path, Some(&token)).0, 200);
    // As the page sends a read: the cookie, and no `Origin`.
    let by_cookie = [("Cookie", cookie.as_str())];
    let (status, _, text) = call_head(&mut port, "GET", path, &by_cookie, "");
    assert_eq!(status, 200, "{text}");

    let ids: Vec<_> = port.app.core().devices().iter().map(|d| d.id).collect();
    for id in ids {
        port.app.dispatch(AppAction::RevokeDevice(id));
    }
    assert_eq!(get(&mut port, path, Some(&token)).0, 429);
    assert_eq!(call_head(&mut port, "GET", path, &by_cookie, "").0, 429);
}

/// A certificate whose key is gone is remade over a new key under the
/// same server id, every pairing is dropped, and the owner is told; a
/// key that is present keeps the identity across restarts.
#[test]
fn a_missing_key_at_start_remakes_the_identity_and_clears_the_devices() {
    let (old, _key_never_stored) = remote::make_identity(None, "Old", Listen::default()).unwrap();
    let store = FakeRemoteStore::default();
    {
        let mut state = store.state();
        state.identity = Some(old.clone());
        state
            .devices
            .push(switchboard::ports::remote::PairedDevice {
                id: uuid::Uuid::new_v4(),
                name: "Stale".into(),
                scope: Scope::Read,
                token_sha256: "ab".repeat(32),
                created: std::time::SystemTime::UNIX_EPOCH,
                last_seen: None,
                agent: false,
            });
    }
    let secrets = FakeSecrets::default();
    let mut port = port_with(FakeHost::default(), secrets.clone(), store.clone());
    let fresh = store.state().identity.clone().unwrap();
    assert_eq!(fresh.server_id, old.server_id, "the same installation");
    // What a browser's page compares after a 401: the id it stored
    // with another key.
    let (_, info) = get(&mut port, "/api/v1/info", None);
    assert_eq!(info["body"]["server_id"], old.server_id.to_string());
    assert_ne!(info["body"]["spki_sha256"], old.spki_sha256);
    assert_eq!(fresh.server_name, "Old");
    assert_ne!(fresh.spki_sha256, old.spki_sha256, "a new key");
    assert!(store.state().devices.is_empty());
    assert!(port.app.core().identity_rotated());
    assert!(port.app.core().devices().is_empty());
    assert_eq!(port.app.core().remote_key_problem(), None);
    assert!(
        secrets.state().contains_key(&fresh.key_account()),
        "the new key is stored"
    );
    drop(port);

    // The key is there now: a restart keeps everything.
    let again = port_with(FakeHost::default(), secrets, store.clone());
    assert_eq!(
        store.state().identity.as_ref().unwrap().spki_sha256,
        fresh.spki_sha256
    );
    assert!(!again.app.core().identity_rotated());
}

/// An identity and its key as the build on rcgen 0.14.10 and `ring` made
/// them (`make_identity`, a P-256 key), for this test only: they protect
/// nothing.
const OLD_BUILD_IDENTITY: &str = r#"{"schema_version":1,"server_id":"6f1d2c3b-4a59-4e87-9d10-2b3c4d5e6f70","server_name":"Old build fixture","certificate":"MIIBeDCCAR6gAwIBAgIUPJKYvJ/+URqHAzN9OlhoVcPiVDMwCgYIKoZIzj0EAwIwOzE5MDcGA1UEAwwwU3dpdGNoYm9hcmQgNmYxZDJjM2ItNGE1OS00ZTg3LTlkMTAtMmIzYzRkNWU2ZjcwMCAXDTc1MDEwMTAwMDAwMFoYDzQwOTYwMTAxMDAwMDAwWjA7MTkwNwYDVQQDDDBTd2l0Y2hib2FyZCA2ZjFkMmMzYi00YTU5LTRlODctOWQxMC0yYjNjNGQ1ZTZmNzAwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAASsoMtk8H4z0VuFhq6kxqA9RyPAhnKJIMClYBswvtdf9cCxlO6oQV0FBCFOweD+BzAO5wI7bZdV+Y8YjfukQRa4MAoGCCqGSM49BAMCA0gAMEUCIQC5NM6XHngGpDLUMQgcy3Cn8+O5MCps/Y+mtcsc9V21LAIgQV1/KnbfEd6BnyJmYObyPCGt5knXsffysrRINut80/g=","spki_sha256":"c33523d520304af6536a100367cc413ebb7aea082b130895ff32a7bd2384406e","created":{"secs_since_epoch":1797549191,"nanos_since_epoch":37518000},"listen":{"lan":false,"port":43187}}"#;
const OLD_BUILD_KEY: &str = concat!(
    "-----BEGIN PRIVATE KEY-----\n",
    "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgm2rmGBT1P9MyZIm4\n",
    "4A34Qp39EiTC/fB9MVGwP/YY3O6hRANCAASsoMtk8H4z0VuFhq6kxqA9RyPAhnKJ\n",
    "IMClYBswvtdf9cCxlO6oQV0FBCFOweD+BzAO5wI7bZdV+Y8YjfukQRa4\n",
    "-----END PRIVATE KEY-----\n",
);

/// An installation made and paired before the move to aws-lc-rs starts
/// with its files untouched, the same pinned hash, and its device's
/// token still good: the provider and key-type change must never cost
/// a pairing.
#[test]
fn an_identity_made_by_an_older_build_loads_with_its_hash_and_devices() {
    let identity: switchboard::ports::remote::Identity =
        serde_json::from_str(OLD_BUILD_IDENTITY).unwrap();
    let token = "an-old-device-token";
    let device = switchboard::ports::remote::PairedDevice {
        id: uuid::Uuid::new_v4(),
        name: "Paired before".into(),
        scope: Scope::Read,
        token_sha256: remote::token_sha256(token),
        created: std::time::SystemTime::UNIX_EPOCH,
        last_seen: None,
        agent: false,
    };
    let store = FakeRemoteStore::default();
    {
        let mut state = store.state();
        state.identity = Some(identity.clone());
        state.devices.push(device.clone());
    }
    let secrets = FakeSecrets::default();
    secrets
        .state()
        .insert(identity.key_account(), OLD_BUILD_KEY.to_owned());
    let mut port = port_with(FakeHost::default(), secrets.clone(), store.clone());

    assert_eq!(store.state().identity.as_ref(), Some(&identity));
    assert_eq!(store.state().devices, vec![device]);
    assert_eq!(
        secrets.state()[&identity.key_account()],
        OLD_BUILD_KEY,
        "the key is not remade"
    );
    assert!(!port.app.core().identity_rotated());

    let (_, info) = get(&mut port, "/api/v1/info", None);
    assert_eq!(
        info["body"]["spki_sha256"],
        "c33523d520304af6536a100367cc413ebb7aea082b130895ff32a7bd2384406e"
    );
    assert_eq!(get(&mut port, "/api/v1/projects", Some(token)).0, 200);
}

/// A host paired with one device, and the stores its app starts on.
struct KeyFixture {
    identity: Identity,
    /// The key the identity's certificate was made over.
    key: String,
    device: PairedDevice,
    store: FakeRemoteStore,
    secrets: FakeSecrets,
}

impl KeyFixture {
    /// The good identity with `stored` in the secret store as its key.
    fn with_key(stored: &str) -> Self {
        let fixture = Self::good();
        fixture.store_key(stored);
        fixture
    }

    fn good() -> Self {
        let (identity, key) = remote::make_identity(None, "Desk", Listen::default()).unwrap();
        let device = PairedDevice {
            id: uuid::Uuid::new_v4(),
            name: "Pad".into(),
            scope: Scope::Read,
            token_sha256: "ab".repeat(32),
            created: SystemTime::UNIX_EPOCH,
            last_seen: None,
            agent: false,
        };
        let store = FakeRemoteStore::default();
        store.state().identity = Some(identity.clone());
        store.state().devices.push(device.clone());
        let fixture = Self {
            identity,
            key,
            device,
            store,
            secrets: FakeSecrets::default(),
        };
        fixture.store_key(&fixture.key);
        fixture
    }

    fn store_key(&self, key: &str) {
        self.secrets
            .state()
            .insert(self.identity.key_account(), key.to_owned());
    }

    fn stored_key(&self) -> String {
        self.secrets.state()[&self.identity.key_account()].clone()
    }

    /// The app started on these stores, not yet asked to listen: in the
    /// states under test the port must refuse.
    fn start(&self) -> SwitchboardApp {
        let mut app = SwitchboardApp::with_services(Services {
            secrets: Arc::new(self.secrets.clone()),
            remote: Box::new(self.store.clone()),
            ..fakes::services()
        });
        app.ui_state.prompt_boxes.native = false;
        app.start();
        app.set_remote_port_override(Some(0));
        app
    }

    /// Nothing was thrown away, in the files or in the core.
    fn assert_pairings_kept(&self, app: &SwitchboardApp) {
        assert_eq!(self.store.state().identity.as_ref(), Some(&self.identity));
        assert_eq!(self.store.state().devices, vec![self.device.clone()]);
        assert_eq!(app.core().identity(), Some(&self.identity));
        assert_eq!(app.core().devices(), std::slice::from_ref(&self.device));
        assert!(!app.core().identity_rotated());
    }

    /// The port is silent and a listen is refused for `problem`.
    fn assert_refused(app: &mut SwitchboardApp, problem: &RemoteKeyProblem) {
        assert_eq!(app.core().remote_key_problem(), Some(problem));
        let refused = app.listen_remote(|| {}).expect_err("the port must refuse");
        assert_eq!(refused.to_string(), problem.why());
        assert!(app.remote_addr().is_none());
    }

    /// A start kept everything and said why once. Hands back the app
    /// and the problem.
    fn start_refused(&self) -> (SwitchboardApp, RemoteKeyProblem) {
        let before = self.secrets.state().clone();
        let mut app = self.start();
        self.assert_pairings_kept(&app);
        assert_eq!(*self.secrets.state(), before, "the secrets are untouched");
        let problem = app.core().remote_key_problem().expect("a problem").clone();
        assert_eq!(errors(&app), [problem.why()]);
        Self::assert_refused(&mut app, &problem);
        (app, problem)
    }

    /// The owner's button worked: a new key under the same server id, no
    /// device, and a port that listens.
    fn assert_remade(&self, app: &SwitchboardApp) {
        let fresh = self.store.state().identity.clone().unwrap();
        assert_eq!(fresh.server_id, self.identity.server_id);
        assert_eq!(fresh.server_name, self.identity.server_name);
        assert_eq!(fresh.listen, self.identity.listen);
        assert_ne!(fresh.spki_sha256, self.identity.spki_sha256);
        assert_eq!(
            remote::spki_sha256_of_key(&self.stored_key()).unwrap(),
            fresh.spki_sha256,
            "the stored key is the new identity's"
        );
        assert_eq!(app.core().identity(), Some(&fresh));
        assert!(self.store.state().devices.is_empty());
        assert!(app.core().devices().is_empty());
        assert!(app.core().identity_rotated());
        assert_eq!(app.core().remote_key_problem(), None);
        assert!(app.remote_addr().is_some(), "the port listens");
    }
}

fn errors(app: &SwitchboardApp) -> Vec<String> {
    app.core()
        .notices()
        .iter()
        .filter(|n| n.is_error)
        .map(|n| n.text.clone())
        .collect()
}

/// Another key for the same installation, as a build that rotated it
/// would have stored.
fn another_key(identity: &Identity) -> (Identity, String) {
    remote::make_identity(
        Some(identity.server_id),
        &identity.server_name,
        identity.listen.clone(),
    )
    .unwrap()
}

/// A key this build cannot parse is there, not missing: nothing is
/// remade or cleared, the port refuses, and neither the notice nor the
/// refusal quotes the key.
#[test]
fn a_key_that_does_not_parse_keeps_the_pairings_and_refuses_to_listen() {
    let half = &OLD_BUILD_KEY[..OLD_BUILD_KEY.len() / 2];
    // A blank line inside the block: the PEM reader quotes the line
    // before it in its own error.
    let split = OLD_BUILD_KEY.replacen("ZIm4\n", "ZIm4\n\n", 1);
    for key in ["not a pem", half, &split] {
        let fixture = KeyFixture::with_key(key);
        let (app, problem) = fixture.start_refused();
        assert!(
            matches!(problem, RemoteKeyProblem::Unparseable(_)),
            "{problem:?}"
        );
        let notice = errors(&app).remove(0);
        for line in key.lines().filter(|l| !l.is_empty()) {
            assert!(!notice.contains(line), "the key is quoted: {notice}");
        }
    }
}

/// A key that parses and is not the identity's is kept too, also when
/// it is the certificate's and only the stored hash differs, which the
/// TLS setup alone would accept.
#[test]
fn a_key_that_does_not_match_keeps_the_pairings_and_refuses_to_listen() {
    let mut fixture = KeyFixture::good();
    let (_, other) = another_key(&fixture.identity);
    fixture.store_key(&other);
    let (_, problem) = fixture.start_refused();
    assert_eq!(problem, RemoteKeyProblem::Mismatch);

    fixture.store_key(&fixture.key);
    fixture.identity.spki_sha256 = "cd".repeat(32);
    fixture.store.state().identity = Some(fixture.identity.clone());
    assert!(remote::tls_config(&fixture.identity, &fixture.key).is_ok());
    let (_, problem) = fixture.start_refused();
    assert_eq!(problem, RemoteKeyProblem::Mismatch);
}

#[test]
fn a_key_the_store_will_not_give_keeps_the_pairings_and_refuses_to_listen() {
    let fixture = KeyFixture::good();
    fixture.secrets.set_failing(true);
    let (_, problem) = fixture.start_refused();
    assert!(
        matches!(problem, RemoteKeyProblem::Unreadable(_)),
        "{problem:?}"
    );
}

/// The owner's button, from each state: a new identity under the same
/// id, the devices cleared, and the port up without a restart. With a
/// good key the same action changes nothing.
#[test]
fn the_owner_can_make_a_new_identity_from_every_unusable_key() {
    let unparseable = KeyFixture::with_key("not a pem");
    let mismatch = KeyFixture::good();
    mismatch.store_key(&another_key(&mismatch.identity).1);
    let unreadable = KeyFixture::good();
    unreadable.secrets.set_failing(true);
    for fixture in [unparseable, mismatch, unreadable] {
        let (mut app, _) = fixture.start_refused();
        // The store answers again by the time the owner clicks.
        fixture.secrets.set_failing(false);
        app.dispatch(AppAction::RemakeRemoteIdentity);
        fixture.assert_remade(&app);
        app.listen_remote(|| {}).expect("a later listen works too");
    }

    let good = KeyFixture::good();
    let mut app = good.start();
    app.dispatch(AppAction::RemakeRemoteIdentity);
    good.assert_pairings_kept(&app);
    assert_eq!(good.stored_key(), good.key);
    assert!(errors(&app).is_empty());
}

/// A store that refuses the new key, or the new `identity.json`, costs
/// no pairing: the owner is told which failed, the port stays refused,
/// and the button works once the store does.
#[test]
fn a_new_identity_that_cannot_be_saved_clears_no_device() {
    type Break = fn(&KeyFixture, bool);
    let cases: [(Break, &str); 2] = [
        (|f, on| f.secrets.set_failing_writes(on), "store the key: "),
        (
            |f, on| {
                f.store.state().fail_save_identity = on.then(|| "disk full".to_owned());
            },
            "write identity.json: ",
        ),
    ];
    for (set_broken, what) in cases {
        let fixture = KeyFixture::with_key("not a pem");
        let (mut app, problem) = fixture.start_refused();
        set_broken(&fixture, true);
        for attempt in 1..=2 {
            app.dispatch(AppAction::RemakeRemoteIdentity);
            fixture.assert_pairings_kept(&app);
            let errors = errors(&app);
            assert_eq!(errors.len(), 1 + attempt, "{errors:?}");
            assert!(errors[attempt].contains(what), "{errors:?}");
            KeyFixture::assert_refused(&mut app, &problem);
        }
        set_broken(&fixture, false);
        app.dispatch(AppAction::RemakeRemoteIdentity);
        fixture.assert_remade(&app);
    }
}

/// A device file that cannot be cleared after the new identity is saved
/// leaves the list as the file has it, and says so.
#[test]
fn a_device_file_that_cannot_be_cleared_keeps_the_list_in_step() {
    let fixture = KeyFixture::with_key("not a pem");
    let (mut app, _) = fixture.start_refused();
    fixture.store.state().fail_save_devices = Some("disk full".into());
    app.dispatch(AppAction::RemakeRemoteIdentity);
    assert_eq!(app.core().devices(), std::slice::from_ref(&fixture.device));
    assert_eq!(fixture.store.state().devices, vec![fixture.device.clone()]);
    let errors = errors(&app);
    assert!(errors.last().unwrap().contains("revoke"), "{errors:?}");
    assert_eq!(app.core().remote_key_problem(), None);
}

/// The app stopped after the new key was stored and before
/// `identity.json` was: the next start sees another key's identity,
/// keeps the pairings, and the button finishes the job.
#[test]
fn a_stop_between_the_new_key_and_its_identity_is_recovered_by_the_button() {
    let fixture = KeyFixture::with_key("not a pem");
    {
        let (mut app, _) = fixture.start_refused();
        // The same files as a stop there leaves: the key, and no more.
        fixture.store.state().fail_save_identity = Some("stopped".into());
        app.dispatch(AppAction::RemakeRemoteIdentity);
        fixture.store.state().fail_save_identity = None;
    }
    assert!(remote::spki_sha256_of_key(&fixture.stored_key()).is_ok());
    let (mut app, problem) = fixture.start_refused();
    assert_eq!(problem, RemoteKeyProblem::Mismatch);
    app.dispatch(AppAction::RemakeRemoteIdentity);
    fixture.assert_remade(&app);
}

#[test]
fn two_instances_have_distinct_identities_and_a_read_only_one_does_not_listen() {
    let mut a = port();
    let mut b = port();
    let (_, ia) = get(&mut a, "/api/v1/info", None);
    let (_, ib) = get(&mut b, "/api/v1/info", None);
    assert_ne!(ia["body"]["server_id"], ib["body"]["server_id"]);
    assert_ne!(ia["body"]["spki_sha256"], ib["body"]["spki_sha256"]);
    assert_ne!(ia["epoch"], ib["epoch"]);
    // B's pin does not open A.
    let result = http(a.addr, &b.client, "GET", "/api/v1/info", None, "");
    assert!(result.is_err());

    let services = Services {
        store: Box::new(MemoryStore {
            lock_result: Some(false),
            ..MemoryStore::default()
        }),
        ..fakes::services()
    };
    let mut app = SwitchboardApp::with_services(services);
    // The editors a draft is read from save through a fake dialog.
    app.ui_state.prompt_boxes.native = false;
    app.start();
    app.set_remote_port_override(Some(0));
    assert!(app.listen_remote(|| {}).is_err());
    assert!(app.remote_addr().is_none());
}

/// A changed address rebinds the port; a changed name does not.
#[test]
fn a_change_of_address_rebinds_the_port() {
    let mut port = port();
    let before = port.app.remote_addr().unwrap();
    port.app.dispatch(AppAction::SetServerName("Desk".into()));
    assert_eq!(
        port.app.remote_addr(),
        Some(before),
        "a rename keeps the socket"
    );
    assert_eq!(
        port.remote.state().identity.as_ref().unwrap().server_name,
        "Desk"
    );
    port.app.dispatch(AppAction::SetRemoteListen {
        lan: false,
        port: 43199,
    });
    let after = port.app.remote_addr().unwrap();
    assert_ne!(after, before, "rebound");
    assert!(after.ip().is_loopback());
    port.addr = after;
    let (status, _) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200, "served on the new socket");
}

/// Bonjour follows the listen preference: nothing on loopback, the
/// record while the port is on the local network, under the current
/// name, and withdrawn when the owner turns the network off.
#[test]
fn bonjour_advertises_only_while_the_port_is_on_the_lan() {
    let mut port = port();
    assert_eq!(
        port.advertiser.current(),
        None,
        "loopback is not advertised"
    );
    // The core refuses port 0; the test's override still picks a free one.
    port.app.dispatch(AppAction::SetRemoteListen {
        lan: true,
        port: 43187,
    });
    let addr = port.app.remote_addr().unwrap();
    assert!(addr.ip().is_unspecified(), "bound to every interface");
    let ad = port.advertiser.current().expect("advertised on the LAN");
    let identity = port.remote.state().identity.clone().unwrap();
    assert_eq!(ad.port, addr.port());
    assert_eq!(ad.server_id, identity.server_id);
    assert_eq!(ad.server_name, identity.server_name);
    assert!(
        ad.instance.starts_with(&identity.server_name),
        "{:?} carries the display name",
        ad.instance
    );
    assert!(
        ad.instance
            .contains(&identity.server_id.simple().to_string()[..6]),
        "{:?} carries a short id suffix",
        ad.instance
    );
    let txt = ad.txt();
    assert!(txt.contains(&("v".to_owned(), "1".to_owned())));
    assert!(txt.contains(&("id".to_owned(), identity.server_id.to_string())));
    assert!(
        !txt.iter().any(|(_, v)| v == &identity.spki_sha256),
        "no key material in the TXT records"
    );

    port.app.dispatch(AppAction::SetServerName("Desk".into()));
    let renamed = port.advertiser.current().expect("still advertised");
    assert_eq!(renamed.server_name, "Desk");
    assert!(renamed.instance.starts_with("Desk ("));
    assert_eq!(
        port.app.remote_addr(),
        Some(addr),
        "a rename re-advertises without rebinding"
    );

    port.app.dispatch(AppAction::SetRemoteListen {
        lan: false,
        port: 43187,
    });
    assert_eq!(port.advertiser.current(), None, "withdrawn off the LAN");
    assert!(port.app.remote_addr().unwrap().ip().is_loopback());
}

/// The Swift client's fixtures: one reply of each shape the port sends,
/// as `client/Fixtures/*.json`. The committed files must still decode
/// as the wire types here (the `reply` tag put back), and the Swift
/// tests decode the same files, so a shape change on either side fails
/// a test. `SWITCHBOARD_WRITE_FIXTURES=1` rewrites them from a seeded
/// port.
/// Every fixture from a seeded port, written to `dir`.
#[allow(clippy::too_many_lines)] // one entry per fixture
fn write_fixtures(dir: &std::path::Path) {
    let mut port = port_dispatching(tickets_status());
    let mut scripted = conversation(2);
    scripted.turns[1].final_text = "pong".into();
    port.transcripts.set(Some(scripted));
    let (space, project, session) = seed(&mut port, "ticket 1\nnotes with two lines");
    launched(&mut port, &session);
    let (command, _) = command_with_run(&mut port, &project, "$ make\nbuilding\n");
    let record = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let pane = HostId(record.host_name());
    port.host.state().statuses.push(HostStatus {
        id: pane.clone(),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: None,
        title: None,
    });
    port.host
        .state()
        .snapshots
        .insert(pane, "$ claude\n> fix the test\n\n".into());
    port.app.poll_now();
    control(
        &mut port,
        Request::new(
            "st",
            Body::SetNew {
                space: space.clone(),
                name: "Desk".into(),
            },
        ),
    );
    // A fixed name: the fake's default is this machine's hostname.
    port.app
        .dispatch(AppAction::SetServerName("Desk Mac".into()));
    let identity = port.remote.state().identity.clone().unwrap();
    let (_, info) = get(&mut port, "/api/v1/info", None);
    port.app.dispatch(AppAction::OpenPairing {
        code: "ABCD2345".into(),
        scope: Scope::Read,
        agent: false,
    });
    let body = serde_json::json!({
        "code": "ABCD2345", "device_name": "Vision Pro", "spki_sha256": identity.spki_sha256
    });
    let (_, paired) = call(&mut port, "POST", "/api/v1/pair", None, &body.to_string());
    let token = paired["body"]["token"].as_str().unwrap().to_owned();
    let t = Some(token.as_str());
    let mut files = vec![
        ("info", info),
        ("pair", paired),
        ("projects", get(&mut port, "/api/v1/projects", t).1),
        ("spaces", get(&mut port, "/api/v1/spaces", t).1),
        (
            "sets",
            get(&mut port, &format!("/api/v1/spaces/{space}/sets"), t).1,
        ),
        (
            "sessions",
            get(
                &mut port,
                &format!("/api/v1/projects/{project}/sessions"),
                t,
            )
            .1,
        ),
        (
            "session",
            get(&mut port, &format!("/api/v1/sessions/{session}"), t).1,
        ),
        ("waiting", get(&mut port, "/api/v1/waiting", t).1),
        (
            "screen",
            get(&mut port, &format!("/api/v1/sessions/{session}/screen"), t).1,
        ),
        ("error", get(&mut port, "/api/v1/projects", None).1),
        (
            "pin",
            serde_json::json!({
                "certificate": identity.certificate,
                "spki_sha256": identity.spki_sha256,
            }),
        ),
    ];
    // The command fixtures need the control scope.
    let device = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device,
        scope: Scope::Control,
    });
    files.extend(content_fixtures(&mut port, &session, &command, &token));
    files.push((
        "created",
        call(
            &mut port,
            "POST",
            &format!("/api/v1/projects/{project}/sessions"),
            t,
            r#"{"op":"fixture-new","name":"explorer","kind":"claude","prompt":"Look around."}"#,
        )
        .1,
    ));
    files.push(("file", file_fixture(&mut port, &space, &token)));
    for (name, value) in &mut files {
        if *name == "pair" {
            // A fixture never carries a real token.
            value["body"]["token"] = serde_json::json!("A".repeat(43));
        }
        let text = serde_json::to_string_pretty(value).unwrap();
        std::fs::write(dir.join(format!("{name}.json")), text + "\n").unwrap();
    }
}

/// The fixture ticket's notes, read by the key its listing gave.
fn ticket_file_fixture(port: &mut Port, t: Option<&str>) -> serde_json::Value {
    let (_, ticket) = get(port, "/api/v1/dispatch/tickets/t1", t);
    let key = ticket["body"]["attempts"][0]["files"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    get(port, &format!("/api/v1/dispatch/tickets/t1/files/{key}"), t).1
}

/// A pinned file of a project with a root on disk, read.
fn file_fixture(port: &mut Port, space: &str, token: &str) -> serde_json::Value {
    let root = tempfile::Builder::new()
        .prefix("sbfix")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir(root.path().join("docs")).unwrap();
    std::fs::write(
        root.path().join("docs/plan.md"),
        "# Plan\n\n1. Fix the test.\n",
    )
    .unwrap();
    let pinned = project_with_root(port, space, root.path());
    pin_files(port, space, &pinned, &["docs/plan.md"]);
    get(
        port,
        &format!("/api/v1/projects/{pinned}/files/docs/plan.md"),
        Some(token),
    )
    .1
}

/// The content replies: a page, the last response, the runs, a tail.
fn content_fixtures(
    port: &mut Port,
    session: &str,
    command: &str,
    token: &str,
) -> Vec<(&'static str, serde_json::Value)> {
    let t = Some(token);
    vec![
        (
            "conversation",
            get(
                port,
                &format!("/api/v1/sessions/{session}/conversation?limit=1"),
                t,
            )
            .1,
        ),
        (
            "turn",
            get(
                port,
                &format!("/api/v1/sessions/{session}/conversation/1"),
                t,
            )
            .1,
        ),
        (
            "last_response",
            get(
                port,
                &format!("/api/v1/sessions/{session}/last-response"),
                t,
            )
            .1,
        ),
        (
            "runs",
            get(port, &format!("/api/v1/sessions/{command}/runs"), t).1,
        ),
        (
            "run_output",
            get(
                port,
                &format!("/api/v1/sessions/{command}/runs/1/output"),
                t,
            )
            .1,
        ),
        (
            "command",
            call(
                port,
                "POST",
                &format!("/api/v1/sessions/{session}/send"),
                t,
                r#"{"op":"fixture-send","text":"ping"}"#,
            )
            .1,
        ),
        ("tickets", get(port, "/api/v1/dispatch/tickets", t).1),
        ("ticket", get(port, "/api/v1/dispatch/tickets/t1", t).1),
        (
            "decided",
            call(
                port,
                "POST",
                "/api/v1/dispatch/tickets/t1/decide",
                t,
                r#"{"decision":"d1","answer":"frontend"}"#,
            )
            .1,
        ),
        ("ticket_events", get(port, "/api/v1/dispatch/tickets/t1/events", t).1),
        ("ticket_file", ticket_file_fixture(port, t)),
        (
            "closed",
            call(port, "POST", "/api/v1/dispatch/tickets/t3/close", t, "{}").1,
        ),
        ("op_status", get(port, "/api/v1/ops/fixture-send", t).1),
        (
            "draft",
            call(
                port,
                "POST",
                &format!("/api/v1/sessions/{session}/dictation"),
                t,
                r#"{"session":7,"events":[{"sequence":1,"kind":"started"},{"sequence":2,"kind":"voice_started","utterance":1},{"sequence":3,"kind":"final","utterance":1,"text":"Fix the test."},{"sequence":4,"kind":"partial","utterance":2,"revision":1,"text":"and run"}]}"#,
            )
            .1,
        ),
    ]
}

#[test]
fn the_client_fixtures_decode_on_both_sides() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("client/Fixtures");
    if std::env::var_os("SWITCHBOARD_WRITE_FIXTURES").is_some() {
        write_fixtures(&dir);
    }
    let read = |name: &str| -> serde_json::Value {
        let path = dir.join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"))
    };
    for (name, tag) in [
        ("projects", "projects"),
        ("spaces", "spaces"),
        ("sets", "sets"),
        ("sessions", "sessions"),
        ("session", "session"),
        ("waiting", "waiting"),
        ("screen", "screen"),
    ] {
        let fixture = read(name);
        assert!(fixture["epoch"].is_string(), "{name}: epoch");
        assert!(fixture["revision"].is_u64(), "{name}: revision");
        let mut body = fixture["body"].clone();
        body["reply"] = serde_json::json!(tag);
        let reply: Reply = serde_json::from_value(body)
            .unwrap_or_else(|e| panic!("{name}.json no longer decodes as the wire type: {e}"));
        assert!(
            !matches!(reply, Reply::Failed { .. }),
            "{name}: a failure fixture"
        );
    }
    // The content shapes have no wire type on the control side; they
    // are checked by field.
    let page = read("conversation");
    assert_eq!(page["body"]["next"], 2);
    assert_eq!(page["body"]["turns"][0]["n"], 1);
    let last = read("last_response");
    assert_eq!(last["body"]["n"], 2);
    assert!(last["body"]["text"].is_string());
    let runs = read("runs");
    assert_eq!(runs["body"]["runs"][0]["n"], 1);
    let output = read("run_output");
    assert_eq!(output["body"]["n"], 1);
    assert!(output["body"]["text"].is_string());
    let file = read("file");
    assert_eq!(file["body"]["path"], "docs/plan.md");
    assert!(file["body"]["text"].is_string() && file["body"]["size"].is_u64());
    let tickets = read("tickets");
    assert_eq!(tickets["body"]["connected"], true);
    assert_eq!(tickets["body"]["tickets"][0]["id"], "t1");
    assert_eq!(
        tickets["body"]["tickets"][0]["decisions"][0]["name"],
        "lanes"
    );
    let ticket = read("ticket");
    assert!(ticket["body"]["body"].is_string());
    assert_eq!(ticket["body"]["attempts"][0]["n"], 1);
    let decided = read("decided");
    assert_eq!(decided["body"]["decision"]["id"], "d1");
    let events = read("ticket_events");
    assert_eq!(events["body"]["events"][0]["kind"], "stage");
    let file = read("ticket_file");
    assert!(file["body"]["text"].is_string());
    let closed = read("closed");
    assert_eq!(closed["body"]["ticket"]["state"], "closing");
    let created = read("created");
    assert_eq!(created["body"]["made"][0]["kind"], "session");
    let draft = read("draft");
    assert_eq!(draft["body"]["draft"]["text"], "Fix the test. and run");
    assert_eq!(draft["body"]["draft"]["status"], "listening");
    let info = read("info");
    assert_eq!(info["body"]["protocol"], 1);
    assert!(info["body"]["spki_sha256"].is_string());
    let pair = read("pair");
    assert_eq!(pair["body"]["token"].as_str().map(str::len), Some(43));
    assert_eq!(pair["body"]["scope"], "read");
    let error = read("error");
    assert_eq!(code(&error), "unauthorized");
    let pin = read("pin");
    let der = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        pin["certificate"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(
        remote::spki_sha256_of_cert(&der).unwrap(),
        pin["spki_sha256"].as_str().unwrap(),
        "the pin fixture's hash is the certificate's"
    );
}

// --- events

/// A device's event subscription: a thread holding the WebSocket over
/// the pinned connection, each text frame handed over `frames`, the
/// close as an `Err`. While `paused` the thread reads nothing, which is
/// how a test makes a subscriber fall behind.
/// What the test sends down its subscriber's socket.
enum Out {
    Text(String),
    Close,
}

struct Subscriber {
    frames: std::sync::mpsc::Receiver<Result<String, String>>,
    outbox: std::sync::mpsc::Sender<Out>,
    paused: Arc<std::sync::atomic::AtomicBool>,
}

impl Subscriber {
    /// A `watch` or `unwatch` frame for a screen.
    fn send(&self, kind: &str, resource_kind: &str, id: &str) {
        let text = serde_json::json!({
            "type": kind,
            "resource": { "kind": resource_kind, "id": id },
        })
        .to_string();
        self.outbox.send(Out::Text(text)).expect("socket thread");
    }

    /// Close the socket from the device's side.
    fn close(&self) {
        let _ = self.outbox.send(Out::Close);
    }
}

fn subscribe(port: &mut Port, token: &str) -> Subscriber {
    subscribe_at(port, token, "/api/v1/events")
}

/// A subscription at `path`, for its query (`?scope=all`).
fn subscribe_at(port: &mut Port, token: &str, path: &str) -> Subscriber {
    let bearer = vec![("Authorization".to_owned(), format!("Bearer {token}"))];
    subscribe_with(port, bearer, path).expect("subscribed")
}

/// A subscription at `path` with these handshake headers, or why the
/// upgrade did not give `hello`.
fn subscribe_with(
    port: &mut Port,
    headers: Vec<(String, String)>,
    path: &str,
) -> Result<Subscriber, String> {
    let addr = port.addr;
    let url = format!("wss://localhost{path}");
    let config = Arc::clone(&port.client);
    let (tx, frames) = std::sync::mpsc::channel();
    let (outbox, out_rx) = std::sync::mpsc::channel::<Out>();
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hold = Arc::clone(&paused);
    std::thread::spawn(move || {
        let tcp = TcpStream::connect(addr).expect("connect");
        let conn = ClientConnection::new(config, ServerName::try_from("localhost").unwrap())
            .expect("client");
        let mut s = StreamOwned::new(conn, tcp);
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock).expect("handshake");
        }
        let mut request = url.into_client_request().unwrap();
        for (name, value) in headers {
            let name = tungstenite::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
            request.headers_mut().insert(name, value.parse().unwrap());
        }
        let (mut ws, _) = match tungstenite::client(request, s) {
            Ok(ok) => ok,
            Err(e) => {
                let _ = tx.send(Err(format!("upgrade refused: {e}")));
                return;
            }
        };
        // A short read timeout, so the outbox is looked at between
        // frames; the library keeps a part-read frame across it.
        ws.get_mut()
            .sock
            .set_read_timeout(Some(Duration::from_millis(20)))
            .expect("timeout");
        loop {
            while hold.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            for out in out_rx.try_iter() {
                match out {
                    Out::Text(text) => ws.send(tungstenite::Message::text(text)).expect("send"),
                    Out::Close => {
                        let _ = ws.close(None);
                        let _ = ws.flush();
                        return;
                    }
                }
            }
            match ws.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    if tx.send(Ok(text.to_string())).is_err() {
                        return;
                    }
                }
                Ok(tungstenite::Message::Close(_)) => {
                    let _ = tx.send(Err("closed".into()));
                    return;
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => {
                    let _ = tx.send(Err(format!("closed: {e}")));
                    return;
                }
            }
        }
    });
    let subscriber = Subscriber {
        frames,
        outbox,
        paused,
    };
    let hello = next_frame(port, &subscriber, 5).ok_or("no frame")??;
    let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(hello["type"], "hello", "{hello}");
    Ok(subscriber)
}

/// The next frame within `secs`, the app serving meanwhile.
fn next_frame(port: &mut Port, s: &Subscriber, secs: u64) -> Option<Result<String, String>> {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        port.app.serve_pending();
        match s.frames.try_recv() {
            Ok(frame) => return Some(frame),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        if std::time::Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Every event frame that arrives before 300 ms of silence, parsed.
fn events(port: &mut Port, s: &Subscriber) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut quiet = std::time::Instant::now();
    loop {
        port.app.serve_pending();
        match s.frames.try_recv() {
            Ok(Ok(text)) => {
                out.push(serde_json::from_str(&text).unwrap());
                quiet = std::time::Instant::now();
                continue;
            }
            Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        if quiet.elapsed() > Duration::from_millis(300) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    out
}

/// `(type, kind, id)` of each event, for comparing.
fn resources(events: &[serde_json::Value]) -> Vec<(String, String, String)> {
    events
        .iter()
        .map(|e| {
            (
                e["type"].as_str().unwrap_or("").to_owned(),
                e["resource"]["kind"].as_str().unwrap_or("").to_owned(),
                e["resource"]["id"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

#[test]
fn a_subscriber_gets_hello_then_changed_and_removed_as_the_state_moves() {
    let mut port = port();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let sub = subscribe(&mut port, &token);
    assert_eq!(port.app.subscriber_count(), 1);
    let before = port.app.revision();
    let (space, project, session) = seed(&mut port, "ticket 1");
    let got = events(&mut port, &sub);
    let moved = resources(&got);
    for expected in [
        ("changed", "space", space.as_str()),
        ("changed", "spaces", ""),
        ("changed", "project", project.as_str()),
        ("changed", "projects", ""),
        ("changed", "session", session.as_str()),
        ("changed", "sessions", project.as_str()),
    ] {
        let expected = (
            expected.0.to_owned(),
            expected.1.to_owned(),
            expected.2.to_owned(),
        );
        assert!(moved.contains(&expected), "{expected:?} in {moved:?}");
    }
    let identity = port.remote.state().identity.clone().unwrap();
    for event in &got {
        assert_eq!(event["server_id"], identity.server_id.to_string());
        assert!(event["revision"].as_u64().unwrap() > before, "{event}");
        assert!(event["at_ms"].as_u64().unwrap() > 0);
        assert!(event["epoch"].is_string());
    }
    assert_eq!(port.app.revision(), got.last().unwrap()["revision"]);

    let record = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    port.app.dispatch(AppAction::RemoveSession(record));
    let moved = resources(&events(&mut port, &sub));
    assert!(
        moved.contains(&("removed".into(), "session".into(), session.clone())),
        "{moved:?}"
    );
    assert!(
        moved.contains(&("changed".into(), "sessions".into(), project.clone())),
        "{moved:?}"
    );
}

/// Dispatch's worker records, a ticket's project and a worker session
/// with an op of Dispatch's `<ticket>-<nonce>` form, are the ticket
/// view's and not the browser's: a listing leaves them out and a plain
/// subscriber never hears of them, while `scope=all` gets everything.
/// A supervisor's records and the owner's own are listed as ever, and
/// a worker record is still read by its id.
/// A project added over the control port under `op`.
fn project_under_op(port: &mut Port, op: &str, space: &str, name: &str) -> String {
    let reply = control(
        port,
        Request::new(
            op,
            Body::ProjectAdd {
                space: space.to_owned(),
                name: name.into(),
                root: PathBuf::from("/tmp"),
            },
        ),
    );
    made_id(&reply, RecordKind::Project)
}

/// A session made over the control port under `op`.
fn session_under_op(port: &mut Port, op: &str, project: &str, name: &str) -> String {
    let reply = control(
        port,
        Request::new(
            op,
            Body::SessionNew {
                project: project.to_owned(),
                name: name.into(),
                session_kind: SessionKind::Claude,
                cwd: PathBuf::from("/tmp"),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: std::collections::BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        ),
    );
    made_id(&reply, RecordKind::Session)
}

/// The ids of a listing at `path`, under `key`.
fn listed(port: &mut Port, path: &str, token: &str, key: &str) -> Vec<String> {
    let (status, reply) = get(port, path, Some(token));
    assert_eq!(status, 200, "{reply}");
    reply["body"][key]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Dispatch's last status as a device reads it: a lanes decision open
/// on `t1`, one answered and one needing a note on `t2`, and `t3`
/// parked; `Orchard` has a supervisor session.
#[allow(clippy::too_many_lines)] // one status whole, read as the runner would answer it
/// The notes of the fixture ticket's first attempt, which the fake
/// Dispatch answers a read of.
const NOTES_PATH: &str = "/dispatch/tickets/t1/investigate/1/root/notes.md";
/// A screenshot in the fixture ticket's evidence, written to the disk
/// so the port reads it as the real runner's would be.
const SHOT_PATH: &str = "/tmp/switchboard-remote-tests/shot.png";
const SHOT_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nnot really a picture";

#[allow(clippy::too_many_lines)]
fn tickets_status() -> switchboard::ports::dispatch::Status {
    use switchboard::ports::dispatch::{
        AttemptView, BuildId, ChecksView, DecisionView, EvidenceView, LaneView, ProjectView,
        Status, SupervisorView, TicketView,
    };
    std::fs::create_dir_all("/tmp/switchboard-remote-tests").unwrap();
    // Tests share this path and `fs::write` empties the file first, so a
    // test reading it could see no bytes; a rename is all or nothing.
    let unique = format!(
        "{SHOT_PATH}.{}.{:?}",
        std::process::id(),
        std::thread::current().id()
    );
    std::fs::write(&unique, SHOT_BYTES).unwrap();
    std::fs::rename(&unique, SHOT_PATH).unwrap();
    let evidence = |rel: &str, path: &str, bytes: u64| EvidenceView {
        path: path.into(),
        rel: rel.into(),
        bytes,
        modified_ms: 4,
    };
    let decision = |id: &str, ticket: &str, name: &str, options: &[&str]| DecisionView {
        id: id.into(),
        ticket: ticket.into(),
        stage: "plan".into(),
        name: name.into(),
        question: format!("{name}?"),
        options: options.iter().map(|o| (*o).to_owned()).collect(),
        state: "pending".into(),
        made_ms: 10,
        ..DecisionView::default()
    };
    Status {
        data_dir: "/dispatch".into(),
        worktrees: "/wt".into(),
        projects: vec![ProjectView {
            name: "Orchard".into(),
            queue: vec!["t1".into(), "t2".into()],
            slots: 2,
            waiting_on_me: 1,
            running: 1,
            pending: 1,
            supervisor: Some(SupervisorView {
                session: Some("sup-session-id".into()),
                ..SupervisorView::default()
            }),
            ..ProjectView::default()
        }],
        tickets: vec![
            TicketView {
                id: "t2".into(),
                project: "Orchard".into(),
                kind: "github".into(),
                number: Some(9),
                title: "Roster import".into(),
                state: "active".into(),
                stages: vec!["investigate".into(), "plan".into()],
                stage: 1,
                decisions: vec![
                    DecisionView {
                        state: "answered".into(),
                        answer: Some("merge".into()),
                        ..decision("d2", "t2", "merge", &["merge", "park"])
                    },
                    DecisionView {
                        needs_note: vec!["park".into()],
                        recommendation: Some("rerun".into()),
                        ..decision("d3", "t2", "rerun", &["rerun", "park"])
                    },
                ],
                created_ms: 2,
                updated_ms: 20,
                ..TicketView::default()
            },
            TicketView {
                id: "t1".into(),
                project: "Orchard".into(),
                kind: "github".into(),
                number: Some(104),
                title: "One file per entry".into(),
                body: "Each entry in its own file.".into(),
                url: Some("https://example.invalid/issues/104".into()),
                state: "active".into(),
                stages: vec!["investigate".into(), "plan".into()],
                stage: 1,
                decisions: vec![DecisionView {
                    multiple: true,
                    recommendation: Some("frontend".into()),
                    head: Some("abcdef1234567890".into()),
                    ..decision("d1", "t1", "lanes", &["backend", "frontend"])
                }],
                lanes: vec![LaneView {
                    name: "frontend".into(),
                    branch: "t1-frontend".into(),
                    chosen: true,
                    ..LaneView::default()
                }],
                attempts: vec![AttemptView {
                    stage: "investigate".into(),
                    n: 1,
                    context: "root".into(),
                    kind: "agent".into(),
                    state: "complete".into(),
                    session: Some("worker-session-id".into()),
                    artifacts: vec![
                        ("notes".into(), NOTES_PATH.into()),
                        (
                            "token".into(),
                            "/dispatch/tickets/t1/investigate/1/root/token".into(),
                        ),
                    ],
                    secret: vec!["token".into()],
                    checks: Some(ChecksView {
                        head: "abc1234".into(),
                        exit: Some(0),
                        log: "/dispatch/tickets/t1/investigate/1/root/checks.log".into(),
                        env: false,
                    }),
                    evidence: vec![
                        evidence(
                            "probe.log",
                            "/dispatch/tickets/t1/investigate/1/root/evidence/probe.log",
                            12,
                        ),
                        evidence("shot.png", SHOT_PATH, SHOT_BYTES.len() as u64),
                    ],
                    started_ms: 3,
                    ended_ms: Some(4),
                    ..AttemptView::default()
                }],
                current_session: Some("worker-session-id".into()),
                created_ms: 1,
                updated_ms: 30,
                ..TicketView::default()
            },
            TicketView {
                id: "t3".into(),
                project: "Orchard".into(),
                kind: "manual".into(),
                title: "Parked one".into(),
                state: "parked".into(),
                reason: Some("owner's call".into()),
                stages: vec!["investigate".into()],
                closable: true,
                created_ms: 3,
                updated_ms: 40,
                ..TicketView::default()
            },
        ],
        runner: BuildId {
            version: env!("CARGO_PKG_VERSION").into(),
            ..BuildId::default()
        },
    }
}

#[test]
fn tickets_are_listed_with_their_standing_and_read_alone() {
    let mut port = port_dispatching(tickets_status());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets", t);
    assert_eq!(status, 200, "{reply}");
    let body = &reply["body"];
    assert_eq!(body["connected"], true);
    assert_eq!(body["projects"][0]["supervisor_session"], "sup-session-id");
    let ids: Vec<&str> = body["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["t1", "t2", "t3"],
        "oldest first, not the runner's order"
    );
    let t1 = &body["tickets"][0];
    assert_eq!(t1["standing"], "1 waiting on you");
    assert_eq!(
        (t1["waits"].as_bool(), t1["urgent"].as_bool()),
        (Some(true), Some(true))
    );
    assert_eq!(t1["stage"], "plan");
    assert_eq!(t1["decisions"][0]["question"], "lanes?");
    assert!(t1.get("body").is_none(), "the list leaves the body out");
    let t3 = &body["tickets"][2];
    assert_eq!(t3["standing"], "parked: owner's call");

    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/t1", t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["body"], "Each entry in its own file.");
    // The decision's head, for a paired Mac's ticket wait; a decision
    // with none leaves the field out.
    assert_eq!(reply["body"]["decisions"][0]["head"], "abcdef1234567890");
    let (_, t2) = get(&mut port, "/api/v1/dispatch/tickets/t2", t);
    assert!(t2["body"]["decisions"][0].get("head").is_none(), "{t2}");
    assert_eq!(reply["body"]["attempts"][0]["session"], "worker-session-id");
    assert_eq!(reply["body"]["lanes"][0]["branch"], "t1-frontend");
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/nope", t);
    assert_eq!((status, code(&reply)), (404, "not_found"));
}

#[test]
fn a_decision_is_answered_under_control_and_checked_against_the_record() {
    let mut port = port_dispatching(tickets_status());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let decide = "/api/v1/dispatch/tickets/t1/decide";
    let answer = r#"{"decision":"d1","answer":"frontend"}"#;
    let (status, reply) = call(&mut port, "POST", decide, t, answer);
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    let id = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Control,
    });
    let heard = subscribe(&mut port, &token);
    let (status, reply) = call(&mut port, "POST", decide, t, answer);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["decision"]["id"], "d1");

    // Not among the options; a note where the option needs one; a
    // decision answered as asked is answered again from the record,
    // and otherwise refused.
    let (status, reply) = call(
        &mut port,
        "POST",
        decide,
        t,
        r#"{"decision":"d1","answer":"ios"}"#,
    );
    assert_eq!((status, code(&reply)), (400, "bad_request"), "{reply}");
    let decide2 = "/api/v1/dispatch/tickets/t2/decide";
    let park = r#"{"decision":"d3","answer":"park"}"#;
    let (status, reply) = call(&mut port, "POST", decide2, t, park);
    assert_eq!((status, code(&reply)), (400, "bad_request"), "{reply}");
    let noted = r#"{"decision":"d3","answer":"park","note":"later"}"#;
    let (status, reply) = call(&mut port, "POST", decide2, t, noted);
    assert_eq!(status, 200, "{reply}");
    let again = r#"{"decision":"d2","answer":"merge"}"#;
    let (status, reply) = call(&mut port, "POST", decide2, t, again);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["decision"]["state"], "answered");
    let other = r#"{"decision":"d2","answer":"park"}"#;
    let (status, reply) = call(&mut port, "POST", decide2, t, other);
    assert_eq!((status, code(&reply)), (409, "answered"), "{reply}");

    // The next status answers the lanes question: the listing moved.
    let mut next = tickets_status();
    next.tickets[1].decisions[0].state = "answered".into();
    next.tickets[1].decisions[0].answer = Some("frontend".into());
    port.app.dispatch(AppAction::DispatchStatus(Some(next)));
    let kinds = resources(&events(&mut port, &heard));
    assert!(
        kinds
            .iter()
            .any(|(t, k, _)| t == "changed" && k == "tickets"),
        "{kinds:?}"
    );
    let (_, reply) = get(&mut port, "/api/v1/dispatch/tickets", t);
    let standing = reply["body"]["tickets"][0]["standing"].as_str().unwrap();
    assert!(standing.starts_with("held:"), "{standing}");
}

#[test]
fn a_tickets_files_are_listed_by_key_and_read_through_the_port() {
    use base64::Engine as _;
    let mut port = port_dispatching(tickets_status());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/t1", t);
    assert_eq!(status, 200, "{reply}");
    let attempt = &reply["body"]["attempts"][0];
    assert_eq!(attempt["checks"]["exit"], 0);
    let files = attempt["files"].as_array().unwrap();
    let names: Vec<&str> = files.iter().map(|f| f["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        ["notes", "token", "checks", "probe.log", "shot.png"],
        "artifacts, the checks log, then the evidence"
    );
    let kinds: Vec<&str> = files.iter().map(|f| f["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        ["artifact", "secret", "checks", "evidence", "evidence"]
    );
    assert_eq!(files[1]["inline"], false, "a secret artifact is never read");
    assert_eq!(files[4]["image"], true);
    assert_eq!(files[3]["bytes"], 12);
    let key = |i: usize| files[i]["key"].as_str().unwrap().to_owned();
    assert!(
        files.iter().all(|f| f.get("path").is_none()),
        "paths stay on the Mac"
    );

    // Text comes through the Mac's own read of Dispatch's port.
    let read = format!("/api/v1/dispatch/tickets/t1/files/{}", key(0));
    let (status, reply) = get(&mut port, &read, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["key"], key(0));
    assert_eq!(reply["body"]["text"], "Found it: one file each.\n");
    // Again, from the cache: the ticket has not changed.
    let (status, reply) = get(&mut port, &read, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["text"], "Found it: one file each.\n");

    // The fake has no text for the checks log: the runner's refusal.
    let read = format!("/api/v1/dispatch/tickets/t1/files/{}", key(2));
    let (status, reply) = get(&mut port, &read, t);
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
    let read = format!("/api/v1/dispatch/tickets/t1/files/{}", key(1));
    let (status, reply) = get(&mut port, &read, t);
    assert_eq!((status, code(&reply)), (415, "not_text"), "{reply}");

    // An image comes from the disk, as base64 with its media type.
    let read = format!("/api/v1/dispatch/tickets/t1/files/{}", key(4));
    let (status, reply) = get(&mut port, &read, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["media"], "image/png");
    let data = reply["body"]["data"].as_str().unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap(),
        SHOT_BYTES
    );
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/t1/files/nope", t);
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
}

#[test]
fn a_tickets_events_are_read_and_a_closable_ticket_is_closed() {
    let mut port = port_dispatching(tickets_status());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let events = "/api/v1/dispatch/tickets/t1/events";
    let (status, reply) = get(&mut port, events, t);
    assert_eq!(status, 200, "{reply}");
    let listed = reply["body"]["events"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1]["text"], "root #1 agent");
    assert_eq!(listed[1]["attempt"], "investigate/1");
    assert_eq!(reply["body"]["last"], 2);
    assert_eq!(reply["body"]["unavailable"], false);
    // Again, from the cache.
    let (status, reply) = get(&mut port, events, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["events"].as_array().unwrap().len(), 2);
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/nope/events", t);
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");

    // A close needs the control scope and a closable ticket.
    let close = "/api/v1/dispatch/tickets/t3/close";
    let (status, reply) = call(&mut port, "POST", close, t, "{}");
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    let id = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Control,
    });
    let (status, reply) = call(&mut port, "POST", close, t, "{}");
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["ticket"]["id"], "t3");
    assert_eq!(reply["body"]["ticket"]["state"], "closing");
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/tickets/t1/close",
        t,
        "{}",
    );
    assert_eq!((status, code(&reply)), (409, "not_closable"), "{reply}");
}

#[test]
fn a_parked_ticket_is_resumed_and_without_a_runner_the_tickets_still_read() {
    let mut port = port_dispatching(tickets_status());
    let token = pair(&mut port, "ABCD2345", Scope::Control, "Vision Pro");
    let t = Some(token.as_str());
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/tickets/t3/resume",
        t,
        "{}",
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["ticket"]["id"], "t3");
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/tickets/t1/resume",
        t,
        "{}",
    );
    assert_eq!((status, code(&reply)), (409, "not_parked"), "{reply}");

    port.app.dispatch(AppAction::DispatchStatus(None));
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets", t);
    assert_eq!(status, 200);
    assert_eq!(reply["body"]["connected"], false);
    assert_eq!(
        reply["body"]["tickets"].as_array().unwrap().len(),
        3,
        "the last seen"
    );
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/tickets/t3/resume",
        t,
        "{}",
    );
    assert_eq!((status, code(&reply)), (503, "dispatch_off"), "{reply}");
}

/// A short id is resolved in one read: the sessions of every project
/// whose id starts with it, by id, name and project and nothing else.
/// A worker session, and anything in a ticket's project whatever its
/// own op, is found only with `scope=all`; a prefix too short to be one
/// session's is refused, so the read never lists them all.
#[test]
fn a_session_prefix_is_read_across_projects_and_hides_workers_without_scope_all() {
    let mut port = port();
    let (space, project, session) = seed(&mut port, "notes nobody asked for");
    let ticket = project_under_op(&mut port, "2fac53cf-1a0b9b3f", &space, "#7");
    let inside = session_under_op(&mut port, "by-hand", &ticket, "by hand");
    let worker = session_under_op(&mut port, "2fac53cf-c6c61153", &project, "reviewer");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());

    let (status, info) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200);
    assert!(
        info["body"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "session_prefix"),
        "{info}"
    );

    let path = |id: &str| format!("/api/v1/sessions?prefix={}", &id[..8]);
    let (status, reply) = get(&mut port, &path(&session), t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["body"],
        serde_json::json!({
            "sessions": [{ "id": session, "name": "investigator", "project": project }]
        })
    );
    for (id, name, of) in [
        (&worker, "reviewer", &project),
        (&inside, "by hand", &ticket),
    ] {
        let (status, reply) = get(&mut port, &path(id), t);
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["body"], serde_json::json!({ "sessions": [] }));
        let (status, reply) = get(&mut port, &format!("{}&scope=all", path(id)), t);
        assert_eq!(status, 200, "{reply}");
        assert_eq!(
            reply["body"],
            serde_json::json!({ "sessions": [{ "id": id, "name": name, "project": of }] })
        );
    }

    for short in [
        "/api/v1/sessions".to_owned(),
        "/api/v1/sessions?scope=all".to_owned(),
        format!("/api/v1/sessions?prefix={}&scope=all", &session[..7]),
    ] {
        let (status, reply) = get(&mut port, &short, t);
        assert_eq!((status, code(&reply)), (400, "bad_request"), "{reply}");
    }
}

/// The ids of the `session` frames a subscriber got.
fn session_frames(port: &mut Port, s: &Subscriber) -> Vec<String> {
    resources(&events(port, s))
        .into_iter()
        .filter(|(_, kind, _)| kind == "session")
        .map(|(_, _, id)| id)
        .collect()
}

#[test]
fn dispatchs_worker_records_are_listed_and_announced_only_for_scope_all() {
    let mut port = port();
    let (space, project, session) = seed(&mut port, "");
    let ticket = project_under_op(&mut port, "2fac53cf-1a0b9b3f", &space, "#7");
    let planner = session_under_op(&mut port, "2fac53cf-cfb35312", &ticket, "planner");
    let sup_project = project_under_op(&mut port, "sup-Switchboard-710de0ce", &space, "Sup · S");
    let supervisor = session_under_op(&mut port, "sup-Switchboard-62f47554", &sup_project, "Sup");
    let reviewer = session_under_op(&mut port, "2fac53cf-c6c61153", &project, "reviewer");
    port.app.poll_now();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let shown = listed(&mut port, "/api/v1/projects", &token, "projects");
    assert!(
        shown.contains(&project) && shown.contains(&sup_project),
        "{shown:?}"
    );
    assert!(!shown.contains(&ticket), "the ticket's project is left out");
    let all = listed(&mut port, "/api/v1/projects?scope=all", &token, "projects");
    assert!(all.contains(&ticket), "scope=all lists it");
    let path = format!("/api/v1/projects/{project}/sessions");
    let shown = listed(&mut port, &path, &token, "sessions");
    assert!(
        shown.contains(&session) && !shown.contains(&reviewer),
        "{shown:?}"
    );
    let all = listed(&mut port, &format!("{path}?scope=all"), &token, "sessions");
    assert!(all.contains(&reviewer), "scope=all lists the worker");
    let path = format!("/api/v1/projects/{sup_project}/sessions");
    let shown = listed(&mut port, &path, &token, "sessions");
    assert!(
        shown.contains(&supervisor),
        "a supervisor's session is the owner's"
    );
    let (status, _) = get(
        &mut port,
        &format!("/api/v1/sessions/{reviewer}"),
        Some(&token),
    );
    assert_eq!(status, 200, "a worker record is still read by its id");

    let plain = subscribe(&mut port, &token);
    let all = subscribe_at(&mut port, &token, "/api/v1/events?scope=all");
    for (id, name) in [
        (&reviewer, "reviewer 2"),
        (&planner, "planner 2"),
        (&supervisor, "Supervisor 2"),
        (&session, "investigator 2"),
    ] {
        let record = RecordId(uuid::Uuid::parse_str(id).unwrap());
        port.app
            .dispatch(AppAction::RenameSession(record, name.into()));
    }
    let heard = resources(&events(&mut port, &plain));
    assert!(
        !heard
            .iter()
            .any(|(_, kind, id)| kind == "sessions" && id == &ticket),
        "no frame about the ticket project's collection: {heard:?}"
    );
    let plain_ids: Vec<String> = heard
        .into_iter()
        .filter(|(_, kind, _)| kind == "session")
        .map(|(_, _, id)| id)
        .collect();
    assert!(
        plain_ids.contains(&session) && plain_ids.contains(&supervisor),
        "{plain_ids:?}"
    );
    assert!(
        !plain_ids.contains(&reviewer) && !plain_ids.contains(&planner),
        "{plain_ids:?}"
    );
    let all_ids = session_frames(&mut port, &all);
    assert!(
        all_ids.contains(&reviewer) && all_ids.contains(&planner),
        "{all_ids:?}"
    );
}

/// The pins of `set` as both sets routes send it, with `query` after
/// each path: a session pin as its id, a file pin as `project/path`.
/// The set must be on both, under the same pins.
fn pins_sent(port: &mut Port, token: &str, space: &str, set: &str, query: &str) -> Vec<String> {
    let [listed, alone] = [
        format!("/api/v1/spaces/{space}/sets{query}"),
        format!("/api/v1/sets/{set}{query}"),
    ]
    .map(|path| {
        let (status, reply) = get(port, &path, Some(token));
        assert_eq!(status, 200, "{path}: {reply}");
        let view = reply["body"]["sets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == set)
            .unwrap_or_else(|| panic!("{path} leaves the set out: {reply}"));
        let view: switchboard_control::SetView = serde_json::from_value(view.clone()).unwrap();
        view.items
            .into_iter()
            .map(|pin| match pin.target {
                PinTarget::Session { session } => session,
                PinTarget::File { project, path } => format!("{project}/{}", path.display()),
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(listed, alone, "the two routes agree");
    listed
}

/// A working set's pins of worker records are left off both sets
/// routes unless asked with `scope=all`, in a Recent set too; the set
/// stays, whatever is left in it and whoever made it, and a
/// supervisor's session is the owner's to see.
#[test]
fn dispatchs_worker_pins_are_left_off_the_sets_routes_without_scope_all() {
    let mut port = port();
    let (space, project, session) = seed(&mut port, "");
    let ticket = project_under_op(&mut port, "2fac53cf-1a0b9b3f", &space, "#7");
    let planner = session_under_op(&mut port, "2fac53cf-cfb35312", &ticket, "planner");
    let supervisor = session_under_op(&mut port, "sup-Switchboard-62f47554", &project, "Sup");
    let reviewer = session_under_op(&mut port, "2fac53cf-c6c61153", &project, "reviewer");
    let file = |project: &str| PinTarget::File {
        project: project.to_owned(),
        path: PathBuf::from("notes.md"),
    };
    let card = |session: &str| PinTarget::Session {
        session: session.to_owned(),
    };
    let mixed = pin_set(
        &mut port,
        "mixed",
        &space,
        "Mixed",
        vec![
            (file(&project), 0),
            (file(&ticket), 2),
            (card(&session), 4),
            (card(&planner), 6),
            (card(&supervisor), 8),
            (card(&reviewer), 10),
        ],
    );
    let workers = pin_set(
        &mut port,
        "workers",
        &space,
        "Workers only",
        vec![
            (file(&ticket), 0),
            (card(&planner), 2),
            (card(&reviewer), 4),
        ],
    );
    // Its own op: a repeated one is answered from the log and makes
    // nothing. `pin_set` would suffix it out of the worker form.
    let worker_op = "2fac53cf-5e7a11c0";
    let reply = control(
        &mut port,
        Request::new(
            worker_op,
            Body::SetNew {
                space: space.clone(),
                name: "Made by a worker".into(),
            },
        ),
    );
    let made = made_id(&reply, RecordKind::Set);
    let pins = vec![(card(&session), 0), (card(&reviewer), 2)];
    sync_pins(&mut port, "made-sync", &made, pins);
    let space_id = SpaceId(uuid::Uuid::parse_str(&space).unwrap());
    let view = |port: &Port, set: &str| {
        let views = port.app.core().set_views(space_id);
        views.into_iter().find(|v| v.id == set).unwrap()
    };
    assert_eq!(view(&port, &made).op.as_deref(), Some(worker_op));

    // A rule set is made in the space being worked in.
    port.app.dispatch(AppAction::ShowSpace(space_id));
    port.app.dispatch(AppAction::NewRuleSet {
        name: None,
        rule: switchboard::core::SetRule::recent(24),
    });
    let recent = port
        .app
        .core()
        .set_views(space_id)
        .into_iter()
        .find(|v| v.rule.is_some())
        .expect("the Recent set is in the space")
        .id;
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");

    let (notes, hidden) = (format!("{project}/notes.md"), format!("{ticket}/notes.md"));
    let [s, p, v, r] = [session, planner, supervisor, reviewer];
    for (set, plain, all) in [
        (
            &mixed,
            vec![&notes, &s, &v],
            vec![&notes, &hidden, &s, &p, &v, &r],
        ),
        (&workers, vec![], vec![&hidden, &p, &r]),
        (&made, vec![&s], vec![&s, &r]),
        (&recent, vec![&s, &v], vec![&s, &p, &v, &r]),
    ] {
        for (query, expected) in [("", plain), ("?scope=all", all)] {
            let mut sent = pins_sent(&mut port, &token, &space, set, query);
            let mut expected: Vec<String> = expected.into_iter().cloned().collect();
            if set == &recent {
                // Its members come newest first, which is not checked here.
                sent.sort();
                expected.sort();
            }
            let name = view(&port, set).name;
            assert_eq!(sent, expected, "{name}{query}");
        }
    }
    let (_, reply) = get(&mut port, &format!("/api/v1/sets/{recent}"), Some(&token));
    assert_eq!(reply["body"]["sets"][0]["rule"]["kind"], "recent");
    assert_eq!(view(&port, &mixed).items.len(), 6, "the saved pins stay");
}

/// What the effect list would miss: a set rename (`SaveViews`), a trust
/// question (`PromptSeen`, no save) and a Codex pane passing its quiet
/// interval (`HostListed`, no save) each emit `changed`; ten ticks over
/// a running pane with nothing else moving emit nothing, though
/// `quiet_secs` moved on each.
#[test]
fn a_rename_a_trust_question_and_a_quiet_pane_emit_but_ten_quiet_passes_do_not() {
    let mut port = port();
    let (space, _project, session) = seed(&mut port, "");
    control(
        &mut port,
        Request::new(
            "st",
            Body::SetNew {
                space: space.clone(),
                name: "Desk".into(),
            },
        ),
    );
    let set = port
        .app
        .core()
        .set_views(switchboard::core::SpaceId(
            uuid::Uuid::parse_str(&space).unwrap(),
        ))
        .into_iter()
        .find(|s| s.name == "Desk")
        .unwrap();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let sub = subscribe(&mut port, &token);
    port.app.dispatch(AppAction::RenameWorkingSet {
        set: switchboard::core::SetId(uuid::Uuid::parse_str(&set.id).unwrap()),
        name: "Bench".into(),
    });
    assert_eq!(
        resources(&events(&mut port, &sub)),
        vec![("changed".into(), "set".into(), set.id.clone())]
    );

    let record = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let pane = HostId(record.host_name());
    port.host.state().statuses.push(HostStatus {
        id: pane.clone(),
        liveness: HostLiveness::Running {
            pid: 7,
            command: "claude".into(),
        },
        cwd: None,
        last_activity: Some(std::time::SystemTime::now()),
        title: None,
    });
    port.app.poll_now();
    let _ = events(&mut port, &sub);
    port.app.dispatch(AppAction::PromptSeen {
        id: record,
        seen: true,
    });
    let moved = resources(&events(&mut port, &sub));
    assert!(
        moved.contains(&("changed".into(), "session".into(), session.clone())),
        "{moved:?}"
    );
    assert!(
        moved.contains(&("changed".into(), "waiting".into(), String::new())),
        "{moved:?}"
    );
    let revision = port.app.revision();
    for _ in 0..10 {
        port.app.dispatch(AppAction::Tick);
        port.app.serve_pending();
    }
    assert_eq!(events(&mut port, &sub), Vec::<serde_json::Value>::new());
    assert_eq!(port.app.revision(), revision, "nothing moved");
}

/// A mutation after `hello`: its event and a snapshot taken after it
/// carry the same revision, so the client reconciles the two as one.
#[test]
fn a_mutation_after_hello_is_seen_at_the_revision_the_snapshot_carries() {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "before");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let sub = subscribe(&mut port, &token);
    let hello_revision = port.app.revision();
    let record = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    port.app
        .dispatch(AppAction::SetSessionNotes(record, "after".into()));
    let got = events(&mut port, &sub);
    let changed = got
        .iter()
        .find(|e| e["resource"]["kind"] == "session")
        .expect("the session changed");
    assert_eq!(changed["revision"], hello_revision + 1);
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}"),
        Some(&token),
    );
    assert_eq!(status, 200);
    assert_eq!(reply["body"]["session"]["notes"], "after");
    assert_eq!(reply["revision"], changed["revision"]);
}

/// A subscriber that stops reading is dropped once it falls a queue
/// behind: it gets `resync_required` and the close, and a subscriber
/// that keeps up sees every event meanwhile. The device's socket
/// buffers hold a good deal before the host's send blocks, so the
/// burst here is a hundred and fifty sessions flipping between listed
/// and not, as many times as it takes. The producer waits after each
/// step until the reading subscriber has received it: the queue bound
/// counts events and allows no time, so a producer that ran ahead of
/// a starved writer thread would drop the reading one too.
#[test]
fn an_overflowed_subscriber_is_told_to_resync_and_closed_while_another_keeps_up() {
    let mut port = port();
    let (_, project, _) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let slow = subscribe(&mut port, &token);
    let fast = subscribe(&mut port, &token);
    slow.paused.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut seen_by_fast = Vec::new();
    let mut revision = port.app.revision();
    for n in 1..150 {
        port.app.dispatch(AppAction::Control {
            op: format!("se{n}"),
            action: switchboard::core::ControlAction::try_from(Body::SessionNew {
                project: project.clone(),
                name: format!("s{n}"),
                session_kind: SessionKind::Shell,
                cwd: PathBuf::from("/tmp"),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: std::collections::BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            })
            .unwrap(),
        });
        if port.app.revision() > revision {
            revision = port.app.revision();
            read_until(&mut port, &fast, &mut seen_by_fast, revision, 1);
        }
    }
    let all: Vec<HostStatus> = port.app.core().workspaces()[0]
        .sessions
        .iter()
        .map(|s| HostStatus {
            id: HostId(s.id.host_name()),
            liveness: HostLiveness::Running {
                pid: 7,
                command: "sh".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        })
        .collect();
    let mut rounds = 0;
    while port.app.subscriber_count() == 2 && rounds < 200 {
        port.host.state().statuses = if rounds % 2 == 0 {
            all.clone()
        } else {
            Vec::new()
        };
        port.app.poll_now();
        port.app.serve_pending();
        if port.app.subscriber_count() < 2 {
            // Its writer gives up on a socket that takes nothing for
            // the write deadline, and would then close with no notice.
            slow.paused
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        if port.app.revision() > revision {
            revision = port.app.revision();
            read_until(&mut port, &fast, &mut seen_by_fast, revision, all.len());
        }
        rounds += 1;
    }
    // The fast one has read the round that dropped one, so the one
    // dropped is the slow one.
    assert_eq!(port.app.subscriber_count(), 1, "the slow one is dropped");
    slow.paused
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let mut seen_by_slow = Vec::new();
    let ended = loop {
        match next_frame(&mut port, &slow, 30) {
            Some(Ok(text)) => seen_by_slow.push(text),
            Some(Err(e)) => break e,
            None => panic!(
                "the slow one was not closed: {}",
                report(&seen_by_slow, "silent")
            ),
        }
    };
    let last: serde_json::Value =
        serde_json::from_str(seen_by_slow.last().map_or("null", String::as_str)).unwrap();
    assert_eq!(
        last["type"],
        "resync_required",
        "the slow one was closed without it: {}",
        report(&seen_by_slow, &ended)
    );
    assert!(
        seen_by_fast.len() > 300,
        "too few events reached the fast one: {}",
        report(&seen_by_fast, "still open")
    );
    assert_eq!(
        port.app.subscriber_count(),
        1,
        "the fast one is still subscribed"
    );
}

/// Read `s` until `n` frames at `revision` have come, keeping every
/// frame it reads in `seen`. A close, or 30 s of nothing, fails the
/// test with what the stream delivered.
fn read_until(port: &mut Port, s: &Subscriber, seen: &mut Vec<String>, revision: u64, n: usize) {
    let mut matched = 0;
    while matched < n {
        let text = match next_frame(port, s, 30) {
            Some(Ok(text)) => text,
            Some(Err(e)) => panic!(
                "closed waiting for revision {revision}: {}",
                report(seen, &e)
            ),
            None => panic!(
                "nothing for 30 s waiting for revision {revision}: {}",
                report(seen, "silent")
            ),
        };
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        if frame["revision"].as_u64() == Some(revision) {
            matched += 1;
        }
        seen.push(text);
    }
}

/// What a stream delivered, for a failure: how many frames, how it
/// ended, and the last twenty verbatim (there are thousands).
fn report(frames: &[String], end: &str) -> String {
    let tail = &frames[frames.len().saturating_sub(20)..];
    format!(
        "{} frames, ended {end}; the last {}:\n{}",
        frames.len(),
        tail.len(),
        tail.join("\n")
    )
}

/// Revoke in the dialog closes the device's socket at once, with no
/// `resync_required`: there is nothing to come back for.
#[test]
fn revoke_closes_the_devices_socket() {
    let mut port = port();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let sub = subscribe(&mut port, &token);
    let device = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::RevokeDevice(device));
    assert_eq!(port.app.subscriber_count(), 0);
    match next_frame(&mut port, &sub, 5) {
        Some(Err(reason)) => assert!(reason.starts_with("closed"), "{reason}"),
        other => panic!("expected the close, got {other:?}"),
    }
    let (status, _) = get(&mut port, "/api/v1/waiting", Some(&token));
    assert_eq!(status, 401, "the token is gone too");
}

/// `/ops/{op}` on the port: a creation's status is `done` with its
/// reply, an op never seen is `unknown`; and `/events` without an
/// upgrade is refused by name.
#[test]
fn ops_status_is_read_on_the_port_and_events_needs_an_upgrade() {
    let mut port = port();
    seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let (status, reply) = get(&mut port, "/api/v1/ops/se", Some(&token));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["status"]["status"], "done");
    assert_eq!(reply["body"]["status"]["reply"]["reply"], "launched");
    let (_, reply) = get(&mut port, "/api/v1/ops/never", Some(&token));
    assert_eq!(reply["body"]["status"]["status"], "unknown");
    let (status, reply) = get(&mut port, "/api/v1/events", Some(&token));
    assert_eq!((status, code(&reply)), (400, "upgrade_required"), "{reply}");
    let (status, _) = get(&mut port, "/api/v1/events", None);
    assert_eq!(status, 401);
}

/// The diff pass over three hundred sessions, timed and printed (run
/// with `--nocapture`); the spec's budget is 1 ms of frame time per
/// pass.
#[test]
fn the_fingerprint_pass_over_three_hundred_sessions_is_measured() {
    let mut port = port();
    let (_, project, _) = seed(&mut port, "ticket");
    for n in 1..300 {
        port.app.dispatch(AppAction::Control {
            op: format!("se{n}"),
            action: switchboard::core::ControlAction::try_from(Body::SessionNew {
                project: project.clone(),
                name: format!("s{n}"),
                session_kind: SessionKind::Shell,
                cwd: PathBuf::from("/tmp"),
                launch: Launch::Shell,
                prompt: None,
                notes: "n".repeat(500),
                env: std::collections::BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            })
            .unwrap(),
        });
    }
    assert_eq!(port.app.core().workspaces()[0].sessions.len(), 300);
    let now = std::time::SystemTime::now();
    let t0 = std::time::Instant::now();
    let runs = 20;
    let mut fp = None;
    for _ in 0..runs {
        fp = Some(switchboard::core::revision::Fingerprints::of(
            port.app.core(),
            now,
        ));
    }
    let per_pass = t0.elapsed() / runs;
    let fp = fp.unwrap();
    let t1 = std::time::Instant::now();
    let changes = fp.changes(&fp);
    let compare = t1.elapsed();
    assert!(changes.is_empty());
    println!(
        "fingerprint pass over {} resources: {per_pass:?}; compare: {compare:?}",
        fp.len()
    );
}

/// Put `session`'s pane on the fake host, running, showing `text`.
fn pane_running(port: &mut Port, session: &str, text: &str) -> RecordId {
    let record = RecordId(uuid::Uuid::parse_str(session).unwrap());
    let pane = HostId(record.host_name());
    {
        let mut state = port.host.state();
        state.statuses.retain(|s| s.id != pane);
        state.statuses.push(HostStatus {
            id: pane.clone(),
            liveness: HostLiveness::Running {
                pid: 7,
                command: "claude".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        });
        state.snapshots.insert(pane, text.into());
    }
    port.app.poll_now();
    record
}

/// Serve until `check` holds or `secs` pass.
fn settle(port: &mut Port, secs: u64, check: impl Fn(&SwitchboardApp) -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        port.app.serve_pending();
        if check(&port.app) {
            return true;
        }
        if std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A screen read by a paired device: the revision and the text.
fn screen(port: &mut Port, session: &str, token: &str, lines: Option<usize>) -> (u64, String) {
    let query = lines.map(|n| format!("?lines={n}")).unwrap_or_default();
    let (status, reply) = get(
        port,
        &format!("/api/v1/sessions/{session}/screen{query}"),
        Some(token),
    );
    assert_eq!(status, 200, "{reply}");
    (
        reply["revision"].as_u64().unwrap(),
        reply["body"]["text"].as_str().unwrap().to_owned(),
    )
}

/// A `watch` is answered `watching` and enters the key; the poll then
/// observes the pane and emits `changed` for the screen; two reads of
/// the same text carry one revision, however many lines each asks for,
/// and the poll says nothing while the pane holds still; a pane that
/// moves is a new revision, which the next read carries.
#[test]
fn a_watched_screen_moves_on_poll_and_an_unchanged_read_keeps_its_revision() {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "");
    let record = pane_running(&mut port, &session, "one\ntwo\n");
    port.app.set_watch_poll(Duration::from_millis(50));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let sub = subscribe(&mut port, &token);
    sub.send("watch", "screen", &session);
    let got = events(&mut port, &sub);
    let moved = resources(&got);
    assert_eq!(
        moved.first(),
        Some(&("watching".into(), "screen".into(), session.clone())),
        "{moved:?}"
    );
    assert!(
        moved.contains(&("changed".into(), "screen".into(), session.clone())),
        "{moved:?}"
    );
    assert_eq!(port.app.watched_keys(), vec![ContentKey::Screen(record)]);
    let first = port
        .app
        .content_revision(&ContentKey::Screen(record))
        .unwrap();
    assert_eq!(got.last().unwrap()["revision"], first);

    let (r1, text) = screen(&mut port, &session, &token, None);
    assert_eq!((r1, text.as_str()), (first, "one\ntwo"));
    let (r2, text) = screen(&mut port, &session, &token, Some(1));
    assert_eq!((r2, text.as_str()), (first, "two"));
    assert!(events(&mut port, &sub).is_empty(), "nothing moved");

    port.host
        .state()
        .snapshots
        .insert(HostId(record.host_name()), "one\ntwo\nthree\n".into());
    let got = events(&mut port, &sub);
    assert_eq!(
        resources(&got),
        vec![("changed".into(), "screen".into(), session.clone())]
    );
    let next = got[0]["revision"].as_u64().unwrap();
    assert!(next > first);
    let (r3, text) = screen(&mut port, &session, &token, None);
    assert_eq!((r3, text.as_str()), (next, "one\ntwo\nthree"));
}

/// A secret added to the project after the watch moves the screen
/// though the pane did not: the policy is in the version, and the next
/// read carries the value's name instead of the value.
#[test]
fn a_policy_change_moves_a_watched_screen_though_the_pane_did_not() {
    let mut port = port();
    let (_, project, session) = seed(&mut port, "");
    pane_running(&mut port, &session, "$ env\nAPI_TOKEN=tok-5e3cr3t\n");
    port.app.set_watch_poll(Duration::from_millis(50));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let sub = subscribe(&mut port, &token);
    sub.send("watch", "screen", &session);
    let got = events(&mut port, &sub);
    assert_eq!(got.len(), 2, "{got:?}");
    let (first, text) = screen(&mut port, &session, &token, None);
    assert!(
        text.contains("tok-5e3cr3t"),
        "no secret declared yet: {text}"
    );

    let pid = switchboard::core::ProjectId(uuid::Uuid::parse_str(&project).unwrap());
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "tok-5e3cr3t".into(),
    );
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
    let got = events(&mut port, &sub);
    let moved = resources(&got);
    assert!(
        moved.contains(&("changed".into(), "screen".into(), session.clone())),
        "{moved:?}"
    );
    let (next, text) = screen(&mut port, &session, &token, None);
    assert!(next > first);
    assert_eq!(text, "$ env\nAPI_TOKEN=<API_TOKEN>");
}

/// Past the cap the least recently read key goes, silently; a read of
/// an evicted key works and puts it back, at another's expense.
#[test]
fn the_watch_set_is_capped_and_a_read_of_an_evicted_key_puts_it_back() {
    let mut port = port();
    let (_, project, _) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let mut sessions = Vec::new();
    for n in 0..(switchboard::content::WATCH_CAP + 2) {
        // An op id of its own each: a repeated id is replayed.
        let reply = control(
            &mut port,
            Request::new(
                format!("se{n}"),
                Body::SessionNew {
                    project: project.clone(),
                    name: format!("s{n}"),
                    session_kind: SessionKind::Claude,
                    cwd: PathBuf::from("/tmp"),
                    launch: Launch::Shell,
                    prompt: None,
                    notes: String::new(),
                    env: std::collections::BTreeMap::new(),
                    env_sets: Vec::new(),
                    replaces: None,
                    dispatch_role: None,
                    proof: None,
                },
            ),
        );
        let session = made_id(&reply, RecordKind::Session);
        let record = pane_running(&mut port, &session, &format!("pane {n}\n"));
        sessions.push((session, ContentKey::Screen(record)));
    }
    for (session, _) in &sessions {
        screen(&mut port, session, &token, Some(1));
    }
    let watched = port.app.watched_keys();
    assert_eq!(watched.len(), switchboard::content::WATCH_CAP);
    assert!(!watched.contains(&sessions[0].1), "the first read went");
    assert!(!watched.contains(&sessions[1].1), "and the second");
    assert!(watched.contains(&sessions[2].1));

    let (_, text) = screen(&mut port, &sessions[0].0, &token, Some(1));
    assert_eq!(text, "pane 0");
    let watched = port.app.watched_keys();
    assert_eq!(watched.len(), switchboard::content::WATCH_CAP);
    assert!(watched.contains(&sessions[0].1), "back in");
    assert!(!watched.contains(&sessions[2].1), "the oldest went for it");
}

/// A key stays while any subscriber holds it: one device's `unwatch`
/// leaves the other's watch, a closed socket drops its watches, and a
/// revocation drops the device's at once. A watch of a pane that is
/// not running is answered `watching` too; it is read when it runs.
#[test]
fn unwatch_a_closed_socket_and_a_revocation_each_drop_their_watches() {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "");
    let record = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    let key = ContentKey::Screen(record);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let a = subscribe(&mut port, &token);
    let b = subscribe(&mut port, &token);
    a.send("watch", "screen", &session);
    b.send("watch", "screen", &session);
    assert_eq!(resources(&events(&mut port, &a)).len(), 1, "watching");
    assert_eq!(resources(&events(&mut port, &b)).len(), 1, "watching");
    assert_eq!(port.app.watched_keys(), vec![key.clone()]);

    a.send("unwatch", "screen", &session);
    assert!(events(&mut port, &a).is_empty());
    assert_eq!(
        port.app.watched_keys(),
        vec![key.clone()],
        "b still holds it"
    );

    b.close();
    assert!(
        settle(&mut port, 5, |app| app.watched_keys().is_empty()),
        "b's close dropped the watch"
    );
    assert_eq!(port.app.subscriber_count(), 1);

    a.send("watch", "screen", &session);
    assert!(settle(&mut port, 5, |app| !app.watched_keys().is_empty()));
    let device = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::RevokeDevice(device));
    assert!(
        port.app.watched_keys().is_empty(),
        "revoked with its watches"
    );
    assert_eq!(port.app.subscriber_count(), 0);
}

/// Strangers on one address that connect and say nothing take that
/// address's share of the unauthenticated pool and no more: the next is
/// closed at once, a paired subscriber keeps receiving meanwhile, and
/// the slots are free once they hang up. (Each would also be closed at
/// the handshake deadline, five seconds on; the test is done sooner.)
#[test]
fn stalled_strangers_fill_their_own_pool_and_never_a_paired_clients() {
    let mut port = port();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let sub = subscribe(&mut port, &token);
    let strangers: Vec<TcpStream> = (0..MAX_UNAUTHENTICATED_PER_SOURCE)
        .map(|_| TcpStream::connect(port.addr).expect("connect"))
        .collect();
    // The listener has handed each to a thread before it accepts more.
    std::thread::sleep(Duration::from_millis(100));
    let mut next = TcpStream::connect(port.addr).expect("connect");
    next.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut buf = [0u8; 1];
    let closed = matches!(next.read(&mut buf), Ok(0) | Err(_));
    assert!(
        closed,
        "the next stranger from the address was closed at once"
    );
    // A page load is a stranger too, and gets no slot past the share.
    assert!(
        http_head(port.addr, &port.client, "GET", "/", &[], "").is_err(),
        "a page request past the share fails at accept"
    );

    let (_, _, session) = seed(&mut port, "");
    let moved = resources(&events(&mut port, &sub));
    assert!(
        moved.contains(&("changed".into(), "session".into(), session.clone())),
        "the paired subscriber kept receiving: {moved:?}"
    );

    drop(strangers);
    std::thread::sleep(Duration::from_millis(100));
    let (status, _) = get(&mut port, "/api/v1/waiting", Some(&token));
    assert_eq!(status, 200, "the slots are free again");
}

/// Two strangers stalled on an address leave room in its share for a
/// paired device's fresh connection, which starts unauthenticated. A
/// third would make that connection the fourth from the address, which
/// is refused by design; that strangers on one address never shut out
/// a device on another is the `Admission` unit test, since a second
/// loopback address needs root on macOS.
#[test]
fn a_fresh_paired_connection_finds_room_beside_stalled_strangers() {
    let mut port = port();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let strangers: Vec<TcpStream> = (0..MAX_UNAUTHENTICATED_PER_SOURCE - 1)
        .map(|_| TcpStream::connect(port.addr).expect("connect"))
        .collect();
    std::thread::sleep(Duration::from_millis(100));
    let (status, reply) = get(&mut port, "/api/v1/waiting", Some(&token));
    assert_eq!(status, 200, "{reply}");
    drop(strangers);
}

/// Requests in turn over one pinned connection, each written once the
/// one before is answered, served by the app on this thread: the
/// answers, and whether the host then ended the connection.
fn on_one_connection(port: &mut Port, requests: &[&str]) -> (Vec<Answer>, bool) {
    let addr = port.addr;
    let config = Arc::clone(&port.client);
    let requests: Vec<String> = requests.iter().map(|r| (*r).to_owned()).collect();
    let client = std::thread::spawn(move || -> std::io::Result<(Vec<Answer>, bool)> {
        let mut reader = BufReader::new(stranger_tls(addr, &config));
        reader
            .get_ref()
            .sock
            .set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut answers = Vec::new();
        for request in requests {
            reader.get_mut().write_all(request.as_bytes())?;
            reader.get_mut().flush()?;
            answers.push(read_answer(&mut reader)?);
        }
        reader
            .get_ref()
            .sock
            .set_read_timeout(Some(Duration::from_millis(300)))?;
        let mut buf = [0u8; 1];
        let ended = match reader.read(&mut buf) {
            Ok(n) => n == 0,
            Err(e) => !matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        };
        Ok((answers, ended))
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !client.is_finished() {
        assert!(std::time::Instant::now() < deadline, "no reply");
        port.app.serve_pending();
        std::thread::sleep(Duration::from_millis(2));
    }
    client.join().unwrap().expect("http")
}

/// A stranger gets one answer per connection, whatever it is, and is
/// told so; a paired device keeps its connection for the next request.
#[test]
fn every_reply_to_a_stranger_closes_its_connection_and_a_paired_one_stays_open() {
    let mut port = port();
    // Pairing first spends one of `/pair`'s six a minute.
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let info = "GET /api/v1/info HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let pair_request =
        "POST /api/v1/pair HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}";
    let bad_bearer =
        "GET /api/v1/waiting HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer nope\r\n\r\n";
    for (request, status) in [(info, 200), (pair_request, 403), (bad_bearer, 401)] {
        let (answers, ended) = on_one_connection(&mut port, &[request]);
        assert_eq!(answers[0].0, status, "{request}: {}", answers[0].2);
        assert_eq!(
            header(&answers[0].1, "connection"),
            Some("close"),
            "{request}"
        );
        assert!(ended, "{request}: the host closed after its reply");
    }
    // `/pair` has been asked twice above; four more fill its window.
    for _ in 0..4 {
        let (status, _) = call(&mut port, "POST", "/api/v1/pair", None, "{}");
        assert_eq!(status, 403);
    }
    let (answers, ended) = on_one_connection(&mut port, &[pair_request]);
    assert_eq!(answers[0].0, 429);
    assert_eq!(header(&answers[0].1, "connection"), Some("close"));
    assert!(ended, "the 429 closed too");

    let waiting = format!(
        "GET /api/v1/waiting HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    let (answers, ended) = on_one_connection(&mut port, &[&waiting, &waiting]);
    for (status, head, body) in &answers {
        assert_eq!(*status, 200, "{body}");
        assert_eq!(header(head, "connection"), Some("keep-alive"));
    }
    assert!(!ended, "a paired connection stays open");
}

/// A pinned TLS connection that has said nothing yet, for a test that
/// writes raw bytes.
fn stranger_tls(
    addr: SocketAddr,
    config: &Arc<ClientConfig>,
) -> StreamOwned<ClientConnection, TcpStream> {
    let tcp = TcpStream::connect(addr).expect("connect");
    let conn = ClientConnection::new(
        Arc::clone(config),
        ServerName::try_from("localhost").unwrap(),
    )
    .expect("client");
    let mut s = StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock).expect("handshake");
    }
    s
}

/// A head that never ends its line is refused once it passes the head
/// bound, well before the read timeout, and gets no reply.
#[test]
fn a_stranger_streaming_a_head_with_no_newline_is_closed_early_with_no_reply() {
    let port = port();
    let mut s = stranger_tls(port.addr, &port.client);
    // Set before writing: once the port has closed the socket, setting an
    // option on it is `EINVAL` on macOS, and the close is the expected
    // outcome of the writes below.
    s.sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let started = std::time::Instant::now();
    let chunk = [b'a'; 4 * 1024];
    for _ in 0..16 {
        // The port may close while this is still writing.
        if s.write_all(&chunk).and_then(|()| s.flush()).is_err() {
            break;
        }
    }
    let mut buf = [0u8; 64];
    let read = s.read(&mut buf);
    let elapsed = started.elapsed();
    match read {
        Ok(n) => assert_eq!(n, 0, "no reply: {:?}", &buf[..n]),
        Err(e) => assert!(
            !matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "the port was still reading: {e}"
        ),
    }
    assert!(elapsed < Duration::from_secs(2), "closed after {elapsed:?}");
}

/// A paired device's frame past the inbound cap ends its subscription.
#[test]
fn a_paired_device_sending_an_oversize_frame_is_disconnected() {
    let mut port = port();
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let sub = subscribe(&mut port, &token);
    assert_eq!(port.app.subscriber_count(), 1);
    sub.outbox
        .send(Out::Text("a".repeat(20 * 1024)))
        .expect("socket thread");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while port.app.subscriber_count() > 0 && std::time::Instant::now() < deadline {
        port.app.serve_pending();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(port.app.subscriber_count(), 0, "the subscription ended");
}

// --- conversations and runs

/// A Claude Code session's conversation pages by turn with `next` for
/// the rest, `from=last` is its tail, the last response is the last
/// turn's answer at the conversation's revision, and both are masked;
/// a shell has no conversation.
#[test]
fn a_page_carries_the_head_of_a_tool_result_and_the_turn_alone_carries_it_whole() {
    let mut port = port();
    port.transcripts.set(Some(conversation(3)));
    let (_, _, session) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    launched(&mut port, &session);
    let (_, page) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation?from=3"),
        t,
    );
    let activity = &page["body"]["turns"][0]["activity"][0];
    assert_eq!(activity["more"], true, "{activity}");
    assert_eq!(activity["detail"]["result"].as_str().unwrap().len(), 512);
    let (status, whole) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation/3"),
        t,
    );
    assert_eq!(status, 200, "{whole}");
    assert_eq!(whole["body"]["total"], 3);
    assert_eq!(whole["body"]["turn"]["n"], 3);
    let activity = &whole["body"]["turn"]["activity"][0];
    assert!(activity.get("more").is_none());
    assert_eq!(
        activity["detail"]["result"].as_str().unwrap().len(),
        "# Switchboard\n".len() * 120
    );
    assert_eq!(whole["revision"], page["revision"]);
    let (_, missing) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation/9"),
        t,
    );
    assert_eq!(missing["body"]["turn"], serde_json::Value::Null);
    let (status, _) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation/x"),
        t,
    );
    assert_eq!(status, 400);
}

/// A standing agent's conversation is read folded and an ordinary one
/// is not; the turn carries its run of silent replies only when it has
/// one, and the session view carries the run and the held list time.
#[test]
fn a_standing_agents_conversation_is_folded_and_its_view_holds_its_time() {
    let mut port = port();
    port.transcripts.set(Some(conversation(2)));
    let mut folded = conversation(2);
    folded.turns[1].final_text = "the answer before the wakes".into();
    folded.turns[1].silent = Some(switchboard::core::SilentRun {
        count: 4,
        last: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_060)),
    });
    port.transcripts.set_folded(Some(folded));
    let (_, project, standing) = seed(&mut port, "");
    let ordinary = add_session(&mut port, &project, "plain", SessionKind::Claude);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    let id = launched(&mut port, &standing);
    launched(&mut port, &ordinary);
    let replied = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut workspaces = port.app.core().workspaces().to_vec();
    for s in workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
        if s.id == id {
            s.standing = Some(switchboard::core::Standing {
                silent: Some(switchboard::core::SilentRun {
                    count: 4,
                    last: Some(replied + Duration::from_secs(60)),
                }),
                replied_at: Some(replied),
                ..Default::default()
            });
        }
    }
    port.app.core_mut_for_seeding().seed(workspaces, Vec::new());
    port.app.poll_now();

    let (_, page) = get(
        &mut port,
        &format!("/api/v1/sessions/{standing}/conversation?from=1"),
        t,
    );
    let last = &page["body"]["turns"][1];
    assert_eq!(last["final_text"], "the answer before the wakes", "{page}");
    assert_eq!(last["silent"]["count"], 4);
    assert_eq!(last["silent"]["last_ms"], 1_700_000_060_000_u64);
    assert!(page["body"]["turns"][0].get("silent").is_none());
    let (_, page) = get(
        &mut port,
        &format!("/api/v1/sessions/{ordinary}/conversation?from=1"),
        t,
    );
    assert_eq!(
        page["body"]["turns"][1]["final_text"],
        conversation(2).turns[1].final_text,
        "{page}"
    );
    assert!(page["body"]["turns"][1].get("silent").is_none(), "{page}");

    let (_, view) = get(&mut port, &format!("/api/v1/sessions/{standing}"), t);
    let session = &view["body"]["session"];
    assert_eq!(session["silent"]["count"], 4, "{view}");
    assert_eq!(session["listed_ms"], 1_700_000_000_000_u64);
    let (_, view) = get(&mut port, &format!("/api/v1/sessions/{ordinary}"), t);
    let session = &view["body"]["session"];
    assert_eq!(session["id"], ordinary, "{view}");
    assert!(session.get("silent").is_none(), "{view}");
    assert!(session.get("listed_ms").is_none());
}

#[test]
fn a_conversation_page_anchored_before_a_held_turn_ends_there() {
    let mut port = port();
    port.transcripts.set(Some(conversation(3)));
    let (_, _, session) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    launched(&mut port, &session);
    let (_, before) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation?before=3&limit=1"),
        t,
    );
    assert_eq!(before["body"]["from"], 2, "the page ending before turn 3");
    assert_eq!(before["body"]["next"], 3);
    assert_eq!(before["body"]["turns"][0]["n"], 2);
    let (status, _) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation?from=1&before=3"),
        t,
    );
    assert_eq!(status, 400, "one anchor per page");
}

#[test]
fn a_conversation_pages_by_turn_and_its_last_response_shares_the_revision() {
    let mut port = port();
    port.transcripts.set(Some(conversation(3)));
    let (_, project, session) = seed(&mut port, "");
    let pid = switchboard::core::ProjectId(uuid::Uuid::parse_str(&project).unwrap());
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "tok-5e3cr3t".into(),
    );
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
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());

    launched(&mut port, &session);
    let (status, page) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation?limit=2"),
        t,
    );
    assert_eq!(status, 200, "{page}");
    let body = &page["body"];
    assert_eq!(body["title"], "explain-repo");
    assert_eq!(body["total"], 3);
    assert_eq!(body["from"], 1);
    assert_eq!(body["next"], 3);
    let turns = body["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["n"], 1);
    assert_eq!(turns[0]["user"], "prompt 1");
    assert_eq!(turns[1]["final_text"], "answer 2");
    let revision = page["revision"].as_u64().unwrap();

    let (_, rest) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation?from=3"),
        t,
    );
    assert_eq!(rest["body"]["next"], serde_json::Value::Null);
    assert_eq!(
        rest["body"]["turns"][0]["final_text"],
        "the token is <API_TOKEN>"
    );
    assert_eq!(rest["revision"], revision, "one conversation, one revision");
    let (_, last_page) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/conversation?from=last&limit=1"),
        t,
    );
    assert_eq!(last_page["body"]["from"], 3);
    assert_eq!(last_page["body"]["turns"][0]["n"], 3, "{last_page}");

    let (status, last) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/last-response"),
        t,
    );
    assert_eq!(status, 200, "{last}");
    assert_eq!(last["body"]["n"], 3);
    assert_eq!(last["body"]["total"], 3);
    assert_eq!(last["body"]["text"], "the token is <API_TOKEN>");
    assert_eq!(
        last["revision"], revision,
        "a projection of the conversation"
    );
    assert!(last["body"]["resume_id"].is_string());

    let reply = control(
        &mut port,
        Request::new(
            "sh",
            Body::SessionNew {
                project: project.clone(),
                name: "shell".into(),
                session_kind: SessionKind::Shell,
                cwd: PathBuf::from("/tmp"),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: std::collections::BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        ),
    );
    let shell = made_id(&reply, RecordKind::Session);
    for route in ["last-response", "conversation?from=last&limit=20"] {
        let (status, reply) = get(&mut port, &format!("/api/v1/sessions/{shell}/{route}"), t);
        assert_eq!(status, 400, "{route}");
        assert_eq!(code(&reply), "no_conversation", "{route}");
    }
}

/// One tool call that writes `path`, failed or not.
fn writes(name: &str, path: &str, error: bool) -> switchboard::ports::transcript::Activity {
    switchboard::ports::transcript::Activity {
        kind: switchboard::ports::transcript::ActivityKind::Tool,
        line: format!("{name} {path}"),
        at: None,
        error,
        detail: Some(switchboard::ports::transcript::ToolDetail {
            name: name.into(),
            input: String::new(),
            result: String::new(),
            path: Some(PathBuf::from(path)),
        }),
        text: None,
    }
}

/// A working copy on a branch at `/tmp` where `src/a.rs` changed, its
/// diff naming a secret.
fn edited_working() -> FakeWorking {
    use switchboard::ports::changes::{DiffBody, DiffLine, FileDiff, FileStat, Hunk, LineKind};
    let mut working = FakeWorking::at(std::path::Path::new("/tmp"), "abc123");
    working.stats = vec![FileStat {
        path: "src/a.rs".into(),
        added: 3,
        removed: 1,
        ..FileStat::default()
    }];
    let line = |kind, text: &str| DiffLine {
        kind,
        text: text.into(),
        marks: std::iter::once(0..3).collect(),
        ..DiffLine::default()
    };
    working.diffs.insert(
        "src/a.rs".into(),
        FileDiff {
            body: DiffBody::Hunks(vec![Hunk {
                old_start: 1,
                new_start: 1,
                lines: vec![
                    line(LineKind::Removed, "let t = 1;"),
                    line(LineKind::Added, "let t = \"tok-5e3cr3t\";"),
                ],
            }]),
            ..FileDiff::default()
        },
    );
    working
}

/// A conversation that wrote a file under `/tmp`, one outside it, and
/// one whose write failed.
fn edited_conversation() -> Conversation {
    Conversation {
        turns: vec![
            Turn {
                n: 1,
                activity: vec![
                    writes("Write", "/tmp/src/a.rs", false),
                    writes("Write", "/elsewhere/x.rs", false),
                ],
                ..Turn::default()
            },
            Turn {
                n: 2,
                activity: vec![
                    writes("Edit", "/tmp/notes.md", false),
                    writes("Edit", "/tmp/b.rs", true),
                ],
                ..Turn::default()
            },
        ],
        ..Conversation::default()
    }
}

/// The files a session wrote under the project root come newest first
/// with their counts against the branch point, a failed write and a
/// file outside the root left out; one file's diff comes as hunks,
/// masked; a base or path that is not one is refused.
#[test]
fn a_sessions_edited_files_list_with_counts_and_each_reads_as_a_masked_diff() {
    let working = edited_working();
    let mut port = port_working(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        FakeDispatch::default(),
        Arc::new(working),
    );
    port.transcripts.set(Some(edited_conversation()));
    let (_, project, session) = seed(&mut port, "");
    let pid = switchboard::core::ProjectId(uuid::Uuid::parse_str(&project).unwrap());
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "tok-5e3cr3t".into(),
    );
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
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    launched(&mut port, &session);

    let (status, files) = get(&mut port, &format!("/api/v1/sessions/{session}/files"), t);
    assert_eq!(status, 200, "{files}");
    let body = &files["body"];
    assert_eq!(body["base"]["sha"], "abc123");
    assert_eq!(body["base"]["kind"], "branch");
    assert_eq!(body["base"]["onto"], "origin/main");
    let listed: Vec<(&str, bool, u64, u64)> = body["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap(),
                f["changed"].as_bool().unwrap(),
                f["added"].as_u64().unwrap(),
                f["removed"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![("notes.md", false, 0, 0), ("src/a.rs", true, 3, 1)]
    );

    let (status, diff) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/diff/abc123/src/a.rs"),
        t,
    );
    assert_eq!(status, 200, "{diff}");
    assert_eq!(diff["body"]["status"], "modified");
    let lines = &diff["body"]["body"]["hunks"][0]["lines"];
    assert_eq!(lines[0]["kind"], "removed");
    assert_eq!(lines[0]["marks"], serde_json::json!([[0, 3]]));
    assert_eq!(lines[1]["text"], "let t = \"<API_TOKEN>\";");
    assert_eq!(
        lines[1]["marks"],
        serde_json::json!([]),
        "a masked line's marks named the unmasked bytes"
    );

    for route in [
        "diff/zz/src/a.rs",
        "diff/abc123/../etc/passwd",
        "diff/abc123",
    ] {
        let (status, reply) = get(&mut port, &format!("/api/v1/sessions/{session}/{route}"), t);
        assert!(status == 400 || status == 404, "{route}: {status} {reply}");
    }
}

/// `session.diff` decodes its path as `file.read` does: each segment
/// once, with the same spellings read and the same ones refused.
#[test]
fn a_diffs_path_is_percent_decoded_once_per_segment() {
    use switchboard::ports::changes::{DiffBody, DiffLine, FileDiff, Hunk, LineKind};
    let mut working = FakeWorking::at(std::path::Path::new("/tmp"), "abc123");
    for (_, name) in DECODED_PATHS {
        working.diffs.insert(
            (*name).to_owned(),
            FileDiff {
                body: DiffBody::Hunks(vec![Hunk {
                    old_start: 1,
                    new_start: 1,
                    lines: vec![DiffLine {
                        kind: LineKind::Added,
                        text: format!("text of {name}"),
                        ..DiffLine::default()
                    }],
                }]),
                ..FileDiff::default()
            },
        );
    }
    let mut port = port_working(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        FakeDispatch::default(),
        Arc::new(working),
    );
    port.transcripts.set(Some(edited_conversation()));
    let (_, _, session) = seed(&mut port, "");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    launched(&mut port, &session);
    let mut read = |path: &str| {
        get(
            &mut port,
            &format!("/api/v1/sessions/{session}/diff/abc123/{path}"),
            t,
        )
    };

    for (sent, name) in DECODED_PATHS {
        let (status, reply) = read(sent);
        assert_eq!(status, 200, "{sent}: {reply}");
        let line = &reply["body"]["body"]["hunks"][0]["lines"][0];
        assert_eq!(line["text"], format!("text of {name}"), "{sent}");
    }
    for sent in REFUSED_PATHS {
        let (status, reply) = read(sent);
        assert_eq!(
            (status, code(&reply)),
            (400, "bad_request"),
            "{sent}: {reply}"
        );
    }
}

/// A repository with dotenv files and ordinary ones edited since its
/// one commit, which is the base answered: `gone` is a directory
/// deleted since, `was-dir` one that is a file now, and `notes.md` a
/// link to `.env`.
#[cfg(unix)]
fn repo_with_dotenv_files() -> (tempfile::TempDir, String) {
    let repo = tempfile::Builder::new()
        .prefix("sbdiff")
        .tempdir_in("/tmp")
        .unwrap();
    let root = repo.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "core.hooksPath=/nonexistent"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            // Set when the suite runs from a git hook, and they would
            // point git at the checkout the hook runs in.
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let write = |name: &str, text: &str| {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let dotenv = [".env", "sub/.env", "gone/.env", "was-dir/.env"];
    let plain = [
        "a.txt",
        "sub/a.txt",
        "gone/a.txt",
        "was-dir/a.txt",
        "deleted.txt",
        ".envrc",
        "x.env",
    ];
    git(&["init", "-q", "-b", "main"]);
    for name in dotenv {
        write(name, "MADE_UP=orange-boat\n");
    }
    for name in plain {
        write(name, "plain before\n");
    }
    std::os::unix::fs::symlink(".env", root.join("notes.md")).unwrap();
    // Dotenv names that reach an ordinary file, so that only the name
    // asked for can refuse them.
    std::os::unix::fs::symlink("a.txt", root.join(".env.link")).unwrap();
    std::os::unix::fs::symlink("../a.txt", root.join("sub/.env.link")).unwrap();
    git(&["add", "-A", "-f"]);
    git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    for name in dotenv {
        write(name, "MADE_UP=orange-boat-2\n");
    }
    for name in plain {
        write(name, "plain after\n");
    }
    write(".env.local", "MADE_UP=orange-boat-3\n");
    std::fs::remove_file(root.join("deleted.txt")).unwrap();
    std::fs::remove_dir_all(root.join("gone")).unwrap();
    std::fs::remove_dir_all(root.join("was-dir")).unwrap();
    write("was-dir", "a file\n");
    (repo, base)
}

/// `session.diff` against a real repository answers one file: a dotenv
/// file is refused by the name asked for and by the name it resolves
/// to, a path with several files under it, on disk or at the base, is
/// refused, and an ordinary file is served, a deleted one included.
#[cfg(unix)]
#[test]
fn a_diff_is_one_file_and_never_a_dotenv_one() {
    let (repo, base) = repo_with_dotenv_files();
    let root = repo.path().canonicalize().unwrap();
    let mut port = port_working(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        FakeDispatch::default(),
        Arc::new(switchboard::adapters::git::GitChanges),
    );
    port.transcripts.set(Some(edited_conversation()));
    let (_, _, session) = seed_at(&mut port, "", &root);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    launched(&mut port, &session);
    let mut read = |name: &str| {
        get(
            &mut port,
            &format!("/api/v1/sessions/{session}/diff/{base}/{name}"),
            Some(&token),
        )
    };

    let by_name = [
        ".env",
        ".ENV",
        ".env.local",
        ".ENV.LOCAL",
        "sub/.Env",
        "gone/.env",
        "notes.md",
        ".env.link",
        "sub/.env.link",
    ]
    .map(|name| (name, DOTENV_REFUSED));
    let by_reach = ["sub", "gone", "was-dir"].map(|name| (name, "not a single file"));
    for (name, why) in by_name.into_iter().chain(by_reach) {
        let (status, reply) = read(name);
        assert_eq!((status, code(&reply)), (400, "failed"), "{name}: {reply}");
        assert_eq!(reply["error"]["message"], why, "{name}");
        assert!(!reply.to_string().contains("orange-boat"), "{reply}");
    }
    for (name, change) in [
        ("a.txt", "modified"),
        ("deleted.txt", "deleted"),
        ("gone/a.txt", "deleted"),
        (".envrc", "modified"),
        ("x.env", "modified"),
    ] {
        let (status, reply) = read(name);
        assert_eq!(status, 200, "{name}: {reply}");
        assert_eq!(reply["body"]["status"], change, "{name}");
        let lines = &reply["body"]["body"]["hunks"][0]["lines"];
        assert_eq!(lines[0]["text"], "plain before", "{name}");
    }
}

/// A watched conversation moves when the transcript grows, with one
/// `changed {conversation}` the last response follows, and nothing is
/// said while it holds still.
#[test]
fn a_watched_conversation_moves_when_the_transcript_grows() {
    let mut port = port();
    port.transcripts.set(Some(conversation(2)));
    let (_, _, session) = seed(&mut port, "");
    let record = launched(&mut port, &session);
    port.app.set_watch_poll(Duration::from_millis(50));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let sub = subscribe(&mut port, &token);
    sub.send("watch", "conversation", &session);
    let got = events(&mut port, &sub);
    let moved = resources(&got);
    assert_eq!(
        moved.first(),
        Some(&("watching".into(), "conversation".into(), session.clone())),
        "{moved:?}"
    );
    assert!(
        moved.contains(&("changed".into(), "conversation".into(), session.clone())),
        "{moved:?}"
    );
    assert_eq!(
        port.app.watched_keys(),
        vec![ContentKey::Conversation(record)]
    );
    let first = port
        .app
        .content_revision(&ContentKey::Conversation(record))
        .unwrap();
    let (_, last) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/last-response"),
        Some(&token),
    );
    assert_eq!(
        (
            last["revision"].as_u64().unwrap(),
            last["body"]["n"].as_u64().unwrap()
        ),
        (first, 2)
    );
    assert!(events(&mut port, &sub).is_empty(), "nothing moved");

    port.transcripts.set(Some(conversation(3)));
    let got = events(&mut port, &sub);
    assert_eq!(
        resources(&got),
        vec![("changed".into(), "conversation".into(), session.clone())]
    );
    let next = got[0]["revision"].as_u64().unwrap();
    assert!(next > first);
    let (_, last) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/last-response"),
        Some(&token),
    );
    assert_eq!(
        (
            last["revision"].as_u64().unwrap(),
            last["body"]["n"].as_u64().unwrap()
        ),
        (next, 3)
    );
}

/// A command's runs are listed from the record, a run's output is the
/// tail of its log with the project's secret masked, a run that never
/// was is refused, and a watched run output moves when the log grows.
#[test]
fn a_runs_output_is_the_logs_masked_tail_and_moves_when_the_log_grows() {
    let mut port = port();
    let (_, project, _) = seed(&mut port, "");
    let pid = switchboard::core::ProjectId(uuid::Uuid::parse_str(&project).unwrap());
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "tok-5e3cr3t".into(),
    );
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
    let (session, record) = command_with_run(
        &mut port,
        &project,
        "$ make\nAPI_TOKEN=tok-5e3cr3t\nbuilding\n",
    );
    port.app.set_watch_poll(Duration::from_millis(50));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let t = Some(token.as_str());

    let (status, runs) = get(&mut port, &format!("/api/v1/sessions/{session}/runs"), t);
    assert_eq!(status, 200, "{runs}");
    let list = runs["body"]["runs"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["n"], 1);
    assert!(list[0]["started_ms"].is_u64());
    // The fake host lists no pane, so the reconcile closed the run.
    assert!(list[0]["ended_ms"].is_u64());
    assert_eq!(list[0]["exit"], serde_json::Value::Null);

    let (status, out) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/runs/1/output?lines=2"),
        t,
    );
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["body"]["n"], 1);
    assert_eq!(out["body"]["text"], "API_TOKEN=<API_TOKEN>\nbuilding");
    let first = out["revision"].as_u64().unwrap();
    let (status, missing) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/runs/2/output"),
        t,
    );
    assert_eq!(status, 404);
    assert_eq!(code(&missing), "no_run");

    let sub = subscribe(&mut port, &token);
    let key = ContentKey::RunOutput(record, 1);
    sub.send("watch", "run_output", &key.id());
    let got = resources(&events(&mut port, &sub));
    assert_eq!(
        got.first(),
        Some(&("watching".into(), "run_output".into(), key.id())),
        "{got:?}"
    );
    assert!(events(&mut port, &sub).is_empty(), "the log held still");
    let log = port.app.core().session(record).unwrap().runs[0].log.clone();
    let dir =
        switchboard::adapters::scrollback::scrollback_dir(&fakes::services().store.data_dir());
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join(log))
        .unwrap();
    writeln!(file, "done").unwrap();
    let got = events(&mut port, &sub);
    assert_eq!(
        resources(&got),
        vec![("changed".into(), "run_output".into(), key.id())]
    );
    assert!(got[0]["revision"].as_u64().unwrap() > first);
    let (_, out) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/runs/1/output?lines=1"),
        t,
    );
    assert_eq!(out["body"]["text"], "done");
}

// --- the web page

/// A reply's status, its headers with lowercased names, and its body.
type Answer = (u16, Vec<(String, String)>, String);

/// One request over a fresh pinned connection with extra header lines:
/// the status, the reply's headers with lowercased names, and the body.
fn http_head(
    addr: SocketAddr,
    config: &Arc<ClientConfig>,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> std::io::Result<Answer> {
    let tcp = TcpStream::connect(addr)?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    let conn = ClientConnection::new(
        Arc::clone(config),
        ServerName::try_from("localhost").unwrap(),
    )
    .map_err(std::io::Error::other)?;
    let mut s = StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock)?;
    }
    let mut extra = String::new();
    for (n, v) in headers {
        for part in [n, ": ", v, "\r\n"] {
            extra.push_str(part);
        }
    }
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{extra}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    s.flush()?;
    read_answer(&mut BufReader::new(s))
}

/// One reply off a connection: the status, the headers with lowercased
/// names, and the body.
fn read_answer<R: Read>(reader: &mut BufReader<R>) -> std::io::Result<Answer> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let status: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, line.clone()))?;
    let mut head = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((n, v)) = h.split_once(':') {
            head.push((n.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    let length = header(&head, "content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut out = vec![0; length];
    reader.read_exact(&mut out)?;
    Ok((status, head, String::from_utf8_lossy(&out).into_owned()))
}

/// `http_head` from a client thread, served by the app on this thread.
fn call_head(
    port: &mut Port,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, Vec<(String, String)>, String) {
    let addr = port.addr;
    let config = Arc::clone(&port.client);
    let headers: Vec<(String, String)> = headers
        .iter()
        .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
        .collect();
    let (method, path, body) = (method.to_owned(), path.to_owned(), body.to_owned());
    let client = std::thread::spawn(move || {
        let headers: Vec<(&str, &str)> = headers
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        http_head(addr, &config, &method, &path, &headers, &body)
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !client.is_finished() {
        assert!(std::time::Instant::now() < deadline, "no reply");
        port.app.serve_pending();
        std::thread::sleep(Duration::from_millis(2));
    }
    client.join().unwrap().expect("http")
}

fn header<'a>(head: &'a [(String, String)], name: &str) -> Option<&'a str> {
    head.iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// Open the pairing window with `code` and pair as a browser does,
/// asking for the cookie: the `Set-Cookie` value and the reply body.
fn pair_cookie(port: &mut Port, code: &str, scope: Scope) -> (String, serde_json::Value) {
    port.app.dispatch(AppAction::OpenPairing {
        code: code.into(),
        scope,
        agent: false,
    });
    let spki = port
        .remote
        .state()
        .identity
        .as_ref()
        .unwrap()
        .spki_sha256
        .clone();
    let body = serde_json::json!({
        "code": code,
        "device_name": "Safari on iPhone",
        "spki_sha256": spki,
        "transport": "cookie",
    });
    let (status, head, text) = call_head(port, "POST", "/api/v1/pair", &[], &body.to_string());
    assert_eq!(status, 200, "{text}");
    let cookie = header(&head, "set-cookie")
        .expect("a cookie was set")
        .to_owned();
    (cookie, json(&text))
}

/// `name=value` from a `Set-Cookie` value, as a browser sends it back.
fn cookie_pair(set_cookie: &str) -> String {
    set_cookie.split(';').next().unwrap().trim().to_owned()
}

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The page's three files are answered to anyone, with the headers
/// that hold them to themselves, and the connection closes after each;
/// anything else outside the API is the JSON 404 as before, and a
/// query on a page path is never echoed.
#[test]
fn the_page_is_served_to_anyone_with_its_headers() {
    let mut port = port();
    for (path, kind) in [
        ("/", "text/html"),
        ("/app.js", "text/javascript"),
        ("/app.css", "text/css"),
    ] {
        let (status, head, body) = call_head(&mut port, "GET", path, &[], "");
        assert_eq!(status, 200, "{path}");
        assert!(
            header(&head, "content-type").is_some_and(|v| v.starts_with(kind)),
            "{path}: {head:?}"
        );
        assert_eq!(header(&head, "content-security-policy"), Some(CSP));
        assert_eq!(header(&head, "cache-control"), Some("no-store"));
        assert_eq!(header(&head, "x-content-type-options"), Some("nosniff"));
        assert_eq!(header(&head, "referrer-policy"), Some("no-referrer"));
        assert_eq!(header(&head, "connection"), Some("close"));
        let page = switchboard::adapters::web::page("GET", path).unwrap();
        assert_eq!(body, page.body);
    }
    let (status, _, body) = call_head(&mut port, "GET", "/?code=QUERY2345", &[], "");
    assert_eq!(status, 200);
    assert!(!body.contains("QUERY2345"), "a query is not echoed");

    for (method, path) in [("GET", "/favicon.ico"), ("POST", "/"), ("GET", "/api")] {
        let (status, head, body) = call_head(&mut port, method, path, &[], "");
        assert_eq!(status, 404, "{method} {path}");
        assert_eq!(code(&json(&body)), "not_found");
        assert_eq!(header(&head, "content-type"), Some("application/json"));
    }
    // Every JSON reply tells a browser neither to keep it nor to read
    // it as anything else.
    let (_, head, _) = call_head(&mut port, "GET", "/api/v1/info", &[], "");
    assert_eq!(header(&head, "cache-control"), Some("no-store"));
    assert_eq!(header(&head, "x-content-type-options"), Some("nosniff"));
    // A stranger's reply ends its connection.
    assert_eq!(header(&head, "connection"), Some("close"));
}

/// Every route in the page's table is one the host serves: for a
/// paired device none answers `not_found`. And no `/api/v1/` string in
/// the script is outside the table, so the check covers them all.
#[test]
fn the_page_calls_only_routes_the_host_serves() {
    let mut port = port_dispatching(tickets_status());
    let (space, project, session) = seed(&mut port, "");
    let reply = control(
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
    assert!(!matches!(reply, Reply::Failed { .. }), "{reply:?}");
    let token = pair(&mut port, "ABCD2345", Scope::Control, "Pad");
    let script = include_str!("../web/app.js");
    let mut routes = Vec::new();
    for method in ["GET", "POST"] {
        let quoted = format!("'{method} /api/v1/");
        for (at, _) in script.match_indices(&quoted) {
            let entry = &script[at + 1..];
            let entry = &entry[..entry.find('\'').unwrap()];
            let (_, path) = entry.split_once(' ').unwrap();
            routes.push((method.to_owned(), path.to_owned()));
        }
    }
    assert_eq!(
        routes.len(),
        script.matches("/api/v1/").count(),
        "every API path in app.js is in its table"
    );
    assert!(routes.len() >= 10, "{routes:?}");
    for (method, path) in routes {
        let id = if path.starts_with("/api/v1/projects/") {
            &project
        } else if path.starts_with("/api/v1/spaces/") {
            &space
        } else {
            &session
        };
        let path = path
            .replace("{id}", id)
            .replace("{ticket}", "t1")
            .replace("{name}", "ops")
            .replace("{n}", "1");
        assert!(
            !path.contains('{'),
            "{path}: a placeholder this test does not fill"
        );
        let (status, reply) = call(&mut port, &method, &path, Some(&token), "{}");
        assert_ne!(
            code(&reply),
            "not_found",
            "{method} {path}: {status} {reply}"
        );
    }
}

/// A browser pairs as the command line does, `/info` then `/pair`, but
/// asks for a cookie: it gets one named for the host that its script
/// cannot read, and a body with no token. The cookie alone reads `/me`.
/// A native pairing is as it was.
#[test]
fn a_browser_pairs_into_a_cookie_named_for_the_host() {
    let mut port = port();
    let (status, info) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200);
    let (set_cookie, reply) = pair_cookie(&mut port, "ABCD2345", Scope::Read);
    let server_id = reply["body"]["server_id"].as_str().unwrap().to_owned();
    assert_eq!(info["body"]["server_id"], server_id);
    assert!(reply["body"].get("token").is_none(), "{reply}");
    assert_eq!(reply["body"]["scope"], "read");
    let attributes: Vec<&str> = set_cookie.split(';').map(str::trim).collect();
    assert!(attributes[0].starts_with(&format!("__Host-sb-{server_id}=")));
    for attribute in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
        assert!(attributes.contains(&attribute), "{set_cookie}");
    }
    assert!(!set_cookie.contains("Domain"), "{set_cookie}");
    assert_eq!(port.app.core().devices()[0].name, "Safari on iPhone");

    let cookie = cookie_pair(&set_cookie);
    let (status, _, text) = call_head(&mut port, "GET", "/api/v1/me", &[("Cookie", &cookie)], "");
    assert_eq!(status, 200, "{text}");
    let me = json(&text);
    assert_eq!(me["body"]["device_id"], reply["body"]["device_id"]);
    assert_eq!(me["body"]["name"], "Safari on iPhone");
    assert_eq!(me["body"]["scope"], "read");
    assert_eq!(me["body"]["server_id"], server_id);
    assert_eq!(me["body"]["server_name"], info["body"]["server_name"]);
    // Among other cookies, it is still found by its exact name.
    let (status, _, _) = call_head(
        &mut port,
        "GET",
        "/api/v1/waiting",
        &[("Cookie", &format!("theme=dark; {cookie}; other=1"))],
        "",
    );
    assert_eq!(status, 200);

    // A native client's pairing is unchanged: the token in the body.
    port.app.dispatch(AppAction::OpenPairing {
        code: "WXYZ6789".into(),
        scope: Scope::Read,
        agent: false,
    });
    let spki = info["body"]["spki_sha256"].as_str().unwrap();
    let body = serde_json::json!({ "code": "WXYZ6789", "device_name": "Pad", "spki_sha256": spki });
    let (status, head, text) = call_head(&mut port, "POST", "/api/v1/pair", &[], &body.to_string());
    assert_eq!(status, 200);
    assert!(header(&head, "set-cookie").is_none());
    assert_eq!(
        json(&text)["body"]["token"].as_str().map(str::len),
        Some(43)
    );
}

/// Two hosts on one address share a browser's cookie jar, since
/// cookies ignore ports. Each names its cookie for itself, reads only
/// its own, and a request carrying both is each host's own device; a
/// cookie under the bare prefix authenticates nothing.
#[test]
fn two_hosts_on_one_address_each_read_only_their_own_cookie() {
    let mut a = port();
    let mut b = port();
    let (set_a, reply_a) = pair_cookie(&mut a, "ABCD2345", Scope::Read);
    let (set_b, reply_b) = pair_cookie(&mut b, "ABCD2345", Scope::Read);
    let (cookie_a, cookie_b) = (cookie_pair(&set_a), cookie_pair(&set_b));
    let name = |c: &str| c.split('=').next().unwrap().to_owned();
    assert_ne!(name(&cookie_a), name(&cookie_b));
    let both = format!("{cookie_a}; {cookie_b}");
    for (port, reply) in [(&mut a, &reply_a), (&mut b, &reply_b)] {
        let (status, _, text) = call_head(port, "GET", "/api/v1/me", &[("Cookie", &both)], "");
        assert_eq!(status, 200, "{text}");
        assert_eq!(json(&text)["body"]["device_id"], reply["body"]["device_id"]);
    }
    let (status, _, text) = call_head(&mut a, "GET", "/api/v1/me", &[("Cookie", &cookie_b)], "");
    assert_eq!((status, code(&json(&text))), (401, "unauthorized"));
    let token_a = cookie_a.split_once('=').unwrap().1;
    let bare = format!("__Host-sb={token_a}");
    let (status, _, _) = call_head(&mut a, "GET", "/api/v1/me", &[("Cookie", &bare)], "");
    assert_eq!(status, 401, "only the host's own name is read");
}

/// A cookie rides every request a browser makes to the address, so a
/// cookie-only request that changes something must come from the page
/// this port served; a bearer request needs no `Origin`.
#[test]
fn a_cookie_write_or_upgrade_needs_the_pages_origin() {
    let mut port = port();
    let (_, _, session) = seed(&mut port, "");
    let (set_cookie, _) = pair_cookie(&mut port, "ABCD2345", Scope::Control);
    let cookie = cookie_pair(&set_cookie);
    let path = format!("/api/v1/sessions/{session}/send");
    let body = r#"{"op":"web-1","text":"hello"}"#;
    for origin in [None, Some("https://evil.example"), Some("http://localhost")] {
        let mut headers = vec![("Cookie", cookie.as_str())];
        if let Some(origin) = origin {
            headers.push(("Origin", origin));
        }
        let (status, _, text) = call_head(&mut port, "POST", &path, &headers, body);
        assert_eq!((status, code(&json(&text))), (403, "origin"), "{origin:?}");
    }
    let headers = [("Cookie", cookie.as_str()), ("Origin", "https://localhost")];
    let (status, _, text) = call_head(&mut port, "POST", &path, &headers, body);
    assert_ne!(code(&json(&text)), "origin", "{status} {text}");
    assert_ne!(status, 401);
    // A read by cookie needs none.
    let (status, _, _) = call_head(
        &mut port,
        "GET",
        "/api/v1/waiting",
        &[("Cookie", &cookie)],
        "",
    );
    assert_eq!(status, 200);

    let token = pair(&mut port, "WXYZ6789", Scope::Control, "Pad");
    let (status, reply) = call(
        &mut port,
        "POST",
        &path,
        Some(&token),
        r#"{"op":"native-1","text":"hi"}"#,
    );
    assert_ne!(code(&reply), "origin", "{status} {reply}");

    let with = |origin: &str| {
        vec![
            ("Cookie".to_owned(), cookie.clone()),
            ("Origin".to_owned(), origin.to_owned()),
        ]
    };
    assert!(
        subscribe_with(&mut port, with("https://evil.example"), "/api/v1/events").is_err(),
        "a foreign page's upgrade is refused"
    );
    assert!(
        subscribe_with(&mut port, with("https://localhost"), "/api/v1/events").is_ok(),
        "the page's own upgrade gets hello"
    );
}

/// `/me` says the device's scope as the dialog sets it; after a revoke
/// the cookie is a plain 401 while `/info` still names the same host
/// and key, which is how the page tells "removed" from "changed".
#[test]
fn me_follows_the_dialog_and_a_revoked_cookie_leaves_info_unchanged() {
    let mut port = port();
    let (_, before) = get(&mut port, "/api/v1/info", None);
    let (set_cookie, _) = pair_cookie(&mut port, "ABCD2345", Scope::Read);
    let cookie = cookie_pair(&set_cookie);
    let me = |port: &mut Port| {
        let (status, _, text) = call_head(port, "GET", "/api/v1/me", &[("Cookie", &cookie)], "");
        (status, json(&text))
    };
    assert_eq!(me(&mut port).1["body"]["scope"], "read");
    let id = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Control,
    });
    assert_eq!(me(&mut port).1["body"]["scope"], "control");
    port.app.dispatch(AppAction::RevokeDevice(id));
    let (status, reply) = me(&mut port);
    assert_eq!((status, code(&reply)), (401, "unauthorized"));
    let (_, after) = get(&mut port, "/api/v1/info", None);
    assert_eq!(after["body"]["server_id"], before["body"]["server_id"]);
    assert_eq!(after["body"]["spki_sha256"], before["body"]["spki_sha256"]);
}

/// A page load closes its connection, so it frees its stranger's slot
/// at once rather than at a deadline: four loads from one address,
/// more than its share, whose clients keep their sockets still leave
/// room for a fifth.
#[test]
fn a_page_load_frees_its_slot_at_once() {
    let port = port();
    let mut held = Vec::new();
    for _ in 0..MAX_UNAUTHENTICATED {
        let tcp = TcpStream::connect(port.addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let conn = ClientConnection::new(
            Arc::clone(&port.client),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut s = StreamOwned::new(conn, tcp);
        write!(s, "GET /app.css HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        s.flush().unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all)
            .expect("the host closed after the page");
        assert!(String::from_utf8_lossy(&all).starts_with("HTTP/1.1 200"));
        held.push(s);
    }
    std::thread::sleep(Duration::from_millis(50));
    let (status, _, _) = http_head(port.addr, &port.client, "GET", "/", &[], "").unwrap();
    assert_eq!(status, 200, "the fifth load found a slot");
}

/// The page has a window of its own: the 121st file in a minute is
/// 429, and `/info` and `/pair` keep their own windows.
#[test]
fn page_requests_have_their_own_rate_window() {
    let mut port = port();
    for i in 0..120 {
        let (status, _, _) =
            http_head(port.addr, &port.client, "GET", "/app.css", &[], "").unwrap();
        assert_eq!(status, 200, "request {i}");
    }
    let (status, _, body) = http_head(port.addr, &port.client, "GET", "/", &[], "").unwrap();
    assert_eq!((status, code(&json(&body))), (429, "rate_limited"));
    let (status, _) = get(&mut port, "/api/v1/info", None);
    assert_eq!(status, 200);
    let (status, reply) = call(&mut port, "POST", "/api/v1/pair", None, "{}");
    assert_eq!((status, code(&reply)), (403, "pairing_closed"));
}

/// The page in headless Chromium against this host: a browser that
/// refuses the cookie, pairing from the invite, the list and a session
/// at phone width, a reply kept across a poll, "Earlier turns" without a
/// gap after a refresh queued ahead of it, a session switch clearing the
/// conversation's chrome, the open conversation read only when its own
/// entry moved and once more after a turn's boundary, a host that says
/// to slow down (the page stops, says so, keeps what is drawn and
/// catches up by itself, a first load of sixty projects refused partway
/// included), one polling chain
/// across tab switches, a send typed once, a finished command's runs
/// and the chosen run's output, a running command's screen with its
/// runs beneath, the Tickets section (read only, its host text shown as
/// text, a gate's decision with the files of the stage before, idle
/// with nothing moving, a failed listing and a lost poll recovered, an
/// answered decision and a runner gone), an agent's answers drawn as
/// Markdown (markup as text, no script link, a cut turn said so) with a
/// code block's and a table's sideways scroll kept while the session
/// works, and the identity-changed and removed notices.
/// `tests/browser/page.mjs` is the browser half; this side pumps the
/// host and does each step's part when the script asks.
/// Not run by `cargo test`: it needs node and a Chromium download.
/// CI's `browser` job runs it on Linux with the same test command.
///
/// ```sh
/// cd tests/browser && npm ci && npx playwright install chromium
/// cargo test --locked --test remote -- --ignored the_page_works_in_a_real_browser --nocapture
/// ```
#[test]
#[ignore = "drives headless Chromium; see the doc comment"]
fn the_page_works_in_a_real_browser() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/browser");
    assert!(
        dir.join("node_modules").is_dir(),
        "the browser test needs its driver installed:\n  \
         cd tests/browser && npm ci && npx playwright install chromium\n  \
         cargo test --locked --test remote -- --ignored the_page_works_in_a_real_browser --nocapture"
    );
    let mut port = port_dispatching(browser_tickets(0));
    port.transcripts.set(Some(conversation(3)));
    let (space, project, session) = seed(&mut port, "");
    let record = launched(&mut port, &session);
    running(&mut port, &session, "\u{276f} ");
    // A session that has reported no turn refuses a reply.
    hook(&mut port, record, stopped());
    // Another Claude session, whose moving must not reread the open
    // one, and a shell to switch to.
    let helper = add_session(&mut port, &project, "helper", SessionKind::Claude);
    running(&mut port, &helper, "\u{276f} ");
    let shell = add_session(&mut port, &project, "shell", SessionKind::Shell);
    running(&mut port, &shell, "$ ");
    let helper_id = RecordId(uuid::Uuid::parse_str(&helper).unwrap());

    let mut child = Browser(
        std::process::Command::new("node")
            .arg("page.mjs")
            .current_dir(&dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("node"),
    );
    let mut stdin = child.0.stdin.take().unwrap();
    let stdout = child.0.stdout.take().unwrap();
    let mut stderr = child.0.stderr.take().unwrap();
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    let mut done = false;
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "the browser ran out of time"
        );
        port.app.serve_pending();
        let line = match lines.recv_timeout(Duration::from_millis(2)) {
            Ok(line) => line,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let Some(step) = line.strip_prefix("STEP ") else {
            if line == "DONE" {
                done = true;
            }
            println!("{line}");
            continue;
        };
        let answer = browser_step(&mut port, step, &space, &project, record, helper_id);
        writeln!(stdin, "{answer}").unwrap();
        stdin.flush().unwrap();
    }
    let status = child.0.wait().unwrap();
    let errors = errors.join().unwrap();
    assert!(status.success() && done, "{status}: {errors}");
}

/// The node child, killed if the test panics first.
struct Browser(std::process::Child);

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A pairing window opened with `code` at `scope`: the step's answer,
/// `invite <url>`.
fn browser_invite(port: &mut Port, code: &str, scope: Scope) -> String {
    port.app.dispatch(AppAction::OpenPairing {
        code: code.into(),
        scope,
        agent: false,
    });
    let identity = port.remote.state().identity.clone().unwrap();
    let window = port.app.core().pairing().unwrap().clone();
    let url = switchboard::core::remote::invite_url(&identity, &window, None, port.addr.port());
    format!("invite {url}")
}

/// The host's part of one step of `tests/browser/page.mjs`: its answer.
fn browser_step(
    port: &mut Port,
    step: &str,
    space: &str,
    project: &str,
    record: RecordId,
    helper: RecordId,
) -> String {
    let invite = |port: &mut Port, code: &str| browser_invite(port, code, Scope::Control);
    let revoke_all = |port: &mut Port| {
        let ids: Vec<_> = port.app.core().devices().iter().map(|d| d.id).collect();
        for id in ids {
            port.app.dispatch(AppAction::RevokeDevice(id));
        }
    };
    match step {
        "refused-cookie" => invite(port, "WXYZ2345"),
        "pair" => {
            // The device the refusing browser paired as holds no cookie.
            assert_eq!(port.app.core().devices().len(), 1, "the refused pairing");
            revoke_all(port);
            invite(port, "ABCD2345")
        }
        "poll-keeps-reply" => {
            port.app
                .dispatch(AppAction::RenameSession(record, "investigator 2".into()));
            port.transcripts.set(Some(conversation(4)));
            port.app.poll_now();
            "go".into()
        }
        "grow-45" | "grow-70" | "rename-open" => {
            let (name, turns) = match step {
                "grow-45" => ("investigator 3", Some(45)),
                "grow-70" => ("investigator 4", Some(70)),
                _ => ("investigator 5", None),
            };
            port.app
                .dispatch(AppAction::RenameSession(record, name.into()));
            if let Some(turns) = turns {
                port.transcripts.set(Some(conversation(turns)));
            }
            port.app.poll_now();
            "go".into()
        }
        "slow-move" | "slow-over" | "many-projects" => slow_step(port, step, space, record, helper),
        "rename-other" => {
            port.app
                .dispatch(AppAction::RenameSession(helper, "helper 2".into()));
            port.app.poll_now();
            "go".into()
        }
        "stop" => {
            hook(port, record, stopped());
            port.app.poll_now();
            "go".into()
        }
        "transcript-5" | "transcript-6" => {
            // The transcript alone: the entry does not move.
            let turns = if step == "transcript-5" { 5 } else { 6 };
            port.transcripts.set(Some(conversation(turns)));
            "go".into()
        }
        "sent" => {
            port.app.settle_host();
            let written = port.host.state().written.clone();
            let sent = written.iter().filter(|(_, text)| text == "second").count();
            assert_eq!(sent, 1, "{written:?}");
            "go".into()
        }
        "finished-command" => {
            finished_command(port, project);
            port.app.poll_now();
            "go".into()
        }
        "running-command" => {
            running_command(port, project, "$ make\nlive screen");
            "go".into()
        }
        "pins" | "pin-later" | "rename-project" | "rename-after-pins" => {
            pins_step(port, step, space, project, record, helper);
            "go".into()
        }
        "tickets-move" | "tickets-move-again" | "tickets-answer" => {
            let moves = match step {
                "tickets-move" => 1,
                "tickets-move-again" => 0,
                _ => 2,
            };
            port.app
                .dispatch(AppAction::DispatchStatus(Some(browser_tickets(moves))));
            "go".into()
        }
        "tickets-no-runner" => {
            port.app.dispatch(AppAction::DispatchStatus(None));
            "go".into()
        }
        "markdown" | "markdown-grow" => markdown_step(port, step == "markdown-grow", record),
        "changed-and-removed" => {
            revoke_all(port);
            "go".into()
        }
        "items" | "items-change" | "items-sent" | "items-read" => items_step(port, step, helper),
        _ => "go".into(),
    }
}

/// The steps of `tests/browser/page.mjs` about a host that says to slow
/// down: another session moving, as a working pane does each second; the
/// open one renamed with seven turns; and sixty more projects, with a
/// pairing to list them.
fn slow_step(
    port: &mut Port,
    step: &str,
    space: &str,
    record: RecordId,
    helper: RecordId,
) -> String {
    match step {
        "slow-move" => {
            let names = ["helper 2", "helper 3"];
            let next = usize::from(port.app.core().session(helper).unwrap().name == names[0]);
            port.app
                .dispatch(AppAction::RenameSession(helper, names[next].into()));
        }
        "slow-over" => {
            port.app
                .dispatch(AppAction::RenameSession(record, "investigator 6".into()));
            port.transcripts.set(Some(conversation(7)));
        }
        _ => {
            for i in 0..60 {
                let add = Body::ProjectAdd {
                    space: space.into(),
                    name: format!("many {i}"),
                    root: PathBuf::from("/tmp"),
                };
                let reply = control(port, Request::new(format!("many-{i}"), add));
                assert!(!matches!(reply, Reply::Failed { .. }), "{reply:?}");
            }
            return browser_invite(port, "MANY2345", Scope::Control);
        }
    }
    port.app.poll_now();
    "go".into()
}

/// The items steps of `tests/browser/page.mjs`: the standing agent
/// `ops`, running and between turns, with two questions, a to-do and a
/// waiting item; then the first question amended and a fifth item
/// opened, with another session renamed so the page reads again; then
/// the page's Send checked at the pane; then a read device's pairing.
/// The step's answer: `invite <url>` for the first and the last.
#[allow(clippy::too_many_lines)] // the agent's whole life, read in order
fn items_step(port: &mut Port, step: &str, helper: RecordId) -> String {
    use switchboard_control::{ItemCall, ItemOptionView};
    if step == "items-read" {
        return browser_invite(port, "READ2345", Scope::Read);
    }
    let session = |port: &Port| {
        port.app
            .core()
            .workspaces()
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| s.name == "ops")
            .map(|s| s.id)
    };
    if step == "items" {
        let reply = control(
            port,
            Request::new(
                "items-ops",
                Body::StandingNew {
                    name: "ops".into(),
                    agent: None,
                    instructions: None,
                    launch_flags: Vec::new(),
                    remote_control: false,
                },
            ),
        );
        assert!(!matches!(reply, Reply::Failed { .. }), "{reply:?}");
        let id = session(port).expect("ops");
        running(port, &id.0.to_string(), "\u{276f} ");
        hook(port, id, stopped());
    }
    let id = session(port).expect("ops");
    if step == "items-sent" {
        port.app.settle_host();
        let typed = port.host.state().typed.clone();
        let pane = HostId(id.host_name());
        let sent: Vec<_> = typed.iter().filter(|(h, _)| *h == pane).collect();
        assert_eq!(sent.len(), 1, "{typed:?}");
        assert!(sent[0].1.contains("d1 merge"), "{sent:?}");
        assert!(sent[0].1.contains("ship it friday"), "{sent:?}");
        return "go".into();
    }
    let token = port
        .host
        .state()
        .spawned
        .iter()
        .rev()
        .find(|s| s.id == HostId(id.host_name()))
        .and_then(|s| {
            s.env
                .iter()
                .find(|(k, _)| k == "SWITCHBOARD_RECORD_TOKEN")
                .map(|(_, v)| v.clone())
        })
        .expect("the pane's token");
    let mut n = 0;
    let mut call = |port: &mut Port, call: ItemCall| {
        n += 1;
        let reply = control(
            port,
            Request::new(
                format!("{step}-{n}"),
                Body::SessionItem {
                    session: id.0.to_string(),
                    token: token.clone(),
                    call,
                },
            ),
        );
        assert!(!matches!(reply, Reply::Failed { .. }), "{reply:?}");
    };
    let open = |title: &str, options: &[(&str, &str, bool)], todo: bool| ItemCall::Open {
        parent: None,
        title: title.into(),
        body: format!("{title}, the body"),
        options: options
            .iter()
            .map(|(word, consequence, recommended)| ItemOptionView {
                word: (*word).into(),
                consequence: (*consequence).into(),
                recommended: *recommended,
            })
            .collect(),
        todo,
        links: vec![],
        detail: "## Why\n\n- one\n- two".into(),
    };
    if step == "items" {
        call(
            port,
            open(
                "Merge the branch?",
                &[("merge", "it lands on main", true), ("wait", "", false)],
                false,
            ),
        );
        call(port, open("Rotate the deploy key", &[], true));
        call(
            port,
            open(
                "Ship on Friday?",
                &[("ship", "it goes out Friday", false), ("hold", "", false)],
                false,
            ),
        );
        call(port, open("Check the deploy", &[], true));
        call(
            port,
            ItemCall::Wait {
                key: "D4".into(),
                due: None,
                event: Some("the deploy finishing".into()),
                next: "read its log".into(),
                authorized: false,
                note: None,
                ticket: None,
                host: None,
                what: None,
            },
        );
    } else {
        call(
            port,
            ItemCall::Amend {
                key: "D1".into(),
                title: Some("Merge the branch now?".into()),
                body: None,
                detail: None,
                options: vec![],
                recommend: None,
            },
        );
        call(
            port,
            open("Renew the certificate?", &[("renew", "", true)], false),
        );
        // The list moves, so the page reads the open session again now
        // rather than at its next slow poll.
        port.app
            .dispatch(AppAction::RenameSession(helper, "helper items".into()));
        port.app.poll_now();
    }
    if step == "items" {
        browser_invite(port, "ITEM2345", Scope::Control)
    } else {
        "go".into()
    }
}

/// The Markdown steps of `tests/browser/page.mjs`: the open session
/// renamed so the page reads it again, with `markdown_conversation`.
fn markdown_step(port: &mut Port, grown: bool, record: RecordId) -> String {
    let name = if grown {
        "investigator md 2"
    } else {
        "investigator md"
    };
    port.app
        .dispatch(AppAction::RenameSession(record, name.into()));
    port.transcripts.set(Some(markdown_conversation(grown)));
    port.app.poll_now();
    "go".into()
}

/// The pins steps of `tests/browser/page.mjs`: the first sets, a set
/// added later, a project renamed under the open section, and a session
/// renamed once it is closed.
fn pins_step(
    port: &mut Port,
    step: &str,
    space: &str,
    project: &str,
    record: RecordId,
    helper: RecordId,
) {
    match step {
        "pins" => {
            let file = |path: &str| PinTarget::File {
                project: project.to_owned(),
                path: PathBuf::from(path),
            };
            let long = format!("docs/{}.md", "x".repeat(150));
            // Stored out of place: the page lists them top to bottom.
            let notes = vec![
                (file("<i>note.md"), 4),
                (file("docs/plan.md"), 0),
                (file(&long), 2),
            ];
            pin_set(port, "pn", space, "Notes", notes);
            let global = SpaceId::GLOBAL.0.to_string();
            pin_set(
                port,
                "pg",
                &global,
                "Global desk",
                vec![(file("global.md"), 0)],
            );
            let session = PinTarget::Session {
                session: record.0.to_string(),
            };
            pin_set(port, "ps", space, "Sessions only", vec![(session, 0)]);
        }
        "pin-later" => {
            let later = PinTarget::File {
                project: project.to_owned(),
                path: PathBuf::from("later.md"),
            };
            pin_set(port, "pl", space, "Later", vec![(later, 0)]);
        }
        "rename-project" => {
            let id = switchboard::core::ProjectId(uuid::Uuid::parse_str(project).unwrap());
            port.app
                .dispatch(AppAction::RenameProject(id, "renamed project".into()));
        }
        _ => {
            port.app
                .dispatch(AppAction::RenameSession(helper, "helper build".into()));
        }
    }
    port.app.poll_now();
}

/// Markup in host text the page must show as text: an element that
/// ran would set `window.__pwned`.
const MARKUP_IMG: &str = "<img src=x onerror=\"window.__pwned=1\">";

/// The browser test's tickets: `tickets_status` with markup in a title,
/// a question, an option, a parked reason and an artifact's name, and a
/// gate-only attempt at `plan`, where `t1`'s lanes decision waits, so
/// the files it is about are the investigation's. `moves` 1 answers
/// `t2`'s rerun question; 2 also answers the lanes question.
fn browser_tickets(moves: u8) -> switchboard::ports::dispatch::Status {
    use switchboard::ports::dispatch::AttemptView;
    let mut status = tickets_status();
    // The runner's order: t2, t1, t3.
    let t1 = &mut status.tickets[1];
    t1.title = format!("One file per entry <b>bold</b>{MARKUP_IMG}");
    t1.decisions[0].question = format!("lanes? <b>which</b>{MARKUP_IMG}");
    t1.decisions[0]
        .options
        .push(format!("both <b>at once</b>{MARKUP_IMG}"));
    t1.attempts[0].artifacts.push((
        format!("summary <b>{MARKUP_IMG}</b>.md"),
        "/dispatch/tickets/t1/investigate/1/root/summary.md".into(),
    ));
    t1.attempts.push(AttemptView {
        stage: "plan".into(),
        n: 1,
        context: "root".into(),
        kind: "gate-only".into(),
        state: "running".into(),
        started_ms: 5,
        ..AttemptView::default()
    });
    if moves >= 2 {
        t1.decisions[0].state = "answered".into();
        t1.decisions[0].answer = Some("frontend".into());
    }
    status.tickets[2].reason = Some(format!("owner's <b>call</b>{MARKUP_IMG}"));
    if moves >= 1 {
        status.tickets[0].decisions[1].state = "answered".into();
        status.tickets[0].decisions[1].answer = Some("rerun".into());
    }
    status
}

/// A set's secret, with a quote in it so a mask after serialization
/// would miss it.
const SET_VALUE: &str = "dk-\"q7Zp\"-9041";
const CHECKS_PATH: &str = "/dispatch/tickets/t1/investigate/1/root/checks.log";
const PROBE_PATH: &str = "/dispatch/tickets/t1/investigate/1/root/evidence/probe.log";

/// A port whose fixture ticket carries `SET_VALUE` in its body, its
/// checks log, its evidence text and its events, with the `deploy` set
/// holding it as `DEPLOY_KEY` granted to the attempt's session (a
/// record made here, named in the status the app is handed). The
/// runner lists the checks log among the artifacts too, as real
/// Dispatch does. Returns the port and the session.
fn port_with_a_granted_ticket(big: bool) -> (Port, String) {
    if big {
        port_with_a_checks_log_of(800 * 1024)
    } else {
        port_with_ticket_text(
            format!("+ deploy --key {SET_VALUE}\nok\n"),
            format!("Deploy with {SET_VALUE}."),
        )
    }
}

/// The granted ticket with a checks log of `len` bytes.
fn port_with_a_checks_log_of(len: usize) -> (Port, String) {
    port_with_ticket_text("x".repeat(len), format!("Deploy with {SET_VALUE}."))
}

/// The granted ticket with `checks` as its checks log and `body` as
/// its body.
fn port_with_ticket_text(checks: String, body: String) -> (Port, String) {
    port_with_ticket_texts(checks, format!("probe saw {SET_VALUE}\n"), body)
}

/// [`port_with_ticket_text`] with `probe` as the evidence `probe.log`.
fn port_with_ticket_texts(checks: String, probe: String, body: String) -> (Port, String) {
    use switchboard::ports::dispatch::EventView;
    let secrets = FakeSecrets::default();
    let mut port = port_built(
        FakeHost::default(),
        secrets,
        FakeRemoteStore::default(),
        FakeDispatch {
            status: Some(tickets_status()),
            artifacts: [
                (NOTES_PATH.into(), "Found it: one file each.\n".to_owned()),
                (CHECKS_PATH.into(), checks),
                (PROBE_PATH.into(), probe),
            ]
            .into_iter()
            .collect(),
            events: vec![EventView {
                seq: 1,
                at_ms: 3,
                stage: "investigate".into(),
                kind: "stage".into(),
                text: format!("ran with {SET_VALUE}"),
                ..EventView::default()
            }],
            ..FakeDispatch::default()
        },
    );
    let (_, project, _) = seed(&mut port, "");
    port.app.dispatch(AppAction::SetEnvSetup { open: true });
    for (op, body) in [
        (
            "up",
            Body::EnvSetUpsert {
                name: "deploy".into(),
                vars: Vec::new(),
                aws: None,
            },
        ),
        (
            "sec",
            Body::EnvSecretStore {
                set: "deploy".into(),
                name: "DEPLOY_KEY".into(),
                value: SET_VALUE.into(),
            },
        ),
    ] {
        let reply = control(&mut port, Request::new(op, body));
        assert!(matches!(reply, Reply::Persisted { .. }), "{op}: {reply:?}");
    }
    let reply = control(
        &mut port,
        Request::new(
            "se",
            Body::SessionNew {
                project,
                name: "implementer".into(),
                session_kind: SessionKind::Shell,
                cwd: PathBuf::from("/tmp"),
                launch: Launch::Shell,
                prompt: None,
                notes: String::new(),
                env: std::collections::BTreeMap::new(),
                env_sets: Vec::new(),
                replaces: None,
                dispatch_role: None,
                proof: None,
            },
        ),
    );
    let session = made_id(&reply, RecordKind::Session);
    let reply = control(
        &mut port,
        Request::new(
            "gr",
            Body::EnvGrant {
                project: None,
                session: Some(session.clone()),
                runner: false,
                set: "deploy".into(),
                remove: false,
            },
        ),
    );
    assert!(matches!(reply, Reply::Persisted { .. }), "{reply:?}");
    let mut status = tickets_status();
    let t1 = &mut status.tickets[1];
    t1.body = body;
    t1.attempts[0].session = Some(session.clone());
    t1.attempts[0]
        .artifacts
        .push(("checks".into(), CHECKS_PATH.into()));
    port.app.dispatch(AppAction::DispatchStatus(Some(status)));
    (port, session)
}

/// The key the listing gives the file named `name` on t1's attempt.
fn file_key_named(port: &mut Port, token: &str, name: &str) -> String {
    let (status, reply) = get(port, "/api/v1/dispatch/tickets/t1", Some(token));
    assert_eq!(status, 200, "{reply}");
    reply["body"]["attempts"][0]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == name)
        .and_then(|f| f["key"].as_str())
        .unwrap_or_else(|| panic!("no {name}: {reply}"))
        .to_owned()
}

#[test]
fn a_tickets_text_reaches_a_device_with_granted_values_named() {
    let (mut port, session) = port_with_a_granted_ticket(false);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());

    // The listing names the log once, though the runner lists it twice.
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/t1", t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["body"], "Deploy with <DEPLOY_KEY>.");
    assert!(!reply.to_string().contains("q7Zp"), "{reply}");
    let names: Vec<&str> = reply["body"]["attempts"][0]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["notes", "token", "checks", "probe.log", "shot.png"]);

    // The checks log and the evidence text, first through the runner's
    // read and then from the Mac's cache.
    let checks = file_key_named(&mut port, &token, "checks");
    let probe = file_key_named(&mut port, &token, "probe.log");
    for _ in 0..2 {
        let (status, reply) = get(
            &mut port,
            &format!("/api/v1/dispatch/tickets/t1/files/{checks}"),
            t,
        );
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["body"]["text"], "+ deploy --key <DEPLOY_KEY>\nok\n");
        let (status, reply) = get(
            &mut port,
            &format!("/api/v1/dispatch/tickets/t1/files/{probe}"),
            t,
        );
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["body"]["text"], "probe saw <DEPLOY_KEY>\n");
    }

    // The events, read and then from the cache, and the list.
    for _ in 0..2 {
        let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/t1/events", t);
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["body"]["events"][0]["text"], "ran with <DEPLOY_KEY>");
    }
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets", t);
    assert_eq!(status, 200, "{reply}");
    assert!(!reply.to_string().contains("q7Zp"), "{reply}");

    // A grant taken back leaves the value masked: text printed while
    // it was granted may still be on the port.
    let reply = control(
        &mut port,
        Request::new(
            "rm",
            Body::EnvGrant {
                project: None,
                session: Some(session.clone()),
                runner: false,
                set: "deploy".into(),
                remove: true,
            },
        ),
    );
    assert!(matches!(reply, Reply::Persisted { .. }), "{reply:?}");
    let (_, reply) = get(&mut port, "/api/v1/dispatch/tickets/t1", t);
    assert_eq!(reply["body"]["body"], "Deploy with <DEPLOY_KEY>.");

    // A store that cannot read the set's secret refuses the read.
    let reply = control(
        &mut port,
        Request::new(
            "re",
            Body::EnvGrant {
                project: None,
                session: Some(session),
                runner: false,
                set: "deploy".into(),
                remove: false,
            },
        ),
    );
    assert!(matches!(reply, Reply::Persisted { .. }), "{reply:?}");
    port.secrets.set_failing(true);
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/dispatch/tickets/t1/files/{checks}"),
        t,
    );
    assert_eq!((status, code(&reply)), (503, "policy"), "{reply}");
    assert!(!reply.to_string().contains("q7Zp"), "{reply}");
}

#[test]
fn a_tickets_file_over_the_cap_is_refused_whole() {
    let (mut port, _) = port_with_a_granted_ticket(true);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let checks = file_key_named(&mut port, &token, "checks");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/dispatch/tickets/t1/files/{checks}"),
        Some(&token),
    );
    assert_eq!((status, code(&reply)), (413, "too_large"), "{reply}");
    let reason = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(reason.contains(&(800 * 1024).to_string()), "{reply}");
}

/// The checks log of `len` bytes as a device reads it.
fn checks_log_read(len: usize) -> (u16, serde_json::Value) {
    let (mut port, _) = port_with_a_checks_log_of(len);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let checks = file_key_named(&mut port, &token, "checks");
    get(
        &mut port,
        &format!("/api/v1/dispatch/tickets/t1/files/{checks}"),
        Some(&token),
    )
}

#[test]
fn a_tickets_file_under_the_file_cap_reaches_a_device_whole() {
    let (status, reply) = checks_log_read(200 * 1024);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["text"].as_str().unwrap().len(), 200 * 1024);
    assert!(
        reply["body"]["truncated"].is_null(),
        "{}",
        reply["body"]["truncated"]
    );
}

/// The checks log past the cap keeps its end, where a failed check
/// is, and says the start was cut.
#[test]
fn a_tickets_file_past_the_file_cap_is_cut_and_says_so() {
    let checks = format!(
        "{}{}FAILED: one test\n",
        "a".repeat(300 * 1024),
        "b".repeat(64)
    );
    let (mut port, _) = port_with_ticket_text(checks, "Short.".into());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let key = file_key_named(&mut port, &token, "checks");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/dispatch/tickets/t1/files/{key}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{reply}");
    let text = reply["body"]["text"].as_str().unwrap();
    assert_eq!(text.len(), 256 * 1024);
    assert!(text.ends_with("FAILED: one test\n"));
    assert_eq!(reply["body"]["truncated"], serde_json::json!(["text"]));
    assert_eq!(reply["body"]["cut"], "start");
}

/// Any other file past the cap keeps its head.
#[test]
fn a_file_other_than_the_checks_log_past_the_cap_keeps_its_head() {
    let probe = format!("HEAD{}", "p".repeat(300 * 1024));
    let (mut port, _) = port_with_ticket_texts("ok\n".into(), probe, "Short.".into());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let key = file_key_named(&mut port, &token, "probe.log");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/dispatch/tickets/t1/files/{key}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{reply}");
    let text = reply["body"]["text"].as_str().unwrap();
    assert_eq!(text.len(), 256 * 1024);
    assert!(text.starts_with("HEAD"));
    assert_eq!(reply["body"]["truncated"], serde_json::json!(["text"]));
    assert!(reply["body"]["cut"].is_null(), "{}", reply["body"]["cut"]);
}

#[test]
fn a_secret_across_the_file_cap_is_masked_before_the_cut() {
    // The checks log keeps its last 256 KiB; unmasked, that cut would
    // start inside the value and keep `Zp"-9041`.
    let total = 300 * 1024;
    let start = total - 256 * 1024;
    let at = start - 4;
    let checks = format!(
        "{}{SET_VALUE}{}",
        "a".repeat(at),
        "b".repeat(total - at - SET_VALUE.len())
    );
    let (mut port, _) = port_with_ticket_text(checks, "Short.".into());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let key = file_key_named(&mut port, &token, "checks");
    let (status, reply) = get(
        &mut port,
        &format!("/api/v1/dispatch/tickets/t1/files/{key}"),
        Some(&token),
    );
    assert_eq!(status, 200, "{reply}");
    let text = reply["body"]["text"].as_str().unwrap();
    assert_eq!(text.len(), 256 * 1024);
    // Masked, the value is two bytes shorter, so the kept end starts
    // two bytes into its marker.
    assert!(text.starts_with("EPLOY_KEY>b"), "{}", &text[..16]);
    // The whole reply is searched only for `Zp`, which no id in it can
    // spell. `9041` is hex, as the run's `epoch` is, so it is searched
    // for in the file's text alone.
    assert!(!reply.to_string().contains("Zp"), "{reply}");
    assert!(!text.contains("9041"), "{reply}");
    assert_eq!(reply["body"]["truncated"], serde_json::json!(["text"]));
    assert_eq!(reply["body"]["cut"], "start");
}

#[test]
fn a_tickets_long_body_reaches_a_device_whole() {
    let body = "w".repeat(20 * 1024);
    let (mut port, _) = port_with_ticket_text("ok\n".into(), body.clone());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/t1", Some(&token));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["body"], body.as_str());
    assert!(
        reply["body"]["truncated"].is_null(),
        "{}",
        reply["body"]["truncated"]
    );
}

/// A tester's screenshots reach the device whether or not the try ran
/// with grants (the client pipeline's always does); the attempt says
/// so, and a client labels them rather than losing them.
#[test]
fn an_image_of_an_attempt_that_ran_with_grants_is_served_and_the_attempt_says_so() {
    let mut status = tickets_status();
    status.tickets[1].attempts[0].checks.as_mut().unwrap().env = true;
    let mut port = port_dispatching(status);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let shot = file_key_named(&mut port, &token, "shot.png");
    let read = format!("/api/v1/dispatch/tickets/t1/files/{shot}");
    let (status, reply) = get(&mut port, &read, Some(&token));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["media"], "image/png");
    let (_, ticket) = get(&mut port, "/api/v1/dispatch/tickets/t1", Some(&token));
    assert_eq!(ticket["body"]["attempts"][0]["env"], true, "{ticket}");
    // The same attempt without grants is unmarked.
    port.app
        .dispatch(AppAction::DispatchStatus(Some(tickets_status())));
    let (_, ticket) = get(&mut port, "/api/v1/dispatch/tickets/t1", Some(&token));
    assert_eq!(ticket["body"]["attempts"][0]["env"], false, "{ticket}");
}

/// A ticket file is refused when its path, or the file a link at that
/// path leads to, has a dotenv name, as text and as an image, and
/// Dispatch is not asked for one. Its name stays in the listing, and
/// the ordinary files beside it are served.
#[cfg(unix)]
#[test]
fn a_tickets_dotenv_files_are_listed_and_never_served() {
    let dir = tempfile::Builder::new()
        .prefix("sbtick")
        .tempdir_in("/tmp")
        .unwrap();
    let at = |name: &str| dir.path().join(name);
    for name in [".env", ".Env.md", ".env.txt", ".ENV.PNG"] {
        std::fs::write(at(name), "MADE_UP=orange-boat\n").unwrap();
    }
    std::os::unix::fs::symlink(".env", at("linked.png")).unwrap();
    std::fs::write(at("plain.png"), SHOT_BYTES).unwrap();
    // A dotenv name that reaches an ordinary file.
    std::os::unix::fs::symlink("plain.png", at(".env.json")).unwrap();

    let mut status = tickets_status();
    let attempt = &mut status.tickets[1].attempts[0];
    attempt.artifacts.push(("report".into(), at(".Env.md")));
    let on_disk = [
        ".env.txt",
        ".ENV.PNG",
        "linked.png",
        ".env.json",
        "plain.png",
    ];
    for name in on_disk {
        let mut e = attempt.evidence[0].clone();
        e.rel = name.into();
        e.path = at(name);
        attempt.evidence.push(e);
    }
    let texts = [at(".Env.md"), at(".env.txt")].map(|p| (p, "MADE_UP=orange-boat\n".to_owned()));
    let dispatch = FakeDispatch {
        status: Some(status.clone()),
        artifacts: texts
            .into_iter()
            .chain([(NOTES_PATH.into(), "Found it.\n".to_owned())])
            .collect(),
        ..FakeDispatch::default()
    };
    let calls = Arc::clone(&dispatch.calls);
    let mut port = port_built(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        dispatch,
    );
    port.app.dispatch(AppAction::DispatchStatus(Some(status)));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let asked = || {
        let calls = calls.lock().unwrap();
        calls
            .iter()
            .filter(|c| matches!(c, dispatch_control::Body::Artifact { .. }))
            .count()
    };
    let mut read = |name: &str| {
        // The key is from the listing, which names every one of them.
        let key = file_key_named(&mut port, &token, name);
        get(
            &mut port,
            &format!("/api/v1/dispatch/tickets/t1/files/{key}"),
            Some(&token),
        )
    };

    for name in ["report", ".env.txt", ".ENV.PNG", "linked.png", ".env.json"] {
        let (status, reply) = read(name);
        assert_eq!((status, code(&reply)), (400, "failed"), "{name}: {reply}");
        assert_eq!(reply["error"]["message"], DOTENV_REFUSED, "{name}");
    }
    assert_eq!(asked(), 0, "a refused text is not asked for");

    let (status, reply) = read("notes");
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["text"], "Found it.\n");
    assert_eq!(asked(), 1);
    let (status, reply) = read("plain.png");
    assert_shot_whole(SHOT_BYTES, status, &reply);
}

/// A port whose `shot.png` evidence is `bytes` at a path of its own,
/// so tests running in parallel never share the file.
fn port_with_a_shot_of(bytes: &[u8], name: &str) -> Port {
    let mut status = tickets_status();
    let path = format!("/tmp/switchboard-remote-tests/{name}.png");
    std::fs::create_dir_all("/tmp/switchboard-remote-tests").unwrap();
    std::fs::write(&path, bytes).unwrap();
    let shot = status.tickets[1].attempts[0]
        .evidence
        .iter_mut()
        .find(|e| e.rel == "shot.png")
        .unwrap();
    shot.path = path.into();
    port_dispatching(status)
}

/// `len` bytes: a PNG signature and then a pattern that does not repeat
/// soon, so a cut or shifted copy cannot compare equal.
fn shot_bytes(len: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend((0..len - bytes.len()).map(|i| u8::try_from(i * 31 % 251).unwrap()));
    bytes
}

/// The `shot.png` evidence of `bytes` as a device reads it.
fn shot_read(bytes: &[u8], name: &str) -> (u16, serde_json::Value) {
    let mut port = port_with_a_shot_of(bytes, name);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let shot = file_key_named(&mut port, &token, "shot.png");
    get(
        &mut port,
        &format!("/api/v1/dispatch/tickets/t1/files/{shot}"),
        Some(&token),
    )
}

fn assert_shot_whole(bytes: &[u8], status: u16, reply: &serde_json::Value) {
    use base64::Engine as _;
    assert_eq!(status, 200, "{}", code(reply));
    assert_eq!(reply["body"]["media"], "image/png");
    assert!(
        reply["body"]["truncated"].is_null(),
        "{}",
        reply["body"]["truncated"]
    );
    let data = reply["body"]["data"].as_str().unwrap();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    assert!(decoded == bytes, "decoded {} bytes", decoded.len());
}

#[test]
fn an_evidence_image_of_a_realistic_size_reaches_a_device_whole() {
    let bytes = shot_bytes(200 * 1024);
    let (status, reply) = shot_read(&bytes, "shot-realistic");
    assert_shot_whole(&bytes, status, &reply);
}

#[test]
fn an_evidence_image_at_the_limit_is_served_and_one_byte_over_is_refused() {
    let bytes = shot_bytes(700 * 1024);
    let (status, reply) = shot_read(&bytes, "shot-at-limit");
    assert_shot_whole(&bytes, status, &reply);

    let bytes = shot_bytes(700 * 1024 + 1);
    let (status, reply) = shot_read(&bytes, "shot-over-limit");
    assert_eq!((status, code(&reply)), (413, "too_large"), "{reply}");
}

/// `shot_read` with `large=1`, as a paired Mac's side pane asks.
fn large_shot_read(port: &mut Port) -> (u16, serde_json::Value) {
    let token = pair(port, "ABCD2345", Scope::Read, "Laptop");
    let shot = file_key_named(port, &token, "shot.png");
    get(
        port,
        &format!("/api/v1/dispatch/tickets/t1/files/{shot}?large=1"),
        Some(&token),
    )
}

#[test]
fn a_large_image_is_served_whole_only_to_a_reader_that_asks_for_it() {
    let bytes = shot_bytes(12 * 1024 * 1024);
    let mut port = port_with_a_shot_of(&bytes, "shot-large");
    let (status, reply) = large_shot_read(&mut port);
    assert_shot_whole(&bytes, status, &reply);

    // Over the larger cap; a sparse file, so nothing that size is written.
    let mut port = port_with_a_shot_of(b"\x89PNG", "shot-huge");
    std::fs::File::options()
        .write(true)
        .open("/tmp/switchboard-remote-tests/shot-huge.png")
        .unwrap()
        .set_len(32 * 1024 * 1024 + 1)
        .unwrap();
    let (status, reply) = large_shot_read(&mut port);
    assert_eq!((status, code(&reply)), (413, "too_large"), "{reply}");
}

#[test]
fn an_image_swapped_for_a_link_is_not_followed() {
    let mut port = port_with_a_shot_of(b"\x89PNG", "shot-link");
    let path = "/tmp/switchboard-remote-tests/shot-link.png";
    std::fs::remove_file(path).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", path).unwrap();
    let (status, reply) = large_shot_read(&mut port);
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Headset");
    let shot = file_key_named(&mut port, &token, "shot.png");
    let read = format!("/api/v1/dispatch/tickets/t1/files/{shot}");
    let (status, reply) = get(&mut port, &read, Some(&token));
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
    std::fs::remove_file(path).unwrap();
}

// --- the agent routes: brief, owner channel, runs, new projects

/// A port whose Dispatch answers `tickets_status` and a brief of
/// Orchard naming a secret, with the fake's shared owner-channel
/// messages and calls.
struct AgentPort {
    port: Port,
    asks: Arc<std::sync::Mutex<Vec<dispatch_control::AskView>>>,
    calls: Arc<std::sync::Mutex<Vec<dispatch_control::Body>>>,
}

fn agent_port() -> AgentPort {
    let dispatch = FakeDispatch {
        status: Some(tickets_status()),
        briefs: [(
            "Orchard".to_owned(),
            dispatch_control::BriefView {
                project: "Orchard".into(),
                supervisor: "supervisor: session sup-session-id, 2m00s old".into(),
                handoff: Some("deploy key tok-5e3cr3t is in the vault".into()),
                supervisor_session: Some("sup-session-id".into()),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
        ..FakeDispatch::default()
    };
    let (asks, calls) = (Arc::clone(&dispatch.asks), Arc::clone(&dispatch.calls));
    let mut port = port_built(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        dispatch,
    );
    port.app
        .dispatch(AppAction::DispatchStatus(Some(tickets_status())));
    AgentPort { port, asks, calls }
}

/// Open a window of `scope`, for an agent or not, and pair as `name`
/// with `extra` fields in the body: the token.
fn pair_as(
    port: &mut Port,
    scope: Scope,
    agent: bool,
    name: &str,
    extra: &serde_json::Value,
) -> String {
    port.app.dispatch(AppAction::OpenPairing {
        code: "ABCD2345".into(),
        scope,
        agent,
    });
    let spki = port.remote.state().identity.clone().unwrap().spki_sha256;
    let mut body = serde_json::json!({
        "code": "ABCD2345", "device_name": name, "spki_sha256": spki,
    });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    let (status, reply) = call(port, "POST", "/api/v1/pair", None, &body.to_string());
    assert_eq!(status, 200, "{reply}");
    reply["body"]["token"].as_str().unwrap().to_owned()
}

/// A project secret `API_TOKEN` = `tok-5e3cr3t` on `project`.
fn project_secret(port: &mut Port, project: &str) {
    let pid = switchboard::core::ProjectId(uuid::Uuid::parse_str(project).unwrap());
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "tok-5e3cr3t".into(),
    );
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
}

#[test]
fn info_names_the_owner_channel_and_me_says_whether_the_device_is_an_agent() {
    let AgentPort { mut port, .. } = agent_port();
    let (_, info) = get(&mut port, "/api/v1/info", None);
    let caps = info["body"]["capabilities"].as_array().unwrap();
    assert!(caps.iter().any(|c| c == "owner_channel"), "{info}");
    assert!(caps.iter().any(|c| c == "ask_receipt"), "{info}");
    let token = pair_as(
        &mut port,
        Scope::Control,
        true,
        "laptop",
        &serde_json::json!({}),
    );
    let (status, me) = get(&mut port, "/api/v1/me", Some(&token));
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["body"]["agent"], true);
}

#[test]
fn a_brief_is_read_masked_with_the_projects_secrets() {
    let AgentPort { mut port, .. } = agent_port();
    let (_, project, _) = seed(&mut port, "");
    project_secret(&mut port, &project);
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let (status, reply) = get(
        &mut port,
        "/api/v1/dispatch/projects/Orchard/brief",
        Some(&token),
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["body"]["brief"]["handoff"],
        "deploy key <API_TOKEN> is in the vault"
    );
    // The app adds the supervisor's standing; it knows no such session.
    assert_eq!(
        reply["body"]["brief"]["supervisor"],
        "supervisor: session sup-session-id, 2m00s old; not running"
    );
    assert!(!reply.to_string().contains("tok-5e3cr3t"), "{reply}");
    let (status, reply) = get(
        &mut port,
        "/api/v1/dispatch/projects/Grove/brief",
        Some(&token),
    );
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
}

#[test]
fn only_a_control_device_the_owner_paired_as_an_agent_messages_a_supervisor() {
    let AgentPort { mut port, asks, .. } = agent_port();
    let ask = "/api/v1/dispatch/projects/Orchard/supervisor/ask";
    let body = r#"{"op":"a-1","text":"Where does t1 stand?"}"#;
    // A device that claims to be an agent when it pairs is not one.
    let claimed = pair_as(
        &mut port,
        Scope::Control,
        false,
        "Vision Pro",
        &serde_json::json!({ "client": "mcp", "agent": true }),
    );
    assert!(!port.app.core().devices()[0].agent, "the claim is ignored");
    let (status, reply) = call(&mut port, "POST", ask, Some(&claimed), body);
    assert_eq!((status, code(&reply)), (403, "agent_only"), "{reply}");
    let read = pair_as(
        &mut port,
        Scope::Read,
        true,
        "reader",
        &serde_json::json!({}),
    );
    let (status, reply) = call(&mut port, "POST", ask, Some(&read), body);
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    assert!(asks.lock().unwrap().is_empty(), "nothing reached Dispatch");

    let agent = pair_as(
        &mut port,
        Scope::Control,
        true,
        "laptop",
        &serde_json::json!({}),
    );
    let t = Some(agent.as_str());
    let grove = "/api/v1/dispatch/projects/Grove/supervisor/ask";
    let (status, reply) = call(&mut port, "POST", grove, t, body);
    assert_eq!((status, code(&reply)), (409, "no_supervisor"), "{reply}");
    let (status, reply) = call(&mut port, "POST", ask, t, body);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["state"], "queued");
    assert_eq!(
        reply["body"]["ask"]["by"], "mcp:laptop",
        "the device's own name"
    );
    let id = reply["body"]["id"].as_str().unwrap().to_owned();
    // A repeat of the op is answered with the message it made.
    let (status, again) = call(&mut port, "POST", ask, t, body);
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["body"]["id"], id.as_str());
    assert_eq!(asks.lock().unwrap().len(), 1, "asked once");
    port.app.dispatch(AppAction::DispatchStatus(None));
    let other = r#"{"op":"a-2","text":"And t2?"}"#;
    let (status, reply) = call(&mut port, "POST", ask, t, other);
    assert_eq!((status, code(&reply)), (503, "dispatch_off"), "{reply}");
}

#[test]
fn an_ask_reads_queued_then_delivered_then_answered_with_the_reply_masked() {
    let AgentPort { mut port, asks, .. } = agent_port();
    let (_, project, session) = seed(&mut port, "");
    project_secret(&mut port, &project);
    launched(&mut port, &session);
    let agent = pair_as(
        &mut port,
        Scope::Control,
        true,
        "laptop",
        &serde_json::json!({}),
    );
    let t = Some(agent.as_str());
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/projects/Orchard/supervisor/ask",
        t,
        r#"{"op":"a-1","text":"Where does t1 stand?"}"#,
    );
    assert_eq!(status, 200, "{reply}");
    let id = reply["body"]["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/dispatch/projects/Orchard/supervisor/ask/{id}");
    let (status, reply) = get(&mut port, &path, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["state"], "queued");

    // Typed into the pane; the transcript has the turn, still running.
    {
        let mut asks = asks.lock().unwrap();
        asks[0].state = "delivered".into();
        asks[0].session = Some(session.clone());
    }
    let turn = |end: bool| Turn {
        n: 2,
        user: format!(
            "Owner message {id} (from mcp:laptop):\nAn orchestrating session, not the owner, \
             asks; answer in your next response.\nWhere does t1 stand?"
        ),
        final_text: if end {
            "t1 waits on tok-5e3cr3t".into()
        } else {
            String::new()
        },
        end: end.then(SystemTime::now),
        ..Turn::default()
    };
    let mut c = conversation(1);
    c.turns.push(turn(false));
    port.transcripts.set(Some(c.clone()));
    let (status, reply) = get(&mut port, &path, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["state"], "delivered");
    assert_eq!(reply["body"]["reply"], serde_json::Value::Null);

    c.turns[1] = turn(true);
    port.transcripts.set(Some(c));
    let (status, reply) = get(&mut port, &path, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["state"], "answered");
    assert_eq!(reply["body"]["reply"], "t1 waits on <API_TOKEN>");
    assert!(!reply.to_string().contains("tok-5e3cr3t"), "{reply}");
}

/// A message's receipt says why it waits from the supervisor's
/// standing in the app's own core: not running, busy, then idle.
#[test]
fn a_queued_asks_receipt_says_the_supervisors_standing_and_why_it_waits() {
    let AgentPort { mut port, asks, .. } = agent_port();
    let (_, _, session) = seed(&mut port, "");
    let agent = pair_as(
        &mut port,
        Scope::Control,
        true,
        "laptop",
        &serde_json::json!({}),
    );
    let t = Some(agent.as_str());
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/projects/Orchard/supervisor/ask",
        t,
        r#"{"op":"a-1","text":"Status?"}"#,
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["ask"]["supervisor"], "not running", "{reply}");
    assert_eq!(
        reply["body"]["ask"]["reason"],
        dispatch_control::queued_reason(false, None)
    );
    let id = reply["body"]["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/dispatch/projects/Orchard/supervisor/ask/{id}");
    asks.lock().unwrap()[0].to = Some(session.clone());
    running(&mut port, &session, "\u{276f} ");
    let rid = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    hook(&mut port, rid, EventKind::PromptSubmitted);
    let (_, reply) = get(&mut port, &path, t);
    assert_eq!(
        reply["body"]["ask"]["supervisor"], "running, busy",
        "{reply}"
    );
    assert_eq!(reply["body"]["ask"]["reason"], "supervisor busy");
    hook(&mut port, rid, stopped());
    let (_, reply) = get(&mut port, &path, t);
    assert_eq!(
        reply["body"]["ask"]["supervisor"], "running, idle",
        "{reply}"
    );
    assert_eq!(
        reply["body"]["ask"]["reason"],
        "supervisor idle; typed on the runner's next pass"
    );
    // A typed one carries Dispatch's own reason, not a queued one.
    {
        let mut asks = asks.lock().unwrap();
        asks[0].state = "typed".into();
        asks[0].reason = None;
    }
    let (_, reply) = get(&mut port, &path, t);
    assert_eq!(reply["body"]["state"], "typed", "{reply}");
    assert_eq!(reply["body"]["ask"]["reason"], serde_json::Value::Null);
}

/// A message is read and withdrawn only by the device that sent it,
/// withdrawn only while queued, and withdrawing is the ask's scope.
#[test]
fn only_the_sending_agent_reads_or_withdraws_its_message_and_only_while_queued() {
    let AgentPort { mut port, asks, .. } = agent_port();
    let ask = "/api/v1/dispatch/projects/Orchard/supervisor/ask";
    let laptop = pair_as(
        &mut port,
        Scope::Control,
        true,
        "laptop",
        &serde_json::json!({}),
    );
    let desk = pair_as(
        &mut port,
        Scope::Control,
        true,
        "desk",
        &serde_json::json!({}),
    );
    let headset = pair_as(
        &mut port,
        Scope::Control,
        false,
        "Vision Pro",
        &serde_json::json!({}),
    );
    let reader = pair_as(
        &mut port,
        Scope::Read,
        true,
        "reader",
        &serde_json::json!({}),
    );
    let send = |port: &mut Port, op: &str| {
        let (status, reply) = call(
            port,
            "POST",
            ask,
            Some(&laptop),
            &format!(r#"{{"op":"{op}","text":"Status?"}}"#),
        );
        assert_eq!(status, 200, "{reply}");
        reply["body"]["id"].as_str().unwrap().to_owned()
    };
    let first = send(&mut port, "a-1");
    let second = send(&mut port, "a-2");
    let status_of = |id: &str| format!("{ask}/{id}");
    let withdraw = |id: &str| format!("{ask}/{id}/withdraw");

    let (status, reply) = get(&mut port, &status_of(&first), Some(&desk));
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
    let unknown = get(&mut port, &status_of("ask-000000000000"), Some(&desk));
    assert_eq!(code(&unknown.1), code(&reply), "the same as an unknown id");

    let (status, reply) = call(&mut port, "POST", &withdraw(&first), Some(&reader), "{}");
    assert_eq!((status, code(&reply)), (403, "scope"), "{reply}");
    let (status, reply) = call(&mut port, "POST", &withdraw(&first), Some(&headset), "{}");
    assert_eq!((status, code(&reply)), (403, "agent_only"), "{reply}");
    let (status, reply) = call(&mut port, "POST", &withdraw(&first), Some(&desk), "{}");
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");

    let (status, reply) = call(&mut port, "POST", &withdraw(&first), Some(&laptop), "{}");
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["state"], "withdrawn");
    let (status, reply) = call(&mut port, "POST", &withdraw(&first), Some(&laptop), "{}");
    assert_eq!(
        (status, &reply["body"]["state"]),
        (200, &serde_json::json!("withdrawn"))
    );

    asks.lock().unwrap()[1].state = "typed".into();
    let (status, reply) = call(&mut port, "POST", &withdraw(&second), Some(&laptop), "{}");
    assert_eq!((status, code(&reply)), (409, "not_queued"), "{reply}");
}

/// After a `/clear` the record reads a new conversation; a message
/// typed into the old one is answered from it, whole past the string
/// cap, without moving anything kept for the current one.
#[test]
fn an_ask_typed_before_a_clear_is_answered_from_that_conversation_whole() {
    let AgentPort { mut port, asks, .. } = agent_port();
    let (_, project, session) = seed(&mut port, "");
    project_secret(&mut port, &project);
    let rid = launched(&mut port, &session);
    let agent = pair_as(
        &mut port,
        Scope::Control,
        true,
        "laptop",
        &serde_json::json!({}),
    );
    let t = Some(agent.as_str());
    let (_, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/projects/Orchard/supervisor/ask",
        t,
        r#"{"op":"a-1","text":"Where does t1 stand?"}"#,
    );
    let id = reply["body"]["id"].as_str().unwrap().to_owned();
    // The conversation it went to, then a `/clear` into a new one.
    let (old, new) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let dir = PathBuf::from("/tmp/sb-past");
    for (sid, at) in [(old, 1), (new, 2)] {
        port.app.dispatch(AppAction::Events(vec![SessionEvent {
            source: Some(if at == 1 { "startup" } else { "clear" }.into()),
            at: SystemTime::now() + Duration::from_millis(at),
            seq: 0,
            record_id: Some(rid),
            provider_session_id: Some(sid.to_string()),
            cwd: None,
            transcript_path: Some(dir.join(format!("{sid}.jsonl"))),
            kind: EventKind::SessionStart,
        }]));
    }
    let resume = port
        .app
        .core()
        .session(rid)
        .unwrap()
        .resume
        .clone()
        .unwrap();
    assert_eq!(resume.provider_id(), new.to_string(), "the record moved on");
    let long = format!("{} and tok-5e3cr3t", "t1 is fine. ".repeat(500));
    let mut past = conversation(1);
    past.turns.push(Turn {
        n: 2,
        user: format!(
            "\n\n<pasted_content id=\"p1\">\nOwner message {id} (from mcp:laptop):\nWhere \
             does t1 stand?\n</pasted_content id=\"p1\">\n"
        ),
        final_text: long.clone(),
        end: Some(SystemTime::now()),
        ..Turn::default()
    });
    port.transcripts
        .set_at(dir.join(format!("{old}.jsonl")), past);
    port.transcripts.set(Some(conversation(3)));
    {
        let mut asks = asks.lock().unwrap();
        asks[0].state = "delivered".into();
        asks[0].session = Some(session.clone());
        asks[0].resume = Some(old.to_string());
    }
    let last = format!("/api/v1/sessions/{session}/last-response");
    let (_, before) = get(&mut port, &last, t);
    let revision = before["revision"].as_u64().unwrap();
    let s = subscribe(&mut port, &agent);
    let path = format!("/api/v1/dispatch/projects/Orchard/supervisor/ask/{id}");
    let (status, reply) = get(&mut port, &path, t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["state"], "answered", "{reply}");
    let text = reply["body"]["reply"].as_str().unwrap();
    assert!(
        text.len() > 4096,
        "whole past the string cap: {}",
        text.len()
    );
    assert!(text.ends_with("and <API_TOKEN>"), "masked");
    assert_eq!(
        reply["body"]["truncated"], false,
        "{}",
        reply["body"]["truncated"]
    );
    let seen = resources(&events(&mut port, &s));
    assert!(
        !seen.iter().any(|(t, _, _)| t == "changed"),
        "the read moved nothing: {seen:?}"
    );
    let (_, after) = get(&mut port, &last, t);
    assert_eq!(after["revision"].as_u64(), Some(revision));
    assert_eq!(after["body"]["text"], before["body"]["text"]);
}

#[test]
fn an_agents_decision_and_park_reach_dispatch_with_its_name() {
    let AgentPort {
        mut port, calls, ..
    } = agent_port();
    let agent = pair_as(
        &mut port,
        Scope::Control,
        true,
        "laptop",
        &serde_json::json!({}),
    );
    let t = Some(agent.as_str());
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/tickets/t1/decide",
        t,
        r#"{"decision":"d1","answer":"frontend","by":"supervisor"}"#,
    );
    assert_eq!(status, 200, "{reply}");
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/tickets/t1/park",
        t,
        r#"{"reason":"waits on a release"}"#,
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["ticket"]["state"], "parking");
    let (status, reply) = get(&mut port, "/api/v1/dispatch/tickets/t1/report", t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["report"]["id"], "t1");
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/dispatch/tickets/t3/park",
        t,
        "{}",
    );
    assert_eq!((status, code(&reply)), (409, "not_active"), "{reply}");
    let calls = calls.lock().unwrap();
    assert!(
        calls.iter().any(|c| matches!(c,
            dispatch_control::Body::Decide { ticket, by: Some(by), .. }
                if ticket == "t1" && by == "mcp:laptop")),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| matches!(c,
            dispatch_control::Body::Park { ticket, reason: Some(r), by: Some(by) }
                if ticket == "t1" && r == "waits on a release" && by == "mcp:laptop")),
        "{calls:?}"
    );
}

#[test]
fn a_run_starts_only_an_approved_command_that_is_not_running() {
    let mut port = port();
    let (_, project, agent_session) = seed(&mut port, "");
    project_secret(&mut port, &project);
    let token = pair(&mut port, "ABCD2345", Scope::Control, "laptop");
    let t = Some(token.as_str());
    let run = |s: &str| format!("/api/v1/sessions/{s}/run");
    let (status, reply) = call(
        &mut port,
        "POST",
        &run(&agent_session),
        t,
        r#"{"op":"r-0"}"#,
    );
    assert_eq!((status, code(&reply)), (409, "not_a_command"), "{reply}");
    let live = running_command(&mut port, &project, "building\n");
    let (status, reply) = call(
        &mut port,
        "POST",
        &run(&live.0.to_string()),
        t,
        r#"{"op":"r-1"}"#,
    );
    assert_eq!((status, code(&reply)), (409, "running"), "{reply}");

    // A project file's entry is listed, not run, until approved.
    let pid = switchboard::core::ProjectId(uuid::Uuid::parse_str(&project).unwrap());
    port.app.dispatch(AppAction::ProjectConfigRead {
        project: pid,
        result: Ok(Some(switchboard::ports::project_config::ProjectConfig {
            entries: vec![switchboard::ports::project_config::DefinedEntry {
                name: "lint".into(),
                kind: switchboard::core::SessionKind::Command,
                command: "make lint".into(),
                cwd: None,
                env: Vec::new(),
                autostart: false,
                outputs: Vec::new(),
            }],
            warnings: vec![],
            shell: "/bin/sh".into(),
            show: vec![],
        })),
    });
    let lint = port
        .app
        .core()
        .workspace(pid)
        .unwrap()
        .sessions
        .iter()
        .find(|s| s.name == "lint")
        .unwrap()
        .id;
    let (status, reply) = call(
        &mut port,
        "POST",
        &run(&lint.0.to_string()),
        t,
        r#"{"op":"r-2"}"#,
    );
    assert_eq!((status, code(&reply)), (409, "not_approved"), "{reply}");

    let (session, id) = command_with_run(&mut port, &project, "first\n");
    exited(&mut port, id, 0);
    port.app.poll_now();
    let (status, reply) = call(&mut port, "POST", &run(&session), t, r#"{"op":"r-3"}"#);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["body"]["run"], 2);
    write_last_log(&port, id, "API_TOKEN=tok-5e3cr3t\nok\n");
    exited(&mut port, id, 0);
    port.app.poll_now();
    let (_, runs) = get(&mut port, &format!("/api/v1/sessions/{session}/runs"), t);
    let listed = runs["body"]["runs"].as_array().unwrap();
    assert_eq!(listed.len(), 2, "{runs}");
    assert_eq!(listed[1]["exit"], 0);
    let (status, out) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/runs/2/output"),
        t,
    );
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["body"]["text"], "API_TOKEN=<API_TOKEN>\nok");
    // The same op again is answered from the log, and starts nothing.
    let (status, again) = call(&mut port, "POST", &run(&session), t, r#"{"op":"r-3"}"#);
    assert_eq!(status, 200, "{again}");
    assert_eq!(port.app.core().session(id).unwrap().runs.len(), 2);
}

#[test]
fn a_device_adds_a_project_only_below_a_folder_of_the_home_directory() {
    let mut port = port();
    let (space, _, _) = seed(&mut port, "");
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    for dir in ["code_repos/x", "Documents", ".config/x"] {
        std::fs::create_dir_all(h.join(dir)).unwrap();
    }
    std::os::unix::fs::symlink("/tmp", h.join("code_repos/out")).unwrap();
    port.app.set_remote_home(Some(h.to_path_buf()));
    let token = pair(&mut port, "ABCD2345", Scope::Control, "laptop");
    let t = Some(token.as_str());
    let add = |op: &str, root: &std::path::Path| {
        serde_json::json!({ "op": op, "name": "x", "root": root, "space": space }).to_string()
    };
    for (n, root) in [
        PathBuf::from("/"),
        h.to_path_buf(),
        h.join("Documents"),
        h.join(".config/x"),
        h.join("code_repos/out"),
        h.join("code_repos/missing"),
    ]
    .iter()
    .enumerate()
    {
        let (status, reply) = call(
            &mut port,
            "POST",
            "/api/v1/projects",
            t,
            &add(&format!("p-{n}"), root),
        );
        assert_eq!(
            (status, code(&reply)),
            (400, "bad_root"),
            "{}: {reply}",
            root.display()
        );
    }
    let (status, reply) = call(
        &mut port,
        "POST",
        "/api/v1/projects",
        t,
        &add("p-ok", &h.join("code_repos/x")),
    );
    assert_eq!(status, 200, "{reply}");
    let root = h.join("code_repos/x").canonicalize().unwrap();
    assert!(
        port.app
            .core()
            .workspaces()
            .iter()
            .any(|w| w.project.root == root),
        "the project was made at the canonical root"
    );
}

/// A file a session wrote or named under another project's root is
/// listed and linked with that project's id, a search over every
/// project finds it by name, and the file route of its own project
/// reads it; a query that is missing or badly escaped is refused.
#[test]
fn a_file_in_another_project_is_listed_linked_found_and_read_there() {
    // Not the system's temporary directory: on Linux that is under
    // `/tmp`, the root of the project `seed` makes, and a file under a
    // session's own root is its own project's.
    let other_root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let decisions = other_root.path().join("zq-decisions.md");
    std::fs::write(&decisions, "# Open decisions\n").unwrap();
    let mut port = port_working(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        FakeDispatch::default(),
        Arc::new(edited_working()),
    );
    let (space, _, session) = seed(&mut port, "");
    let reply = control(
        &mut port,
        Request::new(
            "pj2",
            Body::ProjectAdd {
                space,
                name: "#2".into(),
                root: other_root.path().to_path_buf(),
            },
        ),
    );
    let other = made_id(&reply, RecordKind::Project);
    port.transcripts.set(Some(Conversation {
        turns: vec![Turn {
            n: 1,
            activity: vec![
                writes("Write", "/tmp/src/a.rs", false),
                writes("Edit", &decisions.to_string_lossy(), false),
            ],
            final_text: format!("Updated {}.", decisions.display()),
            ..Turn::default()
        }],
        ..Conversation::default()
    }));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let t = Some(token.as_str());
    launched(&mut port, &session);

    let (status, files) = get(&mut port, &format!("/api/v1/sessions/{session}/files"), t);
    assert_eq!(status, 200, "{files}");
    let listed: Vec<(&str, Option<&str>)> = files["body"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap(), f["project"].as_str()))
        .collect();
    assert_eq!(
        listed,
        vec![
            ("zq-decisions.md", Some(other.as_str())),
            ("src/a.rs", None)
        ]
    );

    let (status, last) = get(
        &mut port,
        &format!("/api/v1/sessions/{session}/last-response"),
        t,
    );
    assert_eq!(status, 200, "{last}");
    let link = &last["body"]["links"][0];
    assert_eq!(link["path"], "zq-decisions.md", "{last}");
    assert_eq!(link["project"], other.as_str());

    let (status, found) = get(&mut port, "/api/v1/files/find?q=zq-dec%69sions", t);
    assert_eq!(status, 200, "{found}");
    let hits = found["body"]["hits"].as_array().unwrap();
    assert!(
        hits.iter()
            .any(|h| h["project"] == other.as_str() && h["path"] == "zq-decisions.md"),
        "{found}"
    );

    let (status, file) = get(
        &mut port,
        &format!("/api/v1/projects/{other}/files/zq-decisions.md"),
        t,
    );
    assert_eq!(status, 200, "{file}");
    assert_eq!(file["body"]["text"], "# Open decisions\n");

    for bad in [
        "/api/v1/files/find",
        "/api/v1/files/find?q=",
        "/api/v1/files/find?q=%zz",
    ] {
        let (status, refused) = get(&mut port, bad, t);
        assert_eq!(status, 400, "{bad}: {refused}");
    }
    let (status, _) = get(&mut port, "/api/v1/files/find?q=zq", None);
    assert_eq!(status, 401);
}

/// A standing agent's items over the port (`/standing/{name}/items`):
/// every text field the agent wrote has its project's secret values
/// named, a store that cannot resolve them refuses, a new item and a
/// changed secret each move the revision, a name with no record is
/// `not_found`, and a set's wire `pins` leave the items card out.
#[test]
#[allow(clippy::too_many_lines)] // one life, read through in order
fn a_standing_agents_items_are_read_masked_and_versioned() {
    use switchboard_control::{ItemCall, ItemOptionView};
    const SECRET: &str = "tok-5e3cr3t";
    let mut port = port();
    let reply = control(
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
    let token = port
        .host
        .state()
        .spawned
        .last()
        .and_then(|s| {
            s.env
                .iter()
                .find(|(k, _)| k == "SWITCHBOARD_RECORD_TOKEN")
                .map(|(_, v)| v.clone())
        })
        .expect("the pane's token");
    let pid = port
        .app
        .core()
        .workspaces()
        .iter()
        .find(|w| w.project.name == "Standing agents")
        .map(|w| w.project.id)
        .expect("the standing project");
    let env = |port: &mut Port| {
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
    };
    env(&mut port);
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        SECRET.into(),
    );
    let item = |n: &str, call: ItemCall| {
        Request::new(
            n,
            Body::SessionItem {
                session: session.clone(),
                token: token.clone(),
                call,
            },
        )
    };
    let reply = control(
        &mut port,
        item(
            "i1",
            ItemCall::Open {
                parent: None,
                title: "Rotate the key?".into(),
                body: format!("the key is {SECRET} today"),
                options: vec![ItemOptionView {
                    word: "rotate".into(),
                    consequence: format!("replaces {SECRET}"),
                    recommended: true,
                }],
                todo: false,
                links: vec![],
                detail: String::new(),
            },
        ),
    );
    assert_eq!(reply, Reply::Text { text: "D1".into() });
    let reply = control(
        &mut port,
        item(
            "i2",
            ItemCall::Note {
                key: "D1".into(),
                text: format!("seen {SECRET} in the log"),
            },
        ),
    );
    assert!(matches!(reply, Reply::Text { .. }), "{reply:?}");

    let token_read = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
    let t = Some(token_read.as_str());
    let (status, reply) = get(&mut port, "/api/v1/standing/OPS/items", t);
    assert_eq!(status, 200, "{reply}");
    assert!(!reply.to_string().contains(SECRET), "{reply}");
    let items = &reply["body"]["items"];
    assert_eq!(items[0]["key"], "D1");
    assert_eq!(items[0]["body"], "the key is <API_TOKEN> today");
    assert_eq!(
        items[0]["options"][0]["consequence"],
        "replaces <API_TOKEN>"
    );
    assert_eq!(
        items[0]["history"][1]["text"],
        "seen <API_TOKEN> in the log"
    );
    let first = reply["revision"].as_u64().unwrap();
    let (_, again) = get(&mut port, "/api/v1/standing/ops/items", t);
    assert_eq!(
        again["revision"], first,
        "unchanged items keep their revision"
    );

    // A new item moves the revision.
    let reply = control(
        &mut port,
        item(
            "i3",
            ItemCall::Open {
                parent: None,
                title: "Renew the domain".into(),
                body: String::new(),
                options: vec![],
                todo: true,
                links: vec![],
                detail: String::new(),
            },
        ),
    );
    assert_eq!(reply, Reply::Text { text: "D2".into() });
    let (_, reply) = get(&mut port, "/api/v1/standing/ops/items", t);
    let second = reply["revision"].as_u64().unwrap();
    assert!(second > first, "{first} then {second}");

    // A changed secret moves it too, and the new value is masked.
    port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account("API_TOKEN"),
        "the key is".into(),
    );
    env(&mut port);
    let (_, reply) = get(&mut port, "/api/v1/standing/ops/items", t);
    assert!(reply["revision"].as_u64().unwrap() > second, "{reply}");
    assert_eq!(
        reply["body"]["items"][0]["body"],
        format!("<API_TOKEN> {SECRET} today")
    );

    // No such agent.
    let (status, reply) = get(&mut port, "/api/v1/standing/nobody/items", t);
    assert_eq!((status, code(&reply)), (404, "not_found"), "{reply}");
    let (status, reply) = get(&mut port, "/api/v1/standing/..%2Fx/items", t);
    assert_eq!(status, 404, "{reply}");

    // A set's pins leave the items card out.
    let id = RecordId(uuid::Uuid::parse_str(&session).unwrap());
    port.app.dispatch(AppAction::NewWorkingSet {
        name: Some("Desk".into()),
        clone_of: None,
        with: Some(switchboard::core::PinTarget::Session(id)),
        columns: 24,
    });
    let set = port
        .app
        .core()
        .working_sets()
        .iter()
        .find(|s| s.name == "Desk")
        .map(|s| s.id)
        .expect("the set");
    port.app.dispatch(AppAction::AddToWorkingSet {
        set,
        target: switchboard::core::PinTarget::StandingItems("ops".into()),
        columns: 24,
    });
    assert_eq!(port.app.core().working_set(set).unwrap().items.len(), 2);
    let (status, reply) = get(&mut port, &format!("/api/v1/sets/{}", set.0), t);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["body"]["sets"][0]["items"].as_array().map(Vec::len),
        Some(1),
        "{reply}"
    );

    // A store that cannot resolve the secrets refuses.
    port.secrets.set_failing(true);
    env(&mut port);
    let (status, reply) = get(&mut port, "/api/v1/standing/ops/items", t);
    assert_eq!((status, code(&reply)), (503, "policy"), "{reply}");
}

/// A standing agent `ops` on a port of its own, and what calls in its
/// session's name need.
struct Ops {
    port: Port,
    session: String,
    token: String,
    /// A read device's token.
    bearer: String,
    calls: usize,
}

impl Ops {
    fn new() -> Self {
        let mut port = port();
        let reply = control(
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
        let token = port
            .host
            .state()
            .spawned
            .last()
            .and_then(|s| {
                s.env
                    .iter()
                    .find(|(k, _)| k == "SWITCHBOARD_RECORD_TOKEN")
                    .map(|(_, v)| v.clone())
            })
            .expect("the pane's token");
        let bearer = pair(&mut port, "ABCD2345", Scope::Read, "Pad");
        Self {
            port,
            session,
            token,
            bearer,
            calls: 0,
        }
    }

    /// One `session.item` call; the first line of its reply.
    fn item(&mut self, call: switchboard_control::ItemCall) -> String {
        self.calls += 1;
        let request = Request::new(
            format!("i{}", self.calls),
            Body::SessionItem {
                session: self.session.clone(),
                token: self.token.clone(),
                call,
            },
        );
        match control(&mut self.port, request) {
            Reply::Text { text } => text.lines().next().unwrap_or_default().to_owned(),
            other => panic!("{other:?}"),
        }
    }

    /// An open to-do with `detail`; its key.
    fn open(&mut self, title: &str, body: &str, detail: &str) -> String {
        self.item(switchboard_control::ItemCall::Open {
            parent: None,
            title: title.into(),
            body: body.into(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: detail.into(),
        })
    }

    fn done(&mut self, key: &str) {
        self.item(switchboard_control::ItemCall::Done {
            key: key.into(),
            note: None,
        });
    }

    /// The items as the Mac holds them, in full.
    fn whole(&self) -> Vec<switchboard_control::ItemView> {
        self.port
            .app
            .core()
            .item_views("ops", std::time::SystemTime::now())
            .unwrap()
    }

    fn read(&mut self) -> (u16, serde_json::Value) {
        let bearer = self.bearer.clone();
        get(
            &mut self.port,
            "/api/v1/standing/ops/items",
            Some(bearer.as_str()),
        )
    }

    /// The read, checked to be answered within the cap; the body and its
    /// items.
    fn read_fitted(&mut self) -> (serde_json::Value, Vec<switchboard_control::ItemView>) {
        let (status, reply) = self.read();
        assert_eq!(status, 200, "{}", reply["error"]);
        assert!(reply.to_string().len() <= 1 << 20);
        let items = serde_json::from_value(reply["body"]["items"].clone()).unwrap();
        (reply["body"].clone(), items)
    }
}

/// A store within the budget reads whole, with nothing added.
#[test]
fn a_small_items_store_reads_as_it_is() {
    let mut ops = Ops::new();
    let key = ops.open("Old", "b", "d");
    ops.done(&key);
    ops.open("New", "b", "d");
    let (body, _) = ops.read_fitted();
    assert_eq!(body["items"], serde_json::to_value(ops.whole()).unwrap());
    let mut fields: Vec<&String> = body.as_object().unwrap().keys().collect();
    fields.sort();
    assert_eq!(fields, ["agent", "items", "version"]);
}

/// A store past the reply cap still reads: closed items are left out and
/// counted, every open one is whole, and the control socket gives all.
#[test]
fn an_items_store_past_the_cap_reads_with_closed_items_left_out() {
    let mut ops = Ops::new();
    let detail = "d".repeat(16_000);
    for n in 0..70 {
        let key = ops.open(&format!("item {n}"), "b", &detail);
        if n % 10 != 0 {
            ops.done(&key);
        }
    }
    let whole = ops.whole();
    assert!(serde_json::to_vec(&whole).unwrap().len() > 1 << 20);
    let (body, items) = ops.read_fitted();
    let open = |of: &[switchboard_control::ItemView]| -> Vec<_> {
        of.iter()
            .filter(|i| i.closed_ms.is_none())
            .cloned()
            .collect()
    };
    assert_eq!(open(&items).len(), 7);
    assert_eq!(open(&items), open(&whole));
    let left_out = body["closed_left_out"].as_u64().unwrap();
    assert!(left_out > 0);
    assert_eq!(items.len() as u64 + left_out, whole.len() as u64);

    let reply = control(
        &mut ops.port,
        Request::new("all", Body::StandingItems { name: "ops".into() }),
    );
    let Reply::StandingItems { items } = reply else {
        panic!("not the items");
    };
    assert_eq!(items, whole);
}

/// Open items past the cap on their own are all sent, shortened and
/// marked.
#[test]
fn open_items_past_the_cap_are_shortened_and_all_sent() {
    let mut ops = Ops::new();
    let detail = "é\"".repeat(8_000);
    for n in 0..50 {
        ops.open(&format!("item {n}"), "b", &detail);
    }
    let whole = ops.whole();
    assert!(serde_json::to_vec(&whole).unwrap().len() > 1 << 20);
    let (body, items) = ops.read_fitted();
    assert!(body.get("closed_left_out").is_none());
    assert_eq!(items.len(), whole.len());
    for (sent, held) in items.iter().zip(&whole) {
        assert_eq!((&sent.key, &sent.title), (&held.key, &held.title));
        assert_eq!(sent.body, held.body);
        assert!(held.detail.starts_with(&sent.detail));
        assert!(!sent.detail.is_empty() && sent.detail_shortened > 0);
        assert!(sent.history_left_out > 0);
    }
}

/// Masking a short value under a long name can take a body within the
/// cap past it: the fit is of what is sent, and no part of the value is.
#[test]
fn items_that_masking_lengthens_past_the_cap_still_read() {
    const SECRET: &str = "zq9";
    const NAME: &str = "A_RATHER_LONG_NAME_FOR_A_SHORT_SECRET";
    let mut ops = Ops::new();
    let pid = ops
        .port
        .app
        .core()
        .workspaces()
        .iter()
        .find(|w| w.project.name == "Standing agents")
        .map(|w| w.project.id)
        .expect("the standing project");
    ops.port.app.dispatch(AppAction::SetProjectEnv(
        pid,
        switchboard::core::ProjectEnv {
            vars: vec![switchboard::core::EnvVar {
                name: NAME.into(),
                value: String::new(),
                secret: true,
            }],
            ..Default::default()
        },
    ));
    ops.port.secrets.state().insert(
        switchboard::core::SecretScope::Project(pid).account(NAME),
        SECRET.into(),
    );
    let detail = format!("{SECRET} ").repeat(4_000);
    for n in 0..10 {
        ops.open(&format!("item {n}"), "b", &detail);
    }
    let plain = serde_json::to_vec(&ops.whole()).unwrap().len();
    assert!(plain < 1 << 18, "{plain}");
    let (_, items) = ops.read_fitted();
    assert_eq!(items.len(), 10);
    assert!(items.iter().all(|i| i.detail_shortened > 0));
    let text = serde_json::to_string(&items).unwrap();
    assert!(text.contains(&format!("<{NAME}>")));
    assert!(!text.contains(SECRET));
}

// --- every file an owner is asked about, through the port

/// A ticket with a file of each gate under `dir`: the Dispatch fake
/// holds every text, the screenshot is on disk, and so are the plan
/// review's copy and its round files beside it, which the runner never
/// records.
#[allow(clippy::too_many_lines)] // one file of each gate
fn port_with_every_gate(dir: &std::path::Path) -> (Port, Vec<(String, String)>) {
    use switchboard::ports::dispatch::{
        AttemptView, ChecksView, EvidenceView, ReviewRoundView, Status, TicketView,
    };
    let mut texts: Vec<(String, String)> = Vec::new();
    let mut put = |rel: &str, text: &str| {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        texts.push((path.to_string_lossy().into_owned(), text.to_owned()));
        path
    };
    let investigate = put("investigate/1/root/notes.md", "investigation notes\n");
    let facts = put("facts/1/repo/facts.md", "facts notes\n");
    let readme = put(
        "facts/1/repo/evidence/spikes/s/README.md",
        "Question: q\nAnswer: a\n",
    );
    let script = put("facts/1/repo/evidence/spikes/s/measure.py", "print(1)\n");
    let plan = put("plan/1/repo/plan.md", "the plan\n");
    let copy = put("review/1/repo/plan.md", "the plan\n");
    put("review/1/repo/plan.feedback-1.md", "round one findings\n");
    put("review/1/repo/plan.response-1.md", "round one response\n");
    put("review/1/repo/plan.feedback-2.md", "round two findings\n");
    let implement = put("implement/1/repo/notes.md", "implement notes\n");
    let summary = put("code-review/1/repo/summary.md", "review summary\n");
    let findings = put("code-review/1/repo/r1/findings.md", "round findings\n");
    let checks = put("try/1/repo/checks.log", "+ cargo test\nok\n");
    let ready = put("ready/1/repo/notes.md", "notes after a rebase\n");
    let shot = dir.join("try/1/repo/evidence/shot.png");
    std::fs::create_dir_all(shot.parent().unwrap()).unwrap();
    std::fs::write(&shot, SHOT_BYTES).unwrap();

    let evidence = |path: &PathBuf, rel: &str| EvidenceView {
        path: path.clone(),
        rel: rel.into(),
        bytes: 9,
        modified_ms: 4,
    };
    let attempt = |stage: &str, kind: &str, artifacts: Vec<(&str, &PathBuf)>| AttemptView {
        stage: stage.into(),
        n: 1,
        kind: kind.into(),
        state: "complete".into(),
        artifacts: artifacts
            .into_iter()
            .map(|(n, p)| (n.to_owned(), p.clone()))
            .collect(),
        ..AttemptView::default()
    };
    let status = Status {
        tickets: vec![TicketView {
            id: "t1".into(),
            project: "Orchard".into(),
            kind: "manual".into(),
            title: "Every gate".into(),
            state: "active".into(),
            stages: ["investigate", "facts", "plan", "review", "implement"]
                .map(str::to_owned)
                .to_vec(),
            attempts: vec![
                attempt("investigate", "agent", vec![("notes", &investigate)]),
                AttemptView {
                    evidence: vec![
                        evidence(&readme, "spikes/s/README.md"),
                        evidence(&script, "spikes/s/measure.py"),
                    ],
                    ..attempt("facts", "agent", vec![("notes", &facts)])
                },
                attempt("plan", "agent", vec![("plan", &plan)]),
                AttemptView {
                    state: "running".into(),
                    ..attempt("review", "workflow", vec![("plan", &copy)])
                },
                attempt("implement", "agent", vec![("notes", &implement)]),
                AttemptView {
                    rounds: vec![ReviewRoundView {
                        n: 1,
                        state: "findings".into(),
                        feedback: Some(findings.clone()),
                        ..ReviewRoundView::default()
                    }],
                    ..attempt("code-review", "review", vec![("summary", &summary)])
                },
                AttemptView {
                    checks: Some(ChecksView {
                        head: "abc".into(),
                        exit: Some(1),
                        log: checks.clone(),
                        env: false,
                    }),
                    evidence: vec![evidence(&shot, "shot.png")],
                    ..attempt("try", "agent", vec![])
                },
                attempt("ready", "agent", vec![("notes", &ready)]),
            ],
            updated_ms: 30,
            ..TicketView::default()
        }],
        ..Status::default()
    };
    let dispatch = FakeDispatch {
        status: Some(status.clone()),
        artifacts: texts
            .iter()
            .map(|(p, t)| (PathBuf::from(p), t.clone()))
            .collect(),
        ..FakeDispatch::default()
    };
    let mut port = port_full(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        dispatch,
        Arc::new(FakeWorking::default()),
        Box::new(switchboard::adapters::round_files::DiskRoundFiles),
    );
    port.app.dispatch(AppAction::DispatchStatus(Some(status)));
    (port, texts)
}

/// Every file the ticket lists, as `(attempt stage, name, kind, key,
/// inline, image)`.
fn listed_files(port: &mut Port, token: &str) -> Vec<(String, String, String, String, bool, bool)> {
    let (status, reply) = get(port, "/api/v1/dispatch/tickets/t1", Some(token));
    assert_eq!(status, 200, "{reply}");
    reply["body"]["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|a| a["files"].as_array().unwrap().clone())
        .map(|f| {
            (
                f["stage"].as_str().unwrap().to_owned(),
                f["name"].as_str().unwrap().to_owned(),
                f["kind"].as_str().unwrap().to_owned(),
                f["key"].as_str().unwrap().to_owned(),
                f["inline"].as_bool().unwrap(),
                f["image"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[test]
fn plan_review_round_files_are_listed_and_read() {
    let dir = tempfile::tempdir().unwrap();
    let (mut port, _) = port_with_every_gate(dir.path());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let review: Vec<_> = listed_files(&mut port, &token)
        .into_iter()
        .filter(|f| f.0 == "review")
        .collect();
    let names: Vec<(&str, &str)> = review
        .iter()
        .map(|f| (f.1.as_str(), f.2.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            ("plan", "artifact"),
            ("round 1 findings", "findings"),
            ("round 1 response", "response"),
            ("round 2 findings", "findings"),
        ]
    );
    for (want, f) in [
        ("round one findings\n", &review[1]),
        ("round one response\n", &review[2]),
        ("round two findings\n", &review[3]),
    ] {
        let (status, reply) = get(
            &mut port,
            &format!("/api/v1/dispatch/tickets/t1/files/{}", f.3),
            Some(&token),
        );
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["body"]["text"], want);
    }
    // A round written since is listed on the next read.
    std::fs::write(
        dir.path().join("review/1/repo/plan.response-2.md"),
        "round two response\n",
    )
    .unwrap();
    let listed = listed_files(&mut port, &token);
    assert!(listed.iter().any(|f| f.1 == "round 2 response"));
}

/// Each gate's files read whole through the port.
#[test]
fn every_file_an_owner_is_asked_about_reads_through_the_port() {
    let dir = tempfile::tempdir().unwrap();
    let (mut port, texts) = port_with_every_gate(dir.path());
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let listed = listed_files(&mut port, &token);
    let script = listed
        .iter()
        .find(|f| f.1 == "spikes/s/measure.py")
        .unwrap();
    assert!(script.4, "a spike's script is text");
    let mut read = Vec::new();
    for (stage, name, _, key, inline, image) in &listed {
        assert!(*inline || *image, "{stage} {name} is not readable");
        let (status, reply) = get(
            &mut port,
            &format!("/api/v1/dispatch/tickets/t1/files/{key}"),
            Some(&token),
        );
        assert_eq!(status, 200, "{stage} {name}: {reply}");
        if *image {
            assert_eq!(reply["body"]["media"], "image/png");
        } else {
            read.push(reply["body"]["text"].as_str().unwrap().to_owned());
        }
    }
    let mut want: Vec<String> = texts.into_iter().map(|(_, t)| t).collect();
    want.sort();
    read.sort();
    assert_eq!(read, want, "every text, once");
}

thread_local! {
    /// Log lines and secret-store reads on this test's thread, in order.
    static TRAIL: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A logger that appends to this thread's `TRAIL`, so parallel tests
/// never see each other's lines.
struct TrailLogger;

impl log::Log for TrailLogger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        TRAIL.with(|t| t.borrow_mut().push(format!("{}", record.args())));
    }
    fn flush(&self) {}
}

/// A secret store that records each read in `TRAIL` and finds nothing.
struct TrailSecrets;

impl switchboard::ports::secrets::SecretStore for TrailSecrets {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        TRAIL.with(|t| t.borrow_mut().push(format!("GET {account}")));
        Ok(None)
    }
    fn set(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn delete(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn the_keychain_item_is_logged_before_the_key_is_read() {
    use switchboard::ports::secrets::KEYCHAIN_SERVICE;
    static LOGGER: TrailLogger = TrailLogger;
    // Nothing else in this binary sets a logger.
    log::set_logger(&LOGGER).expect("no other logger");
    log::set_max_level(log::LevelFilter::Info);

    let (identity, _key) = remote::make_identity(None, "Here", Listen::default()).unwrap();
    let account = identity.key_account();
    let store = FakeRemoteStore::default();
    store.state().identity = Some(identity);
    let services = Services {
        secrets: Arc::new(TrailSecrets),
        remote: Box::new(store),
        ..fakes::services()
    };
    let mut app = SwitchboardApp::with_services(services);
    app.start();

    let trail = TRAIL.with(|t| t.borrow().clone());
    let named = trail
        .iter()
        .position(|l| l.contains(KEYCHAIN_SERVICE) && l.contains(&account))
        .unwrap_or_else(|| panic!("no line names the item: {trail:#?}"));
    let read = trail
        .iter()
        .position(|l| *l == format!("GET {account}"))
        .unwrap_or_else(|| panic!("the key was never read: {trail:#?}"));
    assert!(named < read, "named after the read: {trail:#?}");
}

const DECIDE_T1: &str = "/api/v1/dispatch/tickets/t1/decide";
const FRONTEND: &str = r#"{"decision":"d1","answer":"frontend"}"#;
const BACKEND: &str = r#"{"decision":"d1","answer":"backend"}"#;

/// A request running on its own client thread.
type Posted = std::thread::JoinHandle<std::io::Result<(u16, String)>>;

/// A port whose Dispatch holds the answer to every ticket command until
/// `release`, so a test decides what arrives while one is under way.
struct HeldPort {
    port: Port,
    calls: Arc<std::sync::Mutex<Vec<dispatch_control::Body>>>,
    fails: Arc<std::sync::Mutex<Vec<String>>>,
    lose: Arc<std::sync::atomic::AtomicBool>,
    /// Dropped with the port, which lets a held answer go.
    releases: std::sync::mpsc::Sender<()>,
}

impl HeldPort {
    fn new() -> Self {
        let (releases, hold) = std::sync::mpsc::channel();
        let dispatch = FakeDispatch {
            status: Some(tickets_status()),
            blocks: true,
            hold: Some(Arc::new(std::sync::Mutex::new(hold))),
            ..FakeDispatch::default()
        };
        let calls = Arc::clone(&dispatch.calls);
        let fails = Arc::clone(&dispatch.fail_calls);
        let lose = Arc::clone(&dispatch.lose_commands);
        let mut port = port_built(
            FakeHost::default(),
            FakeSecrets::default(),
            FakeRemoteStore::default(),
            dispatch,
        );
        port.app
            .dispatch(AppAction::DispatchStatus(Some(tickets_status())));
        Self {
            port,
            calls,
            fails,
            lose,
            releases,
        }
    }

    /// A device paired with `control` scope: its token.
    fn device(&mut self, agent: bool, name: &str) -> String {
        pair_as(
            &mut self.port,
            Scope::Control,
            agent,
            name,
            &serde_json::json!({}),
        )
    }

    fn post(&self, token: &str, path: &str, body: &str) -> Posted {
        let (addr, config) = (self.port.addr, Arc::clone(&self.port.client));
        let (token, path, body) = (token.to_owned(), path.to_owned(), body.to_owned());
        std::thread::spawn(move || http(addr, &config, "POST", &path, Some(&token), &body))
    }

    /// The ticket commands Dispatch was sent, in order.
    fn commands(&self) -> Vec<dispatch_control::Body> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|b| !matches!(b, dispatch_control::Body::Status))
            .cloned()
            .collect()
    }

    /// Serve requests, delivering no answer, until `done`.
    fn serve_until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done(self) {
            assert!(std::time::Instant::now() < deadline, "waited for {what}");
            self.port.app.serve_pending();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Serve until Dispatch has been sent `n` commands in all.
    fn sent(&mut self, n: usize) {
        self.serve_until("the call", |h| h.commands().len() == n);
    }

    /// Serve until `n` device requests wait on commands under way.
    fn waiting(&mut self, n: usize) {
        self.serve_until("the repeat", |h| h.port.app.ticket_calls_waiting() == n);
    }

    /// Let the oldest held command be answered.
    fn release(&self) {
        self.releases.send(()).expect("the fake listens");
    }

    /// The reply to a request the app answers by itself, while Dispatch
    /// still holds the command under way.
    fn refused(&mut self, posted: Posted) -> (u16, serde_json::Value) {
        self.serve_until("the refusal", |_| posted.is_finished());
        Self::reply(posted)
    }

    /// The reply to a request whose command was released.
    fn answered(&mut self, posted: Posted) -> (u16, serde_json::Value) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !posted.is_finished() {
            assert!(std::time::Instant::now() < deadline, "no reply");
            self.port
                .app
                .await_dispatch_status(Duration::from_millis(20));
            self.port.app.serve_pending();
        }
        Self::reply(posted)
    }

    fn reply(posted: Posted) -> (u16, serde_json::Value) {
        let (status, text) = posted.join().unwrap().expect("http");
        (status, serde_json::from_str(&text).expect("JSON"))
    }

    /// Two posts of one request, the second taken while the first is
    /// under way, then one answer released: both replies.
    fn repeated(&mut self, token: &str, path: &str, body: &str) -> [(u16, serde_json::Value); 2] {
        let sent = self.commands().len();
        let first = self.post(token, path, body);
        self.sent(sent + 1);
        let second = self.post(token, path, body);
        self.waiting(2);
        self.release();
        let replies = [self.answered(first), self.answered(second)];
        assert_eq!(self.commands().len(), sent + 1, "one call for {path}");
        replies
    }
}

#[test]
fn a_repeated_decide_under_way_is_sent_once_and_gets_the_firsts_reply() {
    let mut held = HeldPort::new();
    let token = held.device(false, "Vision Pro");
    let [first, second] = held.repeated(&token, DECIDE_T1, FRONTEND);
    assert_eq!((first.0, second.0), (200, 200), "{} {}", first.1, second.1);
    assert_eq!(first.1["body"]["decision"]["id"], "d1");
    assert_eq!(first.1["body"], second.1["body"]);
}

#[test]
fn another_answer_to_a_decision_under_way_is_refused() {
    let mut held = HeldPort::new();
    let token = held.device(false, "Vision Pro");
    let first = held.post(&token, DECIDE_T1, FRONTEND);
    held.sent(1);
    let second = held.post(&token, DECIDE_T1, BACKEND);
    let (status, reply) = held.refused(second);
    assert_eq!((status, code(&reply)), (409, "in_flight"), "{reply}");
    held.release();
    let (status, reply) = held.answered(first);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(held.commands().len(), 1);
}

#[test]
fn a_decide_under_way_from_another_device_or_the_mac_is_not_shared() {
    let mut held = HeldPort::new();
    let one = held.device(false, "Vision Pro");
    let two = held.device(false, "laptop");
    let first = held.post(&one, DECIDE_T1, FRONTEND);
    held.sent(1);
    let second = held.post(&two, DECIDE_T1, FRONTEND);
    let (status, reply) = held.refused(second);
    assert_eq!((status, code(&reply)), (409, "in_flight"), "{reply}");
    held.release();
    let (status, reply) = held.answered(first);
    assert_eq!(status, 200, "{reply}");

    // The Mac's own, with nothing waiting on it.
    held.port.app.dispatch(mac_decide());
    held.sent(2);
    let during = held.post(&one, DECIDE_T1, FRONTEND);
    let (status, reply) = held.refused(during);
    assert_eq!((status, code(&reply)), (409, "in_flight"), "{reply}");
    held.release();
    assert!(held.port.app.await_dispatch_status(Duration::from_secs(5)));
    let after = held.post(&one, DECIDE_T1, FRONTEND);
    held.sent(3);
    held.release();
    let (status, reply) = held.answered(after);
    assert_eq!(status, 200, "{reply}");
}

/// The owner's click on `frontend` for `d1`.
fn mac_decide() -> AppAction {
    AppAction::DispatchDecide {
        ticket: "t1".into(),
        decision: "d1".into(),
        answer: "frontend".into(),
        note: None,
    }
}

#[test]
fn a_failure_reaches_the_repeat_waiting_on_it_too() {
    let mut held = HeldPort::new();
    let token = held.device(false, "Vision Pro");
    held.fails.lock().unwrap().push("the lock is held".into());
    for (status, reply) in held.repeated(&token, DECIDE_T1, FRONTEND) {
        assert_eq!((status, code(&reply)), (400, "failed"), "{reply}");
        assert_eq!(reply["error"]["message"], "the lock is held");
    }
    let third = held.post(&token, DECIDE_T1, FRONTEND);
    held.sent(2);
    held.release();
    let (status, reply) = held.answered(third);
    assert_eq!(status, 200, "{reply}");
}

/// How a command under way ends with no success.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Failed,
    ConnectionLost,
    TimedOut,
}

/// No command holds up the next one once it failed, lost its connection
/// or timed out, whoever started it.
#[test]
fn a_command_after_one_that_failed_or_timed_out_is_sent() {
    use std::sync::atomic::Ordering;
    for end in [End::Failed, End::ConnectionLost, End::TimedOut] {
        for from_mac in [true, false] {
            let case = format!("{end:?}, from the Mac: {from_mac}");
            let mut held = HeldPort::new();
            let token = held.device(false, "Vision Pro");
            match end {
                End::Failed => held.fails.lock().unwrap().push("no".into()),
                End::ConnectionLost => held.lose.store(true, Ordering::SeqCst),
                // The late reply fails, so it shows if the next call takes it.
                End::TimedOut => held.fails.lock().unwrap().push("late".into()),
            }
            let first = if from_mac {
                held.port.app.dispatch(mac_decide());
                None
            } else {
                Some(held.post(&token, DECIDE_T1, FRONTEND))
            };
            held.sent(1);
            if end == End::TimedOut {
                held.port.app.age_ticket_calls();
                held.port.app.serve_pending();
            } else {
                held.release();
                // The status is answered after the command, so both are in.
                assert!(
                    held.port.app.await_dispatch_status(Duration::from_secs(5)),
                    "{case}"
                );
                held.lose.store(false, Ordering::SeqCst);
            }
            if let Some(first) = first {
                let (status, reply) = held.refused(first);
                let want = match end {
                    End::Failed => (400, "failed"),
                    End::ConnectionLost => (503, "dispatch_off"),
                    End::TimedOut => (504, "no_answer"),
                };
                assert_eq!((status, code(&reply)), want, "{case}: {reply}");
            }

            // Another answer; the same one after a timeout is
            // `a_late_reply_is_not_given_to_the_repeat_sent_after_the_timeout`.
            let next = held.post(&token, DECIDE_T1, BACKEND);
            held.waiting(1);
            if end == End::TimedOut {
                held.release();
            }
            held.sent(2);
            held.release();
            let (status, reply) = held.answered(next);
            assert_eq!(status, 200, "{case}: {reply}");

            // The Mac's own next command goes out as well.
            held.port.app.dispatch(mac_decide());
            held.sent(3);
        }
    }
}

/// A timed-out command keeps its claim on its own reply, so the same
/// command sent again is answered by the second call and not the first.
#[test]
fn a_late_reply_is_not_given_to_the_repeat_sent_after_the_timeout() {
    for from_mac in [true, false] {
        let mut held = HeldPort::new();
        let token = held.device(false, "Vision Pro");
        held.fails.lock().unwrap().push("late".into());
        let first = if from_mac {
            held.port.app.dispatch(mac_decide());
            None
        } else {
            Some(held.post(&token, DECIDE_T1, FRONTEND))
        };
        held.sent(1);
        held.port.app.age_ticket_calls();
        held.port.app.serve_pending();
        if let Some(first) = first {
            let (status, reply) = held.refused(first);
            assert_eq!((status, code(&reply)), (504, "no_answer"), "{reply}");
        }

        let second = held.post(&token, DECIDE_T1, FRONTEND);
        held.waiting(1);
        // The first one's answer, a failure; only then does Dispatch
        // take the second call.
        held.release();
        held.sent(2);
        let commands = held.commands();
        assert_eq!(commands[0], commands[1], "the same command twice");
        held.release();
        let (status, reply) = held.answered(second);
        assert_eq!(status, 200, "from the Mac: {from_mac}: {reply}");
        assert_eq!(reply["body"]["decision"]["id"], "d1");
    }
}

#[test]
fn a_repeated_park_close_or_resume_is_sent_once_and_they_exclude_each_other() {
    for (ticket, verb) in [("t1", "park"), ("t3", "close"), ("t3", "resume")] {
        let mut held = HeldPort::new();
        let token = held.device(false, "Vision Pro");
        let path = format!("/api/v1/dispatch/tickets/{ticket}/{verb}");
        for (status, reply) in held.repeated(&token, &path, "{}") {
            assert_eq!(status, 200, "{verb}: {reply}");
            assert_eq!(reply["body"]["ticket"]["id"], ticket);
        }
    }

    let mut held = HeldPort::new();
    let token = held.device(false, "Vision Pro");
    let park = held.post(&token, "/api/v1/dispatch/tickets/t1/park", "{}");
    held.sent(1);
    let close = held.post(&token, "/api/v1/dispatch/tickets/t1/close", "{}");
    let (status, reply) = held.refused(close);
    assert_eq!((status, code(&reply)), (409, "in_flight"), "{reply}");
    held.release();
    let (status, reply) = held.answered(park);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(held.commands().len(), 1);
}

#[test]
fn an_agents_repeated_decide_is_sent_once_under_its_name() {
    let mut held = HeldPort::new();
    let token = held.device(true, "laptop");
    for (status, reply) in held.repeated(&token, DECIDE_T1, FRONTEND) {
        assert_eq!(status, 200, "{reply}");
    }
    let commands = held.commands();
    assert!(
        matches!(&commands[..], [dispatch_control::Body::Decide { by: Some(by), .. }]
            if by == "mcp:laptop"),
        "{commands:?}"
    );
}
