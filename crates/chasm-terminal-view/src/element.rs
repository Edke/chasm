//! The element painting a [`TerminalView`]'s screen.
//!
//! Modelled on Zed's `terminal_element.rs`, but every grapheme is shaped on
//! its own and painted at its cell's origin, so fallback fonts, wide cells
//! and combining marks can't move later columns. Layers, bottom to top:
//! the theme background, the padding's colours, cell backgrounds, a block
//! cursor, glyphs, underlines and strikethroughs, then the other cursor
//! shapes. Glyphs a fallback font draws, emoji, private-use icons and
//! glyphs wider than their cells are clipped to their cells.

use chasm_config::PaddingColor;
use chasm_shim_protocol::{CursorShape, Rgb, Width};
use gpui::{
    App, Bounds, ContentMask, Element, ElementId, Entity, GlobalElementId, Hitbox, HitboxBehavior,
    Hsla, InspectorElementId, LayoutId, Pixels, StrikethroughStyle, Style, UnderlineStyle, Window,
    fill, outline, point, px, relative, size,
};

use std::time::Instant;

use crate::geometry::{CellGeometry, FontMetrics};
use crate::grid::{Glyph, PreparedRow, Span, UnderlineKind, cell_colors};
use crate::padding;
use crate::pointer;
use crate::theme::{TerminalTheme, hsla};
use crate::trace;
use crate::view::{Shaped, TerminalFont, TerminalView};

type OnLayout = Box<dyn Fn(CellGeometry, &mut Window, &mut App)>;

/// Paints `view` into the space it's given. `focused` false draws the
/// cursor hollow.
pub struct TerminalElement {
    view: Entity<TerminalView>,
    focused: bool,
    blink_off: bool,
    on_layout: Option<OnLayout>,
}

impl TerminalElement {
    pub fn new(view: Entity<TerminalView>, focused: bool) -> Self {
        Self {
            view,
            focused,
            blink_off: false,
            on_layout: None,
        }
    }

    /// Draws a focused cursor in a blink's off phase: a block hollow,
    /// another shape not at all.
    pub fn blink_off(mut self, off: bool) -> Self {
        self.blink_off = off;
        self
    }

    /// Calls `f` with the grid's geometry on every layout with room for a
    /// cell, for sizing the terminal to it.
    pub fn on_layout(mut self, f: impl Fn(CellGeometry, &mut Window, &mut App) + 'static) -> Self {
        self.on_layout = Some(Box::new(f));
        self
    }
}

