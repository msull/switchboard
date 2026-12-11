//! Mimics Switchboard's window set: a root made `with_transparent(true)` with a
//! fully transparent clear colour and an opaque panel fill, a borderless
//! transparent always-on-top overlay (the caption's builder), and a decorated
//! pop-out whose builder sets no transparency.
//! SPIKE_MODE = current | cmd (ViewportCommand::Transparent(false) on ROOT)
//!            | native (NSWindow setOpaque(true) + setBackgroundColor(palette bg))
//!            | native_bg (only setBackgroundColor(palette bg), stays non-opaque)
//!            | cmd1 (same command, sent on the very first frame)
//! SPIKE_THEME = light | dark;  SPIKE_FLIP=1 flips it at frame 25 (a live Auto/Light/Dark switch)
use eframe::egui::{self, Color32, ViewportBuilder, ViewportCommand, ViewportId};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

struct Spike {
    mode: String,
    dark: bool,
    n: u32,
    flip: bool,
}

fn bg(dark: bool) -> Color32 {
    // Switchboard's palette `bg`: src/ui/theme.rs LIGHT / DARK.
    if dark { Color32::from_rgb(0x20, 0x1e, 0x1d) } else { Color32::from_rgb(0xf3, 0xf2, 0xf2) }
}

#[allow(unsafe_code)]
fn native(frame: &eframe::Frame, dark: bool, opaque: bool) {
    use objc2_app_kit::{NSColor, NSView};
    let Ok(h) = frame.window_handle() else { return };
    let RawWindowHandle::AppKit(a) = h.as_raw() else { return };
    let view: &NSView = unsafe { a.ns_view.cast::<NSView>().as_ref() };
    let Some(w) = view.window() else { return };
    let c = if dark { (0x20, 0x1e, 0x1d) } else { (0xf3, 0xf2, 0xf2) };
    let col = NSColor::colorWithSRGBRed_green_blue_alpha(
        c.0 as f64 / 255.0, c.1 as f64 / 255.0, c.2 as f64 / 255.0, 1.0);
    if opaque { w.setOpaque(true); }
    w.setBackgroundColor(Some(&col));
}

impl eframe::App for Spike {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] { [0.0; 4] }
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.n += 1;
        if self.flip && self.n == 25 { self.dark = !self.dark; }
        ctx.set_theme(if self.dark { egui::ThemePreference::Dark } else { egui::ThemePreference::Light });
        match (self.mode.as_str(), self.n) {
            ("cmd", 3) | ("cmd1", 1) => ctx.send_viewport_cmd(ViewportCommand::Transparent(false)),
            ("native", 3) => native(frame, self.dark, true),
            ("native_bg", 3) => native(frame, self.dark, false),
            _ => {}
        }
        let fill = bg(self.dark);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(fill)).show(ui, |ui| {
            ui.label(format!("root, mode {}", self.mode));
        });
        // Caption-like overlay: the promptbox crate's builder, verbatim flags.
        ctx.show_viewport_immediate(
            ViewportId::from_hash_of("caption-overlay"),
            ViewportBuilder::default().with_title("Captions").with_decorations(false)
                .with_transparent(true).with_has_shadow(false).with_always_on_top()
                .with_mouse_passthrough(true).with_active(false).with_taskbar(false)
                .with_resizable(false).with_inner_size([420.0, 140.0]).with_position([900.0, 400.0]),
            |ctx, _| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    let r = ui.max_rect().shrink(30.0);
                    ui.painter().rect_filled(r, 12.0, Color32::from_black_alpha(150));
                });
            },
        );
        // Pop-out: decorated, no transparency in its own builder.
        ctx.show_viewport_immediate(
            ViewportId::from_hash_of("popout"),
            ViewportBuilder::default().with_title("Popout").with_inner_size([500.0, 300.0])
                .with_position([100.0, 560.0]),
            |ctx, _| {
                egui::CentralPanel::default().frame(egui::Frame::new().fill(fill))
                    .show(ctx, |ui| { ui.label("popout"); });
            },
        );
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}

fn main() -> eframe::Result {
    let mode = std::env::var("SPIKE_MODE").unwrap_or("current".into());
    let dark = std::env::var("SPIKE_THEME").is_ok_and(|t| t == "dark");
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default().with_title("Root").with_inner_size([700.0, 400.0])
            .with_position([100.0, 100.0]).with_transparent(true),
        ..Default::default()
    };
    eframe::run_native("titlebar-opaque", options,
        Box::new(move |_| Ok(Box::new(Spike { mode, dark, n: 0, flip: std::env::var("SPIKE_FLIP").is_ok() }))))
}
