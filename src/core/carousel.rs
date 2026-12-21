//! A working set drawn as a carousel: one card at full size between two
//! side panes, and a session view with the same two panes. Here are the
//! panes' widths, the transitions that change the panes of either
//! holder, and the diffs the edited-files pane reads. The layout is
//! one pure function, so the drawn widths and a dragged bar agree.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::action::{AppAction, AppCore, Effect, Out, View};
use super::model::{
    ActiveDocument, CardPanes, Pane, PaneContent, PaneHolder, PaneSlot, PinTarget, ProjectId,
    RecordId, SetLayout, WorkingSet,
};
use crate::ports::changes::FileDiff;

/// The least width of an open side pane, in points.
pub const MIN_PANE: f32 = 200.0;
/// The least width of the shown card, in points.
pub const MIN_CARD: f32 = 320.0;
/// The width of the bar between a pane and the card, in points.
pub const BAR: f32 = 6.0;

/// The range a bar's place is kept in, in thousandths of the width: all
/// of it, because only [`MIN_PANE`] and [`MIN_CARD`], which are points,
/// limit a bar.
pub const BAR_PERMILLE: std::ops::RangeInclusive<u32> = 0..=1000;

/// How the carousel's width is shared: each open pane's width (`None`
/// when closed or folded) and the card's. A folded pane keeps its
/// content and its open flag; it is only not drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Widths {
    /// The left pane's width, when it is open and not folded.
    pub left: Option<f32>,
    /// The card's width.
    pub card: f32,
    /// The right pane's width, when it is open and not folded.
    pub right: Option<f32>,
    /// The left pane is open but the view is too narrow to draw it.
    pub left_folded: bool,
    /// The right pane is open but the view is too narrow to draw it.
    pub right_folded: bool,
}

/// How many of two panes are present, as a width multiplier.
fn present(left: bool, right: bool) -> f32 {
    match (left, right) {
        (true, true) => 2.0,
        (false, false) => 0.0,
        _ => 1.0,
    }
}

/// The widths for a view `total` points wide, with each pane's place in
/// thousandths of `total` when it is open. A pane folds only when the
/// card and the open panes at their least widths, bars included, do not
/// fit; the right folds first. Otherwise each open pane gets its share,
/// at least [`MIN_PANE`], and when the card would fall under
/// [`MIN_CARD`] the wider pane gives way first.
#[must_use]
pub fn widths(total: f32, left: Option<u32>, right: Option<u32>) -> Widths {
    let mut out = Widths {
        left: None,
        card: total.max(0.0),
        right: None,
        left_folded: false,
        right_folded: false,
    };
    let (mut left, mut right) = (left, right);
    let need = |l: &Option<u32>, r: &Option<u32>| {
        MIN_CARD + present(l.is_some(), r.is_some()) * (MIN_PANE + BAR)
    };
    if right.is_some() && need(&left, &right) > total {
        right = None;
        out.right_folded = true;
    }
    if left.is_some() && need(&left, &right) > total {
        left = None;
        out.left_folded = true;
    }
    #[allow(clippy::cast_precision_loss)]
    let share = |p: u32| (total * p as f32 / 1000.0).max(MIN_PANE);
    let mut l = left.map(share);
    let mut r = right.map(share);
    let bars = BAR * present(l.is_some(), r.is_some());
    let card = total - l.unwrap_or(0.0) - r.unwrap_or(0.0) - bars;
    let mut deficit = (MIN_CARD - card).max(0.0);
    if deficit > 0.0 {
        // The wider pane gives way first, down to its least width, then
        // the other.
        let left_wider = l.unwrap_or(0.0) >= r.unwrap_or(0.0);
        let order: [&mut Option<f32>; 2] = if left_wider {
            [&mut l, &mut r]
        } else {
            [&mut r, &mut l]
        };
        for w in order.into_iter().flatten() {
            let give = deficit.min(*w - MIN_PANE).max(0.0);
            *w -= give;
            deficit -= give;
        }
    }
    out.left = l;
    out.right = r;
    out.card = (total - l.unwrap_or(0.0) - r.unwrap_or(0.0) - bars).max(0.0);
    out
}

