//! A standing agent's items file, `<data dir>/standing-items/<name>.json`:
//! read when the store loads and when an agent is made or remade, and
//! written whole after every call, through the store's atomic path.

use crate::core::items::ItemStore;

/// Where each standing agent's items file is read and written; the
/// core never touches the disk itself.
pub trait StandingItems: Send + Sync {
    /// The agent's items; `Ok(None)` when it has no file yet. A file that
    /// cannot be read falls back to its `.bak`, logged.
    ///
    /// # Errors
    /// Neither the file nor its backup can be read, or the name is not a
    /// standing agent's.
    fn load(&self, name: &str) -> Result<Option<ItemStore>, String>;
    /// Replace the agent's file with `store`.
    ///
    /// # Errors
    /// The write failed, the name is not a standing agent's, or the file
    /// on disk is from a newer build.
    fn save(&self, name: &str, store: &ItemStore) -> Result<(), String>;
}
