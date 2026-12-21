
// Probe for #669: which answers start an agent with every slot taken?

/// `slots = 1` in the live file, and another ticket's agent holding it.
fn fill_the_slot(env: &mut Env) -> String {
    let path = env.data.pipeline(PROJECT);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("slots = 2\n"));
    std::fs::write(&path, text.replace("slots = 2\n", "slots = 1\n")).unwrap();
    let other = env.take(99).id;
    for _ in 0..4 {
        env.step();
    }
    other
}

fn open_agents(env: &Env, id: &str) -> Vec<String> {
    env.ticket(id)
        .attempts
        .iter()
        .filter(|a| a.is_open() && a.kind != AttemptKind::GateOnly)
        .map(|a| format!("{}/{} {:?}", a.stage, a.context, a.kind))
        .collect()
}

fn report(env: &Env, what: &str, id: &str, other: &str, before: usize) {
    println!(
        "{what}: session.new sent by the answer = {}; ticket open agents = {:?}; other ticket open agents = {:?}; status = {:?}",
        env.sb().kinds_called("session.new") - before,
        open_agents(env, id),
        open_agents(env, other),
        dispatch::serve::status(&env.runner)
            .unwrap()
            .projects
            .iter()
            .filter(|p| p.name == PROJECT)
            .map(|p| (p.running, p.slots))
            .collect::<Vec<_>>(),
    );
}

#[test]
fn probe_rerun_at_bare_human_gate() {
    let mut env = Env::new();
    let id = at_inspect(&mut env);
    let other = fill_the_slot(&mut env);
    println!("A before: ticket {:?} other {:?}", open_agents(&env, &id), open_agents(&env, &other));
    let before = env.sb().kinds_called("session.new");
    env.inspect(&id, "rerun", Some("use a set"));
    env.step();
    report(&env, "A rerun at bare human gate, one pass", &id, &other, before);
}

/// The held pipeline with an agent stage straight after `build`.
fn held_then_agent(env: &Env) -> String {
    let text = held_pipeline(&env.worktrees);
    let old = "name = \"inspect\"\ncontext = \"each\"\ngate = { kind = \"human\", decision = \"inspect\" }\n";
    assert!(text.contains(old));
    text.replace(
        old,
        "name = \"polish\"\noperator = \"builder\"\ncontext = \"each\"\nwrites = [\"notes\"]\nprompt = \"Polish, then write {notes}.\"\n",
    )
}

#[test]
fn probe_proceed_on_held_stage() {
    let mut env = Env::new();
    let text = held_then_agent(&env);
    let (id, session, note) = at_build_of(&mut env, &text);
    std::fs::write(&note, "# built").unwrap();
    let now = env.now;
    env.sb().stop(&session, now);
    env.step();
    let d = asked(&env, &id, "built");
    // The held ticket counts today, so "every slot taken" is slots = 0.
    let path = env.data.pipeline(PROJECT);
    let live = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, live.replace("slots = 2\n", "slots = 0\n")).unwrap();
    let before = env.sb().kinds_called("session.new");
    answer(&mut env, &id, &d, "proceed");
    for pass in 1..=4 {
        env.step();
        println!(
            "B proceed on held stage, slots 0, pass {pass}: stage = {}, session.new since the answer = {}, open = {:?}",
            env.ticket(&id).stage,
            env.sb().kinds_called("session.new") - before,
            open_agents(&env, &id)
        );
    }
    std::fs::write(&path, &live).unwrap();
    env.step();
    println!(
        "B control, slots back to 2, one pass: session.new since the answer = {}, open = {:?}",
        env.sb().kinds_called("session.new") - before,
        open_agents(&env, &id)
    );
}

#[test]
fn probe_fixer_at_ready() {
    let mut env = Env::new();
    with_fixer(&env, "");
    let id = at_ready(&mut env);
    let other = fill_the_slot(&mut env);
    println!("C before: ticket {:?} other {:?}", open_agents(&env, &id), open_agents(&env, &other));
    let before = env.sb().kinds_called("session.new");
    let cloned = env.sb().cloned.len();
    env.pr_is(&id, "base0000", "open", Checks::Failed(vec!["test".into()]));
    env.recheck(&id);
    for _ in 0..3 {
        env.step();
    }
    println!("C fixer at ready: sessions cloned = {}", env.sb().cloned.len() - cloned);
    report(&env, "C fixer at ready", &id, &other, before);
}
