//! Hosts this Mac paired with as a read device, and what is known of
//! them: the pairings as loaded, what each host last said, and the last
//! read of each ticket a wait asked about. A standing agent's ticket
//! wait on another Mac is armed and fired from here; the wait itself is
//! the same item record as a local one, with the host's `server_id` in
//! `TicketWait.host`. An open tickets pane follows a host over the same
//! link, for the listing and tickets it draws (`ticket_pane.rs`).
//!
//! Nothing about the other host's tickets is kept on disk. The items, the
//! views and the pairings together say which hosts to follow, and every
//! follow begins with a read, so a gate asked while the app was shut is
//! caught on the first read, as locally.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, SystemTime};

use switchboard_control as wire;
use uuid::Uuid;

use super::action::{AppAction, AppCore, Clock, Effect, Out};
use super::decision_subs::{HostProject, Place, ProjectNow};
use super::items::{ItemState, TicketWait};
use super::tickets::TicketDetail;
use crate::ports::dispatch::TicketView;
use crate::ports::paired_hosts::{
    FoundHost, HostListing, HostReport, HostTicket, HostWatch, PairRequest, PairedHost,
};
use crate::ports::remote::{DEFAULT_REMOTE_PORT, Scope};

/// How long a ticket read stays good for arming when no live follow
/// watches the ticket: enough for the agent to run its command again.
pub const READ_FRESH: Duration = Duration::from_secs(30);

/// How long a paired host may go unanswered, while a wait is armed on
/// it or a project there is subscribed to, before the owner is told.
/// Counted on the monotonic clock, which stops in sleep, so waking raises
/// nothing before the first reconnect.
pub const HOST_SILENCE: Duration = Duration::from_mins(10);

/// The chip of a remote wait whose host does not answer.
pub const HOST_DOWN_CHIP: &str = "host not answering";

/// The chip of a remote wait whose host answers and its runner does not.
pub const HOST_RUNNER_DOWN_CHIP: &str = "its runner not answering";

/// What happens once a save of the pairings lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostsThen {
    Nothing,
    /// A pairing was made: the record kept, and the item it replaced,
    /// whose token goes once the file no longer names it.
    Paired {
        token_id: Uuid,
        replaced: Option<Uuid>,
        name: String,
    },
    /// A pairing was removed or broke: its Keychain item goes.
    Forget {
        token_id: Uuid,
    },
}

/// Where Settings' pairing form stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PairFlow {
    #[default]
    Idle,
    LookingUp,
    /// Found; the owner compares the key, then types the code.
    Found(FoundHost),
    Pairing(FoundHost),
    /// The last step failed: why.
    Failed(String),
    /// Paired with the host of this name.
    Paired(String),
}

/// What a paired host last said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostLive {
    /// The host answered since it was last silent.
    pub reached: bool,
    /// The host serves tickets, once known.
    pub tickets: Option<bool>,
    /// The host's runner did not answer its last poll.
    pub runner_down: bool,
    /// While the host does not answer: since when, on the monotonic
    /// clock, and whether the owner was told in this outage. A ticket
    /// read ends it; an `/info` answer alone does not, or a host whose
    /// next step always fails would never be told of.
    pub silent: Option<(Duration, bool)>,
    /// Why it last did not answer, and when.
    pub error: Option<(SystemTime, String)>,
}

/// What of a paired host stops its waits firing.
#[derive(Clone, Copy)]
enum Down {
    Host,
    Runner,
}

impl HostLive {
    fn down(&self) -> Option<Down> {
        if self.silent.is_some() {
            Some(Down::Host)
        } else if self.runner_down {
            Some(Down::Runner)
        } else {
            None
        }
    }
}

/// The paired hosts as the core holds them. Transient but for `hosts`,
/// which mirrors `paired-hosts.json`.
#[derive(Debug, Clone, Default)]
pub struct PairedState {
    /// `None` until the file loads; an unreadable file stays `None`, so
    /// nothing is ended or written over on a guess.
    pub(super) hosts: Option<Vec<PairedHost>>,
    pub(super) live: BTreeMap<Uuid, HostLive>,
    /// The last read of each ticket asked about, with when it came.
    pub(super) results: BTreeMap<(Uuid, String), (SystemTime, HostTicket)>,
    /// The reads under way.
    pub(super) reading: BTreeSet<(Uuid, String)>,
    /// The last read of each project a subscription asked about, by its
    /// lower-case name, with when it came.
    pub(super) projects: BTreeMap<(Uuid, String), (SystemTime, HostProject)>,
    /// The project reads under way, by the same key.
    pub(super) reading_projects: BTreeSet<(Uuid, String)>,
    /// The follow set last handed to the link.
    pub(super) following: Vec<HostWatch>,
    pub(super) flow: PairFlow,
}

