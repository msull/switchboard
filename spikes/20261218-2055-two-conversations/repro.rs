
// --- #671 spike: two conversations in one window

fn regions(harness: &Harness<'static, SwitchboardApp>, n: usize) -> Vec<String> {
    let mut metas: Vec<egui::Rect> = harness
        .query_all_by_label_contains(" turns")
        .map(|x| x.rect())
        .collect();
    metas.sort_by(|a, b| a.left().total_cmp(&b.left()));
    let mut boxes = message_fields(harness);
    boxes.sort_by(|a, b| a.left().total_cmp(&b.left()));
    let mut out = Vec::new();
    for (m, b) in metas.iter().zip(boxes.iter()) {
        let mut seen = Vec::new();
        for k in 1..=40 {
            for node in harness.query_all_by_label(&format!("answer {k}")) {
                let r = node.rect();
                if r.center().x > m.left() - 1.0
                    && r.center().x < b.right() + 1.0
                    && r.bottom() > m.bottom()
                    && r.top() < b.top()
                {
                    seen.push(k);
                }
            }
        }
        out.push(format!(
            "x={:.0} visible answers {:?}..{:?}",
            m.left(),
            seen.first(),
            seen.last()
        ));
    }
    out
}

fn wheel_over(harness: &mut Harness<'static, SwitchboardApp>, index: usize) {
    let mut boxes = message_fields(harness);
    boxes.sort_by(|a, b| a.left().total_cmp(&b.left()));
    let over = boxes[index].center_top() - egui::vec2(0.0, 100.0);
    harness.event(egui::Event::PointerMoved(over));
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, 1000.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
        source: egui::MouseWheelSource::Wheel,
    });
}

#[test]
fn spike_671_two_conversations_in_one_window() {
    let transcripts = FakeTranscripts::default();
    let (mut harness, ids, id) = long_session(&transcripts);
    harness.set_size(egui::vec2(1600.0, 900.0));
    harness.state_mut().conversations.seed(id, long_conversation(40));
    harness.state_mut().conversations.seed(ids.agent, long_conversation(40));
    harness.state_mut().dispatch(AppAction::ShowSession(ids.agent));
    session_pane_with(
        &mut harness,
        ids.agent,
        switchboard::core::PaneSlot::Right,
        switchboard::core::PaneContent::Session(id),
    );
    harness.run_steps(3);
    println!("opened:        {:?}", regions(&harness, 40));
    let before = harness.ctx.cumulative_pass_nr();
    harness.run_steps(1);
    println!("passes in one idle step: {}", harness.ctx.cumulative_pass_nr() - before);
    for (name, index) in [("left (session view)", 0usize), ("right (side pane)", 1)] {
        wheel_over(&mut harness, index);
        harness.run_steps(1);
        println!("after wheel on {name}, 1 step: {:?}", regions(&harness, 40));
        harness.run_steps(SCROLLED);
        println!("after wheel on {name}, +{SCROLLED} steps: {:?}", regions(&harness, 40));
    }
    harness.run_steps(10);
    println!("after 10 more idle steps: {:?}", regions(&harness, 40));
}
