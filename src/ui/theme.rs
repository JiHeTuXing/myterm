//! Design tokens: the colours, spacing and shapes every panel shares.
//!
//! Widgets are not supposed to invent a colour of their own. They ask for the
//! accent, the hairline or the muted label, so that the window reads as one
//! surface with a few deliberate highlights whichever theme is switched on.

use egui::style::{ScrollStyle, Selection};
use egui::ColorImage;
use egui::{
    Align, Color32, Context, CornerRadius, FontId, Frame, Id, Image, Margin, Rect, Response, Sense,
    Shadow, Spacing, Stroke, StrokeKind, Style, TextEdit, TextStyle, TextureHandle, TextureOptions,
    Theme as EguiTheme, ThemePreference, Ui, Vec2, Visuals, WidgetText,
};

use crate::config::{Palette, Theme};

/// Everything a frame is painted with.
#[derive(Clone, Copy, Debug)]
pub struct Tokens {
    /// True when light text sits on dark surfaces.
    pub dark: bool,
    /// Panels, bars and the window behind them.
    pub surface: Color32,
    /// Cards, windows and popups: anything raised above the surface.
    pub raised: Color32,
    /// Recessed: text boxes and the terminal well.
    pub well: Color32,
    /// The hairline around a widget.
    pub border: Color32,
    /// The hairline that means "the pointer is here".
    pub border_strong: Color32,
    /// A button face at rest.
    pub button: Color32,
    /// A button face under the pointer.
    pub button_hover: Color32,
    /// A button face while pressed, and the inside of an open menu.
    pub button_active: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    /// The accent at rest: selection fills and the tab on screen.
    pub accent_dim: Color32,
    pub good: Color32,
    pub warn: Color32,
    pub bad: Color32,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// The cyan of the `>` in the picture's `SSH>_` - `(37, 199, 246)`, the mean of
/// the glyph. It is the one loud colour the icon owns, so it is the one loud
/// colour the interface owns too. Text on it is the navy of the tile it was
/// lit by, which is also what the picture does with it.
const PROMPT: Color32 = rgb(0x25, 0xc7, 0xf6);
/// The green, amber and red of the three dots on the terminal in the picture -
/// `(2, 224, 81)`, `(246, 196, 48)`, `(246, 65, 82)` - each brought back from a
/// painted dot to a colour a whole line of text can be set in.
const LIVE: Color32 = rgb(0x35, 0xd0, 0x7a);
const BUSY: Color32 = rgb(0xef, 0xc1, 0x3c);
const BROKEN: Color32 = rgb(0xf2, 0x62, 0x6c);
/// A label sitting on [`PROMPT`] itself - a primary button, say - is the navy
/// of the tile the cyan is lit by, which is what the picture does with it.
const ON_PROMPT: Color32 = rgb(0x06, 0x20, 0x2e);
/// The same three for a light ground, where the dark-ground set would glare.
const LIVE_LIGHT: Color32 = rgb(0x15, 0x74, 0x45);
const BUSY_LIGHT: Color32 = rgb(0x83, 0x5d, 0x10);
const BROKEN_LIGHT: Color32 = rgb(0xc0, 0x32, 0x3e);
/// `BROKEN` lifted for a mid-grey ground, where the navy-tuned red reads short.
const BROKEN_PLAIN: Color32 = rgb(0xff, 0x7a, 0x82);

/// The colours of `assets/icon.png`, measured off the picture rather than
/// invented beside it, so that the window and the tile in the taskbar are the
/// same design. The icon is a dark navy tile; the prompt is cyan; and three
/// dots - red, amber, green - are the only traffic lights in the interface.
///
/// The tile's own body, `(9, 17, 30)` to `(12, 22, 38)`, is [`well`]: the
/// terminal well and the text boxes are the tile. What the app raises above it
/// steps up from there, and the bevel that catches the light along the tile's
/// top-left - `(80, 107, 153)`, `(119, 151, 199)` - is what a hairline and
/// secondary text are made of. The named colours below are those, held back a
/// little: a dot in a picture only has to survive next to navy, while a word of
/// it has to survive a whole line, and a hairline has to survive being one
/// pixel wide on a monitor that is not the one it was drawn on.
///
/// Midnight is the look built out of them. Dark and Light keep egui's familiar
/// greys but borrow the same accent and shapes, so a window of either still
/// belongs to the same family.
///
/// [`well`]: Tokens::well
/// Everything a look is built from: one ground, one accent, one measure of
/// contrast.
///
/// The nine themes this replaced each listed all eighteen token colours in
/// full, so every one of them had to be re-checked by hand whenever a new
/// token appeared, and four of the nine were the same design at different
/// brightnesses. A [`Base`] is the part that is actually shared: a surface and
/// the five steps that climb from it. A look is a base plus the handful of
/// colours that make it recognisable.
///
/// The steps are derived, not written out, because they only ever move in one
/// direction - away from the ground for things that come forward, toward it
/// for things that sink in - and a theme that gets that wrong is a theme whose
/// borders are invisible or whose text boxes glow.
#[derive(Clone, Copy, Debug)]
struct Base {
    dark: bool,
    /// Panels, bars and the window behind them.
    surface: Color32,
    /// Body text.
    text: Color32,
    /// Secondary text and hairlines.
    muted: Color32,
    accent: Color32,
}

impl Base {
    /// Mix `a` toward `b`. Used for every derived step, so the ramps are
    /// consistent within a look and cannot drift apart.
    fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
        let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t.clamp(0.0, 1.0)).round() as u8;
        Color32::from_rgb(
            l(a.r(), b.r()),
            l(a.g(), b.g()),
            l(a.b(), b.b()),
        )
    }

    /// A step toward white.
    ///
    /// Only meaningful on a dark ground, and only used there: on paper the
    /// surface is already within a few points of white, so "raised" is a step
    /// *toward the ink* instead - see `toward_ink`, which is where the light
    /// half of that lives.
    fn lift(self, t: f32) -> Color32 {
        Self::mix(self.surface, Color32::WHITE, t)
    }

    /// A step toward white on a dark ground, and toward the ink on a light one.
    ///
    /// On paper the surface is already within a few points of white, so lifting
    /// it further changes nothing measurable - the hairline was 1.02:1 against
    /// its own panel. What reads as "raised" on a light ground is not brighter,
    /// it is *cleaner*: the panel is slightly tinted and the card is pure
    /// paper, which is the contrast the eye actually sees.
    fn toward_ink(self, t: f32) -> Color32 {
        if self.dark {
            Self::mix(self.surface, Color32::WHITE, t)
        } else {
            Self::mix(self.surface, self.text, t)
        }
    }

    /// A step away from the ambient light: what a recessed surface becomes.
    ///
    /// On paper the surface is already near white, so the recess is a tint
    /// rather than a shadow - the well keeps the light ground but loses a
    /// little of its brightness.
    fn sink(self, t: f32) -> Color32 {
        if self.dark {
            Self::mix(self.surface, Color32::BLACK, t)
        } else {
            Self::mix(self.surface, self.text, t * 0.35)
        }
    }

    /// How far the recessed end sits below the surface.
    ///
    /// Solved rather than fixed, because a fraction of a very dark surface
    /// produces almost no absolute change: 22% of Retro's `#14110c` moved it
    /// two points, which is 1.03:1 and invisible, while the same 22% of
    /// Modern's navy moved it nine. The target is a ratio, and the fraction is
    /// whatever reaches it - with a floor so a light ground still shows an
    /// edge without the well going grey.
    fn well_step(self) -> f32 {
        // A light ground asks for less: the same ratio costs more absolute
        // darkening down there, which then eats the contrast the status lights
        // need against the well. 1.07 on paper is as visible as 1.09 on navy.
        let (mut step, target) = if self.dark { (0.22, 1.09) } else { (0.05, 1.07) };
        for _ in 0..24 {
            let well = self.sink(step);
            if contrast(self.surface, well) >= target || step >= 0.9 {
                break;
            }
            step += if self.dark { 0.04 } else { 0.015 };
        }
        step
    }

    fn raised(self) -> Color32 {
        if self.dark {
            self.lift(0.07)
        } else {
            // Step up to paper, not past it.
            Self::mix(self.surface, Color32::WHITE, 0.85)
        }
    }

    fn border(self) -> Color32 {
        self.toward_ink(if self.dark { 0.16 } else { 0.14 })
    }

    fn border_strong(self) -> Color32 {
        self.toward_ink(if self.dark { 0.34 } else { 0.30 })
    }

    fn button(self) -> Color32 {
        self.toward_ink(if self.dark { 0.13 } else { 0.04 })
    }

    /// The face under the pointer.
    ///
    /// Deliberately a small step. A hover fill exists to say "the pointer is
    /// here", and the muted label on top of it has to stay readable: at 0.21
    /// toward white, secondary text fell to 3.7:1, and at 0.29 the pressed
    /// face took it to 2.8:1 - well under the 4.5 the rest of the file holds
    /// itself to. 0.10/0.15 reads as a clear change and keeps the text legal.
    fn button_hover(self) -> Color32 {
        self.toward_ink(if self.dark { 0.10 } else { 0.08 })
    }

    fn button_active(self) -> Color32 {
        self.toward_ink(if self.dark { 0.15 } else { 0.13 })
    }

    /// The status lights, darkened on a light ground so they stay legible.
    ///
    /// A dark ground gets the bright ones. Plain's ground is lighter than the
    /// navy the bright red was picked against, which left it at 4.05:1 - just
    /// under what a sentence of error text needs - so that look asks for its
    /// own red.
    fn lights(self) -> (Color32, Color32, Color32) {
        if !self.dark {
            (LIVE_LIGHT, BUSY_LIGHT, BROKEN_LIGHT)
        } else if self.surface.r() > 0x18 {
            (LIVE, BUSY, BROKEN_PLAIN)
        } else {
            (LIVE, BUSY, BROKEN)
        }
    }
}

