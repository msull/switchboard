//! Read-only preview of one file of a project: rendered Markdown, plain
//! text, or a note for what cannot be shown. Reloads when the file
//! changes on disk. The full-screen view lives here; the file side's
//! bottom pane draws the same body through [`body`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use egui::{Frame, RichText, Ui};

use super::{DrawCtx, GAP, UiState, theme};
use crate::core::{AppAction, PinTarget, ProjectId};

/// Files above this are not read; the preview says so instead.
const MAX_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;

/// How often the file on disk is compared with the loaded copy. A stat
/// per frame is wasted work; a change shows up within this delay.
const STALE_CHECK_EVERY: Duration = Duration::from_millis(500);

/// The loaded document.
#[derive(Debug, Clone)]
pub struct Preview {
    pub path: PathBuf,
    pub modified: Option<SystemTime>,
    pub size: u64,
    pub body: Body,
    /// When the disk was last compared with this copy.
    checked: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Markdown(String),
    Text(String),
    /// Raw bytes of a PNG, JPEG, GIF, or WebP; egui decodes them.
    Image(Vec<u8>),
    /// A PDF: its first page is rasterized on demand (`pdf_page`).
    Pdf,
    Binary,
    TooLarge,
    Missing(String),
}

impl Preview {
    /// Read `path` for display. Never fails: problems become the body.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let meta = std::fs::metadata(path);
        let (modified, size) = meta
            .as_ref()
            .map(|m| (m.modified().ok(), m.len()))
            .unwrap_or_default();
        let body = match meta {
            Err(e) => Body::Missing(e.to_string()),
            Ok(m) if m.is_dir() => Body::Missing("this is a directory".into()),
            Ok(m) if m.len() > MAX_PREVIEW_BYTES => Body::TooLarge,
            Ok(_) => match std::fs::read(path) {
                Err(e) => Body::Missing(e.to_string()),
                Ok(bytes) => body_of(path, bytes),
            },
        };
        Self {
            path: path.to_path_buf(),
            modified,
            size,
            body,
            checked: Instant::now(),
        }
    }

    /// Whether the file on disk has changed since this was loaded.
    #[must_use]
    pub fn stale(&self) -> bool {
        let now = std::fs::metadata(&self.path)
            .map(|m| (m.modified().ok(), m.len()))
            .unwrap_or_default();
        now != (self.modified, self.size)
    }
}

fn body_of(path: &Path, bytes: Vec<u8>) -> Body {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if matches!(
        ext.as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp")
    ) {
        return Body::Image(bytes);
    }
    if ext.as_deref() == Some("pdf") {
        return Body::Pdf;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Body::Binary;
    };
    if text.bytes().take(8192).any(|b| b == 0) {
        return Body::Binary;
    }
    match ext.as_deref() {
        Some("md" | "markdown") => Body::Markdown(text),
        _ => Body::Text(text),
    }
}

/// Load `path` into the state's preview slot unless the copy there is
/// still current.
pub fn ensure_loaded(state: &mut UiState, path: &Path) {
    ensure_in(&mut state.preview, path);
}

/// Load `path` into `slot` unless the copy there is still current.
pub fn ensure_in(slot: &mut Option<Preview>, path: &Path) {
    let fresh = slot.as_mut().is_some_and(|p| {
        if p.path != path {
            return false;
        }
        if p.checked.elapsed() < STALE_CHECK_EVERY {
            return true;
        }
        p.checked = Instant::now();
        !p.stale()
    });
    if !fresh {
        *slot = Some(Preview::load(path));
    }
}

