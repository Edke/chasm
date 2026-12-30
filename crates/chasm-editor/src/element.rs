//! Lays out, paints and hit-tests the editor's soft-wrapped text.

use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, ContentMask, DispatchPhase, ElementId, ElementInputHandler,
    Entity, GlobalElementId, Hsla, InspectorElementId, LayoutId, MouseMoveEvent, Pixels, Point,
    SharedString, Style, TextAlign, TextRun, UnderlineStyle, Window, WrappedLine, fill, point,
    prelude::*, px, relative, size,
};

use crate::buffer::Affinity;
use crate::chips::{Chip, DisplayMap, Span, display_parts};
use crate::editor::{Editor, EditorStyle};
use crate::movement::RowGeometry;

/// Inputs that can change shaped text or its row geometry. Selection and scroll
/// are intentionally absent: they only reposition or decorate that geometry.
#[derive(Clone, PartialEq)]
struct MeasureKey {
    revision: u64,
    style: EditorStyle,
    marked: Option<Range<usize>>,
    read_only: bool,
    shaping_epoch: u64,
}

impl MeasureKey {
    fn new(editor: &Editor, style: EditorStyle) -> Self {
        Self {
            revision: editor.buffer.revision(),
            style,
            marked: editor.buffer.marked(),
            read_only: editor.read_only,
            shaping_epoch: editor.shaping_epoch,
        }
    }
}

/// Shaped lines and row geometry for a `(MeasureKey, wrap_width)` pair,
/// shared between `request_layout` (`wrapped_rows` / `fit_size`) and `prepaint`.
#[derive(Clone)]
struct ShapedText {
    lines: Rc<Vec<Line>>,
    rows: Rc<Vec<Row>>,
    map: Rc<DisplayMap>,
    chips: Rc<Vec<ChipPaint>>,
    content_height: Pixels,
}

#[derive(Default)]
pub(crate) struct MeasureCache {
    /// Cached unwrapped longest line width and line count for `fit_size`.
    unwrapped: Option<(MeasureKey, Pixels, usize)>,
    /// Cached wrapped text shape for `(MeasureKey, wrap_width)`.
    wrapped: Option<(MeasureKey, Pixels, ShapedText)>,
}

/// Inputs that can change shaped text or its row geometry. Selection and scroll
/// are intentionally absent: they only reposition or decorate that geometry.
#[derive(Clone, PartialEq)]
struct LayoutKey {
    measure: MeasureKey,
    wrap_width: Pixels,
    placeholder: Option<SharedString>,
    placeholder_single_line: bool,
}

impl LayoutKey {
    fn new(
        editor: &Editor,
        style: EditorStyle,
        wrap_width: Pixels,
        bounds: Bounds<Pixels>,
    ) -> Self {
        let placeholder = if editor.buffer.text().is_empty() && editor.buffer.marked().is_none() {
            editor.placeholder.clone()
        } else {
            None
        };
        let placeholder_single_line = placeholder.is_some()
            && bounds.size.height - style.padding_top - style.padding_bottom
                < style.line_height * 2.;
        Self {
            measure: MeasureKey::new(editor, style),
            wrap_width,
            placeholder,
            placeholder_single_line,
        }
    }
}

/// The text as last laid out, in window coordinates.
#[derive(Clone)]
pub(crate) struct Layout {
    key: LayoutKey,
    /// Buffer revision the layout was built from.
    pub revision: u64,
    pub bounds: Bounds<Pixels>,
    /// Window position of the text's top-left corner, after scrolling.
    pub origin: Point<Pixels>,
    pub line_height: Pixels,
    pub wrap_width: Pixels,
    /// Height of the text plus padding, before scrolling.
    pub content_height: Pixels,
    lines: Rc<Vec<Line>>,
    placeholder_lines: Rc<Vec<WrappedLine>>,
    /// Rows' and lines' offsets are in the laid-out text, which shows
    /// chips' labels in place of their text; the map converts.
    rows: Rc<Vec<Row>>,
    map: Rc<DisplayMap>,
    pub chips: Rc<Vec<ChipPaint>>,
}

