//! Tell the app when a connect to a host was refused with
//! `EHOSTUNREACH`, which is how macOS refuses a program the local
//! network. The same errno also means a host that is just not there, so
//! `/usr/bin/nc`, a macOS binary the refusal does not touch, dials the
//! same address as the control: if it gets through, the refusal was
//! this program's.
//!
//! The report goes to the app's `control.sock` with the pane's launch
//! token, as `switchboard-env` sends its requests. It is sent only from
//! inside a Switchboard pane, at most once a minute, and any failure to
//! send (no app, an older app that does not know the request) is
//! ignored: the agent's tool result is the same either way.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use switchboard_control::{Body, Client, Request, SOCKET_FILE, credentials, data_dir, op_id};

/// The least time between two reports from one process.
pub const REPORT_EVERY: Duration = Duration::from_mins(1);

/// How long the app may take to answer; a report is never worth more.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// When this process last reported.
static LAST: Mutex<Option<Instant>> = Mutex::new(None);

/// The report threads that may still be running.
static PENDING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Report `addr` refused, on a thread of its own so the failing call is
/// not held up by the control. Off macOS this does nothing: Local
/// Network privacy is macOS's.
pub fn report(addr: SocketAddr) {
    if !cfg!(target_os = "macos") {
        return;
    }
    spawn(move || {
        Reporter {
            socket: data_dir().join(SOCKET_FILE),
            credentials: credentials().ok(),
            control: &nc_reaches,
            last: &LAST,
        }
        .report(addr, Instant::now());
    });
}

/// Run `work` on a thread that `wait` will join.
fn spawn(work: impl FnOnce() + Send + 'static) {
    let mut pending = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
    // The server lives long: finished threads are not kept.
    pending.retain(|t| !t.is_finished());
    pending.push(std::thread::spawn(work));
}

/// Wait for the reports under way. A process about to exit calls this,
/// since exiting ends its threads wherever they are.
pub fn wait() {
    let pending = std::mem::take(&mut *PENDING.lock().unwrap_or_else(PoisonError::into_inner));
    for thread in pending {
        // A report that panicked has nothing left to wait for.
        let _ = thread.join();
    }
}

/// Whether `/usr/bin/nc` connects to `addr` within three seconds. Its
/// stdio is null: this process's own stdio is the MCP channel.
fn nc_reaches(addr: SocketAddr) -> bool {
    Command::new("/usr/bin/nc")
        .args(["-z", "-G", "3"])
        .arg(addr.ip().to_string())
        .arg(addr.port().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// One report's inputs, so a test can give its own socket, credentials,
/// control and clock.
struct Reporter<'a> {
    socket: PathBuf,
    /// The pane's record id and launch token; `None` outside a pane.
    credentials: Option<(String, String)>,
    control: &'a dyn Fn(SocketAddr) -> bool,
    last: &'a Mutex<Option<Instant>>,
}

impl Reporter<'_> {
    /// Run the control and send the report, unless outside a pane or
    /// within `REPORT_EVERY` of the last one. Whether it was sent.
    fn report(&self, addr: SocketAddr, now: Instant) -> bool {
        let Some((session, token)) = self.credentials.clone() else {
            return false;
        };
        {
            let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            if last.is_some_and(|at| now.duration_since(at) < REPORT_EVERY) {
                return false;
            }
            *last = Some(now);
        }
        let control = (self.control)(addr);
        send(
            &self.socket,
            Body::SessionLanRefused {
                session,
                token,
                target: addr.to_string(),
                control,
            },
        )
    }
}

/// One request on `socket`; whether the app answered at all.
fn send(socket: &Path, body: Body) -> bool {
    let Ok(mut client) = Client::connect_with_timeout(socket, SEND_TIMEOUT) else {
        return false;
    };
    client
        .call(&Request::new(op_id("switchboard-mcp"), body))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use switchboard_control::Reply;

    /// A listener in a temp directory that answers every request and
    /// hands back each one it read.
    fn app() -> (
        tempfile::TempDir,
        PathBuf,
        std::sync::mpsc::Receiver<Request>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let _ = tx.send(Request::parse(line.trim_end()).unwrap());
                let mut w = &stream;
                let _ = w.write_all(Reply::failed("not known").to_line().as_bytes());
            }
        });
        (dir, path, rx)
    }

    fn addr() -> SocketAddr {
        "192.0.2.1:43187".parse().unwrap()
    }

    #[test]
    fn a_refusal_is_sent_with_the_token_and_the_controls_answer() {
        let (_dir, socket, rx) = app();
        let last = Mutex::new(None);
        let asked = Mutex::new(Vec::new());
        let control = |a: SocketAddr| {
            asked.lock().unwrap().push(a);
            true
        };
        let reporter = Reporter {
            socket,
            credentials: Some(("rec".into(), "tok".into())),
            control: &control,
            last: &last,
        };
        let now = Instant::now();
        assert!(
            reporter.report(addr(), now),
            "an app's refusal still counts as sent"
        );
        let req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(req.op.starts_with("switchboard-mcp-"), "{}", req.op);
        assert_eq!(
            req.body,
            Body::SessionLanRefused {
                session: "rec".into(),
                token: "tok".into(),
                target: "192.0.2.1:43187".into(),
                control: true,
            }
        );
        assert_eq!(*asked.lock().unwrap(), [addr()]);

        assert!(
            !reporter.report(addr(), now + Duration::from_secs(59)),
            "once a minute"
        );
        assert_eq!(asked.lock().unwrap().len(), 1, "the control did not run");
        assert!(reporter.report(addr(), now + REPORT_EVERY));
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn wait_returns_only_after_a_report_under_way_has_finished() {
        let (tx, rx) = std::sync::mpsc::channel();
        spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            tx.send(()).unwrap();
        });
        wait();
        assert_eq!(rx.try_recv(), Ok(()));
    }

    #[test]
    fn nothing_is_sent_outside_a_pane() {
        let (_dir, socket, rx) = app();
        let last = Mutex::new(None);
        let control = |_: SocketAddr| -> bool { panic!("the control ran") };
        let reporter = Reporter {
            socket,
            credentials: None,
            control: &control,
            last: &last,
        };
        assert!(!reporter.report(addr(), Instant::now()));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert_eq!(*last.lock().unwrap(), None);
    }

    #[test]
    fn no_app_is_no_report_and_no_error() {
        let dir = tempfile::tempdir().unwrap();
        let last = Mutex::new(None);
        let control = |_: SocketAddr| false;
        let reporter = Reporter {
            socket: dir.path().join("absent.sock"),
            credentials: Some(("rec".into(), "tok".into())),
            control: &control,
            last: &last,
        };
        assert!(!reporter.report(addr(), Instant::now()));
    }
}
