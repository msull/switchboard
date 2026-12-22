//! A ticket wait on another Mac, end to end on loopback: one app serves
//! its remote port with a fake Dispatch behind it, as `tests/mcp.rs`
//! builds it, and a second app pairs with it as a read device through
//! the real `HostThreads` link, with a throwaway secret store. Both
//! answer on this thread, so every wait pumps both.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use switchboard::SwitchboardApp;
use switchboard::adapters::fakes::{self, FakeDispatch, FakeHost, FakeRemoteStore, FakeSecrets};
use switchboard::adapters::items::ItemFiles;
use switchboard::adapters::paired_hosts::{HostThreads, PairedHostFiles};
use switchboard::adapters::store::JsonStore;
use switchboard::app::Services;
use switchboard::core::paired_hosts::{HOST_DOWN_CHIP, PairFlow};
use switchboard::core::ticket_pane::PaneFile;
use switchboard::core::{AppAction, PaneContent, PaneSlot, RecordId, TicketsSource};
use switchboard::ports::dispatch::{
    AttemptView, DecisionView, EvidenceView, ProjectView, Status, SupervisorView, TicketView,
};
use switchboard::ports::paired_hosts::Broken;
use switchboard::ports::remote::Scope;
use switchboard::ports::secrets::SecretStore as _;
use switchboard_control::{Body, Client, ItemCall, ItemOptionView, RecordKind, Reply, Request};

const CODE: &str = "ABCD2345";

fn ticket(decisions: Vec<DecisionView>) -> Status {
    Status {
        tickets: vec![TicketView {
            id: "t1".into(),
            project: "Orchard".into(),
            title: "One file per entry".into(),
            state: "active".into(),
            stages: vec!["plan".into(), "build".into()],
            decisions,
            ..TicketView::default()
        }],
        ..Status::default()
    }
}

fn asking() -> Status {
    ticket(vec![DecisionView {
        id: "d1".into(),
        ticket: "t1".into(),
        stage: "plan".into(),
        name: "finalize".into(),
        state: "pending".into(),
        head: Some("abcdef1234567890".into()),
        ..DecisionView::default()
    }])
}

/// The other Mac: its remote port on loopback, with its runner's status.
struct Other {
    app: SwitchboardApp,
    addr: std::net::SocketAddr,
}

/// The other Mac on `port`, its key in `keys`: a fresh store remakes
/// the key, as a new Keychain would.
fn other(remote: &FakeRemoteStore, keys: &FakeSecrets, port: u16) -> Other {
    let services = Services {
        remote: Box::new(remote.clone()),
        secrets: Arc::new(keys.clone()),
        dispatch: Some(Box::new(FakeDispatch {
            status: Some(ticket(vec![])),
            ..FakeDispatch::default()
        })),
        ..fakes::services()
    };
    let mut app = SwitchboardApp::with_services(services);
    app.start();
    // Both apps would take this machine's name; a host named like this
    // Mac is refused as ambiguous.
    app.dispatch(AppAction::SetServerName("studio".into()));
    app.set_remote_port_override(Some(port));
    let addr = app.listen_remote(|| {}).expect("remote port");
    app.dispatch(AppAction::DispatchStatus(Some(ticket(vec![]))));
    Other { app, addr }
}

/// This Mac: a real store, items and pairings in `dir`, and the real
/// link over a throwaway secret store.
struct Here {
    app: SwitchboardApp,
    control: PathBuf,
    host: FakeHost,
    _sock: tempfile::TempDir,
}

fn here(dir: &Path, secrets: &FakeSecrets) -> Here {
    let host = FakeHost::default();
    let shared: Arc<FakeSecrets> = Arc::new(secrets.clone());
    let services = Services {
        store: Box::new(JsonStore::new(dir.to_path_buf())),
        items: Box::new(ItemFiles::new(dir.to_path_buf())),
        paired_hosts: Box::new(PairedHostFiles::new(dir.to_path_buf())),
        host_link: Box::new(HostThreads::new(shared.clone(), Arc::new(|| {}))),
        secrets: shared,
        host: Arc::new(host.clone()),
        ..fakes::services()
    };
    let mut app = SwitchboardApp::with_services(services);
    app.start();
    let sock = tempfile::Builder::new()
        .prefix("sbp")
        .tempdir_in("/tmp")
        .unwrap();
    let control = app.listen_at(sock.path(), || {}).expect("control socket");
    Here {
        app,
        control,
        host,
        _sock: sock,
    }
}