/// How a chip is drawn: where its label is in the laid-out text, and
/// its icon's place.
pub(crate) struct ChipPaint {
    pub buffer: Range<usize>,
    pub display: Range<usize>,
    pub icon: Option<(Range<usize>, SharedString, Hsla)>,
    pub background: Hsla,
    pub border: Option<Hsla>,
    pub tooltip: Option<SharedString>,
}

struct Line {
    start: usize,
    /// Top of the line relative to `origin`.
    y: Pixels,
    shaped: WrappedLine,
}

struct Row {
    range: Range<usize>,
    line: usize,
    /// Top of the row relative to `origin`.
    y: Pixels,
}

impl Layout {
    /// The laid-out text's length.
    fn len(&self) -> usize {
        self.rows.last().map_or(0, |row| row.range.end)
    }

    /// The laid-out offset of buffer `offset`, within the text.
    fn shown(&self, offset: usize, end: bool) -> usize {
        self.map.to_display(offset, end).min(self.len())
    }

    /// x of laid-out `offset` on `row`, relative to `origin`.
    fn x_on_row(&self, row: &Row, offset: usize) -> Pixels {
        let line = &self.lines[row.line];
        let layout = &line.shaped.unwrapped_layout;
        layout.x_for_index(offset - line.start) - layout.x_for_index(row.range.start - line.start)
    }

    /// The caret position closest to a window position.
    pub fn hit(&self, position: Point<Pixels>) -> (usize, Affinity) {
        let local = position - self.origin;
        let row = self
            .rows
            .iter()
            .rposition(|row| row.y <= local.y)
            .unwrap_or(0);
        if local.y < Pixels::ZERO {
            return (0, Affinity::Downstream);
        }
        if local.y >= self.rows[row].y + self.line_height && row == self.rows.len() - 1 {
            return (self.map.to_buffer(self.len()), Affinity::Downstream);
        }
        let offset = self.offset_at(row, local.x.as_f32());
        (offset, self.affinity_on_row(row, offset))
    }

    pub fn caret_bounds(&self, offset: usize, affinity: Affinity) -> Bounds<Pixels> {
        let row = &self.rows[self.row_for(offset, affinity)];
        let x = self.x_on_row(row, self.shown(offset, false));
        Bounds::new(
            self.origin + point(x, row.y),
            size(px(0.), self.line_height),
        )
    }

    /// One rectangle per visual row covered by `range`. With `to_edge`, rows
    /// the range continues past extend to the wrap width, as selections do.
    pub fn range_rects(&self, range: Range<usize>, to_edge: bool) -> Vec<Bounds<Pixels>> {
        self.shown_rects(
            self.shown(range.start, false)..self.shown(range.end, true),
            to_edge,
        )
    }

    /// [`Layout::range_rects`] of a range of the laid-out text.
    fn shown_rects(&self, range: Range<usize>, to_edge: bool) -> Vec<Bounds<Pixels>> {
        let range = range.start.min(self.len())..range.end.min(self.len());
        let mut rects = Vec::new();
        for row in self.rows.iter() {
            if row.range.end < range.start || row.range.start > range.end {
                continue;
            }
            if row.range.end == range.start && !(range.is_empty() && row.range.is_empty()) {
                continue;
            }
            if row.range.start == range.end && !range.is_empty() {
                continue;
            }
            let start = range.start.max(row.range.start);
            let end = range.end.min(row.range.end);
            let x0 = self.x_on_row(row, start);
            let mut x1 = self.x_on_row(row, end);
            if to_edge && range.end > row.range.end {
                x1 = x1.max(self.wrap_width);
            }
            rects.push(Bounds::from_corners(
                self.origin + point(x0, row.y),
                self.origin + point(x1, row.y + self.line_height),
            ));
        }
        rects
    }

    /// The text range and row bounds of the chip at a window position.
    pub fn chip_at(&self, position: Point<Pixels>) -> Option<(Range<usize>, Bounds<Pixels>)> {
        self.chips.iter().find_map(|chip| {
            self.shown_rects(chip.display.clone(), false)
                .into_iter()
                .find(|r| r.contains(&position))
                .map(|bounds| (chip.buffer.clone(), bounds))
        })
    }

