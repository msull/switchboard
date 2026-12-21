//! The offer files under `<data dir>/owed/`: 0600 in a 0700 directory,
//! written through the store's atomic path. The other half, the claim by
//! rename, is `src/bin/switchboard-hook.rs`.

use std::path::{Path, PathBuf};

use crate::adapters::store::JsonStore;
use crate::core::RecordId;
use crate::ports::owed::{OwedOffer, OwedOffers};

/// The data directory's folder of offers; the hook binary spells it out.
pub const OWED_DIR: &str = "owed";

/// The offer files under one data directory.
#[derive(Debug, Clone)]
pub struct OwedFiles {
    root: PathBuf,
}

impl OwedFiles {
    /// The offers kept under `data_dir`.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            root: data_dir.into().join(OWED_DIR),
        }
    }

    fn unclaimed(&self, id: RecordId) -> PathBuf {
        self.root.join(id.0.to_string())
    }

    fn claim(&self, id: RecordId) -> PathBuf {
        self.root.join(format!("{}.taken", id.0))
    }

    /// Whether a claim stands; one that cannot be looked for counts.
    fn claimed(&self, id: RecordId) -> bool {
        self.claim(id).try_exists().unwrap_or(true)
    }
}

/// Whether nothing is at `path` any more.
fn removed(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            log::warn!("owed offer not removed: {}: {e}", path.display());
            false
        }
    }
}

impl OwedOffers for OwedFiles {
    fn offer(&self, id: RecordId, offer: Option<&OwedOffer>) {
        let path = self.unclaimed(id);
        // Removed before the claim is looked for: with no file there is
        // nothing left to claim between that look and the write.
        if !removed(&path) || self.claimed(id) {
            return;
        }
        let Some(offer) = offer else {
            return;
        };
        let bytes = format!("{}\n{}\n", offer.receipt, offer.text);
        if let Err(e) = JsonStore::write_atomic(&self.root, &path, bytes.as_bytes(), false) {
            log::warn!("owed offer not written: {e}");
        }
    }

    fn take_back(&self, id: RecordId) -> bool {
        !removed(&self.unclaimed(id)) || self.claimed(id)
    }

    fn drop_claim(&self, id: RecordId) {
        removed(&self.claim(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> OwedOffer {
        OwedOffer {
            receipt: "ticket:D1:5".into(),
            text: "a line".into(),
        }
    }

    #[test]
    fn an_offer_is_private_and_two_lines_and_is_withdrawn() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let files = OwedFiles::new(dir.path());
        let id = RecordId::new();
        files.offer(id, None);
        assert!(!dir.path().join("owed").exists(), "nothing to write");
        files.offer(id, Some(&offer()));
        let path = files.unclaimed(id);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "ticket:D1:5\na line\n"
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir.path().join("owed")), 0o700);
        assert_eq!(std::fs::read_dir(&files.root).unwrap().count(), 1);
        files.offer(id, None);
        assert!(!path.exists());
    }

    #[test]
    fn nothing_is_offered_over_a_claim_and_take_back_tells_it() {
        let dir = tempfile::tempdir().unwrap();
        let files = OwedFiles::new(dir.path());
        let id = RecordId::new();
        files.offer(id, Some(&offer()));
        assert!(!files.take_back(id), "unclaimed: safe to type");
        assert!(!files.unclaimed(id).exists());

        files.offer(id, Some(&offer()));
        std::fs::rename(files.unclaimed(id), files.claim(id)).unwrap();
        files.offer(id, Some(&offer()));
        assert!(!files.unclaimed(id).exists(), "no second offer");
        assert!(files.take_back(id));
        files.drop_claim(id);
        assert!(!files.take_back(id));
        files.offer(id, Some(&offer()));
        assert!(files.unclaimed(id).exists());
    }

    #[test]
    fn an_offer_that_cannot_be_removed_is_not_safe_to_type() {
        let dir = tempfile::tempdir().unwrap();
        let files = OwedFiles::new(dir.path());
        let id = RecordId::new();
        // A directory in its place: `remove_file` fails on it.
        std::fs::create_dir_all(files.unclaimed(id)).unwrap();
        assert!(files.take_back(id));
    }
}
