//! Source Serif for reading and headings, sans for controls, and a
//! single pair of signals throughout: teal for focus, coral for a request.
#![allow(clippy::unreadable_literal)]

use std::sync::Arc;

use egui::{
    Button, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Response,
    RichText, Stroke, TextStyle, Ui, Vec2, Visuals,
};

use crate::core::CardState;

/// The color tokens of one theme.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// Window ground.
    pub bg: Color32,
    /// Rail, cards, response blocks, inputs.
    pub surface: Color32,
    /// A block sitting on a pane that is itself `surface`: one step
    /// further from the ground, so it still reads as a block.
    pub raised: Color32,
    /// The fill of a side pane (the file side, a carousel pane).
    pub pane: Color32,
    /// The opaque 1 px border light mode draws around a surface block.
    pub edge: Color32,
    pub text: Color32,
    /// Teal: primary button fill, the *working* dot.
    pub accent: Color32,
    /// Text on an `accent` fill: the primary button's label.
    pub on_accent: Color32,
    /// Teal that reads as text at small sizes (links, ghost buttons).
    pub accent_text: Color32,
    /// Teal one step lighter, for the *starting* dot.
    pub accent_soft: Color32,
    /// User-turn block fill and its text.
    pub accent_fill: Color32,
    pub accent_on_fill: Color32,
    /// Coral: the *waiting on you* dot.
    pub accent_2: Color32,
    /// Coral that reads as text.
    pub accent_2_text: Color32,
    /// Neutral ramp, lightest to darkest in light mode; flipped in dark.
    pub n300: Color32,
    pub n400: Color32,
    pub n500: Color32,
    pub n600: Color32,
    pub n700: Color32,
    pub n800: Color32,
    /// Code blocks stay dark on both themes.
    pub code_fill: Color32,
    pub code_text: Color32,
    /// A diff's added and removed rows, and the words changed on them.
    pub diff_add: Color32,
    pub diff_add_word: Color32,
    pub diff_del: Color32,
    pub diff_del_word: Color32,
}

// Hex colors read as designers write them (`0xf3f2f2`); separators
// would only obscure the triplet.
const fn rgb(hex: u32) -> Color32 {
    let [_, r, g, b] = hex.to_be_bytes();
    Color32::from_rgb(r, g, b)
}

const LIGHT: Palette = Palette {
    dark: false,
    bg: rgb(0xdbe2e8),
    surface: rgb(0xf6f9fb),
    raised: rgb(0xffffff),
    pane: rgb(0xf6f9fb),
    edge: rgb(0xaab9c3),
    text: rgb(0x15232f),
    accent: rgb(0x006c62),
    on_accent: rgb(0xffffff),
    accent_text: rgb(0x006057),
    accent_soft: rgb(0x4bbaa7),
    accent_fill: rgb(0xbcece0),
    accent_on_fill: rgb(0x103933),
    accent_2: rgb(0xc34334),
    accent_2_text: rgb(0x992c24),
    n300: rgb(0xaabac4),
    n400: rgb(0x9aacba),
    n500: rgb(0x778894),
    n600: rgb(0x495c6a),
    n700: rgb(0x384d5b),
    n800: rgb(0x273d4d),
    code_fill: rgb(0x17222c),
    code_text: rgb(0xeff5fa),
    diff_add: rgb(0xe6f4ea),
    diff_add_word: rgb(0xb7e1c1),
    diff_del: rgb(0xfbe9eb),
    diff_del_word: rgb(0xf3b8bf),
};

const DARK: Palette = Palette {
    dark: true,
    bg: rgb(0x11171e),
    surface: rgb(0x1d252e),
    raised: rgb(0x26323d),
    pane: rgb(0x151d25),
    edge: rgb(0x34414d),
    text: rgb(0xe9f0f5),
    accent: rgb(0x5ddac0),
    on_accent: rgb(0x0b2422),
    accent_text: rgb(0x74e1cb),
    accent_soft: rgb(0x97ecdc),
    accent_fill: rgb(0x143d3c),
    accent_on_fill: rgb(0xdffbf5),
    accent_2: rgb(0xff856f),
    accent_2_text: rgb(0xff9b85),
    n300: rgb(0x33414d),
    n400: rgb(0x566773),
    n500: rgb(0x8191a0),
    n600: rgb(0xa1b1bf),
    n700: rgb(0xbeccd6),
    n800: rgb(0xd8e2ea),
    code_fill: rgb(0x0e141a),
    code_text: rgb(0xe9f0f5),
    diff_add: rgb(0x1f3326),
    diff_add_word: rgb(0x2f5a3b),
    diff_del: rgb(0x3d2226),
    diff_del_word: rgb(0x6e3139),
};