/// A bar's place in thousandths of `total`, from a pane `width` points
/// wide, kept in [`BAR_PERMILLE`].
#[must_use]
pub fn permille_of(width: f32, total: f32) -> u32 {
    if total <= 0.0 {
        return WorkingSet::default_bar_permille();
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let p = (width / total * 1000.0).round().max(0.0) as u32;
    clamp_bar(p)
}

/// `permille` kept in [`BAR_PERMILLE`].
#[must_use]
pub fn clamp_bar(permille: u32) -> u32 {
    permille.clamp(*BAR_PERMILLE.start(), *BAR_PERMILLE.end())
}

/// Diffs held for the edited-files pane, kept to this many files.
const EDITED_DIFFS_CAP: usize = 32;

/// One edited file's diff: a read on its way, and the last answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditedDiff {
    /// A read has been asked for and has not come back.
    pub in_flight: bool,
    /// What the last read said.
    pub last: Option<Result<FileDiff, String>>,
}

/// The diffs of files sessions edited, oldest read first. A cache of
/// git's view of the files, never saved.
#[derive(Debug, Default)]
pub(super) struct EditedDiffs {
    held: Vec<((RecordId, PathBuf), EditedDiff)>,
}

impl EditedDiffs {
    fn entry(&mut self, key: (RecordId, PathBuf)) -> &mut EditedDiff {
        if let Some(i) = self.held.iter().position(|(k, _)| *k == key) {
            return &mut self.held[i].1;
        }
        if self.held.len() >= EDITED_DIFFS_CAP
            && let Some(i) = self.held.iter().position(|(_, d)| !d.in_flight)
        {
            self.held.remove(i);
        }
        self.held.push((key, EditedDiff::default()));
        &mut self.held.last_mut().expect("just pushed").1
    }
}

/// Whether `content` would be drawn twice beside `other`: the card's own
/// session or items, or the same session, edited files, items or tickets
/// in an open pane.
fn clashes(card: &PinTarget, other: &Pane, content: &PaneContent) -> bool {
    let twin = other.open && other.content.as_ref() == Some(content);
    match content {
        PaneContent::Session(id) => *card == PinTarget::Session(*id) || twin,
        PaneContent::Items(name) => *card == PinTarget::StandingItems(name.clone()) || twin,
        PaneContent::Edited | PaneContent::Tickets(_) => twin,
        PaneContent::Document(_) => false,
    }
}

/// Whether opening the closed pane `slot` of `card` would draw its kept
/// content a second time beside the other pane.
fn reopen_clashes(panes: Option<&CardPanes>, card: &PinTarget, slot: PaneSlot) -> bool {
    panes.is_some_and(|panes| {
        let pane = panes.slot(slot);
        !pane.open
            && pane
                .content
                .as_ref()
                .is_some_and(|c| clashes(card, panes.slot(slot.other()), c))
    })
}

/// Which pane a file link goes into, given the two panes, their bars and
/// the width the holder was last drawn at (`None`: not yet measured,
/// read as "fits"): an open document pane (left, then right), else an
/// open chooser (right, then left), else a closed empty pane (right,
/// then left), else a closed pane holding a document (right, then left).
/// A closed pane keeping anything else (a session, items, edited files,
/// tickets) is never chosen, so a link cannot replace what the owner put
/// away, and a pane the view is too narrow to draw is never chosen
/// either.
#[must_use]
pub fn pane_for_link(
    left: &Pane,
    right: &Pane,
    left_permille: u32,
    right_permille: u32,
    width: Option<f32>,
) -> Option<PaneSlot> {
    let slot_of = |s: PaneSlot| match s {
        PaneSlot::Left => left,
        PaneSlot::Right => right,
    };
    let drawn = |slot: PaneSlot| {
        let Some(total) = width else {
            return true;
        };
        let open = |s: PaneSlot| s == slot || slot_of(s).open;
        let w = widths(
            total,
            open(PaneSlot::Left).then_some(left_permille),
            open(PaneSlot::Right).then_some(right_permille),
        );
        match slot {
            PaneSlot::Left => !w.left_folded,
            PaneSlot::Right => !w.right_folded,
        }
    };
    let order: [(PaneSlot, Fits); 8] = [
        (PaneSlot::Left, holds_document),
        (PaneSlot::Right, holds_document),
        (PaneSlot::Right, shows_chooser),
        (PaneSlot::Left, shows_chooser),
        (PaneSlot::Right, is_closed_empty),
        (PaneSlot::Left, is_closed_empty),
        (PaneSlot::Right, is_closed_document),
        (PaneSlot::Left, is_closed_document),
    ];
    order
        .iter()
        .find(|(slot, fits)| fits(slot_of(*slot)) && drawn(*slot))
        .map(|(slot, _)| *slot)
}

