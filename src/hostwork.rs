//! Calls to the process host that must not stall the frame: polls and
//! pane writes run here, each on one of two worker threads, and a server
//! shutdown on a thread of its own. Their answers wait on a channel for
//! `logic` to drain. Nothing here touches the core; the app turns each
//! answer into an action.
//!
//! Two lanes, so a capture of thirty panes never delays a send. Each is
//! one thread reading one FIFO channel: every write goes through a single
//! lane so that order never rests on how tmux treats separate client
//! processes, and no two pastes on one pane's buffer ever overlap.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::adapters::codex_status::Tracker;
use crate::core::{CodexStatus, Composer, RecordId, shows_auto_mode_dialog};
use crate::ports::host::{HostId, HostStatus, ProcessHost};

/// How many trailing lines a guarded write reads for a dialog first.
pub const DIALOG_LINES: usize = 30;

/// The longest `wait_done` waits for an answer. A lane's job takes
/// milliseconds and a shutdown gives up on its server well inside this.
const WAIT_LIMIT: Duration = Duration::from_secs(60);

/// Why a pane is being read, which decides where the text goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// A card's caption, and the whole snapshot when it is shown.
    Caption { snapshot: bool },
    /// Whether the pane sits at Claude's trust question.
    Trust,
    /// Whether the pane shows Claude Code's auto mode setup dialog.
    Dialog,
}

/// One pane to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    /// The record the text belongs to.
    pub id: RecordId,
    /// The pane to read.
    pub host: HostId,
    /// How many trailing lines to read; `None` reads the whole window.
    pub lines: Option<usize>,
    /// Where the text goes when it arrives.
    pub purpose: Purpose,
}

/// What a pane write sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteKind {
    /// Text then Enter.
    Line(String),
    Scheduled {
        id: RecordId,
        key: uuid::Uuid,
        text: String,
        agent: crate::core::AgentKind,
    },
    /// A Codex agent's due items as one line, then Enter; refused, like
    /// `Scheduled`, unless the pane shows its composer.
    Due {
        id: RecordId,
        text: String,
        agent: crate::core::AgentKind,
    },
    /// A queued delivery's line, then Enter: one refused at a dialog is
    /// put back to go later.
    Answer(String),
    /// Text then Enter from one of the owner's boxes, whose draft is
    /// settled by the outcome.
    Message {
        id: RecordId,
        text: String,
        from: Composer,
    },
    /// Text with line breaks typed as keys, then Enter
    /// (`ProcessHost::send_typed`).
    Typed(String),
    /// Raw bytes.
    Keys(Vec<u8>),
}

/// One write into a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneWrite {
    /// The pane written to.
    pub host: HostId,
    /// What the attempt is called in a failure notice.
    pub what: String,
    /// The bytes to send and how.
    pub kind: WriteKind,
    /// Read the pane first and write nothing if it shows Claude Code's
    /// auto mode setup dialog, whose Enter would accept it. Set for text
    /// into a Claude Code pane, never for raw keys.
    pub guard: bool,
}

/// A worker's answer to one job.
#[derive(Debug)]
pub enum Done {
    /// A host list, with the generation it was asked for under, and
    /// the server's pid when that was asked for and the host answered.
    Listed {
        generation: u64,
        result: Result<Vec<HostStatus>, String>,
        codex: HashMap<RecordId, CodexStatus>,
        server: Option<Option<u32>>,
    },
    /// The panes of one batch, in the order asked; a pane that could not
    /// be read has an `Err`.
    Captured(Vec<(Capture, Result<String, String>)>),
    /// A pane write's outcome, with the write handed back so the app can
    /// settle the message it carried.
    Wrote {
        write: PaneWrite,
        result: Result<(), String>,
    },
    /// A guarded write found the dialog in the pane and wrote nothing.
    Blocked { write: PaneWrite },
    /// The server was shut down (`ProcessHost::shut_down`), or not.
    ShutDown(Result<(), String>),
}

enum ReadJob {
    List {
        generation: u64,
        ask_server: bool,
        logs: Vec<(RecordId, PathBuf)>,
    },
    Captures(Vec<Capture>),
}

