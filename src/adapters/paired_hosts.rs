//! The hosts this Mac paired with: `paired-hosts.json` on disk, and the
//! connections that follow their tickets.
//!
//! Every connection but a lookup is pinned to the key in the pairing's
//! Keychain item, and that item alone: the file holds no key, so an
//! address rewritten in it cannot get the token sent anywhere else. A
//! lookup has no pin yet; it sends `GET /info` only, with no code and
//! no token, and takes the key from the certificate the connection
//! showed.
//!
//! A follow is one thread per host: `/info`, then the events socket with
//! the bearer token, then a read of every watched ticket, and again on
//! every `tickets` frame. A read pass is the ticket list first, since
//! only the list says whether the host's runner answered, so a later
//! 404 is a real absence; then the waits' tickets, and those of a
//! subscribed project with a decision waiting, which go in one report with
//! the list so both are judged together; then the tickets side
//! panes show, those only when the list says they changed. A read a pane
//! alone asked for never ends the link: refused, it is reported as the
//! pane's and tried again after `PANE_RETRY`. The thread pings every
//! [`PING_EVERY`] and drops a socket that sent nothing for
//! [`DEAD_AFTER`], since a host sends no heartbeat and a dead link reads
//! like an idle one.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use switchboard_mcp::http::{self, Failure, Reply, Tls};
use switchboard_mcp::pin::{pinned_client, spki_sha256_of_cert};
use tungstenite::client::IntoClientRequest as _;
use uuid::Uuid;

use crate::adapters::store::JsonStore;
use crate::core::tickets::{TicketDetail, TicketListing};
use crate::ports::dispatch::{DecisionView, TicketView};
use crate::ports::evidence::FileBody;
use crate::ports::paired_hosts::{
    Broken, FoundHost, HostEvent, HostLink, HostListing, HostReport, HostStore, HostTicket,
    HostWatch, PAIRED_HOSTS_FILE, PAIRED_HOSTS_SCHEMA_VERSION, PairRequest, PairedHost,
    PairedHostsFile, token_account,
};
use crate::ports::remote::Scope;
use crate::ports::secrets::SecretStore;

// --- the file

/// `paired-hosts.json` in the data directory.
pub struct PairedHostFiles {
    dir: PathBuf,
}

impl PairedHostFiles {
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path(&self) -> PathBuf {
        self.dir.join(PAIRED_HOSTS_FILE)
    }

    /// The file's version, `None` when it is missing, an error when it
    /// is there and unreadable.
    fn version_on_disk(&self) -> Result<Option<u64>, String> {
        let path = self.path();
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            .map(Some)
            .ok_or_else(|| format!("{}: no schema_version", path.display()))
    }
}

impl HostStore for PairedHostFiles {
    fn load(&self) -> Result<Vec<PairedHost>, String> {
        let path = self.path();
        let Some(version) = self.version_on_disk()? else {
            return Ok(Vec::new());
        };
        if version > u64::from(PAIRED_HOSTS_SCHEMA_VERSION) {
            return Err(format!("{} is from a newer build", path.display()));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_slice::<PairedHostsFile>(&bytes)
            .map(|f| f.hosts)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    fn save(&self, hosts: &[PairedHost]) -> Result<(), String> {
        // A file this build cannot read is reported at load and never
        // written over, so nothing in it is lost to a guess.
        if let Some(v) = self.version_on_disk()?
            && v > u64::from(PAIRED_HOSTS_SCHEMA_VERSION)
        {
            return Err(format!(
                "{} is from a newer build; not writing over it",
                self.path().display()
            ));
        }
        let file = PairedHostsFile {
            schema_version: PAIRED_HOSTS_SCHEMA_VERSION,
            hosts: hosts.to_vec(),
        };
        let json = serde_json::to_vec_pretty(&file).map_err(|e| e.to_string())?;
        JsonStore::write_atomic(&self.dir, &self.path(), &json, true).map_err(|e| e.to_string())
    }
}

// --- the Keychain item

/// What the pairing's Keychain item holds: the token and the key it may
/// be sent to.
#[derive(Serialize, Deserialize)]
struct Credentials {
    token: String,
    spki_sha256: String,
}

/// The pairing's token and pin, or why there are none.
fn credentials(secrets: &dyn SecretStore, token_id: Uuid) -> Result<Credentials, HostReport> {
    match secrets.get(&token_account(token_id)) {
        Ok(Some(text)) => {
            serde_json::from_str(&text).map_err(|_| HostReport::Broken(Broken::TokenMissing))
        }
        Ok(None) => Err(HostReport::Broken(Broken::TokenMissing)),
        // A Keychain that does not answer now may answer later, as
        // `load_identity` treats its own key.
        Err(e) => Err(HostReport::Silent(format!("the Keychain: {e}"))),
    }
}

// --- lookup's verifier

/// A verifier that takes any certificate whose holder proves it has the
/// key: lookup's alone, which sends nothing secret and reads the key
/// for the owner to compare.
#[derive(Debug)]
struct AnyKey {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for AnyKey {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn any_key_client() -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyKey { provider }))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

// --- what the port says

/// What a failed exchange means for a pairing: a key other than the
/// pinned one breaks it; anything else is a host not answering.
fn report_of(failure: &Failure) -> HostReport {
    match failure {
        Failure::Pin => HostReport::Broken(Broken::KeyChanged),
        Failure::Io(e) | Failure::Unanswered(e) => HostReport::Silent(silent_text(e)),
    }
}

/// A connect error as Settings and a refusal show it. A denied dial
/// looks like an unreachable host, so the line names the setting.
fn silent_text(error: &str) -> String {
    format!(
        "{error}; if the host is up, check System Settings > Privacy & Security > Local Network for Switchboard"
    )
}

/// A reply that is not 2xx: a 401 breaks the pairing.
fn refused(reply: &Reply) -> HostReport {
    if reply.status == 401 {
        return HostReport::Broken(Broken::Refused);
    }
    let (code, message) = reply.error();
    HostReport::Silent(format!("{}: {code}: {message}", reply.status))
}

/// A path segment for a ticket id, or `None` for one that cannot be
/// named in a path.
fn segment(id: &str) -> Option<&str> {
    (!id.is_empty()
        && !id
            .chars()
            .any(|c| matches!(c, '/' | '?' | '#' | '%' | ' ') || c.is_control()))
    .then_some(id)
}

/// A ticket as `GET /dispatch/tickets/<id>` shows it, as the runner's
/// own view: what a wait judges. The current stage is named, so its
/// index is its place among the stages, past the last when none.
#[must_use]
pub fn view_of(detail: &serde_json::Value) -> TicketView {
    let text = |v: &serde_json::Value| v.as_str().map(str::to_owned);
    let stages: Vec<String> = detail["stages"]
        .as_array()
        .map(|a| a.iter().filter_map(text).collect())
        .unwrap_or_default();
    let stage = detail["stage"]
        .as_str()
        .and_then(|name| stages.iter().position(|s| s == name))
        .unwrap_or(stages.len());
    let decisions = detail["decisions"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|d| DecisionView {
                    id: text(&d["id"]).unwrap_or_default(),
                    stage: text(&d["stage"]).unwrap_or_default(),
                    name: text(&d["name"]).unwrap_or_default(),
                    question: text(&d["question"]).unwrap_or_default(),
                    made_ms: d["made_ms"].as_u64().unwrap_or_default(),
                    state: text(&d["state"]).unwrap_or_default(),
                    head: text(&d["head"]),
                    ..DecisionView::default()
                })
                .collect()
        })
        .unwrap_or_default();
    TicketView {
        id: text(&detail["id"]).unwrap_or_default(),
        project: text(&detail["project"]).unwrap_or_default(),
        title: text(&detail["title"]).unwrap_or_default(),
        state: text(&detail["state"]).unwrap_or_default(),
        reason: text(&detail["reason"]),
        stages,
        stage,
        decisions,
        ..TicketView::default()
    }
}

