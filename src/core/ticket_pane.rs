//! The Dispatch tickets side pane: which projects' tickets are held for
//! the panes that show them, on this Mac or a paired one, which ticket
//! each pane shows, its attempts with their evidence as groups, which of
//! them are new since launch, and the files read for them.
//!
//! Only a host and a project are saved ([`TicketsSource`], in the views).
//! Everything here is transient: nothing of another host's tickets goes
//! on disk, so after a restart a pane reads again and follows again.
//!
//! A paired host's tickets arrive through the same link as a standing
//! agent's ticket waits, as reports of their own (`Listing`, `Detail`,
//! `PaneFailed`). None of them touches what the waits read or whether
//! the host counts as silent, so a pane never fires, delays or ends a
//! wait.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use uuid::Uuid;

use super::action::{AppAction, AppCore, Effect, Out};
use super::model::{PaneContent, TicketsSource};
use super::tickets::{TicketAttempt, TicketDetail, TicketFile, TicketListing, TicketSummary};
use crate::ports::evidence::{EvidenceRequest, FileBody};
use crate::ports::paired_hosts::PairedHost;

/// The most files read at once, for every pane together.
pub const FILES_IN_FLIGHT: usize = 3;

/// A host as the panes name it: `None` is this Mac.
type Host = Option<Uuid>;

/// A file of a ticket on a host, by its key there.
type FileId = (Host, String, String);

/// Which content of a file was read: evidence by the size and time its
/// listing says, text by when its ticket was last written, since a review
/// edits its copy in place under one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Version {
    Evidence(u64, u64),
    Ticket(u64),
}

/// A file as held: the last body read, and why the last read failed.
#[derive(Debug, Clone, Default)]
struct HeldFile {
    body: Option<(Version, FileBody)>,
    failed: Option<(Version, String)>,
}

/// What the panes hold of one host's tickets.
#[derive(Debug, Clone, Default)]
struct HostTickets {
    listing: Option<TicketListing>,
    /// The tickets read in full.
    details: BTreeMap<String, TicketDetail>,
    /// The largest `updated_ms` of the first listing a runner stood
    /// behind: an attempt that finished after it is new. The host's own
    /// clock, and one value for every pane on that host.
    since: Option<u64>,
    /// The listing was held while no open pane read the paired host, so
    /// no report kept it current: what was chosen from it is chosen
    /// again from the next one.
    stale: bool,
    /// Why the host does not answer, since it last did.
    silent: Option<String>,
    /// Why the last read for a pane was refused.
    failed: Option<String>,
    /// The chooser asked for the listing and has no answer yet.
    asked: bool,
    /// This Mac's files by ticket and key, so drawing a file does not
    /// work its key out again from every path.
    paths: HashMap<String, HashMap<String, PathBuf>>,
}

/// An attempt as the marks name it: host, ticket, stage and number.
type AttemptId = (Host, String, String, u32);

/// The panes' state. Transient.
#[derive(Debug, Clone, Default)]
pub struct TicketPanes {
    hosts: BTreeMap<Host, HostTickets>,
    /// The ticket the owner picked in each pane's list.
    picks: BTreeMap<TicketsSource, String>,
    /// The ticket each open pane shows.
    shown: BTreeMap<TicketsSource, String>,
    /// The attempts looked at.
    seen: HashSet<AttemptId>,
    files: BTreeMap<FileId, HeldFile>,
    reading: BTreeMap<FileId, Version>,
}

/// One attempt with its files, as a pane shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceGroup<'a> {
    pub attempt: &'a TicketAttempt,
    /// When it ended, or started while it runs.
    pub at_ms: u64,
    pub new: bool,
    pub pictures: Vec<&'a TicketFile>,
    /// Evidence text, the notes, the plan, the summary, the other
    /// artifacts, then the checks log.
    pub texts: Vec<&'a TicketFile>,
    /// Evidence that is neither, named only.
    pub others: Vec<&'a TicketFile>,
}

