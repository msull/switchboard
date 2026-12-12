
/// Spike: where the card's action row lands at each card width.
#[test]
fn spike_footer_rects() {
    for answered in [true, false] {
        for units in [7u32, 8, 9, 10, 11, 12, 13] {
            let (mut harness, ids) = harness();
            let id = seed_claude(&mut harness, &ids);
            harness.state_mut().core_mut_for_seeding().dispatch(
                AppAction::NewWorkingSet {
                    name: None,
                    clone_of: None,
                    with: Some(PinTarget::Session(id)),
                    columns: 40,
                },
                switchboard::core::Clock::at(1),
            );
            let set = first_set(&harness);
            harness.state_mut().core_mut_for_seeding().dispatch(
                AppAction::PlacePin {
                    set,
                    target: PinTarget::Session(id),
                    rect: switchboard::core::GridRect { x: 0, y: 0, w: units, h: 11 },
                },
                switchboard::core::Clock::at(2),
            );
            harness.set_size(egui::vec2(1512.0, 944.0));
            showing(&mut harness, View::WorkingSet(set));
            if answered {
                harness.state_mut().conversations.seed(id, two_turns());
            }
            seed_ask(&mut harness, id, "which schema should the migration use?");
            harness.run_steps(4);
            let open = harness.get_by_label("Open").rect();
            let left = open.left() - 14.0;
            let width = units as f32 * 34.0 - 8.0;
            print!("units={units} card_w={width} answered={answered} |");
            for label in ["Open", "Kill", "Dismiss question", "View", "Terminal", "Line to send"] {
                if let Some(n) = harness.query_by_label(label) {
                    let r = n.rect();
                    print!(
                        " {label}: x {:.0}..{:.0} y {:.0}..{:.0};",
                        r.left() - left,
                        r.right() - left,
                        r.top() - open.top(),
                        r.bottom() - open.top()
                    );
                }
            }
            println!();
        }
    }
}

/// Spike: the card's bottom edge, the board card's row, and a stopped
/// rule-set card's row.
#[test]
fn spike_footer_edges() {
    let (mut harness, ids) = harness();
    let id = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(id, two_turns());
    seed_ask(&mut harness, id, "which schema should the migration use?");
    // Board: sweep window widths for the narrowest card that shows the ask.
    for width in [900.0_f32, 1100.0, 1300.0, 1512.0] {
        harness.set_size(egui::vec2(width, 944.0));
        showing(&mut harness, View::Board(ids.beta));
        harness.run_steps(4);
        if let (Some(o), Some(d)) = (
            harness.query_by_label("Open"),
            harness.query_by_label("Dismiss question"),
        ) {
            println!(
                "units=board window={width} row_w={:.0}",
                d.rect().right() - o.rect().left()
            );
        }
    }
    // A working set's card: the painted rectangle that holds the row.
    harness.state_mut().core_mut_for_seeding().dispatch(
        AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(PinTarget::Session(id)),
            columns: 40,
        },
        switchboard::core::Clock::at(1),
    );
    let set = first_set(&harness);
    harness.state_mut().core_mut_for_seeding().dispatch(
        AppAction::PlacePin {
            set,
            target: PinTarget::Session(id),
            rect: switchboard::core::GridRect { x: 0, y: 0, w: 7, h: 11 },
        },
        switchboard::core::Clock::at(2),
    );
    harness.set_size(egui::vec2(1512.0, 944.0));
    showing(&mut harness, View::WorkingSet(set));
    harness.run_steps(4);
    let open = harness.get_by_label("Open").rect();
    for shape in &harness.output().shapes {
        if let egui::Shape::Rect(r) = &shape.shape
            && r.rect.contains(open.center())
            && r.rect.width() < 320.0
        {
            println!(
                "units=7 frame below Open.top {:.0} width {:.0}; clip below {:.0}",
                r.rect.bottom() - open.top(),
                r.rect.width(),
                shape.clip_rect.bottom() - open.top()
            );
        }
    }
}

/// Spike: a stopped session's card on a rule set, at the smallest and the
/// usual card scale.
#[test]
fn spike_footer_rule() {
    for scale in [90u32, 100] {
        let (mut harness, ids) = harness();
        let (set, id) = recent_set_of_one(&mut harness, &ids);
        harness.state_mut().conversations.seed(id, two_turns());
        let core = harness.state_mut().core_mut_for_seeding();
        let workspaces = core.workspaces().to_vec();
        core.seed(
            workspaces,
            vec![HostStatus {
                id: HostId(id.host_name()),
                liveness: Liveness::Exited { code: Some(0) },
                cwd: None,
                last_activity: Some(SystemTime::now()),
                title: None,
            }],
        );
        core.dispatch(
            AppAction::SetRuleCardScale { set, scale },
            switchboard::core::Clock::at(2),
        );
        harness.run_steps(4);
        print!("units=rule scale={scale} members={} |", harness.state().core().rule_members(set).len());
        let first = harness.query_by_label("Return").map(|n| n.rect().left());
        for label in ["Return", "Remove", "Dismiss", "View", "Terminal", "Line to send"] {
            for n in harness.query_all_by_label(label) {
                let r = n.rect();
                let left = first.unwrap_or(0.0) - 14.0;
                print!(" {label}: x {:.0}..{:.0};", r.left() - left, r.right() - left);
            }
        }
        println!();
    }
}