// --- the dead link

/// How often a follow pings its socket.
pub const PING_EVERY: Duration = Duration::from_secs(30);

/// How long a socket may send nothing, pongs included, before it is
/// taken for dead.
pub const DEAD_AFTER: Duration = Duration::from_secs(75);

/// The longest wait between two tries to reach a host.
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Why a host's ticket list could not be used.
const UNREADABLE_LIST: &str = "it sent a ticket list this app cannot read";

/// How long after a pane's read was refused the pass runs again.
const PANE_RETRY: Duration = Duration::from_secs(30);

/// The most a fetched file's reply may be: over the port's own cap on a
/// large picture, so the port's refusal is what a reader sees.
const FILE_REPLY_CAP: usize = 45 * 1024 * 1024;

/// The waits before a fetch the host was too busy for is tried again.
const BUSY_PAUSES: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

/// How long a reader blocks before it looks up.
const TICK: Duration = Duration::from_millis(500);

/// Whether a link that last heard from its host `quiet` ago is dead.
#[must_use]
pub fn dead(quiet: Duration) -> bool {
    quiet >= DEAD_AFTER
}

/// Whether a link that last pinged `since` ago pings now.
#[must_use]
pub fn ping_due(since: Duration) -> bool {
    since >= PING_EVERY
}

/// The wait after `last`, doubling to [`BACKOFF_MAX`].
#[must_use]
pub fn next_backoff(last: Duration) -> Duration {
    (last * 2).min(BACKOFF_MAX)
}

// --- the link

/// What a follow reads: the parts of a `HostWatch` that change while it
/// runs.
#[derive(Clone, Default)]
struct Watched {
    tickets: Vec<String>,
    listing: bool,
    details: Vec<String>,
    projects: Vec<String>,
}

impl Watched {
    /// The tickets a pass reads whatever the panes show: the waits', and
    /// in `listing` those of a subscribed project with a decision waiting.
    fn to_read(&self, listing: Option<&TicketListing>) -> Vec<String> {
        let mut tickets = self.tickets.clone();
        for t in listing.iter().flat_map(|l| &l.tickets) {
            let mut projects = self.projects.iter();
            if projects.any(|p| p.eq_ignore_ascii_case(&t.project))
                && t.decisions.iter().any(|d| d.state == "pending")
                && !tickets.contains(&t.id)
            {
                tickets.push(t.id.clone());
            }
        }
        tickets
    }

    /// Whether `next` reads anything this does not.
    fn lacks(&self, next: &Self) -> bool {
        next.tickets.iter().any(|t| !self.tickets.contains(t))
            || next.details.iter().any(|t| !self.details.contains(t))
            || next.projects.iter().any(|p| !self.projects.contains(p))
            || (next.listing && !self.listing)
    }
}