/// The palette of the theme the window is drawing in. Read from the
/// context, not the `Ui`'s visuals: a scope can flip `dark_mode` for one
/// widget (the Markdown body does, for its code highlighter) and must
/// not drag every color drawn inside it to the other theme.
#[must_use]
pub fn palette(ui: &Ui) -> &'static Palette {
    palette_of(ui.ctx())
}

/// The palette for a context, for code that has no `Ui` yet (a window
/// being opened).
#[must_use]
pub fn palette_of(ctx: &egui::Context) -> &'static Palette {
    if ctx.theme() == egui::Theme::Dark {
        &DARK
    } else {
        &LIGHT
    }
}

impl Palette {
    /// The text color at `alpha` (0..=1): hairlines, hover tints.
    #[must_use]
    pub fn text_alpha(&self, alpha: f32) -> Color32 {
        self.text.gamma_multiply(alpha)
    }

    /// The 1 px divider: text at 16 %.
    #[must_use]
    pub fn hairline(&self) -> Stroke {
        Stroke::new(1.0, self.text_alpha(0.16))
    }

    /// The color a status dot takes for `state`; `None` means hollow.
    #[must_use]
    pub fn dot_fill(&self, state: &CardState) -> Option<Color32> {
        match state {
            CardState::WaitingOnYou => Some(self.accent_2),
            CardState::Working => Some(self.accent),
            CardState::Starting => Some(self.accent_soft),
            CardState::Idle => Some(self.n400),
            CardState::Exited(Some(code)) if *code != 0 => Some(self.accent_2),
            CardState::Exited(_) | CardState::NotRunning | CardState::NotResumable => None,
        }
    }

    /// The color text about `state` takes: the kicker on a card, the
    /// state line in a header.
    #[must_use]
    pub fn state_text(&self, state: &CardState) -> Color32 {
        match state {
            CardState::WaitingOnYou => self.accent_2_text,
            CardState::Exited(Some(code)) if *code != 0 => self.accent_2_text,
            CardState::Working | CardState::Starting => self.accent_text,
            CardState::Idle
            | CardState::Exited(_)
            | CardState::NotRunning
            | CardState::NotResumable => self.n600,
        }
    }
}

// Keep the bundled sans for interface labels and the serif for prose.
const SERIF: &str = "serif";
const SERIF_BOLD: &str = "serif-bold";
const SERIF_ITALIC: &str = "serif-italic";

#[must_use]
pub fn bold() -> FontFamily {
    FontFamily::Name(SERIF_BOLD.into())
}

#[must_use]
pub fn italic() -> FontFamily {
    FontFamily::Name(SERIF_ITALIC.into())
}

/// egui's sans for controls, with Source Serif 4 behind it, and the
/// serif families with egui's own fonts behind them for the glyphs the
/// serif lacks (dots, arrows, emoji). A system symbol font goes last.
#[must_use]
pub fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    for (name, bytes) in [
        (
            SERIF,
            &include_bytes!("../../assets/fonts/SourceSerif4-Regular.ttf")[..],
        ),
        (
            SERIF_BOLD,
            &include_bytes!("../../assets/fonts/SourceSerif4-Semibold.ttf")[..],
        ),
        (
            SERIF_ITALIC,
            &include_bytes!("../../assets/fonts/SourceSerif4-It.ttf")[..],
        ),
    ] {
        fonts
            .font_data
            .insert(name.to_owned(), Arc::new(FontData::from_static(bytes)));
    }
    let fallback: Vec<String> = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    for (family, face) in [
        (FontFamily::Name(SERIF.into()), SERIF),
        (bold(), SERIF_BOLD),
        (italic(), SERIF_ITALIC),
    ] {
        let mut faces = vec![face.to_owned()];
        faces.extend(fallback.iter().cloned());
        fonts.families.insert(family, faces);
    }
    // The sans lacks a few marks the labels use (the ✓ of a chosen
    // workspace); the serif behind it has them.
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .push(SERIF.to_owned());
    // egui's own fonts still lack the geometric symbols the embedded
    // Prompt Box draws (its status dot, level-meter bars, ⇧ and ⌫); a
    // system font that has them goes last in every family. Without one
    // those glyphs are boxes and everything else still works.
    if let Some(bytes) = SYMBOL_FONTS.iter().find_map(|p| std::fs::read(p).ok()) {
        fonts
            .font_data
            .insert(SYMBOLS.to_owned(), Arc::new(FontData::from_owned(bytes)));
        for faces in fonts.families.values_mut() {
            faces.push(SYMBOLS.to_owned());
        }
    }
    fonts
}

