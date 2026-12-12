//! Dev aid: the `screenshot <file>` script line. The app asks egui for
//! its own rendered frame of the main window and writes it as a PNG, so
//! no screen, Screen Recording grant or second process is needed, and a
//! locked screen still gives a real picture
//! (`spikes/20261212-1453-screenshot-locked`).
//!
//! The request waits until `SETTLE` after the window first draws: one
//! sent inside the launch hold (`ui::popout`) captures a window that has
//! not reached its size yet and still reports success.
//!
//! eframe paints nothing for a minimized or covered window unless asked,
//! and a capture is delivered only by a paint that follows the one that
//! took it, so `pass` asks on every call while a picture is pending. It
//! runs from `App::logic`, never `ui`, which such a window may not run.
//! `Pending::step` is pure: times are passed in, as in `cadence`.

use std::ffi::OsStr;
use std::io::{Cursor, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// How long after the first pass that follows a drawn frame the request
/// is sent: past the launch hold, at the delay the spike measured right.
pub const SETTLE: Duration = Duration::from_secs(3);
/// How long after the first pass the line gives up, asked or not. The
/// reply took about a second at most in the spike.
pub const DEADLINE: Duration = Duration::from_secs(10);
/// How often `logic` comes back while a screenshot is pending.
const RECHECK: Duration = Duration::from_millis(100);

/// The folder names a picture is never written under, compared without
/// case (`CLAUDE.md`, hard rules: nothing writes into a project's own).
const FORBIDDEN: &[&str] = &[".claude", ".switchboard"];

/// A screenshot a script line asked for and not yet written.
#[derive(Debug)]
pub struct Pending {
    /// Where the PNG goes: absolute, checked by `check_path`.
    pub path: PathBuf,
    /// The first `logic` pass that saw this request.
    pub started: Option<Instant>,
    /// The first pass that followed a drawn frame.
    pub drawn_since: Option<Instant>,
    /// The reply channel, once the request has been sent. Dropping it
    /// makes a late reply's send fail, so a frame after giving up writes
    /// nothing.
    pub reply: Option<mpsc::Receiver<Arc<egui::ColorImage>>>,
}

/// What one `logic` pass does with a pending screenshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Come back later.
    Wait,
    /// Send the request now.
    Request,
    /// The deadline passed: report and drop the request.
    GiveUp,
}

impl Pending {
    /// A request for a picture at `path`, not yet seen by a pass.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            started: None,
            drawn_since: None,
            reply: None,
        }
    }

    /// The pass at `now`; `drawn` is whether a `ui` pass ran since the
    /// previous one. Returns `Request` at most once while the request is
    /// unsent: the caller sets `reply` when it sends.
    pub fn step(&mut self, now: Instant, drawn: bool) -> Next {
        let started = *self.started.get_or_insert(now);
        if now.saturating_duration_since(started) >= DEADLINE {
            return Next::GiveUp;
        }
        if self.reply.is_some() {
            return Next::Wait;
        }
        if drawn {
            self.drawn_since.get_or_insert(now);
        }
        match self.drawn_since {
            Some(at) if now.saturating_duration_since(at) >= SETTLE => Next::Request,
            _ => Next::Wait,
        }
    }
}

/// Whether a picture may be written at `path`: absolute (the working
/// directory of a launchd job is not relied on), with a parent folder
/// that exists, and with no `.claude` or `.switchboard` component in the
/// path as written or in its parent's real path, so a symlink or `..`
/// does not get round the check.
///
/// # Errors
///
/// The reason, worded for the script's stderr line.
pub fn check_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("screenshot <file>: the path must be absolute".into());
    }
    if path.file_name().is_none() {
        return Err("screenshot <file>: the path must name a file".into());
    }
    if forbidden(path) {
        return Err("screenshot <file>: never under a .claude or .switchboard folder".into());
    }
    let parent = path.parent().unwrap_or(path);
    let real = parent
        .canonicalize()
        .ok()
        .filter(|p| p.is_dir())
        .ok_or_else(|| "screenshot <file>: the parent folder does not exist".to_owned())?;
    if forbidden(&real) {
        return Err("screenshot <file>: never under a .claude or .switchboard folder".into());
    }
    Ok(())
}

