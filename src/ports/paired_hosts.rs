//! The other side of the remote port: hosts this Mac paired with as a
//! read device, so a standing agent's ticket wait can follow a ticket
//! that runs on another Mac, and a tickets pane can show that Mac's
//! tickets and their files.
//!
//! The record is `paired-hosts.json` in the data directory, written
//! through the store's atomic path. The bearer token and the key it is
//! pinned to are not in it: both live in one Keychain item,
//! [`PairedHost::account`], so rewriting an address in the file cannot
//! get the token sent to another key.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::tickets::{TicketDetail, TicketListing};
use crate::ports::dispatch::TicketView;
use crate::ports::evidence::FileBody;
use crate::ports::remote::Scope;

/// The file name inside the data directory.
pub const PAIRED_HOSTS_FILE: &str = "paired-hosts.json";

/// The version of `paired-hosts.json` this build writes. A reader takes
/// older versions; the adapter refuses to write over a newer one.
pub const PAIRED_HOSTS_SCHEMA_VERSION: u32 = 1;

/// Why a pairing no longer works. Each needs pairing again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Broken {
    /// The host answered 401: the device was revoked there.
    Refused,
    /// No address answered with the pinned key and at least one showed
    /// another: the host remade its key, or the address is another
    /// machine's now.
    KeyChanged,
    /// The Keychain has no item for the pairing.
    TokenMissing,
}

impl Broken {
    /// The reason as Settings and a refusal say it.
    #[must_use]
    pub fn why(self) -> &'static str {
        match self {
            Self::Refused => "the host refused this Mac's token; it was revoked there",
            Self::KeyChanged => "the host's key is not the one paired",
            Self::TokenMissing => "the Keychain has no token for it",
        }
    }
}

/// One host this Mac paired with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedHost {
    /// The host's installation id: what a ticket wait is bound to.
    pub server_id: Uuid,
    /// The host's own name, as last read from it.
    pub name: String,
    /// Where it answers, as the owner typed them (`host:port`).
    pub addresses: Vec<String>,
    /// What the host granted.
    pub scope: Scope,
    pub paired: SystemTime,
    /// Names the Keychain item that holds the token and the pin; random
    /// per pairing, so two data directories paired with one host never
    /// overwrite each other's item.
    pub token_id: Uuid,
    #[serde(default)]
    pub broken: Option<Broken>,
}

impl PairedHost {
    /// The Keychain account of the pairing's token and pin.
    #[must_use]
    pub fn account(&self) -> String {
        token_account(self.token_id)
    }
}

/// The Keychain account for `token_id`.
#[must_use]
pub fn token_account(token_id: Uuid) -> String {
    format!("remote-host-token:{token_id}")
}

/// The file's shape on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedHostsFile {
    pub schema_version: u32,
    #[serde(default)]
    pub hosts: Vec<PairedHost>,
}

/// Where the pairings are read and written; the core never touches the
/// disk itself.
pub trait HostStore: Send {
    /// The pairings; empty when there is no file yet.
    ///
    /// # Errors
    /// The file is malformed or from a newer build: reported, and never
    /// written over.
    fn load(&self) -> Result<Vec<PairedHost>, String>;
    /// Replace the file with `hosts`.
    ///
    /// # Errors
    /// The write failed, or the file on disk is from a newer build.
    fn save(&self, hosts: &[PairedHost]) -> Result<(), String>;
}

/// What a lookup found at an address: the host as its `/info` says it,
/// and the key its connection showed, which the owner compares with
/// the one the host's dialog shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundHost {
    pub addresses: Vec<String>,
    pub server_id: Uuid,
    pub name: String,
    /// From the certificate the connection showed, never from the body.
    pub spki_sha256: String,
    /// The host has a pairing window open.
    pub pairing_open: bool,
    /// The host serves tickets.
    pub tickets: bool,
}

/// A pairing to make: the host as looked up, the code typed, and what
/// this Mac calls itself there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairRequest {
    pub addresses: Vec<String>,
    /// The id the lookup read; a reply naming another is refused.
    pub server_id: Uuid,
    pub name: String,
    /// The key the owner compared; the pair call is pinned to it.
    pub spki_sha256: String,
    pub code: String,
    pub device_name: String,
    /// What this Mac asks for; the host grants no more than its window.
    pub scope: Scope,
}