/// The four looks myterm ships.
///
/// Four, not nine, and each one is complete: a look fixes its own ground, its
/// own accent and its own terminal palette, so there is no way to pair a light
/// interface with a dark terminal. The three personality styles the user asked
/// for are here - plain, modern, retro - plus the brand look the icon was drawn
/// from.
pub fn tokens(theme: Theme) -> Tokens {
    match theme {
        // -- Plain -----------------------------------------------------------
        // iTerm2's default, essentially: neutral greys, a blue accent, no
        // tint in the chrome. Nothing draws attention to itself.
        Theme::Plain => {
            let base = Base {
                dark: true,
                surface: rgb(0x1c, 0x1c, 0x1e),
                text: rgb(0xd8, 0xd8, 0xdc),
                // Light enough to clear 4.5:1 on `raised`, which is where
                // secondary labels actually live.
                muted: rgb(0xac, 0xac, 0xb6),
                accent: rgb(0x6c, 0xb4, 0xf2),
            };
            finish(base, base.accent)
        }

        // -- Modern ----------------------------------------------------------
        // Deep navy with a cyan accent: the colour of the application icon,
        // and the look the project has shipped since the first release. The
        // accent is the prompt cyan from the tile.
        Theme::Modern => {
            let base = Base {
                dark: true,
                surface: rgb(0x12, 0x1c, 0x2a),
                text: rgb(0xe6, 0xef, 0xf8),
                muted: rgb(0x96, 0xac, 0xc8),
                accent: PROMPT,
            };
            finish(base, PROMPT)
        }

        // -- Retro -----------------------------------------------------------
        // Warm paper with amber ink, after a phosphor terminal seen through a
        // smudge of dust. Deliberately low contrast: it should feel like 1983
        // rather than like a dark theme with a filter over it.
        Theme::Retro => {
            let base = Base {
                dark: true,
                surface: rgb(0x14, 0x11, 0x0c),
                text: rgb(0xe8, 0xc8, 0x84),
                muted: rgb(0xb4, 0x9a, 0x66),
                accent: rgb(0xf0, 0xa8, 0x30),
            };
            finish(base, base.accent)
        }

        // -- Paper -----------------------------------------------------------
        // Warm paper, graphite ink and a muted teal accent. The card stays
        // nearly white, while the chrome and recessed fields carry the tint.
        Theme::Paper => {
            let base = Base {
                dark: false,
                surface: rgb(0xf3, 0xf0, 0xea),
                text: rgb(0x2b, 0x2a, 0x27),
                muted: rgb(0x58, 0x56, 0x50),
                accent: rgb(0x2f, 0x62, 0x5c),
            };
            finish(base, base.accent)
        }
    }
}