/// Pump both apps until `done` says so, failing after 30 seconds.
fn pump(
    other: &mut Option<&mut Other>,
    here: &mut Here,
    what: &str,
    mut done: impl FnMut(&mut Here) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(o) = other.as_mut() {
            o.app.serve_pending();
        }
        here.app.serve_pending();
        here.app.poll_host_link();
        if done(here) {
            return;
        }
        assert!(Instant::now() < deadline, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One `control.sock` call to this Mac, served while both apps pump.
fn call(other: &mut Option<&mut Other>, here: &mut Here, body: Body) -> Reply {
    let path = here.control.clone();
    let client = std::thread::spawn(move || {
        Client::connect(&path)
            .expect("connect")
            .call(&Request::new(uuid::Uuid::new_v4().to_string(), body))
            .expect("reply")
    });
    pump(other, here, "a control reply", |_| client.is_finished());
    client.join().unwrap()
}

fn text(reply: &Reply) -> String {
    match reply {
        Reply::Text { text } => text.clone(),
        Reply::Failed { reason } => format!("refused: {reason}"),
        other => format!("{other:?}"),
    }
}

/// Open a control window on `o` and pair `h` with it through the
/// dialog's steps, checking the key the lookup read.
fn pair(o: &mut Other, h: &mut Here, remote: &FakeRemoteStore) {
    o.app.dispatch(AppAction::OpenPairing {
        code: CODE.into(),
        scope: Scope::Control,
        agent: false,
    });
    h.app.dispatch(AppAction::LookUpHost {
        addresses: o.addr.to_string(),
    });
    pump(&mut Some(&mut *o), h, "the lookup", |h| {
        !matches!(h.app.core().pair_flow(), PairFlow::LookingUp)
    });
    let PairFlow::Found(found) = h.app.core().pair_flow().clone() else {
        panic!("{:?}", h.app.core().pair_flow())
    };
    let spki = remote.state().identity.clone().unwrap().spki_sha256;
    assert_eq!(found.spki_sha256, spki, "the key the connection showed");
    h.app.dispatch(AppAction::PairHost {
        code: CODE.to_lowercase(),
    });
    pump(&mut Some(&mut *o), h, "the pairing", |h| {
        !matches!(h.app.core().pair_flow(), PairFlow::Pairing(_))
    });
}

/// The fired line of `key`'s wait.
fn fired(here: &Here, key: &str) -> Option<String> {
    here.app
        .core()
        .standing_items("ops")?
        .item(key)?
        .waits_on
        .as_ref()?
        .ticket
        .as_ref()?
        .fired
        .as_ref()
        .map(|f| f.line.clone())
}

fn item(session: &str, token: &str, call: ItemCall) -> Body {
    Body::SessionItem {
        session: session.into(),
        token: token.into(),
        call,
    }
}

fn wait_call(host: &str) -> ItemCall {
    ItemCall::Wait {
        key: "D1".into(),
        due: None,
        event: None,
        next: "look at it".into(),
        authorized: false,
        note: None,
        ticket: Some("t1".into()),
        host: Some(host.into()),
        what: None,
    }
}

/// Arm until the agent's rerun arms; the first reply.
fn arm(
    other: &mut Option<&mut Other>,
    here: &mut Here,
    session: &str,
    token: &str,
    host: &str,
) -> String {
    let first = text(&call(other, here, item(session, token, wait_call(host))));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut reply = first.clone();
    while !reply.starts_with("D1 waiting") {
        assert!(Instant::now() < deadline, "never armed: {reply}");
        pump(other, here, "a read", |_| true);
        std::thread::sleep(Duration::from_millis(50));
        reply = text(&call(other, here, item(session, token, wait_call(host))));
    }
    first
}

/// A standing agent `ops` with its question D1: its session and token.
fn agent(o: &mut Other, h: &mut Here) -> (String, String) {
    let reply = call(
        &mut Some(&mut *o),
        h,
        Body::StandingNew {
            name: "ops".into(),
            agent: None,
            instructions: None,
            launch_flags: Vec::new(),
            remote_control: false,
        },
    );
    let session = reply
        .made()
        .iter()
        .find(|m| m.kind == RecordKind::Session)
        .expect("a session")
        .id
        .clone();
    let token = h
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
    let open = ItemCall::Open {
        parent: None,
        title: "Merge?".into(),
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
    assert_eq!(
        text(&call(&mut Some(&mut *o), h, item(&session, &token, open))),
        "D1"
    );
    (session, token)
}

/// A PNG of 12 MiB and more: a small picture, then bytes after its end,
/// which a decoder leaves unread.
fn large_png() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(64, 48)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    let mut bytes = out.into_inner();
    bytes.extend((0..12 * 1024 * 1024).map(|i: u32| u8::try_from(i * 31 % 251).unwrap()));
    bytes
}

/// Every file under `dir` that holds `needle`.
fn naming(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(naming(&path, needle));
        } else if std::fs::read(&path)
            .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
        {
            out.push(path);
        }
    }
    out
}

