//! A paragraph of inline text whose parts can differ in size and sit in
//! boxes, the way a browser lays out inline elements.
//!
//! gpui's `StyledText` shapes a paragraph at one font size and can only give
//! a run a background, so inline code can't be smaller, padded or bordered
//! like on GitHub and Slack. [`InlineText`] shapes each [`Segment`] at its own
//! size, breaks lines itself (after spaces and hyphens, around emoji, at
//! `\n`, and inside words too long for a line, at their `_`, `/`, `.` or
//! `::` where it can), puts every part of a line on one baseline and draws
//! chips around boxed segments, cut open where they wrap.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    AnyTooltip, AnyView, App, AvailableSpace, BorderStyle, Bounds, Corners, CursorStyle,
    DispatchPhase, Edges, Element, ElementId, Font, FontStyle, FontWeight, GlobalElementId, Hitbox,
    HitboxBehavior, Hsla, InspectorElementId, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ShapedLine, ShapedLineCursor, SharedString, Size,
    StrikethroughStyle, TextAlign, TextRun, TransformationMatrix, UnderlineStyle, WhiteSpace,
    Window, fill, point, px, quad, size,
};
use std::time::{Duration, Instant};

use crate::selectable::Select;

/// Inline text laid out like a browser paragraph, in the surrounding text
/// style.
pub struct InlineText {
    segments: Rc<[Segment]>,
    /// The segments' text joined together, if known.
    joined: Option<SharedString>,
    blank_line: Option<Pixels>,
    hanging: Pixels,
    select: Option<Select>,
    marked: Option<Marked>,
    inherit_cursor: bool,
    trailing: Option<Trailing>,
    fade: Option<Fade>,
    /// Whether its shaping is kept between frames.
    keeps: bool,
    laid: Rc<RefCell<Option<Laid>>>,
}

/// How opaque the last characters of a text being written are, so they
/// fade in. Characters are counted back from the end of everything being
/// written, which may go on past this text.
#[derive(Clone)]
pub struct Fade {
    /// Opacity by character from the end, the last first; characters
    /// past its end are opaque.
    pub alphas: Rc<[f32]>,
    /// Characters written after this text.
    pub after: usize,
}

impl Fade {
    /// The fade of the text `chars` characters before this one's.
    pub fn before(&self, chars: usize) -> Option<Fade> {
        let after = self.after + chars;
        (after < self.alphas.len()).then(|| Fade {
            alphas: self.alphas.clone(),
            after,
        })
    }
}

/// A box drawn after the text's last character, on its last line, such as
/// the caret of text still being written. It takes room in the line as an
/// unbreakable inline box would, moving to a line of its own when the last
/// one has none left, but adds nothing to the text.
#[derive(Clone)]
pub struct Trailing {
    pub size: Size<Pixels>,
    /// Space between the text and the box, unless the box starts a line.
    pub gap: Pixels,
    /// How far the box's bottom sits below the line's baseline.
    pub drop: Pixels,
    /// Paints the box at its bounds.
    pub paint: PaintBox,
}

/// Paints a box at its bounds.
pub type PaintBox = Rc<dyn Fn(Bounds<Pixels>, &mut Window, &mut App)>;

/// Part of a paragraph with one look. Unset fields keep the surrounding
/// text style.
#[derive(Clone, Default)]
pub struct Segment {
    pub text: SharedString,
    /// Keep the text and its byte offsets for selection and copy, but
    /// leave its place on screen to a replacement such as an image.
    pub hidden: bool,
    pub family: Option<SharedString>,
    /// OpenType features; `None` keeps the surrounding text's.
    pub features: Option<gpui::FontFeatures>,
    pub weight: Option<FontWeight>,
    pub italic: bool,
    /// Font size relative to the surrounding text.
    pub scale: Option<f32>,
    /// How far its baseline is above the line's, relative to the
    /// surrounding font size; below it if negative.
    pub rise: f32,
    pub color: Option<Hsla>,
    pub strike: bool,
    pub underline: bool,
    pub chip: Option<Chip>,
    /// Opened on click.
    pub link: Option<Link>,
}

/// What a linked segment opens.
#[derive(Clone)]
pub enum Link {
    /// A web or mail address, which the system opens.
    Url(SharedString),
    /// Something the app opens itself, named in a tooltip on hover.
    Action(Rc<LinkAction>),
}

/// Lets a host intercept external links, including links inside markup.
pub struct UrlOpener(pub fn(&str, &App));
impl gpui::Global for UrlOpener {}

impl Link {
    pub fn open(&self, window: &mut Window, cx: &mut App) {
        match self {
            Link::Url(url) => match cx.try_global::<UrlOpener>() {
                Some(opener) => (opener.0)(url, cx),
                None => cx.open_url(url),
            },
            Link::Action(action) => {
                cx.default_global::<LinkTip>().over = None;
                (action.open)(window, cx);
            }
        }
    }
}

/// A link the app opens, and what its tooltip says.
pub struct LinkAction {
    /// What the link opens, which also tells its tooltip from another's.
    pub target: SharedString,
    pub open: OpenLink,
    /// A Shift-click opens it too, elsewhere, rather than extend the text
    /// selection to it.
    pub shift: bool,
    pub tooltip: BuildTip,
    /// Opens the link's menu at the pointer on a right-click, instead of
    /// whatever the text around it offers.
    pub menu: Option<LinkMenu>,
}

/// Opens what a link links to.
pub type OpenLink = Box<dyn Fn(&mut Window, &mut App)>;

/// Opens a link's menu at a point in window coordinates.
pub type LinkMenu = Box<dyn Fn(Point<Pixels>, &mut Window, &mut App)>;

/// Builds a tooltip's view.
pub type BuildTip = Box<dyn Fn(&mut Window, &mut App) -> AnyView>;

/// How long the pointer rests on an app link before its tooltip shows.
const TIP_DELAY: Duration = Duration::from_millis(500);

/// The app link under the pointer, of every text in the app: a pointer
/// is on one link at a time.
#[derive(Default)]
struct LinkTip {
    over: Option<Over>,
}

impl gpui::Global for LinkTip {}

struct Over {
    target: SharedString,
    /// The part of the link under the pointer, where a wrapped link is in
    /// parts.
    bounds: Bounds<Pixels>,
    /// Where the pointer came onto it.
    at: Point<Pixels>,
    since: Instant,
    view: Option<AnyView>,
}

impl Over {
    fn is(&self, target: &SharedString, bounds: Bounds<Pixels>) -> bool {
        self.target == *target && self.bounds == bounds
    }
}

/// A box around a segment, like a CSS inline element's background, border
/// and padding. Where the segment wraps, the box is cut open.
#[derive(Clone)]
pub struct Chip {
    pub background: Hsla,
    pub border: Option<Hsla>,
    pub radius: Pixels,
    pub pad_x: Pixels,
    pub pad_top: Pixels,
    pub pad_bottom: Pixels,
    /// An icon before the text.
    pub icon: Option<Icon>,
    /// The box goes on around the next segment, which also has a chip:
    /// one box holds text in two looks. The next segment's chip gives
    /// only its background and border, and its icon is left out.
    pub joins_next: bool,
}

impl Chip {
    /// The chip with its padding and icon scaled by `zoom`.
    pub fn zoomed(self, zoom: f32) -> Self {
        Self {
            pad_x: self.pad_x * zoom,
            pad_top: self.pad_top * zoom,
            pad_bottom: self.pad_bottom * zoom,
            icon: self.icon.map(|icon| Icon {
                size: icon.size * zoom,
                gap: icon.gap * zoom,
                ..icon
            }),
            ..self
        }
    }
}

#[derive(Clone)]
pub struct Icon {
    pub path: SharedString,
    pub size: Pixels,
    /// Space between the icon and the text.
    pub gap: Pixels,
    /// Its color; the segment's text color by default.
    pub color: Option<Hsla>,
}

impl Chip {
    fn border_width(&self) -> Pixels {
        if self.border.is_some() {
            px(1.)
        } else {
            px(0.)
        }
    }
}

impl InlineText {
    /// Shared segments, such as a cache's, draw without a copy.
    pub fn new(segments: impl Into<Rc<[Segment]>>) -> Self {
        Self {
            segments: segments.into(),
            joined: None,
            blank_line: None,
            hanging: px(0.),
            select: None,
            marked: None,
            inherit_cursor: false,
            trailing: None,
            fade: None,
            keeps: false,
            laid: Rc::default(),
        }
    }

    /// Shapes the text once for as long as it is drawn, rather than in
    /// every frame. For long texts whose segments are the same `Rc` in each
    /// frame; others are shaped anew.
    pub fn keep_shape(mut self) -> Self {
        self.keeps = true;
        self
    }