/// A refused arm or subscription: why, and the read it wants started, of
/// a ticket or a project.
pub(super) type Refusal = (String, Option<(Uuid, String)>);

/// The addresses typed in the form: comma separated, each given the
/// default port when it has none.
#[must_use]
pub fn parse_addresses(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(|a| {
            let bracketed_v6 = a.starts_with('[') && a.contains("]:");
            let bare_v6 = !a.starts_with('[') && a.matches(':').count() > 1;
            let has_port =
                bracketed_v6 || (!bare_v6 && !a.starts_with('[') && a.rsplit_once(':').is_some());
            if has_port {
                a.to_owned()
            } else if bare_v6 {
                format!("[{a}]:{DEFAULT_REMOTE_PORT}")
            } else {
                format!("{a}:{DEFAULT_REMOTE_PORT}")
            }
        })
        .collect()
}

fn usable(h: &PairedHost) -> bool {
    h.broken.is_none()
}

/// What ends a wait on a pairing that was removed or broke.
fn unpaired_event(ticket: &str, host: &str) -> String {
    format!("ticket {ticket} on {host}: the pairing with {host} was removed; the wait ended")
}

impl AppCore {
    /// The pairings, once loaded.
    #[must_use]
    pub fn paired_hosts(&self) -> Option<&[PairedHost]> {
        self.paired.hosts.as_deref()
    }

    /// Where the pairing form stands.
    #[must_use]
    pub fn pair_flow(&self) -> &PairFlow {
        &self.paired.flow
    }

    /// The follow set last handed to the link.
    #[must_use]
    pub fn host_follows(&self) -> &[HostWatch] {
        &self.paired.following
    }

    pub(super) fn usable_host(&self, server_id: Uuid) -> Option<&PairedHost> {
        self.paired_host(server_id).filter(|h| usable(h))
    }

    /// Whether the host serves tickets, once it said.
    pub(super) fn host_serves_tickets(&self, server_id: Uuid) -> Option<bool> {
        self.paired.live.get(&server_id)?.tickets
    }

    fn paired_host(&self, server_id: Uuid) -> Option<&PairedHost> {
        self.paired
            .hosts
            .as_ref()?
            .iter()
            .find(|h| h.server_id == server_id)
    }

    /// The pairing a wait's stored host names.
    fn pairing_named(&self, stored: &str) -> Option<&PairedHost> {
        Uuid::parse_str(stored)
            .ok()
            .and_then(|id| self.paired_host(id))
    }

    /// A wait's host as people read it: the pairing's current name, or
    /// what is stored when no pairing has it.
    #[must_use]
    pub fn wait_host_name(&self, stored: &str) -> String {
        self.pairing_named(stored)
            .map_or_else(|| stored.to_owned(), |h| h.name.clone())
    }