fn forbidden(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(name) => FORBIDDEN
            .iter()
            .any(|f| name.to_str().is_some_and(|n| n.eq_ignore_ascii_case(f))),
        _ => false,
    })
}

/// Writes `image` as a PNG at `path`, whatever its extension says. The
/// bytes go to a new temporary sibling that is then renamed over the
/// target, so a waiter never reads half a file and a failure leaves any
/// older file untouched.
///
/// # Errors
///
/// The reason, worded for the script's stderr line.
pub fn write_png(path: &Path, image: &egui::ColorImage) -> Result<(), String> {
    check_path(path)?;
    let [w, h] = image.size;
    let (w, h) = u32::try_from(w)
        .ok()
        .zip(u32::try_from(h).ok())
        .ok_or_else(|| "the picture is too large".to_owned())?;
    // egui's pixels are premultiplied; a PNG's are not.
    let bytes: Vec<u8> = image
        .pixels
        .iter()
        .flat_map(egui::Color32::to_srgba_unmultiplied)
        .collect();
    let buffer = image::RgbaImage::from_raw(w, h, bytes)
        .ok_or_else(|| "the picture's size does not match its pixels".to_owned())?;
    let mut png = Cursor::new(Vec::new());
    buffer
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| format!("encoding failed: {e}"))?;
    let temp = temp_sibling(path);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(png.get_ref())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path));
    written.map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        e.to_string()
    })
}

/// A hidden name beside `path` that no other writer picks.
fn temp_sibling(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or(OsStr::new("screenshot"));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut temp = std::ffi::OsString::from(".");
    temp.push(name);
    temp.push(format!(".{}-{nanos}.tmp", std::process::id()));
    path.with_file_name(temp)
}

