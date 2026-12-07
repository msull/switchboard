//! Whether programs under the tmux server may have lost local network
//! access, and what restarting the server would cost.
//!
//! macOS charges a local network connect to the "responsible" app, and
//! a tmux server that outlives the app that started it can leave its
//! panes' non-Apple programs refused with `EHOSTUNREACH`. No API says
//! whether a process has access, so the app reports what it can know: a
//! server that was already up when this instance started, and a refused
//! connect that `switchboard-mcp` in a pane reports, with `/usr/bin/nc`
//! as the control. Nothing is restarted here.
//!
//! The finding is transient: every start asks the host afresh, so a
//! relaunch finds the state again and a dismissal lasts one run.

use super::action::{AppAction, AppCore};
use super::{CardState, SessionKind};

/// The most characters of a reported target kept.
pub const LAN_TARGET_MAX_CHARS: usize = 80;

/// A connect a session reported refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanRefusal {
    /// The address refused, as `host:port`, already cleaned.
    pub target: String,
    /// Whether `/usr/bin/nc` reached the same address: the refusal was
    /// the program's, not the network's.
    pub control: bool,
}

/// What is known about the local network under the tmux server.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LanFinding {
    /// The pid of a server that was up before this instance started.
    pub outlived: Option<u32>,
    /// The strongest refusal a session reported.
    pub refused: Option<LanRefusal>,
    /// The toast was dismissed; the Settings menu still offers it.
    pub dismissed: bool,
}

/// Running sessions in every space, which a server restart would end.
/// Counts only, so no session name crosses a space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RestartCost {
    pub agents: usize,
    pub shells: usize,
    pub services: usize,
    pub commands: usize,
    /// Running sessions mid-turn.
    pub working: usize,
    /// Running sessions waiting on the owner.
    pub waiting: usize,
}

impl RestartCost {
    /// Every running session.
    #[must_use]
    pub fn total(&self) -> usize {
        self.agents + self.shells + self.services + self.commands
    }
}

/// `n` and the noun, plural unless `n` is one.
fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// A reported target as the app shows it: control characters dropped,
/// trimmed, and cut at `LAN_TARGET_MAX_CHARS` characters. The text comes
/// from a pane, so it may hold anything.
fn clean_target(target: &str) -> String {
    let kept: String = target.chars().filter(|c| !c.is_control()).collect();
    kept.trim().chars().take(LAN_TARGET_MAX_CHARS).collect()
}

impl AppCore {
    /// Turn the watch on: the app asks for the server at start, and the
    /// update flow warns. `socket` is the tmux socket's name, for the
    /// restart instructions. Set once, before `start`, like the version.
    pub fn watch_local_network(&mut self, socket: impl Into<String>) {
        self.host_socket = Some(socket.into());
    }

    /// Whether the watch is on.
    #[must_use]
    pub fn lan_watch(&self) -> bool {
        self.host_socket.is_some()
    }

    /// What is known, while anything is.
    #[must_use]
    pub fn lan_finding(&self) -> Option<&LanFinding> {
        self.lan.as_ref()
    }

    /// The pid of a server that outlived its app, while the finding says
    /// so: the host poll then reads the pid too.
    #[must_use]
    pub fn lan_outlived(&self) -> Option<u32> {
        self.lan.as_ref().and_then(|f| f.outlived)
    }

    pub(super) fn lan_action(&mut self, action: AppAction) {
        match action {
            AppAction::HostServerOutlived(pid) => {
                // Another instance holds the store and may own the server.
                if self.read_only {
                    return;
                }
                self.lan.get_or_insert_with(LanFinding::default).outlived = Some(pid);
            }
            AppAction::HostServerChecked(answer) => {
                let Some(pid) = self.lan_outlived() else {
                    return;
                };
                // A different server, or none, is not the one that
                // outlived its app: what was found was about that one.
                if answer != Some(pid) {
                    self.lan = None;
                }
            }
            AppAction::LanRefused { target, control } => {
                self.lan_refused(&target, control);
            }
            AppAction::DismissLanNotice => {
                if let Some(f) = &mut self.lan {
                    f.dismissed = true;
                }
            }
            _ => unreachable!("dispatched by `dispatch` itself"),
        }
    }

