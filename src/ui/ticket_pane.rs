//! The Dispatch tickets side pane: a project's tickets, on this Mac or a
//! paired one, over the shown ticket's open question and its attempts,
//! newest first, each with its pictures and texts. Everything here is
//! read-only: a gate is answered on the ticket page or in the console.
//! What is shown, what is new and what is read come from
//! `core::ticket_pane`.

use std::collections::{BTreeSet, HashMap, HashSet};

use egui::load::Bytes;
use egui::{Rect, RichText, Sense, Ui, Vec2, vec2};

use super::cards::{ago_ms, at_local, now_ms};
use super::document::{markdown_style, size_text};
use super::{DrawCtx, GAP, theme};
use crate::core::ticket_pane::{EvidenceGroup, HostProjects, PaneFile};
use crate::core::tickets::{TicketDecision, TicketFile, TicketSummary};
use crate::core::{AppAction, PaneContent, PaneHolder, PaneSlot, PinTarget, TicketsSource};
use crate::ports::evidence::Picture;

/// How far outside the visible part a picture is already read and kept
/// decoded, so a scroll finds it drawn.
const NEAR: f32 = 600.0;

/// The most of a text's own height; the rest scrolls inside it.
const TEXT_HEIGHT: f32 = 320.0;

/// The room a picture not read yet takes.
const PICTURE_ROOM: f32 = 160.0;

/// The most pixels drawn: 40 million is 160 MB of texture.
const PIXELS_MAX: u64 = 40_000_000;

/// Which pane a picture was opened from: the same tickets can be in the
/// panes of two views.
type PaneId = (PaneHolder, PaneSlot);

/// A picture open at its own size.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FullPicture {
    pane: PaneId,
    ticket: String,
    key: String,
    name: String,
    /// Drawn since the last frame began: once its pane is not, it goes,
    /// or it would hold the keyboard with nothing on screen.
    drawn: bool,
}

/// What the panes keep between frames. Transient.
#[derive(Debug, Default)]
pub struct TicketPaneUi {
    /// The pictures egui holds decoded, by uri, and those drawn since the
    /// frame began.
    held: HashSet<String>,
    drawn: HashSet<String>,
    /// The attempts that were on screen of the ticket each pane shows.
    on_screen: HashMap<TicketsSource, (String, BTreeSet<(String, u32)>)>,
    full: Option<FullPicture>,
}

impl TicketPaneUi {
    /// Let go of what the last frame did not draw: a decoded picture runs
    /// to tens of megabytes, and nothing else frees it.
    pub(super) fn begin_frame(&mut self, ctx: &egui::Context) {
        let drawn = std::mem::take(&mut self.drawn);
        for uri in self.held.difference(&drawn) {
            ctx.forget_image(uri);
        }
        self.held = drawn;
        self.full = self
            .full
            .take()
            .filter(|f| f.drawn)
            .map(|f| FullPicture { drawn: false, ..f });
    }

    /// Whether a picture is open over the window.
    pub(super) fn dialog_open(&self) -> bool {
        self.full.is_some()
    }
}

/// The header's name for a tickets pane.
pub(super) fn label(core: &crate::core::AppCore, source: &TicketsSource) -> String {
    match core.pane_host_name(source) {
        Some(host) => format!("Tickets · {} on {host}", source.project),
        None => format!("Tickets · {}", source.project),
    }
}