/// A pane's tickets as they stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneTickets<'a> {
    /// `None` until something was read.
    pub listing: Option<&'a TicketListing>,
    pub shown: Option<&'a str>,
    /// The shown ticket is the owner's pick, not followed.
    pub picked: bool,
    /// The shown ticket in full, once read.
    pub detail: Option<&'a TicketDetail>,
}

/// A file as a pane draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneFile<'a> {
    /// Not read yet, or being read.
    Reading,
    Picture(&'a crate::ports::evidence::Picture),
    Text {
        text: &'a str,
        cut: bool,
    },
    Failed(String),
}

/// What the chooser says of a paired host's projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostProjects {
    /// Nobody asked yet.
    Unasked,
    Asking,
    Known(Vec<String>),
    Failed(String),
}

fn version_of(file: &TicketFile, updated_ms: u64) -> Version {
    match (file.kind.as_str(), file.bytes, file.modified_ms) {
        ("evidence", Some(bytes), Some(modified)) => Version::Evidence(bytes, modified),
        _ => Version::Ticket(updated_ms),
    }
}

/// Where a text stands in its group, or `None` for a file the pane
/// leaves out: a secret, and a review round's findings and response.
fn text_rank(file: &TicketFile) -> Option<u8> {
    Some(match (file.kind.as_str(), file.name.as_str()) {
        ("evidence", _) => 0,
        ("artifact", "notes") => 1,
        ("artifact", "plan") => 2,
        ("artifact", "summary") => 3,
        ("artifact", _) => 4,
        ("checks", _) => 5,
        _ => return None,
    })
}

fn at_ms(a: &TicketAttempt) -> u64 {
    a.ended_ms.unwrap_or(a.started_ms)
}

/// When an attempt's evidence was last written, or `None` without any.
fn evidence_at(a: &TicketAttempt) -> Option<u64> {
    a.files
        .iter()
        .filter(|f| f.kind == "evidence")
        .map(|f| f.modified_ms.unwrap_or(0))
        .max()
        .map(|modified| modified.max(at_ms(a)))
}

/// The attempts of `detail` with a file to show, or whose evidence was
/// swept, newest first.
fn groups(detail: &TicketDetail, new: impl Fn(&TicketAttempt) -> bool) -> Vec<EvidenceGroup<'_>> {
    let mut out: Vec<EvidenceGroup<'_>> = detail
        .attempts
        .iter()
        .filter_map(|attempt| {
            let mut texts: Vec<(u8, &TicketFile)> = Vec::new();
            let (mut pictures, mut others) = (Vec::new(), Vec::new());
            for file in &attempt.files {
                let Some(rank) = text_rank(file) else {
                    continue;
                };
                if file.image {
                    pictures.push(file);
                } else if file.inline {
                    texts.push((rank, file));
                } else {
                    others.push(file);
                }
            }
            // A stable sort: files of one rank keep the listing's order.
            texts.sort_by_key(|(rank, _)| *rank);
            let empty = pictures.is_empty() && texts.is_empty() && others.is_empty();
            (!empty || attempt.evidence_swept_ms.is_some()).then(|| EvidenceGroup {
                attempt,
                at_ms: at_ms(attempt),
                new: new(attempt),
                pictures,
                texts: texts.into_iter().map(|(_, f)| f).collect(),
                others,
            })
        })
        .collect();
    // Of two at one moment the later in the record comes first.
    out.reverse();
    out.sort_by_key(|g| Reverse(g.at_ms));
    out
}