    /// [`Self::new`] for segments whose texts join to `text`, which then
    /// needn't be joined again to select or fade it.
    pub fn new_joined(segments: impl Into<Rc<[Segment]>>, text: SharedString) -> Self {
        Self {
            joined: Some(text),
            ..Self::new(segments)
        }
    }

    /// Lets the text be selected. Its offsets are byte offsets in the
    /// segments' text joined together.
    pub fn selectable(mut self, select: Option<Select>) -> Self {
        if let Some(select) = &select
            && let Some(registry) = &select.registry
        {
            self.collect_text(registry, select.key);
        }
        self.select = select;
        self
    }

    /// Fills behind `ranges` of the text, in order, with `color`, under what a
    /// search found and the selection. Its shaping is the same as without.
    pub fn marked(mut self, ranges: Rc<[Range<usize>]>, color: Hsla) -> Self {
        self.marked = (!ranges.is_empty()).then_some(Marked::Uniform(ranges, color));
        self
    }

    /// Fills behind each `(range, color)` in `ranges`, in order, under what a
    /// search found and the selection. Its shaping is the same as without.
    pub fn marked_each(mut self, ranges: Rc<[(Range<usize>, Hsla)]>) -> Self {
        self.marked = (!ranges.is_empty()).then_some(Marked::Colored(ranges));
        self
    }

    /// Keep the surrounding control's cursor over selectable text.
    pub fn inherit_cursor(mut self) -> Self {
        self.inherit_cursor = true;
        self
    }

    /// Draws `trailing` after the text.
    pub fn trailing(mut self, trailing: Option<Trailing>) -> Self {
        self.trailing = trailing;
        self
    }

    /// Fades the last characters in as `fade` says.
    pub fn fade(mut self, fade: Option<Fade>) -> Self {
        self.fade = fade;
        self
    }

    fn collect_text(
        &self,
        registry: &crate::selectable::TextRegistry,
        key: crate::selectable::Key,
    ) {
        registry.borrow_mut().insert(key, self.text());
    }

    fn text(&self) -> SharedString {
        if let Some(text) = &self.joined {
            return text.clone();
        }
        match &*self.segments {
            [segment] => segment.text.clone(),
            segments => segments
                .iter()
                .map(|segment| segment.text.as_ref())
                .collect::<String>()
                .into(),
        }
    }

    /// How far in a line wrapped onto the next starts; lines after a
    /// line break start at the left.
    pub fn hanging(mut self, indent: Pixels) -> Self {
        self.hanging = indent;
        self
    }

    /// Height of an empty line; by default a full line.
    pub fn blank_line(mut self, height: Option<Pixels>) -> Self {
        self.blank_line = height;
        self
    }
}

/// Where a [`Fade`] falls in the segments' text joined together.
struct Fading {
    /// Where the first character that isn't opaque starts.
    from: usize,
    /// Where each character from `from` on starts.
    starts: Vec<usize>,
    fade: Fade,
}

impl Fading {
    fn new(fade: &Fade, text: &str) -> Option<Self> {
        let count = fade.alphas.len().checked_sub(fade.after)?;
        let mut starts: Vec<usize> = (text.char_indices().rev())
            .take(count)
            .map(|(ix, _)| ix)
            .collect();
        starts.reverse();
        Some(Self {
            from: *starts.first()?,
            starts,
            fade: fade.clone(),
        })
    }

    /// The opacity of the character at byte `ix`.
    fn alpha(&self, ix: usize) -> f32 {
        let at = self.starts.partition_point(|s| *s <= ix).saturating_sub(1);
        let back = self.starts.len() - 1 - at + self.fade.after;
        self.fade.alphas.get(back).copied().unwrap_or(1.)
    }
}

/// The segments' text between line breaks, each piece shaped at its
/// segment's size.
struct Shaped {
    pieces: Vec<Piece>,
    /// Line breaks after the last piece.
    trailing_breaks: usize,
    line_height: Pixels,
    /// Baseline offset from the top of a line, for the surrounding font.
    baseline: Pixels,
    blank_line: Pixels,
    align: TextAlign,
    /// Lines only break at `\n`.
    nowrap: bool,
    /// Where a wrapped line's continuation starts.
    hanging: Pixels,
    /// How far past its line the ink of a piece can reach: scaled text,
    /// and a chip's padding, border and icon.
    reach: Pixels,
}

struct Piece {
    segment: usize,
    /// Offset of the piece's text in the segments' text joined together.
    start: usize,
    line: ShapedLine,
    /// How far its baseline is above the line's.
    rise: Pixels,
    /// Line breaks between the previous piece and this one.
    breaks: usize,
    /// Width a chip adds before and after the text: border, padding, icon.
    lead: Pixels,
    trail: Pixels,
    /// Whether the piece's chip box opens before it and closes after it,
    /// rather than going on from the previous segment or into the next.
    opens: bool,
    closes: bool,
}

/// The text style a text was shaped in.
#[derive(Clone, PartialEq)]
struct Look {
    font: Font,
    font_size: Pixels,
    line_height: Pixels,
    color: Hsla,
    align: TextAlign,
    nowrap: bool,
    blank_line: Option<Pixels>,
    hanging: Pixels,
}

/// Lines and what they were broken for: the width, and whether words may
/// be cut to fit it.
type Broken = Rc<RefCell<Option<((Option<Pixels>, bool), Rc<Vec<Line>>)>>>;

/// What an [`InlineText`] that keeps its shaping has from the last frame.
/// Holding the segments, no others can take their address.
struct Kept {
    segments: Rc<[Segment]>,
    look: Look,
    shaped: Rc<Shaped>,
    broken: Broken,
}

struct Laid {
    shaped: Rc<Shaped>,
    wrap: Option<Pixels>,
    lines: Rc<Vec<Line>>,
    /// The line the trailing box is on and its left edge in it.
    trail: Option<(usize, Pixels)>,
}

/// Hitboxes inserted in prepaint.
pub struct Hitboxes {
    /// The I-beam over selectable text.
    text: Option<Hitbox>,
    /// Links' parts, where they are and what they open.
    links: Vec<(Hitbox, Bounds<Pixels>, Link)>,
}

impl InlineText {
    /// The surrounding text style it is shaped in.
    fn look(&self, window: &Window) -> Look {
        let style = window.text_style();
        let rem = window.rem_size();
        let font_size = style.font_size.to_pixels(rem);
        Look {
            font: style.font(),
            font_size,
            line_height: window.pixel_snap(style.line_height.to_pixels(font_size.into(), rem)),
            color: style.color,
            align: style.text_align,
            nowrap: style.white_space == WhiteSpace::Nowrap,
            blank_line: self.blank_line,
            hanging: self.hanging,
        }
    }
}

impl Element for InlineText {
    type RequestLayoutState = ();
    type PrepaintState = Hitboxes;

