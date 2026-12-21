//! The offer files, `<data dir>/owed/<record id>`: what the hook helper
//! shows a standing agent at its next tool call. Each is a cache of the
//! agent's owed lines (`core::owed`), rebuilt from the record, and is
//! claimed by a rename to `<record id>.taken`, so a line reaches the
//! agent through the hook or through the pane and never through both.

use crate::core::RecordId;

/// What one offer file holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwedOffer {
    /// Which lines it hands over, ids only (`core::owed::receipt`); the
    /// helper logs it back once they were shown.
    pub receipt: String,
    /// What the agent is shown.
    pub text: String,
}

/// The offer files; a failure is logged by the adapter, since an owed
/// line is typed at the turn's end whatever becomes of its offer.
pub trait OwedOffers: Send + Sync {
    /// Replace `id`'s unclaimed offer with `offer`, or remove it. Writes
    /// nothing while a claim stands.
    fn offer(&self, id: RecordId, offer: Option<&OwedOffer>);
    /// Remove `id`'s unclaimed offer. True when a claim stands, and when
    /// the offer could not be removed, so a failure never reads as "safe
    /// to type".
    fn take_back(&self, id: RecordId) -> bool;
    /// Remove `id`'s claim.
    fn drop_claim(&self, id: RecordId);
}