/// A pane of the other Mac's tickets, with a wait armed on the ticket it
/// shows: the picture arrives whole, the wait fires once with the line it
/// has without the pane, and nothing of the ticket is written here but
/// the wait's own record.
#[test]
#[allow(clippy::too_many_lines)] // one pane's life, read in order
fn a_pane_shows_a_paired_hosts_evidence_beside_a_wait_on_the_same_ticket() {
    let remote = FakeRemoteStore::default();
    let mut o = other(&remote, &FakeSecrets::default(), 0);
    let name = o.app.core().identity().unwrap().server_name.clone();
    let there = tempfile::tempdir().unwrap();
    let shot = there.path().join("shot.png");
    let bytes = large_png();
    std::fs::write(&shot, &bytes).unwrap();
    let status = |decisions: Vec<DecisionView>, updated_ms: u64| {
        let mut status = ticket(decisions);
        status.projects = vec![ProjectView {
            name: "Orchard".into(),
            ..ProjectView::default()
        }];
        let t = &mut status.tickets[0];
        t.title = "A title only the other Mac holds".into();
        t.updated_ms = updated_ms;
        t.attempts = vec![AttemptView {
            stage: "build".into(),
            n: 1,
            state: "complete".into(),
            head: Some("abcdef1234567890".into()),
            started_ms: 5,
            ended_ms: Some(9),
            evidence: vec![EvidenceView {
                path: shot.clone(),
                rel: "shot.png".into(),
                bytes: bytes.len() as u64,
                modified_ms: 8,
            }],
            ..AttemptView::default()
        }];
        status
    };
    o.app
        .dispatch(AppAction::DispatchStatus(Some(status(vec![], 10))));

    let dir = tempfile::tempdir().unwrap();
    let mut h = here(dir.path(), &FakeSecrets::default());
    pair(&mut o, &mut h, &remote);
    let (session, token) = agent(&mut o, &mut h);
    arm(&mut Some(&mut o), &mut h, &session, &token, &name);
    let host = h.app.core().paired_hosts().unwrap()[0].server_id;
    let source = TicketsSource {
        host: Some(host),
        project: "Orchard".into(),
    };
    h.app.dispatch(AppAction::SetSessionPaneContent {
        record: RecordId(uuid::Uuid::parse_str(&session).unwrap()),
        slot: PaneSlot::Left,
        content: Some(PaneContent::Tickets(source.clone())),
    });
    pump(&mut Some(&mut o), &mut h, "the ticket in full", |h| {
        h.app.core().pane_tickets(&source).detail.is_some()
    });
    let core = h.app.core();
    let groups = core.pane_groups(&source);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].attempt.head.as_deref(), Some("abcdef1234567890"));
    assert!(!groups[0].new, "there before this app first asked");
    let key = groups[0].pictures[0].key.clone();
    assert!(core.pane_file_due(&source, "t1", &key));
    h.app.dispatch(AppAction::PaneFileWanted {
        source: source.clone(),
        ticket: "t1".into(),
        key: key.clone(),
    });
    pump(&mut Some(&mut o), &mut h, "the picture", |h| {
        h.app.core().pane_file(&source, "t1", &key) != PaneFile::Reading
    });
    match h.app.core().pane_file(&source, "t1", &key) {
        PaneFile::Picture(p) => {
            assert_eq!((p.width, p.height), (64, 48));
            assert!(p.bytes[..] == bytes[..], "{} bytes", p.bytes.len());
        }
        other => panic!("{other:?}"),
    }

    o.app.dispatch(AppAction::DispatchStatus(Some(status(
        asking().tickets[0].decisions.clone(),
        20,
    ))));
    pump(
        &mut Some(&mut o),
        &mut h,
        "the fire and the question",
        |h| {
            let asks = h
                .app
                .core()
                .pane_tickets(&source)
                .detail
                .is_some_and(|d| !d.summary.decisions.is_empty());
            asks && fired(h, "D1").is_some()
        },
    );
    let line = fired(&h, "D1").unwrap();
    assert!(
        line.contains(&format!(
            "ticket t1 on {name} asks decision d1 (finalize) at head abcdef123456"
        )),
        "{line}"
    );
    // More of the ticket's news fires nothing more.
    let asked = |h: &Here| {
        h.app
            .core()
            .standing_items("ops")
            .unwrap()
            .item("D1")
            .unwrap()
            .history
            .iter()
            .filter(|e| format!("{e:?}").contains("asks decision d1"))
            .count()
    };
    let once = asked(&h);
    assert!(once > 0, "the count reads the line's own words");
    o.app.dispatch(AppAction::DispatchStatus(Some(status(
        asking().tickets[0].decisions.clone(),
        30,
    ))));
    pump(&mut Some(&mut o), &mut h, "the next read", |h| {
        h.app
            .core()
            .pane_tickets(&source)
            .detail
            .is_some_and(|d| d.summary.updated_ms == 30)
    });
    assert_eq!(asked(&h), once);

    for secret in ["A title only the other Mac holds", "shot.png", &key] {
        assert_eq!(
            naming(dir.path(), secret),
            Vec::<PathBuf>::new(),
            "{secret}"
        );
    }
    let views = std::fs::read_to_string(dir.path().join("views.json")).unwrap();
    assert!(
        views.contains("Orchard") && !views.contains("\"t1\""),
        "{views}"
    );
}