    /// The chip of an armed wait on `stored`'s host, if it cannot fire
    /// now.
    #[must_use]
    pub fn wait_host_chip(&self, stored: &str) -> Option<&'static str> {
        let id = Uuid::parse_str(stored).ok()?;
        self.paired.live.get(&id)?.down().map(|down| match down {
            Down::Host => HOST_DOWN_CHIP,
            Down::Runner => HOST_RUNNER_DOWN_CHIP,
        })
    }

    /// How a pairing stands, as Settings says it. Only a followed host
    /// holds a connection; what a one-shot read learnt of another is
    /// not kept current, so it is not said.
    #[must_use]
    pub fn paired_host_standing(&self, host: &PairedHost) -> String {
        if let Some(why) = host.broken {
            return format!("pair again: {}", why.why());
        }
        let Some(watch) = self
            .paired
            .following
            .iter()
            .find(|w| w.host.server_id == host.server_id)
        else {
            return "idle: no wait is armed on it and no agent subscribes to it".to_owned();
        };
        // `live` counts a host silent until a read for a wait or a
        // subscription, so one followed for a pane alone goes by what the
        // pane heard.
        if watch.tickets.is_empty()
            && watch.projects.is_empty()
            && self.host_serves_tickets(host.server_id) != Some(false)
            && let Some(link) = self.pane_link(host.server_id)
        {
            return match link {
                Err(why) => format!("not answering: {why}"),
                Ok(true) => "connected".to_owned(),
                Ok(false) => "connected; its Dispatch runner is not answering".to_owned(),
            };
        }
        let Some(live) = self.paired.live.get(&host.server_id) else {
            return "connecting".to_owned();
        };
        match live.down() {
            Some(Down::Host) => format!(
                "not answering: {}",
                live.error.as_ref().map_or("", |(_, e)| e.as_str())
            ),
            _ if live.tickets == Some(false) => {
                "runs a Switchboard too old to serve tickets; update it".to_owned()
            }
            Some(Down::Runner) => "connected; its Dispatch runner is not answering".to_owned(),
            None if live.reached => "connected".to_owned(),
            None => "connecting".to_owned(),
        }
    }

    /// The views with each ticket wait's stored `server_id` replaced by
    /// the host's current name, as every helper read and the card say it.
    pub(super) fn name_wait_hosts(&self, views: &mut [wire::ItemView]) {
        for t in views
            .iter_mut()
            .filter_map(|v| v.waits_on.as_mut()?.ticket.as_mut())
        {
            if let Some(stored) = t.host.as_deref() {
                t.host = Some(self.wait_host_name(stored));
            }
        }
    }

    /// What `list --waits` adds to an armed wait that cannot fire now,
    /// by the host as the views name it (`None` is this Mac).
    #[must_use]
    pub fn hosts_down(&self) -> Vec<(Option<String>, String)> {
        let mut out = Vec::new();
        if !self.dispatch.connected {
            out.push((None, "Dispatch's runner is not answering".to_owned()));
        }
        for h in self.paired.hosts.iter().flatten() {
            let Some(down) = self.paired.live.get(&h.server_id).and_then(HostLive::down) else {
                continue;
            };
            let said = match down {
                Down::Host => format!("{} is not answering", h.name),
                Down::Runner => format!("{}'s Dispatch runner is not answering", h.name),
            };
            out.push((Some(h.name.clone()), said));
        }
        out
    }

    /// The host `--host` names: `None` for this Mac, else the pairing.
    /// Matched as `local` or `localhost`, then a pairing's `server_id`,
    /// then a name ignoring case; a name only this Mac has is local.
    ///
    /// # Errors
    /// The name is unknown, names more than one host, or its pairing is
    /// broken.
    pub(super) fn resolve_wait_host(&self, name: &str) -> Result<Option<PairedHost>, String> {
        if ["local", "localhost"]
            .iter()
            .any(|l| name.eq_ignore_ascii_case(l))
        {
            return Ok(None);
        }
        let here = self
            .identity
            .as_ref()
            .filter(|i| i.server_name.eq_ignore_ascii_case(name));
        let Some(hosts) = self.paired.hosts.as_ref() else {
            if here.is_some() {
                return Ok(None);
            }
            return Err("the paired hosts could not be read, so no other host can be named".into());
        };
        let by_id = Uuid::parse_str(name)
            .ok()
            .and_then(|id| hosts.iter().find(|h| h.server_id == id));
        let host = if let Some(h) = by_id {
            h
        } else {
            let named: Vec<&PairedHost> = hosts
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case(name))
                .collect();
            match (named.as_slice(), here) {
                ([], Some(_)) => return Ok(None),
                ([], None) => {
                    let known: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
                    return Err(if known.is_empty() {
                        format!(
                            "no host is paired, so none is called {name}; the owner pairs one in Settings > Paired hosts"
                        )
                    } else {
                        format!(
                            "no paired host is called {name}; the paired hosts are {}",
                            known.join(", ")
                        )
                    });
                }
                ([one], None) => *one,
                (many, here) => {
                    let mut ids: Vec<String> =
                        many.iter().map(|h| h.server_id.to_string()).collect();
                    if here.is_some() {
                        ids.insert(0, "local".into());
                    }
                    return Err(format!(
                        "{name} names more than one host; give --host one of {}",
                        ids.join(", ")
                    ));
                }
            }
        };
        if let Some(why) = host.broken {
            return Err(format!(
                "the pairing with {} is broken ({}); the owner pairs it again in Settings > Paired hosts",
                host.name,
                why.why()
            ));
        }
        Ok(Some(host.clone()))
    }

    /// Whether a live follow watches `ticket` on `host`.
    fn followed(&self, host: Uuid, ticket: &str) -> bool {
        self.paired.live.get(&host).is_some_and(|l| l.reached)
            && self
                .paired
                .following
                .iter()
                .any(|w| w.host.server_id == host && w.tickets.iter().any(|t| t == ticket))
    }

    /// The ticket a wait on another host arms on, from the last read of
    /// it, or why not. A read is current while a live follow watches the
    /// ticket, and otherwise for [`READ_FRESH`] on the wall clock, since
    /// the monotonic one stops in sleep. Every refusal asks for a fresh
    /// read unless one is under way, so a rerun on a reachable host arms.
    ///
    /// # Errors
    /// Why the wait is not armed, and the read to start.
    pub(super) fn remote_ticket(
        &self,
        host: &PairedHost,
        ticket: &str,
        now: Clock,
    ) -> Result<TicketView, Refusal> {
        let name = &host.name;
        let read = (!self
            .paired
            .reading
            .contains(&(host.server_id, ticket.to_owned())))
        .then(|| (host.server_id, ticket.to_owned()));
        if ticket
            .chars()
            .any(|c| matches!(c, '/' | '?' | '#' | '%') || c.is_control())
        {
            return Err((format!("{ticket} cannot be a ticket id"), None));
        }
        let live = self.paired.live.get(&host.server_id);
        if live.and_then(|l| l.tickets) == Some(false) {
            return Err((
                format!(
                    "{name} runs a Switchboard too old to serve tickets; update it; no wait was armed"
                ),
                read,
            ));
        }
        let fresh = |at: SystemTime| {
            self.followed(host.server_id, ticket)
                || now.wall.duration_since(at).unwrap_or_default() <= READ_FRESH
        };
        let result = self
            .paired
            .results
            .get(&(host.server_id, ticket.to_owned()))
            .filter(|(at, _)| fresh(*at));
        match result {
            Some((
                _,
                HostTicket {
                    connected: false, ..
                },
            )) => Err((
                format!("{name}'s Dispatch runner is not answering; no wait was armed"),
                read,
            )),
            Some((_, HostTicket { view: None, .. })) => Err((
                format!("{name} has no ticket {ticket}; no wait was armed"),
                read,
            )),
            Some((_, HostTicket { view: Some(v), .. })) => Ok((**v).clone()),
            None => match live.and_then(|l| l.error.as_ref()) {
                Some((at, why)) if fresh(*at) && live.is_some_and(|l| l.silent.is_some()) => Err((
                    format!("{name} is not answering ({why}); no wait was armed"),
                    read,
                )),
                _ => Err((
                    format!(
                        "reading ticket {ticket} on {name}; no wait was armed yet, {} in a few seconds",
                        wire::ARM_STILL_READING
                    ),
                    read,
                )),
            },
        }
    }

    /// `project` of a paired host for a new subscription, from the last
    /// read of it, or why not. Current as [`Self::remote_ticket`] has it:
    /// while a live follow reads the project, else for [`READ_FRESH`].
    ///
    /// # Errors
    /// Why nothing is subscribed, and the read to start.
    pub(super) fn remote_project(
        &self,
        host: &PairedHost,
        project: &str,
        now: Clock,
    ) -> Result<&HostProject, Refusal> {
        let name = &host.name;
        let key = (host.server_id, project.to_ascii_lowercase());
        let read = self.project_read_due(host.server_id, project);
        let live = self.paired.live.get(&host.server_id);
        if live.and_then(|l| l.tickets) == Some(false) {
            return Err((
                format!("{name} runs a Switchboard too old to serve tickets; update it"),
                read,
            ));
        }
        let followed = live.is_some_and(|l| l.reached)
            && self.paired.following.iter().any(|w| {
                w.host.server_id == host.server_id
                    && w.projects.iter().any(|p| p.eq_ignore_ascii_case(project))
            });
        let recent = |at: SystemTime| now.wall.duration_since(at).unwrap_or_default() <= READ_FRESH;
        match self.paired.projects.get(&key) {
            // An answer that refuses is never held on to: the next call
            // reads again.
            Some((at, held)) if followed || recent(*at) => {
                if held.connected {
                    Ok(held)
                } else {
                    Err((format!("{name}'s Dispatch runner is not answering"), read))
                }
            }
            _ => match live.and_then(|l| l.error.as_ref()) {
                Some((at, why)) if recent(*at) && live.is_some_and(|l| l.silent.is_some()) => {
                    Err((format!("{name} is not answering ({why})"), read))
                }
                _ => Err((
                    format!(
                        "reading {project} on {name}; nothing was subscribed yet, {} in a few seconds",
                        wire::ARM_STILL_READING
                    ),
                    read,
                )),
            },
        }
    }

    /// The read of `project` a refusal starts, unless one is under way.
    pub(super) fn project_read_due(
        &self,
        server_id: Uuid,
        project: &str,
    ) -> Option<(Uuid, String)> {
        (!self
            .paired
            .reading_projects
            .contains(&(server_id, project.to_ascii_lowercase())))
        .then(|| (server_id, project.to_owned()))
    }

    /// Start a read a subscription asked for.
    pub(super) fn start_project_read(&mut self, server_id: Uuid, project: String, out: &mut Out) {
        let Some(host) = self.paired_host(server_id).cloned() else {
            return;
        };
        let key = (server_id, project.to_ascii_lowercase());
        if self.paired.reading_projects.insert(key) {
            out.push(Effect::ReadHostProjects {
                host,
                projects: vec![project],
            });
        }
    }

    /// A read of a paired host's list for subscriptions: the waits there
    /// and the subscriptions are judged on it together, in one save.
    fn project_listing(
        &mut self,
        host: &PairedHost,
        read: &HostListing,
        now: Clock,
        out: &mut Out,
    ) {
        let server_id = host.server_id;
        let listing = &read.listing;
        let live = self.paired.live.entry(server_id).or_default();
        live.silent = None;
        live.error = None;
        live.runner_down = !listing.connected;
        let mut views = HashMap::new();
        for (ticket, read) in &read.reads {
            let key = (server_id, ticket.clone());
            self.paired.reading.remove(&key);
            self.paired.results.insert(key, (now.wall, read.clone()));
            views.insert(ticket.clone(), read.view.as_deref().cloned());
        }
        let mut projects = Vec::new();
        for asked in &read.projects {
            let project = listing.project(asked);
            let name = project.map_or(asked.as_str(), |p| p.name.as_str());
            let tickets: Vec<TicketDetail> = listing
                .tickets
                .iter()
                .filter(|t| t.project == name)
                .filter_map(|t| {
                    // The ticket read in full came after the list.
                    let full = read.details.iter().find(|d| d.summary.id == t.id);
                    full.cloned().or_else(|| {
                        t.decisions
                            .iter()
                            .any(|d| d.state == "pending")
                            .then(|| TicketDetail {
                                summary: t.clone(),
                                ..TicketDetail::default()
                            })
                    })
                })
                .collect();
            let current = ProjectNow::of(asked, project, &tickets, |_, file| {
                Some(Place::Key(file.key.clone()))
            });
            let key = (server_id, asked.to_ascii_lowercase());
            self.paired.reading_projects.remove(&key);
            let held = HostProject {
                connected: listing.connected,
                now: current.clone(),
                known: listing.projects.iter().map(|p| p.name.clone()).collect(),
            };
            self.paired.projects.insert(key, (now.wall, held));
            projects.push(current);
        }
        // Nothing is judged from a read whose runner is away: its
        // tickets are stale and its absences not real.
        if listing.connected {
            let stored = server_id.to_string();
            self.fire_ticket_waits(Some(&stored), Some(&host.name), &views, &projects, now, out);
        }
    }

    /// Start a read the arm asked for.
    pub(super) fn start_host_read(&mut self, server_id: Uuid, ticket: String, out: &mut Out) {
        let Some(host) = self.paired_host(server_id).cloned() else {
            return;
        };
        if self.paired.reading.insert((server_id, ticket.clone())) {
            out.push(Effect::ReadHostTicket { host, ticket });
        }
    }

    /// The paired-host actions, split out of `dispatch`.
    pub(super) fn paired_action(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        match action {
            AppAction::PairedHostsLoaded(result) => match result {
                Ok(hosts) => {
                    self.paired.hosts = Some(hosts);
                    self.follow_hosts(out);
                }
                Err(e) => self.error(format!("paired hosts not read: {e}")),
            },
            AppAction::LookUpHost { addresses } => {
                let addresses = parse_addresses(&addresses);
                if addresses.is_empty() {
                    self.paired.flow = PairFlow::Failed("type the other Mac's address".into());
                    return;
                }
                self.paired.flow = PairFlow::LookingUp;
                out.push(Effect::LookUpHost(addresses));
            }
            AppAction::HostFound(result) => self.host_found(result),
            AppAction::PairHost { code } => self.pair_host(&code, out),
            AppAction::HostPaired(result) => self.host_paired(result, out),
            AppAction::RemoveHostPairing(server_id) => self.remove_pairing(server_id, now, out),
            AppAction::PairedHostsSaved {
                hosts,
                result,
                then,
            } => self.pairings_saved(hosts, result, then, out),
            AppAction::HostReported { server_id, report } => {
                self.host_reported(server_id, report, now, out);
            }
            _ => unreachable!("not a paired-host action"),
        }
    }

    fn host_found(&mut self, result: Result<FoundHost, String>) {
        if !matches!(self.paired.flow, PairFlow::LookingUp) {
            return;
        }
        self.paired.flow = match result {
            Err(e) => PairFlow::Failed(e),
            Ok(found) if self.identity.as_ref().map(|i| i.server_id) == Some(found.server_id) => {
                PairFlow::Failed("that address is this Mac".into())
            }
            Ok(found) if !found.tickets => PairFlow::Failed(format!(
                "{} runs a Switchboard too old to serve tickets; update it",
                found.name
            )),
            Ok(found) => PairFlow::Found(found),
        };
    }

    fn pair_host(&mut self, code: &str, out: &mut Out) {
        let PairFlow::Found(found) = &self.paired.flow else {
            return;
        };
        let found = found.clone();
        if self.read_only {
            self.paired.flow =
                PairFlow::Failed("another Switchboard owns the store; nothing is written".into());
            return;
        }
        if self.paired.hosts.is_none() {
            self.paired.flow = PairFlow::Failed(
                "the paired hosts file could not be read; it is not written over".into(),
            );
            return;
        }
        let code = code.trim();
        if code.is_empty() {
            return;
        }
        let device_name = self
            .identity
            .as_ref()
            .map_or_else(|| "Switchboard".to_owned(), |i| i.server_name.clone());
        out.push(Effect::PairHost(PairRequest {
            addresses: found.addresses.clone(),
            server_id: found.server_id,
            name: found.name.clone(),
            spki_sha256: found.spki_sha256.clone(),
            code: code.to_owned(),
            device_name,
            scope: Scope::Read,
        }));
        self.paired.flow = PairFlow::Pairing(found);
    }

    fn host_paired(&mut self, result: Result<PairedHost, String>, out: &mut Out) {
        let PairFlow::Pairing(found) = &self.paired.flow else {
            // The form moved on; a token made for nothing goes.
            if let Ok(host) = result {
                out.push(Effect::ForgetHostToken(host.token_id));
            }
            return;
        };
        let host = match result {
            Err(e) => {
                self.paired.flow = PairFlow::Failed(e);
                return;
            }
            Ok(host) if host.server_id != found.server_id => {
                out.push(Effect::ForgetHostToken(host.token_id));
                self.paired.flow =
                    PairFlow::Failed("the host that answered is not the one looked up".into());
                return;
            }
            Ok(host) => host,
        };
        let Some(mut hosts) = self.paired.hosts.clone() else {
            out.push(Effect::ForgetHostToken(host.token_id));
            self.paired.flow = PairFlow::Failed(
                "the paired hosts file could not be read; it is not written over".into(),
            );
            return;
        };
        let replaced = hosts
            .iter()
            .position(|h| h.server_id == host.server_id)
            .map(|at| hosts.remove(at).token_id);
        let then = HostsThen::Paired {
            token_id: host.token_id,
            replaced,
            name: host.name.clone(),
        };
        hosts.push(host);
        out.push(Effect::SavePairedHosts { hosts, then });
    }

    fn pairings_saved(
        &mut self,
        hosts: Vec<PairedHost>,
        result: Result<(), String>,
        then: HostsThen,
        out: &mut Out,
    ) {
        match (result, then) {
            (Ok(()), then) => {
                self.paired.hosts = Some(hosts);
                match then {
                    HostsThen::Nothing => {}
                    HostsThen::Paired { replaced, name, .. } => {
                        if let Some(old) = replaced {
                            out.push(Effect::ForgetHostToken(old));
                        }
                        self.paired.flow = PairFlow::Paired(name);
                    }
                    HostsThen::Forget { token_id } => out.push(Effect::ForgetHostToken(token_id)),
                }
                self.follow_hosts(out);
            }
            (Err(e), HostsThen::Paired { token_id, .. }) => {
                out.push(Effect::ForgetHostToken(token_id));
                self.paired.flow = PairFlow::Failed(format!("the pairing was not saved: {e}"));
            }
            (Err(e), _) => self.error(format!("paired hosts not saved: {e}")),
        }
    }

    fn remove_pairing(&mut self, server_id: Uuid, now: Clock, out: &mut Out) {
        if self.read_only {
            self.error("another Switchboard owns the store; nothing is written");
            return;
        }
        let Some(mut hosts) = self.paired.hosts.clone() else {
            return;
        };
        let Some(at) = hosts.iter().position(|h| h.server_id == server_id) else {
            return;
        };
        let gone = hosts.remove(at);
        let name = gone.name.clone();
        self.end_host_waits(
            &server_id.to_string(),
            &|id| unpaired_event(id, &name),
            now,
            out,
        );
        self.forget_host(server_id);
        out.push(Effect::SavePairedHosts {
            hosts,
            then: HostsThen::Forget {
                token_id: gone.token_id,
            },
        });
    }

    /// Forget all that was read of `server_id`.
    fn forget_host(&mut self, server_id: Uuid) {
        self.paired.live.remove(&server_id);
        self.paired.results.retain(|(h, _), _| *h != server_id);
        self.paired.reading.retain(|(h, _)| *h != server_id);
        self.paired.projects.retain(|(h, _), _| *h != server_id);
        self.paired
            .reading_projects
            .retain(|(h, _)| *h != server_id);
        self.ticket_panes.forget_host(server_id);
    }

    fn host_reported(&mut self, server_id: Uuid, report: HostReport, now: Clock, out: &mut Out) {
        // News of a host no longer paired is dropped.
        let Some(host) = self.paired_host(server_id).filter(|h| usable(h)).cloned() else {
            return;
        };
        match report {
            HostReport::Reached { name, tickets } => {
                let live = self.paired.live.entry(server_id).or_default();
                live.reached = true;
                live.tickets = Some(tickets);
                if !tickets {
                    // No read follows from a host this old, and it did
                    // answer.
                    live.silent = None;
                    live.error = None;
                    self.paired.reading.retain(|(h, _)| *h != server_id);
                    self.paired
                        .reading_projects
                        .retain(|(h, _)| *h != server_id);
                    self.ticket_panes.host_too_old(server_id);
                }
                let name = name.trim();
                if !name.is_empty() && name != host.name && !self.read_only {
                    self.save_pairing(server_id, |h| name.clone_into(&mut h.name), out);
                }
            }
            HostReport::Ticket { ticket, read } => {
                let live = self.paired.live.entry(server_id).or_default();
                live.silent = None;
                live.error = None;
                live.runner_down = !read.connected;
                self.paired.reading.remove(&(server_id, ticket.clone()));
                self.paired
                    .results
                    .insert((server_id, ticket.clone()), (now.wall, read.clone()));
                // Nothing fires from a read whose runner is away: its
                // tickets are stale and its absences not real.
                if read.connected {
                    let views = HashMap::from([(ticket, read.view.map(|v| *v))]);
                    let stored = server_id.to_string();
                    self.fire_ticket_waits(Some(&stored), Some(&host.name), &views, &[], now, out);
                }
            }
            HostReport::Silent(why) => {
                self.ticket_panes.host_silent(server_id, &why);
                let live = self.paired.live.entry(server_id).or_default();
                live.reached = false;
                live.silent.get_or_insert((now.mono, false));
                live.error = Some((now.wall, why));
                self.paired.results.retain(|(h, _), _| *h != server_id);
                self.paired.reading.retain(|(h, _)| *h != server_id);
                self.paired.projects.retain(|(h, _), _| *h != server_id);
                self.paired
                    .reading_projects
                    .retain(|(h, _)| *h != server_id);
            }
            HostReport::Listing(read) => {
                if !read.projects.is_empty() {
                    self.project_listing(&host, &read, now, out);
                }
                if read.for_panes {
                    self.pane_listing(server_id, read.listing, out);
                }
            }
            HostReport::Detail(detail) => self.pane_detail(server_id, *detail),
            HostReport::PaneFailed(why) => self.pane_failed(server_id, why),
            HostReport::Broken(why) => {
                if self.read_only {
                    return;
                }
                let name = host.name.clone();
                self.end_host_waits(
                    &server_id.to_string(),
                    &|id| unpaired_event(id, &name),
                    now,
                    out,
                );
                self.forget_host(server_id);
                let Some(mut hosts) = self.paired.hosts.clone() else {
                    return;
                };
                if let Some(h) = hosts.iter_mut().find(|h| h.server_id == server_id) {
                    h.broken = Some(why);
                }
                out.push(Effect::SavePairedHosts {
                    hosts,
                    then: HostsThen::Forget {
                        token_id: host.token_id,
                    },
                });
            }
        }
    }

    fn save_pairing(&self, server_id: Uuid, change: impl FnOnce(&mut PairedHost), out: &mut Out) {
        let Some(mut hosts) = self.paired.hosts.clone() else {
            return;
        };
        if let Some(h) = hosts.iter_mut().find(|h| h.server_id == server_id) {
            change(h);
        }
        out.push(Effect::SavePairedHosts {
            hosts,
            then: HostsThen::Nothing,
        });
    }

    /// The armed ticket waits of agents still on a board.
    fn armed_waits(&self) -> Vec<&TicketWait> {
        self.items
            .iter()
            .filter(|(agent, _)| self.standing_record_named(agent).is_some())
            .flat_map(|(_, s)| &s.items)
            .filter(|i| i.state == ItemState::Waiting)
            .filter_map(|i| i.waits_on.as_ref()?.ticket.as_ref())
            .filter(|t| t.fired.is_none())
            .collect()
    }

    /// Hand the link the hosts to follow, when that changed: each usable
    /// pairing with an armed wait, a subscription or an open tickets
    /// pane, and what each of them reads there. None, no connection.
    pub(super) fn follow_hosts(&mut self, out: &mut Out) {
        let mut watches: BTreeMap<Uuid, BTreeSet<String>> = BTreeMap::new();
        let mut projects: BTreeMap<Uuid, BTreeSet<String>> = BTreeMap::new();
        let mut panes = BTreeMap::new();
        if !self.read_only {
            panes = self.pane_watches();
            panes.retain(|id, _| self.usable_host(*id).is_some());
            for id in panes.keys() {
                watches.entry(*id).or_default();
            }
            for wait in self.armed_waits() {
                if let Some(h) = wait
                    .host
                    .as_deref()
                    .and_then(|s| self.pairing_named(s))
                    .filter(|h| usable(h))
                {
                    watches
                        .entry(h.server_id)
                        .or_default()
                        .insert(wait.ticket.clone());
                }
            }
            for sub in self.subscribed() {
                if let Some(h) = sub
                    .host
                    .as_deref()
                    .and_then(|s| self.pairing_named(s))
                    .filter(|h| usable(h))
                {
                    watches.entry(h.server_id).or_default();
                    projects
                        .entry(h.server_id)
                        .or_default()
                        .insert(sub.project.clone());
                }
            }
        }
        let next: Vec<HostWatch> = watches
            .into_iter()
            .filter_map(|(id, tickets)| {
                Some(HostWatch {
                    host: self.paired_host(id)?.clone(),
                    tickets: tickets.into_iter().collect(),
                    listing: panes.contains_key(&id),
                    details: panes.get(&id).into_iter().flatten().cloned().collect(),
                    projects: projects.remove(&id).into_iter().flatten().collect(),
                })
            })
            .collect();
        if next != self.paired.following {
            for gone in self
                .paired
                .following
                .iter()
                .filter(|w| !next.iter().any(|n| n.host.server_id == w.host.server_id))
            {
                if let Some(live) = self.paired.live.get_mut(&gone.host.server_id) {
                    live.reached = false;
                    live.silent = None;
                }
                self.ticket_panes.host_let_go(gone.host.server_id);
            }
            self.paired.following.clone_from(&next);
            out.push(Effect::FollowHosts(next));
        }
    }

    /// The tick's part: end the waits on a host no longer usably paired,
    /// tell the owner of a host silent too long, and follow what is
    /// armed. Nothing is ended until the pairings have loaded.
    pub(super) fn paired_tick(&mut self, now: Clock, out: &mut Out) {
        let Some(hosts) = self.paired.hosts.as_ref() else {
            return;
        };
        if self.read_only {
            return;
        }
        let orphans: Vec<(String, Option<String>)> = self
            .armed_waits()
            .into_iter()
            .filter_map(|w| w.host.clone())
            .filter(|stored| {
                !Uuid::parse_str(stored)
                    .ok()
                    .and_then(|id| hosts.iter().find(|h| h.server_id == id))
                    .is_some_and(usable)
            })
            .map(|stored| {
                let name = self.pairing_named(&stored).map(|h| h.name.clone());
                (stored, name)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for (stored, name) in orphans {
            let event = |id: &str| match &name {
                Some(n) => unpaired_event(id, n),
                None => format!("ticket {id} on a host that is no longer paired; the wait ended"),
            };
            self.end_host_waits(&stored, &event, now, out);
        }
        let armed: BTreeSet<String> = self
            .armed_waits()
            .into_iter()
            .filter_map(|w| w.host.clone())
            .chain(self.subscribed().filter_map(|s| s.host.clone()))
            .collect();
        let mut said = Vec::new();
        for (id, live) in &mut self.paired.live {
            let Some((since, false)) = live.silent else {
                continue;
            };
            if now.mono.saturating_sub(since) < HOST_SILENCE || !armed.contains(&id.to_string()) {
                continue;
            }
            live.silent = Some((since, true));
            said.push(*id);
        }
        for id in said {
            let name = self.wait_host_name(&id.to_string());
            self.error(format!(
                "{name} has not answered for 10 minutes; ticket waits and decision subscriptions there hear nothing until it does"
            ));
        }
        self.follow_hosts(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_addresses_get_the_default_port() {
        assert_eq!(
            parse_addresses(" studio.local, 10.0.0.2:9000 ,,fe80::1, [::1]:7 "),
            [
                "studio.local:43187",
                "10.0.0.2:9000",
                "[fe80::1]:43187",
                "[::1]:7"
            ]
        );
        assert!(parse_addresses(" , ").is_empty());
    }

    #[test]
    fn a_broken_pairing_says_why() {
        use crate::ports::paired_hosts::Broken;
        assert!(Broken::Refused.why().contains("revoked"));
    }
}
