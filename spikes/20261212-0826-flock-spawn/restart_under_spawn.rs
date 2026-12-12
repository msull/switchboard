
/// Appended to `tests/gate.rs` in a copy of the tree: the restart step of
/// `missing_transcript_is_not_resumable`, 2000 times, while four threads
/// spawn processes as the other gate tests do with `tmux`.
#[test]
#[ignore = "spike"]
fn spike_restart_under_spawn() {
    let Some(gate) = Gate::new() else { return };
    let work = gate.work_dir("work");
    let mut ws = Workspace::new(project(&work));
    let mut agent = record(
        ws.project.id,
        "claude",
        SessionKind::Agent(AgentKind::ClaudeCode),
        &work,
    );
    agent.not_resumable = true;
    let id = agent.id;
    ws.sessions.push(agent);
    gate.store().save(&ws).unwrap();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spawners: Vec<_> = (0..4)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    Command::new("tmux").arg("-V").output().expect("tmux -V");
                }
            })
        })
        .collect();
    let mut wrong = 0;
    for _ in 0..2000 {
        let app = gate.started();
        if app.core().card_state(id) != CardState::NotResumable {
            wrong += 1;
        }
        drop(app);
    }
    stop.store(true, Ordering::Relaxed);
    for t in spawners {
        t.join().unwrap();
    }
    println!("SPIKE restarts reading the wrong state: {wrong}/2000");
}