/// One `logic` pass over the pending screenshot in `slot`: writes a
/// reply that has come, sends the request once the window has settled,
/// or gives up at the deadline. `drawn` is whether a `ui` pass ran since
/// the previous `logic`. stderr gets the full path; the log file gets the
/// outcome without it, as for a failed script line.
pub fn pass(slot: &mut Option<Pending>, ctx: &egui::Context, now: Instant, drawn: bool) {
    let Some(pending) = slot.as_mut() else {
        return;
    };
    if let Some(image) = pending.reply.as_ref().and_then(|r| r.try_recv().ok()) {
        let path = pending.path.clone();
        *slot = None;
        let [w, h] = image.size;
        match write_png(&path, &image) {
            Ok(()) => {
                eprintln!(
                    "switchboard script: screenshot written to {} ({w}x{h})",
                    path.display()
                );
                log::info!("script: screenshot written ({w}x{h})");
            }
            Err(e) => {
                eprintln!(
                    "switchboard script: screenshot {}: {e}; nothing written",
                    path.display()
                );
                log::warn!("script: screenshot not written: {e}");
            }
        }
        return;
    }
    // Holds for one frame, so every pass sends it again.
    ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
    match pending.step(now, drawn) {
        Next::Wait => ctx.request_repaint_after(RECHECK),
        Next::Request => {
            let (tx, rx) = mpsc::channel();
            pending.reply = Some(rx);
            ctx.request_screenshot(move |image| {
                // The receiver is gone after giving up; nothing to do.
                let _ = tx.send(image);
            });
            // egui does not repaint for the reply by itself.
            ctx.request_repaint();
            ctx.request_repaint_after(RECHECK);
        }
        Next::GiveUp => {
            eprintln!(
                "switchboard script: screenshot {}: no picture within {} s; nothing written",
                pending.path.display(),
                DEADLINE.as_secs()
            );
            log::warn!(
                "script: screenshot: no picture within {} s; nothing written",
                DEADLINE.as_secs()
            );
            *slot = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn waits_before_settle_and_requests_once_after() {
        let t0 = Instant::now();
        let mut p = Pending::new(PathBuf::from("/x.png"));
        assert_eq!(p.step(t0, false), Next::Wait);
        assert_eq!(p.step(at(t0, 100), true), Next::Wait);
        assert_eq!(p.step(at(t0, 3000), true), Next::Wait);
        assert_eq!(p.step(at(t0, 3100), false), Next::Request);
        let (_tx, rx) = mpsc::channel();
        p.reply = Some(rx);
        assert_eq!(p.step(at(t0, 3200), true), Next::Wait);
        assert_eq!(p.step(at(t0, 5000), true), Next::Wait);
    }

    #[test]
    fn a_window_never_drawn_never_requests_and_gives_up_at_the_deadline() {
        let t0 = Instant::now();
        let mut p = Pending::new(PathBuf::from("/x.png"));
        for ms in (0..10_000).step_by(100) {
            assert_eq!(p.step(at(t0, ms), false), Next::Wait, "{ms}");
        }
        assert_eq!(p.step(at(t0, 10_000), false), Next::GiveUp);
    }

    #[test]
    fn a_request_with_no_reply_gives_up() {
        let t0 = Instant::now();
        let mut p = Pending::new(PathBuf::from("/x.png"));
        p.step(t0, true);
        assert_eq!(p.step(at(t0, 3000), true), Next::Request);
        let (_tx, rx) = mpsc::channel();
        p.reply = Some(rx);
        assert_eq!(p.step(at(t0, 9999), true), Next::Wait);
        assert_eq!(p.step(at(t0, 10_000), true), Next::GiveUp);
    }

    /// A temporary folder and its resolved path.
    fn temp_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    #[test]
    fn check_path_refuses_relative_missing_and_project_folders() {
        let (_dir, root) = temp_root();
        assert!(check_path(Path::new("shot.png")).is_err());
        assert!(check_path(Path::new("~/shot.png")).is_err());
        assert!(check_path(&root.join("missing/shot.png")).is_err());
        for name in [".claude", ".SwitchBoard"] {
            std::fs::create_dir(root.join(name)).unwrap();
            let err = check_path(&root.join(name).join("shot.png")).unwrap_err();
            assert!(err.contains(".claude or .switchboard"), "{name}: {err}");
        }
        assert_eq!(check_path(&root.join("shot.png")), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn check_path_follows_a_symlinked_parent_and_dot_dot() {
        let (_dir, root) = temp_root();
        std::fs::create_dir_all(root.join("p/.claude")).unwrap();
        std::os::unix::fs::symlink(root.join("p/.claude"), root.join("link")).unwrap();
        assert!(check_path(&root.join("link/shot.png")).is_err());
        std::fs::create_dir(root.join("p/.claude/sub")).unwrap();
        // `sub` is a link to `.claude/sub`, so its `..` is `.claude`, which
        // only the resolved path shows.
        std::os::unix::fs::symlink(root.join("p/.claude/sub"), root.join("sub")).unwrap();
        assert!(check_path(&root.join("sub/../shot.png")).is_err());
    }

    fn image(pixels: Vec<egui::Color32>, w: usize, h: usize) -> egui::ColorImage {
        egui::ColorImage::new([w, h], pixels)
    }

    #[test]
    fn write_png_unmultiplies_and_writes_png_whatever_the_extension() {
        let (_dir, root) = temp_root();
        let half = egui::Color32::from_rgba_unmultiplied(200, 100, 0, 128);
        let path = root.join("shot.jpg");
        write_png(&path, &image(vec![half, egui::Color32::BLACK], 2, 1)).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            image::guess_format(&bytes).unwrap(),
            image::ImageFormat::Png
        );
        let read = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(read.dimensions(), (2, 1));
        assert_eq!(read.get_pixel(0, 0).0, half.to_srgba_unmultiplied());
        assert_eq!(read.get_pixel(1, 0).0, [0, 0, 0, 255]);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_write_leaves_the_old_file_and_no_temporary() {
        let (_dir, root) = temp_root();
        // A directory at the target: the rename over it fails.
        let path = root.join("shot.png");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("old"), b"old").unwrap();
        let err = write_png(&path, &image(vec![egui::Color32::RED], 1, 1));
        assert!(err.is_err());
        assert_eq!(std::fs::read(path.join("old")).unwrap(), b"old");
        let names: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("shot.png")]);
    }
}