const SYMBOLS: &str = "symbols";

/// Where a font with the geometric symbols lives, per platform.
const SYMBOL_FONTS: &[&str] = &[
    "/System/Library/Fonts/Apple Symbols.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
];

// Text styles beyond egui's five. `TextStyle::Name` takes an `Arc<str>`,
// which cannot be built in a `const`, so these are functions.

/// Page title: 36 semibold.
#[must_use]
pub fn h1() -> TextStyle {
    TextStyle::Name("h1".into())
}
/// Card title: 17 semibold.
#[must_use]
pub fn card_title() -> TextStyle {
    TextStyle::Name("card-title".into())
}
/// Section label: 10.5; `kicker` uppercases and letter-spaces it.
#[must_use]
pub fn kicker_style() -> TextStyle {
    TextStyle::Name("kicker".into())
}
/// Meta lines, state lines, tree rows, actions: 13.
#[must_use]
pub fn meta() -> TextStyle {
    TextStyle::Name("meta".into())
}
/// Card excerpts: 13 true italic.
#[must_use]
pub fn excerpt() -> TextStyle {
    TextStyle::Name("excerpt".into())
}
/// Rail brand and dialog titles: 18 semibold.
#[must_use]
pub fn brand() -> TextStyle {
    TextStyle::Name("brand".into())
}
/// Semibold at body size: names in rows, the file in the preview header.
#[must_use]
pub fn strong() -> TextStyle {
    TextStyle::Name("strong".into())
}

/// Long-form copy, distinct from the chrome around it.
#[must_use]
pub fn reading() -> FontId {
    FontId::new(14.5, FontFamily::Name(SERIF.into()))
}

fn text_styles() -> std::collections::BTreeMap<TextStyle, FontId> {
    use FontFamily::{Monospace, Proportional};
    [
        (TextStyle::Small, FontId::new(12.0, Proportional)),
        (TextStyle::Body, FontId::new(14.0, Proportional)),
        (TextStyle::Button, FontId::new(13.5, Proportional)),
        // `ui.heading` is the group title (h4).
        (TextStyle::Heading, FontId::new(19.0, bold())),
        (TextStyle::Monospace, FontId::new(12.0, Monospace)),
        (h1(), FontId::new(36.0, bold())),
        (card_title(), FontId::new(17.0, bold())),
        (kicker_style(), FontId::new(11.0, Proportional)),
        (meta(), FontId::new(13.0, Proportional)),
        (excerpt(), FontId::new(13.0, italic())),
        (brand(), FontId::new(18.0, bold())),
        (strong(), FontId::new(14.0, bold())),
    ]
    .into()
}