impl AppCore {
    /// The carousel's and the session view's pane actions, routed from
    /// `dispatch`.
    pub(super) fn carousel_action(&mut self, action: AppAction, out: &mut Out) {
        match action {
            AppAction::SetSetLayout { set, layout } => {
                self.update_set(out, set, |s| s.layout = layout);
            }
            AppAction::TogglePane { set, slot } => {
                self.toggle_pane(PaneHolder::Set(set), slot, out);
            }
            AppAction::ToggleSessionPane { record, slot } => {
                self.toggle_pane(PaneHolder::Session(record), slot, out);
            }
            AppAction::SetPaneContent {
                set,
                card,
                slot,
                content,
            } => self.set_pane_content(PaneHolder::Set(set), &card, slot, content, out),
            AppAction::SetSessionPaneContent {
                record,
                slot,
                content,
            } => self.set_pane_content(
                PaneHolder::Session(record),
                &PinTarget::Session(record),
                slot,
                content,
                out,
            ),
            AppAction::SetCarouselBar {
                set,
                slot,
                permille,
            } => {
                let permille = clamp_bar(permille);
                self.update_set(out, set, |s| match slot {
                    PaneSlot::Left => s.left_permille = permille,
                    PaneSlot::Right => s.right_permille = permille,
                });
            }
            AppAction::SetSessionBar { slot, permille } => {
                let permille = clamp_bar(permille);
                self.update_views(out, |v| match slot {
                    PaneSlot::Left => v.session_left_permille = permille,
                    PaneSlot::Right => v.session_right_permille = permille,
                });
            }
            AppAction::CarouselWidth(total) => {
                if let View::WorkingSet(set) = self.view() {
                    self.pane_widths.insert(PaneHolder::Set(set), total);
                }
            }
            AppAction::SessionPanesWidth(total) => {
                if let View::Session(record) = self.view() {
                    self.pane_widths.insert(PaneHolder::Session(record), total);
                }
            }
            AppAction::PopoutPanesWidth { record, width } => {
                if self.popped_out(record) {
                    self.pane_widths.insert(PaneHolder::Session(record), width);
                }
            }
            AppAction::NextWaitingCard => self.next_waiting_card(out),
            AppAction::ReadEditedDiff {
                record,
                dir,
                since,
                path,
            } => self.read_edited_diff(record, dir, since, path, out),
            AppAction::EditedDiffRead {
                record,
                path,
                result,
            } => {
                let held = self.edited_diffs.entry((record, path));
                held.in_flight = false;
                held.last = Some(result);
            }
            _ => unreachable!("not a carousel action"),
        }
    }

    /// The card `holder`'s panes sit beside: a set's shown card, or the
    /// session itself. `None` when there is none to show.
    #[must_use]
    pub fn holder_card(&self, holder: PaneHolder) -> Option<PinTarget> {
        match holder {
            PaneHolder::Set(set) => self.active_card(set),
            PaneHolder::Session(record) => self.session(record).map(|_| PinTarget::Session(record)),
        }
    }

    /// `holder`'s panes beside `card`, if any were ever set.
    #[must_use]
    pub fn holder_panes(&self, holder: PaneHolder, card: &PinTarget) -> Option<&CardPanes> {
        match holder {
            PaneHolder::Set(set) => self.working_set(set)?.panes_of(card),
            PaneHolder::Session(record) => self.views.session_panes_of(record),
        }
    }

    /// `holder`'s two bar places, left then right, in thousandths.
    #[must_use]
    pub fn holder_bars(&self, holder: PaneHolder) -> (u32, u32) {
        match holder {
            PaneHolder::Set(set) => self.working_set(set).map_or(
                (
                    WorkingSet::default_bar_permille(),
                    WorkingSet::default_bar_permille(),
                ),
                |ws| (ws.left_permille, ws.right_permille),
            ),
            PaneHolder::Session(_) => (
                self.views.session_left_permille,
                self.views.session_right_permille,
            ),
        }
    }

