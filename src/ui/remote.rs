//! The Remote devices dialog: who this host is to a device, where it
//! listens, the pairing window with its QR code, and the devices paired
//! so far with their scope and a Revoke. Nothing here decides anything:
//! every change is an action, and the host's state is read back from
//! the core each frame.

use egui::{Context, RichText, Ui};

use super::{DrawCtx, GAP, cards::since_text, theme};
use crate::adapters::remote;
use crate::core::remote::{invite_address, invite_url};
use crate::core::{AppAction, AppCore, PAIRING_ATTEMPTS, RemoteKeyProblem};
use crate::ports::remote::Scope;

/// What the dialog edits between frames: the name and port fields, the
/// scope the next pairing grants, and the QR image for the open code.
pub struct RemoteDraft {
    pub name: String,
    pub port: String,
    pub scope: Scope,
    /// The window about to open pairs an orchestrating agent.
    pub agent: bool,
    /// "New identity…" was clicked and waits for its confirmation.
    pub confirm_new_identity: bool,
    /// The QR texture for the payload it encodes.
    qr: Option<(String, egui::TextureHandle)>,
}

impl RemoteDraft {
    #[must_use]
    pub fn open(core: &AppCore) -> Self {
        let identity = core.identity();
        Self {
            name: identity.map(|i| i.server_name.clone()).unwrap_or_default(),
            port: identity
                .map(|i| i.listen.port.to_string())
                .unwrap_or_default(),
            scope: Scope::Read,
            agent: false,
            confirm_new_identity: false,
            qr: None,
        }
    }
}

/// The dialog's width: the QR and the device rows fit it.
const DIALOG_WIDTH: f32 = 620.0;
/// Pixels per QR module; the quiet zone is the standard four.
const QR_SCALE: usize = 4;
const QR_QUIET: usize = 4;

pub fn show(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(mut draft) = cx.state.remote_dialog.take() else {
        return;
    };
    let mut keep = true;
    egui::Window::new("")
        .id(egui::Id::unique("remote-devices"))
        .title_bar(false)
        .collapsible(false)
        .resizable(true)
        .default_width(DIALOG_WIDTH)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            let screen = ctx.content_rect().width();
            ui.set_max_width((screen - 80.0).clamp(320.0, DIALOG_WIDTH));
            ui.spacing_mut().item_spacing = egui::vec2(GAP, GAP);
            ui.label(RichText::new("Remote devices").text_style(theme::brand()));
            ui.add_space(8.0);
            host(cx, ui, &mut draft);
            ui.add_space(8.0);
            pairing(cx, ui, &mut draft);
            ui.add_space(8.0);
            devices(cx, ui);
            ui.add_space(8.0);
            let p = theme::palette(ui);
            ui.label(
                RichText::new(
                    "What a device reads is redacted: the values of a project's secret variables and of its granted sets are replaced by their names. A secret pasted into a prompt, or printed by a tool, that Switchboard never held is not found.",
                )
                .small()
                .color(p.n600),
            );
            ui.label(
                RichText::new(
                    "A browser cannot pin this Mac's key. It warns about the certificate, and going past the warning is the trust step: do it only if the address is this Mac's, and pair a browser only on a network you trust. The code works once.",
                )
                .small()
                .color(p.n600),
            );
            ui.horizontal(|ui| {
                if theme::ghost_muted(ui, "Close").clicked() {
                    keep = false;
                }
            });
        });
    if keep {
        cx.state.remote_dialog = Some(draft);
    }
}

/// This host: its name, id and key, and where it listens.
fn host(cx: &mut DrawCtx<'_>, ui: &mut Ui, draft: &mut RemoteDraft) {
    theme::section(ui, "This Mac");
    let Some(identity) = cx.core.identity().cloned() else {
        ui.label("The host has no identity yet; see the log.");
        return;
    };
    ui.horizontal(|ui| {
        let id = ui.label("Name").id;
        let field = ui
            .add(egui::TextEdit::singleline(&mut draft.name).desired_width(240.0))
            .labelled_by(id);
        if field.lost_focus() && draft.name.trim() != identity.server_name {
            cx.dispatch(AppAction::SetServerName(draft.name.clone()));
        }
    });
    ui.label(theme::meta_text(ui, format!("Id {}", identity.server_id)));
    ui.label(theme::meta_text(
        ui,
        format!("Key {}", short_hash(&identity.spki_sha256)),
    ));
    key_problem(cx, ui, draft);
    ui.horizontal(|ui| {
        let mut lan = identity.listen.lan;
        if ui
            .checkbox(&mut lan, "Allow devices on the local network")
            .on_hover_text("Off, the port answers this Mac alone; on, it listens on every interface and only paired devices get past /info")
            .changed()
        {
            cx.dispatch(AppAction::SetRemoteListen {
                lan,
                port: identity.listen.port,
            });
        }
        let id = ui.label("Port").id;
        let field = ui
            .add(egui::TextEdit::singleline(&mut draft.port).desired_width(64.0))
            .labelled_by(id);
        if field.lost_focus() {
            match draft.port.trim().parse::<u16>() {
                Ok(port) if port != 0 && port != identity.listen.port => {
                    cx.dispatch(AppAction::SetRemoteListen {
                        lan: identity.listen.lan,
                        port,
                    });
                }
                Ok(_) => {}
                Err(_) => draft.port = identity.listen.port.to_string(),
            }
        }
    });
}