/// One host's thread as the link holds it.
struct Follow {
    token_id: Uuid,
    addresses: Vec<String>,
    watched: Arc<Mutex<Watched>>,
    /// Set when something is newly watched, so the thread reads it.
    nudge: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

/// What a thread needs to report.
#[derive(Clone)]
struct Reporter {
    tx: Sender<HostEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Reporter {
    fn send(&self, event: HostEvent) {
        let _ = self.tx.send(event);
        (self.wake)();
    }

    fn report(&self, server_id: Uuid, report: HostReport) {
        self.send(HostEvent::Report { server_id, report });
    }
}

/// The real link: threads that dial paired hosts over the pinned
/// client. `wake` repaints the frame that drains them.
pub struct HostThreads {
    secrets: Arc<dyn SecretStore>,
    reporter: Reporter,
    rx: Mutex<Receiver<HostEvent>>,
    follows: Mutex<HashMap<Uuid, Follow>>,
}

impl HostThreads {
    #[must_use]
    pub fn new(secrets: Arc<dyn SecretStore>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            secrets,
            reporter: Reporter { tx, wake },
            rx: Mutex::new(rx),
            follows: Mutex::new(HashMap::new()),
        }
    }
}

impl Drop for HostThreads {
    fn drop(&mut self) {
        for f in self
            .follows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
        {
            f.stop.store(true, Ordering::SeqCst);
        }
    }
}

impl HostLink for HostThreads {
    fn lookup(&self, addresses: Vec<String>) {
        let reporter = self.reporter.clone();
        std::thread::spawn(move || reporter.send(HostEvent::Found(lookup(&addresses))));
    }

    fn pair(&self, request: PairRequest) {
        let reporter = self.reporter.clone();
        let secrets = Arc::clone(&self.secrets);
        std::thread::spawn(move || {
            reporter.send(HostEvent::Paired(pair(secrets.as_ref(), &request)));
        });
    }

    fn read(&self, host: PairedHost, ticket: String) {
        let reporter = self.reporter.clone();
        let secrets = Arc::clone(&self.secrets);
        std::thread::spawn(move || {
            let server_id = host.server_id;
            let watched = Watched {
                tickets: vec![ticket],
                ..Watched::default()
            };
            if let Err(report) = info_and_read(secrets.as_ref(), &host, &watched, &reporter) {
                reporter.report(server_id, report);
            }
        });
    }

    fn list(&self, host: PairedHost) {
        let reporter = self.reporter.clone();
        let secrets = Arc::clone(&self.secrets);
        std::thread::spawn(move || {
            let server_id = host.server_id;
            let watched = Watched {
                listing: true,
                ..Watched::default()
            };
            if let Err(report) = info_and_read(secrets.as_ref(), &host, &watched, &reporter) {
                reporter.report(server_id, pane_report(report));
            }
        });
    }

    fn read_projects(&self, host: PairedHost, projects: Vec<String>) {
        let reporter = self.reporter.clone();
        let secrets = Arc::clone(&self.secrets);
        std::thread::spawn(move || {
            let server_id = host.server_id;
            let watched = Watched {
                projects,
                ..Watched::default()
            };
            if let Err(report) = info_and_read(secrets.as_ref(), &host, &watched, &reporter) {
                reporter.report(server_id, report);
            }
        });
    }

    fn fetch(&self, host: PairedHost, ticket: String, key: String) {
        let reporter = self.reporter.clone();
        let secrets = Arc::clone(&self.secrets);
        std::thread::spawn(move || {
            let server_id = host.server_id;
            // A panic still answers, or the core would count this fetch
            // as under way for good.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fetch(secrets.as_ref(), &host, &ticket, &key)
            }))
            .unwrap_or_else(|_| Err(HostReport::PaneFailed("the read panicked".into())));
            let result = result.map_err(|report| match report {
                HostReport::Broken(why) => {
                    reporter.report(server_id, HostReport::Broken(why));
                    why.why().to_owned()
                }
                HostReport::Silent(why) | HostReport::PaneFailed(why) => why,
                _ => "the read failed".to_owned(),
            });
            reporter.send(HostEvent::File {
                server_id,
                ticket,
                key,
                result,
            });
        });
    }

    fn follow(&self, watches: Vec<HostWatch>) {
        let mut follows = self.follows.lock().unwrap_or_else(PoisonError::into_inner);
        follows.retain(|id, f| {
            let kept = watches.iter().any(|w| {
                w.host.server_id == *id
                    && w.host.token_id == f.token_id
                    && w.host.addresses == f.addresses
            });
            if !kept {
                f.stop.store(true, Ordering::SeqCst);
            }
            kept
        });
        for watch in watches {
            let next = Watched {
                tickets: watch.tickets,
                listing: watch.listing,
                details: watch.details,
                projects: watch.projects,
            };
            if let Some(f) = follows.get(&watch.host.server_id) {
                let mut current = f.watched.lock().unwrap_or_else(PoisonError::into_inner);
                let more = current.lacks(&next);
                *current = next;
                // After the write, so the pass it starts reads the new set.
                if more {
                    f.nudge.store(true, Ordering::SeqCst);
                }
                continue;
            }
            let follow = Follow {
                token_id: watch.host.token_id,
                addresses: watch.host.addresses.clone(),
                watched: Arc::new(Mutex::new(next)),
                nudge: Arc::new(AtomicBool::new(false)),
                stop: Arc::new(AtomicBool::new(false)),
            };
            let run = Run {
                host: watch.host.clone(),
                watched: Arc::clone(&follow.watched),
                nudge: Arc::clone(&follow.nudge),
                stop: Arc::clone(&follow.stop),
                secrets: Arc::clone(&self.secrets),
                reporter: self.reporter.clone(),
            };
            std::thread::spawn(move || run.follow());
            follows.insert(watch.host.server_id, follow);
        }
    }

    fn poll(&self) -> Vec<HostEvent> {
        self.rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_iter()
            .collect()
    }
}

