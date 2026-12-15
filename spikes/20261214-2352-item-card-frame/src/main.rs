//! Throwaway: rows like the items card's, each in an `egui::Frame` with no
//! `push_id`, with Switchboard's spacing and default egui fonts.
use egui::{Button, Frame, Key, Rect, Stroke, TextEdit, Ui, vec2};
use egui_kittest::{Harness, kittest::NodeT, kittest::Queryable};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Default)]
struct State {
    order: Vec<&'static str>,
    drafts: BTreeMap<&'static str, String>,
    fill_width: bool,
    cards: Vec<(f32, f32, f32, f32)>,
    ids: BTreeMap<&'static str, egui::Id>,
    list: f32,
    amended: bool,
}

fn row(ui: &mut Ui, st: &mut State, key: &'static str) {
    ui.horizontal_wrapped(|ui| {
        ui.strong(key);
        ui.label(format!("Title of {key}: merge the branch after the checks pass?"));
        let _ = ui.button("Show detail");
        if st.amended {
            ui.add(
                egui::Label::new(egui::RichText::new("amended since you last opened it").size(13.0))
                    .wrap_mode(egui::TextWrapMode::Extend),
            );
        }
    });
    ui.label("A body line that is long enough to wrap in a narrow pane.");
    ui.horizontal_wrapped(|ui| {
        let _ = ui.add(Button::new(format!("merge {key} (recommended)")));
        let _ = ui.button("hold");
        let _ = ui.button("other");
    });
    let id = ui.scope_id().with(("items-own", key));
    st.ids.insert(key, id);
    let draft = st.drafts.entry(key).or_default();
    ui.add(TextEdit::singleline(draft).id(id).desired_width(f32::INFINITY));
}

fn draw(ui: &mut Ui, st: &mut State) {
    // Switchboard's sizes from `theme::install` and the items card.
    ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
    ui.spacing_mut().button_padding = vec2(10.0, 5.0);
    ui.spacing_mut().interact_size = vec2(40.0, 26.0);
    ui.style_mut().text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
    ui.style_mut().text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(13.0));
    st.list = ui.available_width();
    st.cards.clear();
    for key in st.order.clone() {
        ui.add_space(4.0); // 8 pt wanted between cards: 4 + item_spacing 4
        let fill = st.fill_width;
        let r = Frame::new()
            .stroke(Stroke::new(1.0, ui.visuals().text_color()))
            .inner_margin(8.0)
            .show(ui, |ui| {
                if fill {
                    ui.set_min_width(ui.available_width());
                }
                row(ui, st, key);
            });
        let r: Rect = r.response.rect;
        st.cards.push((r.left(), r.top(), r.width(), r.bottom()));
    }
}

fn harness(width: f32, fill: bool, order: Vec<&'static str>) -> (Harness<'static>, Rc<RefCell<State>>) {
    let st = Rc::new(RefCell::new(State { order, fill_width: fill, ..State::default() }));
    let s = st.clone();
    let h = Harness::builder()
        .with_size(vec2(width, 900.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| draw(ui, &mut s.borrow_mut()));
    (h, st)
}

fn main() {
    // 1. Focus across a reorder.
    let (mut h, st) = harness(320.0, true, vec!["D1", "D2"]);
    h.run();
    let before = st.borrow().ids["D2"];
    h.ctx.memory_mut(|m| m.request_focus(before));
    h.run_steps(2);
    for (name, order) in [
        ("swapped", vec!["D2", "D1"]),
        ("row added above", vec!["D0", "D1", "D2"]),
        ("row removed above", vec!["D2"]),
    ] {
        st.borrow_mut().order = order;
        h.run_steps(3);
        let id = st.borrow().ids["D2"];
        let focused = h.ctx.memory(|m| m.focused());
        println!("focus, {name}: id unchanged={}, still focused={}", id == before, focused == Some(before));
    }
    h.key_press(Key::End);
    h.event(egui::Event::Text("typed".into()));
    h.run_steps(2);
    println!("focus, text typed after the moves landed in D2: {:?}", st.borrow().drafts["D2"]);

    // 2. Card widths and overflow. Widths: the list inside a 332 pt card
    // (332 - 28 = 304) and inside a 200 pt side pane less the card margin
    // (at most 172; 156 allows for the pane's own). The root `Ui` adds 8 a side.
    for width in [320.0_f32, 188.0, 172.0] {
        for fill in [false, true] {
            let (mut h, st) = harness(width, fill, vec!["D1", "D2"]);
            h.run_steps(3);
            let st = st.borrow();
            let widths: Vec<f32> = st.cards.iter().map(|c| c.2.round()).collect();
            let right = st.cards.iter().map(|c| c.0 + c.2).fold(0.0, f32::max);
            println!(
                "window {width}, set_min_width={fill}: list {:.0}, card widths {widths:?}, past the list by {:.0}, gap between cards {:.0}",
                st.list,
                (right - (st.cards[0].0 + st.list)).max(0.0),
                st.cards[1].1 - st.cards[0].3,
            );
            for label in ["merge D1 (recommended)", "Show detail"] {
                let r = h.query_all_by_label(label).next().expect("drawn").rect();
                println!("    '{label}': width {:.0}, height {:.0}", r.width(), r.height());
            }
        }
    }
    // 4. The title line's mark, which never wraps.
    for width in [320.0_f32, 188.0, 172.0] {
        let (mut h, st) = harness(width, true, vec!["D1", "D2"]);
        st.borrow_mut().amended = true;
        h.run_steps(3);
        let mark = h.query_all_by_label("amended since you last opened it").next().expect("mark").rect();
        let st = st.borrow();
        let c = st.cards[0];
        println!(
            "amended mark, window {width}: mark {:.0} wide, card {:.0} in a list of {:.0}",
            mark.width(),
            c.2,
            st.list,
        );
    }
    // 3. A short row shrinks the card unless the width is set.
    for fill in [false, true] {
        let mut h = Harness::builder().with_size(vec2(304.0, 200.0)).build_ui(move |ui| {
            let r = Frame::new().inner_margin(8.0).show(ui, |ui| {
                if fill {
                    ui.set_min_width(ui.available_width());
                }
                ui.label("Short");
            });
            ui.label(format!("card {:.0}", r.response.rect.width()));
        });
        h.run_steps(3);
        let found = h.query_by_label_contains("card ").expect("width label");
        println!("short row, set_min_width={fill}: {}", found.accesskit_node().value().unwrap_or_default());
    }
}