    fn id(&self) -> Option<ElementId> {
        let at = Rc::as_ptr(&self.segments).cast::<u8>() as usize;
        (self.keeps).then(|| ElementId::named_usize("inline-text", at))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let look = self.look(window);
        let (shaped, broken) = match id {
            Some(id) => window.with_element_state(id, |kept: Option<Kept>, window| {
                let kept = kept
                    .filter(|k| Rc::ptr_eq(&k.segments, &self.segments) && k.look == look)
                    .unwrap_or_else(|| Kept {
                        segments: self.segments.clone(),
                        shaped: Rc::new(shape(&self.segments, &look, window, cx)),
                        look,
                        broken: Broken::default(),
                    });
                ((kept.shaped.clone(), kept.broken.clone()), kept)
            }),
            None => {
                let shaped = shape(&self.segments, &look, window, cx);
                (Rc::new(shaped), Broken::default())
            }
        };
        let laid = self.laid.clone();
        let trailing = self.trailing.as_ref().map(|t| (t.gap, t.size.width));
        let last = std::cell::Cell::new(None);
        let layout_id =
            window.request_measured_layout(Default::default(), move |known, available, _, _| {
                // Words are only cut to fit a definite width; min-content
                // keeps them whole, as browsers do.
                let (wrap, cut) = match (known.width, available.width) {
                    _ if shaped.nowrap => (None, false),
                    (Some(width), _) | (None, AvailableSpace::Definite(width)) => {
                        (Some(width), true)
                    }
                    (None, AvailableSpace::MinContent) => (Some(px(0.)), false),
                    (None, AvailableSpace::MaxContent) => (None, false),
                };
                // Flex layout can ask for the same width with different
                // height constraints. Only the width and whether words
                // can be cut affect this paragraph's lines.
                if let Some((key, size)) = last.get()
                    && key == (wrap, cut)
                {
                    return size;
                }
                let mut broken = broken.borrow_mut();
                let mut lines = match &*broken {
                    Some((key, lines)) if *key == (wrap, cut) => lines.clone(),
                    _ => {
                        let lines = Rc::new(break_lines(&shaped, wrap, cut));
                        *broken = Some(((wrap, cut), lines.clone()));
                        lines
                    }
                };
                let trail =
                    trailing.map(|t| place_trailing(Rc::make_mut(&mut lines), &shaped, wrap, t));
                let size = size_of(&lines, &shaped);
                laid.replace(Some(Laid {
                    shaped: shaped.clone(),
                    wrap,
                    lines,
                    trail,
                }));
                last.set(Some(((wrap, cut), size)));
                size
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let mut hitboxes = Hitboxes {
            text: None,
            links: Vec::new(),
        };
        if let Some(select) = &self.select {
            let laid = self.laid.clone();
            let hit = Rc::new(move |point| {
                laid.borrow()
                    .as_ref()
                    .map_or(0, |laid| index_at(laid, bounds, point))
            });
            let text = self.text();
            let shown = bounds.intersect(&window.content_mask().bounds);
            select.state.update(cx, |state, _| {
                state.register(select.key, text, bounds, shown, hit);
            });
            if !self.inherit_cursor {
                hitboxes.text = Some(window.insert_hitbox(bounds, HitboxBehavior::Normal));
            }
        }
        let mut laid = self.laid.borrow_mut();
        let Some(laid) = laid.as_mut() else {
            return hitboxes;
        };
        if !laid.shaped.nowrap && laid.wrap != Some(bounds.size.width) {
            let lines = break_lines(&laid.shaped, Some(bounds.size.width), true);
            laid.lines = Rc::new(lines);
            laid.wrap = Some(bounds.size.width);
            let wrap = laid.wrap;
            laid.trail = (self.trailing.as_ref()).map(|t| {
                let lines = Rc::make_mut(&mut laid.lines);
                place_trailing(lines, &laid.shaped, wrap, (t.gap, t.size.width))
            });
        }
        // Placed now rather than in paint, so what's beside the text can
        // follow them in the same frame.
        if let Some(select) = &self.select {
            let len = self.segments.iter().map(|s| s.text.len()).sum();
            // The start of the match a search is at, for scrolling to it.
            let current = select.state.read(cx).current_found_in(select.key);
            if let Some(start) = current.filter(|start| *start < len) {
                let rect = positioned(laid, bounds).find_map(|(line, top, left)| {
                    line.frags.iter().find_map(|frag| {
                        let piece = &laid.shaped.pieces[frag.piece];
                        let range = piece.start + frag.range.start..piece.start + frag.range.end;
                        range.contains(&start).then(|| {
                            let x = left + frag.x + piece.line.x_for_index(start - piece.start)
                                - piece.line.x_for_index(frag.range.start);
                            Bounds::new(point(x, top), size(px(0.), laid.shaped.line_height))
                        })
                    })
                });
                if let Some(rect) = rect {
                    select.state.update(cx, |state, _| state.placed_found(rect));
                }
            }
        }
        for (line, top, left) in positioned(laid, bounds) {
            for frag in &line.frags {
                let piece = &laid.shaped.pieces[frag.piece];
                let segment = &self.segments[piece.segment];
                if let Some(link) = &segment.link {
                    // A chip's box, icon included, is part of the link.
                    let (lead, trail) = frag.edges(piece);
                    let width = piece.line.x_for_index(frag.range.end)
                        - piece.line.x_for_index(frag.range.start);
                    let bounds = Bounds::new(
                        point(left + frag.x - lead, top),
                        size(lead + width + trail, laid.shaped.line_height),
                    );
                    let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                    if let Link::Action(action) = link {
                        show_tip(action, bounds, window, cx);
                    }
                    hitboxes.links.push((hitbox, bounds, link.clone()));
                }
            }
        }
        hitboxes
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        hitboxes: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let laid = self.laid.borrow();
        let Some(laid) = laid.as_ref() else { return };
        let shaped = &laid.shaped;
        if let Some(hitbox) = &hitboxes.text {
            window.set_cursor_style(CursorStyle::IBeam, hitbox);
        }
        // What a search found, then the selection,
        // whose rectangles are reported.
        let selected = self.select.as_ref().map_or(Vec::new(), |select| {
            let len = self.segments.iter().map(|s| s.text.len()).sum();
            let state = select.state.read(cx);
            let mut ranges: Vec<_> = state
                .found_in(select.key, len)
                .into_iter()
                .map(|(range, color)| (range, color, false))
                .collect();
            ranges.extend(
                state
                    .range_in(select.key, len)
                    .map(|range| (range, select.color, true)),
            );
            ranges
        });
        let fading = self
            .fade
            .as_ref()
            .and_then(|fade| Fading::new(fade, &self.text()));
        let text_color = window.text_style().color;
        // Each piece's fragments come in order, so one cursor per piece
        // cuts the ones drawn without reshaping, skipping those that
        // aren't; a fragment that is its whole piece needs none.
        let mut cursors: Vec<Option<(ShapedLineCursor, usize)>> =
            shaped.pieces.iter().map(|_| None).collect();
        // Lines out of the clip, by more than their ink reaches, draw
        // nothing.
        let clip = window.content_mask().bounds;
        let margin = shaped.line_height + shaped.reach;
        let (clip_top, clip_bottom) = (clip.top() - margin, clip.bottom() + margin);
        for (line, top, left) in positioned(laid, bounds) {
            let baseline = top + shaped.baseline;
            let shown = top + shaped.line_height > clip_top && top < clip_bottom;
            if shown && let Some(marked) = &self.marked {
                paint_marks(marked, line, shaped, point(left, top), clip, window);
            }
            for frag in &line.frags {
                let piece = &shaped.pieces[frag.piece];
                let segment = &self.segments[piece.segment];
                let baseline = baseline - piece.rise;
                let whole = frag.range.start == 0 && frag.range.end == piece.line.len();
                let cut;
                let split;
                let part = if whole || !shown {
                    &piece.line
                } else {
                    let (cursor, at) =
                        cursors[frag.piece].get_or_insert_with(|| (piece.line.cursor(), 0));
                    if *at < frag.range.start {
                        cursor.take_until(frag.range.start);
                    }
                    *at = frag.range.end;
                    #[cfg(test)]
                    tests::CUT.with(|n| n.set(n.get() + 1));
                    cut = cursor.take_until(frag.range.end);
                    &cut
                };
                let x = left + frag.x;
                if shown && let Some(chip) = &segment.chip {
                    paint_chip(chip, segment, piece, frag, part, x, baseline, window, cx);
                }
                for (selected, color, live) in &selected {
                    let start = selected.start.max(piece.start + frag.range.start);
                    let end = selected.end.min(piece.start + frag.range.end);
                    if start < end
                        && let Some(select) = &self.select
                    {
                        let at = |ix: usize| {
                            x + piece.line.x_for_index(ix - piece.start)
                                - piece.line.x_for_index(frag.range.start)
                        };
                        let rect = Bounds::from_corners(
                            point(at(start), top),
                            point(at(end), top + shaped.line_height),
                        );
                        if shown {
                            window.paint_quad(fill(rect, *color));
                        }
                        if *live {
                            select
                                .state
                                .update(cx, |state, _| state.painted_selection(select.key, rect));
                        }
                    }
                }
                if !shown {
                    continue;
                }
                #[cfg(test)]
                tests::PAINTED.with(|n| n.set(n.get() + 1));
                // The fading characters are drawn a glyph at a time, each
                // at its own opacity, from the same layout.
                let from = fading.as_ref().map_or(usize::MAX, |f| f.from);
                let frag_start = piece.start + frag.range.start;
                let (solid, faded) = if from >= piece.start + frag.range.end {
                    (Some(part), None)
                } else if from <= frag_start {
                    (None, Some(part.clone()))
                } else {
                    let (a, b) = part.split_at(from - frag_start);
                    split = a;
                    (Some(&split), Some(b))
                };
                if let Some(solid) = solid {
                    // `paint` centers the text's own ascent and descent in
                    // the line; shift it so its baseline lands on the line's.
                    let own =
                        (shaped.line_height - solid.ascent - solid.descent) / 2. + solid.ascent;
                    solid
                        .paint(
                            point(x, baseline - own),
                            shaped.line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        )
                        .ok();
                }
                if let (Some(faded), Some(fading)) = (faded, &fading) {
                    let start = frag_start.max(from);
                    let x = x + solid.map_or(px(0.), |s| s.width);
                    let color = segment.color.unwrap_or(text_color);
                    for run in &faded.runs {
                        for glyph in &run.glyphs {
                            let alpha = fading.alpha(start + glyph.index);
                            let origin = point(x + glyph.position.x, baseline + glyph.position.y);
                            if glyph.is_emoji {
                                if alpha >= 0.5 {
                                    window
                                        .paint_emoji(origin, run.font_id, glyph.id, faded.font_size)
                                        .ok();
                                }
                            } else if alpha > 0. {
                                window
                                    .paint_glyph(
                                        origin,
                                        run.font_id,
                                        glyph.id,
                                        faded.font_size,
                                        color.opacity(color.a * alpha),
                                    )
                                    .ok();
                            }
                        }
                    }
                }
            }
        }
        if let (Some(trailing), Some((line_ix, x))) = (&self.trailing, laid.trail)
            && let Some((_, top, left)) = positioned(laid, bounds).nth(line_ix)
        {
            let bottom = top + shaped.baseline + trailing.drop;
            let rect = Bounds::new(
                point(left + x, bottom - trailing.size.height),
                trailing.size,
            );
            (trailing.paint)(rect, window, cx);
        }
        for (hitbox, bounds, link) in hitboxes.links.drain(..) {
            window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
            if let Link::Action(action) = &link {
                track_tip(action.target.clone(), bounds, hitbox.clone(), window);
                if action.menu.is_some() {
                    let (action, hitbox) = (action.clone(), hitbox.clone());
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                        if phase == DispatchPhase::Bubble
                            && event.button == MouseButton::Right
                            && hitbox.is_hovered(window)
                            && let Some(menu) = &action.menu
                        {
                            cx.stop_propagation();
                            cx.default_global::<LinkTip>().over = None;
                            menu(event.position, window, cx);
                        }
                    });
                }
                if action.shift {
                    let hitbox = hitbox.clone();
                    let state = self.select.as_ref().map(|select| select.state.clone());
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                        if phase == DispatchPhase::Bubble
                            && event.button == MouseButton::Left
                            && event.modifiers.shift
                            && hitbox.is_hovered(window)
                        {
                            cx.stop_propagation();
                            if let Some(state) = &state {
                                state.update(cx, |state, cx| state.clear(cx));
                            }
                        }
                    });
                }
            }
            let state = self.select.as_ref().map(|select| select.state.clone());
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                // Releasing a drag that selected text over a link doesn't
                // open it.
                let selecting = state
                    .as_ref()
                    .is_some_and(|state| state.read(cx).range().is_some());
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                    && !selecting
                {
                    link.open(window, cx);
                }
            });
        }
    }
}

