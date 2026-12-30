//! How a table too wide for the body is laid out: columns sized by what
//! they hold, a wider table on request, and a card per row where the
//! columns are too narrow to read prose in.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use chasm_ui::fade::Hover;
use chasm_ui::inline_text::{InlineText, Segment};
use chasm_ui::tip::Beside as _;
use gpui::{
    AnyElement, App, Div, ElementId, FontFeatures, FontWeight, Hsla, Pixels, SharedString, Window,
    div, prelude::*, px, svg,
};
use markup::{Alignment, Span, Table};

use crate::{MarkupStyle, TableTools};

/// The widths a surface gives its bodies' tables.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Room {
    /// The body's width.
    pub column: Pixels,
    /// The widest a table may get, centred on the body.
    pub pane: Pixels,
}

/// What the user chose for one table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Choice {
    /// Cards or the table, where the user switched.
    pub cards: Option<bool>,
    /// Widened past the body.
    pub wide: bool,
}

/// A table of a surface: its body's id, hashed, and its place among the
/// tables of that body.
pub type Key = (u64, usize);

/// A surface's tables: the room they have and what the user chose for
/// each. The surface keeps it, so a choice outlives the table's elements.
#[derive(Clone, Default)]
pub struct Tables(Rc<Shared>);

#[derive(Default)]
struct Shared {
    room: Cell<Option<Room>>,
    choices: RefCell<HashMap<Key, Choice>>,
    /// Shared table measurements across virtualized rows of the same table.
    metrics: RefCell<HashMap<(usize, u64), Rc<Metrics>>>,
    /// Shared horizontal scroll offset (in px) for wide-scrolling virtualized tables.
    scroll_x: RefCell<HashMap<Key, f32>>,
}

impl Tables {
    /// Says what room the bodies rendered from now on have. Without any,
    /// tables share the body's width as plain grids.
    pub fn set_room(&self, room: Option<Room>) {
        self.0.room.set(room);
    }

    pub fn room(&self) -> Option<Room> {
        self.0.room.get()
    }

    pub fn choice(&self, key: Key) -> Choice {
        (self.0.choices.borrow().get(&key).copied()).unwrap_or_default()
    }

    pub fn choose(&self, key: Key, choice: Choice) {
        let mut choices = self.0.choices.borrow_mut();
        if choice == Choice::default() {
            choices.remove(&key);
        } else {
            choices.insert(key, choice);
        }
    }

    pub(crate) fn cached_metrics(&self, key: (usize, u64)) -> Option<Rc<Metrics>> {
        self.0.metrics.borrow().get(&key).cloned()
    }

    pub(crate) fn store_metrics(&self, key: (usize, u64), metrics: Rc<Metrics>) {
        let mut map = self.0.metrics.borrow_mut();
        if map.len() >= 64 {
            map.clear();
        }
        map.insert(key, metrics);
    }

    pub(crate) fn scroll_x(&self, key: Key) -> f32 {
        self.0.scroll_x.borrow().get(&key).copied().unwrap_or(0.)
    }

    pub(crate) fn set_scroll_x(&self, key: Key, x: f32) {
        let mut map = self.0.scroll_x.borrow_mut();
        if x <= 0. {
            map.remove(&key);
        } else {
            map.insert(key, x);
        }
    }
}

/// How a piece of a cell's text is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Face {
    Plain,
    Strong,
    Code,
}

/// A run of a cell's text in one face.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Piece {
    pub text: String,
    pub face: Face,
}

/// The longest line of a cell in a table at the body's width, in
/// characters, and in one widened or with room to spare.
const MEASURE: f32 = 64.;
/// The least a column of long words narrows to before the table scrolls
/// sideways, in characters.
const FLOOR: f32 = 8.;
/// A column never claims more than this for its longest word, in
/// characters.
const WORD: f32 = 26.;
/// How much room widening must gain to be offered.
const GAIN: f32 = 40.;
/// The lines of its tallest cell past which a table of prose gives way to
/// its cards: its columns are then too narrow to read.
const TALL: f32 = 14.;

/// A cell's text, measured.
struct Text {
    /// Each forced line's words: the space before each, and its width.
    lines: Vec<Vec<(f32, f32)>>,
}

impl Text {
    fn line_widths(&self) -> impl Iterator<Item = f32> + '_ {
        (self.lines.iter()).map(|line| line.iter().map(|(space, word)| space + word).sum())
    }

    fn widest(&self) -> f32 {
        self.line_widths().fold(0., f32::max)
    }

    fn total(&self) -> f32 {
        self.line_widths().sum()
    }

    fn word(&self) -> f32 {
        (self.lines.iter().flatten())
            .map(|(_, word)| *word)
            .fold(0., f32::max)
    }

    /// How many lines the cell takes at `width`, as a fraction so that
    /// widening always helps.
    fn height(&self, width: f32) -> f32 {
        self.line_widths().map(|l| (l / width).max(1.)).sum()
    }

    /// The lines the cell wraps to at `width`.
    fn wrapped(&self, width: f32) -> f32 {
        let width = width.max(1.);
        let mut lines = 0.;
        for line in &self.lines {
            lines += 1.;
            let mut x = 0.;
            for (space, word) in line {
                if x > 0. && x + space + word > width {
                    lines += 1.;
                    x = 0.;
                }
                x += if x > 0. { space + word } else { *word };
                // A word longer than the line breaks inside.
                while x > width {
                    lines += 1.;
                    x -= width;
                }
            }
        }
        lines
    }
}