pub fn show(cx: &mut DrawCtx<'_>, ui: &mut Ui, pid: ProjectId, path: &Path) {
    ui.spacing_mut().item_spacing = egui::vec2(GAP, GAP);
    ensure_loaded(cx.state, path);
    // The header needs only the path and size, so the body (up to
    // `MAX_PREVIEW_BYTES`) stays in the state instead of being cloned
    // every frame.
    let Some(size) = cx.state.preview.as_ref().map(|p| p.size) else {
        return;
    };
    // The line an agent's link asked for, while it is this file's, and
    // whether this frame is the first to see that request.
    let line = cx
        .core
        .document_line()
        .filter(|(p, ..)| *p == path)
        .map(|(_, line, request)| (line, request));
    let scroll_now = line.is_some_and(|(_, n)| cx.state.document_scrolled != Some(n));
    header(cx, ui, pid, path, size, line.map(|(l, _)| l));
    // Prose wraps at the visible width, but a table or a wide image
    // cannot, so the area also scrolls sideways for those. The width
    // is taken before the scroll area, which offers unbounded room.
    let width = ui.available_width();
    let mut area = egui::ScrollArea::both()
        .id_salt("document")
        .auto_shrink(false);
    // egui keeps the offset under the one id for every file, so a view
    // that follows a link's scroll starts back at the top, once.
    if line.is_none() && cx.state.document_scrolled.take().is_some() {
        area = area.scroll_offset(egui::Vec2::ZERO);
    }
    area.show(ui, |ui| {
        ui.set_max_width(width.min(MAX_READING_WIDTH));
        Frame::new()
            .inner_margin(egui::Margin::symmetric(0, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // As in `body`: the preview is read while the
                // markdown cache is written, two fields at once.
                let UiState {
                    preview, markdown, ..
                } = &mut *cx.state;
                let Some(preview) = preview else {
                    return;
                };
                if let Body::Text(text) = &preview.body {
                    draw_text(ui, preview, text, line.map(|(l, _)| l), scroll_now);
                } else {
                    draw_body(preview, markdown, ui);
                }
            });
    });
    if let Some((_, n)) = line {
        cx.state.document_scrolled = Some(n);
    }
}

/// Lines of context kept above a line scrolled to.
const LINES_ABOVE: f32 = 3.0;

/// A text file in the full view: highlighted and not wrapped, so each
/// source line is one row and a line number has a place. The line
/// `line` (counted from one) is marked with a faint band, and scrolled
/// to when `scroll`; the scroll area around it scrolls sideways for
/// long lines.
pub(super) fn draw_text(
    ui: &mut Ui,
    preview: &Preview,
    text: &str,
    line: Option<u32>,
    scroll: bool,
) {
    let (theme, lang) = highlighting(ui, preview);
    let mut job =
        egui_extras::syntax_highlighting::highlight(ui.ctx(), ui.style(), &theme, text, lang);
    job.wrap.max_width = f32::INFINITY;
    let galley = ui.painter().layout_job(job);
    // Reserved before the text so the band is painted under it.
    let band = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(
        egui::Label::new(galley.clone())
            .selectable(true)
            .wrap_mode(egui::TextWrapMode::Extend),
    );
    let Some(row) = line
        .and_then(|l| usize::try_from(l).ok()?.checked_sub(1))
        .and_then(|i| galley.rows.get(i))
    else {
        return;
    };
    let rect = row.rect().translate(response.rect.min.to_vec2());
    let rect = egui::Rect::from_x_y_ranges(response.rect.x_range(), rect.y_range());
    ui.painter().set(
        band,
        egui::Shape::rect_filled(rect, 0.0, theme::palette(ui).accent_fill),
    );
    if scroll {
        let above = rect.with_min_y(rect.min.y - LINES_ABOVE * rect.height());
        ui.scroll_to_rect(above, Some(egui::Align::Min));
    }
}

/// Prose stops here, however wide the window.
pub(super) const MAX_READING_WIDTH: f32 = 860.0;

/// Give Markdown the design's colors: teal links, a dark code block on
/// both themes, inline code on a neutral tint. The viewer reads these
/// from the egui style, and the change is scoped to `ui` (a style set
/// on a `Ui` lives only as long as that `Ui`), so nothing else on
/// screen shifts.
pub fn markdown_style(ui: &mut Ui) {
    ui.style_mut()
        .text_styles
        .insert(egui::TextStyle::Body, theme::reading());
    let p = theme::palette(ui);
    let visuals = &mut ui.style_mut().visuals;
    visuals.hyperlink_color = p.accent_text;
    visuals.extreme_bg_color = p.code_fill;
    visuals.code_bg_color = p.n300;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::NONE;
    // The code block is dark on both themes, so its highlighting has to
    // be the dark theme's: the highlighter reads this flag, and nothing
    // else drawn inside the scoped `ui` does.
    visuals.dark_mode = true;
}

/// Draw the loaded preview's contents: Markdown, highlighted text, an
/// image, or the note for what cannot be shown.
pub fn body(state: &mut UiState, ui: &mut Ui) {
    // Destructuring borrows two fields of `state` at once, which a method
    // call on `state` could not: the preview is read while the markdown
    // layout cache is written.
    let UiState {
        preview, markdown, ..
    } = state;
    let Some(preview) = preview else {
        return;
    };
    draw_body(preview, markdown, ui);
}