fn visuals(p: &Palette) -> Visuals {
    let mut v = if p.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    let radius = CornerRadius::same(5);
    v.panel_fill = p.bg;
    // Dialogs and popups float on paper with a hairline: the same
    // surface as the rail and the cards would blend into them.
    v.window_fill = p.bg;
    v.faint_bg_color = p.surface;
    v.extreme_bg_color = p.surface;
    v.text_edit_bg_color = Some(p.surface);
    v.code_bg_color = p.n300;
    v.hyperlink_color = p.accent_text;
    v.weak_text_color = Some(p.n600);
    v.error_fg_color = p.accent_2_text;
    v.warn_fg_color = p.accent_2_text;
    v.selection.bg_fill = p.accent.gamma_multiply(0.3);
    v.selection.stroke = Stroke::new(1.0, p.text);
    v.window_corner_radius = CornerRadius::same(10);
    v.window_stroke = Stroke::new(1.0, p.n400);
    v.window_shadow = egui::Shadow {
        offset: [0, 12],
        blur: 40,
        spread: 0,
        color: rgb(0x2d2b2b).gamma_multiply(0.35),
    };
    v.popup_shadow = egui::Shadow {
        offset: [0, 3],
        blur: 10,
        spread: 0,
        color: rgb(0x2d2b2b).gamma_multiply(0.16),
    };
    v.menu_corner_radius = radius;
    v.striped = false;
    v.indent_has_left_vline = false;
    v.collapsing_header_frame = false;
    v.handle_shape = egui::style::HandleShape::Rect { aspect_ratio: 0.5 };

    let w = &mut v.widgets;
    // Text and the hairline every region may draw.
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    w.noninteractive.bg_stroke = p.hairline();
    w.noninteractive.bg_fill = p.surface;
    w.noninteractive.weak_bg_fill = p.surface;
    w.noninteractive.corner_radius = radius;
    // Buttons: no fill until hovered, then a 7 % text tint; pressed 14 %.
    // The strong fill is the checkbox itself. Ghost buttons use
    // weak_bg_fill, so an unchecked box stays visible on any surface.
    w.inactive.bg_fill = p.text_alpha(0.22);
    w.inactive.weak_bg_fill = Color32::TRANSPARENT;
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0, p.text);
    w.inactive.corner_radius = radius;
    w.hovered.bg_fill = p.accent.gamma_multiply(0.42);
    w.hovered.weak_bg_fill = p.text_alpha(0.07);
    w.hovered.bg_stroke = Stroke::NONE;
    w.hovered.fg_stroke = Stroke::new(1.0, p.text);
    w.hovered.corner_radius = radius;
    w.hovered.expansion = 0.0;
    w.active.bg_fill = p.text_alpha(0.14);
    w.active.weak_bg_fill = p.text_alpha(0.14);
    w.active.bg_stroke = Stroke::NONE;
    w.active.fg_stroke = Stroke::new(1.0, p.text);
    w.active.corner_radius = radius;
    w.active.expansion = 0.0;
    w.open = w.hovered;
    v
}

/// Push the fonts and both themes' styles into `ctx`. Once per app.
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    for (theme, p) in [(egui::Theme::Light, &LIGHT), (egui::Theme::Dark, &DARK)] {
        ctx.style_mut_of(theme, |style| {
            style.text_styles = text_styles();
            style.visuals = visuals(p);
            let s = &mut style.spacing;
            s.item_spacing = Vec2::new(10.0, 6.0);
            s.button_padding = Vec2::new(10.0, 5.0);
            s.indent = 13.0;
            s.interact_size = Vec2::new(40.0, 26.0);
            s.icon_width = 14.0;
            s.icon_width_inner = 8.0;
            s.menu_margin = egui::Margin::same(8);
            s.window_margin = egui::Margin::same(20);
            style.interaction.selectable_labels = false;
            style.url_in_tooltip = true;
        });
    }
}

/// A status dot: 8 px filled circle, or a hollow 1 px ring for a session
/// that is not running. `size` is its diameter.
pub fn status_dot(ui: &mut Ui, state: &CardState, size: f32) -> Response {
    let p = palette(ui);
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    match p.dot_fill(state) {
        Some(fill) => {
            ui.painter().circle_filled(rect.center(), size / 2.0, fill);
        }
        None => {
            ui.painter()
                .circle_stroke(rect.center(), size / 2.0 - 0.5, Stroke::new(1.0, p.n500));
        }
    }
    response
}

/// Uppercase, letter-spaced section label in `color`.
pub fn kicker(ui: &mut Ui, text: &str, color: Color32) -> Response {
    ui.label(
        RichText::new(text.to_uppercase())
            .text_style(kicker_style())
            .extra_letter_spacing(1.0)
            .color(color),
    )
}

/// The section label between a board's groups: neutral, with 24 px
/// above and 6 px below.
pub fn section(ui: &mut Ui, text: &str) {
    ui.add_space(24.0);
    kicker(ui, text, palette(ui).n600);
    ui.add_space(6.0);
}

/// Current selection in a row of peers. The solid fill is reserved for
/// actions that commit a change.
pub fn tab(ui: &mut Ui, text: &str, current: bool) -> Response {
    let p = palette(ui);
    let ink = if current { p.accent_text } else { p.n700 };
    let mut button = Button::selectable(current, RichText::new(text).color(ink))
        .frame_when_inactive(current)
        .corner_radius(6);
    if current {
        button = button.fill(p.accent_fill);
    }
    ui.add(button)
}

