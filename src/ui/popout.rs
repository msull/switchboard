//! A session in a window of its own: the same page the main window
//! draws, with its side panes and the side panel, in a native window (an
//! egui viewport) that the main window's frame renders. The page of the
//! window's own session is in one place only, so while a session has a
//! window the main window's page for it is a note and a button that
//! raises the window.

use std::time::{Duration, Instant};

use egui::{Context, Key, Modifiers, Ui, ViewportBuilder, ViewportCommand, ViewportId};

/// How long after launch the main window is held at its saved frame.
/// macOS moves a new window onto the Dock's display, and clamps it to
/// that screen, some time after the window exists.
const HOLD_AT_LAUNCH: Duration = Duration::from_millis(1500);

use super::{DrawCtx, panes, session, side_panel, theme, zoom};
use crate::core::window_fit::{Display, fit, sized};
use crate::core::{
    AppAction, AppCore, PaneHolder, Popout, RecordId, SessionKind, View, WindowFrame,
};

/// Size of a new window before it is moved or resized.
const DEFAULT_SIZE: egui::Vec2 = egui::vec2(1100.0, 780.0);
/// A window's frame is written to settings once it has held still this
/// long, so a drag does not save on every frame.
const SETTLE: Duration = Duration::from_millis(800);

/// The viewport that shows this session.
#[must_use]
fn viewport_id(id: RecordId) -> ViewportId {
    ViewportId::from_hash_of(("popout", id))
}

/// Every session window, after the main window's panels.
pub fn show_all(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let popouts: Vec<Popout> = cx.core.settings().popouts.clone();
    cx.state
        .popout_opened
        .retain(|id, _| popouts.iter().any(|p| p.session == *id));
    for popout in popouts {
        window(cx, ctx, &popout);
    }
    dispatch_window(cx, ctx);
}

/// Raise the session windows the core asked for. Called from `logic`,
/// not `ui`, so a raise asked while the main window is hidden still
/// lands: eframe runs viewport commands without an egui pass.
pub fn raise(ctx: &Context, popouts: &[Popout], ids: Vec<RecordId>) {
    for id in ids {
        if popouts.iter().any(|p| p.session == id) {
            ctx.send_viewport_cmd_to(viewport_id(id), ViewportCommand::Focus);
        }
    }
}

/// The Dispatch window's viewport.
#[must_use]
fn dispatch_viewport_id() -> ViewportId {
    ViewportId::from_hash_of("dispatch-window")
}

/// The Dispatch page in its own window while the settings say so, with
/// navigation of its own (the main window's stack is not touched), the
/// same frame bookkeeping as a session's window, and Cmd+W to close.
fn dispatch_window(cx: &mut DrawCtx<'_>, ctx: &Context) {
    let Some(page) = cx.core.settings().dispatch_window.clone() else {
        cx.state.dispatch_opened = None;
        cx.state.dispatch_frame = None;
        return;
    };
    let last_seen = cx
        .state
        .dispatch_frame
        .as_ref()
        .map(|(f, _)| f.clone())
        .or_else(|| page.frame.clone())
        .map(|f| rect_of(&f));
    let monitor = zoom::monitor_of(last_seen);
    let percent = cx.core.monitor_zoom(&monitor);
    let factor = zoom::factor(percent);
    let mut builder = ViewportBuilder::default()
        .with_title("Dispatch · Switchboard")
        .with_inner_size(DEFAULT_SIZE);
    let opened = *cx.state.dispatch_opened.get_or_insert_with(|| {
        opening(
            page.frame.as_ref(),
            factor,
            &crate::adapters::displays::displays(),
        )
    });
    if let Some((pos, size)) = opened {
        builder = builder.with_position(pos).with_inner_size(size);
    }
    let main_zoom = zoom::install(ctx, percent);
    ctx.show_viewport_immediate(dispatch_viewport_id(), builder, |ctx, _class| {
        let (close, frame) = window_input(ctx, factor, &monitor);
        if close {
            cx.dispatch(AppAction::CloseDispatchWindow);
        }
        if let Some(now) = frame {
            let seen = cx
                .state
                .dispatch_frame
                .get_or_insert((now.clone(), Instant::now()));
            if settled(seen, now.clone()) && page.frame.as_ref() != Some(&now) {
                cx.dispatch(AppAction::DispatchWindowMoved(now));
            }
        }
        zoom::window_keys(cx, ctx, &monitor, percent);
        cx.state.surface = super::Surface::DispatchWindow;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::palette_of(ctx).bg)
                    .inner_margin(super::page_margin(&View::Dispatch)),
            )
            .show(ctx, |ui| match cx.state.dispatch_window_ticket.clone() {
                Some(id) => super::ticket::ticket(cx, ui, &id),
                None => super::dispatch::show(cx, ui),
            });
        super::switcher::toasts(cx, ctx, None);
        cx.state.surface = super::Surface::Main;
    });
    zoom::restore(ctx, main_zoom);
}