/// The worker threads and what is still out with them. A thread ends when
/// this is dropped, because its channel closes.
pub struct HostWork {
    reads: Sender<ReadJob>,
    writes: Sender<PaneWrite>,
    done: Receiver<Done>,
    /// Filled on the first `logic`; empty in tests, which drain by hand.
    wake: Arc<OnceLock<egui::Context>>,
    /// The host and the way back, for a shutdown's own thread.
    host: Arc<dyn ProcessHost>,
    answers: Answers,
    list_out: bool,
    captures_out: bool,
    writes_out: usize,
    shutdown_out: bool,
}

impl HostWork {
    /// Start both lanes on `host`. The `Arc` lets the frame and the two
    /// threads share one host; `ProcessHost: Send + Sync` is what makes
    /// that allowed.
    #[must_use]
    pub fn new(host: &Arc<dyn ProcessHost>) -> Self {
        let (reads, read_jobs) = mpsc::channel();
        let (writes, write_jobs) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let wake = Arc::new(OnceLock::new());
        let answers = Answers {
            done: done_tx,
            wake: Arc::clone(&wake),
        };
        let read_host = Arc::clone(host);
        let read_answers = answers.clone();
        std::thread::spawn(move || read_lane(&*read_host, &read_jobs, &read_answers));
        let write_host = Arc::clone(host);
        let write_answers = answers.clone();
        std::thread::spawn(move || write_lane(&*write_host, &write_jobs, &write_answers));
        Self {
            reads,
            writes,
            done,
            wake,
            host: Arc::clone(host),
            answers,
            list_out: false,
            captures_out: false,
            writes_out: 0,
            shutdown_out: false,
        }
    }

    /// Shut the server down on a thread of its own, on neither lane: a
    /// hung tmux child would hold a lane with no timeout, and the panes a
    /// queued write targets are about to end anyway. Answers with
    /// `Done::ShutDown`. Whether it was started (not while one is out).
    pub fn shut_down(&mut self) -> bool {
        if self.shutdown_out {
            return false;
        }
        let host = Arc::clone(&self.host);
        let answers = self.answers.clone();
        std::thread::spawn(move || {
            answers.send(Done::ShutDown(guarded(|| host.shut_down())));
        });
        self.shutdown_out = true;
        true
    }

    /// Give the workers the context to wake the frame with.
    pub fn wake(&self, ctx: &egui::Context) {
        self.wake.get_or_init(|| ctx.clone());
    }

    /// Queue a host list, unless one is still out: a slow tmux must not
    /// pile up polls. With `ask_server` the server's pid is read too, on
    /// the same lane. Whether it was queued.
    pub fn list(
        &mut self,
        generation: u64,
        ask_server: bool,
        logs: Vec<(RecordId, PathBuf)>,
    ) -> bool {
        if self.list_out {
            return false;
        }
        self.list_out = self
            .reads
            .send(ReadJob::List {
                generation,
                ask_server,
                logs,
            })
            .is_ok();
        self.list_out
    }

    /// Queue a batch of pane reads, unless one is still out. Whether it
    /// was queued.
    pub fn capture(&mut self, batch: Vec<Capture>) -> bool {
        if self.captures_out {
            return false;
        }
        self.captures_out = self.reads.send(ReadJob::Captures(batch)).is_ok();
        self.captures_out
    }

    /// Queue a pane write behind every earlier one. The write back as the
    /// error when the lane has ended and nothing was queued.
    ///
    /// # Errors
    /// Returns the write itself if the write lane's thread is gone.
    pub fn write(&mut self, write: PaneWrite) -> Result<(), PaneWrite> {
        self.writes.send(write).map_err(|e| e.0)?;
        self.writes_out += 1;
        Ok(())
    }

    /// An answer that has already arrived, without waiting.
    pub fn try_done(&mut self) -> Option<Done> {
        let done = self.done.try_recv().ok()?;
        self.mark(&done);
        Some(done)
    }

    /// The next answer, waiting for it; `None` once nothing is out.
    ///
    /// # Panics
    /// If a job is out and no answer comes within `WAIT_LIMIT`: a thread
    /// died outside `guarded` or a tmux command hung, and waiting on
    /// would hide that.
    pub fn wait_done(&mut self) -> Option<Done> {
        if !self.list_out && !self.captures_out && self.writes_out == 0 && !self.shutdown_out {
            return None;
        }
        let done = self
            .done
            .recv_timeout(WAIT_LIMIT)
            .expect("a host lane stopped answering");
        self.mark(&done);
        Some(done)
    }