    /// Change `holder`'s panes beside `card`, made empty first if it has
    /// none yet, and save the views if anything changed.
    fn update_panes(
        &mut self,
        out: &mut Out,
        holder: PaneHolder,
        card: &PinTarget,
        change: impl FnOnce(&mut CardPanes),
    ) {
        match holder {
            PaneHolder::Set(set) => {
                self.update_set(out, set, |s| change(panes_in(&mut s.panes, card)));
            }
            PaneHolder::Session(_) => {
                self.update_views(out, |v| change(panes_in(&mut v.session_panes, card)));
            }
        }
    }

    /// Open or close `holder`'s pane `slot`, unless opening it would
    /// draw what it kept a second time.
    fn toggle_pane(&mut self, holder: PaneHolder, slot: PaneSlot, out: &mut Out) {
        let Some(card) = self.holder_card(holder) else {
            return;
        };
        // Opening a pane whose kept content the other open pane now
        // shows would draw it twice.
        if reopen_clashes(self.holder_panes(holder, &card), &card, slot) {
            return;
        }
        self.update_panes(out, holder, &card, |p| {
            let pane = p.slot_mut(slot);
            pane.open = !pane.open;
        });
    }

    /// Put `content` in `card`'s pane `slot` and open it; `None` empties
    /// it, which shows the chooser. Nothing is drawn twice, so the card's
    /// own session, or a session, the edited files or an agent's items
    /// the other open pane shows, is refused. A line a link named goes.
    fn set_pane_content(
        &mut self,
        holder: PaneHolder,
        card: &PinTarget,
        slot: PaneSlot,
        content: Option<PaneContent>,
        out: &mut Out,
    ) {
        let shown = match holder {
            PaneHolder::Set(set) => self.working_set(set).is_some_and(|ws| self.shows(ws, card)),
            PaneHolder::Session(record) => {
                self.session(record).is_some() && *card == PinTarget::Session(record)
            }
        };
        if !shown {
            return;
        }
        if let Some(content) = &content
            && !self.content_fits_pane(holder, card, slot, content)
        {
            return;
        }
        self.update_panes(out, holder, card, |p| {
            let pane = p.slot_mut(slot);
            if content.is_some() {
                pane.open = true;
            }
            pane.content = content;
            pane.line = None;
        });
        // A tickets pane fills now, not on the next tick.
        self.refresh_ticket_panes();
        self.follow_hosts(out);
    }

    /// Whether `content` may fill `card`'s pane `slot` of `holder`: it is
    /// not already drawn by the card or the other open pane, and a
    /// session is one of the store.
    #[must_use]
    pub fn content_fits_pane(
        &self,
        holder: PaneHolder,
        card: &PinTarget,
        slot: PaneSlot,
        content: &PaneContent,
    ) -> bool {
        let beside = self
            .holder_panes(holder, card)
            .map_or_else(Pane::default, |p| p.slot(slot.other()).clone());
        !clashes(card, &beside, content)
            && match content {
                PaneContent::Session(id) => self.session(*id).is_some(),
                _ => true,
            }
    }

    /// The sessions `card`'s pane `slot` of `holder` may show: a set's
    /// session cards in strip order, or for a session view the sessions
    /// of its project as its board lists them.
    #[must_use]
    pub fn pane_sessions(
        &self,
        holder: PaneHolder,
        card: &PinTarget,
        slot: PaneSlot,
    ) -> Vec<RecordId> {
        let candidates: Vec<RecordId> = match holder {
            PaneHolder::Set(set) => {
                let Some(ws) = self.working_set(set) else {
                    return Vec::new();
                };
                self.set_cards(ws, self.view_columns())
                    .iter()
                    .filter_map(|i| match i.target {
                        PinTarget::Session(id) => Some(id),
                        _ => None,
                    })
                    .collect()
            }
            PaneHolder::Session(record) => {
                let Some(project) = self.session(record).map(|s| s.project) else {
                    return Vec::new();
                };
                self.sessions_sorted(project).iter().map(|s| s.id).collect()
            }
        };
        candidates
            .into_iter()
            .filter(|id| self.content_fits_pane(holder, card, slot, &PaneContent::Session(*id)))
            .collect()
    }