/// The sizes of a table's parts that its text's layout depends on.
#[derive(Clone, Copy, Debug)]
pub struct Sizes {
    /// A cell's horizontal padding.
    pub pad: f32,
    /// An average character of prose.
    pub ch: f32,
    /// The padding on each side of a piece of code.
    pub chip: f32,
}

/// How a table that doesn't fit the body unwrapped is laid out.
#[derive(Debug, PartialEq)]
pub struct Plan {
    /// Each column's text width at the body's width.
    pub widths: Vec<f32>,
    /// The table's width with those.
    pub outer: f32,
    /// The same for the table widened, where that gains room.
    pub wide: Option<(Vec<f32>, f32)>,
    /// Whether its cells hold prose, which reads as cards too.
    pub stackable: bool,
    /// Whether it shows as cards unless the user says otherwise.
    pub cards: bool,
}

/// What a table's text needs.
pub struct Metrics {
    /// Header first, then the body rows.
    rows: Vec<Vec<Text>>,
    columns: usize,
    sizes: Sizes,
    /// The latest plan and the room it is for: a table is planned once,
    /// not in every frame that draws it.
    planned: RefCell<Option<(Room, Option<Rc<Plan>>)>>,
}

impl Metrics {
    /// The measure of `rows`, the header first, of `columns` cells each,
    /// with `width` giving a word's width in its face.
    pub fn of(
        rows: &[Vec<Vec<Piece>>],
        columns: usize,
        sizes: Sizes,
        width: &mut dyn FnMut(&str, Face) -> f32,
    ) -> Self {
        let mut text = |pieces: &Vec<Piece>| {
            let mut lines = vec![Vec::<(f32, f32)>::new()];
            // The space before the word being read, and whether the word
            // goes on from the piece before.
            let (mut space, mut open) = (0f32, false);
            for piece in pieces {
                let pad = if piece.face == Face::Code {
                    sizes.chip
                } else {
                    0.
                };
                let blank = width(" ", piece.face);
                let mut first = true;
                for (ix, line) in piece.text.split('\n').enumerate() {
                    if ix > 0 {
                        lines.push(Vec::new());
                        (space, open) = (0., false);
                    }
                    let mut rest = line;
                    while !rest.is_empty() {
                        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                        let (word, after) = rest.split_at(end);
                        if !word.is_empty() {
                            // The chip's padding goes with its first and
                            // last words.
                            let mut w = width(word, piece.face);
                            w += if first { pad } else { 0. };
                            first = false;
                            let line = lines.last_mut().unwrap();
                            match line.last_mut() {
                                Some(last) if open => last.1 += w,
                                _ => line.push((space, w)),
                            }
                            (space, open) = (0., true);
                        }
                        let blanks = after.len() - after.trim_start().len();
                        if blanks > 0 {
                            space += blank * after[..blanks].chars().count() as f32;
                            open = false;
                        }
                        rest = &after[blanks..];
                    }
                }
                if !first && let Some(last) = lines.last_mut().and_then(|l| l.last_mut()) {
                    last.1 += pad;
                }
            }
            Text { lines }
        };
        let rows = (rows.iter())
            .map(|row| row.iter().map(&mut text).collect())
            .collect();
        Self {
            rows,
            columns,
            sizes,
            planned: RefCell::default(),
        }
    }

    /// A cell's padding and border.
    fn chrome(&self) -> f32 {
        self.sizes.pad * 2. + 1.
    }

    fn column(&self, ix: usize) -> impl Iterator<Item = &Text> {
        self.rows.iter().filter_map(move |row| row.get(ix))
    }

    /// The table's width with no cell wrapped.
    pub fn natural(&self) -> f32 {
        (0..self.columns)
            .map(|ix| self.column(ix).map(Text::widest).fold(0., f32::max) + self.chrome())
            .sum::<f32>()
            + 1.
    }

    /// Each column's unwrapped text width, and the table's resulting outer width,
    /// used to align virtualized rows when the table fits without wrapping.
    pub(crate) fn natural_widths(&self) -> (Vec<f32>, f32) {
        let widths: Vec<f32> = (0..self.columns)
            .map(|ix| {
                let widest = self.column(ix).map(Text::widest).fold(0., f32::max);
                (widest * 1.01 + 2.).ceil()
            })
            .collect();
        let outer = self.outer(&widths);
        (widths, outer)
    }

    /// The width past which the table gains nothing: every column at its
    /// widest line or at [`MEASURE`], whichever is less.
    fn wanted(&self) -> f32 {
        self.outer(&self.limits().iter().map(|l| l.1).collect::<Vec<_>>())
    }

    /// Each column's least and greatest text width.
    fn limits(&self) -> Vec<(f32, f32)> {
        let ch = self.sizes.ch;
        (0..self.columns)
            .map(|ix| {
                let widest = self.column(ix).map(Text::widest).fold(0., f32::max);
                // Slack for what the measure leaves out, so a column that
                // should fit on a line does.
                let max = (widest * 1.01 + 2.).ceil().min(MEASURE * ch);
                let word = self.column(ix).map(Text::word).fold(0., f32::max);
                let min = (word * 1.01 + 2.).ceil().min(WORD * ch);
                (min.min(max), max)
            })
            .collect()
    }