    fn mark(&mut self, done: &Done) {
        match done {
            Done::Listed { .. } => self.list_out = false,
            Done::Captured(_) => self.captures_out = false,
            Done::Wrote { .. } | Done::Blocked { .. } => {
                self.writes_out = self.writes_out.saturating_sub(1);
            }
            Done::ShutDown(_) => self.shutdown_out = false,
        }
    }
}

/// How a lane answers: a result on the channel, then a nudge to the frame.
#[derive(Clone)]
struct Answers {
    done: Sender<Done>,
    wake: Arc<OnceLock<egui::Context>>,
}

impl Answers {
    fn send(&self, done: Done) {
        let _ = self.done.send(done);
        // After the send, so the pass this wakes finds the result.
        if let Some(ctx) = self.wake.get() {
            ctx.request_repaint();
        }
    }
}

/// Run one host call and report a panic as an error, so a lane survives
/// it and the frame still hears an answer to the job. `AssertUnwindSafe`
/// says nothing borrowed is reused in a broken state: the call only reads
/// its arguments, and a fake's lock recovers or panics again on its own.
fn guarded<T>(call: impl FnOnce() -> std::io::Result<T>) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(_) => Err("the host call panicked".to_owned()),
    }
}

fn read_lane(host: &dyn ProcessHost, jobs: &Receiver<ReadJob>, answers: &Answers) {
    let mut tracker = Tracker::default();
    for job in jobs {
        answers.send(match job {
            ReadJob::List {
                generation,
                ask_server,
                logs,
            } => {
                let mut codex = HashMap::new();
                let result = guarded(|| {
                    let list = host.list_with_pipes()?;
                    codex = tracker.observe(logs, &list);
                    Ok(list.statuses)
                });
                Done::Listed {
                    generation,
                    codex,
                    result,
                    // A failed query is no answer: it must not read as "no
                    // server".
                    server: ask_server
                        .then(|| guarded(|| host.server_pid()).ok())
                        .flatten(),
                }
            }
            ReadJob::Captures(batch) => Done::Captured(
                batch
                    .into_iter()
                    .map(|capture| {
                        let text = guarded(|| host.snapshot(&capture.host, capture.lines));
                        (capture, text)
                    })
                    .collect(),
            ),
        });
    }
}

// Codex has no turn hooks. A quiet pane alone could be an approval
// dialog, so require a composer near the bottom and no active turn.
fn scheduled_prompt(screen: &str, agent: crate::core::AgentKind) -> bool {
    if screen.trim().is_empty() || shows_auto_mode_dialog(screen) {
        return false;
    }
    let mut composer = false;
    for (index, line) in screen
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(6)
        .enumerate()
    {
        let lower = line.to_ascii_lowercase();
        if lower.contains("esc to interrupt")
            || lower.contains("esc to cancel")
            || lower.contains("enter to confirm")
        {
            return false;
        }
        if index < 3
            && let Some(text) = line.strip_prefix('›')
        {
            // Codex uses the same arrow for numbered choices.
            if text.trim_start().starts_with(char::is_numeric)
                && text
                    .trim_start()
                    .split_once('.')
                    .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
            {
                return false;
            }
            composer = true;
        }
    }
    agent == crate::core::AgentKind::ClaudeCode || composer
}

