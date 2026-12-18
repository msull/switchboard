//! Display-only OSC 7501 indications from the existing raw pane logs.
//! Any program can print these. Never turn them into hook events.

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::core::{CodexStatus as State, RecordId};
use crate::ports::host::{HostId, HostList, PipeStart};

const MAX_READ: u64 = 256 * 1024;

#[derive(Default)]
pub(crate) struct Tracker(HashMap<RecordId, Cursor>);

impl Tracker {
    pub(crate) fn observe(
        &mut self,
        logs: Vec<(RecordId, PathBuf)>,
        list: &HostList,
    ) -> HashMap<RecordId, State> {
        let mut previous = std::mem::take(&mut self.0);
        let mut states = HashMap::new();
        for (id, path) in logs {
            let Some(&start) = list.pipes.get(&HostId(id.host_name())) else {
                continue;
            };
            let mut cursor = previous
                .remove(&id)
                .filter(|c| c.start == start)
                .unwrap_or_else(|| Cursor::new(start));
            if cursor.read(&path).is_ok() {
                if let Some(state) = cursor.decoder.state() {
                    states.insert(id, state);
                }
                self.0.insert(id, cursor);
            }
        }
        states
    }
}

struct Cursor {
    start: PipeStart,
    offset: u64,
    decoder: Decoder,
}

impl Cursor {
    fn new(start: PipeStart) -> Self {
        Self {
            start,
            offset: start.offset,
            decoder: Decoder::default(),
        }
    }

    fn read(&mut self, path: &Path) -> std::io::Result<()> {
        use rustix::fs::{Mode, OFlags, open};
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut file = std::fs::File::from(fd);
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.dev() != self.start.device
            || meta.ino() != self.start.inode
            || meta.len() < self.offset
        {
            return Err(std::io::Error::other("scrollback changed"));
        }
        if meta.len() == self.offset {
            return Ok(());
        }
        // On reattach or a flood, never replay an unbounded history.
        // A skipped clear must not leave the old question on the card.
        if meta.len() - self.offset > MAX_READ {
            self.offset = meta.len() - MAX_READ;
            self.decoder = Decoder::default();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = [0; 8192];
        while self.offset < meta.len() {
            let n = usize::try_from(meta.len() - self.offset)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            file.read_exact(&mut bytes[..n])?;
            for &byte in &bytes[..n] {
                self.decoder.push(byte);
            }
            self.offset += n as u64;
        }
        Ok(())
    }
}

const PREFIX: &[u8] = b"\x1b]7501;";
const LIMIT: usize = 128;

#[derive(Default)]
struct Decoder {
    // At most one incomplete record. Ignore ordinary terminal text.
    frame: Vec<u8>,
    root: Option<State>,
    hooks: bool,
    trust: bool,
    update: bool,
}

impl Decoder {
    fn state(&self) -> Option<State> {
        if self.hooks || self.trust {
            Some(State::Permission)
        } else if self.update {
            Some(State::Question)
        } else {
            self.root
        }
    }

    fn push(&mut self, byte: u8) {
        // ESC followed by backslash terminates a frame, including across reads.
        if self.frame.len() > PREFIX.len() && self.frame.last() == Some(&0x1b) {
            if byte == b'\\' {
                self.frame.pop();
                self.accept();
                return;
            }
            self.frame.truncate(1);
        }
        if byte == 0x1b && self.frame.len() >= PREFIX.len() {
            self.frame.push(byte);
        } else if byte == 0x1b {
            self.frame.clear();
            self.frame.push(byte);
        } else if self.frame.len() < PREFIX.len() {
            if byte == PREFIX[self.frame.len()] {
                self.frame.push(byte);
            } else {
                self.frame.clear();
            }
        } else if byte == 7 {
            self.accept();
        } else if self.frame.len() < LIMIT && byte.is_ascii_graphic() {
            self.frame.push(byte);
        } else {
            self.frame.clear();
        }
    }