/// The pane under its header.
pub(super) fn show(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    slot: PaneSlot,
    source: &TicketsSource,
) {
    // A copy of the shared reference, so what the core holds stays
    // borrowed while `cx` is borrowed mutably to dispatch.
    let core = cx.core;
    if let Some(note) = core.pane_tickets_note(source) {
        ui.add(egui::Label::new(theme::meta_text(ui, note)).wrap());
    }
    let tickets = core.pane_tickets(source);
    if tickets.listing.is_none() {
        return;
    }
    let rows = core.pane_ticket_rows(source);
    list(cx, ui, source, &rows, tickets.shown, tickets.picked);
    ui.separator();
    let Some(shown) = tickets.shown else {
        ui.label(theme::meta_text(ui, "No open tickets."));
        return;
    };
    let Some(summary) = tickets
        .detail
        .map(|d| &d.summary)
        .or_else(|| rows.iter().copied().find(|t| t.id == shown))
    else {
        return;
    };
    let pane = (holder, slot);
    egui::ScrollArea::vertical()
        .id_salt(("ticket-pane", pane, shown))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add(egui::Label::new(theme::strong_text(title(summary))).wrap());
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::meta_text(ui, &summary.standing));
                if source.host.is_none() && theme::ghost(ui, "Open ticket page").clicked() {
                    super::dispatch::open_ticket(cx, shown);
                }
            });
            for d in &summary.decisions {
                if !d.settled() && d.state != "cancelling" {
                    decision(ui, d);
                }
            }
            if tickets.detail.is_none() {
                ui.label(theme::meta_text(ui, "Reading the ticket…"));
                return;
            }
            let lanes = tickets.detail.map_or(0, |d| d.lanes.len());
            let groups = core.pane_groups(source);
            if groups.is_empty() {
                ui.label(theme::meta_text(ui, "No attempt has files yet."));
            }
            for (i, g) in groups.iter().enumerate() {
                ui.push_id((&g.attempt.stage, g.attempt.n, &g.attempt.context), |ui| {
                    group(cx, ui, pane, source, shown, g, lanes > 1, i == 0);
                });
            }
        });
    full_picture(cx, ui.ctx(), pane, source, shown);
}

fn title(t: &TicketSummary) -> String {
    match t.number {
        Some(n) => format!("#{n} {}", t.title),
        None => t.title.clone(),
    }
}

/// The project's open tickets, in a list of its own height: a click
/// picks one, Follow lets the pane choose again.
fn list(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    source: &TicketsSource,
    rows: &[&TicketSummary],
    shown: Option<&str>,
    picked: bool,
) {
    let core = cx.core;
    let mut pick = None;
    if picked
        && theme::ghost(ui, "Follow")
            .on_hover_text("Show the ticket that waits on you, or the last one worked on")
            .clicked()
    {
        pick = Some(None);
    }
    let height = (ui.available_height() * 0.25).clamp(60.0, 200.0);
    egui::ScrollArea::vertical()
        .id_salt(("ticket-pane-list", &source.host, &source.project))
        .max_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let p = theme::palette(ui);
            for t in rows {
                let current = shown == Some(t.id.as_str());
                let row = ui.add(
                    egui::Button::selectable(current, title(t))
                        .truncate()
                        .min_size(vec2(ui.available_width(), 0.0)),
                );
                if row.on_hover_text(title(t)).clicked() && !(current && picked) {
                    pick = Some(Some(t.id.clone()));
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add_space(6.0);
                    if let Some(stage) = &t.stage {
                        ui.label(theme::meta_text(ui, stage));
                    }
                    let standing = theme::meta_text(ui, &t.standing);
                    ui.label(if t.waits {
                        standing.color(p.accent_2_text)
                    } else {
                        standing
                    });
                    if core.pane_ticket_new(source, &t.id) {
                        ui.label(theme::meta_text(ui, "New").color(p.accent_text))
                            .on_hover_text("Evidence landed since the app started");
                    }
                });
            }
        });
    let Some(ticket) = pick else {
        return;
    };
    let on_screen = cx
        .state
        .ticket_pane
        .on_screen
        .get(source)
        .filter(|(of, _)| Some(of.as_str()) == shown)
        .map(|(_, groups)| groups.iter().cloned().collect())
        .unwrap_or_default();
    cx.dispatch(AppAction::PickPaneTicket {
        source: source.clone(),
        ticket,
        on_screen,
    });
}

/// An open question with its options, to read: nothing here answers it.
fn decision(ui: &mut Ui, d: &TicketDecision) {
    let p = theme::palette(ui);
    theme::surface(ui).inner_margin(GAP).show(ui, |ui| {
        ui.set_width(ui.available_width());
        theme::kicker(ui, &format!("{} · {}", d.stage, d.name), p.accent_2_text);
        egui::ScrollArea::vertical()
            .id_salt(("ticket-pane-question", &d.id))
            .max_height(220.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.add(egui::Label::new(&d.question).wrap());
            });
        for option in &d.options {
            let text = if d.recommendation.as_ref() == Some(option) {
                theme::strong_text(format!("• {option} (recommended)"))
            } else {
                RichText::new(format!("• {option}"))
            };
            ui.add(egui::Label::new(text).wrap());
        }
        if let Some(head) = &d.head {
            ui.label(theme::meta_text(ui, format!("at {}", short(head))));
        }
    });
}

