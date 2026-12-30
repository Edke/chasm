//! The app's design tokens, from the HTML prototype's dark theme: colours,
//! font families, text roles, radii, spacing, borders, row heights, icon
//! sizes and timings.
//!
//! Surfaces take values from here rather than writing literals, so the
//! prototype's CSS has one counterpart. The scales are named by their pixel
//! values (`space::S12` is 12 px), as the prototype writes them; a surface
//! picks the step its CSS rule uses. Text is styled by role instead
//! ([`ty`]), as the prototype's dozen half-pixel font sizes don't say
//! which text is alike.
//!
//! The sizes that follow the text size (type, spacing, row heights, icons
//! and the chat's column) are rems, of [`REM`] at the design's size, so
//! they scale with the window's rem. Radii and borders stay in pixels.

use gpui::{Pixels, Rems, px, rems};

const REM_PX: f32 = 16.;

/// The window's rem at the design's text size.
pub const REM: Pixels = px(REM_PX);

/// `design_px` as rems: `design_px` pixels at the design's text size,
/// scaled with the window's rem.
pub const fn r(design_px: f32) -> Rems {
    rems(design_px / REM_PX)
}

/// `length` in pixels at the design's text size, unscaled.
pub fn design_px(length: Rems) -> Pixels {
    length.to_pixels(REM)
}

/// Colours backed by the active [`crate::scheme::ColorScheme`] on the UI
/// thread. All reads are lock-free, allocation-free thread-local lookups.
pub mod color {
    use std::cell::Cell;

    use chasm_config::{SpinnerColor, ThemeId};
    use gpui::Rgba;

    use crate::scheme::{self, ColorScheme, TerminalScheme};

    pub use crate::scheme::{alpha, mix};

    thread_local! {
        static ACTIVE: Cell<&'static ColorScheme> = const { Cell::new(&scheme::DEFAULT) };
        static PUBLISHED: Cell<&'static ColorScheme> = const { Cell::new(&scheme::DEFAULT) };
        static OVERRIDE_DEPTH: Cell<usize> = const { Cell::new(0) };
        static TERMINAL: Cell<Option<TerminalScheme>> = const { Cell::new(None) };
        static SPINNER_COLOR: Cell<SpinnerColor> = const { Cell::new(SpinnerColor::Green) };
    }

    /// The configured working-indicator colour (`ui.spinner_color`)
    /// resolved against the active [`ColorScheme`]. For glyphs only:
    /// spinners, running status icons and current-step marks. Words about
    /// work take [`working_text`].
    #[inline]
    pub fn working() -> Rgba {
        current().spinner_color(SPINNER_COLOR.get())
    }

    /// The colour of words about work ("Working", "2 working", an elapsed
    /// turn clock): the scheme's run colour, whatever `ui.spinner_color`
    /// says.
    #[inline]
    pub fn working_text() -> Rgba {
        current().run
    }

    /// Resolves a specific `ui.spinner_color` against the active [`ColorScheme`].
    #[inline]
    pub fn spinner_color(color: SpinnerColor) -> Rgba {
        current().spinner_color(color)
    }

    pub(crate) fn set_spinner_color(color: SpinnerColor) {
        SPINNER_COLOR.set(color);
    }

    /// The terminal colours in force on this thread: those set in place of
    /// the scheme's ([`crate::theme::set_terminal_colors`]), else the
    /// active scheme's. Inside [`with_scheme`], always that scheme's.
    pub fn terminal() -> TerminalScheme {
        match TERMINAL.get() {
            Some(colors) if OVERRIDE_DEPTH.get() == 0 => colors,
            _ => current().terminal,
        }
    }

    pub(crate) fn set_terminal(colors: Option<TerminalScheme>) {
        TERMINAL.set(colors);
    }