/// The byte offset in the joined segments' text nearest `point`: on the line
/// it is level with, clamped to the text above and below.
fn index_at(laid: &Laid, bounds: Bounds<Pixels>, point: Point<Pixels>) -> usize {
    let shaped = &laid.shaped;
    let end = shaped
        .pieces
        .last()
        .map_or(0, |piece| piece.start + piece.line.text.len());
    if point.y < bounds.top() {
        return 0;
    }
    // A blank line gives the start of the next line with text.
    let mut blank = false;
    for (line, top, left) in positioned(laid, bounds) {
        let below = point.y >= top + line_height(line, shaped);
        let Some(first) = line.frags.first() else {
            blank |= !below;
            continue;
        };
        if blank {
            return shaped.pieces[first.piece].start + first.range.start;
        }
        if below {
            continue;
        }
        let frag = line
            .frags
            .iter()
            .rev()
            .find(|frag| point.x >= left + frag.x)
            .unwrap_or(first);
        let piece = &shaped.pieces[frag.piece];
        let x = point.x - left - frag.x + piece.line.x_for_index(frag.range.start);
        let ix = piece.line.closest_index_for_x(x);
        return piece.start + ix.clamp(frag.range.start, frag.range.end);
    }
    end
}

/// Lines with their top and left edges in window coordinates.
fn positioned(
    laid: &Laid,
    bounds: Bounds<Pixels>,
) -> impl Iterator<Item = (&Line, Pixels, Pixels)> {
    let shaped = &laid.shaped;
    let mut top = bounds.origin.y;
    laid.lines.iter().map(move |line| {
        let offset = match shaped.align {
            TextAlign::Left => px(0.),
            TextAlign::Center => ((bounds.size.width - line.width) / 2.).max(px(0.)),
            TextAlign::Right => (bounds.size.width - line.width).max(px(0.)),
        };
        let line_top = top;
        top += line_height(line, shaped);
        (line, line_top, bounds.origin.x + offset)
    })
}

fn line_height(line: &Line, shaped: &Shaped) -> Pixels {
    // A line holding only a trailing box is as tall as one with text.
    if line.frags.is_empty() && line.width == px(0.) {
        shaped.blank_line
    } else {
        shaped.line_height
    }
}

fn size_of(lines: &[Line], shaped: &Shaped) -> Size<Pixels> {
    let width = lines
        .iter()
        .map(|line| line.width)
        .fold(px(0.), Pixels::max);
    let height = lines.iter().map(|line| line_height(line, shaped)).sum();
    size(width.ceil(), height)
}

/// Ranges of text painted with a background colour, either all in one
/// colour or each in its own.
enum Marked {
    Uniform(Rc<[Range<usize>]>, Hsla),
    Colored(Rc<[(Range<usize>, Hsla)]>),
}

impl Marked {
    fn partition_point(&self, start: usize) -> usize {
        match self {
            Self::Uniform(ranges, _) => ranges.partition_point(|r| r.end <= start),
            Self::Colored(ranges) => ranges.partition_point(|(r, _)| r.end <= start),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Uniform(ranges, _) => ranges.len(),
            Self::Colored(ranges) => ranges.len(),
        }
    }

    fn get(&self, ix: usize) -> (&Range<usize>, Hsla) {
        match self {
            Self::Uniform(ranges, color) => (&ranges[ix], *color),
            Self::Colored(ranges) => {
                let (range, color) = &ranges[ix];
                (range, *color)
            }
        }
    }
}

