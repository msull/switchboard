use egui::{Key, Modifiers, Sense, ViewportBuilder, ViewportId, accesskit::Role};
use egui_kittest::{Harness, kittest::Queryable as _};

#[derive(Default)]
struct Seen {
    class: String,
    viewport_is_root: bool,
    width: f32,
    height: f32,
    dragged: f32,
    drag_stops: u32,
    clicked: bool,
    main_took_chord: bool,
    child_took_chord: bool,
    main_takes: bool,
}

fn app(ui: &mut egui::Ui, s: &mut Seen) {
    let ctx = ui.ctx().clone();
    if s.main_takes {
        s.main_took_chord |=
            ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::H));
    }
    egui::CentralPanel::default().show(ui, |ui| {
        ui.label("main page");
    });
    let builder = ViewportBuilder::default()
        .with_title("pop-out")
        .with_inner_size([1100.0, 780.0]);
    ctx.show_viewport_immediate(ViewportId::from_hash_of("popout"), builder, |ui, class| {
        s.class = if class == egui::ViewportClass::EmbeddedWindow {
            "EmbeddedWindow".into()
        } else {
            "other".into()
        };
        s.viewport_is_root = ui.ctx().viewport_id() == ViewportId::ROOT;
        s.child_took_chord |= ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::H));
        egui::CentralPanel::default().show(ui, |ui| {
            s.width = ui.available_width();
            s.height = ui.available_height();
            let area = ui.available_rect_before_wrap();
            let bar = egui::Rect::from_min_size(
                area.min + egui::vec2(200.0, 40.0),
                egui::vec2(8.0, 200.0),
            );
            let r = ui.interact(bar, ui.scope_id().with("bar"), Sense::drag());
            r.widget_info(|| {
                egui::WidgetInfo::labeled(Role::Splitter, true, "Resize left pane")
            });
            if r.dragged() {
                s.dragged += r.drag_delta().x;
            }
            if r.drag_stopped() {
                s.drag_stops += 1;
            }
            if ui.button("a link").clicked() {
                s.clicked = true;
            }
        });
    });
}

fn run(size: [f32; 2], main_takes: bool) {
    let mut h = Harness::builder().with_size(size).build_ui_state(
        app,
        Seen {
            main_takes,
            ..Seen::default()
        },
    );
    h.run_steps(3);
    println!(
        "harness {size:?}: embed_viewports={} class={} child_viewport_is_root={} page={}x{}",
        h.ctx.embed_viewports(),
        h.state().class,
        h.state().viewport_is_root,
        h.state().width,
        h.state().height
    );
    let main = h.get_by_label("main page").rect();
    let link = h.get_by_label("a link").rect();
    println!("  main label {main:?}\n  child button {link:?}");
    h.get_by_label("a link").click();
    h.run_steps(2);
    let before = h.get_by_label("Resize left pane").rect();
    let from = before.center();
    let to = from + egui::vec2(100.0, 0.0);
    h.drag_at(from);
    h.run_steps(1);
    h.hover_at(to);
    h.run_steps(1);
    h.drop_at(to);
    h.run_steps(2);
    let after = h.get_by_label("Resize left pane").rect();
    println!(
        "  clicked={} dragged={} drag_stops={} window_moved={}",
        h.state().clicked,
        h.state().dragged,
        h.state().drag_stops,
        before != after
    );
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::H);
    h.run_steps(2);
    println!(
        "  main_takes={main_takes}: main_took_chord={} child_took_chord={}",
        h.state().main_took_chord,
        h.state().child_took_chord
    );
}

#[test]
fn what_the_harness_draws() {
    run([1600.0, 1000.0], false);
    run([1600.0, 1000.0], true);
    run([800.0, 600.0], false);
}