    /// Each chip's boxes, one per row it is on, in window coordinates.
    pub fn chip_rects(&self) -> Vec<(&ChipPaint, Vec<Bounds<Pixels>>)> {
        (self.chips.iter())
            .map(|chip| (chip, self.shown_rects(chip.display.clone(), false)))
            .collect()
    }
}

impl RowGeometry for Layout {
    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn row_range(&self, row: usize) -> Range<usize> {
        let range = &self.rows[row].range;
        self.map.to_buffer(range.start)..self.map.to_buffer(range.end)
    }

    fn position(&self, offset: usize, affinity: Affinity) -> (usize, f32) {
        let ix = self.row_for(offset, affinity);
        let x = self.x_on_row(&self.rows[ix], self.shown(offset, false));
        (ix, x.as_f32())
    }

    fn offset_at(&self, row: usize, x: f32) -> usize {
        let row = &self.rows[row];
        let line = &self.lines[row.line];
        let y = row.y - line.y + self.line_height / 2.;
        let index = line
            .shaped
            .closest_index_for_position(point(px(x), y), self.line_height)
            .unwrap_or_else(|ix| ix);
        let shown = (line.start + index).clamp(row.range.start, row.range.end);
        self.map.to_buffer(shown)
    }
}

pub(crate) struct EditorElement {
    pub editor: Entity<Editor>,
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = Rc<Layout>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        if self.editor.read(cx).style.fit_content {
            let editor = self.editor.clone();
            let layout = window.request_measured_layout(
                Style::default(),
                move |known, available, window, cx| {
                    let width = known.width.or(match available.width {
                        AvailableSpace::Definite(width) => Some(width),
                        _ => None,
                    });
                    fit_size(editor.read(cx), width, window)
                },
            );
            return (layout, ());
        }
        if let Some((min, max)) = self.editor.read(cx).style.grow_rows {
            let editor = self.editor.clone();
            let mut style = Style::default();
            style.size.width = relative(1.).into();
            // In a parent with less room than its rows take, it scrolls.
            style.max_size.height = relative(1.).into();
            let layout =
                window.request_measured_layout(style, move |known, available, window, cx| {
                    let width = known.width.or(match available.width {
                        AvailableSpace::Definite(width) => Some(width),
                        _ => None,
                    });
                    let editor = editor.read(cx);
                    let style = editor.style.snapped(window);
                    let width = width.unwrap_or_default();
                    let rows = wrapped_rows(editor, &style, width - style.padding_x * 2., window);
                    size(
                        width,
                        style.line_height * rows.clamp(min, max) as f32
                            + style.padding_top
                            + style.padding_bottom,
                    )
                });
            return (layout, ());
        }
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Rc<Layout> {
        let _timing = crate::timing::span("editor-layout");
        let editor = self.editor.read(cx);
        let style = editor.style.snapped(window);
        let wrap_width = (bounds.size.width - style.padding_x * 2.).max(px(1.));

        let key = LayoutKey::new(editor, style.clone(), wrap_width, bounds);
        let mut layout =
            if let Some(previous) = editor.layout.as_ref().filter(|layout| layout.key == key) {
                (**previous).clone()
            } else {
                shape(editor, key, bounds, window)
            };
        // Scroll and window position can change without reshaping the text.
        layout.bounds = bounds;
        layout.origin = Point::default();
        let max_scroll = (layout.content_height - bounds.size.height).max(Pixels::ZERO);
        let selection = editor.buffer.selection();
        let mut scroll_y = editor.scroll_y;
        let len = editor.buffer.len();
        let shown = editor.reveal.clone().filter(|range| range.end <= len);
        if let Some(range) = shown {
            let start = layout.caret_bounds(range.start, Affinity::Downstream);
            let end = layout.caret_bounds(range.end, Affinity::Upstream);
            let top = start.origin.y + style.padding_top;
            let bottom = end.origin.y + style.padding_top + style.line_height;
            let margin = style.line_height * 2.;
            if top - margin < scroll_y || bottom - top + margin * 2. > bounds.size.height {
                scroll_y = top - margin;
            } else if bottom + margin > scroll_y + bounds.size.height {
                scroll_y = bottom + margin - bounds.size.height;
            }
        } else if editor.autoscroll {
            let caret = layout.caret_bounds(selection.head, selection.affinity);
            let top = caret.origin.y + style.padding_top;
            let bottom = top + style.line_height;
            let margin = style.line_height;
            if top - margin < scroll_y {
                scroll_y = top - margin;
            } else if bottom + margin > scroll_y + bounds.size.height {
                scroll_y = bottom + margin - bounds.size.height;
            }
        }
        scroll_y = scroll_y.clamp(Pixels::ZERO, max_scroll);
        layout.origin = bounds.origin + point(style.padding_x, style.padding_top - scroll_y);

        let layout = Rc::new(layout);
        self.editor.update(cx, |editor, _| {
            editor.scroll_y = scroll_y;
            editor.autoscroll = false;
            editor.reveal = None;
            editor.layout = Some(layout.clone());
        });
        layout
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        layout: &mut Rc<Layout>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let editor = self.editor.read(cx);
        let style = layout.key.measure.style.clone();
        let focus_handle = editor.focus_handle.clone();
        let selection = editor.buffer.selection();
        let selected_ranges = editor.selected_ranges();
        // As in AppKit, an inactive window shows no caret and a gray selection.
        let focused = focus_handle.is_focused(window) && window.is_window_active();
        let caret_on = editor.caret_on;
        let read_only = editor.read_only;
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.editor.clone()),
            cx,
        );

        let decorations = editor
            .decorations
            .as_ref()
            .filter(|d| d.revision == layout.revision)
            .map(|d| d.ranges.clone());
        // Scrolled text stops at the padding rather than running on into
        // it, so it never slides beneath what sits above or below.
        let bounds = if layout.content_height > bounds.size.height {
            Bounds::from_corners(
                bounds.origin + point(px(0.), style.padding_top),
                bounds.bottom_right() - point(px(0.), style.padding_bottom),
            )
        } else {
            bounds
        };
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            // A pill reaches 2px past its text on either side.
            for (range, color) in decorations.into_iter().flatten() {
                for rect in layout.range_rects(range, false) {
                    if rect.bottom() < bounds.top() || rect.top() > bounds.bottom() {
                        continue;
                    }
                    let rect = Bounds::new(
                        rect.origin - point(px(2.), px(0.)),
                        size(rect.size.width + px(4.), rect.size.height),
                    );
                    window.paint_quad(fill(rect, color).corner_radii(px(4.)));
                }
            }
            for (chip, rects) in layout.chip_rects() {
                paint_chip(chip, &rects, layout, &style, bounds, window, cx);
            }
            let color = if focused {
                style.selection
            } else {
                style.inactive_selection
            };
            // The extra selections, less those the selection replaces, then
            // the selection.
            for range in selected_ranges {
                for rect in layout.range_rects(range, true) {
                    if rect.bottom() >= bounds.top() && rect.top() <= bounds.bottom() {
                        window.paint_quad(fill(rect, color));
                    }
                }
            }

            for line in layout.lines.iter() {
                let top = layout.origin.y + line.y;
                let height = layout.line_height * (line.shaped.wrap_boundaries().len() + 1);
                if top + height < bounds.top() || top > bounds.bottom() {
                    continue;
                }
                line.shaped
                    .paint(
                        point(layout.origin.x, top),
                        layout.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .ok();
            }

            if !layout.placeholder_lines.is_empty() {
                let mut y = layout.origin.y;
                for line in layout.placeholder_lines.iter() {
                    let height = layout.line_height * (line.wrap_boundaries().len() + 1);
                    if y + height >= bounds.top() && y <= bounds.bottom() {
                        line.paint(
                            point(layout.origin.x, y),
                            layout.line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        )
                        .ok();
                    }
                    y += height;
                }
            }

            if focused && selection.is_empty() && caret_on && !read_only {
                let caret = layout.caret_bounds(selection.head, selection.affinity);
                window.paint_quad(fill(
                    Bounds::new(caret.origin, size(px(2.), caret.size.height)),
                    style.caret,
                ));
            }
        });
        crate::timing::painted(self.editor.entity_id());
        if focused {
            self.editor
                .update(cx, |editor, cx| editor.painted_focused(cx));
        }
        if self.editor.read(cx).is_selecting() {
            let editor = self.editor.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    editor.update(cx, |editor, cx| editor.on_mouse_move(event, window, cx));
                }
            });
        }
    }
}