/// Why the port is not listening while the host's key is unusable, and
/// the owner's way out: a new identity, which ends every pairing, so it
/// asks once more.
fn key_problem(cx: &mut DrawCtx<'_>, ui: &mut Ui, draft: &mut RemoteDraft) {
    let Some(problem) = cx.core.remote_key_problem() else {
        return;
    };
    let p = theme::palette(ui);
    ui.label(RichText::new(capitalized(&problem.why())).color(p.accent_2_text));
    if cx.core.read_only() {
        return;
    }
    if !draft.confirm_new_identity {
        if theme::secondary(ui, "New identity…").clicked() {
            draft.confirm_new_identity = true;
        }
        return;
    }
    let unlock = if matches!(problem, RemoteKeyProblem::Unreadable(_)) {
        "A locked Keychain may only need unlocking and a restart: try that first. "
    } else {
        ""
    };
    ui.label(format!(
        "{unlock}Every paired device will have to pair again, and the key in the Keychain is replaced, so an older build can no longer read it."
    ));
    ui.horizontal(|ui| {
        if theme::secondary(ui, "Make a new identity").clicked() {
            cx.dispatch(AppAction::RemakeRemoteIdentity);
            draft.confirm_new_identity = false;
        }
        if theme::ghost_muted(ui, "Cancel").clicked() {
            draft.confirm_new_identity = false;
        }
    });
}

/// `text` as a sentence of its own: `why()` starts in lower case because
/// a notice or an error may put words before it.
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The pairing window: open it with a scope, or show the code it holds.
fn pairing(cx: &mut DrawCtx<'_>, ui: &mut Ui, draft: &mut RemoteDraft) {
    theme::section(ui, "Pairing");
    let p = theme::palette(ui);
    if cx.core.identity_rotated() {
        ui.label(
            RichText::new(
                "The host's key was remade at this launch, so every earlier pairing is invalid. Pair each device again.",
            )
            .color(p.accent_2_text),
        );
    }
    let Some(identity) = cx.core.identity().cloned() else {
        return;
    };
    if let Some(window) = cx.core.pairing().cloned() {
        let port = cx.remote_port.unwrap_or(identity.listen.port);
        let local = remote::local_address();
        let address = invite_address(&identity, local, port);
        let payload = invite_url(&identity, &window, local, port);
        // The payload, not the code alone: it also names the address,
        // which changes with the network setting and the Mac's network.
        if draft.qr.as_ref().is_none_or(|(text, _)| *text != payload) {
            draft.qr = qr_texture(ui.ctx(), &payload).map(|t| (payload.clone(), t));
        }
        ui.horizontal(|ui| {
            if let Some((_, texture)) = &draft.qr {
                ui.image(egui::load::SizedTexture::from_handle(texture));
            }
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(spaced(&window.code))
                        .text_style(theme::h1())
                        .family(egui::FontFamily::Monospace),
                );
                ui.label(theme::meta_text(
                    ui,
                    format!("Key {}", short_hash(&identity.spki_sha256)),
                ));
                ui.label(theme::meta_text(
                    ui,
                    reach_text(identity.listen.lan, address),
                ));
                ui.label(theme::meta_text(
                    ui,
                    format!(
                        "Scan, or type the key and the code. Grants {} scope{}. Open for five minutes. An address that sends {PAIRING_ATTEMPTS} wrong codes is locked out until you reopen pairing.",
                        window.scope.word(),
                        if window.agent { " to an agent" } else { "" }
                    ),
                ));
                for source in window.locked() {
                    ui.label(theme::meta_text(
                        ui,
                        format!(
                            "Locked out: {} ({} failed attempts)",
                            source.ip, source.failures
                        ),
                    ));
                }
                ui.horizontal(|ui| {
                    // The QR's text, for a client without a camera (the
                    // command-line browser takes it as one argument).
                    if theme::secondary(ui, "Copy invite")
                        .on_hover_text("The QR code's text, to paste into a client")
                        .clicked()
                    {
                        ui.ctx().copy_text(payload.clone());
                    }
                    if theme::secondary(ui, "Stop pairing").clicked() {
                        cx.dispatch(AppAction::ClosePairing);
                    }
                });
            });
        });
    } else {
        ui.horizontal(|ui| {
            ui.radio_value(&mut draft.scope, Scope::Read, "Read-only")
                .on_hover_text("Every view and the screen; nothing is sent into a session");
            ui.radio_value(&mut draft.scope, Scope::Control, "Control")
                .on_hover_text("Reads, and later the commands that type into a session");
            ui.checkbox(
                &mut draft.agent,
                "Agent (may message supervisors, decisions marked as an agent's)",
            )
            .on_hover_text(
                "For switchboard-mcp: the device may type into a project's supervisor through the owner channel, and Dispatch holds its decisions to the supervisor's table",
            );
            if theme::primary(ui, "Allow pairing for 5 minutes").clicked() {
                cx.dispatch(AppAction::OpenPairing {
                    code: remote::pairing_code(),
                    scope: draft.scope,
                    agent: draft.agent,
                });
            }
        });
    }
}