fn write_lane(host: &dyn ProcessHost, jobs: &Receiver<PaneWrite>, answers: &Answers) {
    for write in jobs {
        // A dialog can still appear between this read and the write.
        // Unattended sends wait if the screen could not be read.
        if let WriteKind::Scheduled { agent, .. } | WriteKind::Due { agent, .. } = &write.kind {
            if !guarded(|| host.snapshot(&write.host, Some(DIALOG_LINES)))
                .is_ok_and(|screen| scheduled_prompt(&screen, *agent))
            {
                answers.send(Done::Blocked { write });
                continue;
            }
        } else if write.guard
            && guarded(|| host.snapshot(&write.host, Some(DIALOG_LINES)))
                .is_ok_and(|screen| shows_auto_mode_dialog(&screen))
        {
            answers.send(Done::Blocked { write });
            continue;
        }
        let result = guarded(|| match &write.kind {
            WriteKind::Scheduled { text, .. }
            | WriteKind::Due { text, .. }
            | WriteKind::Line(text)
            | WriteKind::Answer(text)
            | WriteKind::Message { text, .. } => host.send_line(&write.host, text),
            WriteKind::Typed(text) => host.send_typed(&write.host, text),
            WriteKind::Keys(bytes) => host.write(&write.host, bytes),
        });
        answers.send(Done::Wrote { write, result });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::fakes::FakeHost;
    use crate::ports::host::Liveness;

    fn work(fake: &FakeHost) -> HostWork {
        let host: Arc<dyn ProcessHost> = Arc::new(fake.clone());
        HostWork::new(&host)
    }

    fn line(pane: &str, text: &str) -> PaneWrite {
        PaneWrite {
            host: HostId(pane.into()),
            what: format!("send to {pane}"),
            kind: WriteKind::Line(text.into()),
            guard: false,
        }
    }

    fn all_done(work: &mut HostWork) -> Vec<Done> {
        std::iter::from_fn(|| work.wait_done()).collect()
    }

    #[test]
    fn writes_run_in_the_order_queued() {
        let fake = FakeHost::default();
        fake.state().delay = Duration::from_millis(2);
        let mut work = work(&fake);
        for i in 0..5 {
            work.write(line("a", &format!("m{i}"))).unwrap();
        }
        assert_eq!(all_done(&mut work).len(), 5);
        let written: Vec<String> = fake
            .state()
            .written
            .iter()
            .map(|(_, t)| t.clone())
            .collect();
        assert_eq!(written, ["m0", "m1", "m2", "m3", "m4"]);
    }

    #[test]
    fn keys_keep_their_place_among_lines() {
        let fake = FakeHost::default();
        let mut work = work(&fake);
        work.write(line("a", "one")).unwrap();
        work.write(PaneWrite {
            host: HostId("a".into()),
            what: "keys".into(),
            kind: WriteKind::Keys(b"\x1b".to_vec()),
            guard: false,
        })
        .unwrap();
        work.write(line("a", "two")).unwrap();
        all_done(&mut work);
        let keys: Vec<Vec<u8>> = fake.state().keys.iter().map(|(_, k)| k.clone()).collect();
        assert_eq!(
            keys,
            [
                b"one".to_vec(),
                b"\r".to_vec(),
                b"\x1b".to_vec(),
                b"two".to_vec(),
                b"\r".to_vec()
            ]
        );
    }

    #[test]
    fn a_typed_write_goes_through_send_typed() {
        let fake = FakeHost::default();
        let mut work = work(&fake);
        work.write(PaneWrite {
            host: HostId("a".into()),
            what: "typed".into(),
            kind: WriteKind::Typed("d1 other: x\nOwner message: y".into()),
            guard: false,
        })
        .unwrap();
        all_done(&mut work);
        let state = fake.state();
        assert_eq!(
            state.typed,
            [(
                HostId("a".into()),
                "d1 other: x\nOwner message: y".to_owned()
            )]
        );
        assert!(state.written.is_empty(), "not a line");
    }

    #[test]
    fn a_failing_write_answers_once_and_later_writes_still_run() {
        let fake = FakeHost::default();
        fake.state().fail_write = Some("pane is dead".into());
        let mut work = work(&fake);
        work.write(line("a", "lost")).unwrap();
        let Some(Done::Wrote { write, result }) = work.wait_done() else {
            panic!("no answer");
        };
        assert_eq!(write.what, "send to a");
        assert_eq!(result, Err("pane is dead".to_owned()));
        assert!(work.wait_done().is_none(), "one answer");
        fake.state().fail_write = None;
        work.write(line("a", "kept")).unwrap();
        all_done(&mut work);
        assert_eq!(fake.state().written.len(), 1);
    }

    #[test]
    fn a_second_list_is_not_queued_while_one_is_out() {
        let fake = FakeHost::default();
        fake.state().delay = Duration::from_millis(20);
        let mut work = work(&fake);
        assert!(work.list(1, false, vec![]));
        assert!(!work.list(2, false, vec![]), "one is out");
        assert!(work.capture(Vec::new()));
        assert!(!work.capture(Vec::new()), "a batch is out");
        assert_eq!(all_done(&mut work).len(), 2);
        assert!(work.list(3, false, vec![]), "the lane is free again");
        all_done(&mut work);
    }

    #[test]
    fn reads_answer_in_request_order() {
        let fake = FakeHost::default();
        fake.state().delay = Duration::from_millis(2);
        fake.state().statuses.push(HostStatus {
            id: HostId("a".into()),
            liveness: Liveness::Running {
                pid: 1,
                command: "sh".into(),
            },
            cwd: None,
            last_activity: None,
            title: None,
        });
        fake.state()
            .snapshots
            .insert(HostId("a".into()), "screen".into());
        let mut work = work(&fake);
        let id = RecordId(uuid::Uuid::new_v4());
        work.capture(vec![Capture {
            id,
            host: HostId("a".into()),
            lines: Some(3),
            purpose: Purpose::Trust,
        }]);
        work.list(7, false, vec![]);
        let answers = all_done(&mut work);
        let [
            Done::Captured(panes),
            Done::Listed {
                generation, result, ..
            },
        ] = &answers[..]
        else {
            panic!("out of order: {answers:?}");
        };
        assert_eq!(panes[0].1.as_deref(), Ok("screen"));
        assert_eq!(*generation, 7);
        assert_eq!(result.as_ref().map(Vec::len), Ok(1));
    }

    #[test]
    fn a_panicking_read_still_answers_and_the_lane_survives() {
        let fake = FakeHost::default();
        fake.state().panic_snapshot = true;
        let mut work = work(&fake);
        work.capture(vec![Capture {
            id: RecordId(uuid::Uuid::new_v4()),
            host: HostId("a".into()),
            lines: None,
            purpose: Purpose::Trust,
        }]);
        let Some(Done::Captured(panes)) = work.wait_done() else {
            panic!("no answer");
        };
        assert!(panes[0].1.is_err());
        assert!(work.list(1, false, vec![]));
        assert!(matches!(work.wait_done(), Some(Done::Listed { .. })));
    }

    #[test]
    fn a_shutdown_answers_while_a_slow_write_is_still_out() {
        let fake = FakeHost::default();
        fake.state().delay = Duration::from_millis(300);
        let mut work = work(&fake);
        work.write(line("a", "slow")).unwrap();
        assert!(work.shut_down());
        assert!(!work.shut_down(), "one is out");
        let first = work.wait_done().expect("an answer");
        assert!(matches!(first, Done::ShutDown(Ok(()))), "{first:?}");
        assert_eq!(fake.state().shutdowns, 1);
        assert!(matches!(work.wait_done(), Some(Done::Wrote { .. })));
        assert!(work.wait_done().is_none());
    }

    #[test]
    fn a_write_to_an_ended_lane_comes_back_unqueued() {
        let fake = FakeHost::default();
        let mut work = work(&fake);
        let (dead, _) = mpsc::channel();
        work.writes = dead;
        let back = work.write(line("a", "x")).unwrap_err();
        assert_eq!(back, line("a", "x"));
        assert!(work.wait_done().is_none(), "nothing is out");
    }

    #[test]
    fn a_list_carries_the_server_pid_only_when_asked_and_answered() {
        let fake = FakeHost::default();
        fake.state().server_pid = Some(77);
        let mut work = work(&fake);
        work.list(1, false, vec![]);
        let Some(Done::Listed { server, .. }) = work.wait_done() else {
            panic!("no list");
        };
        assert_eq!(server, None, "not asked");
        assert_eq!(fake.state().server_pid_asked, 0);
        work.list(2, true, vec![]);
        let Some(Done::Listed { server, .. }) = work.wait_done() else {
            panic!("no list");
        };
        assert_eq!(server, Some(Some(77)));
        fake.state().server_pid = None;
        work.list(3, true, vec![]);
        let Some(Done::Listed { server, .. }) = work.wait_done() else {
            panic!("no list");
        };
        assert_eq!(server, Some(None), "no server is an answer");
        fake.state().fail_server_pid = Some("tmux broke".into());
        work.list(4, true, vec![]);
        let Some(Done::Listed { server, .. }) = work.wait_done() else {
            panic!("no list");
        };
        assert_eq!(server, None, "a failed query is no answer");
    }

    const DIALOG: &str = "────────────────────────────────\n Teach auto mode about your environment?\n Auto mode works better when it knows your environment.\n ❯ 1. Yes\n   2. Not now\n Enter to confirm · Esc to cancel\n";

    #[test]
    fn scheduled_writes_wait_for_a_codex_composer_and_avoid_dialogs() {
        use crate::core::AgentKind::{ClaudeCode, Codex};
        assert!(!scheduled_prompt(DIALOG, ClaudeCode));
        assert!(!scheduled_prompt("", ClaudeCode));
        assert!(!scheduled_prompt(
            "› 1. Yes, proceed
  2. No",
            Codex
        ));
        assert!(!scheduled_prompt(
            "Working (Esc to interrupt)
› Ask anything",
            Codex
        ));
        assert!(!scheduled_prompt("A previous reply", Codex));
        let fake = FakeHost::default();
        let mut lane = work(&fake);
        let mut scheduled = line("a", "check");
        scheduled.kind = WriteKind::Scheduled {
            id: RecordId::new(),
            key: uuid::Uuid::new_v4(),
            text: "check".into(),
            agent: Codex,
        };
        for (screen, allowed) in [
            (DIALOG, false),
            (
                "› Ask anything
  model · cwd",
                true,
            ),
        ] {
            fake.state()
                .snapshots
                .insert(scheduled.host.clone(), screen.to_owned());
            lane.write(scheduled.clone()).unwrap();
            assert_eq!(
                matches!(lane.wait_done(), Some(Done::Wrote { result: Ok(()), .. })),
                allowed
            );
        }
        assert_eq!(fake.state().written.len(), 1);
    }

    #[test]
    fn a_due_line_is_blocked_without_a_composer() {
        let fake = FakeHost::default();
        let mut lane = work(&fake);
        let due = PaneWrite {
            kind: WriteKind::Due {
                id: RecordId::new(),
                text: "D1 is due".into(),
                agent: crate::core::AgentKind::Codex,
            },
            ..line("a", "")
        };
        for (screen, allowed) in [
            ("A previous reply", false),
            ("Allow this command?\n› 1. Yes, proceed\n  2. No", false),
            ("› Ask anything\n  model · cwd", true),
        ] {
            fake.state()
                .snapshots
                .insert(due.host.clone(), screen.to_owned());
            lane.write(due.clone()).unwrap();
            let done = lane.wait_done();
            assert_eq!(
                matches!(done, Some(Done::Wrote { result: Ok(()), .. })),
                allowed,
                "{done:?}"
            );
        }
        let written = &fake.state().written;
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].1, "D1 is due");
    }

    fn guarded_line(pane: &str, text: &str) -> PaneWrite {
        PaneWrite {
            guard: true,
            ..line(pane, text)
        }
    }

    #[test]
    fn a_guarded_write_into_the_dialog_writes_nothing() {
        let fake = FakeHost::default();
        fake.state()
            .snapshots
            .insert(HostId("a".into()), DIALOG.into());
        let mut work = work(&fake);
        work.write(guarded_line("a", "hello")).unwrap();
        let Some(Done::Blocked { write }) = work.wait_done() else {
            panic!("not blocked");
        };
        assert_eq!(write, guarded_line("a", "hello"));
        assert!(work.wait_done().is_none(), "one answer");
        let state = fake.state();
        assert!(
            state.written.is_empty() && state.keys.is_empty(),
            "no text, no Enter"
        );
    }

    #[test]
    fn unguarded_writes_and_keys_go_into_the_dialog() {
        let fake = FakeHost::default();
        fake.state()
            .snapshots
            .insert(HostId("a".into()), DIALOG.into());
        let mut work = work(&fake);
        work.write(line("a", "plain")).unwrap();
        work.write(PaneWrite {
            host: HostId("a".into()),
            what: "escape".into(),
            kind: WriteKind::Keys(b"\x1b".to_vec()),
            guard: false,
        })
        .unwrap();
        let answers = all_done(&mut work);
        assert!(
            answers
                .iter()
                .all(|d| matches!(d, Done::Wrote { result: Ok(()), .. }))
        );
        assert_eq!(fake.state().written.len(), 1);
    }

    #[test]
    fn a_guarded_write_to_a_clear_pane_or_one_that_cannot_be_read_goes_through() {
        let fake = FakeHost::default();
        fake.state()
            .snapshots
            .insert(HostId("a".into()), "❯ \n".into());
        let mut work = work(&fake);
        work.write(guarded_line("a", "clear")).unwrap();
        assert!(matches!(
            work.wait_done(),
            Some(Done::Wrote { result: Ok(()), .. })
        ));
        fake.state()
            .snapshots
            .insert(HostId("a".into()), DIALOG.into());
        fake.state().panic_snapshot = true;
        work.write(guarded_line("a", "unread")).unwrap();
        assert!(matches!(
            work.wait_done(),
            Some(Done::Wrote { result: Ok(()), .. })
        ));
        let written: Vec<String> = fake
            .state()
            .written
            .iter()
            .map(|(_, t)| t.clone())
            .collect();
        assert_eq!(written, ["clear", "unread"]);
    }
}
