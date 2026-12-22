//! Standing agents' items files under `<data dir>/standing-items/`, one
//! per agent, named by its lower-case name. Written only through the
//! store's atomic path with a `.bak`; read falling back to the `.bak`.

use std::path::{Path, PathBuf};

use crate::adapters::store::JsonStore;
use crate::core::items::{ITEMS_DIR, ITEMS_SCHEMA_VERSION, ItemStore, agent_key};
use crate::core::standing::valid_standing_name;
use crate::ports::items::StandingItems;

/// The items files under one data directory.
#[derive(Debug, Clone)]
pub struct ItemFiles {
    root: PathBuf,
}

impl ItemFiles {
    /// The items files kept under `data_dir`.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            root: data_dir.into().join(ITEMS_DIR),
        }
    }

    /// The file for `name`: a direct child of the root, neither it nor
    /// the root a symlink, so a name cannot aim a write elsewhere.
    fn path(&self, name: &str) -> Result<PathBuf, String> {
        if !valid_standing_name(name) {
            return Err(format!("{name:?} is not a standing agent's name"));
        }
        refuse_symlink(&self.root)?;
        let path = self.root.join(format!("{}.json", agent_key(name)));
        refuse_symlink(&path)?;
        Ok(path)
    }
}

fn refuse_symlink(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{} is a symlink; refusing to use it",
            path.display()
        )),
        _ => Ok(()),
    }
}

fn backup(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".bak");
    PathBuf::from(name)
}

/// One file read: `Ok(None)` when it is missing.
fn read(path: &Path) -> Result<Option<ItemStore>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| format!("{}: {}", path.display(), super::json_error(&e)))
}

/// The version of the file on disk, if one can be read.
fn version_on_disk(path: &Path) -> Option<u64> {
    let bytes = std::fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value.get("schema_version")?.as_u64()
}

impl StandingItems for ItemFiles {
    fn load(&self, name: &str) -> Result<Option<ItemStore>, String> {
        let path = self.path(name)?;
        match read(&path) {
            Ok(Some(store)) => Ok(Some(store)),
            Ok(None) => {
                // A crash between the backup and the rename leaves only
                // the `.bak`.
                read(&backup(&path))
            }
            Err(detail) => match read(&backup(&path)) {
                Ok(Some(store)) => {
                    log::warn!("{detail}; read the backup instead");
                    Ok(Some(store))
                }
                Ok(None) => Err(detail),
                Err(backup_detail) => Err(format!("{detail}; the backup too: {backup_detail}")),
            },
        }
    }

    fn save(&self, name: &str, store: &ItemStore) -> Result<(), String> {
        let path = self.path(name)?;
        if version_on_disk(&path).is_some_and(|v| v > u64::from(ITEMS_SCHEMA_VERSION)) {
            return Err(format!(
                "{} is from a newer build; not writing over it",
                path.display()
            ));
        }
        let mut store = store.clone();
        store.schema_version = ITEMS_SCHEMA_VERSION;
        let bytes = serde_json::to_vec_pretty(&store).map_err(|e| format!("serialize: {e}"))?;
        JsonStore::write_atomic(&self.root, &path, &bytes, true).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::core::items::{Item, ItemState, apply};
    use switchboard_control::{ItemCall, ItemOptionView};

    fn one_item() -> ItemStore {
        let call = ItemCall::Open {
            parent: None,
            title: "Merge?".into(),
            body: String::new(),
            options: vec![ItemOptionView {
                word: "merge".into(),
                consequence: "it merges".into(),
                recommended: true,
            }],
            todo: false,
            links: vec![],
            detail: String::new(),
        };
        apply(
            &ItemStore::default(),
            call,
            UNIX_EPOCH + Duration::from_secs(5),
        )
        .unwrap()
        .0
    }

    #[test]
    fn a_store_round_trips_under_the_lower_case_name() {
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        assert_eq!(files.load("Ops").unwrap(), None);
        let store = one_item();
        files.save("Ops", &store).unwrap();
        assert!(dir.path().join("standing-items/ops.json").exists());
        assert_eq!(files.load("ops").unwrap(), Some(store));
    }

    #[test]
    fn a_detail_round_trips_at_the_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        let mut store = one_item();
        store.items[0].detail = "## Why\n\n\"quoted\" and long".into();
        store.items[0].detail_left_out = 7;
        files.save("ops", &store).unwrap();
        let read = files.load("ops").unwrap().unwrap();
        assert_eq!(read, store);
        assert_eq!(read.schema_version, ITEMS_SCHEMA_VERSION);
    }

