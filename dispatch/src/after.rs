//! A pipeline's `[after]` commands: `park`, run once a park has stopped
//! everything and before the ticket reads `parked`, and `close`, run once
//! a close has stopped everything and before its trees are removed. Each
//! is started by the stepping runner alone, since only the process that
//! spawned a check can poll it, and is recorded on the ticket before it
//! is spawned, so no park or close ever starts it twice. A failure is
//! recorded and undoes neither.

use anyhow::Result;

use crate::pipeline::{After, Pipeline};
use crate::scheduler::{Runner, confine_for, env_for, primary_tree};
use crate::ticket::{CommandRun, Ticket};

/// How long an `[after]` command may run before its process group is
/// killed and the park or close goes on.
pub const COMMAND_LIMIT_MS: u64 = 600_000;

/// What a command found lost records: a runner restart took the only
/// process that could read its exit.
pub const LOST: &str = "lost with a runner restart; it may have run";

/// Which of the two commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterKind {
    Park,
    Close,
}

impl AfterKind {
    /// The key's name under `[after]`, and the word in logs and keys.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Park => "park",
            Self::Close => "close",
        }
    }

    /// Where the ticket keeps this command's record.
    fn slot(self, t: &mut Ticket) -> &mut Option<CommandRun> {
        match self {
            Self::Park => &mut t.park_command,
            Self::Close => &mut t.close.command,
        }
    }
}

impl After {
    /// The argv named for this kind, if any.
    #[must_use]
    pub fn argv(&self, kind: AfterKind) -> Option<&[String]> {
        match kind {
            AfterKind::Park => self.park.as_deref(),
            AfterKind::Close => self.close.as_deref(),
        }
    }
}

/// The check key a command runs under: one per run, so a later park's
/// command is never mistaken for an earlier one's.
#[must_use]
pub fn command_key(t: &Ticket, kind: AfterKind, started_ms: u64) -> String {
    format!("after:{}:{}:{started_ms}", t.id, kind.word())
}

impl Runner {
    /// Whether the park or close may go on past its `[after]` command:
    /// true once the command has ended or when there is none to run;
    /// false while it runs, and in any process but the stepping runner,
    /// which alone can start and poll it.
    pub(crate) fn after_done(
        &mut self,
        t: &mut Ticket,
        kind: AfterKind,
        now_ms: u64,
    ) -> Result<bool> {
        match kind.slot(t) {
            Some(run) if run.ended_ms.is_some() => return Ok(true),
            Some(_) if self.stepping => return self.poll_after(t, kind, now_ms),
            Some(_) => return Ok(false),
            None => {}
        }
        // An unreadable copy names no command: the park finishes, and
        // the close keeps its trees as it already does.
        let Ok(p) = self.pipeline_of(t) else {
            return Ok(true);
        };
        let Some(argv) = p.after.argv(kind) else {
            return Ok(true);
        };
        if !self.stepping {
            return Ok(false);
        }
        self.start_after(t, &p, argv, kind, now_ms)?;
        Ok(kind.slot(t).as_ref().is_some_and(|r| r.ended_ms.is_some()))
    }

    /// The command recorded, then spawned, then its group saved. A
    /// spawn error ends it at once.
    fn start_after(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        argv: &[String],
        kind: AfterKind,
        now_ms: u64,
    ) -> Result<()> {
        let log_dir = self
            .data
            .ticket_dir(&t.id)
            .join("after")
            .join(format!("{}-{now_ms}", kind.word()));
        std::fs::create_dir_all(&log_dir)?;
        let log = log_dir.join("command.log");
        // Saved before the spawn: a crash between leaves a record that
        // reads as lost, never a second start.
        *kind.slot(t) = Some(CommandRun {
            argv: argv.to_vec(),
            log: log.clone(),
            started_ms: now_ms,
            group: None,
            ended_ms: None,
            failed: None,
        });
        self.save_ticket(t, now_ms)?;
        let tree = primary_tree(t, p).filter(|d| d.is_dir());
        let dir = tree.clone().unwrap_or_else(|| log_dir.clone());
        let env = after_env(t, tree.as_deref());
        let key = command_key(t, kind, now_ms);
        let started = match confine_for(t, p, None, &[&log_dir], None) {
            Some(confine) => {
                self.git
                    .start_check_confined(&key, &dir, argv, &env, &log, &confine, &[])
            }
            None => self.git.start_check(&key, &dir, argv, &env, &log, &[]),
        };
        let group = self.git.check_group(&key);
        let id = t.id.clone();
        let run = kind.slot(t).as_mut().expect("saved above");
        match started {
            Ok(()) => {
                log::info!("ticket {id} {} command started ({key})", kind.word());
                run.group = group;
            }
            Err(e) => {
                let why = format!("could not start: {e:#}");
                log::warn!("ticket {id} {} command {why}", kind.word());
                run.ended_ms = Some(now_ms);
                run.failed = Some(why);
            }
        }
        self.save_ticket(t, now_ms)
    }