/// Paints `chip`'s box on each of `rects`, its rows, and its icon.
fn paint_chip(
    chip: &ChipPaint,
    rects: &[Bounds<Pixels>],
    layout: &Layout,
    style: &EditorStyle,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    // The box is a little shorter than the row, centered on the text.
    let inset = ((style.line_height - style.font_size * 1.3) / 2.).max(px(0.));
    let last = rects.len().saturating_sub(1);
    for (ix, rect) in rects.iter().enumerate() {
        if rect.bottom() < bounds.top() || rect.top() > bounds.bottom() {
            continue;
        }
        let rect = Bounds::from_corners(
            rect.origin + point(px(0.), inset),
            rect.bottom_right() - point(px(0.), inset),
        );
        let radius = px(5.);
        let (opens, closes) = (ix == 0, ix == last);
        let corner = |on: bool| if on { radius } else { px(0.) };
        let border = if chip.border.is_some() {
            px(1.)
        } else {
            px(0.)
        };
        let edge = |on: bool| if on { border } else { px(0.) };
        window.paint_quad(gpui::quad(
            rect,
            gpui::Corners {
                top_left: corner(opens),
                bottom_left: corner(opens),
                top_right: corner(closes),
                bottom_right: corner(closes),
            },
            chip.background,
            gpui::Edges {
                top: border,
                bottom: border,
                left: edge(opens),
                right: edge(closes),
            },
            chip.border.unwrap_or_default(),
            gpui::BorderStyle::Solid,
        ));
    }
    if let Some((range, path, color)) = &chip.icon
        && let Some(place) = layout.shown_rects(range.clone(), false).first()
    {
        let size_px = (style.font_size * 0.9).min(place.size.width);
        let origin = point(
            place.left() + (place.size.width - size_px) / 2. - px(1.),
            place.top() + (place.size.height - size_px) / 2.,
        );
        window
            .paint_svg(
                Bounds::new(origin, size(size_px, size_px)),
                path.clone(),
                None,
                gpui::TransformationMatrix::unit(),
                *color,
                cx,
            )
            .ok();
    }
}

