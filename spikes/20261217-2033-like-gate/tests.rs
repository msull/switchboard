
/// Spike #622: `like` on an agent stage and on a gate-only stage, per lane.
fn spike_like(env: &Env, gate_only: bool) {
    let path = env.data.pipeline(PROJECT);
    let text = std::fs::read_to_string(&path).unwrap();
    let old = "gate = { kind = \"command\", argv = [\"sh\", \"-c\", \"cargo test\"], in = \"lane\" }";
    assert!(text.contains(old));
    let text = text.replace(
        old,
        "gate = { kind = \"command\", in = \"lane\", per_lane = { repo = [\"make\", \"check\"] } }",
    );
    let who = if gate_only {
        ""
    } else {
        "operator = \"implementer\"\nwrites = [\"notes\"]\nprompt = \"Feedback on {branch}.\"\n"
    };
    let text = text.replace(
        "[[stages]]\nname = \"inspect\"",
        &format!(
            "[[stages]]\nname = \"feedback\"\ncontext = \"each\"\n{who}gate = {{ kind = \"command\", like = \"implement\" }}\n\n[[stages]]\nname = \"inspect\""
        ),
    );
    std::fs::write(path, text).unwrap();
}

fn spike_run(gate_only: bool) {
    let mut env = Env::new();
    spike_like(&env, gate_only);
    let (id, implementer) = at_implement(&mut env);
    implementer_stops(&mut env, &id, &implementer);
    env.steps_until(&id, "the implement checks", |t, _| {
        t.attempts_of("implement")
            .last()
            .is_some_and(|a| a.gate.is_some())
    });
    exits(&env, &format!("{id}/implement/1"), 0);
    env.steps_until(&id, "the feedback stage", |t, _| {
        t.attempts_of("feedback").next().is_some()
    });
    if !gate_only {
        let t = env.ticket(&id);
        let session = session_of(&t, "feedback");
        let notes = artifact_of(&t, "feedback", "notes");
        env.finish(&session, &notes, "# done");
    }
    for _ in 0..4 {
        env.step();
    }
    let t = env.ticket(&id);
    let a = t.attempts_of("feedback").last().unwrap().clone();
    println!(
        "gate_only={gate_only} state={:?} argv={:?}",
        a.state,
        a.gate.as_ref().map(|g| &g.argv)
    );
    assert_eq!(
        a.gate.map(|g| g.argv),
        Some(vec!["make".to_owned(), "check".to_owned()])
    );
}

#[test]
fn spike_like_agent_stage() {
    spike_run(false);
}

#[test]
fn spike_like_gate_only_stage() {
    spike_run(true);
}