/// Turn a base into the full token set.
fn finish(base: Base, accent: Color32) -> Tokens {
    let (good, warn, bad) = base.lights();
    Tokens {
        dark: base.dark,
        surface: base.surface,
        raised: base.raised(),
        well: base.sink(base.well_step()),
        border: base.border(),
        border_strong: base.border_strong(),
        button: base.button(),
        button_hover: base.button_hover(),
        button_active: base.button_active(),
        text: base.text,
        muted: base.muted,
        accent,
        // The accent at rest: a wash of it over the surface, for selection
        // fills and the tab on screen.
        accent_dim: Base::mix(base.surface, accent, if base.dark { 0.22 } else { 0.16 }),
        good,
        warn,
        bad,
    }
}

/// Dress the context with a theme. Idempotent: every field is written from
/// scratch, so switching themes never leaves paint from the previous one.
pub fn apply(ctx: &Context, theme: Theme, _palette: &Palette, mono: f32) {
    // The palette is still passed because every caller has one and the
    // terminal needs it; the interface itself no longer reads it, since a
    // look now fixes its own colours.
    // egui's default theme sync calls winit's DarkMode_Explorer override,
    // which can leave Win10 caption text and buttons unreadable after
    // activation. `ui::windows_caption` colours the caption through DWM instead.
    #[cfg(target_os = "windows")]
    ctx.options_mut(|options| options.sync_window_theme = false);

    let t = tokens(theme);
    let egui_theme = if t.dark {
        EguiTheme::Dark
    } else {
        EguiTheme::Light
    };
    ctx.set_theme(if t.dark {
        ThemePreference::Dark
    } else {
        ThemePreference::Light
    });
    // A complete style is built once and installed into both slots.
    //
    // `global_style_mut` writes whichever slot `theme_preference` currently
    // selects, which is not necessarily the one being installed: on a desktop
    // whose system theme is dark, a light look ran `set_theme`, and the global
    // write landed in the dark slot instead. The panels kept egui's default
    // grey while the dialogs - which read the same style through a different
    // path - were painted correctly.
    //
    // `set_style_of` puts the whole `Style` into a named slot regardless of
    // which is active, so the order against `set_theme` stops mattering.
    let mut style = (*ctx.style_of(egui_theme)).clone();
    dress(&mut style, theme, &t, mono);
    ctx.set_style_of(EguiTheme::Dark, style.clone());
    ctx.set_style_of(EguiTheme::Light, style);
}

/// The complete style for a look, for a caller that wants to install it on a
/// `Ui` rather than on the context.
pub fn style_for(theme: Theme, mono: f32) -> Style {
    let t = tokens(theme);
    // Built from egui's own default for the right brightness, not from
    // `Style::default()`: that is an empty shell whose `Spacing` and widget
    // sizes are not the ones egui lays out with, and painting the whole window
    // through it collapsed the panels.
    let base = if t.dark {
        Style {
            visuals: Visuals::dark(),
            ..Style::default()
        }
    } else {
        Style {
            visuals: Visuals::light(),
            ..Style::default()
        }
    };
    let mut style = base;
    dress(&mut style, theme, &t, mono);
    style
}

fn dress(style: &mut Style, theme: Theme, t: &Tokens, mono: f32) {
    // Brightness comes from the tokens, so a theme cannot disagree with itself
    // about whether it is a dark one.
    let mut visuals = if t.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    // What is left of a look after its colours: how round its corners are and
    // how much air its controls are given. This is the part that makes four
    // colour schemes read as four designs rather than four recolourings.
    match theme {
        // Sharp and dense: a terminal emulator, not an app with a terminal in
        // it. Corners barely rounded, controls tight.
        Theme::Plain => {
            visuals.window_corner_radius = CornerRadius::same(4);
            visuals.menu_corner_radius = CornerRadius::same(3);
        }
        // The house look: generous rounding, comfortable controls.
        Theme::Modern => {
            visuals.window_corner_radius = CornerRadius::same(11);
            visuals.menu_corner_radius = CornerRadius::same(8);
        }
        // Reads as hardware: almost square, like a bezel.
        Theme::Retro => {
            visuals.window_corner_radius = CornerRadius::same(2);
            visuals.menu_corner_radius = CornerRadius::same(2);
        }
        // Softer than Modern, to match the low contrast of paper.
        Theme::Paper => {
            visuals.window_corner_radius = CornerRadius::same(9);
            visuals.menu_corner_radius = CornerRadius::same(7);
        }
    }
    paint(&mut visuals, t);
    remember(*t);
    style.visuals = visuals;
    style.spacing = spacing();
    style.text_styles = [
        (TextStyle::Small, FontId::proportional(11.0)),
        (TextStyle::Body, FontId::proportional(13.0)),
        (TextStyle::Button, FontId::proportional(13.0)),
        (TextStyle::Heading, FontId::proportional(21.0)),
        (TextStyle::Monospace, FontId::monospace(mono)),
    ]
    .into_iter()
    .collect();
    style.compact_menu_style = false;
    style.interaction.tooltip_delay = 0.35;
}