/// One host to follow, the tickets its ticket waits watch, and what the
/// side panes read of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostWatch {
    pub host: PairedHost,
    /// The waits' tickets, each reported as `HostReport::Ticket`.
    pub tickets: Vec<String>,
    /// A side pane shows this host's tickets: report each listing.
    pub listing: bool,
    /// The tickets side panes show, each reported in full when it
    /// changed.
    pub details: Vec<String>,
    /// The projects agents subscribe to. While there are any, a pass
    /// reports the waits' tickets inside the listing and not one by one.
    pub projects: Vec<String>,
}

/// One ticket as a paired host reported it: whether the host's runner
/// answered its last poll, and the ticket, `None` when the host has no
/// such ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostTicket {
    pub connected: bool,
    /// Boxed: a ticket is large beside the other reports.
    pub view: Option<Box<TicketView>>,
}

/// One read of a host's ticket list, for whoever asked: the side panes,
/// the subscriptions, or both.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostListing {
    pub listing: TicketListing,
    /// A side pane or the pane chooser asked.
    pub for_panes: bool,
    /// The projects read for subscriptions, as they were asked for.
    /// Empty for a listing no subscription asked for, which says nothing
    /// to a wait or a subscription.
    pub projects: Vec<String>,
    /// With `projects`: every ticket a wait watches and every one of
    /// those projects with a decision that waits. In one report with the
    /// listing, so a wait and a subscription that meet on a decision are
    /// judged together.
    pub reads: Vec<(String, HostTicket)>,
    /// The same tickets in full, for the files their attempts wrote.
    pub details: Vec<TicketDetail>,
}

impl HostListing {
    /// A listing read for the side panes alone.
    #[must_use]
    pub fn for_panes(listing: TicketListing) -> Self {
        Self {
            listing,
            for_panes: true,
            ..Self::default()
        }
    }
}

/// What a follow or a one-shot read found out about one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostReport {
    /// The host answered: its current name, and whether it serves
    /// tickets.
    Reached { name: String, tickets: bool },
    /// A ticket read.
    Ticket { ticket: String, read: HostTicket },
    /// The host did not answer, or the link to it died: why.
    Silent(String),
    /// The pairing no longer works.
    Broken(Broken),
    /// The host's tickets, for the side panes, the pane chooser and the
    /// subscriptions. Only one read for a subscription says anything to
    /// a ticket wait.
    Listing(Box<HostListing>),
    /// A ticket a side pane shows, in full. Like the one after it, it
    /// says nothing to a wait or a subscription.
    Detail(Box<TicketDetail>),
    /// A read for a side pane was refused, or one asked for once did not
    /// get through: why. The link itself may be well.
    PaneFailed(String),
}

/// What the link reports, drained each frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// A lookup's answer.
    Found(Result<FoundHost, String>),
    /// A pairing's answer: the record to keep, its token already in the
    /// Keychain.
    Paired(Result<PairedHost, String>),
    /// News of a paired host.
    Report { server_id: Uuid, report: HostReport },
    /// A fetched file of a ticket, or in one line why there is none.
    File {
        server_id: Uuid,
        ticket: String,
        key: String,
        result: Result<FileBody, String>,
    },
}

/// The connections to paired hosts. Every call returns at once; the work
/// runs on threads of the adapter's own and comes back through `poll`.
pub trait HostLink: Send {
    /// Read `/info` at the first of `addresses` that answers, with no
    /// pin, no code and no token.
    fn lookup(&self, addresses: Vec<String>);
    /// Pair with a looked-up host; the adapter writes the Keychain item,
    /// so the token is in no action, effect or record.
    fn pair(&self, request: PairRequest);
    /// Read one ticket once.
    fn read(&self, host: PairedHost, ticket: String);
    /// Read the host's ticket listing once.
    fn list(&self, host: PairedHost);
    /// Read these projects of the host once, with each of their tickets
    /// that has a decision waiting.
    fn read_projects(&self, host: PairedHost, projects: Vec<String>);
    /// Read one file of a ticket, by its key in the ticket's listing.
    fn fetch(&self, host: PairedHost, ticket: String, key: String);
    /// Follow exactly these hosts: start the new, stop the gone, and
    /// restart one whose pairing changed.
    fn follow(&self, watches: Vec<HostWatch>);
    /// What happened since the last call.
    fn poll(&self) -> Vec<HostEvent>;
}