/// Raise the Dispatch window if there is one; else open it.
pub fn raise_or_pop_out_dispatch(cx: &mut DrawCtx<'_>, ctx: &Context) {
    if cx.core.settings().dispatch_window.is_some() {
        ctx.send_viewport_cmd_to(dispatch_viewport_id(), ViewportCommand::Focus);
    } else {
        cx.dispatch(AppAction::PopOutDispatch);
    }
}

/// Whether the main window is showing one of Dispatch's views while the
/// page lives in its own window: then it only points there.
#[must_use]
pub fn dispatch_is_elsewhere(cx: &DrawCtx<'_>, view: &View) -> bool {
    super::dispatch::is_dispatch_view(view)
        && cx.core.settings().dispatch_window.is_some()
        && cx.state.surface != super::Surface::DispatchWindow
}

fn window(cx: &mut DrawCtx<'_>, ctx: &Context, popout: &Popout) {
    let id = popout.session;
    let Some(record) = cx.core.session(id).cloned() else {
        return;
    };
    // The window's display sets its zoom, found from where the window
    // was last seen, or where it was saved. Frames are in native points;
    // the builder takes the window's own zoomed points.
    let last_seen = cx
        .state
        .popout_frames
        .get(&id)
        .map(|(f, _)| f.clone())
        .or_else(|| popout.frame.clone())
        .map(|f| rect_of(&f));
    let monitor = zoom::monitor_of(last_seen);
    let percent = cx.core.monitor_zoom(&monitor);
    let factor = zoom::factor(percent);
    let mut builder = ViewportBuilder::default()
        .with_title(format!("{} · Switchboard", record.name))
        .with_inner_size(DEFAULT_SIZE);
    let opened = *cx.state.popout_opened.entry(id).or_insert_with(|| {
        opening(
            popout.frame.as_ref(),
            factor,
            &crate::adapters::displays::displays(),
        )
    });
    if let Some((pos, size)) = opened {
        builder = builder.with_position(pos).with_inner_size(size);
    }
    let main_zoom = zoom::install(ctx, percent);
    ctx.show_viewport_immediate(viewport_id(id), builder, |ctx, _class| {
        let (close, frame) = window_input(ctx, factor, &monitor);
        if close {
            cx.dispatch(AppAction::ClosePopout(id));
        }
        if let Some(now) = frame {
            let seen = cx
                .state
                .popout_frames
                .entry(id)
                .or_insert((now.clone(), Instant::now()));
            if settled(seen, now.clone()) && popout.frame.as_ref() != Some(&now) {
                cx.dispatch(AppAction::PopoutMoved(id, now));
            }
        }
        zoom::window_keys(cx, ctx, &monitor, percent);
        shortcuts(cx, ctx, &record.id, record.kind);
        cx.state.in_popout = Some(id);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::palette_of(ctx).bg))
            .show(ctx, |ui| body(cx, ui, &record));
        cx.state.in_popout = None;
        super::switcher::toasts(cx, ctx, Some(id));
    });
    zoom::restore(ctx, main_zoom);
}

/// Where a window first opens, in its own zoomed points: its saved
/// frame fitted to its display and the surface limit, unless that
/// display is gone. Fixed when the window is first shown and given
/// unchanged after, so the builder never moves it.
fn opening(
    saved: Option<&WindowFrame>,
    factor: f32,
    displays: &[Display],
) -> Option<(egui::Pos2, egui::Vec2)> {
    saved
        .filter(|f| zoom::monitor_attached(&f.monitor))
        .map(|f| {
            let r = rect_of(&fit(f, displays));
            (r.min / factor, r.size() / factor)
        })
}