fn short(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// One attempt: its heading, then its pictures and its texts.
#[allow(clippy::too_many_arguments)]
fn group(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    pane: PaneId,
    source: &TicketsSource,
    ticket: &str,
    g: &EvidenceGroup<'_>,
    lanes: bool,
    newest: bool,
) {
    let p = theme::palette(ui);
    let a = g.attempt;
    ui.add_space(GAP);
    let top = ui.cursor().top();
    let mut heading = format!("{} · attempt {}", a.stage, a.n);
    if lanes {
        heading = format!("{heading} · {}", a.context);
    }
    if let Some(head) = &a.head {
        heading = format!("{heading} · {}", short(head));
    }
    let mut seen = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add(egui::Label::new(theme::strong_text(heading)).wrap());
        ui.label(theme::meta_text(ui, ago_ms(g.at_ms, now_ms())))
            .on_hover_text(at_local(g.at_ms));
        if a.state != "complete" {
            ui.label(theme::meta_text(ui, &a.state));
        }
        if g.new {
            seen |= ui
                .add(
                    egui::Button::new(theme::meta_text(ui, "New").color(p.on_accent))
                        .fill(p.accent)
                        .corner_radius(6),
                )
                .on_hover_text("Landed since the app started; click once looked at")
                .clicked();
        }
    });
    if a.env {
        ui.label(theme::meta_text(
            ui,
            "Ran with environment sets; pictures are not masked",
        ));
    }
    if let Some(at) = a.evidence_swept_ms {
        ui.label(theme::meta_text(
            ui,
            format!("Its evidence was removed {}.", ago_ms(at, now_ms())),
        ));
    }
    for file in &g.pictures {
        seen |= picture(cx, ui, pane, source, ticket, file);
    }
    for file in &g.texts {
        seen |= text(cx, ui, source, ticket, file, newest);
    }
    for file in &g.others {
        let size = file.bytes.map(size_text).unwrap_or_default();
        ui.label(theme::meta_text(ui, format!("{} {size}", file.name)));
    }
    if seen {
        cx.dispatch(AppAction::PaneGroupSeen {
            source: source.clone(),
            ticket: ticket.to_owned(),
            stage: a.stage.clone(),
            n: a.n,
        });
    }
    let rect = Rect::from_x_y_ranges(ui.max_rect().x_range(), top..=ui.cursor().top());
    if ui.is_rect_visible(rect) {
        let on = cx
            .state
            .ticket_pane
            .on_screen
            .entry(source.clone())
            .or_default();
        if on.0 != ticket {
            *on = (ticket.to_owned(), BTreeSet::new());
        }
        on.1.insert((a.stage.clone(), a.n));
    }
}

/// Ask for a file when it is due.
fn want(cx: &mut DrawCtx<'_>, source: &TicketsSource, ticket: &str, key: &str) {
    if cx.core.pane_file_due(source, ticket, key) {
        cx.dispatch(wanted(source, ticket, key));
    }
}

fn wanted(source: &TicketsSource, ticket: &str, key: &str) -> AppAction {
    AppAction::PaneFileWanted {
        source: source.clone(),
        ticket: ticket.to_owned(),
        key: key.to_owned(),
    }
}

/// Why a file is not shown, with a way to ask again.
fn failure(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    source: &TicketsSource,
    ticket: &str,
    file: &TicketFile,
    why: &str,
) {
    let line = theme::meta_text(ui, format!("{}: {why}", file.name));
    ui.add(egui::Label::new(line).wrap());
    if theme::ghost(ui, "Try again").clicked() {
        cx.dispatch(wanted(source, ticket, &file.key));
    }
}

/// The line for a picture no texture may be made of: one over the
/// device's side limit is an error wgpu answers with a panic.
fn too_large(ui: &Ui, p: &Picture) -> Option<String> {
    let side = ui.input(|i| i.max_texture_side) as u64;
    let (w, h) = (u64::from(p.width), u64::from(p.height));
    (w.max(h) > side || w * h > PIXELS_MAX)
        .then(|| format!("{w} by {h} pixels is too large to draw here"))
}