/// Which of `project`'s tickets a pane shows: the owner's pick while it
/// exists, even closed. Else among the open ones the one asked about
/// last, else one that waits, else the one already shown, else the one
/// last written. With none open the one already shown stays.
fn choose<'a>(
    listing: &'a TicketListing,
    project: &str,
    pick: Option<&str>,
    shown: Option<&str>,
) -> Option<&'a TicketSummary> {
    let mine = || listing.tickets.iter().filter(|t| t.project == project);
    let named = |id: Option<&str>| mine().find(|t| Some(t.id.as_str()) == id);
    if let Some(t) = named(pick) {
        return Some(t);
    }
    let open = || mine().filter(|t| t.state != "closed");
    // A decision on a closing ticket is `cancelling` and waits on no one.
    let asked = |t: &TicketSummary| {
        t.decisions
            .iter()
            .filter(|d| !d.settled() && d.state != "cancelling")
            .map(|d| d.made_ms)
            .max()
    };
    open()
        .filter(|t| asked(t).is_some())
        .max_by_key(|t| asked(t))
        .or_else(|| open().filter(|t| t.waits).max_by_key(|t| t.updated_ms))
        .or_else(|| open().find(|t| Some(t.id.as_str()) == shown))
        .or_else(|| open().max_by_key(|t| t.updated_ms))
        .or_else(|| named(shown))
}

impl HostTickets {
    /// Take a listing. A host whose runner went away before its app
    /// heard from it lists nothing; what was read stays then, marked.
    fn take_listing(&mut self, listing: TicketListing) {
        self.asked = false;
        self.silent = None;
        self.failed = None;
        if listing.connected {
            self.since.get_or_insert_with(|| {
                listing
                    .tickets
                    .iter()
                    .map(|t| t.updated_ms)
                    .max()
                    .unwrap_or(0)
            });
        } else if listing.tickets.is_empty()
            && let Some(held) = &mut self.listing
        {
            held.connected = false;
            return;
        }
        self.stale = false;
        self.listing = Some(listing);
    }
}

impl TicketPanes {
    fn is_new(&self, host: Host, ticket: &str, a: &TicketAttempt) -> bool {
        let Some(since) = self.hosts.get(&host).and_then(|h| h.since) else {
            return false;
        };
        evidence_at(a).is_some_and(|at| at > since)
            && !self
                .seen
                .contains(&(host, ticket.to_owned(), a.stage.clone(), a.n))
    }

    /// The file `key` of `ticket` as its last read listed it, with the
    /// version a read now would have.
    fn listed(&self, host: Host, ticket: &str, key: &str) -> Option<(&TicketFile, Version)> {
        let detail = self.hosts.get(&host)?.details.get(ticket)?;
        let file = detail
            .attempts
            .iter()
            .flat_map(|a| &a.files)
            .find(|f| f.key == key)
            .filter(|f| text_rank(f).is_some())?;
        Some((file, version_of(file, detail.summary.updated_ms)))
    }

    /// Whether some pane shows `ticket` of `host`.
    fn shows(&self, host: Host, ticket: &str) -> bool {
        self.shown
            .iter()
            .any(|(s, t)| s.host == host && t == ticket)
    }

    fn drop_unshown_files(&mut self) {
        let shown: HashSet<(Host, &str)> = self
            .shown
            .iter()
            .map(|(s, t)| (s.host, t.as_str()))
            .collect();
        self.files
            .retain(|(host, ticket, _), _| shown.contains(&(*host, ticket.as_str())));
    }

    /// Forget all of an unpaired or broken host, its baseline too. A read
    /// under way still lands, and is dropped then.
    pub(super) fn forget_host(&mut self, server_id: Uuid) {
        let host = Some(server_id);
        self.hosts.remove(&host);
        self.files.retain(|(h, _, _), _| *h != host);
        self.seen.retain(|(h, ..)| *h != host);
        self.picks.retain(|s, _| s.host != host);
        self.shown.retain(|s, _| s.host != host);
    }

    /// The host does not answer: what was read stays, marked, and a file
    /// that failed is read again once it answers.
    pub(super) fn host_silent(&mut self, server_id: Uuid, why: &str) {
        let held = self.hosts.entry(Some(server_id)).or_default();
        held.silent = Some(why.to_owned());
        held.asked = false;
    }

    /// The host is no longer followed: nothing is known of its link.
    pub(super) fn host_let_go(&mut self, server_id: Uuid) {
        if let Some(held) = self.hosts.get_mut(&Some(server_id)) {
            held.silent = None;
        }
    }

