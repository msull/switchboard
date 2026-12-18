
// ---- spike: repeated ticket commands on the unmodified remote port ----
// Appended to tests/remote.rs for the run only; see the spike README.

fn control_port(blocks: bool) -> (Port, String, Arc<std::sync::Mutex<Vec<dispatch_control::Body>>>) {
    let dispatch = FakeDispatch {
        status: Some(tickets_status()),
        blocks,
        ..FakeDispatch::default()
    };
    let calls = Arc::clone(&dispatch.calls);
    let mut port = port_built(
        FakeHost::default(),
        FakeSecrets::default(),
        FakeRemoteStore::default(),
        dispatch,
    );
    port.app
        .dispatch(AppAction::DispatchStatus(Some(tickets_status())));
    let token = pair(&mut port, "ABCD2345", Scope::Read, "Vision Pro");
    let id = port.app.core().devices()[0].id;
    port.app.dispatch(AppAction::SetDeviceScope {
        device: id,
        scope: Scope::Control,
    });
    (port, token, calls)
}

fn kinds(calls: &Arc<std::sync::Mutex<Vec<dispatch_control::Body>>>) -> Vec<String> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|b| !matches!(b, dispatch_control::Body::Status))
        .map(|b| format!("{b:?}"))
        .collect()
}

/// Two requests posted before the app serves either, the Dispatch port on
/// its own thread (so the first call is in flight while the second is read).
fn in_flight(port: &mut Port, token: &str, path: &str, bodies: [&str; 2]) -> Vec<(u16, String)> {
    let mut clients = Vec::new();
    for body in bodies {
        let (addr, config) = (port.addr, Arc::clone(&port.client));
        let (path, token, body) = (path.to_owned(), token.to_owned(), body.to_owned());
        clients.push(std::thread::spawn(move || {
            http(addr, &config, "POST", &path, Some(&token), &body)
        }));
        std::thread::sleep(Duration::from_millis(150));
    }
    // Read both requests before any reply is delivered.
    for _ in 0..40 {
        port.app.serve_pending();
        std::thread::sleep(Duration::from_millis(5));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !clients.iter().all(|c| c.is_finished()) {
        assert!(std::time::Instant::now() < deadline, "no reply");
        port.app.await_dispatch_status(Duration::from_millis(50));
        port.app.serve_pending();
    }
    clients
        .into_iter()
        .map(|c| c.join().unwrap().expect("http"))
        .collect()
}

#[test]
#[ignore = "spike"]
fn spike_repeat_decide() {
    let decide = "/api/v1/dispatch/tickets/t1/decide";
    let a = r#"{"decision":"d1","answer":"frontend"}"#;
    let b = r#"{"decision":"d1","answer":"backend"}"#;

    // 1. inline fake (reply on the same pass), two identical, one after the other.
    let (mut port, token, calls) = control_port(false);
    let t = Some(token.as_str());
    let (s1, r1) = call(&mut port, "POST", decide, t, a);
    let (s2, r2) = call(&mut port, "POST", decide, t, a);
    eprintln!("SPIKE 1 inline identical x2: {s1} {s2} calls={:?}", kinds(&calls));
    eprintln!("  second body: {}", r2["body"]["decision"]["state"]);
    let _ = r1;

    // 2. inline, two different.
    let (mut port, token, calls) = control_port(false);
    let t = Some(token.as_str());
    let (s1, _) = call(&mut port, "POST", decide, t, a);
    let (s2, r2) = call(&mut port, "POST", decide, t, b);
    eprintln!("SPIKE 2 inline different: {s1} {s2} {} calls={:?}", code(&r2), kinds(&calls));

    // 3. in flight, identical.
    let (mut port, token, calls) = control_port(true);
    let out = in_flight(&mut port, &token, decide, [a, a]);
    eprintln!("SPIKE 3 in flight identical: {:?} calls={:?}", out.iter().map(|o| (o.0, o.1.chars().take(120).collect::<String>())).collect::<Vec<_>>(), kinds(&calls));

    // 4. in flight, different.
    let (mut port, token, calls) = control_port(true);
    let out = in_flight(&mut port, &token, decide, [a, b]);
    eprintln!("SPIKE 4 in flight different: {:?} calls={:?}", out.iter().map(|o| (o.0, o.1.chars().take(120).collect::<String>())).collect::<Vec<_>>(), kinds(&calls));

    // 5. in flight, park twice, close twice, on an active, closable ticket.
    for (tk, verb) in [("t1", "park"), ("t3", "close"), ("t3", "resume")] {
        let (mut port, token, calls) = control_port(true);
        let path = format!("/api/v1/dispatch/tickets/{tk}/{verb}");
        let out = in_flight(&mut port, &token, &path, ["{}", "{}"]);
        eprintln!("SPIKE 5 in flight {tk} {verb} x2: {:?} calls={:?}", out.iter().map(|o| (o.0, o.1.chars().take(100).collect::<String>())).collect::<Vec<_>>(), kinds(&calls));
    }
}