/// The picture's name to egui: the buffer's address stands for its
/// content, so a picture read again is not drawn from the old texture.
fn uri(p: &Picture) -> String {
    format!("bytes://ticket-pane-{:x}", p.bytes.as_ptr().addr())
}

/// Its size in points: its own, down to `width`.
#[allow(clippy::cast_precision_loss)] // sizes far under 2^24
fn fitted(p: &Picture, width: f32) -> Vec2 {
    let own = vec2(p.width as f32, p.height as f32);
    own * (width / own.x).min(1.0)
}

fn paint(cx: &mut DrawCtx<'_>, ui: &Ui, p: &Picture, rect: Rect) {
    let uri = uri(p);
    egui::Image::from_bytes(uri.clone(), Bytes::Shared(p.bytes.clone())).paint_at(ui, rect);
    cx.state.ticket_pane.drawn.insert(uri);
}

/// A picture at the pane's width, read and decoded only near the visible
/// part. `true` when it was clicked, which opens it at its own size.
fn picture(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    pane: PaneId,
    source: &TicketsSource,
    ticket: &str,
    file: &TicketFile,
) -> bool {
    let core = cx.core;
    let near = |ui: &Ui, rect: Rect| rect.expand2(vec2(0.0, NEAR)).intersects(ui.clip_rect());
    ui.label(theme::meta_text(ui, &file.name));
    let held = core.pane_file(source, ticket, &file.key);
    let size = match &held {
        PaneFile::Failed(why) => {
            failure(cx, ui, source, ticket, file, why);
            return false;
        }
        PaneFile::Picture(p) => {
            if let Some(why) = too_large(ui, p) {
                ui.add(egui::Label::new(theme::meta_text(ui, why)).wrap());
                return false;
            }
            fitted(p, ui.available_width())
        }
        PaneFile::Reading | PaneFile::Text { .. } => vec2(ui.available_width(), PICTURE_ROOM),
    };
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Picture {}", file.name))
    });
    let visible = near(ui, rect);
    if visible {
        want(cx, source, ticket, &file.key);
    }
    if let PaneFile::Picture(p) = held
        && visible
    {
        paint(cx, ui, p, rect);
        let clicked = response.on_hover_text("Open at full size").clicked();
        if clicked {
            cx.state.ticket_pane.full = Some(FullPicture {
                pane,
                ticket: ticket.to_owned(),
                key: file.key.clone(),
                name: file.name.clone(),
                drawn: true,
            });
        }
        return clicked;
    }
    ui.painter()
        .rect_filled(rect, 6.0, ui.visuals().faint_bg_color);
    if visible {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Reading…",
            theme::meta().resolve(ui.style()),
            theme::palette(ui).n600,
        );
    }
    false
}

/// A text under a fold, read once open and near. `true` when its header
/// was clicked.
fn text(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    source: &TicketsSource,
    ticket: &str,
    file: &TicketFile,
    open: bool,
) -> bool {
    let core = cx.core;
    let header = egui::CollapsingHeader::new(&file.name)
        .id_salt(("ticket-pane-text", &file.key))
        .default_open(open)
        .show(ui, |ui| {
            let near = ui
                .cursor()
                .with_max_y(ui.cursor().top() + TEXT_HEIGHT)
                .expand2(vec2(0.0, NEAR));
            if near.intersects(ui.clip_rect()) {
                want(cx, source, ticket, &file.key);
            }
            match core.pane_file(source, ticket, &file.key) {
                PaneFile::Failed(why) => failure(cx, ui, source, ticket, file, &why),
                PaneFile::Text { text, .. } if text.trim().is_empty() => {
                    ui.label(theme::meta_text(ui, "Empty."));
                }
                PaneFile::Text { text, cut } => {
                    egui::ScrollArea::vertical()
                        .id_salt(("ticket-pane-body", &file.key))
                        .max_height(TEXT_HEIGHT)
                        .auto_shrink([false, true])
                        .show(ui, |ui| text_body(cx, ui, file, text));
                    if cut {
                        ui.label(theme::meta_text(ui, "Cut: that Mac sent only part of it."));
                    }
                }
                PaneFile::Reading | PaneFile::Picture(_) => {
                    ui.label(theme::meta_text(ui, "Reading…"));
                }
            }
        });
    header.header_response.clicked()
}