/// Shapes `editor`'s text into lines and rows for `key` and `wrap_width`,
/// reusing the cached shape from `editor.layout` or `editor.measure_cache`.
fn wrapped_text(
    editor: &Editor,
    key: &MeasureKey,
    wrap_width: Pixels,
    window: &mut Window,
) -> ShapedText {
    let wrap_width = wrap_width.max(px(1.));
    if let Some(layout) = editor.layout.as_ref()
        && layout.key.wrap_width == wrap_width
        && layout.key.measure == *key
    {
        return ShapedText {
            lines: layout.lines.clone(),
            rows: layout.rows.clone(),
            map: layout.map.clone(),
            chips: layout.chips.clone(),
            content_height: layout.content_height,
        };
    }
    if let Some((cached_key, cached_width, shaped)) = editor.measure_cache.borrow().wrapped.as_ref()
        && *cached_width == wrap_width
        && *cached_key == *key
    {
        return shaped.clone();
    }
    #[cfg(test)]
    tests::SHAPE_CALLS.with(|n| n.set(n.get() + 1));
    let style = &key.style;
    let Shown {
        text,
        runs,
        map,
        chips,
    } = shown(editor, key.marked.clone(), style);
    let shaped = window
        .text_system()
        .shape_text(text, style.font_size, &runs, Some(wrap_width), None)
        .unwrap_or_default();

    let mut lines = Vec::with_capacity(shaped.len());
    let mut rows = Vec::new();
    let mut start = 0;
    let mut y = Pixels::ZERO;
    for (line_ix, shaped) in shaped.into_iter().enumerate() {
        let layout = &shaped.unwrapped_layout;
        let mut row_start = start;
        let mut row_y = y;
        for boundary in shaped.wrap_boundaries() {
            let end = start + layout.runs[boundary.run_ix].glyphs[boundary.glyph_ix].index;
            rows.push(Row {
                range: row_start..end,
                line: line_ix,
                y: row_y,
            });
            row_start = end;
            row_y += style.line_height;
        }
        rows.push(Row {
            range: row_start..start + shaped.len(),
            line: line_ix,
            y: row_y,
        });
        let len = shaped.len();
        lines.push(Line { start, y, shaped });
        start += len + 1;
        y = row_y + style.line_height;
    }

    let content_height = y + style.padding_top + style.padding_bottom;
    let result = ShapedText {
        lines: Rc::new(lines),
        rows: Rc::new(rows),
        map: Rc::new(map),
        chips: Rc::new(chips),
        content_height,
    };
    editor.measure_cache.borrow_mut().wrapped = Some((key.clone(), wrap_width, result.clone()));
    result
}