fn paint(v: &mut Visuals, t: &Tokens) {
    v.dark_mode = t.dark;
    v.override_text_color = Some(t.text);
    v.weak_text_color = Some(t.muted);
    v.panel_fill = t.surface;
    v.window_fill = t.raised;
    v.extreme_bg_color = t.well;
    v.text_edit_bg_color = Some(t.well);
    v.code_bg_color = t.well;
    v.faint_bg_color = if t.dark {
        Color32::from_white_alpha(7)
    } else {
        Color32::from_black_alpha(9)
    };
    v.hyperlink_color = t.accent;
    v.warn_fg_color = t.warn;
    v.error_fg_color = t.bad;
    // egui paints three things out of `selection.stroke`: the text caret, the
    // glyphs of a selected run, and the outline of a focused field. All three
    // are drawn on a well or on `accent_dim`, never on the accent itself, so
    // the stroke is the accent and the label colour for a filled button comes
    // from [`on_accent`] instead.
    v.selection = Selection {
        bg_fill: t.accent_dim,
        stroke: Stroke::new(1.0, t.accent),
    };

    // The corner radii are set by `dress`, per look, before this runs. Writing
    // them here as well meant every theme was drawn with Modern's 11/9 and the
    // per-look shapes in `dress` were dead code - which is why four colour
    // schemes still read as four recolourings rather than four designs.
    v.window_stroke = Stroke::new(1.0, t.border);
    v.window_shadow = shadow(4, 26, if t.dark { 110 } else { 42 });
    v.popup_shadow = shadow(2, 14, if t.dark { 110 } else { 32 });
    v.button_frame = true;
    v.collapsing_header_frame = true;
    v.striped = true;
    v.slider_trailing_fill = true;
    v.indent_has_left_vline = false;

    // Widgets follow the look's own shape rather than a fixed 7: on Retro's
    // square tile a 7-point button looks like a Modern button that lost its
    // way, and on Modern's soft one a 2-point button does the same.
    let radius = CornerRadius::same(v.window_corner_radius.nw.saturating_sub(4).max(2));
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = t.raised;
    w.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    w.noninteractive.bg_stroke = Stroke::new(1.0, t.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, t.text);
    w.noninteractive.corner_radius = radius;

    w.inactive.bg_fill = t.button;
    w.inactive.weak_bg_fill = t.button;
    w.inactive.bg_stroke = Stroke::new(1.0, t.border);
    w.inactive.fg_stroke = Stroke::new(1.0, t.text);
    w.inactive.corner_radius = radius;
    w.inactive.expansion = 0.0;

    w.hovered.bg_fill = t.button_hover;
    w.hovered.weak_bg_fill = t.button_hover;
    w.hovered.bg_stroke = Stroke::new(1.0, t.border_strong);
    w.hovered.fg_stroke = Stroke::new(1.0, t.text);
    w.hovered.corner_radius = radius;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = t.button_active;
    w.active.weak_bg_fill = t.button_active;
    w.active.bg_stroke = Stroke::new(1.0, t.accent);
    w.active.fg_stroke = Stroke::new(1.0, t.text);
    w.active.corner_radius = radius;
    w.active.expansion = 0.0;

    // An open menu is lifted, not pressed.
    //
    // This used to copy the whole pressed state and then replace only
    // `weak_bg_fill`, which left `bg_fill` and the accent `bg_stroke` behind:
    // combo boxes and window title bands - both read from `open` - wore a
    // saturated focus ring they had no reason to have. Built field by field so
    // nothing is inherited by accident, and the lift is only applied on a dark
    // ground, where there is room above the surface for one; on paper
    // `linear_multiply(1.08)` clipped to pure white.
    w.open.bg_fill = t.raised;
    w.open.weak_bg_fill = if t.dark {
        t.raised.linear_multiply(1.08)
    } else {
        t.raised
    };
    w.open.bg_stroke = Stroke::new(1.0, t.border);
    w.open.fg_stroke = Stroke::new(1.0, t.text);
    w.open.corner_radius = radius;
    w.open.expansion = 0.0;
}

fn shadow(offset: i8, blur: u8, opacity: u8) -> Shadow {
    Shadow {
        offset: [0, offset],
        blur,
        spread: 0,
        color: Color32::from_black_alpha(opacity),
    }
}

fn spacing() -> Spacing {
    Spacing {
        item_spacing: Vec2::new(8.0, 6.0),
        window_margin: Margin::same(14),
        menu_margin: Margin::symmetric(6, 6),
        button_padding: Vec2::new(11.0, 5.0),
        interact_size: Vec2::new(32.0, 23.0),
        icon_width: 15.0,
        icon_width_inner: 9.0,
        icon_spacing: 6.0,
        indent: 16.0,
        slider_width: 96.0,
        combo_width: 120.0,
        text_edit_width: 140.0,
        tooltip_width: 460.0,
        menu_width: 260.0,
        scroll: ScrollStyle {
            floating: true,
            bar_width: 8.0,
            handle_min_length: 26.0,
            // `floating()` turns this on, which paints the handle with the
            // widget *text* colour: an 8-pixel near-black bar on Paper and a
            // near-white one on the dark looks. The handle should be a step of
            // the surface, not a line of ink, so take the button fills instead
            // (rest, hover and drag all differ already).
            foreground_color: false,
            ..Default::default()
        },
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Shared looks
// ---------------------------------------------------------------------------

/// The colour that means "this one".
pub fn accent(ui: &Ui) -> Color32 {
    ui.visuals().hyperlink_color
}

/// The accent at rest: selection fills and the tab on screen.
pub fn accent_dim(ui: &Ui) -> Color32 {
    ui.visuals().selection.bg_fill
}

/// The colour a label gets when the accent is behind it rather than on it.
pub fn on_accent(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        ON_PROMPT
    } else {
        Color32::WHITE
    }
}

/// The hairline colour for this theme.
pub fn border(ui: &Ui) -> Color32 {
    ui.visuals().widgets.noninteractive.bg_stroke.color
}

/// The colour for secondary text.
pub fn muted(ui: &Ui) -> Color32 {
    let v = ui.visuals();
    v.weak_text_color.unwrap_or(v.text_color())
}

/// The four state colours: live, busy, broken, stopped.
pub fn tones(_ui: &Ui) -> (Color32, Color32, Color32, Color32) {
    // From the tokens, not from the constants.
    //
    // This used to re-derive the three lights from `dark_mode` alone, which
    // cannot see that Plain's ground is light enough to need a brighter red.
    // The result was one look shipping two different "broken" reds: the one
    // egui painted from `error_fg_color` and the one this returned for status
    // text and the host-key warning - and the second failed the 4.5:1 bar the
    // rest of the file enforces.
    let t = current();
    (t.good, t.warn, t.bad, t.muted)
}
thread_local! {
    /// The tokens of the look currently dressed, so helpers that only get a
    /// `Ui` - `tones`, `accent`, `muted` - read the same values the palette was
    /// built from instead of re-deriving them from `dark_mode`.
    static CURRENT: std::cell::Cell<Option<Tokens>> = const { std::cell::Cell::new(None) };
}

fn remember(t: Tokens) {
    CURRENT.with(|slot| slot.set(Some(t)));
}

/// The look in force, or the default if nothing has been dressed yet.
fn current() -> Tokens {
    CURRENT
        .with(|slot| slot.get())
        .unwrap_or_else(|| tokens(Theme::default()))
}

/// WCAG relative luminance, in the range a contrast ratio is computed from.
fn luminance(c: Color32) -> f32 {
    let to_linear = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * to_linear(c.r()) + 0.7152 * to_linear(c.g()) + 0.0722 * to_linear(c.b())
}

/// The contrast ratio between two colours, 1.0 to 21.0.
pub fn contrast(a: Color32, b: Color32) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// The colour a disabled or resting glyph should use.
pub fn faint(ui: &Ui) -> Color32 {
    ui.visuals().widgets.inactive.fg_stroke.color
}

/// A raised panel with a hairline: the box everything else sits in.
pub fn card(ui: &Ui) -> Frame {
    card_with(ui, 12)
}

/// A raised panel with a chosen inner margin.
pub fn card_with(ui: &Ui, margin: i8) -> Frame {
    let v = ui.visuals();
    Frame::new()
        .fill(v.window_fill)
        .stroke((1.0, v.widgets.noninteractive.bg_stroke.color))
        .corner_radius(v.window_corner_radius)
        .inner_margin(Margin::same(margin))
}

/// A title band that matches the window it sits on.
///
/// egui fills a window's title with `widgets.open.weak_bg_fill`, which is the
/// pressed-button colour - a saturated blue stripe across every dialog. A title
/// is a label, not a pressed button, so every dialog here passes this frame
/// instead: the same raised surface, a hairline along the bottom edge, and
/// nothing that competes with the content.
pub fn title_frame(ui: &Ui) -> Frame {
    let v = ui.visuals();
    Frame::new()
        .fill(v.window_fill)
        .stroke(Stroke::new(1.0, v.widgets.noninteractive.bg_stroke.color))
        .corner_radius(CornerRadius {
            nw: v.window_corner_radius.nw,
            ne: v.window_corner_radius.ne,
            sw: 0,
            se: 0,
        })
        .inner_margin(Margin::symmetric(12, 8))
}

/// The frame for a horizontal bar: menu, toolbar, status line.
pub fn bar(ui: &Ui) -> Frame {
    let v = ui.visuals();
    Frame::new()
        .fill(v.panel_fill)
        .inner_margin(Margin::symmetric(10, 5))
}

/// Padding inside a single line field. egui gives a field 2 px above and below
/// the text, which makes a whole form look pinched, so fields are their own
/// little panels instead: roomy enough that the caret and the descenders fit.
const FIELD_PADDING: Margin = Margin::symmetric(8, 6);

/// The height a single line field needs at the font size in use, so a form
/// still lines up when the user turns the text bigger.
#[must_use]
pub fn field_height(ui: &Ui) -> f32 {
    let font = ui.style().text_styles[&TextStyle::Body].clone();
    // Asking for the row height is what puts the atlas to work, so it wants
    // the mutable handle.
    ui.ctx().fonts_mut(|fonts| fonts.row_height(&font)) + 2.0 * FIELD_PADDING.top as f32
}

/// A single line field with the app padding, its text centred in it.
pub fn field<'buffer, B: egui::text_edit::TextBuffer + 'buffer>(
    text: &'buffer mut B,
) -> TextEdit<'buffer> {
    TextEdit::singleline(text)
        .margin(FIELD_PADDING)
        .vertical_align(Align::Center)
}