    /// A host that answers and serves no tickets.
    pub(super) fn host_too_old(&mut self, server_id: Uuid) {
        if let Some(held) = self.hosts.get_mut(&Some(server_id)) {
            held.asked = false;
        }
    }
}

impl AppCore {
    /// Every tickets pane that is open, in any set or session view, drawn
    /// or not: its tickets are followed so its marks are right when the
    /// owner comes back to it.
    fn open_ticket_panes(&self) -> BTreeSet<TicketsSource> {
        self.views
            .sets
            .iter()
            .flat_map(|s| &s.panes)
            .chain(&self.views.session_panes)
            .flat_map(|p| [&p.left, &p.right])
            .filter(|p| p.open)
            .filter_map(|p| match &p.content {
                Some(PaneContent::Tickets(source)) => Some(source.clone()),
                _ => None,
            })
            .collect()
    }

    /// The paired hosts some open pane reads, each with the tickets its
    /// panes show.
    pub(super) fn pane_watches(&self) -> BTreeMap<Uuid, BTreeSet<String>> {
        let mut out: BTreeMap<Uuid, BTreeSet<String>> = BTreeMap::new();
        for source in self.open_ticket_panes() {
            if let Some(host) = source.host {
                let tickets = out.entry(host).or_default();
                tickets.extend(self.ticket_panes.shown.get(&source).cloned());
            }
        }
        out
    }

    /// What the panes last heard of `host`: whether its runner answers,
    /// or why the host itself does not. `None` before anything.
    pub(super) fn pane_link(&self, host: Uuid) -> Option<Result<bool, &str>> {
        let held = self.ticket_panes.hosts.get(&Some(host))?;
        match &held.silent {
            Some(why) => Some(Err(why)),
            None => held.listing.as_ref().map(|l| Ok(l.connected)),
        }
    }

    /// This Mac's tickets as a status poll left them: the first status
    /// sets the baseline, whether or not a pane is open.
    pub(super) fn pane_status(&mut self) {
        let watched = self.open_ticket_panes().iter().any(|s| s.host.is_none());
        let held = self.ticket_panes.hosts.get(&None);
        if watched || held.is_none_or(|h| h.since.is_none()) {
            let listing = self.ticket_listing();
            let held = self.ticket_panes.hosts.entry(None).or_default();
            held.take_listing(listing);
        }
        self.refresh_ticket_panes();
    }

    /// Settle what each open pane shows and what is held for it. Called
    /// whenever a listing, a pick or a pane changed.
    pub(super) fn refresh_ticket_panes(&mut self) {
        let open = self.open_ticket_panes();
        for (host, held) in &mut self.ticket_panes.hosts {
            if host.is_some() && !open.iter().any(|s| s.host == *host) {
                held.stale = true;
            }
        }
        if open.is_empty() && self.ticket_panes.shown.is_empty() {
            return;
        }
        // Polls take this Mac's listing only while a pane reads it, so a
        // pane that shows nothing yet chooses from a fresh one.
        if self.dispatch.seen
            && open
                .iter()
                .any(|s| s.host.is_none() && !self.ticket_panes.shown.contains_key(s))
        {
            let listing = self.ticket_listing();
            let held = self.ticket_panes.hosts.entry(None).or_default();
            held.take_listing(listing);
        }
        let panes = &mut self.ticket_panes;
        let was = std::mem::take(&mut panes.shown);
        for source in open {
            let Some(listing) = panes
                .hosts
                .get(&source.host)
                .and_then(|h| h.listing.as_ref())
            else {
                continue;
            };
            let shown = choose(
                listing,
                &source.project,
                panes.picks.get(&source).map(String::as_str),
                was.get(&source).map(String::as_str),
            );
            if let Some(t) = shown {
                panes.shown.insert(source, t.id.clone());
            }
        }
        // This Mac's tickets are read whole from the status, which is in
        // memory, so those shown before are read again too: their rows
        // still say what is new. A paired host's come as reports.
        let local: BTreeSet<String> = panes
            .shown
            .iter()
            .filter(|(s, _)| s.host.is_none())
            .map(|(_, t)| t.clone())
            .chain(
                panes
                    .hosts
                    .get(&None)
                    .into_iter()
                    .flat_map(|h| h.details.keys().cloned()),
            )
            .collect();
        for id in local {
            let Some(detail) = self.ticket_detail(&id, &[]) else {
                continue;
            };
            let paths = self.ticket_file_paths(&id);
            let held = self.ticket_panes.hosts.entry(None).or_default();
            held.details.insert(id.clone(), detail);
            held.paths.insert(id, paths);
        }
        // A ticket that left its host's listing and is on no pane is not
        // drawn by any row.
        let panes = &mut self.ticket_panes;
        let shown = &panes.shown;
        for (host, held) in &mut panes.hosts {
            let Some(listing) = &held.listing else {
                continue;
            };
            let listed: HashSet<&str> = listing.tickets.iter().map(|t| t.id.as_str()).collect();
            let keep = |id: &String| {
                listed.contains(id.as_str())
                    || shown.iter().any(|(s, t)| s.host == *host && t == id)
            };
            held.details.retain(|id, _| keep(id));
            held.paths.retain(|id, _| keep(id));
        }
    }