#[test]
#[allow(clippy::too_many_lines)] // one life of a pairing, read in order
fn a_wait_on_a_paired_host_arms_fires_survives_a_restart_and_ends_on_revocation() {
    let remote = FakeRemoteStore::default();
    let keys = FakeSecrets::default();
    let mut o = other(&remote, &keys, 0);
    let name = o.app.core().identity().unwrap().server_name.clone();
    let dir = tempfile::tempdir().unwrap();
    let secrets = FakeSecrets::default();
    let mut h = here(dir.path(), &secrets);

    // Look up and pair, in a control window: this Mac asks for read.
    pair(&mut o, &mut h, &remote);
    assert_eq!(h.app.core().pair_flow(), &PairFlow::Paired(name.clone()));
    let spki = remote.state().identity.clone().unwrap().spki_sha256;
    let pairing = h.app.core().paired_hosts().unwrap()[0].clone();
    assert_eq!(pairing.scope, Scope::Read);
    assert_eq!(remote.state().devices.last().unwrap().scope, Scope::Read);
    let text_file = std::fs::read_to_string(dir.path().join("paired-hosts.json")).unwrap();
    assert!(
        !text_file.contains(&spki),
        "the pin is in the Keychain only"
    );

    // A standing agent and its question.
    let (session, token) = agent(&mut o, &mut h);

    // Refused while it reads, then armed.
    let first = arm(&mut Some(&mut o), &mut h, &session, &token, &name);
    assert!(first.contains("run the same command again"), "{first}");

    // This Mac restarts over the same files and follows without a re-arm.
    drop(h);
    let mut h = here(dir.path(), &secrets);
    assert_eq!(
        h.app.core().host_follows().len(),
        1,
        "followed from the files"
    );
    o.app.dispatch(AppAction::DispatchStatus(Some(asking())));
    pump(&mut Some(&mut o), &mut h, "the fire", |h| {
        fired(h, "D1").is_some()
    });
    let line = fired(&h, "D1").unwrap();
    assert!(
        line.contains(&format!(
            "ticket t1 on {name} asks decision d1 (finalize) at head abcdef123456"
        )),
        "{line}"
    );

    // Armed again; the other Mac stops, and the card says so.
    arm(&mut Some(&mut o), &mut h, &session, &token, &name);
    let addr = o.addr;
    drop(o);
    pump(&mut None, &mut h, "the outage", |h| {
        let board =
            h.app
                .core()
                .item_board("ops", std::time::SystemTime::now(), std::time::UNIX_EPOCH);
        board
            .waiting
            .first()
            .is_some_and(|r| r.host_chip == Some(HOST_DOWN_CHIP))
    });
    assert!(fired(&h, "D1").is_none(), "nothing fires while it is gone");

    // Back on the same port, the owner revokes this Mac there: the wait
    // ends, with no next step, and the pairing says pair again.
    let mut o = other(&remote, &keys, addr.port());
    pump(&mut Some(&mut o), &mut h, "the reconnect", |h| {
        let board =
            h.app
                .core()
                .item_board("ops", std::time::SystemTime::now(), std::time::UNIX_EPOCH);
        board.waiting.first().is_some_and(|r| r.host_chip.is_none())
    });
    let device = remote.state().devices.last().unwrap().id;
    o.app.dispatch(AppAction::RevokeDevice(device));
    pump(&mut Some(&mut o), &mut h, "the end of the wait", |h| {
        fired(h, "D1").is_some()
    });
    let line = fired(&h, "D1").unwrap();
    assert!(
        line.contains(&format!("the pairing with {name} was removed")),
        "{line}"
    );
    assert!(line.contains("so do not do its next step"), "{line}");
    pump(&mut Some(&mut o), &mut h, "the mark", |h| {
        h.app.core().paired_hosts().unwrap()[0].broken.is_some()
    });
    assert_eq!(
        secrets.get(&pairing.account()).unwrap(),
        None,
        "the token is forgotten"
    );

    // Paired again, armed again; the other Mac remakes its key, and the
    // wait ends without a token sent to the new one.
    pair(&mut o, &mut h, &remote);
    let pairing = h.app.core().paired_hosts().unwrap()[0].clone();
    assert_eq!(pairing.broken, None, "pairing again clears the mark");
    arm(&mut Some(&mut o), &mut h, &session, &token, &name);
    drop(o);
    let mut o = other(&remote, &FakeSecrets::default(), addr.port());
    assert_ne!(remote.state().identity.clone().unwrap().spki_sha256, spki);
    pump(&mut Some(&mut o), &mut h, "the key change", |h| {
        h.app.core().paired_hosts().unwrap()[0].broken == Some(Broken::KeyChanged)
    });
    let line = fired(&h, "D1").unwrap();
    assert!(
        line.contains(&format!("the pairing with {name} was removed")),
        "{line}"
    );
}