/// Squeeze the space between a Chinese character and a Latin word or number.
///
/// A label like `新建 SSH 书签` is set in the proportional face, which borrows
/// its ideographs from a CJK fallback. That fallback already leaves a sliver of
/// side bearing on each glyph, so a literal space on top of it opens a hole
/// about twice the width of a normal word space - the label reads as three
/// disconnected pieces rather than one phrase. Replacing that space with a thin
/// one closes the gap without welding the words together.
///
/// Only short labels go through this: a sentence of running Chinese text wants
/// the real space, because there the boundary is being read, not glanced at.
pub fn tighten_cjk(text: &str) -> String {
    if !text.chars().any(is_cjk) {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (index, ch) in chars.iter().copied().enumerate() {
        if ch == ' ' {
            let before = index.checked_sub(1).and_then(|i| chars.get(i)).copied();
            let after = chars.get(index + 1).copied();
            let between = |a: Option<char>, b: Option<char>| match (a, b) {
                (Some(a), Some(b)) => is_cjk(a) != is_cjk(b),
                _ => false,
            };
            if between(before, after)
                && (before.is_some_and(is_latin_ish) || after.is_some_and(is_latin_ish))
            {
                // A thin space, not nothing: the words stay separate words.
                out.push('\u{2009}');
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3000..=0x303F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

fn is_latin_ish(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
}

/// A button with no face until the pointer arrives.
pub fn ghost(ui: &mut Ui, text: impl Into<WidgetText>) -> Response {
    ui.scope(|ui| {
        ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        ui.visuals_mut().widgets.inactive.bg_fill = Color32::TRANSPARENT;
        ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::NONE;
        ui.button(text)
    })
    .inner
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// The one button in a dialog that should be noticed.
pub fn primary(ui: &mut Ui, text: impl Into<WidgetText>) -> Response {
    let accent = accent(ui);
    let lift = accent.linear_multiply(1.15);
    let face = on_accent(ui);
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.override_text_color = Some(face);
        for state in [
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
        ] {
            state.weak_bg_fill = accent;
            state.bg_fill = accent;
            state.bg_stroke = Stroke::new(1.0, accent);
            state.fg_stroke = Stroke::new(1.0, face);
        }
        v.widgets.hovered.weak_bg_fill = lift;
        v.widgets.hovered.bg_fill = lift;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, lift);
        ui.button(text)
    })
    .inner
}
/// The destructive button in a confirmation dialog.
pub fn danger(ui: &mut Ui, text: impl Into<WidgetText>) -> Response {
    let ink_tone = tones(ui).2;
    // A fill built for a label, not for a line of text.
    //
    // The status red is a *text* colour: it was picked to be read as a word on
    // a panel, so it is light, and white on it is 3.12:1. A destructive
    // button needs a fill that a white label can sit on, which means the same
    // hue taken down to where white clears 4.5 - darkening rather than
    // switching the label to dark ink, which on a red is worse still (the
    // prompt navy reads 2.09:1 there).
    let bad = {
        let mut fill = ink_tone;
        while contrast(Color32::WHITE, fill) < 4.8 && fill.r() > 24 {
            fill = fill.linear_multiply(0.92);
        }
        fill
    };
    let face = Color32::WHITE;
    // Hover darkens: brightening a red moves the fill toward a white label and
    // costs the contrast the resting state was chosen for.
    let lift = bad.linear_multiply(0.88);
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.override_text_color = Some(face);
        for state in [
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
        ] {
            state.weak_bg_fill = bad;
            state.bg_fill = bad;
            state.bg_stroke = Stroke::new(1.0, bad);
            state.fg_stroke = Stroke::new(1.0, face);
        }
        v.widgets.hovered.weak_bg_fill = lift;
        v.widgets.hovered.bg_fill = lift;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, lift);
        v.widgets.active.weak_bg_fill = lift.linear_multiply(0.94);
        v.widgets.active.bg_fill = lift.linear_multiply(0.94);
        ui.button(text)
    })
    .inner
}
/// A small filled circle: the status light.
pub fn dot(ui: &mut Ui, color: Color32) {
    let size = 9.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(size, size), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), size / 2.0 - 1.0, color);
}