    /// The table's height in lines with text widths `widths`, as a
    /// fraction.
    fn height(&self, widths: &[f32]) -> f32 {
        (self.rows.iter())
            .map(|row| {
                (row.iter().zip(widths))
                    .map(|(cell, w)| cell.height(*w))
                    .fold(1., f32::max)
            })
            .sum()
    }

    /// The lines of the tallest cell with text widths `widths`.
    fn tallest(&self, widths: &[f32]) -> f32 {
        (self.rows.iter())
            .flat_map(|row| row.iter().zip(widths))
            .map(|(cell, w)| cell.wrapped(*w))
            .fold(1., f32::max)
    }

    /// Whether cells hold prose rather than values: a body cell runs past
    /// a line and a half of a body `column` wide.
    fn prose(&self, column: f32) -> bool {
        (self.rows.iter().skip(1).flatten()).any(|cell| cell.total() > column * 1.5)
    }

    /// Text widths for the columns of a table `outer` wide, sized to make
    /// it as short as possible: each starts at its longest word, and the
    /// rest goes, a step at a time, to the column whose widening shortens
    /// the table most. No column passes [`MEASURE`]. The widths may sum to
    /// less than `outer` offers, or to more when even a few characters a
    /// column don't fit.
    fn fit(&self, outer: f32) -> Vec<f32> {
        let limits = self.limits();
        let avail = outer - self.chrome() * self.columns as f32 - 1.;
        let most: f32 = limits.iter().map(|l| l.1).sum();
        if most <= avail {
            return limits.iter().map(|l| l.1).collect();
        }
        let mut widths: Vec<f32> = limits.iter().map(|l| l.0).collect();
        let mut left = avail - widths.iter().sum::<f32>();
        if left <= 0. {
            // Long words break before the table scrolls sideways: the
            // columns give up their words' widths evenly, down to a few
            // characters each.
            let floor = FLOOR * self.sizes.ch;
            let floors: Vec<f32> = widths.iter().map(|w| w.min(floor)).collect();
            let (least, words) = (floors.iter().sum::<f32>(), widths.iter().sum::<f32>());
            let keep = ((avail - least) / (words - least).max(1.)).clamp(0., 1.);
            for (w, floor) in widths.iter_mut().zip(floors) {
                *w = (floor + (*w - floor) * keep).floor();
            }
            return widths;
        }
        let step = (left / 160.).max(1.);
        while left > 0. {
            let now = self.height(&widths);
            let mut best: Option<(usize, f32)> = None;
            for ix in 0..self.columns {
                if widths[ix] >= limits[ix].1 {
                    continue;
                }
                widths[ix] += step;
                // A column's own lines count a little too: it breaks the
                // ties where no single column shortens the table, and keeps
                // a column beside a longer one from being left a sliver.
                let lines = |w: f32| self.column(ix).map(|c| c.height(w)).sum::<f32>();
                let own = lines(widths[ix] - step) - lines(widths[ix]);
                let gain = now - self.height(&widths) + own * 0.25;
                widths[ix] -= step;
                if best.is_none_or(|(_, g)| gain > g) {
                    best = Some((ix, gain));
                }
            }
            let Some((ix, _)) = best else { break };
            let add = step.min(left).min(limits[ix].1 - widths[ix]).max(0.01);
            widths[ix] += add;
            left -= add;
        }
        widths.iter().map(|w| w.floor()).collect()
    }

    /// The outer width of a table whose columns' text is `widths` wide.
    fn outer(&self, widths: &[f32]) -> f32 {
        widths.iter().sum::<f32>() + self.chrome() * self.columns as f32 + 1.
    }

    /// A cell's width, padding and border included, for text `width` wide.
    pub fn cell(&self, width: f32) -> f32 {
        width + self.chrome()
    }

    /// How the table is laid out in `room`, or `None` if it fits the body
    /// with no cell wrapped.
    pub fn plan(&self, room: Room) -> Option<Rc<Plan>> {
        let mut planned = self.planned.borrow_mut();
        if let Some((for_room, plan)) = &*planned
            && *for_room == room
        {
            return plan.clone();
        }
        let plan = self.plan_afresh(room).map(Rc::new);
        *planned = Some((room, plan.clone()));
        plan
    }

    fn plan_afresh(&self, room: Room) -> Option<Plan> {
        let (column, pane) = (f32::from(room.column), f32::from(room.pane));
        if self.columns < 2 || self.rows.len() < 2 || self.natural() <= column {
            return None;
        }
        let widths = self.fit(self.wanted().min(column));
        let outer = self.outer(&widths);
        let wide = Some(self.fit(self.wanted().min(pane.max(column))))
            .map(|widths| (self.outer(&widths), widths))
            .filter(|(wide, _)| *wide > outer + GAIN && *wide <= pane)
            .map(|(wide, widths)| (widths, wide));
        let stackable = self.prose(column);
        let cards = stackable && self.tallest(&widths) > TALL;
        Some(Plan {
            widths,
            outer,
            wide,
            stackable,
            cards,
        })
    }
}

/// A card's label's size relative to the body's text.
const CARD_LABEL: f32 = 0.82;