/// `/info` at the first address that answers, with any key; the key is
/// the certificate's.
fn lookup(addresses: &[String]) -> Result<FoundHost, String> {
    let config = any_key_client()?;
    let (tls, address) = http::connect_config(addresses, &config, http::TIMEOUT)
        .map_err(|e| silent_text(&e.to_string()))?;
    let spki = tls
        .conn
        .peer_certificates()
        .and_then(|c| c.first())
        .and_then(|c| spki_sha256_of_cert(c))
        .ok_or("the host showed no certificate")?;
    let reply = http::request_on(tls, address.clone(), "GET", "/api/v1/info", None, None)
        .map_err(|e| e.to_string())?;
    if !reply.ok() {
        let (code, message) = reply.error();
        return Err(format!("{address}: {code}: {message}"));
    }
    let body = reply.body();
    let server_id = body["server_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or("the host sent no server id; is it a Switchboard?")?;
    Ok(FoundHost {
        addresses: addresses.to_vec(),
        server_id,
        name: body["server_name"].as_str().unwrap_or_default().to_owned(),
        spki_sha256: spki,
        pairing_open: body["pairing_open"].as_bool().unwrap_or(false),
        tickets: serves_tickets(body),
    })
}

fn serves_tickets(info: &serde_json::Value) -> bool {
    info["capabilities"]
        .as_array()
        .is_some_and(|c| c.iter().any(|v| v == "tickets"))
}

/// The pair call, pinned to the key the owner compared, and the token
/// and pin kept in a fresh Keychain item.
fn pair(secrets: &dyn SecretStore, request: &PairRequest) -> Result<PairedHost, String> {
    let config = pinned_client(&request.spki_sha256)?;
    let body = serde_json::json!({
        "code": request.code.trim(),
        "device_name": request.device_name,
        "spki_sha256": request.spki_sha256,
        "scope": request.scope.word(),
    });
    let reply = http::request_config(
        &request.addresses,
        &config,
        "POST",
        "/api/v1/pair",
        None,
        Some(&body),
    )
    .map_err(|e| match e {
        Failure::Pin => "the host's key is not the one looked up; look it up again".to_owned(),
        other => silent_text(&other.to_string()),
    })?;
    if !reply.ok() {
        let (code, message) = reply.error();
        return Err(format!("pairing refused: {code}: {message}"));
    }
    let b = reply.body();
    if b["server_id"].as_str() != Some(request.server_id.to_string().as_str()) {
        return Err("the host that answered is not the one looked up".into());
    }
    let token = b["token"].as_str().ok_or("the host sent no token")?;
    let scope = match b["scope"].as_str() {
        Some("control") => Scope::Control,
        _ => Scope::Read,
    };
    let token_id = Uuid::new_v4();
    let item = serde_json::to_string(&Credentials {
        token: token.to_owned(),
        spki_sha256: request.spki_sha256.clone(),
    })
    .map_err(|e| e.to_string())?;
    secrets
        .set(&token_account(token_id), &item)
        .map_err(|e| format!("the Keychain did not take the token: {e}"))?;
    Ok(PairedHost {
        server_id: request.server_id,
        name: request.name.clone(),
        addresses: request.addresses.clone(),
        scope,
        paired: SystemTime::now(),
        token_id,
        broken: None,
    })
}

/// A pinned exchange with the pairing's token.
struct Pinned<'a> {
    host: &'a PairedHost,
    config: Arc<ClientConfig>,
    token: String,
}