/// Shapes `editor`'s text into lines and rows.
fn shape(editor: &Editor, key: LayoutKey, bounds: Bounds<Pixels>, window: &mut Window) -> Layout {
    let style = &key.measure.style;
    let line_height = style.line_height;
    let wrap_width = key.wrap_width;
    let revision = key.measure.revision;
    let shaped = wrapped_text(editor, &key.measure, wrap_width, window);

    let placeholder_lines = match &key.placeholder {
        Some(placeholder) => {
            let run = TextRun {
                len: placeholder.len(),
                font: style.font.clone(),
                color: style.faint,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let line_clamp = key.placeholder_single_line.then_some(1);
            window
                .text_system()
                .shape_text(
                    placeholder.clone(),
                    style.font_size,
                    &[run],
                    Some(wrap_width),
                    line_clamp,
                )
                .unwrap_or_default()
                .into_vec()
        }
        None => Vec::new(),
    };

    Layout {
        key,
        revision,
        bounds,
        origin: Point::default(),
        line_height,
        wrap_width,
        content_height: shaped.content_height,
        lines: shaped.lines,
        placeholder_lines: Rc::new(placeholder_lines),
        rows: shaped.rows,
        map: shaped.map,
        chips: shaped.chips,
    }
}

/// The text as laid out, chips' labels in place of their text.
struct Shown {
    text: SharedString,
    runs: Vec<TextRun>,
    map: DisplayMap,
    chips: Vec<ChipPaint>,
}

/// `editor`'s text as laid out, with the IME composition `marked`.
fn shown(editor: &Editor, marked: Option<Range<usize>>, style: &EditorStyle) -> Shown {
    let buffer = editor.buffer.text();
    let base = text_color(editor.read_only, style);
    let chips: &[Chip] = editor.current_chips().map_or(&[], |c| &c.list);
    let mut text = String::with_capacity(buffer.len());
    // The laid-out text's parts and their colors, in order.
    let mut parts: Vec<(Range<usize>, Hsla)> = Vec::new();
    let mut push = |text: &mut String, part: &str, color: Hsla| {
        let start = text.len();
        text.push_str(part);
        if !part.is_empty() {
            parts.push((start..text.len(), color));
        }
    };
    let mut map = DisplayMap::default();
    let mut paints = Vec::new();
    let mut at = 0;
    for chip in chips {
        push(&mut text, &buffer[at..chip.range.start], base);
        let start = text.len();
        let mut icon = None;
        for (ix, (part, color)) in display_parts(chip).into_iter().enumerate() {
            let from = text.len();
            push(&mut text, &part, color.unwrap_or(base));
            if ix == 1
                && let Some(path) = &chip.icon
            {
                icon = Some((from..text.len(), path.clone(), chip.icon_color));
            }
        }
        map.spans.push(Span {
            buffer: chip.range.clone(),
            display: start..text.len(),
        });
        paints.push(ChipPaint {
            buffer: chip.range.clone(),
            display: start..text.len(),
            icon,
            background: chip.background,
            border: chip.border,
            tooltip: chip.tooltip.clone(),
        });
        at = chip.range.end;
    }
    push(&mut text, &buffer[at..], base);
    let marked = marked.map(|m| map.to_display(m.start, false)..map.to_display(m.end, true));
    // The emphasized ranges of the laid-out text, which a chip never overlaps.
    let emphasis: Vec<(Range<usize>, Hsla)> = editor
        .emphasis
        .as_ref()
        .filter(|d| d.revision == editor.buffer.revision())
        .map(|d| {
            (d.ranges.iter())
                .map(|(r, c)| {
                    (
                        map.to_display(r.start, false)..map.to_display(r.end, true),
                        *c,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut runs = Vec::new();
    for (range, color) in parts {
        let mut cuts = vec![range.start, range.end];
        for (r, _) in &emphasis {
            cuts.extend([r.start, r.end].into_iter().filter(|c| range.contains(c)));
        }
        if let Some(m) = &marked {
            cuts.extend([m.start, m.end].into_iter().filter(|c| range.contains(c)));
        }
        cuts.sort_unstable();
        cuts.dedup();
        for w in cuts.windows(2) {
            let underline = marked
                .as_ref()
                .filter(|m| m.start <= w[0] && w[1] <= m.end)
                .map(|_| UnderlineStyle {
                    color: None,
                    thickness: px(1.),
                    wavy: false,
                });
            let emphasized = emphasis
                .iter()
                .find(|(r, _)| r.start <= w[0] && w[1] <= r.end);
            let mut font = style.font.clone();
            if emphasized.is_some() {
                font.weight = gpui::FontWeight::MEDIUM;
            }
            runs.push(TextRun {
                len: w[1] - w[0],
                font,
                color: emphasized.map_or(color, |(_, c)| *c),
                background_color: None,
                underline,
                strikethrough: None,
            });
        }
    }
    Shown {
        text: text.into(),
        runs,
        map,
        chips: paints,
    }
}

/// The size of `editor`'s text and padding: as wide as its longest line,
/// up to `max_width`, and as tall as its lines wrapped to that width.
fn fit_size(editor: &Editor, max_width: Option<Pixels>, window: &mut Window) -> gpui::Size<Pixels> {
    let style = editor.style.snapped(window);
    let key = MeasureKey::new(editor, style.clone());
    let pad_x = style.padding_x * 2.;
    let (longest, unwrapped_rows) = if let Some((cached_key, longest, rows)) =
        editor.measure_cache.borrow().unwrapped.as_ref()
        && *cached_key == key
    {
        (*longest, *rows)
    } else {
        #[cfg(test)]
        tests::SHAPE_CALLS.with(|n| n.set(n.get() + 1));
        let Shown { text, runs, .. } = shown(editor, key.marked.clone(), &style);
        let shaped = window
            .text_system()
            .shape_text(text, style.font_size, &runs, None, None)
            .unwrap_or_default();
        let longest = shaped
            .iter()
            .map(|line| line.unwrapped_layout.width)
            .fold(Pixels::ZERO, Pixels::max);
        let rows = shaped.len();
        editor.measure_cache.borrow_mut().unwrapped = Some((key.clone(), longest, rows));
        (longest, rows)
    };
    let natural = longest.ceil() + pad_x;
    let width = match max_width {
        // Rounded up so the measured width doesn't wrap the longest line.
        Some(max) => natural.min(max),
        None => natural,
    };
    let rows = if natural <= width {
        unwrapped_rows
    } else {
        wrapped_rows(editor, &style, width - pad_x, window)
    };
    size(
        width,
        style.line_height * rows.max(1) as f32 + style.padding_top + style.padding_bottom,
    )
}

/// How many rows `editor`'s text takes wrapped to `wrap_width`.
fn wrapped_rows(
    editor: &Editor,
    style: &EditorStyle,
    wrap_width: Pixels,
    window: &mut Window,
) -> usize {
    let key = MeasureKey::new(editor, style.clone());
    wrapped_text(editor, &key, wrap_width, window).rows.len()
}

/// How opaque text is while read-only, when the style has no color for it.
const READ_ONLY_OPACITY: f32 = 0.7;

fn text_color(read_only: bool, style: &EditorStyle) -> Hsla {
    match (read_only, style.read_only_text) {
        (true, Some(color)) => color,
        (true, None) => style.text.opacity(READ_ONLY_OPACITY),
        (false, _) => style.text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        pub(super) static SHAPE_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    fn reset_shapes() -> usize {
        SHAPE_CALLS.with(|n| n.replace(0))
    }

    #[gpui::test]
    fn late_command_emphasis_invalidates_layout(cx: &mut gpui::TestAppContext) {
        let editor = cx.new(|cx| Editor::new("/help", cx));
        editor.update(cx, |editor, cx| {
            let key = |editor: &Editor| {
                LayoutKey::new(editor, editor.style.clone(), px(400.), Bounds::default())
            };
            let plain = key(editor);
            editor.set_emphasis(vec![(0..5, gpui::red())], cx);
            let emphasized = key(editor);
            assert!(plain != emphasized);

            editor.set_emphasis(vec![(0..5, gpui::blue())], cx);
            let recolored = key(editor);
            assert!(emphasized != recolored);
            editor.set_emphasis(vec![(0..5, gpui::blue())], cx);
            editor.select_range(1..3, cx);
            editor.scroll_y = px(10.);
            editor.set_decorations(vec![(1..3, gpui::red())], cx);
            assert!(recolored == key(editor));

            editor.set_emphasis(vec![], cx);
            let cleared = key(editor);
            assert!(recolored != cleared);
            editor.set_emphasis(vec![], cx);
            assert!(cleared == key(editor));
            assert_eq!(plain.measure.revision, cleared.measure.revision);

            editor.set_emphasis(vec![(0..5, gpui::red())], cx);
            editor.set_text("plain", cx);
            let edited = key(editor);
            editor.set_emphasis(vec![], cx);
            assert!(edited == key(editor));
        });
    }

    #[gpui::test]
    fn grow_rows_caches_shapes_across_redraws_and_shares_with_prepaint(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, mut cx) = cx.add_window_view(|_, cx| {
            let mut editor = Editor::new("hello world this is a growing composer editor", cx);
            let mut style = editor.style.clone();
            style.grow_rows = Some((2, 12));
            editor.set_style(style, cx);
            editor
        });
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        // First draw shapes once (shared between request_layout and prepaint).
        assert_eq!(reset_shapes(), 1);

        // Redrawing without editing (e.g. caret blink, scroll, selection) shapes 0 times.
        for _ in 0..5 {
            editor.update(cx, |editor, cx| {
                editor.select_range(0..5, cx);
                cx.notify();
            });
            cx.run_until_parked_with_frame();
        }
        assert_eq!(reset_shapes(), 0);

        // Editing reshapes once total across request_layout + prepaint.
        editor.update(cx, |editor, cx| {
            editor.set_text("hello world updated text", cx);
        });
        cx.run_until_parked_with_frame();
        assert_eq!(reset_shapes(), 1);

        // Style change invalidates and reshapes once.
        editor.update(cx, |editor, cx| {
            let mut style = editor.style.clone();
            style.font_size = px(16.);
            editor.set_style(style, cx);
        });
        cx.run_until_parked_with_frame();
        assert_eq!(reset_shapes(), 1);
    }

    #[gpui::test]
    fn fit_content_caches_shapes_across_redraws(cx: &mut gpui::TestAppContext) {
        let (editor, mut cx) = cx.add_window_view(|_, cx| {
            let mut editor = Editor::new("short label", cx);
            let mut style = editor.style.clone();
            style.fit_content = true;
            editor.set_style(style, cx);
            editor
        });
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        // Initial draw: 1 unwrapped measure + 1 wrapped prepaint.
        let initial = reset_shapes();
        assert!(initial <= 2, "expected <= 2 initial shapes, got {initial}");

        // Subsequent redraws without edits shape 0 times.
        for _ in 0..5 {
            editor.update(cx, |_, cx| cx.notify());
            cx.run_until_parked_with_frame();
        }
        assert_eq!(reset_shapes(), 0);
    }
}