/// Orchard on the other Mac, whose supervisor may answer nothing, with
/// `t1` past its plan and asking `ids`.
fn orchard(ids: &[&str]) -> Status {
    let gates = ids
        .iter()
        .zip(1..)
        .map(|(id, n)| DecisionView {
            id: (*id).into(),
            ticket: "t1".into(),
            stage: "build".into(),
            name: "approve-plan".into(),
            question: "Approve the plan?".into(),
            state: "pending".into(),
            made_ms: n * 1_000,
            ..DecisionView::default()
        })
        .collect();
    let mut status = ticket(gates);
    status.projects = vec![ProjectView {
        name: "Orchard".into(),
        supervisor: Some(SupervisorView {
            decides: Some(vec![]),
            ..SupervisorView::default()
        }),
        ..ProjectView::default()
    }];
    let t = &mut status.tickets[0];
    t.stage = 1;
    t.updated_ms = ids.len() as u64;
    t.attempts = vec![AttemptView {
        stage: "plan".into(),
        n: 1,
        state: "complete".into(),
        artifacts: vec![("plan".into(), "/there/plan.md".into())],
        started_ms: 1,
        ended_ms: Some(2),
        ..AttemptView::default()
    }];
    status
}

/// The lines `ops` is owed.
fn owed(h: &Here) -> Vec<String> {
    h.app
        .core()
        .standing_items("ops")
        .map(switchboard::core::owed::owed_lines)
        .unwrap_or_default()
        .into_iter()
        .map(|l| l.line)
        .collect()
}

/// `ops` was told all it is owed, as the hook helper's receipt says it.
fn shown(h: &mut Here, session: &str) {
    use switchboard::ports::events::{EventKind, SessionEvent};
    let owed = switchboard::core::owed::owed_lines(h.app.core().standing_items("ops").unwrap());
    let refs: Vec<_> = owed.into_iter().map(|l| l.r).collect();
    let record = RecordId(uuid::Uuid::parse_str(session).unwrap());
    h.app.dispatch(AppAction::Events(vec![SessionEvent {
        record_id: Some(record),
        kind: EventKind::OwedShown {
            receipt: switchboard::core::owed::receipt(&refs),
        },
        at: std::time::SystemTime::now(),
        seq: 0,
        provider_session_id: None,
        cwd: None,
        transcript_path: None,
        source: None,
    }]));
}