impl Pinned<'_> {
    fn open<'a>(secrets: &dyn SecretStore, host: &'a PairedHost) -> Result<Pinned<'a>, HostReport> {
        let creds = credentials(secrets, host.token_id)?;
        let config = pinned_client(&creds.spki_sha256).map_err(HostReport::Silent)?;
        Ok(Pinned {
            host,
            config,
            token: creds.token,
        })
    }

    fn get(&self, path: &str) -> Result<Reply, HostReport> {
        http::request_config(
            &self.host.addresses,
            &self.config,
            "GET",
            path,
            Some(&self.token),
            None,
        )
        .map_err(|e| report_of(&e))
    }

    /// `/info`, reported: whether the host serves tickets.
    fn info(&self, reporter: &Reporter) -> Result<bool, HostReport> {
        let reply = self.get("/api/v1/info")?;
        if !reply.ok() {
            return Err(refused(&reply));
        }
        let body = reply.body();
        let tickets = serves_tickets(body);
        reporter.report(
            self.host.server_id,
            HostReport::Reached {
                name: body["server_name"]
                    .as_str()
                    .unwrap_or(&self.host.name)
                    .to_owned(),
                tickets,
            },
        );
        Ok(tickets)
    }

    /// One ticket for a wait or a subscription: as a wait judges it, and
    /// in full. `None` for an id no path can name, and for a refused read
    /// no wait `needs`: a 401 aside, the list still says what a
    /// subscription tells.
    fn ticket(
        &self,
        ticket: &str,
        connected: bool,
        needs: bool,
    ) -> Result<Option<(HostTicket, Option<TicketDetail>)>, HostReport> {
        let Some(id) = segment(ticket) else {
            return Ok(None);
        };
        let reply = self.get(&format!("/api/v1/dispatch/tickets/{id}"))?;
        let (view, detail) = match reply.status {
            200..=299 => (
                Some(Box::new(view_of(reply.body()))),
                TicketDetail::deserialize(reply.body()).ok(),
            ),
            404 => (None, None),
            401 => return Err(refused(&reply)),
            _ if needs => return Err(refused(&reply)),
            _ => return Ok(None),
        };
        Ok(Some((HostTicket { connected, view }, detail)))
    }

    /// The list, for whether the runner answers, then each ticket a wait
    /// watches, with each of a subscribed project's that has a decision
    /// waiting, then each a pane shows whose `updated_ms` in the list is
    /// not the one in `read`, where this connection's last reads are
    /// kept. With projects watched the list and the first of these go in
    /// one report. `true` when a pane's read was refused, to be tried
    /// again.
    fn read_pass(
        &self,
        watched: &Watched,
        read: &mut HashMap<String, u64>,
        reporter: &Reporter,
    ) -> Result<bool, HostReport> {
        read.retain(|id, _| watched.details.contains(id));
        let subscribed = !watched.projects.is_empty();
        if watched.tickets.is_empty() && !watched.listing && !subscribed {
            return Ok(false);
        }
        let server_id = self.host.server_id;
        let list = self.get("/api/v1/dispatch/tickets")?;
        if !list.ok() {
            let report = refused(&list);
            if !watched.tickets.is_empty() || subscribed {
                return Err(report);
            }
            return pane_refused(report, server_id, reporter);
        }
        let connected = list.body()["connected"].as_bool().unwrap_or(false);
        let mut again = false;
        let mut updated: HashMap<String, u64> = HashMap::new();
        // The list, held back while it still gathers what a subscription
        // reads.
        let mut gathering: Option<HostListing> = None;
        let mut unreadable = false;
        if watched.listing || subscribed {
            if let Ok(listing) = TicketListing::deserialize(list.body()) {
                if watched.listing {
                    updated = listing
                        .tickets
                        .iter()
                        .map(|t| (t.id.clone(), t.updated_ms))
                        .collect();
                }
                if subscribed {
                    gathering = Some(HostListing {
                        listing,
                        for_panes: watched.listing,
                        projects: watched.projects.clone(),
                        ..HostListing::default()
                    });
                } else {
                    let listing = HostListing::for_panes(listing);
                    reporter.report(server_id, HostReport::Listing(Box::new(listing)));
                }
            } else {
                unreadable = true;
                if watched.listing {
                    reporter.report(server_id, HostReport::PaneFailed(UNREADABLE_LIST.into()));
                    again = true;
                }
            }
        }
        // Without its runner the list is an old one, and nothing is
        // judged from it.
        let asked = gathering.as_ref().filter(|_| connected);
        let tickets = watched.to_read(asked.map(|g| &g.listing));
        let mut shown = Vec::new();
        for ticket in tickets {
            let needs = watched.tickets.contains(&ticket);
            let Some((view, detail)) = self.ticket(&ticket, connected, needs)? else {
                continue;
            };
            if let Some(detail) = &detail
                && watched.details.contains(&ticket)
            {
                read.insert(ticket.clone(), detail.summary.updated_ms);
                shown.push(detail.clone());
            }
            if let Some(gathering) = &mut gathering {
                gathering.reads.push((ticket, view));
                gathering.details.extend(detail);
            } else {
                reporter.report(server_id, HostReport::Ticket { ticket, read: view });
            }
        }
        if let Some(gathered) = gathering {
            reporter.report(server_id, HostReport::Listing(Box::new(gathered)));
        }
        for detail in shown {
            reporter.report(server_id, HostReport::Detail(Box::new(detail)));
        }
        if unreadable && subscribed {
            // Said after the waits' tickets, which were still read.
            return Err(HostReport::Silent(UNREADABLE_LIST.into()));
        }
        Ok(self.pane_details(watched, &updated, read, reporter)? || again)
    }

    /// The tickets the panes show whose `updated` is not the one in
    /// `read`. `true` when one was refused.
    fn pane_details(
        &self,
        watched: &Watched,
        updated: &HashMap<String, u64>,
        read: &mut HashMap<String, u64>,
        reporter: &Reporter,
    ) -> Result<bool, HostReport> {
        let server_id = self.host.server_id;
        let mut again = false;
        for ticket in &watched.details {
            let Some(at) = updated.get(ticket) else {
                continue;
            };
            if read.get(ticket) == Some(at) {
                continue;
            }
            let Some(id) = segment(ticket) else {
                continue;
            };
            let reply = self.get(&format!("/api/v1/dispatch/tickets/{id}"))?;
            if !reply.ok() {
                again |= pane_refused(refused(&reply), server_id, reporter)?;
                continue;
            }
            if let Ok(detail) = TicketDetail::deserialize(reply.body()) {
                read.insert(ticket.clone(), *at);
                reporter.report(server_id, HostReport::Detail(Box::new(detail)));
            } else {
                let why = "it sent a ticket this app cannot read".to_owned();
                reporter.report(server_id, HostReport::PaneFailed(why));
                again = true;
            }
        }
        Ok(again)
    }

    /// The events socket, with the token.
    fn events(&self) -> Result<tungstenite::WebSocket<Tls>, HostReport> {
        let (tls, _) = http::connect_config(&self.host.addresses, &self.config, http::TIMEOUT)
            .map_err(|e| report_of(&e))?;
        let mut request = "wss://localhost/api/v1/events"
            .into_client_request()
            .map_err(|e| HostReport::Silent(e.to_string()))?;
        let bearer = format!("Bearer {}", self.token)
            .parse()
            .map_err(|_| HostReport::Broken(Broken::TokenMissing))?;
        request.headers_mut().insert("Authorization", bearer);
        let (ws, _) = tungstenite::client(request, tls).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r))
                if r.status() == 401 =>
            {
                HostReport::Broken(Broken::Refused)
            }
            e => HostReport::Silent(format!("event stream: {e}")),
        })?;
        ws.get_ref()
            .sock
            .set_read_timeout(Some(TICK))
            .map_err(|e| HostReport::Silent(e.to_string()))?;
        Ok(ws)
    }
}

/// A report about a read a pane alone asked for: what would mark the
/// host silent is the pane's own failure instead, since a ticket wait's
/// link is not judged by it.
fn pane_report(report: HostReport) -> HostReport {
    match report {
        HostReport::Silent(why) => HostReport::PaneFailed(why),
        other => other,
    }
}

/// What a refusal of a pane's read means: a broken pairing ends the
/// link, anything else is reported as the pane's and tried again.
fn pane_refused(
    report: HostReport,
    server_id: Uuid,
    reporter: &Reporter,
) -> Result<bool, HostReport> {
    match pane_report(report) {
        HostReport::PaneFailed(why) => {
            reporter.report(server_id, HostReport::PaneFailed(why));
            Ok(true)
        }
        other => Err(other),
    }
}