/// A file drawn wherever a state is at hand: loaded through the preview
/// cache, with a PDF's first page rasterized into `renders`.
pub fn show_file(state: &mut UiState, ui: &mut Ui, path: &Path, renders: &Path) {
    let slot = state.previews.entry(path.to_path_buf()).or_insert(None);
    ensure_in(slot, path);
    let is_pdf = slot.as_ref().is_some_and(|p| p.body == Body::Pdf);
    if is_pdf {
        pdf_page(state, ui, path, renders);
        return;
    }
    let UiState {
        previews, markdown, ..
    } = state;
    if let Some(preview) = previews.get(path).and_then(Option::as_ref) {
        draw_body(preview, markdown, ui);
    }
}

/// A PDF's first page as last rasterized, with the file stamp it came
/// from, so a file rewritten by a later run is rendered again.
#[derive(Debug)]
pub struct PdfRender {
    stamp: FileStamp,
    checked: Instant,
    state: PdfState,
}

#[derive(Debug)]
enum PdfState {
    Pending(std::sync::mpsc::Receiver<Result<Vec<u8>, String>>),
    Ready(Vec<u8>),
    Failed(String),
}

/// What tells one version of a file from the next.
type FileStamp = (Option<std::time::SystemTime>, u64);

fn file_stamp(path: &Path) -> FileStamp {
    std::fs::metadata(path)
        .map(|m| (m.modified().ok(), m.len()))
        .unwrap_or_default()
}

impl PdfRender {
    fn start(path: &Path, renders: &Path) -> Self {
        Self {
            stamp: file_stamp(path),
            checked: Instant::now(),
            state: PdfState::Pending(rasterize(path, renders)),
        }
    }
    /// The image's name for egui's texture cache: one per version of
    /// the file, so new bytes are not shown through the old texture.
    fn uri(&self, path: &Path) -> String {
        let modified = self
            .stamp
            .0
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        format!("bytes://pdf-{}-{modified}-{}", path.display(), self.stamp.1)
    }
}

/// Pixels across the rendered page.
const PDF_RENDER_SIZE: u32 = 2000;

/// The first page of the PDF at `path` as an image, rasterized once on
/// a thread by the system's Quick Look (`qlmanage`) into `renders` and
/// kept in memory after. Until then, a spinner.
pub fn pdf_page(state: &mut UiState, ui: &mut Ui, path: &Path, renders: &Path) {
    let entry = state
        .pdf_renders
        .entry(path.to_path_buf())
        .or_insert_with(|| PdfRender::start(path, renders));
    // A rewritten file (the command ran again) is rendered afresh; the
    // old texture is dropped by name so the new bytes show.
    if entry.checked.elapsed() >= STALE_CHECK_EVERY {
        entry.checked = Instant::now();
        if !matches!(entry.state, PdfState::Pending(_)) && file_stamp(path) != entry.stamp {
            ui.ctx().forget_image(&entry.uri(path));
            *entry = PdfRender::start(path, renders);
        }
    }
    if let PdfState::Pending(rx) = &entry.state
        && let Ok(result) = rx.try_recv()
    {
        entry.state = match result {
            Ok(bytes) => PdfState::Ready(bytes),
            Err(e) => PdfState::Failed(e),
        };
    }
    let uri = entry.uri(path);
    match &entry.state {
        PdfState::Pending(_) => {
            ui.spinner();
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
        PdfState::Ready(bytes) => {
            // The page fills the width it is given, however wide: a
            // narrow page is unreadable and a card or column sets the
            // width, not the raster.
            ui.add(
                egui::Image::from_bytes(uri, bytes.clone())
                    .fit_to_fraction(egui::vec2(1.0, f32::INFINITY)),
            );
        }
        PdfState::Failed(e) => weak(ui, &format!("Cannot render this PDF: {e}")),
    }
}

/// Start the rasterization; the receiver gets the PNG bytes.
fn rasterize(path: &Path, renders: &Path) -> std::sync::mpsc::Receiver<Result<Vec<u8>, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (path, renders) = (path.to_path_buf(), renders.to_path_buf());
    std::thread::spawn(move || {
        let _ = tx.send(rasterize_now(&path, &renders));
    });
    rx
}