/// The fill and label of a disabled primary button.
pub(crate) fn disabled_primary(p: &Palette) -> (Color32, Color32) {
    (p.bg, p.n600)
}

/// Filled teal button: the one primary action of a view. Disabled, it is
/// a neutral button at full opacity: egui's fade moves the fill and the
/// label toward the same ground, which leaves the label unreadable.
pub fn primary(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    if !ui.is_enabled() {
        let (fill, label) = disabled_primary(p);
        return ui
            .scope(|ui| {
                ui.set_opacity(1.0);
                ui.add(
                    Button::new(RichText::new(text).color(label))
                        .fill(fill)
                        .stroke(p.hairline())
                        .corner_radius(6),
                )
            })
            .inner;
    }
    ui.add(
        Button::new(RichText::new(text).color(p.on_accent))
            .fill(p.accent)
            .corner_radius(6),
    )
}

/// Outlined button: the secondary action next to a primary one.
pub fn secondary(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.add(Button::new(text).stroke(p.hairline()).corner_radius(6))
}

/// Text-only button in teal; a 7 % tint on hover.
pub fn ghost(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.add(Button::new(RichText::new(text).color(p.accent_text)).frame_when_inactive(false))
}

/// Text-only button in neutral: Kill, Remove, Stop, and other actions
/// that should not invite a click.
pub fn ghost_muted(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.add(Button::new(RichText::new(text).color(p.n700)).frame_when_inactive(false))
}

/// Text in the semibold face at body size.
#[must_use]
pub fn strong_text(text: impl Into<String>) -> RichText {
    RichText::new(text).text_style(strong())
}

/// Text in the 13 px meta size, neutral-600 unless recolored.
#[must_use]
pub fn meta_text(ui: &Ui, text: impl Into<String>) -> RichText {
    RichText::new(text)
        .text_style(meta())
        .color(palette(ui).n600)
}

/// A monospace path or command in neutral-600.
#[must_use]
pub fn mono_text(ui: &Ui, text: impl Into<String>) -> RichText {
    RichText::new(text).monospace().color(palette(ui).n600)
}

/// The `Frame` of a surface-filled block: cards, response blocks,
/// the preview pane. In dark the fill is the edge; light's steps are too
/// close for that, so it adds a 1 px border. The fill is the `Ui`'s
/// `faint_bg_color`, which is `surface` except inside a light pane
/// ([`on_pane`]), where it is `raised`.
pub fn surface(ui: &Ui) -> egui::Frame {
    surface_frame(palette(ui), ui.visuals().faint_bg_color)
}

/// The border round one item on the items card. Stroke only: a `surface`
/// fill on the dark card's `surface` would not show.
pub fn item_card(ui: &Ui) -> egui::Frame {
    let p = palette(ui);
    let stroke = if p.dark { p.hairline() } else { block_edge(p) };
    egui::Frame::new()
        .stroke(stroke)
        .corner_radius(6)
        .inner_margin(super::GAP)
}

fn surface_frame(p: &Palette, fill: Color32) -> egui::Frame {
    let frame = egui::Frame::new().fill(fill).corner_radius(6);
    if p.dark {
        frame
    } else {
        frame.stroke(block_edge(p))
    }
}

/// The border a filled block draws: light's opaque `edge`, none in dark.
#[must_use]
pub fn block_edge(p: &Palette) -> Stroke {
    if p.dark {
        Stroke::NONE
    } else {
        Stroke::new(1.0, p.edge)
    }
}

/// Style a pane's `Ui` so the blocks and inputs drawn in it step up to
/// `raised`: in light the pane is `surface`, and a `surface` block on it
/// would vanish. A `Ui`'s style is inherited by its children and dropped
/// with it, so this reaches only what the pane draws.
pub fn on_pane(ui: &mut Ui) {
    let p = palette(ui);
    let v = ui.visuals_mut();
    v.faint_bg_color = p.raised;
    v.extreme_bg_color = p.raised;
    v.text_edit_bg_color = Some(p.raised);
}

