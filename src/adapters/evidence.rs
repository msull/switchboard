//! A ticket's pictures off the disk: a regular file, opened without
//! following a link, up to a cap, with the pixel size its header says.
//! The side pane fetches pictures with no click, so a file swapped for a
//! link after the runner listed it must not be followed.

use std::fs::OpenOptions;
use std::io::{Cursor, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};

use crate::ports::evidence::{
    EvidenceRead, EvidenceReader, EvidenceRequest, FileBody, LARGE_IMAGE_CAP, Picture,
};

/// Why a file was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// Missing, unreadable, or not a regular file (a link, a pipe).
    Gone,
    /// Over the cap.
    TooLarge,
}

/// The bytes of the regular file at `path`, at most `cap` of them. The
/// type and the size are asked of the opened file, not of the path, so
/// neither can change between the check and the read; the read itself is
/// bounded because a file can still grow under it.
///
/// # Errors
/// See [`Refused`].
pub fn read_regular(path: &Path, cap: u64) -> Result<Vec<u8>, Refused> {
    use rustix::fs::OFlags;
    // `NONBLOCK`: opening a pipe nobody writes to would wait for good.
    let flags = (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|_| Refused::Gone)?;
    let meta = file.metadata().map_err(|_| Refused::Gone)?;
    if !meta.is_file() {
        return Err(Refused::Gone);
    }
    if meta.len() > cap {
        return Err(Refused::TooLarge);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Refused::Gone)?;
    if bytes.len() as u64 > cap {
        return Err(Refused::TooLarge);
    }
    Ok(bytes)
}

/// The bytes as a picture, its size read from the header alone: nothing
/// is decoded here.
///
/// # Errors
/// The bytes are no picture this build reads.
pub fn picture(bytes: Vec<u8>) -> Result<Picture, String> {
    let (width, height) = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())
        .and_then(|r| r.into_dimensions().map_err(|e| e.to_string()))
        .map_err(|e| format!("not a picture this app reads ({e})"))?;
    Ok(Picture {
        bytes: bytes.into(),
        width,
        height,
    })
}

fn read(path: &Path) -> Result<FileBody, String> {
    let bytes = read_regular(path, LARGE_IMAGE_CAP).map_err(|e| match e {
        Refused::Gone => "the file is gone".to_owned(),
        Refused::TooLarge => format!(
            "over {} MB; open it from the ticket page",
            LARGE_IMAGE_CAP / 1024 / 1024
        ),
    })?;
    picture(bytes).map(FileBody::Picture)
}

/// The real reader: one thread per read, which the core keeps to a few.
/// `wake` repaints the frame that drains them.
pub struct DiskEvidence {
    tx: Sender<EvidenceRead>,
    rx: Mutex<Receiver<EvidenceRead>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl DiskEvidence {
    #[must_use]
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx: Mutex::new(rx),
            wake,
        }
    }
}

impl EvidenceReader for DiskEvidence {
    fn read(&self, request: EvidenceRequest) {
        let (tx, wake) = (self.tx.clone(), Arc::clone(&self.wake));
        std::thread::spawn(move || {
            // A panic still answers, or the core would count this read as
            // under way for good.
            let result = std::panic::catch_unwind(|| read(&request.path))
                .unwrap_or_else(|_| Err("the read panicked".to_owned()));
            let _ = tx.send(EvidenceRead {
                ticket: request.ticket,
                key: request.key,
                result,
            });
            wake();
        });
    }

    fn poll(&self) -> Vec<EvidenceRead> {
        self.rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A PNG of one colour, `width` by `height`.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image::RgbImage::new(width, height)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn a_picture_is_read_with_its_size_and_other_bytes_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, png(30, 12)).unwrap();
        let reader = DiskEvidence::new(Arc::new(|| {}));
        reader.read(EvidenceRequest {
            ticket: "t1".into(),
            key: "k".into(),
            path: shot,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let answer = loop {
            if let Some(answer) = reader.poll().pop() {
                break answer;
            }
            assert!(Instant::now() < deadline, "no answer");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!((answer.ticket.as_str(), answer.key.as_str()), ("t1", "k"));
        let Ok(FileBody::Picture(p)) = answer.result else {
            panic!("{answer:?}")
        };
        assert_eq!((p.width, p.height), (30, 12));
        assert!(
            picture(b"not a picture".to_vec())
                .unwrap_err()
                .starts_with("not a picture")
        );
    }

    #[test]
    fn a_link_a_pipe_and_a_file_over_the_cap_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.png");
        std::fs::write(&real, [7u8; 11]).unwrap();
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(read_regular(&real, 11).unwrap().len(), 11);
        assert_eq!(read_regular(&real, 10), Err(Refused::TooLarge));
        assert_eq!(read_regular(&link, 100), Err(Refused::Gone));
        assert_eq!(read_regular(dir.path(), 100), Err(Refused::Gone));
        assert_eq!(
            read_regular(&dir.path().join("missing"), 100),
            Err(Refused::Gone)
        );
    }
}