    /// The pane's own actions, split out of `dispatch`.
    pub(super) fn ticket_pane_action(&mut self, action: AppAction, out: &mut Out) {
        match action {
            AppAction::PickPaneTicket {
                source,
                ticket,
                on_screen,
            } => {
                self.leave_ticket(&source, ticket.as_deref(), on_screen);
                match ticket {
                    Some(id) => self.ticket_panes.picks.insert(source, id),
                    None => self.ticket_panes.picks.remove(&source),
                };
                self.refresh_ticket_panes();
                self.follow_hosts(out);
            }
            AppAction::PaneFileWanted {
                source,
                ticket,
                key,
            } => self.want_pane_file(source.host, ticket, key, out),
            AppAction::PaneFileLanded {
                host,
                ticket,
                key,
                result,
            } => {
                let id = (host, ticket, key);
                let Some(version) = self.ticket_panes.reading.remove(&id) else {
                    return;
                };
                if !self.ticket_panes.shows(host, &id.1) {
                    return;
                }
                let held = self.ticket_panes.files.entry(id).or_default();
                match result {
                    Ok(body) => {
                        held.body = Some((version, body));
                        held.failed = None;
                    }
                    Err(why) => held.failed = Some((version, why)),
                }
            }
            AppAction::PaneGroupSeen {
                source,
                ticket,
                stage,
                n,
            } => {
                self.ticket_panes
                    .seen
                    .insert((source.host, ticket, stage, n));
            }
            AppAction::ListHostTickets { host } => {
                let paired = self.usable_host(host).cloned();
                if let Some(paired) = paired
                    && !self.read_only
                {
                    let held = self.ticket_panes.hosts.entry(Some(host)).or_default();
                    if !held.asked {
                        held.asked = true;
                        held.failed = None;
                        out.push(Effect::ListHostTickets(paired));
                    }
                }
            }
            _ => unreachable!("not a tickets pane action"),
        }
    }

    /// What was on screen of the ticket a pick leaves behind was looked
    /// at. Letting the pane follow again leaves none behind.
    fn leave_ticket(
        &mut self,
        source: &TicketsSource,
        pick: Option<&str>,
        on_screen: Vec<(String, u32)>,
    ) {
        let panes = &mut self.ticket_panes;
        let Some(left) = panes.shown.get(source) else {
            return;
        };
        if pick.is_some_and(|p| p != left) {
            panes.seen.extend(
                on_screen
                    .into_iter()
                    .map(|(stage, n)| (source.host, left.clone(), stage, n)),
            );
        }
    }