/// Draw a 1 px dashed rectangle outline, for the "+ New session" cell.
pub fn dashed_rect(ui: &Ui, rect: egui::Rect, color: Color32) {
    let stroke = Stroke::new(1.0, color);
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    for i in 0..4 {
        ui.painter().add(egui::Shape::dashed_line(
            &[corners[i], corners[(i + 1) % 4]],
            stroke,
            4.0,
            3.0,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{Color32, DARK, LIGHT, Palette, Stroke, disabled_primary, surface_frame};

    fn linear(c: u8) -> f64 {
        let c = f64::from(c) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    /// WCAG 2.x relative luminance.
    fn luminance(c: Color32) -> f64 {
        0.2126 * linear(c.r()) + 0.7152 * linear(c.g()) + 0.0722 * linear(c.b())
    }

    /// WCAG 2.x contrast ratio, always at least 1.
    fn ratio(a: Color32, b: Color32) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    /// CIE Lab under D65.
    fn lab(color: Color32) -> [f64; 3] {
        let rgb = [linear(color.r()), linear(color.g()), linear(color.b())];
        let row = |m: [f64; 3]| m[0] * rgb[0] + m[1] * rgb[1] + m[2] * rgb[2];
        let x = row([0.4124, 0.3576, 0.1805]) / 0.95047;
        let y = row([0.2126, 0.7152, 0.0722]);
        let z = row([0.0193, 0.1192, 0.9505]) / 1.08883;
        let curve = |t: f64| {
            if t > 216.0 / 24389.0 {
                t.cbrt()
            } else {
                (24389.0 / 27.0 * t + 16.0) / 116.0
            }
        };
        let (fx, fy, fz) = (curve(x), curve(y), curve(z));
        [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
    }

    /// CIE76 colour difference.
    fn delta_e(a: Color32, b: Color32) -> f64 {
        let (a, b) = (lab(a), lab(b));
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }

    fn hex(c: Color32) -> u32 {
        u32::from_be_bytes([0, c.r(), c.g(), c.b()])
    }

    #[track_caller]
    fn at_least(what: &str, value: f64, floor: f64) {
        assert!(value >= floor, "{what}: {value:.2} is below {floor}");
    }

    #[test]
    fn dark_tokens_are_pinned() {
        let Palette {
            dark,
            bg,
            surface,
            raised,
            pane,
            edge,
            text,
            accent,
            on_accent,
            accent_text,
            accent_soft,
            accent_fill,
            accent_on_fill,
            accent_2,
            accent_2_text,
            n300,
            n400,
            n500,
            n600,
            n700,
            n800,
            code_fill,
            code_text,
            diff_add,
            diff_add_word,
            diff_del,
            diff_del_word,
        } = DARK;
        assert!(dark);
        let pinned = [
            (bg, 0x11171e),
            (surface, 0x1d252e),
            (raised, 0x26323d),
            (pane, 0x151d25),
            (edge, 0x34414d),
            (text, 0xe9f0f5),
            (accent, 0x5ddac0),
            (on_accent, 0x0b2422),
            (accent_text, 0x74e1cb),
            (accent_soft, 0x97ecdc),
            (accent_fill, 0x143d3c),
            (accent_on_fill, 0xdffbf5),
            (accent_2, 0xff856f),
            (accent_2_text, 0xff9b85),
            (n300, 0x33414d),
            (n400, 0x566773),
            (n500, 0x8191a0),
            (n600, 0xa1b1bf),
            (n700, 0xbeccd6),
            (n800, 0xd8e2ea),
            (code_fill, 0x0e141a),
            (code_text, 0xe9f0f5),
            (diff_add, 0x1f3326),
            (diff_add_word, 0x2f5a3b),
            (diff_del, 0x3d2226),
            (diff_del_word, 0x6e3139),
        ];
        for (i, (color, want)) in pinned.into_iter().enumerate() {
            assert_eq!(hex(color), want, "dark token {i} moved");
        }
        for p in [DARK, LIGHT] {
            at_least("primary button", ratio(p.on_accent, p.accent), 4.5);
            let (fill, label) = disabled_primary(&p);
            at_least("disabled primary label", ratio(label, fill), 4.5);
            at_least("waiting, lit", ratio(p.accent_2_text, p.accent_fill), 4.5);
            for ground in [p.bg, p.pane, p.surface, p.raised] {
                for ink in [p.text, p.n600, p.accent_text, p.accent_2_text] {
                    at_least("interface text", ratio(ink, ground), 4.5);
                }
            }
        }
        // Dark blocks have no border: the fill is the edge.
        assert_eq!(surface_frame(&DARK, DARK.surface).stroke, Stroke::NONE);
        assert_eq!(
            surface_frame(&LIGHT, LIGHT.surface).stroke,
            Stroke::new(1.0, LIGHT.edge)
        );
    }

    /// Draws a disabled `primary` and returns the fills of the rectangles
    /// and the colours of the text it painted.
    fn painted_disabled_primary(theme: egui::Theme) -> (Vec<Color32>, Vec<Color32>) {
        let ctx = egui::Context::default();
        ctx.set_theme(theme);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(300.0, 200.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui.add_enabled_ui(false, |ui| super::primary(ui, "Send"));
        });
        output.textures_delta.clear();
        let (mut fills, mut inks) = (Vec::new(), Vec::new());
        for clipped in &output.shapes {
            let mut stack = vec![&clipped.shape];
            while let Some(shape) = stack.pop() {
                match shape {
                    egui::Shape::Vec(shapes) => stack.extend(shapes),
                    egui::Shape::Rect(rect) => fills.push(rect.fill),
                    egui::Shape::Text(text) => {
                        inks.extend(text.galley.job.sections.iter().map(|s| s.format.color));
                    }
                    _ => {}
                }
            }
        }
        (fills, inks)
    }

    #[test]
    fn a_disabled_primary_button_is_painted_at_full_opacity() {
        for (theme, p) in [(egui::Theme::Dark, DARK), (egui::Theme::Light, LIGHT)] {
            let (want_fill, want_label) = disabled_primary(&p);
            let (fills, inks) = painted_disabled_primary(theme);
            assert!(fills.contains(&want_fill), "{theme:?}: fills {fills:?}");
            assert!(inks.contains(&want_label), "{theme:?}: inks {inks:?}");
        }
    }

    #[test]
    fn light_contrasts_hold() {
        let p = LIGHT;
        assert!(!p.dark);
        let grounds = [("bg", p.bg), ("surface", p.surface), ("raised", p.raised)];
        let texts = [
            ("text", p.text),
            ("n700", p.n700),
            ("n600", p.n600),
            ("accent_text", p.accent_text),
            ("accent_2_text", p.accent_2_text),
        ];
        for (g, ground) in grounds {
            for (t, color) in texts {
                at_least(&format!("{t} on {g}"), ratio(color, ground), 4.5);
            }
        }
        at_least(
            "accent_on_fill on accent_fill",
            ratio(p.accent_on_fill, p.accent_fill),
            4.5,
        );
        at_least("text on accent_fill", ratio(p.text, p.accent_fill), 4.5);
        // Not AA for 13 px text, but no worse than the label it replaces
        // (the old light `bg`, f3f2f2, on `accent`).
        at_least(
            "on_accent on accent",
            ratio(p.on_accent, p.accent),
            ratio(crate::ui::theme::rgb(0xf3f2f2), p.accent),
        );

        // The surface step is at least dark's (about 1.18:1, 6.3 L*),
        // computed here so it follows dark if dark ever moves.
        let (dark_ratio, dark_l) = (
            ratio(DARK.surface, DARK.bg),
            lab(DARK.surface)[0] - lab(DARK.bg)[0],
        );
        at_least("surface over bg", ratio(p.surface, p.bg), dark_ratio);
        at_least(
            "surface over bg, L*",
            lab(p.surface)[0] - lab(p.bg)[0],
            dark_l,
        );
        at_least("raised over surface", ratio(p.raised, p.surface), 1.05);
        at_least("pane over bg", ratio(p.pane, p.bg), dark_ratio);

        // The user-turn fill is told from the grounds by colour, not by
        // lightness: a fill lying between `bg` and `surface`, which are
        // only 1.21:1 apart, cannot be 1.10:1 from both, so the bar is a
        // CIE76 difference a reader sees as a different colour.
        for (g, ground) in grounds {
            at_least(
                &format!("accent_fill from {g} (ΔE)"),
                delta_e(p.accent_fill, ground),
                12.0,
            );
        }

        // Borders and outlines that must show on the ground they sit on.
        at_least("edge on bg", ratio(p.edge, p.bg), 1.4);
        at_least("edge on surface", ratio(p.edge, p.surface), 1.4);
        at_least("n300 outline on bg", ratio(p.n300, p.bg), 1.3);
    }
}