/// What a table's cells and cards take from the body's style.
pub(crate) struct TableLook {
    alignments: Vec<Alignment>,
    background: Hsla,
    border: Hsla,
    stripe: Hsla,
    muted: Hsla,
    /// A cell's horizontal and vertical padding.
    pad: (Pixels, Pixels),
    radius: Pixels,
    strong: FontWeight,
    text_size: Pixels,
    /// The gap between cards.
    gap: Pixels,
    font_family: SharedString,
    text_features: FontFeatures,
    mono_family: SharedString,
    mono_features: FontFeatures,
    code_scale: f32,
    chip_pad: Pixels,
}

impl TableLook {
    pub(crate) fn of(style: &MarkupStyle, table: &Table) -> Self {
        Self {
            alignments: table.alignments.clone(),
            background: style.background,
            border: style.border_color,
            stripe: style.table_stripe,
            muted: style.muted_color,
            pad: style.table_cell_padding,
            radius: style.radius,
            strong: style.strong_weight,
            text_size: style.text_size,
            gap: style.text_gap,
            font_family: style.font_family.clone(),
            text_features: style.text_features.clone(),
            mono_family: style.mono_family.clone(),
            mono_features: style.mono_features.clone(),
            code_scale: style.inline_code.scale,
            chip_pad: style.inline_code.chip.pad_x,
        }
    }
}

/// The box of the cell at `row_ix` and `col_ix`, the header being row 0.
fn table_cell(look: &TableLook, row_ix: usize, col_ix: usize) -> Div {
    let (pad_x, pad_y) = look.pad;
    let cell = div()
        .debug_selector(|| format!("table-cell-{row_ix}-{col_ix}"))
        .px(pad_x)
        .py(pad_y)
        .border_r_1()
        .border_b_1()
        .border_color(look.border)
        .when(row_ix == 0, |this| {
            this.border_t_1().font_weight(look.strong)
        })
        .when(col_ix == 0, |this| this.border_l_1())
        // Body rows alternate, starting unshaded.
        .when(row_ix > 0 && row_ix.is_multiple_of(2), |this| {
            this.bg(look.stripe)
        });
    match look.alignments.get(col_ix) {
        // Header cells default to centered, as in browsers.
        Some(Alignment::None) if row_ix == 0 => cell.text_center(),
        Some(Alignment::Center) => cell.text_center(),
        Some(Alignment::Right) => cell.text_right(),
        _ => cell,
    }
}

/// `cells`, the header's first, as a table with each column as wide as
/// its content, sharing the body's width where that isn't enough.
pub(crate) fn table_grid(look: &TableLook, cells: Vec<Vec<AnyElement>>) -> Div {
    let cells = cells.into_iter().enumerate().flat_map(|(row_ix, row)| {
        (row.into_iter().enumerate())
            .map(move |(col_ix, text)| table_cell(look, row_ix, col_ix).child(text))
    });
    // Give the tracks a definite width budget. Each track grows up to
    // its natural width, leaving more room for columns with longer cells.
    div()
        .w_full()
        .min_w_0()
        .grid()
        .grid_cols_max_content(look.alignments.len() as u16)
        .children(cells.collect::<Vec<_>>())
}

/// `cells` as a table `outer` wide whose columns' text is `widths` wide,
/// in proportion if its parent makes it narrower.
fn table_fitted(
    look: &TableLook,
    cells: Vec<Vec<AnyElement>>,
    metrics: &Metrics,
    widths: &[f32],
    outer: f32,
) -> Div {
    let rows = cells.into_iter().enumerate().map(|(row_ix, row)| {
        let cells = row.into_iter().enumerate().map(|(col_ix, text)| {
            let width = widths.get(col_ix).copied().unwrap_or(0.);
            // The first column has the table's left border too.
            let edge = if col_ix == 0 { 1. } else { 0. };
            table_cell(look, row_ix, col_ix)
                .w(px(metrics.cell(width) + edge))
                .min_w_0()
                .child(text)
        });
        div().flex().children(cells)
    });
    div().w(px(outer)).max_w_full().children(rows)
}

/// A card for each body row of `cells`: its first cell as the heading,
/// the others under their columns' headers, which `labels` holds.
fn table_cards(look: &TableLook, cells: Vec<Vec<AnyElement>>, labels: &[Vec<Segment>]) -> Div {
    let (pad_x, pad_y) = look.pad;
    let label = |col_ix: usize| {
        labels.get(col_ix).map(|segments| {
            div()
                .text_size(look.text_size * CARD_LABEL)
                .font_weight(look.strong)
                .text_color(look.muted)
                .child(InlineText::new(segments.clone()))
        })
    };
    // The header's cells show as the labels.
    let cards = cells.into_iter().enumerate().skip(1).map(|(row_ix, row)| {
        let mut card = div()
            .debug_selector(|| format!("table-card-{row_ix}"))
            .border_1()
            .border_color(look.border)
            .rounded(look.radius)
            .overflow_hidden()
            .pb(pad_y);
        for (col_ix, text) in row.into_iter().enumerate() {
            card = card.child(if col_ix == 0 {
                div()
                    .px(pad_x)
                    .py(pad_y)
                    .bg(look.stripe)
                    .border_b_1()
                    .border_color(look.border)
                    .children(label(col_ix))
                    .child(div().font_weight(look.strong).child(text))
            } else {
                div()
                    .px(pad_x)
                    .pt(pad_y * 1.5)
                    .children(label(col_ix))
                    .child(text)
            });
        }
        card
    });
    div().flex().flex_col().gap(look.gap).children(cards)
}