/// One file of a ticket: a picture up to the host's large cap, or a
/// text. An older host ignores `large` and refuses at its own cap.
fn fetch(
    secrets: &dyn SecretStore,
    host: &PairedHost,
    ticket: &str,
    key: &str,
) -> Result<FileBody, HostReport> {
    let failed = |why: &str| HostReport::PaneFailed(why.to_owned());
    let (Some(ticket), Some(key)) = (segment(ticket), segment(key)) else {
        return Err(failed("no such file"));
    };
    let pinned = Pinned::open(secrets, host)?;
    let path = format!("/api/v1/dispatch/tickets/{ticket}/files/{key}?large=1");
    let get = || {
        http::request_config_capped(
            &host.addresses,
            &pinned.config,
            "GET",
            &path,
            Some(&pinned.token),
            FILE_REPLY_CAP,
        )
        .map_err(|e| report_of(&e))
    };
    let mut reply = get()?;
    for pause in BUSY_PAUSES {
        if reply.status != 429 {
            break;
        }
        std::thread::sleep(pause);
        reply = get()?;
    }
    match reply.status {
        200..=299 => {}
        413 => {
            return Err(failed(
                "too large for that Mac to send; update it or open it there",
            ));
        }
        404 => return Err(failed("the file is gone")),
        _ => return Err(refused(&reply)),
    }
    let body = reply.body();
    if let Some(data) = body["data"].as_str() {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| failed(&format!("the picture did not arrive whole ({e})")))?;
        return crate::adapters::evidence::picture(bytes)
            .map(FileBody::Picture)
            .map_err(HostReport::PaneFailed);
    }
    let text = body["text"]
        .as_str()
        .ok_or_else(|| failed("it sent neither a picture nor a text"))?;
    Ok(FileBody::Text {
        text: text.to_owned(),
        cut: !body["truncated"].is_null(),
    })
}

/// A one-shot read: `/info`, then what is watched.
fn info_and_read(
    secrets: &dyn SecretStore,
    host: &PairedHost,
    watched: &Watched,
    reporter: &Reporter,
) -> Result<(), HostReport> {
    let pinned = Pinned::open(secrets, host)?;
    if pinned.info(reporter)? {
        pinned.read_pass(watched, &mut HashMap::new(), reporter)?;
    }
    Ok(())
}

/// One follow's thread.
struct Run {
    host: PairedHost,
    watched: Arc<Mutex<Watched>>,
    nudge: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    secrets: Arc<dyn SecretStore>,
    reporter: Reporter,
}

/// How a connected stretch ended.
enum Ended {
    Stopped,
    /// Reconnect at once: the host asked for a resync.
    Again,
    Failed(HostReport),
}

impl Run {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn watched(&self) -> Watched {
        self.watched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Sleep `d` in ticks, so a stop is seen within one.
    fn pause(&self, d: Duration) {
        let until = Instant::now() + d;
        while !self.stopped() && Instant::now() < until {
            std::thread::sleep(TICK.min(until.saturating_duration_since(Instant::now())));
        }
    }

    fn follow(self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if self.stopped() {
                return;
            }
            match self.connected() {
                Ended::Stopped => return,
                Ended::Again => backoff = Duration::from_secs(1),
                Ended::Failed(report) => {
                    if self.stopped() {
                        return;
                    }
                    let broken = matches!(report, HostReport::Broken(_));
                    self.reporter.report(self.host.server_id, report);
                    if broken {
                        return;
                    }
                    self.pause(backoff);
                    backoff = next_backoff(backoff);
                }
            }
        }
    }