    /// A started command read: its exit recorded, or at the limit its
    /// group killed and the time-out recorded, or a lost one waited for
    /// while its recorded group runs.
    fn poll_after(&mut self, t: &mut Ticket, kind: AfterKind, now_ms: u64) -> Result<bool> {
        let run = kind.slot(t).clone().expect("polled only with a record");
        let key = command_key(t, kind, run.started_ms);
        let past = now_ms >= run.started_ms.saturating_add(COMMAND_LIMIT_MS);
        let failed = match self.git.poll_check(&key) {
            Some(Ok(0)) => None,
            Some(Ok(code)) => Some(format!("exited {code}")),
            None if !past => {
                log::info!("ticket {}: {} command is running", t.id, kind.word());
                return Ok(false);
            }
            None => {
                self.destroy_after(t, kind, &key);
                Some(format!(
                    "timed out after {} minutes",
                    COMMAND_LIMIT_MS / 60_000
                ))
            }
            Some(Err(_)) => match &run.group {
                // Lost, as `commands_settled` treats a lost deploy: waited
                // for by its recorded group, so a close does not remove
                // the trees under it.
                Some(g) if self.git.group_running(&key, g) => {
                    if !past {
                        log::info!(
                            "ticket {}: {} command was lost with a runner restart and still runs",
                            t.id,
                            kind.word()
                        );
                        return Ok(false);
                    }
                    self.git.adopt_check(&key, g, false);
                    self.destroy_after(t, kind, &key);
                    Some(LOST.to_owned())
                }
                _ => Some(LOST.to_owned()),
            },
        };
        match &failed {
            Some(why) => log::warn!("ticket {} {} command failed: {why}", t.id, kind.word()),
            None => log::info!("ticket {} {} command ended", t.id, kind.word()),
        }
        let rec = kind.slot(t).as_mut().expect("polled only with a record");
        rec.ended_ms = Some(now_ms);
        rec.failed = failed;
        self.save_ticket(t, now_ms)?;
        Ok(true)
    }

    /// The command's group killed and waited for. One still there after
    /// the wait is logged and left: the park or close goes on.
    fn destroy_after(&mut self, t: &Ticket, kind: AfterKind, key: &str) {
        if !self.git.destroy_check(key) {
            log::warn!(
                "ticket {} {} command: its process group outlived the kill",
                t.id,
                kind.word()
            );
        }
    }
}

/// What an `[after]` command gets in its environment: `DISPATCH_TICKET`,
/// `DISPATCH_BRANCH` when every lane record names the same branch, and
/// `DISPATCH_TREE` and `DISPATCH_WORKTREES` (one `<lane>=<path>` line per
/// lane not removed), both set even when empty. No `DISPATCH_LANE`: it is
/// the ticket's command, not a lane's.
fn after_env(t: &Ticket, tree: Option<&std::path::Path>) -> Vec<(String, String)> {
    let branch = t
        .lanes
        .first()
        .map(|l| l.branch.as_str())
        .filter(|b| t.lanes.iter().all(|l| l.branch == *b));
    let mut env = env_for(t, None, branch);
    env.push((
        "DISPATCH_TREE".to_owned(),
        tree.map(|d| d.display().to_string()).unwrap_or_default(),
    ));
    let worktrees: Vec<String> = t
        .lanes
        .iter()
        .filter(|l| !l.removed)
        .map(|l| format!("{}={}", l.name, l.worktree.display()))
        .collect();
    env.push(("DISPATCH_WORKTREES".to_owned(), worktrees.join("\n")));
    env
}