    /// The files a document pane of `holder` can open: a set's file
    /// cards and followed document, then `edited`, the files the shown
    /// agent edited (with the project it belongs to), each under the
    /// deepest project root holding it. A session view offers only its
    /// own edited files. No dotenv file, no file twice.
    #[must_use]
    pub fn pane_documents(
        &self,
        holder: PaneHolder,
        edited: Option<(ProjectId, &[PathBuf])>,
    ) -> Vec<ActiveDocument> {
        let mut out: Vec<ActiveDocument> = Vec::new();
        match holder {
            PaneHolder::Set(set) => {
                let Some(ws) = self.working_set(set) else {
                    return Vec::new();
                };
                for item in self.set_cards(ws, self.view_columns()).iter() {
                    if let PinTarget::File(project, rel) = &item.target
                        && let Some(w) = self.workspace(*project)
                    {
                        out.push(ActiveDocument {
                            project: *project,
                            path: w.project.root.join(rel),
                        });
                    }
                }
                out.extend(ws.active_document.clone());
            }
            PaneHolder::Session(record) => {
                if self.session(record).is_none() {
                    return Vec::new();
                }
            }
        }
        if let Some((own, files)) = edited {
            for path in files {
                let project = self
                    .workspaces()
                    .iter()
                    .filter(|w| path.starts_with(&w.project.root))
                    .max_by_key(|w| w.project.root.components().count())
                    .map_or(own, |w| w.project.id);
                out.push(ActiveDocument {
                    project,
                    path: path.clone(),
                });
            }
        }
        out.retain(|d| !super::file_refs::is_dotenv(&d.path));
        let mut seen = HashSet::new();
        out.retain(|d| seen.insert(d.path.clone()));
        out
    }

    /// The standing agents whose items a pane of `holder` can show: a
    /// set's items cards, and the shown session's own agent, but not the
    /// agent whose items card is shown or whose items the other open
    /// pane shows, which would draw it twice.
    #[must_use]
    pub fn pane_item_agents(
        &self,
        holder: PaneHolder,
        shown: &PinTarget,
        slot: PaneSlot,
    ) -> Vec<String> {
        let mut agents: Vec<String> = match holder {
            PaneHolder::Set(set) => {
                let Some(ws) = self.working_set(set) else {
                    return Vec::new();
                };
                self.set_cards(ws, self.view_columns())
                    .iter()
                    .filter_map(|i| match &i.target {
                        PinTarget::StandingItems(name) => Some(name.clone()),
                        _ => None,
                    })
                    .collect()
            }
            PaneHolder::Session(_) => Vec::new(),
        };
        if let PinTarget::Session(id) = shown
            && let Some(name) = self.standing_agent_name(*id)
            && !agents.contains(&name)
        {
            agents.push(name);
        }
        agents.retain(|name| {
            self.content_fits_pane(holder, shown, slot, &PaneContent::Items(name.clone()))
        });
        agents
    }

    /// The sessions the open panes of `record`'s session view show, so
    /// their conversations are kept fresh while it is on screen.
    #[must_use]
    pub fn session_pane_sessions(&self, record: RecordId) -> Vec<RecordId> {
        let Some(panes) = self.views.session_panes_of(record) else {
            return Vec::new();
        };
        [&panes.left, &panes.right]
            .into_iter()
            .filter(|p| p.open)
            .filter_map(|p| match p.content {
                Some(PaneContent::Session(id)) if self.session(id).is_some() => Some(id),
                _ => None,
            })
            .collect()
    }

    /// From the shown card forward in strip order, wrapping, to the
    /// first other card that waits on the user.
    fn next_waiting_card(&mut self, out: &mut Out) {
        let View::WorkingSet(set) = self.view() else {
            return;
        };
        let Some(ws) = self.working_set(set) else {
            return;
        };
        let cards: Vec<PinTarget> = self
            .set_cards(ws, self.view_columns())
            .iter()
            .map(|i| i.target.clone())
            .collect();
        let from = self
            .active_card(set)
            .and_then(|a| cards.iter().position(|t| *t == a))
            .unwrap_or(0);
        let next = (1..cards.len())
            .map(|k| &cards[(from + k) % cards.len()])
            .find(|t| self.card_waits(t))
            .cloned();
        if let Some(target) = next {
            self.activate_card(set, target, out);
        }
    }