/// Measures `font` with the window's text system.
pub fn font_metrics(font: &TerminalFont, window: &Window) -> FontMetrics {
    let text_system = window.text_system();
    let id = text_system.resolve_font(&font.font(false, false));
    let ascent = text_system.ascent(id, font.size);
    // Platforms report descent below the baseline as negative.
    let descent = text_system.descent(id, font.size).abs();
    let line_height = (font.size * font.line_height).max(ascent + descent);
    FontMetrics {
        // A font that reports no width would make every pixel a column.
        advance: text_system
            .advance(id, font.size, 'm')
            .ok()
            .map(|a| a.width)
            .filter(|w| f32::from(*w).is_finite() && *w > px(0.))
            .unwrap_or(font.size * 0.6),
        line_height,
        // The font's ascent and descent centred in the line.
        baseline: (line_height - ascent - descent) / 2. + ascent,
        descent,
        cap_height: text_system.cap_height(id, font.size),
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    /// The geometry, the hitbox and how long preparing took, in µs.
    type PrepaintState = (CellGeometry, Hitbox, u64);

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> (CellGeometry, Hitbox, u64) {
        let started = Instant::now();
        let geometry = self.view.update(cx, |view, _| view.prepare(bounds, window));
        let prepare_us = started.elapsed().as_micros() as u64;
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let cell = geometry.cell_size();
        // A grid larger than the window isn't one the user sees, such as
        // one laid out before its container has a size: sizing the program
        // to it would only make the terminal keep wider history. The pixel
        // spares a grid as large as the window rounded to device pixels.
        let viewport = window.viewport_size();
        if let Some(f) = &self.on_layout
            && bounds.size.width >= cell.width
            && bounds.size.height >= cell.height
            && bounds.size.width <= viewport.width + px(1.)
            && bounds.size.height <= viewport.height + px(1.)
        {
            f(geometry, window, cx);
        }
        (geometry, hitbox, prepare_us)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        (g, hitbox, prepare_us): &mut (CellGeometry, Hitbox, u64),
        window: &mut Window,
        cx: &mut App,
    ) {
        let started = Instant::now();
        let mut glyphs = 0;
        pointer::paint(&self.view, hitbox, *g, window, cx);
        let view = self.view.read(cx);
        let theme = &view.effective_theme();
        let Some(screen) = view.screen() else {
            window.paint_quad(fill(bounds, hsla(theme.background)));
            return;
        };
        let font_size = view.font().size;
        let g = *g;
        // Cells past the bounds are clipped, so they aren't painted.
        let cols = usize::from(screen.size.0).min(usize::from(g.fit.0) + 1);
        let rows = usize::from(screen.size.1).min(usize::from(g.fit.1) + 1);
        let cursor = cursor(view, theme, self.focused, self.blink_off).filter(|_| view.is_live());
        let (selected, linked) = view.decorations(rows);
        let found = view.found_cells(rows);
        let selection = hsla(theme.selection);
        let found_colors = (!found.is_empty()).then(|| find_highlight_colors(cx));
        let mode = crate::TerminalSettings::get(cx).padding_color;
        let prepared_rows = view.grid.rows();
        let visible_rows = &prepared_rows[..rows.min(prepared_rows.len())];

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.paint_quad(fill(bounds, hsla(theme.background)));
            if mode != PaddingColor::Background && cols > 0 {
                window.paint_layer(|window| {
                    paint_padding(window, &g, bounds, mode, visible_rows, cols);
                });
            }
            window.paint_layer(|window| {
                for (r, row) in visible_rows.iter().enumerate() {
                    for span in &row.backgrounds {
                        window.paint_quad(fill(g.cells_bounds(span.col, r, span.cols), span.color));
                    }
                }
            });
            if let Some((found_tint, found_current_tint)) = found_colors {
                for (r, cells, active) in &found {
                    let b = g.cells_bounds(cells.start, *r, cells.len());
                    let tint = if *active {
                        found_current_tint
                    } else {
                        found_tint
                    };
                    window.paint_quad(fill(b, tint));
                }
            }
            if !selected.is_empty() {
                window.paint_layer(|window| {
                    for (r, cells) in &selected {
                        let b = g.cells_bounds(cells.start, *r, cells.len());
                        window.paint_quad(fill(b, selection));
                    }
                });
            }
            if let Some(c) = cursor.filter(|c| c.shape == CursorShape::Block) {
                window.paint_quad(fill(g.cells_bounds(c.col, c.row, c.cols), c.color));
            }
            for (r, row) in visible_rows.iter().enumerate() {
                let baseline = g.baseline_y(r);
                let visible = &row.glyphs[..row.glyphs.partition_point(|g| g.col < cols)];
                glyphs += visible.len();
                let color = |glyph: &Glyph<Shaped>| match cursor {
                    Some(c)
                        if c.shape == CursorShape::Block && (c.row, c.col) == (r, glyph.col) =>
                    {
                        c.text
                    }
                    _ => glyph.color,
                };
                let draw = |window: &mut Window, glyph: &Glyph<Shaped>| {
                    let color = color(glyph);
                    let width = glyph.shape.width();
                    let mut x = g.col_x(glyph.col);
                    // Centre a narrow wide-cell glyph (CJK at a Latin
                    // font's cell width, emoji) in its two cells.
                    let span = g.cell_size().width * glyph.cols as f32;
                    if glyph.cols == 2 && width < span {
                        x += (span - width) / 2.;
                    }
                    match &glyph.shape {
                        Shaped::Simple {
                            font_id, glyph_id, ..
                        } => {
                            let origin = point(x, baseline);
                            if width > span {
                                let cells = g.cells_bounds(glyph.col, r, glyph.cols);
                                window.with_content_mask(
                                    Some(ContentMask { bounds: cells }),
                                    |w| {
                                        w.paint_glyph(
                                            origin, *font_id, *glyph_id, font_size, color,
                                        )
                                        .ok();
                                    },
                                );
                            } else {
                                window
                                    .paint_glyph(origin, *font_id, *glyph_id, font_size, color)
                                    .ok();
                            }
                        }
                        Shaped::Complex { layout, foreign } => {
                            let paint = |window: &mut Window| {
                                for run in &layout.runs {
                                    for shaped in &run.glyphs {
                                        // Like gpui's own line painting, glyphs sit
                                        // on the baseline; platforms disagree on the
                                        // sign of a vertical offset.
                                        let origin = point(x + shaped.position.x, baseline);
                                        let painted = if shaped.is_emoji {
                                            window.paint_emoji(
                                                origin,
                                                run.font_id,
                                                shaped.id,
                                                font_size,
                                            )
                                        } else {
                                            window.paint_glyph(
                                                origin,
                                                run.font_id,
                                                shaped.id,
                                                font_size,
                                                color,
                                            )
                                        };
                                        // A glyph the platform can't rasterize is
                                        // left out.
                                        painted.ok();
                                    }
                                }
                            };
                            if *foreign || width > span {
                                let cells = g.cells_bounds(glyph.col, r, glyph.cols);
                                window
                                    .with_content_mask(Some(ContentMask { bounds: cells }), paint);
                            } else {
                                paint(window);
                            }
                        }
                    }
                };
                // Non-foreign glyphs occupy distinct cells and can share a
                // draw order, saving GPUI an overlap check per glyph.
                // Keep fallback glyphs and emoji in their own draw order.
                for run in visible.chunk_by(|a, b| !a.shape.is_foreign() && !b.shape.is_foreign()) {
                    if let [glyph] = run {
                        draw(window, glyph);
                    } else {
                        window.paint_layer(|window| {
                            for glyph in run {
                                draw(window, glyph);
                            }
                        });
                    }
                }
            }
            for (r, cells) in &linked {
                let color = prepared_rows.get(*r).and_then(|row| {
                    row.glyphs
                        .iter()
                        .find(|glyph| cells.contains(&glyph.col))
                        .map(|glyph| glyph.color)
                });
                let span = Span {
                    col: cells.start,
                    cols: cells.len(),
                    color: color.unwrap_or(hsla(theme.foreground)),
                };
                paint_underline(window, &g, *r, UnderlineKind::Single, &span);
            }
            window.paint_layer(|window| {
                for (r, row) in visible_rows.iter().enumerate() {
                    for (kind, span) in &row.underlines {
                        paint_underline(window, &g, r, *kind, span);
                    }
                    for span in &row.strikes {
                        let b = g.cells_bounds(span.col, r, span.cols);
                        window.paint_strikethrough(
                            point(b.left(), g.strike_y(r)),
                            b.size.width,
                            &StrikethroughStyle {
                                thickness: g.stroke(),
                                color: Some(span.color),
                            },
                        );
                    }
                }
            });
            if let Some(c) = cursor {
                let b = g.cells_bounds(c.col, c.row, c.cols);
                let stroke = g.stroke();
                match c.shape {
                    CursorShape::Block => {}
                    CursorShape::Beam => {
                        let beam = Bounds::new(b.origin, size(stroke.max(px(1.5)), b.size.height));
                        window.paint_quad(fill(beam, c.color));
                    }
                    CursorShape::Underline => {
                        let h = stroke * 2.;
                        let under =
                            Bounds::new(point(b.left(), b.bottom() - h), size(b.size.width, h));
                        window.paint_quad(fill(under, c.color));
                    }
                    CursorShape::HollowBlock => {
                        window.paint_quad(outline(b, c.color, gpui::BorderStyle::Solid));
                    }
                }
            }
        });
        let stats = view.grid.last_sync();
        trace::line(
            "paint",
            self.view.entity_id(),
            format_args!(
                "rev={} prepare_us={prepare_us} paint_us={} rows_prepared={} shaped={} glyphs={glyphs}",
                screen.rev,
                started.elapsed().as_micros(),
                stats.rows_prepared,
                view.shaped,
            ),
        );
    }
}