/// Fills behind the parts of `line`, at `origin`, that are in `marked`: one
/// box for each range, whatever segments it covers.
fn paint_marks(
    marked: &Marked,
    line: &Line,
    shaped: &Shaped,
    origin: Point<Pixels>,
    clip: Bounds<Pixels>,
    window: &mut Window,
) {
    let mut open: Option<(usize, Hsla, Pixels, Pixels)> = None;
    let mut paint = |(_, color, from, to): (usize, Hsla, Pixels, Pixels)| {
        let rect = Bounds::from_corners(
            point(origin.x + from, origin.y + px(1.)),
            point(origin.x + to, origin.y + shaped.line_height - px(1.)),
        );
        if rect.intersects(&clip) {
            window.paint_quad(fill(rect, color).corner_radii(px(2.)));
            #[cfg(test)]
            tests::MARKED.with(|m| m.borrow_mut().push(rect));
        }
    };
    for frag in &line.frags {
        let piece = &shaped.pieces[frag.piece];
        let (start, end) = (piece.start + frag.range.start, piece.start + frag.range.end);
        let first = marked.partition_point(start);
        for ix in first..marked.len() {
            let (range, color) = marked.get(ix);
            if range.start >= end {
                break;
            }
            let at = |ix: usize| {
                frag.x + piece.line.x_for_index(ix - piece.start)
                    - piece.line.x_for_index(frag.range.start)
            };
            let (from, to) = (at(range.start.max(start)), at(range.end.min(end)));
            match &mut open {
                Some((of, _, _, until)) if *of == ix => *until = to,
                _ => {
                    if let Some(done) = open.replace((ix, color, from, to)) {
                        paint(done);
                    }
                }
            }
        }
    }
    if let Some(done) = open {
        paint(done);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_chip(
    chip: &Chip,
    segment: &Segment,
    piece: &Piece,
    frag: &Frag,
    part: &ShapedLine,
    x: Pixels,
    baseline: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let border = chip.border_width();
    let opens = frag.range.start == 0 && piece.opens;
    let closes = frag.range.end == piece.line.len() && piece.closes;
    let (lead, trail) = frag.edges(piece);
    let left = x - lead;
    let right = x + part.width + trail;
    let top = baseline - piece.line.ascent - chip.pad_top - border;
    let bottom = baseline + piece.line.descent + chip.pad_bottom + border;
    let radius = |on: bool| if on { chip.radius } else { px(0.) };
    let edge = |on: bool| if on { border } else { px(0.) };
    window.paint_quad(quad(
        Bounds::from_corners(point(left, top), point(right, bottom)),
        Corners {
            top_left: radius(opens),
            bottom_left: radius(opens),
            top_right: radius(closes),
            bottom_right: radius(closes),
        },
        chip.background,
        Edges {
            top: border,
            bottom: border,
            left: edge(opens),
            right: edge(closes),
        },
        chip.border.unwrap_or_default(),
        BorderStyle::Solid,
    ));
    if opens && let Some(icon) = &chip.icon {
        // Centered between the text's ascent and descent.
        let middle = baseline - (piece.line.ascent - piece.line.descent) / 2.;
        let origin = point(left + border + chip.pad_x, middle - icon.size / 2.);
        let color = (icon.color.or(segment.color)).unwrap_or_else(|| window.text_style().color);
        window
            .paint_svg(
                Bounds::new(origin, size(icon.size, icon.size)),
                icon.path.clone(),
                None,
                TransformationMatrix::unit(),
                color,
                cx,
            )
            .ok();
    }
}

fn shape(segments: &[Segment], look: &Look, window: &mut Window, cx: &App) -> Shaped {
    let Look {
        font: base_font,
        font_size,
        line_height,
        ..
    } = look;
    let (font_size, line_height) = (*font_size, *line_height);
    let text_system = cx.text_system();
    let font_id = text_system.resolve_font(base_font);
    let ascent = text_system.ascent(font_id, font_size);
    // The text system gives descent below the baseline as negative.
    let descent = -text_system.descent(font_id, font_size);
    let mut pieces = Vec::new();
    let mut breaks = 0;
    let mut offset = 0;
    let mut reach = px(0.);
    for (ix, segment) in segments.iter().enumerate() {
        if segment.hidden {
            offset += segment.text.len();
            continue;
        }
        let mut font = base_font.clone();
        if let Some(family) = &segment.family {
            font.family = family.clone();
        }
        if let Some(features) = &segment.features {
            font.features = features.clone();
        }
        if let Some(weight) = segment.weight {
            font.weight = weight;
        }
        if segment.italic {
            font.style = FontStyle::Italic;
        }
        let size = font_size * segment.scale.unwrap_or(1.);
        reach = reach.max(size - font_size + (font_size * segment.rise).abs());
        if let Some(chip) = &segment.chip {
            let icon = chip.icon.as_ref().map_or(px(0.), |i| i.size);
            reach = reach.max(chip.border_width() + chip.pad_top.max(chip.pad_bottom) + icon);
        }
        let opens = !(ix > 0 && segments[ix - 1].chip.as_ref().is_some_and(|c| c.joins_next));
        let closes = !segment.chip.as_ref().is_some_and(|c| c.joins_next);
        let (lead, trail) = match &segment.chip {
            Some(chip) => {
                let edge = chip.border_width() + chip.pad_x;
                let icon = chip.icon.as_ref().map_or(px(0.), |i| i.size + i.gap);
                (
                    if opens { edge + icon } else { px(0.) },
                    if closes { edge } else { px(0.) },
                )
            }
            None => (px(0.), px(0.)),
        };
        for (lx, text) in segment.text.split('\n').enumerate() {
            if lx > 0 {
                breaks += 1;
                offset += 1;
            }
            let start = offset;
            offset += text.len();
            if text.is_empty() {
                continue;
            }
            let run = TextRun {
                len: text.len(),
                font: font.clone(),
                color: segment.color.unwrap_or(look.color),
                background_color: None,
                underline: segment.underline.then_some(UnderlineStyle {
                    thickness: px(1.),
                    color: None,
                    wavy: false,
                }),
                strikethrough: segment.strike.then_some(StrikethroughStyle {
                    thickness: px(1.),
                    color: None,
                }),
            };
            // Each segment is shaped apart: a token of code stays in the
            // text system's frame-to-frame cache while any line showing it
            // is drawn, where a whole line, often unique, would be shaped
            // anew each time it comes into view.
            #[cfg(test)]
            tests::SHAPED.with(|n| n.set(n.get() + 1));
            let line = window
                .text_system()
                .shape_line(SharedString::new(text), size, &[run], None);
            pieces.push(Piece {
                segment: ix,
                start,
                line,
                rise: font_size * segment.rise,
                breaks: std::mem::take(&mut breaks),
                lead,
                trail,
                opens,
                closes,
            });
        }
    }
    Shaped {
        pieces,
        trailing_breaks: breaks,
        line_height,
        baseline: (line_height - ascent - descent) / 2. + ascent,
        blank_line: look.blank_line.unwrap_or(line_height),
        align: look.align,
        nowrap: look.nowrap,
        hanging: look.hanging,
        reach,
    }
}

fn break_lines(shaped: &Shaped, wrap: Option<Pixels>, cut: bool) -> Vec<Line> {
    let items: Vec<Item> = shaped
        .pieces
        .iter()
        .map(|piece| Item {
            text: &piece.line.text,
            breaks: piece.breaks,
            lead: piece.lead,
            trail: piece.trail,
            x: Box::new(|ix| piece.line.x_for_index(ix)),
        })
        .collect();
    if shaped.nowrap {
        return unwrapped_lines(&items, shaped.trailing_breaks);
    }
    layout_hanging(&items, shaped.trailing_breaks, wrap, cut, shaped.hanging)
}

/// The lines [`layout_lines`] gives without a wrap width, with each item
/// one fragment instead of one per word.
fn unwrapped_lines(items: &[Item], trailing_breaks: usize) -> Vec<Line> {
    let mut lines = vec![Line::default()];
    let mut x = px(0.);
    for (piece, item) in items.iter().enumerate() {
        for _ in 0..item.breaks {
            lines.push(Line::default());
            x = px(0.);
        }
        x += item.lead;
        let line = lines.last_mut().unwrap();
        line.frags.push(Frag {
            piece,
            range: 0..item.text.len(),
            x,
        });
        x += item.width(&(0..item.text.len())) + item.trail;
        // Trailing spaces hang past the line end, except inside a chip.
        let hang = if item.trail > px(0.) {
            px(0.)
        } else {
            let spaces = item.text.len() - item.text.trim_end_matches(' ').len();
            item.width(&(item.text.len() - spaces..item.text.len()))
        };
        line.width = x - hang;
    }
    for _ in 0..trailing_breaks {
        lines.push(Line::default());
    }
    lines
}

/// Places a box `gap` after the end of `lines` and `width` wide, on the
/// last line if it fits in `wrap`, else on a line of its own, widening
/// that line to hold it. Returns the line and the box's left edge in it.
/// Unlike the line's width, the end counts trailing spaces.
fn place_trailing(
    lines: &mut Vec<Line>,
    shaped: &Shaped,
    wrap: Option<Pixels>,
    (gap, width): (Pixels, Pixels),
) -> (usize, Pixels) {
    let last = lines.last().expect("layout gives a line at least");
    let end = last.frags.last().map(|frag| {
        let piece = &shaped.pieces[frag.piece];
        let mut end = frag.x + piece.line.x_for_index(frag.range.end)
            - piece.line.x_for_index(frag.range.start);
        if frag.range.end == piece.line.len() {
            end += piece.trail;
        }
        end
    });
    let x = match end {
        Some(end) if wrap.is_none_or(|wrap| end + gap + width <= wrap) => end + gap,
        Some(_) => {
            lines.push(Line::default());
            px(0.)
        }
        None => px(0.),
    };
    let ix = lines.len() - 1;
    let line = &mut lines[ix];
    line.width = line.width.max(x + width);
    (ix, x)
}

/// One shaped piece as the line breaker sees it.
struct Item<'a> {
    text: &'a str,
    breaks: usize,
    lead: Pixels,
    trail: Pixels,
    /// Offset of a byte index from the start of the text.
    x: Box<dyn Fn(usize) -> Pixels + 'a>,
}

impl Item<'_> {
    fn width(&self, range: &Range<usize>) -> Pixels {
        (self.x)(range.end) - (self.x)(range.start)
    }
}

#[derive(Clone, Debug, Default)]
struct Line {
    frags: Vec<Frag>,
    /// Width without trailing spaces.
    width: Pixels,
}

#[derive(Clone, Debug)]
struct Frag {
    piece: usize,
    range: Range<usize>,
    /// Offset of the text from the line start.
    x: Pixels,
}