    /// The [`ColorScheme`] currently active on this thread.
    #[inline]
    pub fn current() -> &'static ColorScheme {
        ACTIVE.get()
    }

    pub(crate) fn set_current(scheme: &'static ColorScheme) {
        PUBLISHED.set(scheme);
        if OVERRIDE_DEPTH.get() == 0 {
            ACTIVE.set(scheme);
        }
    }

    /// Runs `f` with `id`'s colour scheme active on the current thread,
    /// restoring the previous scheme (or any theme published while inside `f`
    /// once the outermost scope exits) even if `f` unwinds.
    ///
    /// Intended for tests and isolated rendering; application theme changes
    /// go through [`crate::theme::set_theme_config`].
    pub fn with_scheme<R>(id: ThemeId, f: impl FnOnce() -> R) -> R {
        struct Restore(&'static ColorScheme);

        impl Drop for Restore {
            fn drop(&mut self) {
                let remaining = OVERRIDE_DEPTH.get().saturating_sub(1);
                OVERRIDE_DEPTH.set(remaining);
                if remaining == 0 {
                    ACTIVE.set(PUBLISHED.get());
                } else {
                    ACTIVE.set(self.0);
                }
            }
        }

        OVERRIDE_DEPTH.set(OVERRIDE_DEPTH.get() + 1);
        let _restore = Restore(ACTIVE.replace(scheme::get(id)));
        f()
    }

    macro_rules! color_tokens {
        ($($(#[$attr:meta])* $name:ident),* $(,)?) => {
            $(
                $(#[$attr])*
                #[inline]
                pub fn $name() -> Rgba {
                    current().$name
                }
            )*
        };
    }

    color_tokens! {
        /// The window and chat background (`--bg`).
        bg,
        /// The sidebar and raised panels (`--panel`).
        panel,
        /// A picker's footer and header bands, between `bg` and `panel`.
        panel_low,
        /// Menus, popovers and cards (`--panel2`).
        panel2,
        hover,
        /// A selected row (`--sel`).
        sel,
        /// Hairlines between regions (`--border`).
        border,
        /// The edge of a floating surface or a bordered control (`--edge`).
        edge,
        /// A bordered button's edge under the pointer.
        edge_hover,
        /// The glow around a focused field or control (`--ring`).
        ring,
        /// Quiet stripes, such as a turn's left rule (`--stripe`).
        stripe,
        text,
        /// Secondary text, such as an agent's reply (`--text2`).
        text2,
        /// Light backing for transparent diagrams.
        image_canvas,
        /// Emphasised text, brighter than `text` (`--strong`).
        strong,
        /// Text inside a well, such as a tool's output (`--soft`).
        soft,
        muted,
        /// The quietest text: placeholders, row numbers, separators.
        faint,
        /// Running, passing, added.
        run,
        /// Waiting on the user.
        wait,
        /// Failed, removed.
        fail,
        /// A process running away with CPU or memory: kept apart from the
        /// amber of what waits on the user.
        hot,
        /// A merged pull request.
        merged,
        /// A draft pull request.
        draft,
        /// Finished work.
        done,
        accent,
        /// Text on an accent fill, such as a primary button's.
        on_accent,
        /// What waits on the user's answer to a question (`--ask`).
        ask,
        /// Behind tool output, code inside a card, and terminals (`--well`).
        well,
        /// Claude's mark.
        claude,
        /// The text of an added line in a diff.
        diff_added,
        /// The text of a removed line in a diff.
        diff_removed,
        /// Behind the changed words of an added line in a diff.
        diff_added_mark,
        /// Behind the changed words of a removed line in a diff.
        diff_removed_mark,
        /// A subtle wash behind key caps and meters on a surface.
        wash,
        /// A dark wash behind a key cap on an accent fill.
        wash_dark,
        /// Dims the window behind a popup.
        popup_scrim,
        /// Dims the window behind a modal sheet or picker.
        modal_scrim,
        /// Dims the window behind an image shown at full size, enough that the
        /// image's own detail is all that reads.
        lightbox_scrim,
        /// The ring and drop shadow around a floating surface.
        shadow,
        /// The soft shadow along a scrolled viewport's edge, where more
        /// content lies past it; it fades out away from the edge.
        scroll_edge,
        /// Base opaque colour combined with caller alpha when dimming a page
        /// during browser annotation.
        annotate_veil,
    }

    /// A control's tint while the pointer button is held on it: one step
    /// past `hover`, the way `strong` lies from it.
    pub fn press() -> Rgba {
        crate::scheme::mix(strong(), 0.045, hover())
    }

    /// A filled control's tint while pressed: a step off `fill` toward
    /// `on_accent`, the opposite way from the hover lift toward `strong`.
    pub fn press_fill(fill: Rgba) -> Rgba {
        crate::scheme::mix(on_accent(), 0.14, fill)
    }

    /// The terminal canvas background in force ([`terminal`]).
    #[inline]
    pub fn terminal_bg() -> Rgba {
        let [r, g, b] = terminal().background;
        Rgba {
            r: f32::from(r) / 255.,
            g: f32::from(g) / 255.,
            b: f32::from(b) / 255.,
            a: 1.,
        }
    }

    /// The colour of a chart's series `slot`, or of the rest without one.
    pub fn chart(slot: Option<usize>) -> Rgba {
        let chart = current().chart;
        slot.map_or(chart.rest, |slot| chart.series[slot % chart.series.len()])
    }

    /// Ring and drop-shadow colours for elevated surfaces.
    pub mod shadows {
        use gpui::Rgba;

        #[inline]
        pub fn modal_ring() -> Rgba {
            super::current().modal_ring
        }
        #[inline]
        pub fn modal_shadow() -> Rgba {
            super::current().modal_shadow
        }
        #[inline]
        pub fn popup_ring() -> Rgba {
            super::current().popup_ring
        }
        #[inline]
        pub fn popup_shadow() -> Rgba {
            super::current().popup_shadow
        }
        #[inline]
        pub fn float_shadow() -> Rgba {
            super::current().float_shadow
        }
        #[inline]
        pub fn quote_shadow() -> Rgba {
            super::current().quote_shadow
        }
    }

    /// Ink for marks drawn on an image. Ink is content on a picture of
    /// any colour, not chrome, so every scheme draws with the same set,
    /// and a red box is the same red for whoever sees the image.
    pub mod ink {
        use gpui::{Rgba, rgb};

        /// Each ink's RGB, the default first: red, amber, green, blue,
        /// white and near-black.
        pub const INKS: [u32; 6] = [0xe5383b, 0xf5a524, 0x22b357, 0x2f7cf6, 0xffffff, 0x1b1c20];

        /// Each ink's name, as [`INKS`] orders them.
        pub const NAMES: [&str; 6] = ["Red", "Amber", "Green", "Blue", "White", "Black"];

        /// What a stroke of ink `i` is drawn over, so it reads on any
        /// picture: white, and dark under white ink.
        pub const fn halo(i: usize) -> u32 {
            if INKS[i] == 0xffffff {
                INKS[5]
            } else {
                0xffffff
            }
        }

        /// The colour of text on a fill of ink `i`.
        pub const fn on(i: usize) -> u32 {
            match i {
                1 | 4 => INKS[5],
                _ => 0xffffff,
            }
        }

        /// Ink `i`.
        pub fn ink(i: usize) -> Rgba {
            rgb(INKS[i % INKS.len()])
        }
    }

    /// Captions and controls drawn straight over a picture or a video's
    /// frame. Nothing says what colour lies under them, so every scheme
    /// draws them alike: white ink on translucent black.
    pub mod over_picture {
        use gpui::Rgba;

        const fn black(a: f32) -> Rgba {
            Rgba {
                r: 0.,
                g: 0.,
                b: 0.,
                a,
            }
        }

        const fn white(a: f32) -> Rgba {
            Rgba {
                r: 1.,
                g: 1.,
                b: 1.,
                a,
            }
        }

        /// Behind a control or caption on a picture, and where a caption's
        /// gradient ends (`#000a`).
        pub const fn scrim() -> Rgba {
            black(0.667)
        }

        /// A control's scrim under the pointer (`#000d`).
        pub const fn scrim_hover() -> Rgba {
            black(0.8)
        }

        /// Where a caption's gradient starts: the scrim's black, clear.
        pub const fn clear() -> Rgba {
            black(0.)
        }

        /// Text and glyphs on a scrim.
        pub const fn ink() -> Rgba {
            white(1.)
        }

        /// Secondary text on a scrim (`#fffb`).
        pub const fn ink_soft() -> Rgba {
            white(0.733)
        }
    }

    /// Highlighted code's colours, by role.
    #[inline]
    pub fn syntax() -> crate::scheme::SyntaxScheme {
        current().syntax
    }

    /// The colours of code in files and diffs, which are on the well.
    #[inline]
    pub fn well_syntax() -> crate::scheme::SyntaxScheme {
        current().well_syntax
    }

    /// Markdown task checkbox and alert accent colours.
    pub mod markup {
        use gpui::Rgba;

        macro_rules! markup_tokens {
            ($($name:ident),* $(,)?) => {
                $(
                    #[inline]
                    pub fn $name() -> Rgba {
                        super::current().markup.$name
                    }
                )*
            };
        }

        markup_tokens! {
            checkbox_checked,
            checkbox_check,
            checkbox_unchecked_bg,
            checkbox_unchecked_border,
            alert_note,
            alert_tip,
            alert_important,
            alert_warning,
            alert_caution,
        }
    }
}

/// Font families. Monospaced text comes in two families:
///
/// - [`font::mono`], the chrome's: paths, branch names, commands and
///   counts in the app's own surfaces. The first of the
///   prototype's stack that is installed, found by [`init`]; until then
///   the platform's monospaced font.
/// - [`font::code_mono`], content's: terminals, and code blocks, inline
///   code, diffs and tool output in chats. `terminal.font_family`'s
///   first installed family once the app has the config
///   (`theme::set_terminal_font`), else the chrome's.
///
/// The UI family is the system font, as the prototype's `--ui` stack
/// starts with `-apple-system`; GPUI's text style defaults to it, and
/// editors take it from `editor::platform::ui_font`. Key caps are in it
/// too: its ⌘ ⇧ ⌥ ⌃ are drawn at its letters' size, where a mono font's
/// are smaller and lighter or come from a fallback.
pub mod font {
    use std::sync::{Mutex, OnceLock, RwLock};
    use std::thread::JoinHandle;

    use gpui::{App, SharedString};

    /// The prototype's `--mono` stack, in order of preference.
    pub const MONO_STACK: &[&str] = chasm_config::TerminalFont::DEFAULT_STACK;

    static BUILT_IN: OnceLock<SharedString> = OnceLock::new();
    static PENDING: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
    static CHOSEN: RwLock<Option<SharedString>> = RwLock::new(None);

    /// Starts resolving system fonts on a background thread so they finish
    /// while GPUI initializes its platform and window.
    pub fn prewarm() {
        editor::platform::prewarm();
        #[cfg(target_os = "macos")]
        {
            if BUILT_IN.get().is_some() {
                return;
            }
            let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if pending.is_none() && BUILT_IN.get().is_none() {
                *pending = std::thread::Builder::new()
                    .name("chasm-mono-font".into())
                    .spawn(|| {
                        let _ = BUILT_IN.set(pick_system_or(Vec::new));
                    })
                    .ok();
            }
        }
    }

    /// Picks the mono family from the installed fonts without blocking the
    /// main thread when a background lookup can overlap window creation.
    pub fn init(cx: &App) {
        if BUILT_IN.get().is_some() {
            return;
        }
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if pending.is_some() || BUILT_IN.get().is_some() {
            return;
        }
        let text_system = cx.text_system().clone();
        *pending = std::thread::Builder::new()
            .name("chasm-mono-font".into())
            .spawn(move || {
                let _ = BUILT_IN.set(pick_system_or(|| text_system.all_font_names()));
            })
            .ok();
        if pending.is_none() {
            drop(pending);
            BUILT_IN.get_or_init(|| pick_system_or(|| cx.text_system().all_font_names()));
        }
    }

    fn pick_system_or(gpui_names: impl FnOnce() -> Vec<String>) -> SharedString {
        use chasm_config::{Fonts, SystemFonts};

        // Core Text matches individual families without enumerating every face.
        // This covers the whole stack because Chasm registers no in-memory fonts.
        let mut queried_system = false;
        for family in MONO_STACK {
            match SystemFonts.find_family(family) {
                Some(Some(name)) => return name.into(),
                Some(None) => queried_system = true,
                None => break,
            }
        }
        if queried_system {
            return editor::platform::mono();
        }
        pick(&gpui_names())
    }

    fn pick(installed: &[String]) -> SharedString {
        MONO_STACK
            .iter()
            .find_map(|family| {
                installed
                    .iter()
                    .find(|name| name.eq_ignore_ascii_case(family))
            })
            .map_or_else(editor::platform::mono, |name| name.clone().into())
    }

    /// Makes `family` the code family, `None` for the chrome's; the caller
    /// redraws.
    pub(crate) fn set_code_mono(family: Option<SharedString>) {
        *CHOSEN.write().unwrap_or_else(|e| e.into_inner()) = family;
    }

    /// The platform's UI sans-serif family.
    pub fn ui_font() -> SharedString {
        editor::platform::ui_font()
    }

    /// The chrome's monospaced family: paths, names, commands and
    /// figures in the app's own surfaces.
    pub fn mono() -> SharedString {
        if let Some(family) = BUILT_IN.get() {
            return family.clone();
        }
        let handle = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        BUILT_IN
            .get()
            .cloned()
            .unwrap_or_else(editor::platform::mono)
    }

    /// The monospaced family of content: terminals, code, diffs and tool
    /// output.
    pub fn code_mono() -> SharedString {
        let chosen = CHOSEN.read().unwrap_or_else(|e| e.into_inner());
        chosen.clone().unwrap_or_else(mono)
    }

    /// Figures of one width, for counts and times that change in place.
    pub(super) fn tabular() -> gpui::FontFeatures {
        const TNUM: gpui::FontFeatureTag = gpui::FontFeatureTag::expect_valid(*b"tnum");
        gpui::FontFeatures::new([(TNUM, 1)])
    }

    /// Mono text as typed: no contextual ligatures, so `==`, `->` and
    /// `!=` show the characters a command or diff holds.
    pub fn code() -> gpui::FontFeatures {
        const LIGA: gpui::FontFeatureTag = gpui::FontFeatureTag::expect_valid(*b"liga");
        gpui::FontFeatures::new([(gpui::FontFeatureTag::CALT, 0), (LIGA, 0)])
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_configured_family_is_content_s_only() {
            set_code_mono(Some("Courier New".into()));
            assert_eq!(code_mono(), "Courier New");
            assert_ne!(mono(), "Courier New");
            assert_eq!(crate::tokens::ty::CODE.family(), mono());
            assert_eq!(crate::tokens::ty::CAPTION.code().family(), "Courier New");
            set_code_mono(None);
            assert_eq!(code_mono(), mono());
        }
    }
}

/// Text roles: what a piece of text is, each a size on a line of whole
/// design pixels. Surfaces style text by role with [`Typed::ty`] rather
/// than picking a size, so similar text gets the same size everywhere and
/// mixed rows share a baseline. Weight and colour stay with the surface.
///
/// The UI roles take tabular figures, since chrome's digits are counts,
/// times and ids that line up or change in place; chat prose keeps
/// proportional ones. [`Type::mono`] is the same role in the chrome's mono
/// family and [`Type::code`] in content's ([`super::font`]), half a pixel
/// smaller, as mono runs wider and darker than the UI font
/// at a size, on the same line.
pub mod ty {
    use super::r;
    use gpui::{App, Rems, Styled, px};

    /// Which family a role's text is in.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Face {
        Ui,
        /// The chrome's mono, [`super::font::mono`].
        Mono,
        /// Content's mono, [`super::font::code_mono`].
        Code,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Type {
        pub size: Rems,
        pub line: Rems,
        pub tabular: bool,
        pub face: Face,
    }

    impl Type {
        const fn ui(size: f32, line: f32) -> Self {
            Self {
                size: r(size),
                line: r(line),
                tabular: true,
                face: Face::Ui,
            }
        }

        /// The size in pixels at the design's text size, for styles that
        /// take pixels and scale themselves, such as an editor's.
        pub fn design_size(self) -> gpui::Pixels {
            super::design_px(self.size)
        }

        /// The line height in pixels at the design's text size.
        pub fn design_line(self) -> gpui::Pixels {
            super::design_px(self.line)
        }

        /// The role's family.
        pub fn family(self) -> gpui::SharedString {
            match self.face {
                Face::Ui => editor::platform::ui_font(),
                Face::Mono => super::font::mono(),
                Face::Code => super::font::code_mono(),
            }
        }

        /// The role's OpenType features. Every role sets them, so text
        /// never inherits a parent's figures or ligatures.
        pub fn features(self) -> gpui::FontFeatures {
            if self.face != Face::Ui {
                super::font::code()
            } else if self.tabular {
                super::font::tabular()
            } else {
                gpui::FontFeatures::default()
            }
        }

        /// The role in the chrome's mono family, half a pixel smaller.
        pub const fn mono(self) -> Self {
            Self {
                size: Rems(self.size.0 - r(0.5).0),
                face: Face::Mono,
                ..self
            }
        }

        /// The role in content's mono family, half a pixel smaller.
        pub const fn code(self) -> Self {
            Self {
                face: Face::Code,
                ..self.mono()
            }
        }

        /// The role `by` times as large, for text that is part of a glyph
        /// drawn at more than one size.
        pub const fn scaled(self, by: f32) -> Self {
            Self {
                size: Rems(self.size.0 * by),
                line: Rems(self.line.0 * by),
                ..self
            }
        }

        /// How far text of this role, in a box centred on a line beside
        /// text of `base`, moves down to share its baseline.
        pub fn drop_beside(self, base: Type, cx: &App) -> Rems {
            Rems(base.baseline(cx).0 - self.baseline(cx).0)
        }

        /// How far the role's baseline sits below the middle of its line.
        pub fn baseline(self, cx: &App) -> Rems {
            // A line centres the text's ascent and descent in it. Metrics
            // scale with the size, so at 1px they are in ems; the descent
            // may come signed as a distance down.
            let text = cx.text_system();
            let id = text.resolve_font(&self.font());
            let (ascent, descent) = (text.ascent(id, px(1.)), text.descent(id, px(1.)).abs());
            Rems(self.size.0 * f32::from(ascent - descent) / 2.)
        }

        /// How far the middle of the role's lowercase letters sits below
        /// the middle of its line: where an icon beside them centres, as
        /// a box centred on the line moved down by this.
        pub fn x_middle(self, cx: &App) -> Rems {
            let text = cx.text_system();
            let x_height = text.x_height(text.resolve_font(&self.font()), px(1.));
            Rems(self.baseline(cx).0 - self.size.0 * f32::from(x_height) / 2.)
        }

        /// How far the middle of the role's capitals sits below the middle
        /// of its line: where an icon beside them centres, overhanging the
        /// cap height and the baseline equally, as a box centred on the
        /// line moved down by this.
        pub fn cap_middle(self, cx: &App) -> Rems {
            let text = cx.text_system();
            let cap_height = text.cap_height(text.resolve_font(&self.font()), px(1.));
            Rems(self.baseline(cx).0 - self.size.0 * f32::from(cap_height) / 2.)
        }

        fn font(self) -> gpui::Font {
            gpui::Font {
                features: self.features(),
                ..gpui::font(self.family())
            }
        }
    }

    /// Key caps, badges and counters in pills. Key caps keep the UI
    /// family ([`super::font`]), never [`Type::mono`].
    pub const MICRO: Type = Type::ui(10.5, 14.);
    /// What annotates something else: times, counts, paths, hints, the
    /// status bar, tooltips, section labels.
    pub const CAPTION: Type = Type::ui(11.5, 16.);
    /// Controls and compact rows: menus, buttons, tabs, pickers, tool and
    /// task rows, the chat header's details.
    pub const LABEL: Type = Type::ui(12.5, 18.);
    /// Lists to scan: sidebar sessions, palette results, fields, dialog
    /// text.
    pub const UI: Type = Type::ui(13., 20.);
    /// Reading: chat prose, the user's messages, the composer.
    pub const BODY: Type = Type {
        tabular: false,
        ..Type::ui(14., 22.)
    };
    /// The chat header's title, dialog and sheet titles.
    pub const TITLE: Type = Type::ui(15., 22.);
    /// Paths, branch names and commands in the chrome. Code, diffs and
    /// tool output take a role's [`Type::code`] instead.
    pub const CODE: Type = LABEL.mono();

    /// Styles text by its role.
    pub trait Typed: Styled + Sized {
        fn ty(self, t: Type) -> Self {
            self.text_size(t.size)
                .line_height(t.line)
                .font_family(t.family())
                .font_features(t.features())
        }

        /// Styles text by its role, moved down to share the baseline of
        /// text of `base` beside it in a row that centres its children.
        /// gpui's text reports no baseline, so a row aligning baselines
        /// lines up its children's bottoms instead, and text of a smaller
        /// role there sits below the larger's baseline.
        fn ty_beside(self, t: Type, base: Type, cx: &App) -> Self {
            self.ty(t).relative().top(t.drop_beside(base, cx))
        }

        /// Styles an element of one line of text by its role and moves it
        /// to the baseline of text of `base` beside it, in a row that
        /// centres its children. Unlike [`Typed::ty_beside`], whose move
        /// GPUI rounds apart from the text, the two meet to the device
        /// pixel at every text size and scale. The text takes `base`'s
        /// line height, so `base` is the row's tallest text.
        fn beside(self, t: Type, base: Type) -> crate::beside::Beside
        where
            Self: gpui::IntoElement,
        {
            crate::beside::Beside::new(self.ty(t).line_height(base.line), t, base)
        }
    }

    impl<T: Styled> Typed for T {}
}

/// Corner radii, the prototype's `border-radius` steps.
pub mod radius {
    use gpui::{Pixels, px};

    pub const R1: Pixels = px(1.);
    pub const R1_5: Pixels = px(1.5);
    pub const R3: Pixels = px(3.);
    pub const R4: Pixels = px(4.);
    pub const R5: Pixels = px(5.);
    pub const R6: Pixels = px(6.);
    pub const R7: Pixels = px(7.);
    pub const R8: Pixels = px(8.);
    pub const R9: Pixels = px(9.);
    pub const R10: Pixels = px(10.);
    pub const R11: Pixels = px(11.);
    pub const R12: Pixels = px(12.);
}

/// Gaps and padding, the prototype's most used `gap` and `padding` steps.
pub mod space {
    use super::r;
    use gpui::Rems;

    pub const S2: Rems = r(2.);
    pub const S4: Rems = r(4.);
    pub const S5: Rems = r(5.);
    pub const S6: Rems = r(6.);
    pub const S7: Rems = r(7.);
    pub const S8: Rems = r(8.);
    pub const S9: Rems = r(9.);
    pub const S10: Rems = r(10.);
    pub const S12: Rems = r(12.);
    pub const S14: Rems = r(14.);
    pub const S16: Rems = r(16.);
    pub const S20: Rems = r(20.);
}

/// The chat's centered column.
pub mod column {
    use super::r;
    use gpui::Rems;

    /// The widest a transcript, dock or composer gets, inside its gutters.
    pub const MAX_WIDTH: Rems = r(752.);
    /// The space on either side of the column.
    pub const GUTTER: Rems = r(24.);
}

/// Border widths.
pub mod border {
    use gpui::{Pixels, px};

    pub const HAIRLINE: Pixels = px(1.);
    /// A turn's or a quote's left rule.
    pub const RULE: Pixels = px(2.);
}

/// Row and control heights, the prototype's most used `height` steps.
pub mod height {
    use super::r;
    use gpui::Rems;

    pub const H16: Rems = r(16.);
    pub const H18: Rems = r(18.);
    pub const H20: Rems = r(20.);
    pub const H22: Rems = r(22.);
    pub const H24: Rems = r(24.);
    pub const H26: Rems = r(26.);
    pub const H28: Rems = r(28.);
    pub const H30: Rems = r(30.);
    pub const H32: Rems = r(32.);
}

/// Icon sizes, the prototype's `<svg>` widths.
pub mod icon {
    use super::r;
    use gpui::Rems;

    pub const I9: Rems = r(9.);
    pub const I10: Rems = r(10.);
    pub const I11: Rems = r(11.);
    pub const I12: Rems = r(12.);
    pub const I13: Rems = r(13.);
    pub const I14: Rems = r(14.);
    pub const I22: Rems = r(22.);
}

/// Durations of the prototype's transitions and animations.
pub mod motion {
    use std::time::Duration;

    /// Hover and opacity fades (`opacity .12s ease-out`).
    pub const FADE: Duration = Duration::from_millis(120);

    /// How long an answered approval card stays, showing its answer.
    pub const LEAVE_HOLD: Duration = Duration::from_millis(400);

    /// How long an answered approval card takes to fade out after
    /// [`LEAVE_HOLD`].
    pub const LEAVE_FADE: Duration = Duration::from_millis(100);

    /// A spring that eases out over about [`FADE`], for a fade that may
    /// turn back halfway.
    pub fn fade_spring() -> gpui::SpringConfig {
        spring_over(FADE)
    }

    /// A switch's knob sliding to its other side, and its colours with it.
    pub const SWITCH: Duration = Duration::from_millis(200);

    /// The spring of a switch, which a second click turns back halfway.
    pub fn switch_spring() -> gpui::SpringConfig {
        spring_over(SWITCH)
    }

    /// A spring without a bounce: critically damped, within 0.3% of its
    /// target after `duration`.
    fn spring_over(duration: Duration) -> gpui::SpringConfig {
        let w = 8.5 / duration.as_secs_f32();
        gpui::SpringConfig::new(w * w, 2. * w, 1.)
    }

    /// The minimap's ticks widening and lighting under the pointer
    /// (`width 150ms ease-out, background-color 150ms`).
    pub const TICK: Duration = Duration::from_millis(150);
    /// How long the pointer rests on a long chat's minimap before its list
    /// of prompts opens, and how long after leaving it closes.
    pub const RAIL_LIST_OPEN: Duration = Duration::from_millis(200);
    pub const RAIL_LIST_CLOSE: Duration = Duration::from_millis(150);
    /// A menu fading in; it closes at once.
    pub const MENU_FADE_IN: Duration = Duration::from_millis(100);
    /// A modal's scrim and panel fading in as the panel rises
    /// [`MODAL_RISE`]; it closes at once.
    pub const MODAL_FADE_IN: Duration = Duration::from_millis(100);
    /// How far below its place a modal panel starts, in points.
    pub const MODAL_RISE: f32 = 4.;
    /// One turn of a spinner (`spin .9s linear infinite`).
    pub const SPIN: Duration = Duration::from_millis(900);
    /// One breath of the streaming caret (`caret-pulse 1.2s ease-in-out`).
    pub const CARET_PULSE: Duration = Duration::from_millis(1200);
    /// One blink of a focused terminal's cursor (`term-blink 1.1s steps(1)`).
    pub const TERMINAL_BLINK: Duration = Duration::from_millis(1100);
    /// One pass of the shimmer over text being written (`shim 1.6s linear`).
    pub const SHIMMER: Duration = Duration::from_millis(1600);
    /// How long a load runs before its loading line shows: a load that
    /// ends sooner never flashes one.
    pub const LOADING_DELAY: Duration = Duration::from_millis(150);
    /// How long something asked of chasmd runs before what it is asked of
    /// says so: most answers come sooner, and change it once, not twice.
    pub const SLOW_ANSWER: Duration = Duration::from_millis(400);
    /// A follow-up draft flashing as it comes back into the composer
    /// (`restored 1.6s ease-out`).
    pub const RESTORED: Duration = Duration::from_millis(1600);
    /// The mark of the row a jump in the transcript went to, fading.
    pub const LANDED: Duration = Duration::from_millis(2000);
    /// A disclosure chevron turning (`transform .15s`).
    pub const CHEVRON: Duration = Duration::from_millis(150);
    /// A sidebar row making its room as it comes, or giving it up as it
    /// goes (`height, opacity .16s ease-out`).
    pub const ROWS: Duration = Duration::from_millis(160);
    /// A status glyph fading in, or into the next one
    /// (`opacity .2s ease-out`).
    pub const GLYPH: Duration = Duration::from_millis(200);
    /// A sidebar row's tint, in the colour of the status a working agent
    /// just reached, decaying to nothing (`beat .6s ease-out`).
    pub const TINT: Duration = Duration::from_millis(600);
    /// A count beside the sidebar's search field springing open as it comes,
    /// its number rolling into the next, the glow of one that rose, and
    /// folding away as it goes.
    pub const COUNT: Duration = Duration::from_millis(460);
    pub const COUNT_ROLL: Duration = Duration::from_millis(260);
    pub const COUNT_GLOW: Duration = Duration::from_millis(900);
    pub const COUNT_LEAVE: Duration = Duration::from_millis(220);
    /// A prompt the user just sent rising into the transcript
    /// (`arrive 150ms ease-out`), and how far it rises, in points.
    pub const LAND: Duration = Duration::from_millis(150);
    pub const LAND_RISE: f32 = 6.;
    /// Send and Stop crossfading in the composer's button slot
    /// (`opacity .12s ease-out`).
    pub const SWAP: Duration = FADE;
}