    #[test]
    fn an_older_version_reads_and_a_newer_one_is_not_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        let root = dir.path().join("standing-items");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("ops.json"),
            r#"{"schema_version":0,"items":[{"key":"D1","state":"owner_todo","title":"t","opened_at":{"secs_since_epoch":1,"nanos_since_epoch":0}}]}"#,
        )
        .unwrap();
        let read = files.load("ops").unwrap().unwrap();
        assert_eq!(read.next, 1);
        let item: &Item = &read.items[0];
        assert_eq!(item.state, ItemState::OwnerTodo);
        assert_eq!(item.next_child, 1);
        assert_eq!(item.seen_history, 0);

        std::fs::write(root.join("ops.json"), r#"{"schema_version":99}"#).unwrap();
        let err = files.save("ops", &ItemStore::default()).unwrap_err();
        assert!(err.contains("newer build"), "{err}");
        assert_eq!(
            std::fs::read_to_string(root.join("ops.json")).unwrap(),
            r#"{"schema_version":99}"#
        );
    }

    #[test]
    fn a_version_1_wait_reads_with_no_ticket_and_a_ticket_wait_round_trips() {
        use crate::core::items::{Fired, TicketWait, TicketWhat};
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        let root = dir.path().join("standing-items");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("ops.json"),
            r#"{"schema_version":1,"next":2,"items":[{"key":"D1","state":"waiting","title":"t","waits_on":{"event":"CI","next":"deploy"},"opened_at":{"secs_since_epoch":1,"nanos_since_epoch":0}}]}"#,
        )
        .unwrap();
        let mut read = files.load("ops").unwrap().unwrap();
        let wait = read.items[0].waits_on.as_mut().unwrap();
        assert_eq!(wait.event.as_deref(), Some("CI"));
        assert_eq!(wait.ticket, None);
        wait.ticket = Some(TicketWait {
            ticket: "8a0dd2c1".into(),
            host: None,
            what: TicketWhat::Stage,
            stage: 2,
            told: vec!["d1".into()],
            fired: Some(Fired {
                at: UNIX_EPOCH + Duration::from_secs(9),
                mark: "parked".into(),
                line: "a line".into(),
                sent: None,
            }),
        });
        files.save("ops", &read).unwrap();
        let back = files.load("ops").unwrap().unwrap();
        assert_eq!(back.schema_version, ITEMS_SCHEMA_VERSION);
        assert_eq!(
            back,
            ItemStore {
                schema_version: ITEMS_SCHEMA_VERSION,
                ..read
            }
        );
    }

    #[test]
    fn a_version_4_file_reads_with_no_subscriptions_and_they_round_trip() {
        use crate::core::items::{DecisionNotice, DecisionsFilter, Subscription, ToldDecision};
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        let root = dir.path().join("standing-items");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("ops.json"),
            r#"{"schema_version":4,"next":2,"items":[]}"#,
        )
        .unwrap();
        let mut read = files.load("ops").unwrap().unwrap();
        assert!(read.subscriptions.is_empty() && read.notices.is_empty() && read.told.is_empty());
        read.subscriptions.push(Subscription {
            project: "Orchard".into(),
            host: Some("studio-id".into()),
            decisions: DecisionsFilter::All,
        });
        read.notices.push(DecisionNotice {
            host: None,
            project: "Orchard".into(),
            ticket: "8a0dd2c1".into(),
            decision: "d3".into(),
            asks: "Approve the plan?".into(),
            at: UNIX_EPOCH + Duration::from_millis(1_234),
            line: "a line".into(),
            sent: Some(UNIX_EPOCH + Duration::from_secs(9)),
            over: true,
        });
        read.told.push(ToldDecision {
            host: None,
            ticket: "8a0dd2c1".into(),
            decision: "d2".into(),
        });
        files.save("ops", &read).unwrap();
        read.schema_version = ITEMS_SCHEMA_VERSION;
        assert_eq!(files.load("ops").unwrap(), Some(read));
        // As written by hand, a subscription is to the owner's.
        let bare: Subscription = serde_json::from_str(r#"{"project":"Orchard"}"#).unwrap();
        assert_eq!(bare.decisions, DecisionsFilter::Owner);
    }

    #[test]
    fn a_version_5_file_reads_unchanged_and_a_due_fire_round_trips() {
        use crate::core::items::Fired;
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        let root = dir.path().join("standing-items");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("ops.json"),
            r#"{"schema_version":5,"next":2,"items":[{"key":"D1","state":"waiting","title":"t","waits_on":{"due":{"secs_since_epoch":5,"nanos_since_epoch":0},"next":"renew"},"opened_at":{"secs_since_epoch":1,"nanos_since_epoch":0}}]}"#,
        )
        .unwrap();
        let mut read = files.load("ops").unwrap().unwrap();
        assert_eq!(read.schema_version, 5, "the core judges the due times");
        let wait = read.items[0].waits_on.as_mut().unwrap();
        assert_eq!((&wait.due_fired, wait.due_off), (&None, false));
        wait.due_fired = Some(Fired {
            at: UNIX_EPOCH + Duration::from_secs(9),
            mark: "due".into(),
            line: "a line".into(),
            sent: Some(UNIX_EPOCH + Duration::from_secs(10)),
        });
        wait.due_off = true;
        files.save("ops", &read).unwrap();
        read.schema_version = ITEMS_SCHEMA_VERSION;
        assert_eq!(files.load("ops").unwrap(), Some(read));
    }

    #[test]
    fn an_unreadable_file_falls_back_to_its_backup() {
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        let store = one_item();
        files.save("ops", &store).unwrap();
        // The second save turns the first file into the `.bak`.
        files.save("ops", &store).unwrap();
        let root = dir.path().join("standing-items");
        std::fs::write(root.join("ops.json"), "{ not json").unwrap();
        assert_eq!(files.load("ops").unwrap(), Some(store));
        std::fs::write(root.join("ops.json.bak"), "{ not json").unwrap();
        assert!(files.load("ops").is_err());
    }

    #[test]
    fn a_wrong_typed_string_is_not_quoted_in_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ops.json");
        std::fs::write(&path, r#"{"schema_version": "private words"}"#).unwrap();
        let err = read(&path).unwrap_err();
        assert!(!err.contains("private"), "{err}");
        assert!(err.contains("a data error at line 1"), "{err}");
    }

    #[test]
    fn a_name_that_is_not_one_component_or_a_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        for name in ["../x", "a/b", ".hidden", ""] {
            assert!(files.load(name).is_err(), "{name}");
            assert!(files.save(name, &ItemStore::default()).is_err(), "{name}");
        }
        let root = dir.path().join("standing-items");
        std::fs::create_dir_all(&root).unwrap();
        let elsewhere = dir.path().join("elsewhere.json");
        std::fs::write(&elsewhere, "{}").unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("ops.json")).unwrap();
        assert!(files.save("ops", &ItemStore::default()).is_err());
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "{}");
    }
}
