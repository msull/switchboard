//! Deterministic application core: no egui, no threads, no I/O.

pub mod action;
pub mod carousel;
pub mod changelog;
mod control;
mod controller;
pub mod decision_subs;
mod definitions;
pub mod dialog;
pub mod diff;
pub mod dispatch;
pub mod env;
mod events;
pub mod file_refs;
pub mod grid;
pub mod items;
pub mod lan;
pub mod model;
pub mod owed;
pub mod paired_hosts;
pub mod reconcile;
pub mod remote;
pub mod revision;
pub mod schedules;
mod sessions;
pub mod standing;
pub mod ticket_pane;
pub mod ticket_waits;
pub mod tickets;
pub mod updates;
pub mod window_fit;
mod workflow;

#[cfg(test)]
mod tests;

pub use action::{
    AppAction, AppCore, Clock, CodexStatus, Composer, ENV_SETUP_LOCKED, ENV_SETUP_WINDOW, Effect,
    Notice, PAIRING_ATTEMPTS, PAIRING_FAILURES_MAX, PAIRING_SOURCES_MAX, PAIRING_WINDOW,
    PairingSource, PairingWindow, RULE_SCALE, RuleTally, View, clamp_scale,
};
pub use control::{ControlAction, ControlOutcome, GrantTarget, LaunchProof, aws_view};
pub use controller::{MenuKind, RadialMenu, UiRequest};
pub use dialog::{AUTO_MODE_DIALOG_TITLE, shows_auto_mode_dialog};
pub use dispatch::{
    DISPATCH_POLL, DispatchState, RunnerStanding, SupervisorChip, SupervisorState, TicketListing,
    TicketOnly, TicketSort, WaitingAgent,
};
pub use env::{Resolved, ResolvedVar, SecretScope, SetsResolved, Source, resolve_sets, token_hash};
pub use model::*;
pub use reconcile::{
    DispatchCost, LiveCounts, RECORD_ID_ENV, RECORD_TOKEN_ENV, RestartCost, RunnerAfterRestart,
};
pub use remote::RemoteKeyProblem;
pub use sessions::can_fork;
pub use workflow::{round_paths, round_status, snapshot_dir};