/// A cell's text as the runs [`Metrics`] measures.
pub(crate) fn table_pieces(spans: &[Span], header: bool) -> Vec<Piece> {
    (spans.iter())
        .map(|span| Piece {
            text: span.text.clone(),
            face: match span.style {
                style if style.code => Face::Code,
                style if header || style.strong => Face::Strong,
                _ => Face::Plain,
            },
        })
        .collect()
}

/// One virtualized row (`row_ix == 0` for header, `1..=rows.len()` for body)
/// of a table with [`MarkupStyle::tables`], sharing [`Metrics`] and [`Plan`]
/// across all rows of the table via [`Tables`].
#[derive(IntoElement)]
pub(crate) struct TableRowBlock {
    pub(crate) row_ix: usize,
    pub(crate) key: Key,
    pub(crate) metrics_key: (usize, u64),
    pub(crate) tools: TableTools,
    pub(crate) room: Room,
    pub(crate) look: TableLook,
    /// Lazy builder for all rows' `Piece`s, invoked only on a [`Tables`] metrics
    /// cache miss (at most once per table).
    pub(crate) build_pieces: Option<Box<dyn FnOnce() -> Vec<Vec<Piece>>>>,
    /// Header labels for cards mode (only populated for body rows `row_ix >= 1`).
    pub(crate) labels: Vec<Vec<Segment>>,
    /// Cells for this single row.
    pub(crate) cells: Vec<AnyElement>,
}