fn rasterize_now(path: &Path, renders: &Path) -> Result<Vec<u8>, String> {
    std::fs::create_dir_all(renders).map_err(|e| format!("{}: {e}", renders.display()))?;
    let status = std::process::Command::new("qlmanage")
        .arg("-t")
        .arg("-s")
        .arg(PDF_RENDER_SIZE.to_string())
        .arg("-o")
        .arg(renders)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("qlmanage: {e}"))?;
    if !status.success() {
        return Err(format!("qlmanage exited with {status}"));
    }
    let name = path
        .file_name()
        .ok_or_else(|| "no file name".to_owned())?
        .to_string_lossy()
        .to_string();
    let png = renders.join(format!("{name}.png"));
    let bytes = std::fs::read(&png).map_err(|e| format!("{}: {e}", png.display()))?;
    let _ = std::fs::remove_file(&png);
    Ok(bytes)
}

/// Draw one loaded preview's contents.
pub fn draw_body(preview: &Preview, markdown: &mut egui_commonmark::CommonMarkCache, ui: &mut Ui) {
    match &preview.body {
        Body::Markdown(text) => {
            markdown_style(ui);
            super::markdown::show(ui, markdown, text);
        }
        Body::Text(text) => {
            let (theme, lang) = highlighting(ui, preview);
            egui_extras::syntax_highlighting::code_view_ui(ui, &theme, text, lang);
        }
        Body::Image(bytes) => {
            // Named per version of the file, so a rewritten image is
            // not shown through the texture of the old one.
            let modified = preview
                .modified
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let uri = format!(
                "bytes://{}-{modified}-{}",
                preview.path.display(),
                preview.size
            );
            ui.add(
                egui::Image::from_bytes(uri, bytes.clone())
                    .max_width(ui.available_width())
                    .fit_to_original_size(1.0),
            );
        }
        Body::Pdf => weak(ui, "PDF; its page shows where a card can render it."),
        Body::Binary => weak(ui, "Binary file; open it in another app."),
        Body::TooLarge => weak(ui, "Too large to preview; open it in another app."),
        Body::Missing(why) => weak(ui, &format!("Cannot read this file: {why}")),
    }
}

/// How a text file is highlighted, wherever it is drawn: the theme of
/// the style and the language its extension names. egui's built-in
/// highlighter knows Rust, C-likes, Python, and TOML; everything else
/// is plain.
fn highlighting<'p>(
    ui: &Ui,
    preview: &'p Preview,
) -> (egui_extras::syntax_highlighting::CodeTheme, &'p str) {
    highlighting_for(ui, &preview.path)
}

/// [`highlighting`] for a file known by its path alone.
pub(super) fn highlighting_for<'p>(
    ui: &Ui,
    path: &'p Path,
) -> (egui_extras::syntax_highlighting::CodeTheme, &'p str) {
    let lang = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let theme = egui_extras::syntax_highlighting::CodeTheme::from_style(ui.style());
    (theme, lang)
}

fn weak(ui: &mut Ui, text: &str) {
    ui.label(theme::meta_text(ui, text));
}

/// Below this width the actions go on their own row under the title.
const TIGHT_HEADER: f32 = 720.0;

fn header(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    pid: ProjectId,
    path: &Path,
    size: u64,
    line: Option<u32>,
) {
    let project = cx.core.workspace(pid).map(|w| &w.project);
    let rel = project.and_then(|p| path.strip_prefix(&p.root).ok());
    let pinned = match (project, rel) {
        (Some(p), Some(rel)) => p.pinned.iter().any(|d| d == rel),
        _ => false,
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = |ui: &mut Ui| {
        let p = theme::palette(ui);
        ui.add(egui::Label::new(RichText::new(&name).text_style(theme::h1())).truncate());
        ui.label(RichText::new(size_text(size)).small().color(p.n600));
    };
    // The buttons claim the right end first and the title is cut to
    // what is left, so a long file name never runs under them. When
    // there is no room for both, the buttons get their own row.
    if ui.available_width() < TIGHT_HEADER {
        ui.horizontal(title);
        ui.horizontal_wrapped(|ui| header_actions(cx, ui, pid, path, rel, pinned, false));
    } else {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                header_actions(cx, ui, pid, path, rel, pinned, true);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), title);
            });
        });
    }
    let mut shown = rel.unwrap_or(path).display().to_string();
    if let Some(line) = line {
        shown = format!("{shown}:{line}");
    }
    ui.add(egui::Label::new(theme::mono_text(ui, shown)).truncate());
    ui.add_space(8.0);
}