/// A pill used for counts and states.
pub fn badge(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) {
    let font_id = ui.style().text_styles[&TextStyle::Small].clone();
    let galley = ui.painter().layout_no_wrap(text.to_string(), font_id, fg);
    let pad = Vec2::new(7.0, 2.5);
    let size = galley.size() + pad * 2.0;
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(9), bg);
    ui.painter().galley(rect.min + pad, galley, fg);
}

/// One read-out drawn as a pill: the number is painted on top of the bar
/// rather than inside a `ProgressBar`.
///
/// A `ProgressBar` paints its label in one colour across a fill in another, so
/// every label straddled the edge where the bar turns from empty track into
/// solid accent, green, amber or red - and one of those halves was always hard
/// to read. Here the fill keeps only the state colour's hue at a low alpha and
/// the label keeps the theme's text colour, so it reads the same on both halves.
pub fn meter(ui: &mut Ui, ratio: f32, width: f32, text: String, color: Color32) -> Response {
    let foreground = ui.visuals().text_color();
    let galley = ui
        .painter()
        .layout_no_wrap(text, FontId::proportional(11.0), foreground);
    let height = 16.0;
    // A pill is never narrower than its own label: clipped digits read as a
    // wrong number rather than a truncated one.
    let size = Vec2::new(width.max(galley.size().x + 12.0), height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same((height / 2.0) as u8);
        let tint =
            |alpha: u8| Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha);
        ui.painter()
            .rect_filled(rect, radius, ui.visuals().extreme_bg_color);
        let filled = rect.width() * ratio.clamp(0.0, 1.0);
        if filled > 1.0 {
            ui.painter().rect_filled(
                Rect::from_min_size(rect.min, Vec2::new(filled, rect.height())),
                CornerRadius::same(filled.min(height / 2.0) as u8),
                tint(110),
            );
        }
        ui.painter()
            .rect_stroke(rect, radius, (1.0, tint(90)), StrokeKind::Inside);
        ui.painter()
            .galley(rect.center() - galley.size() / 2.0, galley, foreground);
    }
    response
}

/// The application tile, drawn from the same pixels as the window icon, the
/// taskbar button and the `.ico` compiled into the executable.
///
/// The about window and the welcome card used to paint a hand-made `>_` badge,
/// which quietly drifted away from the real icon every time the icon was
/// retouched. There is now one picture and everybody borrows it.
pub fn logo(ui: &mut Ui, size: f32) {
    // Generous enough to stay sharp when the window is scaled up, and painted
    // exactly once: the texture is kept on the context between frames.
    const PAINT: u32 = 128;
    let ctx = ui.ctx().clone();
    let key = Id::new("app-logo");
    let cached = ctx.data_mut(|data| data.get_temp::<TextureHandle>(key));
    let texture = cached.unwrap_or_else(|| {
        let image = ColorImage::from_rgba_unmultiplied(
            [PAINT as usize, PAINT as usize],
            &crate::icon::paint(PAINT),
        );
        let texture = ctx.load_texture("myterm-logo", image, TextureOptions::LINEAR);
        ctx.data_mut(|data| data.insert_temp(key, texture.clone()));
        texture
    });
    ui.add(
        Image::new(&texture)
            .fit_to_exact_size(Vec2::splat(size))
            .sense(Sense::hover()),
    );
}

/// A heading with an accent bar, used to break dialogs into sections.
///
/// Takes the translated text as anything string-like so a caller can pass
/// [`tl!`](crate::tl) directly; the tightening that macro does is what keeps a
/// heading like `屏幕锁定` next to `SFTP` from opening a hole.
pub fn section(ui: &mut Ui, title: impl Into<String>) {
    let (accent, text) = (accent(ui), ui.visuals().text_color());
    let title = title.into();
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(3.0, 13.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(2), accent);
        ui.label(egui::RichText::new(title).strong().size(12.5).color(text));
    });
    ui.add_space(3.0);
}

/// A segmented control: one recessed track with a highlighted choice.
///
/// Returns the index the user just picked, so callers keep a single `match`.
pub fn segmented(ui: &mut Ui, labels: &[&str], selected: usize) -> Option<usize> {
    let track = Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .stroke((1.0, border(ui)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(2);
    let mut picked = None;
    track.show(ui, |ui| {
        // Four Chinese labels do not fit a narrow settings pane in one line.
        // Wrapping keeps the control inside its frame instead of painting the
        // last choice over the border.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for (index, label) in labels.iter().enumerate() {
                if ui.selectable_label(index == selected, *label).clicked() {
                    picked = Some(index);
                }
            }
        });
    });
    picked
}

/// Raise a floating window on the frame it first appears.
///
/// A window created from a keyboard shortcut is not raised by egui: only a
/// click moves an area to the top. The window was therefore painted over the
/// terminal while the terminal stayed the top layer, so Escape - and the layer
/// test in [`escape_closes`] - went to the shell instead of the dialog the user
/// had just opened. The marker is forgotten on close (see [`forget_window`]),
/// so reopening raises the window again.
pub fn raise_window_once(ctx: &egui::Context, key: &'static str, layer: egui::LayerId) {
    let id = egui::Id::new(("window-raised", key));
    if ctx.memory(|mem| mem.data.get_temp::<bool>(id) != Some(true)) {
        ctx.memory_mut(|mem| mem.data.insert_temp(id, true));
        ctx.move_to_top(layer);
        // The terminal keeps keyboard focus (and its Escape filter) when the
        // window was opened from a shortcut. Without this the dialog looked
        // active but every key, Escape included, still went to the shell.
        ctx.memory_mut(|mem| mem.request_focus(layer.id));
    }
}

/// Forget that a window has been raised, so its next opening raises it again.
pub fn forget_window(ctx: &egui::Context, key: &'static str) {
    let id = egui::Id::new(("window-raised", key));
    ctx.memory_mut(|mem| mem.data.remove::<bool>(id));
}