fn measure_pieces(look: &TableLook, pieces: &[Vec<Vec<Piece>>], window: &Window) -> Metrics {
    let text_system = window.text_system();
    let mut seen = HashMap::<(String, Face), f32>::new();
    let mut width = |text: &str, face: Face| {
        *seen.entry((text.to_owned(), face)).or_insert_with(|| {
            let (family, features, weight, size) = match face {
                Face::Code => (
                    &look.mono_family,
                    &look.mono_features,
                    FontWeight::NORMAL,
                    look.text_size * look.code_scale,
                ),
                Face::Strong => (
                    &look.font_family,
                    &look.text_features,
                    look.strong,
                    look.text_size,
                ),
                Face::Plain => (
                    &look.font_family,
                    &look.text_features,
                    FontWeight::NORMAL,
                    look.text_size,
                ),
            };
            let run = gpui::TextRun {
                len: text.len(),
                font: gpui::Font {
                    family: family.clone(),
                    features: features.clone(),
                    fallbacks: None,
                    weight,
                    style: gpui::FontStyle::Normal,
                },
                color: Hsla::default(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let line = text_system.shape_line(text.to_owned().into(), size, &[run], None);
            f32::from(line.width)
        })
    };
    let size = f32::from(look.text_size);
    let sizes = Sizes {
        pad: f32::from(look.pad.0),
        ch: size * 0.52,
        chip: f32::from(look.chip_pad),
    };
    Metrics::of(pieces, look.alignments.len(), sizes, &mut width)
}

impl TableLook {
    pub(crate) fn measure_stamp(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (&self.font_family, &self.mono_family).hash(&mut hasher);
        for size in [
            f32::from(self.text_size),
            self.code_scale,
            f32::from(self.pad.0),
            f32::from(self.chip_pad),
        ] {
            size.to_bits().hash(&mut hasher);
        }
        hasher.finish()
    }
}

fn table_fitted_row(
    look: &TableLook,
    row_ix: usize,
    row: Vec<AnyElement>,
    metrics: &Metrics,
    widths: &[f32],
    outer: f32,
) -> Div {
    let cells = row.into_iter().enumerate().map(|(col_ix, text)| {
        let width = widths.get(col_ix).copied().unwrap_or(0.);
        let edge = if col_ix == 0 { 1. } else { 0. };
        table_cell(look, row_ix, col_ix)
            .w(px(metrics.cell(width) + edge))
            .min_w_0()
            .child(text)
    });
    div().w(px(outer)).max_w_full().flex().children(cells)
}

fn table_card_row(
    look: &TableLook,
    row_ix: usize,
    row: Vec<AnyElement>,
    labels: &[Vec<Segment>],
) -> Div {
    let (pad_x, pad_y) = look.pad;
    let label = |col_ix: usize| {
        labels.get(col_ix).map(|segments| {
            div()
                .text_size(look.text_size * CARD_LABEL)
                .font_weight(look.strong)
                .text_color(look.muted)
                .child(InlineText::new(segments.clone()))
        })
    };
    let mut card = div()
        .debug_selector(|| format!("table-card-{row_ix}"))
        .border_1()
        .border_color(look.border)
        .rounded(look.radius)
        .overflow_hidden()
        .pb(pad_y);
    for (col_ix, text) in row.into_iter().enumerate() {
        card = card.child(if col_ix == 0 {
            div()
                .px(pad_x)
                .py(pad_y)
                .bg(look.stripe)
                .border_b_1()
                .border_color(look.border)
                .children(label(col_ix))
                .child(div().font_weight(look.strong).child(text))
        } else {
            div()
                .px(pad_x)
                .pt(pad_y * 1.5)
                .children(label(col_ix))
                .child(text)
        });
    }
    if row_ix > 1 {
        div().pt(look.gap).child(card)
    } else {
        card
    }
}

impl RenderOnce for TableRowBlock {
    fn render(mut self, window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let tables = self.tools.tables.clone();
        let metrics = tables.cached_metrics(self.metrics_key).unwrap_or_else(|| {
            let pieces = self.build_pieces.take().map(|f| f()).unwrap_or_default();
            let pieces_rows: Vec<Vec<Vec<Piece>>> = if pieces.is_empty() {
                Vec::new()
            } else {
                let cols = self.look.alignments.len().max(1);
                pieces.chunks(cols).map(|c| c.to_vec()).collect()
            };
            let metrics = Rc::new(measure_pieces(&self.look, &pieces_rows, window));
            tables.store_metrics(self.metrics_key, metrics.clone());
            metrics
        });
        let look = &self.look;
        let Some(plan) = metrics.plan(self.room) else {
            let (widths, outer) = metrics.natural_widths();
            return table_fitted_row(look, self.row_ix, self.cells, &metrics, &widths, outer)
                .into_any_element();
        };
        let (key, tools) = (self.key, &self.tools);
        let choice = tables.choice(key);
        let cards = plan.stackable && choice.cards.unwrap_or(plan.cards);
        let wide = plan.wide.as_ref().filter(|_| choice.wide && !cards);
        let column = f32::from(self.room.column);

        if cards && self.row_ix == 0 {
            return div().into_any_element();
        }

        let pill_row = if cards { 1 } else { 0 };
        let show_tools = self.row_ix == pill_row;
        let group = SharedString::from(format!("table-tools-{}-{}", key.0, key.1));
        let mut buttons = Vec::new();
        if show_tools {
            let tool = |id: &'static str, icon: &SharedString, label: &'static str| {
                let glyph = SharedString::from(format!("{group}-{id}"));
                let (color, hover_color, hover_background) =
                    (tools.color, tools.hover_color, tools.hover_background);
                div()
                    .id(id)
                    .debug_selector(move || id.to_owned())
                    .group(glyph.clone())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(tools.height)
                    .rounded(tools.radius)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_background))
                    .child(
                        svg()
                            .path(icon.clone())
                            .size(tools.icon_size)
                            .flex_none()
                            .text_color(color)
                            .group_hover(glyph, move |s| s.text_color(hover_color)),
                    )
                    .tooltip_beside(move |_, cx| {
                        chasm_ui::tip::labelled(label, None::<SharedString>, cx)
                    })
            };
            let choose = |choice: Choice| {
                let tables = tables.clone();
                move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                    cx.stop_propagation();
                    tables.choose(key, choice);
                    window.refresh();
                }
            };
            if plan.stackable {
                let (icon, label) = if cards {
                    (&tools.table_icon, "Show as Table")
                } else {
                    (&tools.cards_icon, "Show as Cards")
                };
                buttons.push(tool("table-cards", icon, label).on_click(choose(Choice {
                    cards: Some(!cards),
                    ..choice
                })));
            }
            if plan.wide.is_some() && !cards {
                let (icon, label) = if wide.is_some() {
                    (&tools.narrow_icon, "Fit to Text Width")
                } else {
                    (&tools.widen_icon, "Widen Table")
                };
                buttons.push(tool("table-widen", icon, label).on_click(choose(Choice {
                    wide: wide.is_none(),
                    ..choice
                })));
            }
        }

        let (body, breakout) = if cards {
            (
                table_card_row(look, self.row_ix, self.cells, &self.labels),
                0.,
            )
        } else {
            let (widths, outer) = match wide {
                Some((widths, outer)) => (widths, *outer),
                None => (&plan.widths, plan.outer),
            };
            let row = table_fitted_row(look, self.row_ix, self.cells, &metrics, widths, outer);
            let row = if wide.is_none() && outer > column + 0.5 {
                let max_scroll = (outer - column).max(0.);
                let scroll_x = tables.scroll_x(key).clamp(0., max_scroll);
                let tables = tables.clone();
                div()
                    .w_full()
                    .overflow_hidden()
                    .on_scroll(move |event: &gpui::ScrollEvent, window, cx| {
                        let dx = f32::from(
                            event
                                .delta
                                .pixel_delta(px(20.), gpui::size(px(column), px(200.)))
                                .x,
                        );
                        if dx.abs() > 0. {
                            let next = (tables.scroll_x(key) - dx).clamp(0., max_scroll);
                            if (next - tables.scroll_x(key)).abs() > 0.01 {
                                tables.set_scroll_x(key, next);
                                cx.stop_propagation();
                                window.refresh();
                            }
                        }
                    })
                    .child(row.max_w(px(outer)).flex_none().ml(px(-scroll_x)))
            } else {
                row
            };
            (
                row,
                ((outer - column) / 2.).max(0.) * f32::from(wide.is_some() as u8),
            )
        };
        if buttons.is_empty() {
            return if breakout > 0. {
                div().mx(px(-breakout)).child(body).into_any_element()
            } else {
                body.into_any_element()
            };
        }
        let rise = (tools.height + px(4.)) / 2.;
        let pill = div()
            .absolute()
            .top_0()
            .right(look.pad.0 * 0.5)
            .flex()
            .gap(px(1.))
            .p(px(1.))
            .rounded(tools.radius + px(2.))
            .bg(look.background)
            .border_1()
            .border_color(look.border)
            .children(buttons);
        div()
            .relative()
            .group(group.clone())
            .mx(px(-breakout))
            .mt(-rise)
            .pt(rise)
            .child(Hover::probe(group.clone()))
            .child(body)
            .child(Hover::revealed(pill, &group))
            .into_any_element()
    }
}

