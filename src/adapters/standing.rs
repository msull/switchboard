//! Standing agents' directories under `<data dir>/standing/`. Only the
//! instructions file is written, through the store's atomic path, and
//! only `handoff.md` is looked at (its modified time); the agent's
//! notes, ledger and hand-off are never read.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::adapters::store::JsonStore;
use crate::core::AgentKind;
use crate::core::standing::{
    INSTRUCTIONS_MARKER, STANDING_DIR, base_instructions, valid_standing_name,
};
use crate::ports::standing::{PreparedStanding, StandingFiles, StandingState};

/// The largest owner's text the instructions file takes.
const MAX_INSTRUCTIONS_BYTES: usize = 64 * 1024;

/// The file a standing agent rewrites when a piece of work ends.
const HANDOFF: &str = "handoff.md";

/// The standing agents under one data directory.
#[derive(Debug, Clone)]
pub struct StandingDirs {
    root: PathBuf,
    /// How an agent types `switchboard-item`, taught in the base text
    /// when it is installed: its name, or its absolute path when agent
    /// sessions do not have it on their `PATH`.
    item_helper: Option<PathBuf>,
}

impl StandingDirs {
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            root: data_dir.into().join(STANDING_DIR),
            item_helper: None,
        }
    }

    /// The same directories, with the items helper taught in the base
    /// text.
    #[must_use]
    pub fn with_item_helper(mut self, helper: Option<PathBuf>) -> Self {
        self.item_helper = helper;
        self
    }

    fn base(&self, agent: AgentKind) -> String {
        base_instructions(agent, self.item_helper.as_deref())
    }

    /// Errs unless `dir` is a direct child of the root, named like a
    /// standing agent and not a symlink, so a record whose `cwd` was
    /// edited cannot aim a write elsewhere.
    fn checked(&self, dir: &Path) -> Result<(), String> {
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| valid_standing_name(n))
            .ok_or_else(|| format!("{} is not a standing agent's directory", dir.display()))?;
        if dir != self.root.join(name) {
            return Err(format!(
                "{} is not under {}",
                dir.display(),
                self.root.display()
            ));
        }
        refuse_symlink(&self.root)?;
        refuse_symlink(dir)
    }
}

/// An error when `path` is a symlink; a missing path is fine.
fn refuse_symlink(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{} is a symlink; refusing to use it",
            path.display()
        )),
        _ => Ok(()),
    }
}

fn hash_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The whole file: Switchboard's base, the marker, the owner's text.
fn compose(base: String, text: &str) -> String {
    let mut file = base;
    file.push('\n');
    file.push_str(INSTRUCTIONS_MARKER);
    file.push_str("\n\n");
    file.push_str(text.trim_end());
    file.push('\n');
    file
}

/// Write `text` as the owner's part of `dir`'s instructions file.
fn write_file(dir: &Path, agent: AgentKind, base: String, text: &str) -> Result<String, String> {
    if text.len() > MAX_INSTRUCTIONS_BYTES {
        return Err(format!(
            "the text is over the {MAX_INSTRUCTIONS_BYTES} byte limit"
        ));
    }
    let path = dir.join(agent.instructions_file());
    refuse_symlink(&path)?;
    let bytes = compose(base, text).into_bytes();
    JsonStore::write_atomic(dir, &path, &bytes, true).map_err(|e| e.to_string())?;
    Ok(hash_hex(&bytes))
}

impl StandingFiles for StandingDirs {
    fn prepare(
        &self,
        name: &str,
        agent: AgentKind,
        instructions: Option<&str>,
    ) -> Result<PreparedStanding, String> {
        if !valid_standing_name(name) {
            return Err(format!("{name:?} is not a standing agent's name"));
        }
        let dir = self.root.join(name);
        self.checked(&dir)?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(agent.instructions_file());
        refuse_symlink(&path)?;
        let hash = match (instructions, std::fs::read(&path)) {
            (Some(text), _) => write_file(&dir, agent, self.base(agent), text)?,
            (None, Ok(bytes)) => hash_hex(&bytes),
            (None, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                write_file(&dir, agent, self.base(agent), "")?
            }
            (None, Err(e)) => return Err(format!("{}: {e}", path.display())),
        };
        Ok(PreparedStanding {
            dir,
            root: self.root.clone(),
            hash,
        })
    }