impl Frag {
    /// The chip edges drawn before and after this fragment: a piece's lead
    /// where it starts and its trail where it ends.
    fn edges(&self, piece: &Piece) -> (Pixels, Pixels) {
        let lead = if self.range.start == 0 {
            piece.lead
        } else {
            px(0.)
        };
        let trail = if self.range.end == piece.line.len() {
            piece.trail
        } else {
            px(0.)
        };
        (lead, trail)
    }
}

/// Item ranges with no break opportunity between them.
type Word = Vec<(usize, Range<usize>)>;

/// Breaks `items` into lines at most `wrap` wide. With `cut`, a word wider
/// than a line is cut between characters.
#[cfg(test)]
fn layout_lines(
    items: &[Item],
    trailing_breaks: usize,
    wrap: Option<Pixels>,
    cut: bool,
) -> Vec<Line> {
    layout_hanging(items, trailing_breaks, wrap, cut, px(0.))
}

/// Breaks `items` into lines at most `wrap` wide, a line wrapped onto the
/// next continuing `hanging` in. With `cut`, a word wider than a line is
/// cut between characters.
fn layout_hanging(
    items: &[Item],
    trailing_breaks: usize,
    wrap: Option<Pixels>,
    cut: bool,
    hanging: Pixels,
) -> Vec<Line> {
    // Past the width of a line, the indent would leave no room.
    let hanging = wrap.map_or(px(0.), |wrap| hanging.min(wrap / 2.));
    let mut lines = vec![Line::default()];
    let mut x = px(0.);
    for word in words(items) {
        let (first, range) = &word[0];
        if range.start == 0 {
            for _ in 0..items[*first].breaks {
                lines.push(Line::default());
                x = px(0.);
            }
        }
        let (width, hang) = measure(items, &word);
        let fits = wrap.is_none_or(|wrap| x + width - hang <= wrap);
        if !fits && !lines.last().unwrap().frags.is_empty() {
            lines.push(Line::default());
            x = hanging;
        }
        let parts = match wrap {
            // Cut where it runs past the line it starts on, then past each
            // line it continues on, those `hanging` in.
            Some(wrap) if cut && x + width - hang > wrap => {
                let mut parts = cut_word(items, word, wrap - x);
                if parts.len() > 1 {
                    let rest: Word = parts.drain(1..).flatten().collect();
                    parts.extend(cut_word(items, rest, wrap - hanging));
                }
                parts
            }
            _ => vec![word],
        };
        for (ix, part) in parts.into_iter().enumerate() {
            if ix > 0 {
                lines.push(Line::default());
                x = hanging;
            }
            let (_, hang) = measure(items, &part);
            let line = lines.last_mut().unwrap();
            for (piece, range) in part {
                let item = &items[piece];
                if range.start == 0 {
                    x += item.lead;
                }
                line.frags.push(Frag {
                    piece,
                    range: range.clone(),
                    x,
                });
                x += item.width(&range);
                if range.end == item.text.len() {
                    x += item.trail;
                }
            }
            line.width = x - hang;
        }
    }
    for _ in 0..trailing_breaks {
        lines.push(Line::default());
    }
    lines
}

/// A word's width with chip edges, and the width of its trailing spaces,
/// which may hang past the line end.
fn measure(items: &[Item], word: &Word) -> (Pixels, Pixels) {
    let mut width = px(0.);
    for (piece, range) in word {
        let item = &items[*piece];
        if range.start == 0 {
            width += item.lead;
        }
        width += item.width(range);
        if range.end == item.text.len() {
            width += item.trail;
        }
    }
    let hang = word.last().map_or(px(0.), |(piece, range)| {
        let item = &items[*piece];
        // Spaces inside a chip are part of its box.
        if item.trail > px(0.) && range.end == item.text.len() {
            return px(0.);
        }
        let text = &item.text[range.clone()];
        let spaces = text.len() - text.trim_end_matches(' ').len();
        item.width(&(range.end - spaces..range.end))
    });
    (width, hang)
}

/// Splits items into words, each ending at a break opportunity: after
/// spaces, after a hyphen between letters or digits, at a line break, and
/// before and after emoji.
fn words(items: &[Item]) -> Vec<Word> {
    let mut words = Vec::new();
    let mut word = Word::new();
    for (ix, item) in items.iter().enumerate() {
        let emoji = item.text.chars().next().is_some_and(is_emoji);
        if (item.breaks > 0 || emoji) && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        let mut start = 0;
        for end in break_offsets(item.text) {
            word.push((ix, start..end));
            if end < item.text.len() || item.text.ends_with(' ') || emoji {
                words.push(std::mem::take(&mut word));
            }
            start = end;
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Byte offsets in `text` after which a line may break, ending with the
/// text's length.
fn break_offsets(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut prev = None;
    let mut chars = text.char_indices().peekable();
    while let Some((ix, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        let opportunity = match c {
            ' ' => next.is_some_and(|n| n != ' '),
            '-' => {
                prev.is_some_and(char::is_alphanumeric) && next.is_some_and(char::is_alphanumeric)
            }
            _ => false,
        };
        if opportunity {
            out.push(ix + c.len_utf8());
        }
        prev = Some(c);
    }
    out.push(text.len());
    out
}

/// Cuts a word too wide for a line into parts that fit: after the last
/// [`soft_break`] that fits, a `.` only when no other does, or else between
/// characters.
fn cut_word(items: &[Item], word: Word, wrap: Pixels) -> Vec<Word> {
    // A word cut before comes back in parts; each piece's soft breaks are
    // found across its whole text.
    let mut joined = Word::new();
    for (piece, range) in word {
        match joined.last_mut() {
            Some((last, prev)) if *last == piece && prev.end == range.start => prev.end = range.end,
            _ => joined.push((piece, range)),
        }
    }
    let mut parts = vec![Word::new()];
    let mut x = px(0.);
    for (piece, range) in joined {
        let item = &items[piece];
        if range.start == 0 {
            x += item.lead;
        }
        let text = item.text;
        let mut start = range.start;
        // The last soft break in this part and the line's width up to it:
        // one after a `.`, which parts a name from its extension, and any
        // other.
        let mut soft: [Option<(usize, Pixels)>; 2] = [None, None];
        let (mut before_that, mut prev) = (None, None);
        for (offset, c) in text[range.clone()].char_indices() {
            let at = range.start + offset;
            let end = at + c.len_utf8();
            let mut width = item.width(&(at..end));
            if end == text.len() {
                width += item.trail;
            }
            // Spaces hang past the line end instead of starting a line.
            if c != ' ' && x + width > wrap && x > px(0.) {
                match soft[1].or(soft[0]) {
                    Some((cut, before)) => {
                        parts.last_mut().unwrap().push((piece, start..cut));
                        x -= before;
                        start = cut;
                        // A `.` past an other break moves to the new line.
                        for slot in &mut soft {
                            *slot = slot
                                .filter(|&(at, _)| at > cut)
                                .map(|(at, w)| (at, w - before));
                        }
                    }
                    None => {
                        if at > start {
                            parts.last_mut().unwrap().push((piece, start..at));
                        }
                        start = at;
                        soft = [None, None];
                        // A chip's lead moves with its first character.
                        x = if at == 0 { item.lead } else { px(0.) };
                    }
                }
                parts.push(Word::new());
            }
            if at > start && prev.is_some_and(|p| soft_break(before_that, p, c)) {
                soft[usize::from(prev != Some('.'))] = Some((at, x));
            }
            x += width;
            (before_that, prev) = (prev, Some(c));
        }
        if start < range.end {
            parts.last_mut().unwrap().push((piece, start..range.end));
        }
    }
    parts.retain(|part| !part.is_empty());
    parts
}

/// Whether an overlong word is better cut between `before` and `c`, which
/// `before_that` precedes: after `_`, `/`, `.`, `-`, `\`, `::`, `,`, `=` or
/// `&` when another character follows, and between a name and `(`, `[` or
/// `{`. These part identifiers, paths, URLs and calls.
fn soft_break(before_that: Option<char>, before: char, c: char) -> bool {
    let joins = |c: char| matches!(c, '_' | '/' | '.' | '-' | '\\' | ':');
    let after = match before {
        ':' => before_that == Some(':') && !joins(c),
        '_' | '/' | '.' | '-' | '\\' | ',' | '=' | '&' => !joins(c),
        _ => false,
    };
    after || (matches!(c, '(' | '[' | '{') && before.is_alphanumeric())
}

/// Shows the tooltip of the part of `action` at `bounds` once the pointer
/// has rested on it for [`TIP_DELAY`]. Called in prepaint, as gpui takes
/// tooltips then.
fn show_tip(action: &LinkAction, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let target = &action.target;
    let Some(over) = cx.try_global::<LinkTip>().and_then(|tip| tip.over.as_ref()) else {
        return;
    };
    // Keys pressed since, or the pointer elsewhere, hide it whatever
    // moved last. Hitboxes are new each frame, so bounds tell instead.
    if !over.is(target, bounds) || over.since.elapsed() < TIP_DELAY || !pointer_on(bounds, window) {
        return;
    }
    let at = over.at;
    let view = match over.view.clone() {
        Some(view) => view,
        None => {
            let view = crate::tip::beside((action.tooltip)(window, cx), Some(bounds), cx);
            if let Some(over) = cx.default_global::<LinkTip>().over.as_mut() {
                over.view = Some(view.clone());
            }
            view
        }
    };
    let target = target.clone();
    window.set_tooltip(AnyTooltip {
        view,
        mouse_position: at,
        check_visible_and_update: Rc::new(move |_, window, cx| {
            pointer_on(bounds, window)
                && (cx.try_global::<LinkTip>())
                    .and_then(|tip| tip.over.as_ref())
                    .is_some_and(|over| over.is(&target, bounds))
        }),
    });
}

/// The pointer, not keys, was used last, and is on `bounds`.
fn pointer_on(bounds: Bounds<Pixels>, window: &Window) -> bool {
    !window.last_input_was_keyboard() && bounds.contains(&window.mouse_position())
}

/// Notes the pointer coming onto and leaving the part of the link to
/// `target` at `bounds`, and draws again once its tooltip is due.
fn track_tip(target: SharedString, bounds: Bounds<Pixels>, hitbox: Hitbox, window: &mut Window) {
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
        if phase != DispatchPhase::Bubble {
            return;
        }
        let hovered = hitbox.is_hovered(window);
        let tip = cx.default_global::<LinkTip>();
        let mine = tip.over.as_ref().is_some_and(|o| o.is(&target, bounds));
        if hovered && !mine {
            tip.over = Some(Over {
                target: target.clone(),
                bounds,
                at: event.position,
                since: Instant::now(),
                view: None,
            });
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor().timer(TIP_DELAY).await;
                    cx.update(|window, _| window.refresh()).ok();
                })
                .detach();
        } else if !hovered && mine {
            tip.over = None;
            window.refresh();
        }
    });
}

