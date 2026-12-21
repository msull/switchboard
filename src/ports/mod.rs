//! Capabilities the core needs from the outside world, as traits. Every
//! port has a fake in `adapters::fakes`.

pub mod agent;
pub mod artifacts;
pub mod changes;
pub mod control;
pub mod controller;
pub mod dispatch;
pub mod events;
pub mod evidence;
pub mod host;
pub mod items;
pub mod opener;
pub mod owed;
pub mod paired_hosts;
pub mod project_config;
pub mod remote;
pub mod round_files;
pub mod secrets;
pub mod standing;
pub mod store;
pub mod transcript;
pub mod updates;