    /// Whether the card `target` waits on the owner: a session that
    /// counts as waiting, or a standing agent's items card holding a
    /// question or to-do with no answer. The agent must still be on a
    /// board, because a removed agent's items stay in memory until
    /// restart.
    #[must_use]
    pub fn card_waits(&self, target: &PinTarget) -> bool {
        match target {
            PinTarget::Session(id) => self.counts_as_waiting(*id),
            PinTarget::StandingItems(name) => {
                self.standing_record_named(name).is_some()
                    && self
                        .standing_items(name)
                        .is_some_and(|s| s.items.iter().any(super::items::Item::needs_owner))
            }
            PinTarget::File(..) | PinTarget::ActiveDocument => false,
        }
    }

    /// Ask for an edited file's diff unless one is on its way.
    fn read_edited_diff(
        &mut self,
        record: RecordId,
        dir: PathBuf,
        since: Option<SystemTime>,
        path: PathBuf,
        out: &mut Out,
    ) {
        let held = self.edited_diffs.entry((record, path.clone()));
        if held.in_flight {
            return;
        }
        held.in_flight = true;
        out.push(Effect::ReadEditedDiff {
            record,
            dir,
            since,
            path,
        });
    }

    /// Whether toggling `holder`'s pane `slot` would be refused: the pane
    /// is closed and what it kept is already drawn by the shown card or
    /// the other open pane. False with no shown card.
    #[must_use]
    pub fn pane_reopen_refused(&self, holder: PaneHolder, slot: PaneSlot) -> bool {
        let Some(card) = self.holder_card(holder) else {
            return false;
        };
        reopen_clashes(self.holder_panes(holder, &card), &card, slot)
    }

    /// The width `holder`'s panes were last drawn at, in points; zero
    /// before they were, where `link_into_pane` reads no measurement as
    /// "fits".
    #[must_use]
    pub fn pane_width(&self, holder: PaneHolder) -> f32 {
        self.pane_widths.get(&holder).copied().unwrap_or(0.0)
    }

    /// How many links have put a file into `holder`'s pane `slot` since
    /// launch, so a second click on the same path and line is a new
    /// request to scroll to it. Transient.
    #[must_use]
    pub fn pane_link_request(&self, holder: PaneHolder, slot: PaneSlot) -> u64 {
        self.pane_link_requests
            .get(&(holder, slot))
            .copied()
            .unwrap_or(0)
    }

    /// The diff held for a file `record` edited, if one was asked for.
    #[must_use]
    pub fn edited_diff(&self, record: RecordId, path: &Path) -> Option<&EditedDiff> {
        self.edited_diffs
            .held
            .iter()
            .find(|((r, p), _)| *r == record && p == path)
            .map(|(_, d)| d)
    }

    /// A file link into `holder`'s panes beside its shown card, where
    /// [`pane_for_link`] says, opened with it at `line`. A set takes one
    /// only as a carousel. Returns whether a pane took it.
    pub(super) fn link_into_pane(
        &mut self,
        holder: PaneHolder,
        document: ActiveDocument,
        line: Option<u32>,
        out: &mut Out,
    ) -> bool {
        if let PaneHolder::Set(set) = holder
            && self
                .working_set(set)
                .is_none_or(|ws| ws.layout != SetLayout::Carousel)
        {
            return false;
        }
        let Some(card) = self.holder_card(holder) else {
            return false;
        };
        let (mut left, mut right) = self
            .holder_panes(holder, &card)
            .map(|p| (p.left.clone(), p.right.clone()))
            .unwrap_or_default();
        // A closed pane keeping a removed session opens on the chooser,
        // so it counts as empty. A removal can still be undone with the
        // same id, so a trashed session is still kept.
        let gone = |id: RecordId| {
            self.session(id).is_none() && self.trashed_sessions().all(|s| s.id != id)
        };
        for pane in [&mut left, &mut right] {
            if !pane.open && matches!(pane.content, Some(PaneContent::Session(id)) if gone(id)) {
                pane.content = None;
            }
        }
        let (left_permille, right_permille) = self.holder_bars(holder);
        let width = self.pane_widths.get(&holder).copied();
        let Some(slot) = pane_for_link(&left, &right, left_permille, right_permille, width) else {
            return false;
        };
        self.update_panes(out, holder, &card, |p| {
            let pane = p.slot_mut(slot);
            pane.open = true;
            pane.content = Some(PaneContent::Document(document));
            pane.line = line;
        });
        *self.pane_link_requests.entry((holder, slot)).or_insert(0) += 1;
        true
    }