/// A table of a body with [`MarkupStyle::tables`], laid out when it
/// renders: only then can its text be measured.
#[derive(IntoElement)]
pub(crate) struct TableBlock {
    pub(crate) id: ElementId,
    pub(crate) scroll_id: ElementId,
    pub(crate) key: Key,
    pub(crate) tools: TableTools,
    pub(crate) room: Room,
    pub(crate) look: TableLook,
    /// Each cell's text, the header's first.
    pub(crate) pieces: Vec<Vec<Vec<Piece>>>,
    /// The header's cells, for the cards' labels.
    pub(crate) labels: Vec<Vec<Segment>>,
    pub(crate) cells: Vec<Vec<AnyElement>>,
}

/// A table's measure, and what it was taken of.
#[derive(Default)]
struct TableMeasure(Option<(u64, Rc<Metrics>)>);

impl TableBlock {
    /// What the table's measure depends on, hashed.
    fn stamp(&self) -> u64 {
        let look = &self.look;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.pieces.hash(&mut hasher);
        (&look.font_family, &look.mono_family).hash(&mut hasher);
        for size in [
            f32::from(look.text_size),
            look.code_scale,
            f32::from(look.pad.0),
            f32::from(look.chip_pad),
        ] {
            size.to_bits().hash(&mut hasher);
        }
        hasher.finish()
    }

