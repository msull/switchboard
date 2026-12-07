//! The local network notice: a toast in the main window, a button in
//! the Settings menu while there is a finding, and the dialog both
//! open. The words are the core's (`AppCore::lan_lines`); this only
//! draws them.

use egui::{Context, RichText, Ui};

use super::{DrawCtx, theme};
use crate::core::AppAction;

/// The dialog's width: its paragraphs read as short ones.
const DIALOG_WIDTH: f32 = 520.0;

/// The toast's row, inside the toasts' area, while the core has one.
pub fn toast(cx: &mut DrawCtx<'_>, ui: &mut Ui, text: &str) {
    let p = theme::palette(ui);
    egui::Frame::new()
        .fill(p.surface)
        .corner_radius(2)
        .shadow(ui.visuals().popup_shadow)
        .inner_margin(egui::Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(text).text_style(theme::meta()));
                if theme::ghost(ui, "What to do…").clicked() {
                    cx.state.lan_dialog = true;
                }
                if theme::ghost_muted(ui, "Dismiss")
                    .on_hover_text("Hide this until the next start; Settings still has it")
                    .clicked()
                {
                    cx.dispatch(AppAction::DismissLanNotice);
                }
            });
        });
}

/// "Local network…" in the Settings menu, while there is a finding,
/// dismissed or not.
pub fn settings_button(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    if cx.core.lan_finding().is_none() {
        return;
    }
    if theme::ghost(ui, "Local network…")
        .on_hover_text("Sessions may have lost local network access")
        .clicked()
    {
        cx.state.lan_dialog = true;
        ui.close();
    }
}

/// The dialog while `lan_dialog` is set; Escape and Close clear it, and
/// it closes itself when the finding ends.
pub fn show(cx: &mut DrawCtx<'_>, ctx: &Context) {
    if !cx.state.lan_dialog {
        return;
    }
    let lines = cx.core.lan_lines();
    if lines.is_empty() {
        cx.state.lan_dialog = false;
        return;
    }
    let mut keep = !ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    super::dialogs::dialog(ctx, "Local network", |ui| {
        let screen = ctx.content_rect().width();
        ui.set_max_width((screen - 80.0).clamp(320.0, DIALOG_WIDTH));
        for line in &lines {
            ui.add(egui::Label::new(line.as_str()).wrap());
        }
        ui.horizontal(|ui| {
            if theme::ghost_muted(ui, "Close").clicked() {
                keep = false;
            }
        });
    });
    cx.state.lan_dialog = keep;
}