    /// Keep each set's bars, and the session views' pair, in range after
    /// a load: a hand-edited file could hold any number. Not saved; the
    /// next change saves them.
    pub(super) fn clamp_bars(&mut self) {
        for set in &mut self.views.sets {
            set.left_permille = clamp_bar(set.left_permille);
            set.right_permille = clamp_bar(set.right_permille);
        }
        self.views.session_left_permille = clamp_bar(self.views.session_left_permille);
        self.views.session_right_permille = clamp_bar(self.views.session_right_permille);
    }
}

/// A test of a pane, for ordering where a file link may go.
type Fits = fn(&Pane) -> bool;

fn holds_document(p: &Pane) -> bool {
    p.open && matches!(p.content, Some(PaneContent::Document(_)))
}

fn shows_chooser(p: &Pane) -> bool {
    p.open && p.content.is_none()
}

fn is_closed_empty(p: &Pane) -> bool {
    !p.open && p.content.is_none()
}

fn is_closed_document(p: &Pane) -> bool {
    !p.open && matches!(p.content, Some(PaneContent::Document(_)))
}

/// `card`'s panes in `panes`, made empty if it has none yet.
fn panes_in<'a>(panes: &'a mut Vec<CardPanes>, card: &PinTarget) -> &'a mut CardPanes {
    if let Some(i) = panes.iter().position(|p| p.card == *card) {
        return &mut panes[i];
    }
    panes.push(CardPanes {
        card: card.clone(),
        left: Pane::default(),
        right: Pane::default(),
    });
    panes.last_mut().expect("just pushed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_view_gives_each_open_pane_its_share() {
        let w = widths(2000.0, Some(250), Some(300));
        assert_eq!(w.left, Some(500.0));
        assert_eq!(w.right, Some(600.0));
        assert_eq!(w.card, 2000.0 - 1100.0 - 2.0 * BAR);
        assert!(!w.left_folded && !w.right_folded);
        // Closed panes take nothing.
        let w = widths(2000.0, None, None);
        assert_eq!((w.left, w.right, w.card), (None, None, 2000.0));
    }

    #[test]
    fn the_right_pane_folds_first_then_the_left() {
        // Both need 320 + 2 * 206 = 732.
        let w = widths(731.0, Some(250), Some(250));
        assert!(w.right_folded && !w.left_folded);
        assert_eq!(w.left, Some(MIN_PANE.max(731.0 * 0.25)));
        assert!(w.right.is_none());
        let w = widths(525.0, Some(250), Some(250));
        assert!(w.right_folded && w.left_folded);
        assert_eq!(w.card, 525.0);
        // A closed pane never folds.
        let w = widths(525.0, None, Some(250));
        assert!(w.right_folded && !w.left_folded);
    }

    #[test]
    fn the_wider_pane_gives_way_to_the_card() {
        // 1000 wide, 600 and 300 asked: the card would get 88.
        let w = widths(1000.0, Some(600), Some(300));
        assert_eq!(w.card, MIN_CARD);
        assert_eq!(w.right, Some(300.0));
        assert_eq!(w.left, Some(1000.0 - 300.0 - 2.0 * BAR - MIN_CARD));
        // Past the wider's least width the other gives way too.
        let w = widths(740.0, Some(900), Some(900));
        assert_eq!(w.card, MIN_CARD);
        assert!(w.left.unwrap() >= MIN_PANE && w.right.unwrap() >= MIN_PANE);
    }

    #[test]
    fn a_bar_anywhere_above_the_least_widths_is_honoured() {
        for p in [100, 200, 333, 450] {
            let w = widths(3000.0, Some(p), None);
            #[allow(clippy::cast_precision_loss)]
            let asked = (3000.0 * p as f32 / 1000.0).max(MIN_PANE);
            assert_eq!(w.left, Some(asked));
            assert_eq!(permille_of(asked, 3000.0), p);
        }
        assert_eq!(clamp_bar(0), 0);
        assert_eq!(clamp_bar(5_000), 1000);
        // On a very wide view the least width is a small bar, not the
        // clamp's.
        let w = widths(6000.0, Some(permille_of(MIN_PANE, 6000.0)), None);
        assert_eq!(w.left, Some(MIN_PANE));
        assert_eq!(permille_of(MIN_PANE, 6000.0), 33);
    }
}
