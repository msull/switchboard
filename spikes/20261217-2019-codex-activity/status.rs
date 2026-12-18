//! Standalone probe. Feed the byte stream before Switchboard strips escapes.
//! Never use terminal output to authorize an action.

use std::io::{self, Read};

const PREFIX: &[u8] = b"\x1b]7501;";
const LIMIT: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Working,
    Permission,
    Question,
    Authentication,
    Idle,
}

#[derive(Default)]
struct Decoder {
    // At most one incomplete record. Ignore ordinary terminal text.
    frame: Vec<u8>,
    root: Option<State>,
    dialog: Option<State>,
}

impl Decoder {
    fn state(&self) -> Option<State> {
        self.dialog.or(self.root)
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
            b"state=blocked:app=codex:kind=permission:id=startup/hooks"
            | b"state=blocked:app=codex:kind=permission:id=startup/trust" => {
                self.dialog = Some(State::Permission);
            }
            b"state=blocked:app=codex:kind=question:id=startup/update" => {
                self.dialog = Some(State::Question);
            }
            b"state=clear:id=startup/trust"
            | b"state=clear:id=startup/hooks"
            | b"state=clear:id=startup/update" => self.dialog = None,
            _ => {}
        }
        self.frame.clear();
    }
}

fn main() -> io::Result<()> {
    let mut decoder = Decoder::default();
    let mut bytes = [0; 4096];
    let mut stdin = io::stdin().lock();
    loop {
        let n = stdin.read(&mut bytes)?;
        if n == 0 {
            return Ok(());
        }
        for &b in &bytes[..n] {
            let old = decoder.state();
            decoder.push(b);
            if decoder.state() != old {
                println!("{:?}", decoder.state());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn feed(d: &mut Decoder, bytes: &[u8]) {
        for &b in bytes {
            d.push(b);
        }
    }

    #[test]
    fn split_terminator_and_scoped_clear() {
        let mut d = Decoder::default();
        feed(&mut d, b"\xff\x1b]7501;state=working:app=codex\x1b");
        assert_eq!(d.state(), None);
        feed(&mut d, b"\\");
        assert_eq!(d.state(), Some(State::Working));
        feed(
            &mut d,
            b"\x1b]7501;state=blocked:app=codex:kind=permission:id=startup/hooks\x07",
        );
        assert_eq!(d.state(), Some(State::Permission));
        feed(&mut d, b"\x1b]7501;state=clear:id=startup/hooks\x1b\\");
        assert_eq!(d.state(), Some(State::Working));
        feed(&mut d, b"\x1b]7501;state=clear\x1b\\");
        assert_eq!(d.state(), None);
    }

    #[test]
    fn no_inference_from_prose_invalid_or_incomplete_sequences() {
        let mut d = Decoder::default();
        feed(
            &mut d,
            b"Working? Approve? state=blocked:app=codex:kind=permission\x07",
        );
        feed(&mut d, b"\x1b]7501;state=working:app=another\x1b\\");
        feed(
            &mut d,
            b"\x1b]7501;state=blocked:app=codex:kind=unknown\x1b\\",
        );
        feed(&mut d, b"\x1b]7501;state=working:app=codex");
        assert_eq!(d.state(), None);
        feed(
            &mut d,
            b"\x1b]7501;state=blocked:app=codex:kind=question\x1b\\",
        );
        feed(&mut d, &[b'.'; 200_000]);
        assert_eq!(d.state(), Some(State::Question));
        feed(&mut d, b"\x1b]7501;state=done:app=codex\x1b\\");
        assert_eq!(d.state(), Some(State::Idle));
    }
}