/// Search-match highlight tints (`(found, found_current)`) from the active
/// `Theme` global, falling back to the thread-local scheme when `Theme` hasn't
/// been initialised.
fn find_highlight_colors(cx: &App) -> (Hsla, Hsla) {
    let palette = cx
        .try_global::<chasm_ui::theme::Theme>()
        .map(|t| t.palette)
        .unwrap_or_else(chasm_ui::theme::Palette::current);
    (palette.found, palette.found_current)
}

/// A cursor to paint.
#[derive(Clone, Copy)]
struct PaintedCursor {
    row: usize,
    col: usize,
    /// 2 on a wide grapheme.
    cols: usize,
    shape: CursorShape,
    color: Hsla,
    /// The glyph's colour under a block cursor.
    text: Hsla,
}

/// The cursor, if it's shown. It's the theme's cursor colour, unless the
/// cell under it already has that background: then the cell's colours
/// swap. Unfocused, or a block in its blink's off phase, it's hollow;
/// another shape in its off phase isn't shown.
fn cursor(
    view: &TerminalView,
    theme: &TerminalTheme,
    focused: bool,
    blink_off: bool,
) -> Option<PaintedCursor> {
    let screen = view.screen()?;
    let cursor = screen.cursor;
    let (row, mut col) = (usize::from(cursor.row), usize::from(cursor.col));
    if !cursor.visible || row >= screen.rows.len() || col >= usize::from(screen.size.0) {
        return None;
    }
    let cells = &screen.rows[row].cells;
    let width = |c: usize| cells.get(c).map(|cell| cell.width);
    let mut cols = 1;
    if width(col) == Some(Width::Spacer) && col > 0 && width(col - 1) == Some(Width::Wide) {
        col -= 1;
    }
    if width(col) == Some(Width::Wide) && width(col + 1) == Some(Width::Spacer) {
        cols = 2;
    }
    let shape = match cursor.shape {
        _ if !focused => CursorShape::HollowBlock,
        CursorShape::Block if blink_off => CursorShape::HollowBlock,
        _ if blink_off => return None,
        shape => shape,
    };
    let (fg, bg) = cells
        .get(col)
        .map_or((theme.foreground, theme.background), |cell| {
            cell_colors(cell, theme, &screen.palette)
        });
    let (color, mut text) = if shape == CursorShape::HollowBlock {
        // An outline the cell's own background would hide takes its text's
        // colour.
        if bg == theme.hollow_cursor {
            (fg, fg)
        } else {
            (theme.hollow_cursor, fg)
        }
    } else if bg == theme.cursor {
        (fg, bg)
    } else {
        (theme.cursor, theme.cursor_text)
    };
    if shape == CursorShape::Block && screen.default_colors.cursor.is_some() {
        text = readable_cursor_text(color, text, theme.foreground);
    }
    Some(PaintedCursor {
        row,
        col,
        cols,
        shape,
        color: hsla(color),
        text: hsla(text),
    })
}

