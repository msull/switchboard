//! The Paired hosts dialog: the Macs this one paired with as a read
//! device, so a standing agent can wait on a ticket that runs there.
//! Remote devices is the serving side; this is the other. Every change
//! is an action, and what the core knows is read back each frame.

use egui::{Context, RichText, Ui};
use uuid::Uuid;

use super::{DrawCtx, GAP, cards::since_text, remote::short_hash, theme};
use crate::core::AppAction;
use crate::core::paired_hosts::PairFlow;
use crate::ports::paired_hosts::PairedHost;
use crate::ports::remote::Scope;

/// What the dialog edits between frames.
#[derive(Debug, Default)]
pub struct HostsDraft {
    pub addresses: String,
    pub code: String,
    /// The pairing whose Remove asks for a second click.
    pub confirm_remove: Option<Uuid>,
}

const DIALOG_WIDTH: f32 = 620.0;

/// What a `control` grant says: the host was too old to grant less.
pub const CONTROL_GRANT: &str =
    "control (this host is too old to grant less; Switchboard only reads)";

pub fn show(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(mut draft) = cx.state.hosts_dialog.take() else {
        return;
    };
    let mut keep = true;
    egui::Window::new("")
        .id(egui::Id::unique("paired-hosts"))
        .title_bar(false)
        .collapsible(false)
        .resizable(true)
        .default_width(DIALOG_WIDTH)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            let screen = ctx.content_rect().width();
            ui.set_max_width((screen - 80.0).clamp(320.0, DIALOG_WIDTH));
            ui.spacing_mut().item_spacing = egui::vec2(GAP, GAP);
            ui.label(RichText::new("Paired hosts").text_style(theme::brand()));
            ui.label(theme::meta_text(
                ui,
                "Other Macs whose Dispatch tickets a standing agent here may wait on (switchboard-item wait --host <name>). This Mac only reads them.",
            ));
            ui.add_space(8.0);
            pairings(cx, ui, &mut draft);
            ui.add_space(8.0);
            pair_form(cx, ui, &mut draft);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if theme::ghost_muted(ui, "Close").clicked() {
                    keep = false;
                }
            });
        });
    if keep {
        cx.state.hosts_dialog = Some(draft);
    }
}

fn pairings(cx: &mut DrawCtx<'_>, ui: &mut Ui, draft: &mut HostsDraft) {
    theme::section(ui, "Paired");
    let Some(hosts) = cx.core.paired_hosts().map(<[PairedHost]>::to_vec) else {
        ui.label(theme::meta_text(
            ui,
            "The paired hosts file could not be read; see the notice. Nothing is written over it.",
        ));
        return;
    };
    if hosts.is_empty() {
        ui.label(theme::meta_text(ui, "No host is paired."));
        return;
    }
    for host in hosts {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&host.name).strong());
            ui.label(theme::meta_text(ui, host.addresses.join(", ")));
            ui.label(theme::meta_text(
                ui,
                match host.scope {
                    Scope::Read => "read",
                    Scope::Control => CONTROL_GRANT,
                },
            ));
            ui.label(theme::meta_text(
                ui,
                format!("paired {}", since_text(host.paired)),
            ));
        });
        ui.label(theme::meta_text(ui, cx.core.paired_host_standing(&host)));
        ui.horizontal(|ui| {
            if draft.confirm_remove == Some(host.server_id) {
                ui.label(theme::meta_text(
                    ui,
                    format!(
                        "Remove ends every ticket wait on {}. The other Mac still lists this one under Remote devices until it is revoked there.",
                        host.name
                    ),
                ));
                if theme::primary(ui, "Remove and end its waits").clicked() {
                    cx.dispatch(AppAction::RemoveHostPairing(host.server_id));
                    draft.confirm_remove = None;
                }
                if theme::ghost_muted(ui, "Keep").clicked() {
                    draft.confirm_remove = None;
                }
            } else if theme::ghost_muted(ui, "Remove pairing")
                .on_hover_text("Forget this pairing and end the waits on it")
                .clicked()
            {
                draft.confirm_remove = Some(host.server_id);
            }
        });
        ui.add_space(4.0);
    }
}

fn pair_form(cx: &mut DrawCtx<'_>, ui: &mut Ui, draft: &mut HostsDraft) {
    theme::section(ui, "Pair a host");
    let p = theme::palette(ui);
    ui.label(
        RichText::new(
            "On the other Mac, open Remote devices, turn on \"Allow devices on the local network\" and allow pairing. A .local name is better than an IP address, which can move to another machine.",
        )
        .small()
        .color(p.n600),
    );
    let flow = cx.core.pair_flow().clone();
    ui.horizontal(|ui| {
        let id = ui.label("Address").id;
        ui.add(
            egui::TextEdit::singleline(&mut draft.addresses)
                .hint_text("studio.local (port 43187 unless given)")
                .desired_width(320.0),
        )
        .labelled_by(id);
        let busy = matches!(flow, PairFlow::LookingUp | PairFlow::Pairing(_));
        if ui
            .add_enabled(!busy, egui::Button::new("Look up"))
            .clicked()
        {
            cx.dispatch(AppAction::LookUpHost {
                addresses: draft.addresses.clone(),
            });
        }
    });
    match flow {
        PairFlow::Idle => {}
        PairFlow::LookingUp => {
            ui.label(theme::meta_text(ui, "Looking up…"));
        }
        PairFlow::Found(found) | PairFlow::Pairing(found) => {
            ui.label(format!(
                "{} — key {}",
                found.name,
                short_hash(&found.spki_sha256)
            ));
            ui.label(theme::meta_text(
                ui,
                "Compare the key with the one the other Mac's Remote devices dialog shows. Pair only if they match.",
            ));
            if !found.pairing_open {
                ui.label(theme::meta_text(
                    ui,
                    "Pairing is not open on that Mac yet; allow pairing there first.",
                ));
            }
            ui.horizontal(|ui| {
                let id = ui.label("Code").id;
                ui.add(
                    egui::TextEdit::singleline(&mut draft.code)
                        .hint_text("the code it shows")
                        .desired_width(140.0),
                )
                .labelled_by(id);
                if theme::primary(ui, "Key matches, pair").clicked() {
                    cx.dispatch(AppAction::PairHost {
                        code: draft.code.clone(),
                    });
                    draft.code.clear();
                }
            });
        }
        PairFlow::Failed(why) => {
            ui.label(RichText::new(why).color(p.accent_2_text));
        }
        PairFlow::Paired(name) => {
            ui.label(theme::meta_text(ui, format!("Paired with {name}.")));
        }
    }
}
