
// ---- spike: header row widths (appended to a copy of tests/ui.rs) ----

const SPIKE_ACTIONS: [&str; 14] = [
    "Open in terminal", "Return", "Stop agent", "Undo discard", "Review plan", "Restart",
    "Instructions", "Kill", "Working sets", "▶ Run", "▶ Start", "Stop", "Pop out", "Back",
];

/// Every labelled node on the header's row, right of the rail, left to right.
fn spike_row(h: &Harness<'static, SwitchboardApp>, name: &str) -> Vec<(String, f32, f32)> {
    let mid = h
        .query_all_by_label(name)
        .map(|n| n.rect())
        .filter(|r| r.left() > 200.0)
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .expect("title")
        .center()
        .y;
    let mut out = Vec::new();
    let mut stack = vec![h.root()];
    while let Some(n) = stack.pop() {
        let node = n.accesskit_node();
        let label = node.label().or_else(|| node.value()).unwrap_or_default();
        if node.raw_bounds().is_some() && !label.is_empty() {
            let r = n.rect();
            if (r.center().y - mid).abs() < 6.0 && r.left() > 200.0 && r.height() < 40.0 {
                out.push((label, r.left(), r.right()));
            }
        }
        stack.extend(n.children());
    }
    out.sort_by(|a, b| a.1.total_cmp(&b.1));
    out
}

fn spike_scene(kind: &str) {
    let (mut harness, ids) = harness();
    let claude = seed_claude(&mut harness, &ids);
    harness.state_mut().conversations.seed(claude, two_turns());
    let (id, name) = match kind {
        "codex" => (ids.agent, "codex-agent"),
        "command" => (ids.build, "build"),
        "service" => (ids.deploy, "deploy"),
        "shell" => (ids.server, "server"),
        _ => (claude, "claude-agent"),
    };
    if kind == "standing-all" {
        let core = harness.state_mut().core_mut_for_seeding();
        let mut ws = core.workspaces().to_vec();
        for s in ws.iter_mut().flat_map(|w| w.sessions.iter_mut()).filter(|s| s.id == claude) {
            s.standing = Some(switchboard::core::Standing::default());
            s.discard = Some(switchboard::core::Discarded {
                previous: s.resume.clone().unwrap(),
                before: 99,
                prompt: "p".into(),
            });
        }
        let host = vec![HostStatus {
            id: HostId(claude.host_name()),
            liveness: Liveness::Running { pid: 43, command: "claude".into() },
            cwd: None,
            last_activity: None,
            title: None,
        }];
        core.seed(ws, host);
    }
    if kind == "claude-plain-box" {
        plain_message_box(&mut harness);
    }
    harness.set_size(egui::vec2(3000.0, 982.0));
    showing(&mut harness, View::Session(id));
    harness.run_steps(4);
    let row = spike_row(&harness, name);
    let first = row.iter().position(|n| SPIKE_ACTIONS.contains(&n.0.as_str())).expect("an action");
    let (title, right) = row.split_at(first);
    let left = title.first().unwrap().1;
    let end = right.iter().map(|n| n.2).fold(0.0, f32::max);
    let title_end = title.iter().map(|n| n.2).fold(0.0, f32::max);
    let name_w = title.iter().find(|n| n.0 == name).map_or(0.0, |n| n.2 - n.1);
    let right_w = end - right[0].1;
    let extras = title_end - left - name_w;
    eprintln!("== {kind}: right group {right_w:.0}, title extras {extras:.0}, name {name_w:.0}");
    eprintln!("   needed with the name at 120 pt: {:.0}; with the name whole: {:.0}",
        extras + 120.0 + 10.0 + right_w, extras + name_w + 10.0 + right_w);
    for n in &row {
        eprintln!("     {:7.1}..{:7.1} {}", n.1, n.2, n.0);
    }
}

#[test]
fn spike_header_widths() {
    for kind in ["standing-all", "claude", "claude-plain-box", "codex", "command", "service", "shell"] {
        spike_scene(kind);
    }
}

/// The width the header's `Ui` gets, as the columns report it.
#[test]
fn spike_available() {
    for (w, h) in [(1512.0, 982.0), (1512.0, 944.0), (1728.0, 1117.0)] {
        let (mut harness, ids) = harness();
        let claude = seed_claude(&mut harness, &ids);
        harness.set_size(egui::vec2(w, h));
        showing(&mut harness, View::Session(claude));
        harness.run_steps(4);
        let page = harness.state().core().pane_width(switchboard::core::PaneHolder::Session(claude));
        let core = harness.state_mut().core_mut_for_seeding();
        core.dispatch(
            AppAction::NewWorkingSet { name: None, clone_of: None, with: Some(PinTarget::Session(claude)), columns: 30 },
            switchboard::core::Clock::at(1),
        );
        let set = core.working_sets()[0].id;
        core.dispatch(
            AppAction::SetSetLayout { set, layout: switchboard::core::SetLayout::Carousel },
            switchboard::core::Clock::at(2),
        );
        showing(&mut harness, View::WorkingSet(set));
        harness.run_steps(4);
        let card = harness.state().core().pane_width(switchboard::core::PaneHolder::Set(set));
        eprintln!("window {w}x{h}: session page header {page}, carousel card header {card}");
    }
}

/// Can the buttons be measured in the same frame, and what does it leave behind?
#[test]
fn spike_same_frame_measure() {
    use std::cell::RefCell;
    use switchboard::ui::theme;
    let seen: std::rc::Rc<RefCell<String>> = std::rc::Rc::default();
    let out = seen.clone();
    let mut installed = false;
    let mut h = Harness::builder().with_size(egui::vec2(900.0, 200.0)).build_ui(move |ui| {
        if !installed {
            theme::install(ui.ctx());
            installed = true;
            return;
        }
        let row = |ui: &mut egui::Ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
            let a = theme::ghost(ui, "Alpha").rect.width();
            let b = theme::ghost_muted(ui, "Alpha").rect.width();
            let c = theme::secondary(ui, "Alpha").rect.width();
            let d = ui.add_enabled_ui(false, |ui| theme::ghost_muted(ui, "Alpha").rect.width()).inner;
            (a, b, c, d)
        };
        let before = ui.cursor();
        let mut probe = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("probe")
                .sizing_pass()
                .invisible()
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let w = row(&mut probe);
        let probe_w = probe.min_rect().width();
        let moved = ui.cursor() != before;
        let real = ui.horizontal(|ui| (row(ui), ui.min_rect().width()));
        let font = egui::TextStyle::Button.resolve(ui.style());
        let text = ui.painter().layout_no_wrap("Alpha".into(), font, egui::Color32::BLACK).size().x;
        let body = egui::TextStyle::Body.resolve(ui.style());
        let body = ui.painter().layout_no_wrap("Alpha".into(), body, egui::Color32::BLACK).size().x;
        *out.borrow_mut() = format!(
            "probe each {w:?} row {probe_w}; real each {:?} row {}; Button-style text {text}, Body-style text {body}; parent cursor moved by probe: {moved}",
            real.inner.0, real.inner.1
        );
    });
    h.run_steps(3);
    eprintln!("{}", seen.borrow());
    eprintln!("accesskit nodes labelled Alpha: {} (4 drawn for real)", h.query_all_by_label("Alpha").count());
}