/// Open, Open in editor, Reveal, Copy path, Pin, Back. `reversed`
/// draws them last to first, for a right-to-left row.
fn header_actions(
    cx: &mut DrawCtx<'_>,
    ui: &mut Ui,
    pid: ProjectId,
    path: &Path,
    rel: Option<&Path>,
    pinned: bool,
    reversed: bool,
) {
    #[derive(Clone, Copy)]
    enum Item {
        Open,
        Editor,
        Reveal,
        CopyPath,
        Pin,
        WorkingSet,
        Back,
    }
    let mut items = vec![
        Item::Open,
        Item::Editor,
        Item::Reveal,
        Item::CopyPath,
        Item::Pin,
        Item::WorkingSet,
        Item::Back,
    ];
    if reversed {
        items.reverse();
    }
    ui.spacing_mut().item_spacing.x = 2.0;
    for item in items {
        match item {
            Item::Back => {
                if theme::ghost_muted(ui, "Back").clicked() {
                    cx.dispatch(AppAction::Back);
                }
            }
            Item::WorkingSet => {
                let Some(rel) = rel else { continue };
                let target = PinTarget::File(pid, rel.to_path_buf());
                let response = theme::ghost_muted(ui, "Working sets")
                    .on_hover_text("Which working sets show this file");
                egui::Popup::menu(&response).show(|ui| {
                    if super::working_set::set_menu(cx, ui, &target) {
                        ui.close();
                    }
                });
            }
            Item::Pin => {
                let Some(rel) = rel else { continue };
                let label = if pinned { "Unpin" } else { "Pin" };
                if theme::ghost(ui, label).clicked() {
                    cx.dispatch(if pinned {
                        AppAction::UnpinDocument(pid, rel.to_path_buf())
                    } else {
                        AppAction::PinDocument(pid, rel.to_path_buf())
                    });
                }
            }
            Item::CopyPath => {
                if theme::ghost(ui, "Copy path").clicked() {
                    ui.ctx().copy_text(path.display().to_string());
                }
            }
            Item::Reveal => {
                if theme::ghost(ui, "Reveal").clicked() {
                    cx.dispatch(AppAction::RevealDocument(path.to_path_buf()));
                }
            }
            Item::Editor => {
                if theme::ghost(ui, "Open in editor").clicked() {
                    cx.dispatch(AppAction::OpenInEditor(path.to_path_buf()));
                }
            }
            Item::Open => {
                if theme::ghost(ui, "Open")
                    .on_hover_text("Default app")
                    .clicked()
                {
                    cx.dispatch(AppAction::OpenDocument(path.to_path_buf()));
                }
            }
        }
    }
}

/// `1.2 KB`, `340 B`, `3.0 MB`.
#[must_use]
pub fn size_text(size: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let s = size as f64;
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format!("{:.1} KB", s / 1024.0)
    } else {
        format!("{:.1} MB", s / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_text_binary_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let md = dir.path().join("a.md");
        std::fs::write(&md, "# hi").unwrap();
        assert_eq!(Preview::load(&md).body, Body::Markdown("# hi".into()));
        let txt = dir.path().join("a.rs");
        std::fs::write(&txt, "fn main() {}").unwrap();
        assert_eq!(Preview::load(&txt).body, Body::Text("fn main() {}".into()));
        let bin = dir.path().join("a.bin");
        std::fs::write(&bin, [0u8, 159, 146, 150]).unwrap();
        assert_eq!(Preview::load(&bin).body, Body::Binary);
        let png = dir.path().join("a.png");
        std::fs::write(&png, [137u8, 80, 78, 71]).unwrap();
        assert!(matches!(Preview::load(&png).body, Body::Image(_)));
        let p = Preview::load(&dir.path().join("nope"));
        assert!(matches!(p.body, Body::Missing(_)));
        let loaded = Preview::load(&md);
        assert!(!loaded.stale());
        std::fs::write(&md, "# hi there").unwrap();
        assert!(loaded.stale());
    }

    #[test]
    fn sizes() {
        assert_eq!(size_text(340), "340 B");
        assert_eq!(size_text(1536), "1.5 KB");
        assert_eq!(size_text(3 * 1024 * 1024), "3.0 MB");
    }
}