/// Markdown for an artifact and a `.md`, plain text for the rest: a log
/// or a script read as Markdown loses its lines.
fn text_body(cx: &mut DrawCtx<'_>, ui: &mut Ui, file: &TicketFile, text: &str) {
    let md = std::path::Path::new(&file.name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
    if md || file.kind == "artifact" {
        ui.scope(|ui| {
            markdown_style(ui);
            super::markdown::show(ui, &mut cx.state.markdown, text);
        });
    } else {
        ui.add(egui::Label::new(RichText::new(text).monospace()).wrap());
    }
}

/// The picture opened from this pane, at its own size, over the window.
fn full_picture(
    cx: &mut DrawCtx<'_>,
    ctx: &egui::Context,
    pane: PaneId,
    source: &TicketsSource,
    ticket: &str,
) {
    let core = cx.core;
    let Some(full) = cx
        .state
        .ticket_pane
        .full
        .clone()
        .filter(|f| f.pane == pane && f.ticket == ticket)
    else {
        return;
    };
    let PaneFile::Picture(p) = core.pane_file(source, ticket, &full.key) else {
        return;
    };
    let room = ctx.content_rect().size() - vec2(96.0, 144.0);
    let modal = egui::Modal::new(egui::Id::unique("ticket-pane-picture")).show(ctx, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::strong_text(&full.name));
            ui.label(theme::meta_text(ui, format!("{} × {}", p.width, p.height)));
            if theme::secondary(ui, "Done").clicked() {
                ui.close();
            }
        });
        egui::ScrollArea::both()
            .id_salt("ticket-pane-picture")
            .max_width(room.x)
            .max_height(room.y)
            .show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(fitted(p, f32::INFINITY), Sense::hover());
                paint(cx, ui, p, rect);
            });
    });
    if modal.should_close() {
        cx.state.ticket_pane.full = None;
    } else if let Some(full) = &mut cx.state.ticket_pane.full {
        full.drawn = true;
    }
}

/// The chooser's part: this Mac's Dispatch projects, then each paired
/// Mac's, whose list is asked for once.
pub(super) fn choices(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    shown: &PinTarget,
    slot: PaneSlot,
) -> Option<PaneContent> {
    let core = cx.core;
    let mut picked = None;
    let mut offer = |ui: &mut Ui, host: Option<uuid::Uuid>, projects: Vec<String>| {
        for project in projects {
            let label = format!("Tickets · {project}");
            let content = PaneContent::Tickets(TicketsSource { host, project });
            if core.content_fits_pane(holder, shown, slot, &content)
                && ui.push_id(host, |ui| ui.button(label)).inner.clicked()
            {
                picked = Some(content);
            }
        }
    };
    let ink = theme::palette(ui).n600;
    let local = core.pane_projects();
    if !local.is_empty() {
        theme::kicker(ui, "Tickets", ink);
        offer(ui, None, local);
    }
    for host in core.pane_hosts() {
        let id = host.server_id;
        theme::kicker(ui, &format!("Tickets on {}", host.name), ink);
        let failed = match core.pane_host_projects(id) {
            HostProjects::Unasked => {
                cx.dispatch(AppAction::ListHostTickets { host: id });
                None
            }
            HostProjects::Known(projects) if projects.is_empty() => {
                Some("it lists no Dispatch project".to_owned())
            }
            HostProjects::Known(projects) => {
                offer(ui, Some(id), projects);
                continue;
            }
            HostProjects::Asking => None,
            HostProjects::Failed(why) => Some(why),
        };
        let line = failed.clone().unwrap_or_else(|| "Reading…".to_owned());
        ui.add(egui::Label::new(theme::meta_text(ui, line)).wrap());
        if failed.is_some()
            && ui
                .push_id(id, |ui| theme::ghost(ui, "Try again"))
                .inner
                .clicked()
        {
            cx.dispatch(AppAction::ListHostTickets { host: id });
        }
    }
    picked
}