/// Pictographic characters, which render as emoji and lines may break
/// around.
pub fn is_emoji(c: char) -> bool {
    matches!(
        c as u32,
        0x1F000..=0x1FAFF | 0x2300..=0x23FF | 0x2600..=0x27BF | 0x2B00..=0x2BFF
    )
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use gpui::{Context, IntoElement, ParentElement, Render, Styled, prelude::FluentBuilder};

    thread_local! {
        /// Pieces of text shaped, on this thread.
        pub static SHAPED: Cell<usize> = const { Cell::new(0) };
        /// Text fragments painted, on this thread.
        pub static PAINTED: Cell<usize> = const { Cell::new(0) };
        /// Fragments cut from their shaped piece, on this thread.
        pub static CUT: Cell<usize> = const { Cell::new(0) };
        /// The boxes painted behind marked ranges, on this thread.
        pub static MARKED: RefCell<Vec<Bounds<Pixels>>> = const { RefCell::new(Vec::new()) };
    }

    /// `paragraph` in a 200 px window `top` px into it, as a list clips
    /// a row.
    struct Clipped {
        top: f32,
        wrap: bool,
        paragraph: fn() -> Vec<Segment>,
    }

    impl Render for Clipped {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::div()
                .w(px(300.))
                .h(px(200.))
                .overflow_hidden()
                .text_size(px(12.))
                .line_height(px(20.))
                .child(
                    gpui::div()
                        .mt(px(self.top))
                        .when(!self.wrap, |d| d.whitespace_nowrap())
                        .child(InlineText::new((self.paragraph)())),
                )
        }
    }

    fn draw(view: Clipped, cx: &mut gpui::TestAppContext) -> (usize, usize) {
        SHAPED.with(|n| n.set(0));
        PAINTED.with(|n| n.set(0));
        CUT.with(|n| n.set(0));
        let (_, mut cx) = cx.add_window_view(|_, _| view);
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        (PAINTED.with(Cell::get), CUT.with(Cell::get))
    }

    /// Two links a Shift-click opens, one under the other.
    struct ShiftLinks(
        gpui::Entity<crate::selectable::TextSelection>,
        Rc<Cell<u32>>,
    );

    impl Render for ShiftLinks {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let line = |ix: usize, shift: bool| {
                let opened = self.1.clone();
                let link = Link::Action(Rc::new(LinkAction {
                    shift,
                    target: "page".into(),
                    open: Box::new(move |_, _| opened.set(opened.get() + 1)),
                    tooltip: Box::new(|_, _| unreachable!()),
                    menu: None,
                }));
                let select = Select {
                    state: self.0.clone(),
                    key: (0, ix),
                    color: gpui::black(),
                    registry: None,
                };
                let segment = Segment {
                    text: "a linked page".into(),
                    link: Some(link),
                    ..Segment::default()
                };
                gpui::div()
                    .h(px(20.))
                    .child(InlineText::new(vec![segment]).selectable(Some(select)))
            };
            crate::selectable::area(&self.0, cx)
                .text_size(px(12.))
                .line_height(px(20.))
                .child(line(0, true))
                .child(line(1, false))
        }
    }

    #[gpui::test]
    fn a_shift_click_opens_a_link_that_takes_it_and_selects_to_others(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, Modifiers};
        let opened = Rc::new(Cell::new(0));
        let state = cx.new(crate::selectable::TextSelection::new);
        let (_, mut cx) = cx.add_window_view(|_, _| ShiftLinks(state.clone(), opened.clone()));
        let cx = &mut cx;
        let click = |x: f32, y: f32, modifiers, cx: &mut gpui::VisualTestContext| {
            let at = point(px(x), px(y));
            cx.simulate_mouse_move(at, None, modifiers);
            cx.simulate_click(at, modifiers);
            cx.run_until_parked_with_frame();
        };
        // The click leaves an anchor a Shift-click would select from.
        click(4., 10., Modifiers::none(), cx);
        assert_eq!(opened.get(), 1);
        click(40., 10., Modifiers::shift(), cx);
        assert_eq!(opened.get(), 2);
        assert!(state.read_with(cx, |s, _| s.range().is_none()));

        click(4., 10., Modifiers::none(), cx);
        click(40., 30., Modifiers::shift(), cx);
        assert_eq!(opened.get(), 3);
        assert!(state.read_with(cx, |s, _| s.range().is_some()));
    }

    #[gpui::test]
    fn wrapped_text_cuts_only_the_lines_that_show(cx: &mut gpui::TestAppContext) {
        let prose = || {
            vec![Segment {
                text: "a few words that wrap ".repeat(300).into(),
                ..Default::default()
            }]
        };
        let (painted, cut) = draw(
            Clipped {
                top: -2000.,
                wrap: true,
                paragraph: prose,
            },
            cx,
        );
        // Of 1500 words, those on the ten lines that show and a line
        // each side.
        assert!((100..150).contains(&painted), "{painted} fragments painted");
        // Each one cut once, after one cut past those above.
        assert!(cut <= painted + 1, "{cut} cuts for {painted} fragments");
    }

    /// Code as the markdown view gives it: a segment per token and gap,
    /// some colored, `lines` lines of them.
    fn code(lines: usize) -> Vec<Segment> {
        let mut segments = Vec::new();
        for i in 0..lines {
            for (k, token) in ["let", " ", "value", " = ", "parse", "(", "&input", ");"]
                .into_iter()
                .enumerate()
            {
                segments.push(Segment {
                    text: token.into(),
                    color: (k % 2 == 0).then(gpui::red),
                    weight: (k == 0).then_some(FontWeight::BOLD),
                    ..Default::default()
                });
            }
            if i + 1 < lines {
                segments.push(Segment {
                    text: "\n".into(),
                    ..Default::default()
                });
            }
        }
        segments
    }

    struct Code {
        lines: usize,
    }

    impl Render for Code {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            // 200 px of a taller block show, as a list clips a row.
            gpui::div()
                .h(px(200.))
                .overflow_hidden()
                .text_size(px(12.))
                .line_height(px(20.))
                .child(
                    gpui::div()
                        .whitespace_nowrap()
                        .child(InlineText::new(code(self.lines))),
                )
        }
    }

    #[gpui::test]
    fn code_shapes_tokens_once_and_paints_what_shows(cx: &mut gpui::TestAppContext) {
        let (_, mut cx) = cx.add_window_view(|_, _| Code { lines: 150 });
        let cx = &mut cx;
        SHAPED.with(|n| n.set(0));
        PAINTED.with(|n| n.set(0));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked_with_frame();
        // Each token shaped once and painted whole, and only on the ten
        // lines that show, with one each side.
        assert_eq!(SHAPED.with(Cell::get), 150 * 8);
        let painted = PAINTED.with(Cell::get);
        assert!(
            (10 * 8..=12 * 8).contains(&painted),
            "{painted} fragments painted"
        );
    }

    /// Code whose segments and shaping are kept, in `color`.
    struct KeptCode {
        segments: Rc<[Segment]>,
        color: Hsla,
        width: f32,
    }

    impl Render for KeptCode {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::div()
                .w(px(self.width))
                .text_size(px(12.))
                .line_height(px(20.))
                .text_color(self.color)
                .child(InlineText::new(self.segments.clone()).keep_shape())
        }
    }

    #[gpui::test]
    fn kept_text_is_shaped_again_only_once_it_would_look_different(cx: &mut gpui::TestAppContext) {
        let segments: Rc<[Segment]> = code(5).into();
        let (view, mut cx) = cx.add_window_view(|_, _| KeptCode {
            segments,
            color: gpui::red(),
            width: 400.,
        });
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        let shaped = |change: fn(&mut KeptCode), cx: &mut gpui::VisualTestContext| {
            SHAPED.with(|n| n.set(0));
            PAINTED.with(|n| n.set(0));
            view.update(cx, |view, cx| {
                change(view);
                cx.notify();
            });
            cx.run_until_parked_with_frame();
            (SHAPED.with(Cell::get), PAINTED.with(Cell::get))
        };
        let (again, whole) = shaped(|_| {}, cx);
        assert_eq!(again, 0);
        // Narrower, words are cut into more fragments but not shaped.
        let (again, cut) = shaped(|v| v.width = 20., cx);
        assert_eq!(again, 0);
        assert!(cut > whole, "{cut} fragments painted, {whole} before");
        assert_eq!(shaped(|v| v.width = 400., cx), (0, whole));
        assert_eq!(shaped(|v| v.color = gpui::blue(), cx).0, 5 * 8);
        assert_eq!(shaped(|v| v.segments = code(6).into(), cx).0, 6 * 8);
        assert_eq!(shaped(|_| {}, cx).0, 0);
    }

    #[test]
    fn unwrapped_lines_match_the_line_breaker() {
        let mut chip = item("x y ");
        chip.lead = px(2.);
        chip.trail = px(3.);
        let mut broken = item("  next line  ");
        broken.breaks = 2;
        let mut spaces = item("   ");
        spaces.breaks = 1;
        let cases: Vec<Vec<Item>> = vec![
            vec![item("one two "), item("three"), item("  ")],
            vec![item("a"), chip, broken, spaces, item("tail")],
            vec![item("only")],
        ];
        for (n, items) in cases.iter().enumerate() {
            let fast = unwrapped_lines(items, 1);
            let slow = layout_lines(items, 1, None, false);
            assert_eq!(texts(items, &fast), texts(items, &slow), "case {n}");
            let widths = |lines: &[Line]| lines.iter().map(|l| l.width).collect::<Vec<_>>();
            assert_eq!(widths(&fast), widths(&slow), "case {n}");
            let starts = |lines: &[Line]| {
                lines
                    .iter()
                    .map(|l| l.frags.first().map(|f| (f.piece, f.x)))
                    .collect::<Vec<_>>()
            };
            assert_eq!(starts(&fast), starts(&slow), "case {n}");
        }
    }

    /// "One two" in a box `width` wide, with a trailing box whose painted
    /// bounds land in `painted`.
    /// Text with every byte one pixel wide.
    fn item(text: &str) -> Item<'_> {
        Item {
            text,
            breaks: 0,
            lead: px(0.),
            trail: px(0.),
            x: Box::new(|ix| px(ix as f32)),
        }
    }

    fn texts(items: &[Item], lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.frags
                    .iter()
                    .map(|f| &items[f.piece].text[f.range.clone()])
                    .collect()
            })
            .collect()
    }

    #[test]
    fn wraps_after_spaces_and_hyphens() {
        let items = [item("one two three-four five")];
        let lines = layout_lines(&items, 0, Some(px(9.)), true);
        assert_eq!(texts(&items, &lines), ["one two ", "three-", "four five"]);
        // The trailing space hangs past the line end.
        assert_eq!(lines[0].width, px(7.));
    }

    #[test]
    fn wrapped_lines_hang_in_and_lines_after_a_break_do_not() {
        let items = [item("one two three"), {
            let mut next = item("four five six");
            next.breaks = 1;
            next
        }];
        let lines = layout_hanging(&items, 0, Some(px(9.)), true, px(2.));
        assert_eq!(
            texts(&items, &lines),
            ["one two ", "three", "four five ", "six"]
        );
        let starts: Vec<Pixels> = lines.iter().map(|l| l.frags[0].x).collect();
        assert_eq!(starts, [px(0.), px(2.), px(0.), px(2.)]);
        // A word too long for a line fills it, then is cut to fit the room
        // past the indent.
        let items = [item("abcdefghij")];
        let lines = layout_hanging(&items, 0, Some(px(6.)), true, px(2.));
        assert_eq!(texts(&items, &lines), ["abcdef", "ghij"]);
        assert!(lines.iter().all(|l| l.width <= px(6.)));
        // One that fits the rest of its line stays whole on it.
        let items = [item("aa bbbbbbb")];
        let lines = layout_hanging(&items, 0, Some(px(10.)), true, px(4.));
        assert_eq!(texts(&items, &lines), ["aa bbbbbbb"]);
    }

    #[test]
    fn words_span_segments() {
        let items = [item("aa b"), item("cc"), item("d ee")];
        let lines = layout_lines(&items, 0, Some(px(6.)), true);
        assert_eq!(texts(&items, &lines), ["aa ", "bccd ", "ee"]);
    }

    #[test]
    fn cuts_overlong_words_only_to_a_definite_width() {
        let items = [item("ab abcdefgh")];
        let lines = layout_lines(&items, 0, Some(px(3.)), true);
        assert_eq!(texts(&items, &lines), ["ab ", "abc", "def", "gh"]);
        let lines = layout_lines(&items, 0, Some(px(0.)), false);
        assert_eq!(texts(&items, &lines), ["ab ", "abcdefgh"]);
        let lines = layout_lines(&items, 0, None, false);
        assert_eq!(texts(&items, &lines), ["ab abcdefgh"]);
        // A cut word's trailing space hangs.
        let items = [item("abcdef gh")];
        let lines = layout_lines(&items, 0, Some(px(3.)), true);
        assert_eq!(texts(&items, &lines), ["abc", "def ", "gh"]);
    }

    #[test]
    fn cuts_overlong_code_at_its_joints_first() {
        let cut = |text: &str, wrap: f32| {
            let items = [item(text)];
            texts(&items, &layout_lines(&items, 0, Some(px(wrap)), true))
        };
        assert_eq!(
            cut("DBUS_SESSION_BUS_ADDRESS", 18.),
            ["DBUS_SESSION_BUS_", "ADDRESS"]
        );
        assert_eq!(
            cut("src/chat/markdown.rs", 10.),
            ["src/chat/", "markdown.", "rs"]
        );
        // A `.` gives way to another break that fits.
        assert_eq!(
            cut("terminal/src/pointer.rs", 21.),
            ["terminal/src/", "pointer.rs"]
        );
        assert_eq!(cut("ab/cdefgh.ijklmn", 10.), ["ab/", "cdefgh.", "ijklmn"]);
        assert_eq!(
            cut("App::write_to_primary", 12.),
            ["App::write_", "to_primary"]
        );
        assert_eq!(cut("a-b--c", 4.), ["a-", "b--c"]);
        assert_eq!(cut("call(arg_one)", 9.), ["call", "(arg_one)"]);
        // A part with no joint that fits is cut between characters.
        assert_eq!(cut("ab_cdefghij", 4.), ["ab_", "cdef", "ghij"]);
        assert_eq!(cut("abcdefgh_ij", 5.), ["abcde", "fgh_", "ij"]);
        // A chip's edges count on its first and last line.
        let mut chip = item("one_two");
        chip.lead = px(2.);
        chip.trail = px(2.);
        let items = [chip];
        let lines = layout_lines(&items, 0, Some(px(7.)), true);
        assert_eq!(texts(&items, &lines), ["one_", "two"]);
        assert_eq!(
            lines.iter().map(|l| l.width).collect::<Vec<_>>(),
            [px(6.), px(5.)]
        );
    }
}