/// Whether the window was asked to close (its own close button, or
/// Cmd+W in it), and its frame now in native points.
fn window_input(ctx: &Context, factor: f32, monitor: &str) -> (bool, Option<WindowFrame>) {
    let (close_requested, frame) = ctx.input(|i| {
        let v = i.viewport();
        (v.close_requested(), v.inner_rect.zip(v.outer_rect))
    });
    let close = close_requested || ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::W));
    let frame =
        frame.map(|(inner, outer)| frame_of(inner * factor, outer * factor, monitor.to_owned()));
    (close, frame)
}

pub(super) fn rect_of(f: &WindowFrame) -> egui::Rect {
    egui::Rect::from_min_size(
        egui::pos2(points(f.x), points(f.y)),
        egui::vec2(points(f.w), points(f.h)),
    )
}

/// The session page between its two side panes, with the side panel
/// beside them, as the main window lays them out.
fn body(cx: &mut DrawCtx<'_>, ui: &mut Ui, record: &crate::core::SessionRecord) {
    if cx.core.settings().files_open {
        let message = matches!(record.kind, SessionKind::Agent(_)).then_some(record.id);
        side_panel(
            cx,
            ui,
            record.project,
            true,
            message,
            Some(record.id),
            Some(record.id),
        );
    }
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(theme::palette(ui).bg)
                .inner_margin(super::page_margin(&View::Session(record.id))),
        )
        .show(ui, |ui| {
            panes::columns(cx, ui, PaneHolder::Session(record.id), |cx, ui| {
                session::show(cx, ui, record.id);
            });
        });
}

/// A frame from a window's inner and outer rects in native points: the
/// position is the outer one, the size the inner one, which is what a
/// window is opened with again.
pub(super) fn frame_of(inner: egui::Rect, outer: egui::Rect, monitor: String) -> WindowFrame {
    WindowFrame {
        x: whole(outer.min.x),
        y: whole(outer.min.y),
        w: whole(inner.width()),
        h: whole(inner.height()),
        monitor,
    }
}

/// Whether a window has held still at `now` for a moment: `seen` is the
/// frame last seen and since when, so a drag is not saved on every
/// frame.
pub(super) fn settled(seen: &mut (WindowFrame, Instant), now: WindowFrame) -> bool {
    if seen.0 != now {
        *seen = (now, Instant::now());
        return false;
    }
    seen.1.elapsed() >= SETTLE
}

/// The main window's frame, saved like a pop-out's once it settles,
/// so the next launch opens it there. A run whose script set the
/// window's size saves nothing: that size is for the run only.
pub fn remember_main_window(cx: &mut DrawCtx<'_>, ctx: &Context, monitor: String) {
    let factor = ctx.zoom_factor();
    let rects = ctx.input(|i| {
        let v = i.viewport();
        v.inner_rect.zip(v.outer_rect)
    });
    let Some((inner, outer)) = rects else {
        return;
    };
    let now = frame_of(inner * factor, outer * factor, monitor);
    let first_drawn = cx.state.first_frame.is_none();
    let first = *cx.state.first_frame.get_or_insert_with(Instant::now);
    if first.elapsed() < HOLD_AT_LAUNCH {
        let request = cx.state.window_size.map(|outer_size| Request {
            outer: outer_size,
            chrome: (
                whole(outer.width() * factor) - whole(inner.width() * factor),
                whole(outer.height() * factor) - whole(inner.height() * factor),
            ),
            first_drawn,
        });
        let displays = cx
            .state
            .displays
            .get_or_insert_with(crate::adapters::displays::displays);
        hold_at_launch(cx.core, ctx, &now, factor, displays, request);
        return;
    }
    // Returning before `main_frame` is filled also keeps the quit path
    // from saving, since it saves only the frame last seen here.
    if cx.state.window_size.is_some() {
        return;
    }
    let seen = cx
        .state
        .main_frame
        .get_or_insert_with(|| (now.clone(), Instant::now()));
    if settled(seen, now.clone()) && cx.core.settings().main_window.as_ref() != Some(&now) {
        cx.dispatch(AppAction::MainWindowMoved(now));
    }
}

/// A script's request for the main window's outer size, with the
/// chrome (outer less inner, in native points) the window has now.
#[derive(Clone, Copy)]
struct Request {
    outer: (i32, i32),
    chrome: (i32, i32),
    /// Whether this is the first frame drawn, when a size the display
    /// cut is reported once.
    first_drawn: bool,
}