    /// Read a file unless its current content is held or it is on its
    /// way. This Mac's texts take the ticket page's own read, through
    /// Dispatch, which holds them to the ticket's directory.
    fn want_pane_file(&mut self, host: Host, ticket: String, key: String, out: &mut Out) {
        let Some((file, version)) = self.ticket_panes.listed(host, &ticket, &key) else {
            return;
        };
        let image = file.image;
        if !image && !file.inline {
            return;
        }
        if host.is_none() && !image {
            if let Some(path) = self.pane_path(&ticket, &key).cloned() {
                self.read_artifact(ticket, path, out);
            }
            return;
        }
        let id = (host, ticket, key);
        let panes = &self.ticket_panes;
        let current = panes
            .files
            .get(&id)
            .and_then(|f| f.body.as_ref())
            .is_some_and(|(v, _)| *v == version);
        if current || panes.reading.contains_key(&id) || panes.reading.len() >= FILES_IN_FLIGHT {
            return;
        }
        let (ticket, key) = (id.1.clone(), id.2.clone());
        let effect = match host {
            None => {
                let Some(path) = self.pane_path(&ticket, &key).cloned() else {
                    return;
                };
                Effect::ReadEvidenceFile(EvidenceRequest { ticket, key, path })
            }
            Some(server_id) => {
                let Some(host) = self.usable_host(server_id).cloned() else {
                    return;
                };
                Effect::ReadHostFile { host, ticket, key }
            }
        };
        self.ticket_panes.reading.insert(id, version);
        out.push(effect);
    }

    fn pane_path(&self, ticket: &str, key: &str) -> Option<&PathBuf> {
        self.ticket_panes
            .hosts
            .get(&None)?
            .paths
            .get(ticket)?
            .get(key)
    }

    /// A paired host's listing.
    pub(super) fn pane_listing(&mut self, server_id: Uuid, listing: TicketListing, out: &mut Out) {
        let panes = &mut self.ticket_panes;
        let held = panes.hosts.entry(Some(server_id)).or_default();
        if held.silent.is_some() {
            for ((host, ..), file) in &mut panes.files {
                if *host == Some(server_id) {
                    file.failed = None;
                }
            }
        }
        let was_stale = held.stale;
        held.take_listing(listing);
        if was_stale && !held.stale {
            panes.shown.retain(|s, _| s.host != Some(server_id));
        }
        self.refresh_ticket_panes();
        self.follow_hosts(out);
    }

    /// A ticket of a paired host, read in full.
    pub(super) fn pane_detail(&mut self, server_id: Uuid, detail: TicketDetail) {
        let held = self.ticket_panes.hosts.entry(Some(server_id)).or_default();
        held.failed = None;
        held.details.insert(detail.summary.id.clone(), detail);
    }

    /// A paired host refused a pane's read.
    pub(super) fn pane_failed(&mut self, server_id: Uuid, why: String) {
        let held = self.ticket_panes.hosts.entry(Some(server_id)).or_default();
        held.asked = false;
        held.failed = Some(why);
    }

    /// The tick's part: files of tickets no pane shows any more go.
    pub(super) fn ticket_pane_tick(&mut self) {
        self.refresh_ticket_panes();
        self.ticket_panes.drop_unshown_files();
    }

    // --- what the pane draws

