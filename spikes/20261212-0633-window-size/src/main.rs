//! A root window built like Switchboard's (min inner 600x400, transparent,
//! made opaque on frame 1) is sent size commands at fixed frames; the inner
//! and outer rects are printed in native points (egui points * zoom).
use eframe::egui::{self, Pos2, Vec2, ViewportBuilder, ViewportCommand as Cmd};
use objc2_app_kit::NSView;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[derive(Default)]
struct Spike {
    n: u32,
    last: String,
}

impl eframe::App for Spike {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.n += 1;
        let z = ctx.zoom_factor();
        let (inner, outer) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect));
        let f = |r: Option<egui::Rect>| {
            r.map_or("none".into(), |r| {
                let r = r * z;
                format!("{},{} {}x{}", r.min.x, r.min.y, r.width(), r.height())
            })
        };
        let now = format!("zoom {z} inner {} outer {}", f(inner), f(outer));
        if now != self.last {
            println!("  frame {:3}: {now}", self.n);
            self.last = now;
        }
        if self.n == 39 || self.n == 45 {
            min_size(frame, self.n);
        }
        let send = |label: &str, cmds: &[Cmd]| {
            println!("frame {:3} SEND {label}", self.n);
            for c in cmds {
                ctx.send_viewport_cmd(c.clone());
            }
        };
        match self.n {
            1 => send("Transparent(false)", &[Cmd::Transparent(false)]),
            20 => send("InnerSize 1512x912", &[Cmd::InnerSize(Vec2::new(1512.0, 912.0))]),
            40 => send("InnerSize 500x300 (below min 600x400)", &[Cmd::InnerSize(Vec2::new(500.0, 300.0))]),
            60 => send(
                "OuterPosition 0,0 then InnerSize 4000x3000 (over the display)",
                &[Cmd::OuterPosition(Pos2::ZERO), Cmd::InnerSize(Vec2::new(4000.0, 3000.0))],
            ),
            80 => send(
                "InnerSize 900x700 then InnerSize 1000x600 in one frame",
                &[Cmd::InnerSize(Vec2::new(900.0, 700.0)), Cmd::InnerSize(Vec2::new(1000.0, 600.0))],
            ),
            100 => {
                ctx.set_zoom_factor(1.5);
                send("set_zoom_factor(1.5) and InnerSize(800x500) in one frame", &[Cmd::InnerSize(Vec2::new(800.0, 500.0))]);
            }
            120 => send("InnerSize 800x500 at zoom 1.5", &[Cmd::InnerSize(Vec2::new(800.0, 500.0))]),
            140 => send("Close", &[Cmd::Close]),
            _ => {}
        }
        egui::CentralPanel::default().show(ui, |ui| {
            ui.label("window-size spike");
        });
        ctx.request_repaint();
    }
}

/// What AppKit holds as the window's minimum content size.
fn min_size(frame: &eframe::Frame, n: u32) {
    let Ok(h) = frame.window_handle() else { return };
    let RawWindowHandle::AppKit(a) = h.as_raw() else { return };
    // SAFETY: the handle's view is live for as long as the frame is drawn.
    let view: &NSView = unsafe { a.ns_view.cast::<NSView>().as_ref() };
    let Some(w) = view.window() else { return };
    let (m, size) = (w.contentMinSize(), view.frame().size);
    println!("frame {n:3} contentMinSize {}x{} content view {}x{}", m.width, m.height, size.width, size.height);
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("window-size spike")
            .with_min_inner_size([600.0, 400.0])
            .with_inner_size([700.0, 500.0])
            .with_position([100.0, 100.0])
            .with_transparent(true),
        ..Default::default()
    };
    eframe::run_native("window-size-spike", options, Box::new(|_| Ok(Box::<Spike>::default())))
}