/// The devices paired so far, each with its scope and a Revoke.
fn devices(cx: &mut DrawCtx<'_>, ui: &mut Ui) {
    theme::section(ui, "Paired devices");
    let devices = cx.core.devices().to_vec();
    if devices.is_empty() {
        ui.label(theme::meta_text(ui, "No device is paired."));
        return;
    }
    egui::Grid::new("remote-devices")
        .num_columns(5)
        .spacing([GAP, GAP])
        .show(ui, |ui| {
            for device in devices {
                ui.horizontal(|ui| {
                    ui.label(&device.name);
                    if device.agent {
                        ui.label(theme::meta_text(ui, "agent"))
                            .on_hover_text("Paired as an orchestrating agent");
                    }
                });
                let mut scope = device.scope;
                egui::ComboBox::from_id_salt(("remote-scope", device.id))
                    .selected_text(scope.word())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut scope, Scope::Read, "read");
                        ui.selectable_value(&mut scope, Scope::Control, "control");
                    });
                if scope != device.scope {
                    cx.dispatch(AppAction::SetDeviceScope {
                        device: device.id,
                        scope,
                    });
                }
                ui.label(theme::meta_text(
                    ui,
                    format!("paired {}", since_text(device.created)),
                ));
                ui.label(theme::meta_text(
                    ui,
                    match device.last_seen {
                        Some(seen) => format!("seen {}", since_text(seen)),
                        None => "never seen".into(),
                    },
                ));
                if theme::ghost_muted(ui, "Revoke")
                    .on_hover_text("The device's next request fails; pair it again to restore it")
                    .clicked()
                {
                    cx.dispatch(AppAction::RevokeDevice(device.id));
                }
                ui.end_row();
            }
        });
}

/// Where the invite reaches: the address a phone opens, or why the
/// invite names this Mac's loopback and how to change that.
fn reach_text(lan: bool, address: Option<std::net::SocketAddr>) -> String {
    match address {
        Some(address) => format!("Address {address}"),
        None if !lan => {
            "The port answers this Mac only; allow devices on the local network to pair a phone"
                .to_owned()
        }
        None => {
            "No network address found, so the code names this Mac only; join a network to pair a phone"
                .to_owned()
        }
    }
}

/// The QR code for `payload` as a texture: black modules on white with
/// the quiet zone, scaled so a phone reads it from the screen.
fn qr_texture(ctx: &Context, payload: &str) -> Option<egui::TextureHandle> {
    let code = qrcode::QrCode::new(payload.as_bytes()).ok()?;
    let width = code.width();
    let modules = code.to_colors();
    let side = (width + 2 * QR_QUIET) * QR_SCALE;
    let mut pixels = vec![egui::Color32::WHITE; side * side];
    for (i, module) in modules.iter().enumerate() {
        if *module != qrcode::Color::Dark {
            continue;
        }
        let (x, y) = (i % width + QR_QUIET, i / width + QR_QUIET);
        for dy in 0..QR_SCALE {
            for dx in 0..QR_SCALE {
                pixels[(y * QR_SCALE + dy) * side + x * QR_SCALE + dx] = egui::Color32::BLACK;
            }
        }
    }
    let image = egui::ColorImage::new([side, side], pixels);
    Some(ctx.load_texture("remote-pairing-qr", image, egui::TextureOptions::NEAREST))
}

/// The first sixteen hex digits of a key hash in groups of four: what
/// a person compares against the client's screen.
pub(super) fn short_hash(hex: &str) -> String {
    hex.chars()
        .take(16)
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// "ABCD EFGH": the code in two halves, as it is read aloud.
fn spaced(code: &str) -> String {
    let (a, b) = code.split_at(code.len() / 2);
    format!("{a} {b}")
}
