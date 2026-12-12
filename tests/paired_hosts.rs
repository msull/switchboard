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
use switchboard::core::AppAction;
use switchboard::core::paired_hosts::{HOST_DOWN_CHIP, PairFlow};
use switchboard::ports::dispatch::{DecisionView, Status, TicketView};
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
    let reply = call(
        &mut Some(&mut o),
        &mut h,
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
        text(&call(
            &mut Some(&mut o),
            &mut h,
            item(&session, &token, open)
        )),
        "D1"
    );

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