    /// One connection: `/info`, the socket, a read, then a read on
    /// every `tickets` frame until it ends.
    fn connected(&self) -> Ended {
        let pinned = match Pinned::open(self.secrets.as_ref(), &self.host) {
            Ok(p) => p,
            Err(r) => return Ended::Failed(r),
        };
        match pinned.info(&self.reporter) {
            Ok(true) => {}
            // Too old to serve tickets: look again later, in case it
            // is updated.
            Ok(false) => {
                self.pause(BACKOFF_MAX);
                return Ended::Again;
            }
            Err(r) => return Ended::Failed(r),
        }
        let mut ws = match pinned.events() {
            Ok(ws) => ws,
            Err(r) => return Ended::Failed(r),
        };
        let mut dirty = true;
        let mut heard = Instant::now();
        let mut last_ping = Instant::now();
        let mut draining: Option<Instant> = None;
        // Kept with the connection: a new one reads everything again.
        let mut read = HashMap::new();
        let mut retry_at: Option<Instant> = None;
        loop {
            if self.stopped() {
                let _ = ws.close(None);
                return Ended::Stopped;
            }
            if self.nudge.swap(false, Ordering::SeqCst) {
                dirty = true;
            }
            if retry_at.is_some_and(|at| Instant::now() >= at) {
                dirty = true;
            }
            match ws.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    heard = Instant::now();
                    let frame: serde_json::Value =
                        serde_json::from_str(text.as_str()).unwrap_or_default();
                    if frame["type"] == "resync_required" {
                        return Ended::Again;
                    }
                    if frame["resource"]["kind"] == "tickets" {
                        dirty = true;
                    }
                    // Frames already queued are drained into one pass,
                    // for a tick at most: a busy host is never quiet.
                    if draining.get_or_insert_with(Instant::now).elapsed() < TICK {
                        continue;
                    }
                }
                Ok(tungstenite::Message::Close(_)) => {
                    return Ended::Failed(HostReport::Silent("the host closed the link".into()));
                }
                Ok(_) => heard = Instant::now(),
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Ended::Failed(HostReport::Silent(e.to_string())),
            }
            if dead(heard.elapsed()) {
                return Ended::Failed(HostReport::Silent(format!(
                    "no answer for {} s",
                    DEAD_AFTER.as_secs()
                )));
            }
            if ping_due(last_ping.elapsed()) {
                last_ping = Instant::now();
                if let Err(e) = ws.send(tungstenite::Message::Ping(Vec::new().into())) {
                    return Ended::Failed(HostReport::Silent(e.to_string()));
                }
            }
            draining = None;
            if dirty {
                dirty = false;
                match pinned.read_pass(&self.watched(), &mut read, &self.reporter) {
                    Ok(again) => retry_at = again.then(|| Instant::now() + PANE_RETRY),
                    Err(r) => return Ended::Failed(r),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::fakes::FakeSecrets;

    fn host(token_id: Uuid) -> PairedHost {
        PairedHost {
            server_id: Uuid::from_u128(7),
            name: "studio".into(),
            addresses: vec!["studio.local:43187".into()],
            scope: Scope::Read,
            paired: SystemTime::UNIX_EPOCH,
            token_id,
            broken: None,
        }
    }

    #[test]
    fn the_file_round_trips_and_a_newer_one_is_never_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let files = PairedHostFiles::new(dir.path().to_path_buf());
        assert_eq!(files.load().unwrap(), Vec::new());
        let hosts = vec![host(Uuid::from_u128(9))];
        files.save(&hosts).unwrap();
        assert_eq!(files.load().unwrap(), hosts);
        let text = std::fs::read_to_string(dir.path().join(PAIRED_HOSTS_FILE)).unwrap();
        assert!(
            !text.contains("spki") && !text.contains("token\""),
            "{text}"
        );

        std::fs::write(
            dir.path().join(PAIRED_HOSTS_FILE),
            r#"{"schema_version": 99, "hosts": []}"#,
        )
        .unwrap();
        assert!(files.load().unwrap_err().contains("newer build"));
        assert!(files.save(&hosts).unwrap_err().contains("newer build"));

        std::fs::write(dir.path().join(PAIRED_HOSTS_FILE), "{not json").unwrap();
        assert!(files.load().is_err());
        assert!(files.save(&hosts).is_err(), "a malformed file stays");
    }

    #[test]
    fn a_ticket_read_becomes_the_runners_view() {
        let detail = serde_json::json!({
            "id": "t1",
            "state": "active",
            "reason": null,
            "stage": "review",
            "stages": ["plan", "review", "build"],
            "decisions": [
                {"id": "d1", "name": "finalize", "state": "pending", "head": "abc123", "extra": 1},
                {"id": "d0", "name": "lanes", "state": "answered"}
            ],
            "unknown": {"nested": true}
        });
        let view = view_of(&detail);
        assert_eq!(view.stage, 1);
        assert_eq!(view.decisions.len(), 2);
        assert_eq!(view.decisions[0].head.as_deref(), Some("abc123"));
        assert_eq!(view.decisions[1].head, None, "an older host sends none");
        let done = view_of(&serde_json::json!({
            "id": "t1", "state": "closed", "reason": "done", "stage": null,
            "stages": ["plan", "build"]
        }));
        assert_eq!(done.stage, 2, "past the last");
        assert_eq!(done.reason.as_deref(), Some("done"));
    }

    #[test]
    fn a_link_is_dead_after_seventy_five_quiet_seconds_and_pings_every_thirty() {
        assert!(!dead(Duration::from_secs(74)));
        assert!(dead(Duration::from_secs(75)));
        assert!(!ping_due(Duration::from_secs(29)));
        assert!(ping_due(Duration::from_secs(30)));
        let mut b = Duration::from_secs(1);
        let mut seen = Vec::new();
        for _ in 0..7 {
            seen.push(b.as_secs());
            b = next_backoff(b);
        }
        assert_eq!(seen, [1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn a_missing_or_unreadable_item_breaks_the_pairing_and_a_keychain_error_does_not() {
        let secrets = FakeSecrets::default();
        let id = Uuid::from_u128(3);
        assert!(matches!(
            credentials(&secrets, id),
            Err(HostReport::Broken(Broken::TokenMissing))
        ));
        secrets.set(&token_account(id), "garbage").unwrap();
        assert!(matches!(
            credentials(&secrets, id),
            Err(HostReport::Broken(Broken::TokenMissing))
        ));
        secrets
            .set(&token_account(id), r#"{"token":"t","spki_sha256":"ab"}"#)
            .unwrap();
        assert_eq!(
            credentials(&secrets, id).ok().map(|c| c.token),
            Some("t".into())
        );
    }

    type Served = rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>;

    /// A TLS listener with a fresh key that hands each connection to
    /// `serve`; its address and its pin.
    fn listener(serve: impl Fn(Served) + Send + Sync + 'static) -> (String, String) {
        use rcgen::PublicKeyData as _;
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let pin = switchboard_mcp::pin::sha256_hex(&key.subject_public_key_info());
        let der = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], der.into())
            .unwrap(),
        );
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tcp.local_addr().unwrap().to_string();
        let serve = Arc::new(serve);
        std::thread::spawn(move || {
            for stream in tcp.incoming() {
                let Ok(stream) = stream else { return };
                let serve = Arc::clone(&serve);
                let conn = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
                std::thread::spawn(move || serve(rustls::StreamOwned::new(conn, stream)));
            }
        });
        (addr, pin)
    }

    /// The head of the request on `s`, and its path.
    fn request(s: &mut Served) -> Option<(String, String)> {
        use std::io::Read as _;
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut buf) {
                Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                _ => return None,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let path = head
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        Some((head, path))
    }

    /// Answer `s` with `status` and the JSON `body`, and close it.
    fn answer(mut s: Served, status: &str, body: &str) {
        use std::io::Write as _;
        let _ = write!(
            s,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.conn.send_close_notify();
        let _ = s.flush();
    }

    /// A host whose events socket is never quiet: a session frame every
    /// 50 ms, and one ticket to read.
    fn busy(mut s: Served) {
        use std::io::Write as _;
        let Some((head, path)) = request(&mut s) else {
            return;
        };
        if path == "/api/v1/events" {
            let key = head
                .lines()
                .filter_map(|l| l.split_once(": "))
                .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
                .map(|(_, key)| key)
                .unwrap();
            let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
            let _ = write!(
                s,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            let frame = br#"{"resource":{"kind":"sessions"}}"#;
            let len = u8::try_from(frame.len()).unwrap();
            // An unmasked text frame, as a server sends one.
            while s
                .write_all(&[&[0x81, len], &frame[..]].concat())
                .and_then(|()| s.flush())
                .is_ok()
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            return;
        }
        let body = match path.as_str() {
            "/api/v1/info" => r#"{"body":{"server_name":"studio","capabilities":["tickets"]}}"#,
            "/api/v1/dispatch/tickets" => r#"{"body":{"connected":true}}"#,
            _ => r#"{"body":{"id":"t1"}}"#,
        };
        answer(s, "200 OK", body);
    }

    #[test]
    fn a_host_that_is_never_quiet_still_has_its_tickets_read() {
        let (addr, pin) = listener(busy);
        let secrets = FakeSecrets::default();
        let mut h = host(Uuid::from_u128(5));
        h.addresses = vec![addr];
        secrets
            .set(
                &h.account(),
                &format!(r#"{{"token":"t","spki_sha256":"{pin}"}}"#),
            )
            .unwrap();
        let link = HostThreads::new(Arc::new(secrets), Arc::new(|| {}));
        link.follow(vec![HostWatch {
            host: h,
            tickets: vec!["t1".into()],
            listing: false,
            details: Vec::new(),
            projects: Vec::new(),
        }]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !link.poll().iter().any(|e| {
            matches!(
                e,
                HostEvent::Report {
                    report: HostReport::Ticket { .. },
                    ..
                }
            )
        }) {
            assert!(Instant::now() < deadline, "no read pass ran");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A host with two tickets of one project asking, that refuses to
    /// show the first.
    fn one_too_large(mut s: Served) {
        let Some((_, path)) = request(&mut s) else {
            return;
        };
        let (status, body) = match path.as_str() {
            "/api/v1/dispatch/tickets" => (
                "200 OK",
                r#"{"body":{"connected":true,"tickets":[
                    {"id":"t1","project":"Orchard","decisions":[{"id":"d1","state":"pending"}]},
                    {"id":"t2","project":"Orchard","decisions":[{"id":"d2","state":"pending"}]}]}}"#,
            ),
            "/api/v1/dispatch/tickets/t1" => (
                "500 Internal Server Error",
                r#"{"error":{"code":"too_large","message":"over the body cap"}}"#,
            ),
            _ => ("200 OK", r#"{"body":{"id":"t2"}}"#),
        };
        answer(s, status, body);
    }

    #[test]
    fn a_refused_ticket_ends_a_pass_only_when_a_wait_needs_it() {
        let (addr, pin) = listener(one_too_large);
        let secrets = FakeSecrets::default();
        let mut h = host(Uuid::from_u128(5));
        h.addresses = vec![addr];
        secrets
            .set(
                &h.account(),
                &format!(r#"{{"token":"t","spki_sha256":"{pin}"}}"#),
            )
            .unwrap();
        let pinned = Pinned::open(&secrets, &h).unwrap();
        let (tx, rx) = mpsc::channel();
        let reporter = Reporter {
            tx,
            wake: Arc::new(|| {}),
        };
        let mut watched = Watched {
            projects: vec!["Orchard".into()],
            ..Watched::default()
        };
        pinned
            .read_pass(&watched, &mut HashMap::new(), &reporter)
            .unwrap();
        let Ok(HostEvent::Report {
            report: HostReport::Listing(read),
            ..
        }) = rx.try_recv()
        else {
            panic!("no listing");
        };
        assert_eq!(read.listing.tickets.len(), 2);
        assert_eq!(read.reads.len(), 1);
        assert_eq!(read.reads[0].0, "t2");

        watched.tickets = vec!["t1".into()];
        let ended = pinned.read_pass(&watched, &mut HashMap::new(), &reporter);
        assert!(matches!(ended, Err(HostReport::Silent(_))), "{ended:?}");
    }

    #[test]
    fn an_address_rewritten_to_another_key_is_sent_no_token() {
        let told = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&told);
        let (stranger, _) = listener(move |mut s| {
            use std::io::Read as _;
            let mut buf = [0u8; 4096];
            if let Ok(n) = s.read(&mut buf)
                && String::from_utf8_lossy(&buf[..n]).contains("Bearer")
            {
                seen.store(true, Ordering::SeqCst);
            }
        });
        let (_, pin) = listener(|_| {});
        let secrets = FakeSecrets::default();
        let mut h = host(Uuid::from_u128(5));
        h.addresses = vec![stranger];
        secrets
            .set(
                &h.account(),
                &format!(r#"{{"token":"secret-token","spki_sha256":"{pin}"}}"#),
            )
            .unwrap();
        let (tx, _rx) = mpsc::channel();
        let reporter = Reporter {
            tx,
            wake: Arc::new(|| {}),
        };
        let watched = Watched {
            tickets: vec!["t1".into()],
            ..Watched::default()
        };
        let result = info_and_read(&secrets, &h, &watched, &reporter);
        assert_eq!(result, Err(HostReport::Broken(Broken::KeyChanged)));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !told.load(Ordering::SeqCst),
            "no token went to the stranger"
        );
    }
}
