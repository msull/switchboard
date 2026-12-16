
// --- spike: what moves on the frames where a changed transcript lands

fn spike_base() -> Conversation {
    let long = "a sentence long enough to wrap in any column of the view, said again and again. ";
    Conversation {
        turns: (1..=12)
            .map(|n| Turn {
                n,
                user: format!("prompt {n}: {}", long.repeat(2)),
                final_text: format!("answer {n}: {}", long.repeat(3)),
                activity: vec![switchboard::ports::transcript::Activity {
                    kind: switchboard::ports::transcript::ActivityKind::Tool,
                    line: format!("Bash: step {n}"),
                    at: None,
                    error: false,
                    detail: None,
                    text: None,
                }],
                tools: 1,
                ..Turn::default()
            })
            .collect(),
        ..Conversation::default()
    }
}

/// Rects of the labels that belong to turns 1 to 11, which no change
/// below touches.
fn spike_rects(h: &Harness<'static, SwitchboardApp>) -> Vec<(String, egui::Rect)> {
    let mut out = Vec::new();
    for n in 1..=11 {
        for head in ["prompt", "answer"] {
            let want = format!("{head} {n}:");
            for node in h.query_all_by_label_contains(&want) {
                out.push((format!("{head} {n}"), node.rect()));
            }
        }
    }
    out
}

/// One line per frame: how many rects changed width or left edge, and
/// the distinct vertical shifts, both against the frame before the read.
fn spike_diff(was: &[(String, egui::Rect)], now: &[(String, egui::Rect)]) -> String {
    let mut resized = Vec::new();
    let mut dys = std::collections::BTreeSet::new();
    for ((name, a), (_, b)) in was.iter().zip(now) {
        if (a.width() - b.width()).abs() > 0.01
            || (a.height() - b.height()).abs() > 0.01
            || (a.left() - b.left()).abs() > 0.01
        {
            resized.push(name.clone());
        }
        #[allow(clippy::cast_possible_truncation)]
        dys.insert(((b.top() - a.top()) * 10.0).round() as i64);
    }
    let dys: Vec<f64> = dys.iter().map(|d| *d as f64 / 10.0).collect();
    format!("n {}/{} resized {} dy {dys:?}", now.len(), was.len(), resized.len())
}

#[test]
fn spike_landing_frames() {
    use switchboard::ports::transcript::{Activity, ActivityKind};
    let act = |kind, line: &str| Activity {
        kind,
        line: line.to_owned(),
        at: None,
        error: false,
        detail: None,
        text: (kind == ActivityKind::Text).then(|| line.to_owned()),
    };
    let tool = |c: &mut Conversation| {
        let t = c.turns.last_mut().unwrap();
        t.activity.push(act(ActivityKind::Tool, "Bash: cargo test"));
        t.tools += 1;
    };
    let moved = |c: &mut Conversation| {
        let t = c.turns.last_mut().unwrap();
        let text = std::mem::take(&mut t.final_text);
        t.activity.push(act(ActivityKind::Text, &text));
        t.activity.push(act(ActivityKind::Tool, "Bash: ls"));
        t.tools += 1;
    };
    let links = |c: &mut Conversation| {
        c.turns.last_mut().unwrap().final_text =
            "see src/lib.rs:3 and README.md, then a second paragraph.\n\nDone.".to_owned();
    };
    let next = |c: &mut Conversation| {
        c.turns.push(Turn {
            n: 13,
            user: "go on".to_owned(),
            ..Turn::default()
        });
    };
    let changes: [(&str, &dyn Fn(&mut Conversation)); 4] =
        [("tool", &tool), ("moved", &moved), ("links", &links), ("turn", &next)];
    for width in [760.0, 1200.0] {
        for scrolled in [false, true] {
            for expanded in [false, true] {
                let mut c = spike_base();
                let transcripts = FakeTranscripts::with(c.clone());
                let (mut h, _, id) = long_session(&transcripts);
                h.set_size(egui::vec2(width, 900.0));
                h.state_mut().ui_state.expand_activity = expanded;
                h.state_mut().dispatch(AppAction::ShowSession(id));
                h.state_mut().poll_now();
                h.run_steps(6);
                if scrolled {
                    scroll_up(&mut h);
                }
                for (name, change) in &changes {
                    h.run_steps(6);
                    let was = spike_rects(&h);
                    change(&mut c);
                    transcripts.hold();
                    transcripts.set(Some(c.clone()));
                    h.state_mut().poll_now();
                    h.run_steps(2);
                    assert!(h.state().conversations.is_reading(id), "read held");
                    println!("w{width} up={scrolled} open={expanded} {name}");
                    println!("  held   {}", spike_diff(&was, &spike_rects(&h)));
                    transcripts.release();
                    std::thread::sleep(Duration::from_millis(300));
                    for frame in 1..=5 {
                        h.run_steps(1);
                        println!(
                            "  frame{frame} {} reading={}",
                            spike_diff(&was, &spike_rects(&h)),
                            h.state().conversations.is_reading(id)
                        );
                    }
                }
            }
        }
    }
}

/// How long the app asks egui to wait before the frame after the one a
/// read lands on, which is the frame that scrolls to the new end.
#[test]
fn spike_landing_repaint() {
    let mut c = spike_base();
    let transcripts = FakeTranscripts::with(c.clone());
    let (mut h, _, id) = long_session(&transcripts);
    h.state_mut().dispatch(AppAction::ShowSession(id));
    h.state_mut().poll_now();
    h.run_steps(6);
    c.turns.last_mut().unwrap().final_text.push_str(&"\n\nOne more paragraph.".repeat(3));
    transcripts.hold();
    transcripts.set(Some(c));
    h.state_mut().poll_now();
    h.run_steps(2);
    let was = spike_rects(&h);
    transcripts.release();
    std::thread::sleep(Duration::from_millis(300));
    for frame in 1..=3 {
        h.run_steps(1);
        let delay = h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        println!("frame{frame} {} next repaint in {delay:?}", spike_diff(&was, &spike_rects(&h)));
    }
}
