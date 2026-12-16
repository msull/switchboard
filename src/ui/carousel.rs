//! A working set as a carousel: a strip naming every card, the shown
//! card at full size, and a pane on either side of it with a bar to
//! drag. The shown card, the panes and the bars are the set's record;
//! the widths come from `core::carousel::widths`, so what is drawn and
//! what a dragged bar saves agree.

use egui::{RichText, Ui};

use super::cards::file_name;
use super::panes::{self, PanesOpen};
use super::{DrawCtx, theme};
use crate::core::carousel::Widths;
use crate::core::{
    AppAction, AppCore, PaneHolder, PaneSlot, PinTarget, PinnedItem, RuleTally, SetId, SetLayout,
};

/// What the carousel's top row says of its set.
pub struct TopRow<'a> {
    /// The set's name.
    pub name: &'a str,
    /// How many cards, as the set's count line words it.
    pub count: &'a str,
    /// The rule's tally for the filter pills under the row.
    pub tally: RuleTally,
}

/// The carousel of `set`, whose cards in strip order are `items`, under
/// its top row. While it is drawn, a file link in a session view goes
/// to the set.
pub fn show(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, items: &[PinnedItem], top: &TopRow<'_>) {
    cx.state.pane_holder = Some(PaneHolder::Set(set));
    draw(cx, ui, set, items, top);
    cx.state.pane_holder = None;
    cx.state.in_pane = None;
}

fn draw(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, items: &[PinnedItem], top: &TopRow<'_>) {
    // The widths are measured before the top row is drawn because the
    // pane toggles at its ends need `left_folded` and `right_folded`.
    // The row is as wide as the carousel, so the width is the same.
    let Some(m) = panes::measure(cx, ui, PaneHolder::Set(set)) else {
        top_row(cx, ui, set, items, None, top, None);
        return;
    };
    top_row(
        cx,
        ui,
        set,
        items,
        Some(&m.shown),
        top,
        Some((m.open, &m.widths)),
    );
    super::working_set::rule_rows(cx, ui, set, top.tally);
    panes::fold_note(ui, &m.widths);
    let shown = m.shown.clone();
    panes::draw(cx, ui, &m, |cx, ui| card(cx, ui, set, &shown));
}

/// What a card is called on the strip.
fn card_name(core: &AppCore, target: &PinTarget) -> String {
    match target {
        PinTarget::Session(id) => core
            .session(*id)
            .map_or_else(|| "Gone".to_owned(), |s| s.name.clone()),
        PinTarget::File(_, rel) => file_name(rel),
        PinTarget::StandingItems(name) => format!("Items · {name}"),
        PinTarget::ActiveDocument => "Document".to_owned(),
    }
}

/// Below this the strip leaves the top row for a row of its own.
const MIN_STRIP: f32 = 120.0;

/// The set's one top row: the left pane's toggle, its name (or the
/// rename field), Grid | Carousel, the count, then the strip in what is
/// left, and More and the right pane's toggle at the right edge, so
/// each toggle sits at its own pane's end. Where less than
/// [`MIN_STRIP`] is left, the strip takes a row of its own under it.
/// `toggles` is None while no card is shown: there are no panes.
fn top_row(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    items: &[PinnedItem],
    shown: Option<&PinTarget>,
    top: &TopRow<'_>,
    toggles: Option<(PanesOpen, &Widths)>,
) {
    let mut strip_fits = true;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some((open, widths)) = toggles {
                panes::pane_toggle(
                    cx,
                    ui,
                    PaneHolder::Set(set),
                    PaneSlot::Right,
                    open.right,
                    widths.right_folded,
                );
            }
            super::working_set::set_more(cx, ui, set, top.name);
            let waiting = items
                .iter()
                .filter(|card| Some(&card.target) != shown && cx.core.card_waits(&card.target))
                .count();
            if waiting > 0 && ui.available_width() > 480.0 {
                let p = theme::palette(ui);
                let hint = super::chord_label(super::CarouselKey::NextWaiting);
                let text =
                    RichText::new(format!("Next waiting · {waiting}")).color(p.accent_2_text);
                if ui
                    .add(egui::Button::new(text).fill(p.accent_2.gamma_multiply(0.12)))
                    .on_hover_text(format!("Jump to the next card that needs you ({hint})"))
                    .clicked()
                {
                    cx.dispatch(AppAction::NextWaitingCard);
                }
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if let Some((open, widths)) = toggles {
                    panes::pane_toggle(
                        cx,
                        ui,
                        PaneHolder::Set(set),
                        PaneSlot::Left,
                        open.left,
                        widths.left_folded,
                    );
                }
                // The name gets up to a third of the row and truncates
                // past it, so the strip keeps the rest.
                ui.scope(|ui| {
                    ui.set_max_width((ui.available_width() / 3.0).max(80.0));
                    super::working_set::set_name(cx, ui, set, top.name);
                });
                super::working_set::layout_switch(cx, ui, set, SetLayout::Carousel, false);
                ui.label(theme::meta_text(ui, top.count));
                strip_fits = ui.available_width() >= MIN_STRIP;
                if strip_fits {
                    strip(cx, ui, set, items, shown);
                }
            });
        });
    });
    if !strip_fits {
        strip(cx, ui, set, items, shown);
    }
    ui.separator();
}

/// The strip: one chip per card in strip order, the shown one lit and
/// a card waiting on the user (`card_waits`) marked. A click shows that card.
fn strip(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    set: SetId,
    items: &[PinnedItem],
    shown: Option<&PinTarget>,
) {
    let p = theme::palette(ui);
    let last = ui.make_persistent_id(("strip-follow", set));
    let follow = ui.data(|data| data.get_temp::<PinTarget>(last)).as_ref() != shown;
    if let Some(target) = shown
        && follow
    {
        ui.data_mut(|data| data.insert_temp(last, target.clone()));
    }
    egui::ScrollArea::horizontal()
        .id_salt(("carousel-strip", set))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for item in items {
                    let waiting = cx.core.card_waits(&item.target);
                    let name = card_name(cx.core, &item.target);
                    let active = shown == Some(&item.target);
                    let ink = if waiting {
                        p.accent_2_text
                    } else if active {
                        p.accent_text
                    } else {
                        p.n700
                    };
                    let title = if waiting { format!("● {name}") } else { name };
                    let mut button =
                        egui::Button::selectable(active, RichText::new(title).color(ink))
                            .frame_when_inactive(active);
                    if active {
                        button = button.fill(p.accent_fill);
                    }
                    let mut chip = ui.add(button);
                    if active && follow {
                        chip.scroll_to_me(None);
                    }
                    if waiting {
                        chip = chip.on_hover_text("Waiting on you");
                    }
                    if chip.clicked() {
                        cx.dispatch(AppAction::ActivateCard {
                            set,
                            target: item.target.clone(),
                        });
                    }
                }
            });
        });
}

/// The shown card at full size: a session's own page, or the card a
/// file, the active document or a standing agent's items has on the
/// grid.
fn card(cx: &mut DrawCtx<'_>, ui: &mut Ui, set: SetId, shown: &PinTarget) {
    match shown {
        PinTarget::Session(id) => super::session::show(cx, ui, *id),
        PinTarget::File(pid, rel) => super::working_set::file_card(cx, ui, set, *pid, rel),
        PinTarget::ActiveDocument => super::working_set::active_document_card(cx, ui, set),
        PinTarget::StandingItems(name) => super::items::items_card(cx, ui, set, name),
    }
}