    /// A refusal a session reported. A proven one is never replaced by
    /// an unproven one, and the first proven one brings a dismissed
    /// toast back.
    pub(super) fn lan_refused(&mut self, target: &str, control: bool) {
        let f = self.lan.get_or_insert_with(LanFinding::default);
        let proven_before = f.refused.as_ref().is_some_and(|r| r.control);
        if proven_before && !control {
            return;
        }
        if control && !proven_before {
            f.dismissed = false;
        }
        f.refused = Some(LanRefusal {
            target: clean_target(target),
            control,
        });
    }

    /// The running sessions a server restart would end.
    #[must_use]
    pub fn restart_cost(&self) -> RestartCost {
        let mut cost = RestartCost::default();
        for s in self.workspaces.iter().flat_map(|w| &w.sessions) {
            if !self.is_running(s.id) {
                continue;
            }
            match s.kind {
                SessionKind::Agent(_) => cost.agents += 1,
                SessionKind::Shell => cost.shells += 1,
                SessionKind::Service => cost.services += 1,
                SessionKind::Command => cost.commands += 1,
            }
            match self.card_state(s.id) {
                CardState::Working => cost.working += 1,
                CardState::WaitingOnYou => cost.waiting += 1,
                _ => {}
            }
        }
        cost
    }

    /// The toast's one line, while there is a finding not dismissed.
    #[must_use]
    pub fn lan_toast(&self) -> Option<String> {
        let f = self.lan.as_ref().filter(|f| !f.dismissed)?;
        Some(match (&f.refused, f.outlived) {
            (Some(r), _) if r.control => "A session was refused the local network".to_owned(),
            (_, Some(_)) => {
                "Programs under the running tmux server may have lost local network access"
                    .to_owned()
            }
            (Some(r), None) => format!("A session could not reach {}", r.target),
            (None, None) => return None,
        })
    }

    /// The Local network dialog's paragraphs, in order. The cost and the
    /// cure show only for a server that outlived its app: a refusal
    /// under this instance's own server is not cured by a restart.
    #[must_use]
    pub fn lan_lines(&self) -> Vec<String> {
        let Some(f) = &self.lan else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        if f.outlived.is_some() {
            lines.push(
                "The tmux server was already running when Switchboard started. Programs under it \
                 other than macOS's own, in new sessions too, may fail with No route to host."
                    .to_owned(),
            );
        }
        if let Some(r) = &f.refused {
            lines.push(if r.control {
                format!(
                    "{} refused a session with No route to host while /usr/bin/nc reached it.",
                    r.target
                )
            } else {
                format!(
                    "{} refused a session with No route to host, and /usr/bin/nc could not reach \
                     it either, so the host may just be unreachable.",
                    r.target
                )
            });
        }
        lines.push(
            "Also check System Settings, Privacy & Security, Local Network: Switchboard should be \
             on there."
                .to_owned(),
        );
        // The socket is set whenever the watch is on, and only the watch
        // finds a server that outlived its app.
        if let (Some(_), Some(socket)) = (f.outlived, &self.host_socket) {
            lines.push(format!(
                "Restarting the tmux server is the likely cure, though not a certain one. {}",
                self.restart_cost_sentence()
            ));
            lines.push(format!(
                "To restart it: quit Switchboard, run `tmux -L {socket} kill-server` in a terminal \
                 outside Switchboard, then open Switchboard again. Autostart services, a Dispatch \
                 runner among them, start again."
            ));
        }
        lines
    }

    /// "It ends N running sessions: …", with what is mid-turn and what
    /// waits on the owner.
    fn restart_cost_sentence(&self) -> String {
        let c = self.restart_cost();
        if c.total() == 0 {
            return "It ends no running sessions.".to_owned();
        }
        format!(
            "It ends {}: {}, {}, {}, {}; {} mid-turn, {} waiting on you. Agents are not resumed; \
             each resume is a paid turn on your click.",
            count(c.total(), "running session"),
            count(c.agents, "agent"),
            count(c.shells, "shell"),
            count(c.services, "service"),
            count(c.commands, "command"),
            c.working,
            c.waiting,
        )
    }

    /// The warning the update flow shows while the watch is on and any
    /// session is running: the new app will not own the surviving server.
    #[must_use]
    pub fn lan_update_warning(&self) -> Option<String> {
        if !self.lan_watch() {
            return None;
        }
        let total = self.restart_cost().total();
        (total > 0).then(|| {
            format!(
                "Sessions keep running through the update, but may lose local network access \
                 until the tmux server is restarted, which ends {}.",
                count(total, "running session")
            )
        })
    }
}