    /// The pane's tickets as they stand.
    #[must_use]
    pub fn pane_tickets(&self, source: &TicketsSource) -> PaneTickets<'_> {
        let panes = &self.ticket_panes;
        let held = panes.hosts.get(&source.host);
        let shown = panes.shown.get(source).map(String::as_str);
        PaneTickets {
            listing: held.and_then(|h| h.listing.as_ref()),
            shown,
            picked: shown.is_some() && panes.picks.get(source).map(String::as_str) == shown,
            detail: held.zip(shown).and_then(|(h, id)| h.details.get(id)),
        }
    }

    /// The rows of the pane's list: the project's open tickets, the last
    /// written first, and the shown one when it is closed.
    #[must_use]
    pub fn pane_ticket_rows(&self, source: &TicketsSource) -> Vec<&TicketSummary> {
        let tickets = self.pane_tickets(source);
        let mut rows: Vec<&TicketSummary> = tickets
            .listing
            .iter()
            .flat_map(|l| &l.tickets)
            .filter(|t| t.project == source.project)
            .filter(|t| t.state != "closed" || Some(t.id.as_str()) == tickets.shown)
            .collect();
        // What waits comes first; then by age, so a row a hand is about
        // to click does not move on every write.
        rows.sort_by_key(|t| (!t.waits, Reverse(t.created_ms)));
        rows
    }

    /// The shown ticket's attempts with their files, newest first.
    #[must_use]
    pub fn pane_groups(&self, source: &TicketsSource) -> Vec<EvidenceGroup<'_>> {
        self.pane_tickets(source)
            .detail
            .map_or_else(Vec::new, |detail| {
                groups(detail, |a| {
                    self.ticket_panes.is_new(source.host, &detail.summary.id, a)
                })
            })
    }

    /// Whether `ticket` has evidence that landed since launch and was not
    /// looked at. Only a ticket some pane has read can say so: a listing's
    /// `updated_ms` moves on any write.
    #[must_use]
    pub fn pane_ticket_new(&self, source: &TicketsSource, ticket: &str) -> bool {
        self.ticket_panes
            .hosts
            .get(&source.host)
            .and_then(|h| h.details.get(ticket))
            .is_some_and(|d| {
                d.attempts
                    .iter()
                    .any(|a| self.ticket_panes.is_new(source.host, ticket, a))
            })
    }

    /// What is held of a file of the shown ticket. A body read before the
    /// file changed is drawn until the new one lands.
    #[must_use]
    pub fn pane_file(&self, source: &TicketsSource, ticket: &str, key: &str) -> PaneFile<'_> {
        let panes = &self.ticket_panes;
        let Some((file, version)) = panes.listed(source.host, ticket, key) else {
            return PaneFile::Failed("no longer listed".into());
        };
        if source.host.is_none() && !file.image {
            let Some(path) = self.pane_path(ticket, key) else {
                return PaneFile::Reading;
            };
            if let Some(text) = self.dispatch.artifacts.get(path) {
                return PaneFile::Text { text, cut: false };
            }
            return match self.artifact_read(path) {
                Some(r) if r.missing() => PaneFile::Failed("not written yet".into()),
                Some(r) => r.failed.clone().map_or(PaneFile::Reading, PaneFile::Failed),
                None if !self.dispatch.connected => {
                    PaneFile::Failed("Dispatch is not running".into())
                }
                None => PaneFile::Reading,
            };
        }
        let id = (source.host, ticket.to_owned(), key.to_owned());
        let Some(held) = panes.files.get(&id) else {
            return PaneFile::Reading;
        };
        match (&held.body, &held.failed) {
            (_, Some((at, why))) if *at == version && !panes.reading.contains_key(&id) => {
                PaneFile::Failed(why.clone())
            }
            (Some((_, FileBody::Picture(p))), _) => PaneFile::Picture(p),
            (Some((_, FileBody::Text { text, cut })), _) => PaneFile::Text { text, cut: *cut },
            (None, _) => PaneFile::Reading,
        }
    }

    /// Whether drawing a file of the shown ticket should ask for it now:
    /// its content is not held, no read of it is under way or failed, and
    /// fewer than [`FILES_IN_FLIGHT`] are.
    #[must_use]
    pub fn pane_file_due(&self, source: &TicketsSource, ticket: &str, key: &str) -> bool {
        let panes = &self.ticket_panes;
        let Some((file, version)) = panes.listed(source.host, ticket, key) else {
            return false;
        };
        if source.host.is_none() && !file.image {
            return self
                .ticket(ticket)
                .zip(self.pane_path(ticket, key))
                .is_some_and(|(t, path)| self.artifact_read_due(t, path));
        }
        if let Some(host) = source.host
            && (self.usable_host(host).is_none()
                || panes
                    .hosts
                    .get(&Some(host))
                    .is_some_and(|h| h.silent.is_some()))
        {
            return false;
        }
        let id = (source.host, ticket.to_owned(), key.to_owned());
        let settled = panes.files.get(&id).is_some_and(|f| {
            f.body.as_ref().is_some_and(|(v, _)| *v == version)
                || f.failed.as_ref().is_some_and(|(v, _)| *v == version)
        });
        !settled && !panes.reading.contains_key(&id) && panes.reading.len() < FILES_IN_FLIGHT
    }

    /// The one line on what is wrong with the pane's source, if anything:
    /// what is drawn below it is then the last read.
    #[must_use]
    pub fn pane_tickets_note(&self, source: &TicketsSource) -> Option<String> {
        let held = self.ticket_panes.hosts.get(&source.host);
        let listing = held.and_then(|h| h.listing.as_ref());
        let read = listing.is_some();
        let Some(server_id) = source.host else {
            return (!self.dispatch.connected).then(|| {
                if read {
                    "Dispatch is not running; this is the last read.".to_owned()
                } else {
                    "Dispatch is not running.".to_owned()
                }
            });
        };
        let Some(hosts) = self.paired_hosts() else {
            return Some("The paired hosts have not been read.".into());
        };
        let Some(host) = hosts.iter().find(|h| h.server_id == server_id) else {
            return Some("The pairing with this Mac's tickets was removed.".into());
        };
        let name = &host.name;
        if let Some(why) = host.broken {
            return Some(format!("Pair {name} again: {}.", why.why()));
        }
        if self.read_only {
            return Some(
                "Another Switchboard owns the store, so this one follows no paired host.".into(),
            );
        }
        if self.host_serves_tickets(server_id) == Some(false) {
            return Some(format!(
                "{name} runs a Switchboard too old to serve tickets; update it."
            ));
        }
        if let Some(why) = held.and_then(|h| h.silent.as_ref()) {
            return Some(if read {
                format!("{name} is not answering; this is the last read. ({why})")
            } else {
                format!("{name} is not answering. ({why})")
            });
        }
        if let Some(why) = held.and_then(|h| h.failed.as_ref()) {
            return Some(format!("{name} refused the last read: {why}."));
        }
        match listing {
            None => Some(format!("Reading {name}'s tickets…")),
            Some(l) if !l.connected => Some(format!(
                "{name}'s Dispatch runner is not answering; this is the last read."
            )),
            Some(_) => None,
        }
    }

    /// The projects of this Mac a tickets pane can show, by name.
    #[must_use]
    pub fn pane_projects(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .dispatch
            .status
            .projects
            .iter()
            .map(|p| p.name.clone())
            .collect();
        names.sort();
        names
    }

    /// The paired hosts a tickets pane can read.
    pub fn pane_hosts(&self) -> impl Iterator<Item = &PairedHost> {
        self.paired_hosts()
            .unwrap_or_default()
            .iter()
            .filter(|h| h.broken.is_none())
    }

    /// The projects of the paired host `host`, as the chooser lists them.
    #[must_use]
    pub fn pane_host_projects(&self, host: Uuid) -> HostProjects {
        if self.read_only {
            return HostProjects::Failed("another Switchboard owns the store".into());
        }
        if self.host_serves_tickets(host) == Some(false) {
            return HostProjects::Failed("too old to serve tickets; update it".into());
        }
        let Some(held) = self.ticket_panes.hosts.get(&Some(host)) else {
            return HostProjects::Unasked;
        };
        if let Some(listing) = &held.listing {
            let mut names: Vec<String> = listing.projects.iter().map(|p| p.name.clone()).collect();
            names.sort();
            return HostProjects::Known(names);
        }
        match (held.asked, held.silent.as_ref().or(held.failed.as_ref())) {
            (true, _) => HostProjects::Asking,
            (false, Some(why)) => HostProjects::Failed(why.clone()),
            (false, None) => HostProjects::Unasked,
        }
    }

    /// The name a pane's header gives its host; `None` for this Mac.
    #[must_use]
    pub fn pane_host_name(&self, source: &TicketsSource) -> Option<String> {
        source.host.map(|id| self.wait_host_name(&id.to_string()))
    }
}