#[test]
#[allow(clippy::too_many_lines)] // one life of a subscription, read in order
fn a_subscription_on_a_paired_host_tells_each_decision_once_until_the_pairing_goes() {
    let remote = FakeRemoteStore::default();
    let mut o = other(&remote, &FakeSecrets::default(), 0);
    let name = o.app.core().identity().unwrap().server_name.clone();
    o.app
        .dispatch(AppAction::DispatchStatus(Some(orchard(&["d1"]))));
    let dir = tempfile::tempdir().unwrap();
    let secrets = FakeSecrets::default();
    let mut h = here(dir.path(), &secrets);
    pair(&mut o, &mut h, &remote);
    let (session, token) = agent(&mut o, &mut h);
    let subscribe = || {
        item(
            &session,
            &token,
            ItemCall::Subscribe {
                project: "orchard".into(),
                host: Some(name.clone()),
                decisions: None,
            },
        )
    };
    let first = text(&call(&mut Some(&mut o), &mut h, subscribe()));
    assert!(first.contains("run the same command again"), "{first}");
    let mut reply = first;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !reply.starts_with("subscribed to Orchard") {
        assert!(Instant::now() < deadline, "never subscribed: {reply}");
        std::thread::sleep(Duration::from_millis(50));
        reply = text(&call(&mut Some(&mut o), &mut h, subscribe()));
    }
    assert!(reply.ends_with("1 pending now"), "{reply}");

    // The one that waited already, with the file it is about.
    let key = switchboard::core::tickets::file_key(Path::new("/there/plan.md"));
    let lines = owed(&h);
    assert_eq!(lines.len(), 1);
    println!("the delivered line:\n{}\n", lines[0]);
    assert!(
        lines[0].contains(&format!(
            "decision d1 (approve-plan) of ticket t1 on {name}"
        )) && lines[0].contains(&format!("plan of stage plan (file key {key})")),
        "{lines:?}"
    );
    shown(&mut h, &session);
    assert_eq!(owed(&h), Vec::<String>::new());

    // This Mac restarts and reads again: nothing is told twice.
    drop(h);
    let mut h = here(dir.path(), &secrets);
    assert_eq!(h.app.core().host_follows()[0].projects, ["Orchard"]);
    let list = |filter: Option<&str>| Body::SessionItems {
        session: session.clone(),
        token: token.clone(),
        filter: filter.map(Into::into),
    };
    let second = orchard(&["d1", "d2"]);
    o.app.dispatch(AppAction::DispatchStatus(Some(second)));
    pump(&mut Some(&mut o), &mut h, "the second decision", |h| {
        !owed(h).is_empty()
    });
    let lines = owed(&h);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("decision d2"), "{lines:?}");
    let listed = text(&call(&mut Some(&mut o), &mut h, list(Some("waits"))));
    println!("list --waits:\n{listed}\n");
    assert!(
        listed.ends_with(&format!(
            "subscriptions:\nOrchard on {name} (owner): 2 pending\n  d1 on ticket t1: Approve the plan? (told)\n  d2 on ticket t1: Approve the plan? (not told yet)"
        )),
        "{listed}"
    );
    let due = text(&call(&mut Some(&mut o), &mut h, list(Some("due"))));
    assert!(!due.contains("subscriptions"), "{due}");
    shown(&mut h, &session);

    // A wait on the same ticket meets the subscription on d3.
    arm(&mut Some(&mut o), &mut h, &session, &token, &name);
    pump(&mut Some(&mut o), &mut h, "the follow of both", |h| {
        let watch = &h.app.core().host_follows()[0];
        watch.tickets == ["t1"] && watch.projects == ["Orchard"]
    });
    assert_eq!(fired(&h, "D1"), None, "what was told fires no wait");
    let third = orchard(&["d1", "d2", "d3"]);
    o.app.dispatch(AppAction::DispatchStatus(Some(third)));
    pump(&mut Some(&mut o), &mut h, "the third decision", |h| {
        !owed(h).is_empty()
    });
    let lines = owed(&h);
    assert_eq!(lines.len(), 1, "{lines:?}");
    println!("the wait and the notice in one line:\n{}", lines[0]);
    assert!(
        lines[0].contains("Then: look at it [decision d3 (approve-plan)"),
        "{lines:?}"
    );
    shown(&mut h, &session);

    // The pairing removed: the subscription stays and says why it is
    // quiet.
    let host = h.app.core().paired_hosts().unwrap()[0].server_id;
    h.app.dispatch(AppAction::RemoveHostPairing(host));
    assert_eq!(h.app.core().host_follows(), vec![]);
    let listed = text(&call(&mut Some(&mut o), &mut h, list(None)));
    assert!(listed.contains("the pairing was removed"), "{listed}");
    assert_eq!(owed(&h), Vec::<String>::new());
}
