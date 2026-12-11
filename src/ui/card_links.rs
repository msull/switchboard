//! File path links on a working set's cards: a session card's rendered
//! answer and a standing agent's item bodies and detail. The paths are
//! found as the session view finds them (`file_refs::link` over
//! `existing_file`), but kept in a cache of the cards' own: the session
//! view's is pruned against one conversation, and a card's text is not
//! always in one. A dotenv file is never made a link here. A click is
//! handed to the core as `AppAction::OpenFileLink`, which decides
//! between the set's active document card and the document view.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::Ui;

use super::DrawCtx;
use crate::adapters::files::existing_file;
use crate::core::file_refs::{self, Linked};
use crate::core::{AppAction, AppCore, PaneHolder, PinTarget};

/// Linked card texts by the card they are on and [`file_refs::text_key`],
/// with when each was scanned.
pub type Cache = HashMap<(PinTarget, u64), (Instant, Linked)>;

/// How long a scan stands. Which files exist changes without the text
/// changing (an answer names a file before writing it, a file is
/// deleted), so a text is scanned again after this.
const MAX_AGE: Duration = Duration::from_secs(2);

/// Past this many texts the cache starts over. Cards' texts change as
/// agents work and nothing else prunes them; a rescan is a few stats.
const MAX_ENTRIES: usize = 400;

/// Where a relative path on `from`'s card resolves: the project root,
/// then the working directory. A session's root is its project's (its
/// own directory when the project is gone), as in the session view; an
/// items card's is the standing agent's project root, then the agent's
/// own directory. `None` for an items card whose agent has no live
/// record, which then draws without links.
fn bases(core: &AppCore, from: &PinTarget) -> Option<(PathBuf, PathBuf)> {
    let record = match from {
        PinTarget::Session(id) => core.session(*id)?,
        PinTarget::StandingItems(name) => core.session(core.standing_record_named(name)?)?,
        PinTarget::File(..) | PinTarget::ActiveDocument => return None,
    };
    let root = core
        .workspace(record.project)
        .map_or_else(|| record.cwd.clone(), |w| w.project.root.clone());
    Some((root, record.cwd.clone()))
}

/// `text` from `from`'s card with the files it names made links, scanned
/// when first drawn and again once the scan is [`MAX_AGE`] old; `None`
/// when the card resolves no paths.
fn linked<'a>(
    cache: &'a mut Cache,
    core: &AppCore,
    from: &PinTarget,
    text: &str,
) -> Option<&'a Linked> {
    let (root, cwd) = bases(core, from)?;
    let key = (from.clone(), file_refs::text_key(text));
    if cache.len() >= MAX_ENTRIES && !cache.contains_key(&key) {
        cache.clear();
    }
    let scan = || {
        (
            Instant::now(),
            file_refs::link(text, |r| {
                existing_file(&r.path, &root, &cwd).filter(|p| !file_refs::is_dotenv(p))
            }),
        )
    };
    let entry = cache.entry(key).or_insert_with(scan);
    if entry.0.elapsed() > MAX_AGE {
        *entry = scan();
    }
    Some(&entry.1)
}

/// Whether `text` on `from`'s card names a file it would link.
pub fn has_links(cx: &mut DrawCtx<'_>, from: &PinTarget, text: &str) -> bool {
    linked(&mut cx.state.card_links, cx.core, from, text).is_some_and(|l| !l.targets.is_empty())
}

/// Draw `text` as Markdown with the files it names as links; a click
/// on one sends `OpenFileLink` for a set, or `OpenSessionFileLink` for a
/// session view's pane. Text with no link draws as plain Markdown.
pub fn card_prose(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    holder: PaneHolder,
    from: &PinTarget,
    text: &str,
) {
    let core = cx.core;
    let state = &mut *cx.state;
    let hit = match linked(&mut state.card_links, core, from, text) {
        Some(linked) if !linked.targets.is_empty() => super::markdown::show_linked(
            ui,
            &mut state.markdown,
            &linked.markdown,
            linked.targets.len(),
        )
        .and_then(|i| linked.targets.get(i).cloned()),
        _ => {
            super::markdown::show(ui, &mut state.markdown, text);
            None
        }
    };
    if let Some((path, line)) = hit {
        cx.dispatch(match holder {
            PaneHolder::Set(set) => AppAction::OpenFileLink {
                set,
                from: from.clone(),
                path,
                line,
            },
            // Only an items card reaches a session view, and its text names no
            // session, so its links resolve against the viewed session.
            PaneHolder::Session(record) => AppAction::OpenSessionFileLink {
                holder: record,
                from: match from {
                    PinTarget::Session(id) => *id,
                    _ => record,
                },
                path,
                line,
            },
        });
    }
}