    fn inspect(&self, dir: &Path, agent: AgentKind) -> StandingState {
        let path = dir.join(agent.instructions_file());
        let hash = std::fs::symlink_metadata(&path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|_| std::fs::read(&path).ok())
            .as_deref()
            .map(hash_hex);
        let handoff_at = std::fs::metadata(dir.join(HANDOFF))
            .ok()
            .and_then(|m| m.modified().ok());
        StandingState { hash, handoff_at }
    }

    fn read_instructions(&self, dir: &Path, agent: AgentKind) -> Result<Option<String>, String> {
        let path = dir.join(agent.instructions_file());
        refuse_symlink(&path)?;
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Ok(Some(match text.split_once(INSTRUCTIONS_MARKER) {
            Some((_, owner)) => owner.trim().to_owned(),
            None => text,
        }))
    }

    fn write_instructions(
        &self,
        dir: &Path,
        agent: AgentKind,
        text: &str,
    ) -> Result<String, String> {
        self.checked(dir)?;
        if !dir.is_dir() {
            return Err(format!("{} does not exist", dir.display()));
        }
        write_file(dir, agent, self.base(agent), text)
    }

    fn refresh_base(&self, dir: &Path, agent: AgentKind) -> Result<Option<String>, String> {
        self.checked(dir)?;
        let path = dir.join(agent.instructions_file());
        refuse_symlink(&path)?;
        let old = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let marker = INSTRUCTIONS_MARKER.as_bytes();
        let Some(at) = old.windows(marker.len()).position(|w| w == marker) else {
            return Ok(None);
        };
        // Only the base is replaced: the owner's bytes are carried over
        // as they are, not run through `compose`, which trims, and the
        // size limit is for text the owner sends, not text already here.
        let mut bytes = self.base(agent).into_bytes();
        bytes.push(b'\n');
        bytes.extend_from_slice(&old[at..]);
        if bytes != old {
            JsonStore::write_atomic(dir, &path, &bytes, true).map_err(|e| e.to_string())?;
        }
        Ok(Some(hash_hex(&bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_hash_to_their_known_sha256() {
        // Pinned: a change here would mark every standing agent stale.
        assert_eq!(
            hash_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    fn dirs() -> (tempfile::TempDir, StandingDirs) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = StandingDirs::new(tmp.path());
        (tmp, dirs)
    }

    #[test]
    fn prepare_makes_the_directory_and_the_kinds_file() {
        let (_tmp, dirs) = dirs();
        let p = dirs
            .prepare("ops", AgentKind::ClaudeCode, Some("Watch the builds."))
            .expect("prepared");
        assert_eq!(p.dir, dirs.root.join("ops"));
        assert_eq!(p.root, dirs.root);
        let text = std::fs::read_to_string(p.dir.join("CLAUDE.md")).expect("file");
        assert!(text.contains(INSTRUCTIONS_MARKER));
        assert!(text.ends_with("Watch the builds.\n"));
        assert_eq!(p.hash, hash_hex(text.as_bytes()));
        let codex = dirs
            .prepare("rev", AgentKind::Codex, None)
            .expect("prepared");
        assert!(codex.dir.join("AGENTS.md").is_file());
        assert!(!codex.dir.join("CLAUDE.md").exists());
    }

    #[test]
    fn prepare_keeps_an_existing_file_without_text() {
        let (_tmp, dirs) = dirs();
        let first = dirs
            .prepare("ops", AgentKind::ClaudeCode, Some("Mine."))
            .expect("first");
        let again = dirs
            .prepare("ops", AgentKind::ClaudeCode, None)
            .expect("again");
        assert_eq!(first.hash, again.hash);
        assert_eq!(
            dirs.read_instructions(&again.dir, AgentKind::ClaudeCode)
                .expect("read"),
            Some("Mine.".to_owned())
        );
    }

    #[test]
    fn prepare_refuses_a_name_that_escapes_and_a_symlink() {
        let (tmp, dirs) = dirs();
        for name in ["../out", "a/b", "", ".hidden", "/abs"] {
            assert!(
                dirs.prepare(name, AgentKind::ClaudeCode, None).is_err(),
                "{name:?}"
            );
        }
        std::fs::create_dir_all(&dirs.root).expect("root");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, dirs.root.join("linked")).expect("symlink");
        assert!(dirs.prepare("linked", AgentKind::ClaudeCode, None).is_err());
        assert!(!elsewhere.join("CLAUDE.md").exists());
        let real = dirs
            .prepare("real", AgentKind::ClaudeCode, None)
            .expect("real");
        std::fs::remove_file(real.dir.join("CLAUDE.md")).expect("rm");
        std::os::unix::fs::symlink(elsewhere.join("x"), real.dir.join("CLAUDE.md"))
            .expect("file symlink");
        assert!(
            dirs.prepare("real", AgentKind::ClaudeCode, Some("x"))
                .is_err()
        );
    }

    #[test]
    fn write_instructions_refuses_a_directory_outside_the_root() {
        let (tmp, dirs) = dirs();
        let outside = tmp.path().join("ops");
        std::fs::create_dir_all(&outside).expect("outside");
        assert!(
            dirs.write_instructions(&outside, AgentKind::ClaudeCode, "x")
                .is_err()
        );
        assert!(!outside.join("CLAUDE.md").exists());
        let nested = dirs.root.join("ops").join("deeper");
        assert!(
            dirs.write_instructions(&nested, AgentKind::ClaudeCode, "x")
                .is_err()
        );
    }

    #[test]
    fn write_instructions_replaces_atomically_and_keeps_a_backup() {
        let (_tmp, dirs) = dirs();
        let p = dirs
            .prepare("ops", AgentKind::ClaudeCode, Some("Old."))
            .expect("prepared");
        let hash = dirs
            .write_instructions(&p.dir, AgentKind::ClaudeCode, "New.")
            .expect("written");
        assert_ne!(hash, p.hash);
        let file = p.dir.join("CLAUDE.md");
        assert!(
            std::fs::read_to_string(&file)
                .expect("file")
                .ends_with("New.\n")
        );
        let backup = std::fs::read_to_string(p.dir.join("CLAUDE.md.bak")).expect("bak");
        assert!(backup.ends_with("Old.\n"));
        assert_eq!(dirs.inspect(&p.dir, AgentKind::ClaudeCode).hash, Some(hash));
        assert!(
            dirs.write_instructions(&p.dir, AgentKind::ClaudeCode, &"x".repeat(65 * 1024))
                .is_err()
        );
    }

    #[test]
    fn inspect_sees_the_handoff_time() {
        let (_tmp, dirs) = dirs();
        let p = dirs
            .prepare("ops", AgentKind::ClaudeCode, None)
            .expect("prepared");
        assert_eq!(dirs.inspect(&p.dir, AgentKind::ClaudeCode).handoff_at, None);
        std::fs::write(p.dir.join(HANDOFF), "done").expect("handoff");
        assert!(
            dirs.inspect(&p.dir, AgentKind::ClaudeCode)
                .handoff_at
                .is_some()
        );
    }

    #[test]
    fn refresh_base_rewrites_only_the_base() {
        let (_tmp, dirs) = dirs();
        let p = dirs
            .prepare("ops", AgentKind::ClaudeCode, None)
            .expect("prepared");
        let file = p.dir.join("CLAUDE.md");
        // An older base, and the owner's text with trailing space a
        // compose would trim.
        let owner = format!("{INSTRUCTIONS_MARKER}\n\nMine.  \n\n\n");
        let old = format!("# Old base\n\n{owner}");
        std::fs::write(&file, &old).expect("old");
        let hash = dirs
            .refresh_base(&p.dir, AgentKind::ClaudeCode)
            .expect("refreshed")
            .expect("hash");
        let now = std::fs::read_to_string(&file).expect("file");
        assert_eq!(
            now,
            format!(
                "{}\n{owner}",
                base_instructions(AgentKind::ClaudeCode, None)
            )
        );
        assert_eq!(hash, hash_hex(now.as_bytes()));
        assert_eq!(
            std::fs::read_to_string(p.dir.join("CLAUDE.md.bak")).expect("bak"),
            old
        );
        // Unchanged: no write, so the backup still holds the old file.
        let again = dirs
            .refresh_base(&p.dir, AgentKind::ClaudeCode)
            .expect("again");
        assert_eq!(again, Some(hash));
        assert_eq!(
            std::fs::read_to_string(p.dir.join("CLAUDE.md.bak")).expect("bak"),
            old
        );
    }

    #[test]
    fn refresh_base_leaves_a_missing_or_unmarked_file_alone() {
        let (tmp, dirs) = dirs();
        let p = dirs
            .prepare("ops", AgentKind::ClaudeCode, None)
            .expect("prepared");
        let file = p.dir.join("CLAUDE.md");
        std::fs::write(&file, "the owner's own file").expect("unmarked");
        assert_eq!(dirs.refresh_base(&p.dir, AgentKind::ClaudeCode), Ok(None));
        assert_eq!(
            std::fs::read_to_string(&file).expect("file"),
            "the owner's own file"
        );
        std::fs::remove_file(&file).expect("rm");
        assert_eq!(dirs.refresh_base(&p.dir, AgentKind::ClaudeCode), Ok(None));
        assert!(!file.exists());
        let outside = tmp.path().join("ops");
        std::fs::create_dir_all(&outside).expect("outside");
        assert!(dirs.refresh_base(&outside, AgentKind::ClaudeCode).is_err());
        let elsewhere = tmp.path().join("elsewhere.md");
        std::fs::write(&elsewhere, format!("x\n{INSTRUCTIONS_MARKER}\n")).expect("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, &file).expect("symlink");
        assert!(dirs.refresh_base(&p.dir, AgentKind::ClaudeCode).is_err());
        assert_eq!(
            std::fs::read_to_string(&elsewhere).expect("elsewhere"),
            format!("x\n{INSTRUCTIONS_MARKER}\n")
        );
    }

    #[test]
    fn the_base_text_teaches_the_items_helper_as_a_plain_command_when_it_is_installed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let helper = PathBuf::from("/Applications/Switchboard.app/Contents/MacOS/switchboard-item");
        let dirs = StandingDirs::new(tmp.path()).with_item_helper(Some(helper.clone()));
        let prepared = dirs
            .prepare("ops", AgentKind::ClaudeCode, Some("mine"))
            .expect("prepare");
        let text = std::fs::read_to_string(prepared.dir.join("CLAUDE.md")).expect("file");
        let base = &text[..text.find(INSTRUCTIONS_MARKER).expect("marker")];
        assert!(
            base.contains(&format!("{} open", helper.display())),
            "{base}"
        );
        assert!(base.contains("no cd, pipe, && or ;"), "{base}");
        assert!(base.contains("already recorded"), "{base}");
        assert!(base.contains("choosing options"), "{base}");
        assert!(base.contains("as one message"), "{base}");
        assert!(base.contains("\"d5 file, d6 no, d7 file\""), "{base}");
        assert!(base.contains("no spaces or commas"), "{base}");
        assert!(base.contains("d98 done"), "{base}");
        for verb in ["show", "amend", "export"] {
            assert!(
                base.contains(&format!("{} {verb} ", helper.display())),
                "{verb}: {base}"
            );
        }
        assert!(base.contains("--detail-file <path>"), "{base}");
        assert!(base.contains("do not put line breaks in --body"), "{base}");
        let codex = base_instructions(AgentKind::Codex, Some(&helper));
        assert!(!codex.contains("choosing options"));
        // The line of several is taught to every agent: the owner can type it.
        assert!(codex.contains("d5 file, d6 no, d7 file"));
        // On the agent's `PATH`, it is taught by name alone.
        let named = base_instructions(AgentKind::ClaudeCode, Some(Path::new("switchboard-item")));
        assert!(named.contains("- switchboard-item open "), "{named}");
        assert!(!named.contains("/switchboard-item"), "{named}");
        // No helper beside the app: no paragraph, and no path that is not there.
        assert!(!base_instructions(AgentKind::ClaudeCode, None).contains("switchboard-item"));
    }

    #[test]
    fn the_base_text_teaches_the_silent_reply_to_claude_code_only() {
        use crate::core::standing::SILENT_REPLY;
        assert!(base_instructions(AgentKind::ClaudeCode, None).contains(SILENT_REPLY));
        assert!(!base_instructions(AgentKind::Codex, None).contains(SILENT_REPLY));
    }
}