/// The saved frame, or the size a script asked for, is asked for again
/// while the window is elsewhere, in the window's own zoomed points,
/// which is what viewport commands take. The request goes into the hold
/// rather than beside it: of two `InnerSize` commands in a frame the
/// last wins, so a separate one would be undone by the saved frame.
fn hold_at_launch(
    core: &AppCore,
    ctx: &Context,
    now: &WindowFrame,
    factor: f32,
    displays: &[Display],
    request: Option<Request>,
) {
    let saved = core
        .settings()
        .main_window
        .as_ref()
        .filter(|s| zoom::monitor_attached(&s.monitor));
    let Some(request) = request else {
        let Some(saved) = saved else {
            return;
        };
        // Fitted as at launch, or the hold would ask for the oversize
        // frame again; a fitted frame fits to itself, so a window
        // already there is left alone.
        let saved = fit(saved, displays);
        if saved == *now {
            return;
        }
        let r = rect_of(&saved);
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(r.min / factor));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(r.size() / factor));
        ctx.request_repaint_after(Duration::from_millis(100));
        return;
    };
    let target = sized(
        saved.unwrap_or(now),
        request.outer,
        request.chrome,
        displays,
    );
    let got = (target.w + request.chrome.0, target.h + request.chrome.1);
    if request.first_drawn && got != request.outer {
        log::warn!(
            "window-size: asked for {}x{}, the display fits {}x{}",
            request.outer.0,
            request.outer.1,
            got.0,
            got.1
        );
    }
    let r = rect_of(&target);
    if saved.is_some() {
        if target == *now {
            return;
        }
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(r.min / factor));
    } else if (target.w, target.h) == (now.w, now.h) {
        // With nothing saved the window stays where it opened: a
        // position computed from `now` could be read on a frame whose
        // zoom just changed, and would move it.
        return;
    }
    ctx.send_viewport_cmd(ViewportCommand::InnerSize(r.size() / factor));
    ctx.request_repaint_after(Duration::from_millis(100));
}

/// Screen points are whole numbers far below what `f32` counts exactly.
#[allow(clippy::cast_precision_loss)]
fn points(v: i32) -> f32 {
    v as f32
}

#[allow(clippy::cast_possible_truncation)]
fn whole(v: f32) -> i32 {
    v.round() as i32
}

/// The session shortcuts that make sense with the window focused:
/// Cmd+. interrupts, Cmd+T shows the raw pane, Cmd+Shift+H and
/// Cmd+Shift+L open or close the side panes, and Cmd+B, Cmd+R, and
/// Cmd+N pick a side tab as in the main window.
fn shortcuts(cx: &mut DrawCtx<'_>, ctx: &Context, id: &RecordId, kind: SessionKind) {
    if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Period)) {
        cx.dispatch(AppAction::Interrupt(*id));
    }
    if matches!(kind, SessionKind::Agent(_))
        && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::T))
    {
        cx.state.terminal_open = !cx.state.terminal_open;
    }
    super::pane_chords(cx, ctx, PaneHolder::Session(*id));
    super::side_tab_keys(cx, ctx, true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::window_fit::{Area, MAX_SURFACE_PIXELS};

    fn display(scale: f64) -> Display {
        let area = |w, h| Area { x: 0, y: 0, w, h };
        Display {
            name: "Built-in".to_owned(),
            frame: area(1440, 900),
            visible: area(1440, 860),
            scale,
        }
    }

    fn oversize() -> WindowFrame {
        WindowFrame {
            x: 0,
            y: 0,
            w: 20000,
            h: 12000,
            monitor: String::new(),
        }
    }

    #[test]
    fn an_oversize_saved_frame_opens_under_the_surface_limit() {
        let saved = oversize();
        let cap = points(MAX_SURFACE_PIXELS);
        let (_, native) = opening(Some(&saved), 1.0, &[]).expect("opens at the saved frame");
        assert!(native.x <= cap && native.y <= cap);
        let (_, zoomed) = opening(Some(&saved), 2.0, &[]).expect("opens at the saved frame");
        assert_eq!(zoomed, native / 2.0);
        assert_eq!(opening(None, 1.0, &[]), None);
    }

    #[test]
    fn a_saved_frame_opens_clamped_to_its_display_in_zoomed_points() {
        let (pos, size) = opening(Some(&oversize()), 2.0, &[display(2.0)]).expect("opens");
        assert_eq!(pos, egui::pos2(0.0, 0.0));
        assert_eq!(size, egui::vec2(720.0, 414.0));
    }
}