    fn accept(&mut self) {
        match &self.frame[PREFIX.len()..] {
            b"state=working:app=codex" => self.root = Some(State::Working),
            b"state=blocked:app=codex:kind=permission" => self.root = Some(State::Permission),
            b"state=blocked:app=codex:kind=question" => self.root = Some(State::Question),
            b"state=blocked:app=codex:kind=auth" => self.root = Some(State::Authentication),
            b"state=idle:app=codex" | b"state=done:app=codex" | b"state=error:app=codex" => {
                self.root = Some(State::Idle);
            }
            b"state=clear" => self.root = None,
            b"state=blocked:app=codex:kind=permission:id=startup/hooks" => self.hooks = true,
            b"state=blocked:app=codex:kind=permission:id=startup/trust" => self.trust = true,
            b"state=blocked:app=codex:kind=question:id=startup/update" => self.update = true,
            b"state=clear:id=startup/trust" => self.trust = false,
            b"state=clear:id=startup/hooks" => self.hooks = false,
            b"state=clear:id=startup/update" => self.update = false,
            _ => {}
        }
        self.frame.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn accepts_only_complete_known_frames_and_clears_scopes_independently() {
        let mut decoder = Decoder::default();
        let mut feed = |text: &str| {
            for byte in text.bytes() {
                decoder.push(byte);
            }
            decoder.state()
        };
        assert_eq!(
            feed("Approve? state=blocked:app=codex:kind=permission\n"),
            None
        );
        assert_eq!(feed("\x1b]7501;state=working:app=other\x07"), None);
        assert_eq!(
            feed("\x1b]7501;state=blocked:app=codex:kind=other\x07"),
            None
        );
        assert_eq!(feed(&format!("\x1b]7501;{}\x07", "x".repeat(1000))), None);
        assert_eq!(
            feed("\x1b]7501;state=work\x1b]7501;state=working:app=codex\x1b"),
            None
        );
        assert_eq!(feed("\\"), Some(State::Working));
        assert_eq!(
            feed("\x1b]7501;state=blocked:app=codex:kind=permission:id=startup/hooks\x07"),
            Some(State::Permission)
        );
        assert_eq!(
            feed("\x1b]7501;state=clear:id=startup/trust\x07"),
            Some(State::Permission)
        );
        assert_eq!(
            feed("\x1b]7501;state=clear:id=startup/hooks\x07"),
            Some(State::Working)
        );
        assert_eq!(
            feed("\x1b]7501;state=blocked:app=codex:kind=auth\x07"),
            Some(State::Authentication)
        );
        assert_eq!(
            feed("\x1b]7501;state=error:app=codex\x07"),
            Some(State::Idle)
        );
        assert_eq!(feed("\x1b]7501;state=clear\x07"), None);
    }

    #[test]
    fn follows_only_the_live_pipe_across_polls_reattach_and_relaunch() {
        let id = RecordId::new();
        let host = HostId(id.host_name());
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_owned();
        let mut tracker = Tracker::default();
        let mut list = HostList::default();
        let read = |t: &mut Tracker, l: &HostList| {
            t.observe(vec![(id, path.clone())], l).get(&id).copied()
        };
        let meta = file.as_file().metadata().unwrap();
        let mut start = PipeStart {
            pid: 42,
            device: meta.dev(),
            inode: meta.ino(),
            offset: 0,
        };
        list.pipes.insert(host.clone(), start);
        file.write_all(b"\x1b]7501;state=blocked:app=codex:kind=question\x1b\\")
            .unwrap();
        assert_eq!(read(&mut tracker, &list), Some(State::Question));
        assert_eq!(read(&mut tracker, &list), Some(State::Question));
        assert_eq!(read(&mut Tracker::default(), &list), Some(State::Question));
        start.pid += 1;
        start.offset = file.as_file().metadata().unwrap().len();
        list.pipes.insert(host, start);
        assert_eq!(read(&mut tracker, &list), None);
        file.write_all(b"\x1b]7501;state=blocked:app=codex:kind=per")
            .unwrap();
        assert_eq!(read(&mut tracker, &list), None);
        file.write_all(b"mission\x1b\\").unwrap();
        assert_eq!(read(&mut tracker, &list), Some(State::Permission));
        file.write_all(&vec![0; usize::try_from(MAX_READ).unwrap() + 1])
            .unwrap();
        assert_eq!(read(&mut tracker, &list), None);
        file.write_all(b"\x1b]7501;state=done:app=codex\x07")
            .unwrap();
        assert_eq!(read(&mut tracker, &list), Some(State::Idle));
        assert_eq!(read(&mut tracker, &HostList::default()), None);
        assert_eq!(read(&mut tracker, &list), Some(State::Idle));
        file.as_file().set_len(0).unwrap();
        assert_eq!(read(&mut tracker, &list), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read(&mut tracker, &list), None);
        std::fs::write(
            &path,
            format!("{}\x1b]7501;state=working:app=codex\x07", "x".repeat(100)),
        )
        .unwrap();
        assert_eq!(read(&mut tracker, &list), None);
    }
}
