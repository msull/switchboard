
/// Spike: what one tab asks for while panes work.
#[test]
#[ignore = "spike"]
fn measure_one_tab() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/browser");
    let mut port = port_dispatching(browser_tickets(0));
    port.transcripts.set(Some(conversation(3)));
    let (space, project, session) = seed(&mut port, "");
    let record = launched(&mut port, &session);
    running(&mut port, &session, "\u{276f} ");
    hook(&mut port, record, stopped());
    let w2 = add_session(&mut port, &project, "helper", SessionKind::Claude);
    running(&mut port, &w2, "\u{276f} ");
    let w3 = add_session(&mut port, &project, "helper2", SessionKind::Claude);
    running(&mut port, &w3, "\u{276f} ");
    let shell = add_session(&mut port, &project, "shell", SessionKind::Shell);
    running(&mut port, &shell, "$ ");
    let projects: usize = std::env::var("SPIKE_PROJECTS").map_or(9, |n| n.parse().unwrap());
    for i in 2..=projects {
        let reply = control(
            &mut port,
            Request::new(
                format!("pj{i}"),
                Body::ProjectAdd {
                    space: space.clone(),
                    name: format!("#{i}"),
                    root: PathBuf::from("/tmp"),
                },
            ),
        );
        assert!(!matches!(reply, Reply::Failed { .. }), "{reply:?}");
    }
    let pane = |s: &str| HostId(RecordId(uuid::Uuid::parse_str(s).unwrap()).host_name());
    let claude = [pane(&session), pane(&w2), pane(&w3)];
    let shell_pane = pane(&shell);

    // The prompt box is dictated into by a device of its own, whose
    // requests are not the page's and are not counted.
    let typist = pair(&mut port, "WXYZ6789", Scope::Control, "typist");
    let dictation = format!("/api/v1/sessions/{session}/dictation");
    let (mut typing, mut typed) = (false, 0u64);
    let mut key = std::time::Instant::now();

    let mut child = Browser(
        std::process::Command::new("node")
            .arg("measure.mjs")
            .current_dir(&dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("node"),
    );
    let mut stdin = child.0.stdin.take().unwrap();
    let stdout = child.0.stdout.take().unwrap();
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // (working Claude panes, whether the shell prints)
    let (mut working, mut printing) = (0usize, false);
    let mut tick = std::time::Instant::now();
    let mut n = 0u64;
    let deadline = std::time::Instant::now() + Duration::from_secs(2400);
    loop {
        assert!(std::time::Instant::now() < deadline, "out of time");
        if tick.elapsed() >= Duration::from_secs(1) {
            tick = std::time::Instant::now();
            n += 1;
            {
                let mut host = port.host.state();
                for s in &mut host.statuses {
                    if claude[..working].contains(&s.id) || (printing && s.id == shell_pane) {
                        s.last_activity = Some(SystemTime::now());
                    }
                }
                if printing {
                    host.snapshots.insert(shell_pane.clone(), format!("$ line {n}"));
                }
            }
            // The open session's transcript gains a turn every 10 s.
            if working > 0 && n % 10 == 0 {
                port.transcripts.set(Some(conversation(3 + (n / 10) as usize)));
            }
            port.app.poll_now();
        }
        // Five revisions a second, a new utterance every five seconds.
        if typing && key.elapsed() >= Duration::from_millis(200) {
            key = std::time::Instant::now();
            typed += 1;
            let utterance = typed / 25 + 1;
            let word = format!("word {typed}");
            let body = serde_json::json!({ "session": 7, "events": [
                { "sequence": typed * 2, "kind": if typed == 1 { "started" } else { "voice_started" },
                  "utterance": utterance },
                { "sequence": typed * 2 + 1, "kind": "partial", "utterance": utterance,
                  "revision": typed % 25 + 1, "text": word },
            ]});
            let (status, reply) =
                call(&mut port, "POST", &dictation, Some(&typist), &body.to_string());
            assert_eq!(status, 200, "{reply}");
            let text = reply["body"]["draft"]["text"].as_str().unwrap();
            assert!(typed == 1 || text.ends_with(&word), "{reply}");
        }
        port.app.serve_pending();
        let line = match lines.recv_timeout(Duration::from_millis(2)) {
            Ok(line) => line,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let Some(step) = line.strip_prefix("STEP ") else {
            println!("{line}");
            continue;
        };
        let words: Vec<&str> = step.split_whitespace().collect();
        let answer = match words.as_slice() {
            ["invite"] => browser_invite(&mut port, "ABCD2345", Scope::Control),
            ["work", w, p, t] => {
                working = w.parse().unwrap();
                printing = *p == "1";
                typing = *t == "1";
                "go".into()
            }
            _ => "go".into(),
        };
        writeln!(stdin, "{answer}").unwrap();
        stdin.flush().unwrap();
    }
    assert!(child.0.wait().unwrap().success());
}