/// Ensures text under an OSC 12 custom block cursor stays legible when the
/// program's cursor colour clashes with the theme's default `cursor_text`.
fn readable_cursor_text(cursor: Rgb, cursor_text: Rgb, foreground: Rgb) -> Rgb {
    const MIN_CONTRAST: f64 = 4.5;
    if rgb_contrast(cursor_text, cursor) >= MIN_CONTRAST {
        return cursor_text;
    }
    if rgb_contrast(foreground, cursor) >= MIN_CONTRAST {
        return foreground;
    }
    let black = Rgb { r: 0, g: 0, b: 0 };
    let white = Rgb {
        r: 255,
        g: 255,
        b: 255,
    };
    if rgb_contrast(black, cursor) >= rgb_contrast(white, cursor) {
        black
    } else {
        white
    }
}

fn srgb_luminance(c: Rgb) -> f64 {
    let channel = |v: u8| {
        let s = f64::from(v) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b)
}

fn rgb_contrast(a: Rgb, b: Rgb) -> f64 {
    let la = srgb_luminance(a);
    let lb = srgb_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Paints padding round the `cols` columns of `g`'s grid, out to `bounds`.
/// Above and below the rows, the edge rows' spans reach the corners; beside
/// them, each row's edge cells do.
fn paint_padding<S>(
    window: &mut Window,
    g: &CellGeometry,
    bounds: Bounds<Pixels>,
    mode: PaddingColor,
    rows: &[PreparedRow<S>],
    cols: usize,
) {
    let x = |col: usize| match col {
        0 => bounds.left(),
        c if c >= cols => bounds.right(),
        c => g.col_x(c),
    };
    let bands = [
        (
            padding::edge_spans(mode, rows.first(), cols),
            bounds.top(),
            g.row_y(0),
        ),
        (
            padding::edge_spans(mode, rows.last(), cols),
            g.row_y(rows.len()),
            bounds.bottom(),
        ),
    ];
    for (spans, top, bottom) in bands {
        if bottom <= top {
            continue;
        }
        for span in spans {
            let band = Bounds::from_corners(
                point(x(span.col), top),
                point(x(span.col + span.cols), bottom),
            );
            window.paint_quad(fill(band, span.color));
        }
    }
    let sides = [
        (bounds.left(), g.col_x(0), false),
        (g.col_x(cols), bounds.right(), true),
    ];
    for (left, right, last) in sides {
        if right <= left {
            continue;
        }
        let color = |r: usize| {
            let (first, end) = padding::side_colors(&rows[r], cols);
            if last { end } else { first }
        };
        // Rows beside each other in one colour are one quad.
        let mut r = 0;
        while r < rows.len() {
            let start = r;
            let c = color(r);
            while r < rows.len() && color(r) == c {
                r += 1;
            }
            if let Some(c) = c {
                let side =
                    Bounds::from_corners(point(left, g.row_y(start)), point(right, g.row_y(r)));
                window.paint_quad(fill(side, c));
            }
        }
    }
}

fn paint_underline(
    window: &mut Window,
    g: &CellGeometry,
    row: usize,
    kind: UnderlineKind,
    span: &Span,
) {
    let b = g.cells_bounds(span.col, row, span.cols);
    let y = g.underline_y(row);
    let stroke = g.stroke();
    let line = |window: &mut Window, y: Pixels, wavy: bool| {
        window.paint_underline(
            point(b.left(), y),
            b.size.width,
            &UnderlineStyle {
                thickness: stroke,
                color: Some(span.color),
                wavy,
            },
        );
    };
    match kind {
        UnderlineKind::Single => line(window, y, false),
        UnderlineKind::Curl => line(window, y, true),
        UnderlineKind::Double => {
            line(window, y, false);
            line(window, y + stroke * 2., false);
        }
        UnderlineKind::Dotted | UnderlineKind::Dashed => {
            let (on, period) = if kind == UnderlineKind::Dotted {
                (stroke, stroke * 2.)
            } else {
                (stroke * 3., stroke * 5.)
            };
            // The pattern's phase is the grid's, so adjacent spans and
            // repaints line up.
            let start = g.col_x(0);
            let mut x = b.left() - ((b.left() - start) % period);
            while x < b.right() {
                let left = x.max(b.left());
                let right = (x + on).min(b.right());
                if right > left {
                    window.paint_quad(fill(
                        Bounds::from_corners(point(left, y), point(right, y + stroke)),
                        span.color,
                    ));
                }
                x += period;
            }
        }
    }
}