/// Whether Escape pressed this frame should close the window that owns `layer`.
///
/// `ui.input` is the frame's whole event list, not one widget's: read bare, an
/// Escape typed into the terminal closed whichever non-modal window happened to
/// be open behind it. A window answers Escape only when it is the top-most
/// thing of its order, which is what the user is looking at when they press it.
pub fn escape_closes(ui: &Ui, layer: egui::LayerId) -> bool {
    ui.input(|i| i.key_pressed(egui::Key::Escape))
        && ui
            .memory(|m| m.areas().top_layer_id(layer.order))
            .is_some_and(|top| top == layer)
}

/// A hairline that separates two groups of widgets.
pub fn hairline(ui: &mut Ui) {
    let color = border(ui);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, (1.0, color));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Theme;

    /// A Chinese label next to a Latin word is the case this exists for: the
    /// space becomes a thin one, and nothing else moves.
    #[test]
    fn a_chinese_latin_boundary_gets_a_thin_space() {
        assert_eq!(tighten_cjk("新建 SSH 书签"), "新建\u{2009}SSH\u{2009}书签");
        assert_eq!(tighten_cjk("显示/隐藏 SFTP 浏览器"), "显示/隐藏\u{2009}SFTP\u{2009}浏览器");
        // Already tight, or nothing to tighten.
        assert_eq!(tighten_cjk("关闭视图"), "关闭视图");
        assert_eq!(tighten_cjk("Reconnect"), "Reconnect");
        assert_eq!(tighten_cjk(""), "");
        // Two Latin words keep the ordinary space between them.
        assert_eq!(tighten_cjk("SSH SFTP"), "SSH SFTP");
        // Chinese next to Chinese keeps its space as well - that one reads as a
        // deliberate pause.
        assert_eq!(tighten_cjk("主机、 认证"), "主机、 认证");
        // A digit counts as Latin for this purpose: `Ctrl+Shift+T` follows a
        // Chinese word without a hole in front of it.
        assert_eq!(tighten_cjk("按 Ctrl+Shift+T"), "按\u{2009}Ctrl+Shift+T");
    }

    /// Every look, for the checks that have to hold for all of them.
    fn every_theme() -> Vec<(Theme, Tokens)> {
        [Theme::Plain, Theme::Modern, Theme::Retro, Theme::Paper]
            .into_iter()
            .map(|theme| (theme, tokens(theme)))
            .collect()
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn changing_app_theme_preserves_the_native_caption() {
        let ctx = Context::default();
        let palette = Palette::default();
        for theme in [Theme::Modern, Theme::Paper, Theme::Plain, Theme::Modern] {
            for focused in [true, false, true] {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        focused,
                        ..Default::default()
                    },
                    |ui| {
                        apply(ui.ctx(), theme, &palette, 14.0);
                        assert_eq!(
                            ui.ctx().global_style().visuals.dark_mode,
                            theme.dark()
                        );
                        egui::CentralPanel::default().show(ui, |ui| {
                            ui.label("SSH 终端");
                        });
                    },
                );
                output.textures_delta.clear();
                for viewport in output.viewport_output.values() {
                    assert!(
                        !viewport.commands.iter().any(|command| matches!(
                            command,
                            egui::ViewportCommand::SetTheme(_)
                                | egui::ViewportCommand::Decorations(_)
                                | egui::ViewportCommand::InnerSize(_)
                                | egui::ViewportCommand::OuterPosition(_)
                        )),
                        "{theme:?}, focused={focused}: {:?}",
                        viewport.commands
                    );
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn opening_and_closing_menus_does_not_change_the_native_window() {
        let ctx = Context::default();
        let mut menu_rect = Rect::NOTHING;
        for theme in [Theme::Modern, Theme::Paper, Theme::Plain] {
            let mut open = false;
            for step in 0..7 {
                let pointer = menu_rect.center();
                let events = match step {
                    1 | 2 | 4 | 5 => vec![
                        egui::Event::PointerMoved(pointer),
                        egui::Event::PointerButton {
                            pos: pointer,
                            button: egui::PointerButton::Primary,
                            pressed: matches!(step, 1 | 4),
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    _ => vec![],
                };
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1000.0, 700.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        apply(ui.ctx(), theme, &Palette::default(), 14.0);
                        egui::Panel::top("menubar").show(ui, |ui| {
                            egui::MenuBar::new().ui(ui, |ui| {
                                let (button, popup) =
                                    egui::menu::MenuButton::new("Session").ui(ui, |ui| {
                                        ui.label("New SSH session");
                                    });
                                menu_rect = button.rect;
                                open = popup.is_some();
                            });
                        });
                    },
                );
                output.textures_delta.clear();
                for viewport in output.viewport_output.values() {
                    assert!(
                        viewport.commands.is_empty(),
                        "menu interaction modified the native window: {:?}",
                        viewport.commands
                    );
                }
                if step == 3 {
                    assert!(open, "the click did not open the menu");
                }
            }
            assert!(!open, "the second click did not close the menu");
        }
    }

    #[test]
    fn the_default_look_is_painted_from_the_picture() {
        // The whole point of the palette is that it is the icon's, so a change
        // here is a change to what the window and the tile in the taskbar have
        // in common. If one of these has to move, move the reasoning in the doc
        // comment on `tokens` with it.
        let t = tokens(Theme::Modern);
        // The accent is the prompt cyan; that is the one colour the icon owns
        // and the interface borrows.
        assert_eq!(t.accent, PROMPT);
        // The well is derived as a step below the surface now, so what is
        // asserted is the relationship rather than a literal.
        assert!(
            t.well.r() < t.surface.r(),
            "the terminal well sits below the panel it is cut into"
        );
        assert_eq!(t.surface, rgb(0x12, 0x1c, 0x2a));
        assert_eq!((t.good, t.warn, t.bad), (LIVE, BUSY, BROKEN));
        // `raised` is derived from the surface now rather than written out, so
        // what is asserted is that it is lighter - not a literal value that
        // would have to be edited every time a step is retuned.
        assert!(
            t.raised.r() > t.surface.r(),
            "a card floats above the panel it sits on"
        );
        // The grounds step up towards the eye, the way the tile does: the well
        // is the picture itself, the surface floats on it, a card floats higher.
        for (a, b) in [
            (t.well, t.surface),
            (t.surface, t.raised),
            (t.raised, t.button),
        ] {
            assert!(contrast(a, b) > 1.05, "{a:?} and {b:?} read as one ground");
        }
    }

    #[test]
    fn every_label_beats_the_ground_it_is_read_on() {
        for (theme, t) in every_theme() {
            for (name, ink) in [("text", t.text), ("muted", t.muted), ("accent", t.accent)] {
                for (ground, back) in [
                    ("well", t.well),
                    ("surface", t.surface),
                    ("raised", t.raised),
                    ("button", t.button),
                    // The two faces a pointer actually puts under text. They
                    // were untested, which is how a hover fill bright enough
                    // to drop secondary labels to 2.8:1 shipped.
                    ("button_hover", t.button_hover),
                    ("button_active", t.button_active),
                ] {
                    let ratio = contrast(ink, back);
                    assert!(
                        ratio > 4.5,
                        "{theme:?} {name} on {ground} is only {ratio:.2}:1"
                    );
                }
            }
        }
    }

    /// Every look's well is visibly recessed from its surface.
    ///
    /// This was a Modern-only assertion, so Retro - the look documented as
    /// needing the deepest recess - sat at 1.03:1 and passed CI. The step is
    /// solved per look now; this checks the result rather than the input.
    #[test]
    fn every_look_recesses_its_well_from_the_surface() {
        for (theme, t) in every_theme() {
            let ratio = contrast(t.surface, t.well);
            assert!(
                ratio > 1.05,
                "{theme:?} well is {ratio:.3}:1 from its surface - invisible"
            );
        }
    }

    /// The destructive button's label clears its own fill, at rest and hovered.
    ///
    /// White on `BROKEN` is 3.12:1 and the old hover brightened it further, so
    /// every destructive label was under the bar. The ink is chosen against the
    /// fill now, and hover darkens.
    #[test]
    fn a_danger_button_writes_in_a_colour_its_fill_respects() {
        for (theme, t) in every_theme() {
            // The same loop `danger` runs, so what is asserted is the rule it
            // applies rather than a copy of its arithmetic.
            let mut fill = t.bad;
            while contrast(Color32::WHITE, fill) < 4.8 && fill.r() > 24 {
                fill = fill.linear_multiply(0.92);
            }
            for (state, face) in [("at rest", fill), ("hovered", fill.linear_multiply(0.88))] {
                let ratio = contrast(Color32::WHITE, face);
                assert!(
                    ratio > 4.5,
                    "{theme:?} danger label {state} is only {ratio:.2}:1"
                );
            }
        }
    }

    /// The status lights are the tokens', not a second hard-coded set.
    ///
    /// `tones()` used to re-derive them from `dark_mode`, which cannot know
    /// that Plain's ground needs a brighter red - so Plain shipped two
    /// different "broken" colours, and the one used on the host-key warning was
    /// the one that failed contrast.
    #[test]
    fn the_status_lights_come_from_the_tokens() {
        let ui_ctx = Context::default();
        let mut output = ui_ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 300.0))),
                ..Default::default()
            },
            |ui| {
                for (theme, t) in every_theme() {
                    let style = style_for(theme, 14.0);
                    ui.set_style(style);
                    let (good, warn, bad, muted) = tones(ui);
                    assert_eq!((good, warn, bad), (t.good, t.warn, t.bad), "{theme:?}");
                    assert_eq!(muted, t.muted, "{theme:?}");
                }
            },
        );
        output.textures_delta.clear();
    }

    /// The four looks do not all wear the same corner radius.
    ///
    /// `paint()` used to overwrite whatever `dress` had set with Modern's 11/9,
    /// so the per-look shapes were dead code and four palettes read as four
    /// recolourings. This pins the property that was silently lost.
    #[test]
    fn each_look_brings_its_own_shape() {
        let radii: Vec<u8> = every_theme()
            .iter()
            .map(|(theme, _)| style_for(*theme, 14.0).visuals.window_corner_radius.nw)
            .collect();
        let unique: std::collections::HashSet<u8> = radii.iter().copied().collect();
        assert!(
            unique.len() >= 3,
            "the looks share almost the same corner radius: {radii:?}"
        );
    }

    #[test]
    fn a_state_colour_survives_the_sentence_it_begins() {
        // live, busy and broken narrate a line of status text, so they hold the
        // body-text bar on every panel a line of status text can sit on. On a
        // button face they are painted as a dot or a border, where 3.0 is the
        // bar - and where pushing them brighter would cost the white label of
        // `danger` the ground under it.
        for (theme, t) in every_theme() {
            for (name, ink) in [("good", t.good), ("warn", t.warn), ("bad", t.bad)] {
                for (ground, back) in [
                    ("well", t.well),
                    ("surface", t.surface),
                    ("raised", t.raised),
                ] {
                    let ratio = contrast(ink, back);
                    assert!(
                        ratio > 4.5,
                        "{theme:?} {name} on {ground} is only {ratio:.2}:1"
                    );
                }
                let ratio = contrast(ink, t.button);
                assert!(
                    ratio > 3.0,
                    "{theme:?} {name} on a button face is only {ratio:.2}:1"
                );
            }
        }
    }

    #[test]
    fn the_caret_and_a_selected_word_survive_the_well_they_sit_in() {
        // egui paints the caret, the glyphs of a selection and the outline of a
        // focused field all out of `selection.stroke`, and all three appear on a
        // well or on `accent_dim`. A label colour borrowed from a filled button
        // vanishes there, which is how a field ends up with no visible caret.
        for (theme, t) in every_theme() {
            assert!(
                contrast(t.accent, t.well) > 4.5,
                "{theme:?} caret on a well is barely a scratch"
            );
            assert!(
                contrast(t.accent, t.accent_dim) > 3.0,
                "{theme:?} selection text drowns in the selection"
            );
        }
    }

    #[test]
    fn a_primary_button_writes_in_a_colour_its_own_fill_respects() {
        assert!(contrast(PROMPT, ON_PROMPT) > 4.5);
        for (theme, t) in every_theme() {
            let ink = if t.dark { ON_PROMPT } else { Color32::WHITE };
            let ratio = contrast(ink, t.accent);
            assert!(ratio > 4.5, "{theme:?} primary label is only {ratio:.2}:1");
        }
    }

    #[test]
    fn a_hairline_is_visible_without_being_shouted() {
        for (theme, t) in every_theme() {
            let quiet = contrast(t.border, t.surface);
            let insistent = contrast(t.border_strong, t.surface);
            assert!(
                quiet > 1.25 && quiet < 4.0,
                "{theme:?} hairline is {quiet:.2}:1 against the surface"
            );
            assert!(
                insistent > quiet,
                "{theme:?} the strong hairline is not the stronger one"
            );
        }
    }
}