    fn measure(&self, window: &Window) -> Metrics {
        let look = &self.look;
        let text_system = window.text_system();
        let mut seen = HashMap::<(String, Face), f32>::new();
        let mut width = |text: &str, face: Face| {
            *seen.entry((text.to_owned(), face)).or_insert_with(|| {
                let (family, features, weight, size) = match face {
                    Face::Code => (
                        &look.mono_family,
                        &look.mono_features,
                        FontWeight::NORMAL,
                        look.text_size * look.code_scale,
                    ),
                    Face::Strong => (
                        &look.font_family,
                        &look.text_features,
                        look.strong,
                        look.text_size,
                    ),
                    Face::Plain => (
                        &look.font_family,
                        &look.text_features,
                        FontWeight::NORMAL,
                        look.text_size,
                    ),
                };
                let run = gpui::TextRun {
                    len: text.len(),
                    font: gpui::Font {
                        family: family.clone(),
                        features: features.clone(),
                        fallbacks: None,
                        weight,
                        style: gpui::FontStyle::Normal,
                    },
                    color: Hsla::default(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line = text_system.shape_line(text.to_owned().into(), size, &[run], None);
                f32::from(line.width)
            })
        };
        let size = f32::from(look.text_size);
        let sizes = Sizes {
            pad: f32::from(look.pad.0),
            ch: size * 0.52,
            chip: f32::from(look.chip_pad),
        };
        Metrics::of(&self.pieces, look.alignments.len(), sizes, &mut width)
    }
}

impl RenderOnce for TableBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let measure = window.use_keyed_state(self.id.clone(), cx, |_, _| TableMeasure::default());
        let stamp = self.stamp();
        let known = (measure.read(cx).0.as_ref())
            .filter(|(of, _)| *of == stamp)
            .map(|(_, metrics)| metrics.clone());
        let metrics = known.unwrap_or_else(|| {
            let metrics = Rc::new(self.measure(window));
            measure.update(cx, |m, _| m.0 = Some((stamp, metrics.clone())));
            metrics
        });
        let look = &self.look;
        let Some(plan) = metrics.plan(self.room) else {
            return table_grid(look, self.cells).into_any_element();
        };
        let (tables, key, tools) = (self.tools.tables.clone(), self.key, &self.tools);
        let choice = tables.choice(key);
        let cards = plan.stackable && choice.cards.unwrap_or(plan.cards);
        let wide = plan.wide.as_ref().filter(|_| choice.wide && !cards);
        let column = f32::from(self.room.column);

        // Unique on screen, as hover groups must be.
        let group = SharedString::from(format!("table-tools-{}-{}", key.0, key.1));
        let tool = |id: &'static str, icon: &SharedString, label: &'static str| {
            let glyph = SharedString::from(format!("{group}-{id}"));
            let (color, hover_color, hover_background) =
                (tools.color, tools.hover_color, tools.hover_background);
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .group(glyph.clone())
                .flex()
                .items_center()
                .justify_center()
                .size(tools.height)
                .rounded(tools.radius)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_background))
                .child(
                    svg()
                        .path(icon.clone())
                        .size(tools.icon_size)
                        .flex_none()
                        .text_color(color)
                        .group_hover(glyph, move |s| s.text_color(hover_color)),
                )
                .tooltip_beside(move |_, cx| {
                    chasm_ui::tip::labelled(label, None::<SharedString>, cx)
                })
        };
        let choose = |choice: Choice| {
            let tables = tables.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                tables.choose(key, choice);
                window.refresh();
            }
        };
        let mut buttons = Vec::new();
        if plan.stackable {
            let (icon, label) = if cards {
                (&tools.table_icon, "Show as Table")
            } else {
                (&tools.cards_icon, "Show as Cards")
            };
            buttons.push(tool("table-cards", icon, label).on_click(choose(Choice {
                cards: Some(!cards),
                ..choice
            })));
        }
        if plan.wide.is_some() && !cards {
            let (icon, label) = if wide.is_some() {
                (&tools.narrow_icon, "Fit to Text Width")
            } else {
                (&tools.widen_icon, "Widen Table")
            };
            buttons.push(tool("table-widen", icon, label).on_click(choose(Choice {
                wide: wide.is_none(),
                ..choice
            })));
        }

        let (body, breakout) = if cards {
            (table_cards(look, self.cells, &self.labels), 0.)
        } else {
            let (widths, outer) = match wide {
                Some((widths, outer)) => (widths, *outer),
                None => (&plan.widths, plan.outer),
            };
            let table = table_fitted(look, self.cells, &metrics, widths, outer);
            let table = if wide.is_none() && outer > column + 0.5 {
                // Even a few characters a column don't fit: it scrolls
                // sideways.
                div().child(
                    div()
                        .id(self.scroll_id)
                        .overflow_x_scroll()
                        .restrict_scroll_to_axis()
                        .flex()
                        .child(table.max_w(px(outer)).flex_none()),
                )
            } else {
                table
            };
            (
                table,
                ((outer - column) / 2.).max(0.) * f32::from(wide.is_some() as u8),
            )
        };
        if buttons.is_empty() {
            return body.into_any_element();
        }
        // A pill across the table's top edge, at its right corner. The
        // group reaches as far above the table as the pill does, so the
        // pointer stays on it while on the pill.
        let rise = (tools.height + px(4.)) / 2.;
        let pill = div()
            .absolute()
            .top_0()
            .right(look.pad.0 * 0.5)
            .flex()
            .gap(px(1.))
            .p(px(1.))
            .rounded(tools.radius + px(2.))
            .bg(look.background)
            .border_1()
            .border_color(look.border)
            .children(buttons);
        div()
            .relative()
            .group(group.clone())
            .mx(px(-breakout))
            .mt(-rise)
            .pt(rise)
            .child(Hover::probe(group.clone()))
            .child(body)
            .child(Hover::revealed(pill, &group))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    const SIZES: Sizes = Sizes {
        pad: 13.,
        ch: 8.,
        chip: 5.,
    };

    /// The metrics of a table whose cells are `rows`, at 8 px a character.
    fn metrics(rows: &[&[&str]]) -> Metrics {
        let rows: Vec<Vec<Vec<Piece>>> = (rows.iter())
            .map(|row| {
                (row.iter())
                    .map(|text| {
                        vec![Piece {
                            text: (*text).to_owned(),
                            face: Face::Plain,
                        }]
                    })
                    .collect()
            })
            .collect();
        let columns = rows[0].len();
        Metrics::of(&rows, columns, SIZES, &mut |text, _| {
            text.chars().count() as f32 * 8.
        })
    }

    fn room(column: f32, pane: f32) -> Room {
        Room {
            column: px(column),
            pane: px(pane),
        }
    }

    #[test]
    fn a_pane_wider_than_the_body_offers_a_wider_table() {
        let long = "word ".repeat(60);
        let m = metrics(&[&["Id", "Problem", "Notes"], &["#1", &long, &long]]);
        let plan = m.plan(room(700., 1300.)).unwrap();
        let (widths, outer) = plan.wide.as_ref().unwrap();
        assert!(*outer > plan.outer + 300. && *outer <= 1300., "{outer}");
        // No column is wider than a comfortable line.
        assert!(widths.iter().all(|w| *w <= 64. * 8.), "{widths:?}");
    }

    #[test]
    fn prose_shows_as_cards_only_where_its_columns_are_too_narrow() {
        let long = "word ".repeat(60);
        let rows: &[&[&str]] = &[
            &["Id", "Problem", "Plan", "Notes"],
            &["#1", &long, &long, &long],
            &["#2", &long, &long, &long],
        ];
        let m = metrics(rows);
        let wide = m.plan(room(1200., 1200.)).unwrap();
        assert!(wide.stackable && !wide.cards);
        let narrow = m.plan(room(420., 420.)).unwrap();
        assert!(narrow.stackable && narrow.cards);
        // Values compare across rows, so they stay a table however narrow.
        let values = metrics(&[
            &["Benchmark", "Before", "After", "Change", "Runs", "Noise"],
            &["parse_large", "12.4 ms", "9.1 ms", "-27%", "200", "1.2%"],
        ]);
        let plan = values.plan(room(300., 300.)).unwrap();
        assert!(!plan.stackable && !plan.cards);
    }

    #[test]
    fn a_table_is_planned_once_for_each_room() {
        let long = "several words that go on and on for a while in this cell";
        let table = metrics(&[&["a", "b"], &[long, long], &["x", long]]);
        let narrow = table.plan(room(400., 900.)).unwrap();
        assert!(Rc::ptr_eq(&narrow, &table.plan(room(400., 900.)).unwrap()));
        let wider = table.plan(room(600., 900.)).unwrap();
        assert!(wider.outer > narrow.outer);
        // One that fits the room needs no plan, kept or not.
        assert_eq!(table.plan(room(4000., 4000.)), None);
        assert_eq!(table.plan(room(400., 900.)), Some(narrow));
    }
}
