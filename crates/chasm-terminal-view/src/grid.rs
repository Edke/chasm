//! What to paint for each row of a [`Screen`], kept between frames.
//!
//! A row is prepared again only when its cells, the theme or the palette
//! change. Rows the owner marks as changed are the only ones compared, so
//! a frame that moves only the cursor touches no row. A row that moved to
//! another slot keeps its preparation: rows are matched by [`LineId`], so
//! output scrolling the screen prepares only the lines it adds, and
//! [`Grid::shift`] moves rows a scrolling region moved with them. Preparing
//! a row shapes only graphemes not shaped before: shapes are cached by
//! grapheme and font style, not by colour or position, so a grapheme seen
//! anywhere on the grid is never shaped twice.

use std::collections::{BTreeMap, BTreeSet, HashMap};

#[cfg(test)]
use chasm_shim_protocol::Screen;
use chasm_shim_protocol::{Cell, Rgb, Row, RowShift, Width};
use compact_str::CompactString;
use gpui::Hsla;

use crate::theme::{DIM, TerminalTheme, hsla, mix};
use crate::viewport::LineId;

/// What a grapheme is shaped by: its text and font style.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ShapeKey {
    pub text: CompactString,
    pub bold: bool,
    pub italic: bool,
}

/// Columns `col..col + cols` of a row in one colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub col: usize,
    pub cols: usize,
    pub color: Hsla,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnderlineKind {
    Single,
    Double,
    Curl,
    Dotted,
    Dashed,
}

/// A shaped grapheme and the cells it occupies.
#[derive(Clone, Debug)]
pub struct Glyph<S> {
    pub col: usize,
    /// 2 for a wide grapheme followed by its spacer, else 1.
    pub cols: usize,
    pub color: Hsla,
    pub shape: S,
}

#[derive(Clone, Debug)]
pub struct PreparedRow<S> {
    /// The line it was prepared for, if any.
    line: Option<LineId>,
    source: Row,
    /// Cells whose background isn't the theme's, merged left to right.
    pub backgrounds: Vec<Span>,
    /// A cell holds a powerline glyph, drawn to fit its cell exactly.
    pub powerline: bool,
    /// In column order.
    pub glyphs: Vec<Glyph<S>>,
    pub underlines: Vec<(UnderlineKind, Span)>,
    pub strikes: Vec<Span>,
}

/// What a [`Grid::sync_rows`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub rows_prepared: usize,
    /// Rows whose cells were compared against the screen.
    pub rows_compared: usize,
    /// Whether the sync stayed on the in-place fast path.
    pub in_place: bool,
}

/// The prepared rows of one screen. `S` is a shaped grapheme.
pub struct Grid<S> {
    rows: Vec<PreparedRow<S>>,
    /// What the prepared rows were resolved with.
    colors: Option<(TerminalTheme, BTreeMap<u8, Rgb>, usize)>,
    /// Rows that may have changed since the last sync; `None` for any.
    dirty: Option<BTreeSet<usize>>,
    last_sync: SyncStats,
}

impl<S> Default for Grid<S> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            colors: None,
            dirty: None,
            last_sync: SyncStats::default(),
        }
    }
}

impl<S: Clone> Grid<S> {
    pub fn rows(&self) -> &[PreparedRow<S>] {
        &self.rows
    }

    /// What the last sync did.
    pub fn last_sync(&self) -> SyncStats {
        self.last_sync
    }

    /// Forgets every prepared row, for a font change.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Says rows of the screen may have changed.
    pub fn mark_rows(&mut self, rows: impl IntoIterator<Item = usize>) {
        if let Some(dirty) = &mut self.dirty {
            dirty.extend(rows);
        }
    }

    /// Says any row of the screen may have changed.
    pub fn mark_all(&mut self) {
        self.dirty = None;
    }

    /// Moves the prepared rows as `shifts` moved the screen's, so the rows
    /// they keep are not prepared again, and updates each slot's [`LineId`]
    /// from the new `top` line so subsequent [`Self::sync_rows`] stays on
    /// the in-place fast path.
    pub fn shift(&mut self, shifts: &[RowShift], top: Option<LineId>) {
        for shift in shifts {
            if u16::try_from(self.rows.len()).is_ok_and(|n| shift.is_valid(n)) {
                shift.apply(&mut self.rows);
            } else {
                self.rows.clear();
                return;
            }
        }
        if let Some(top) = top {
            for (r, row) in self.rows.iter_mut().enumerate() {
                row.line = match top {
                    LineId::Primary(n) => Some(LineId::Primary(n + r as u64)),
                    LineId::Alt(n) => u16::try_from(r)
                        .ok()
                        .and_then(|r| n.checked_add(r))
                        .map(LineId::Alt),
                };
            }
        }
    }

    /// [`sync_rows`](Self::sync_rows) for a live primary screen's rows,
    /// the first of them line `top`.
    #[cfg(test)]
    pub fn sync(
        &mut self,
        screen: &Screen,
        top: u64,
        theme: &TerminalTheme,
        shape: impl FnMut(&str, bool, bool) -> S,
    ) -> SyncStats {
        let cols = usize::from(screen.size.0);
        let row = |r: usize| (Some(LineId::Primary(top + r as u64)), &screen.rows[r]);
        self.sync_rows(screen.rows.len(), row, cols, &screen.palette, theme, shape)
    }

    /// Prepares the `count` displayed rows that changed since the last
    /// sync, among those marked, shaping graphemes with `shape`. `row(r)`
    /// is slot `r`'s line and cells.
    pub fn sync_rows<'a>(
        &mut self,
        count: usize,
        row: impl Fn(usize) -> (Option<LineId>, &'a Row),
        cols: usize,
        palette: &BTreeMap<u8, Rgb>,
        theme: &TerminalTheme,
        mut shape: impl FnMut(&str, bool, bool) -> S,
    ) -> SyncStats {
        let colors_changed = self
            .colors
            .as_ref()
            .is_none_or(|(t, p, c)| t != theme || p != palette || *c != cols);
        if colors_changed {
            self.colors = Some((theme.clone(), palette.clone(), cols));
            self.rows.clear();
        }
        let dirty = self
            .dirty
            .replace(BTreeSet::new())
            .filter(|_| self.rows.len() == count);
        let marked = |i: usize| dirty.as_ref().is_none_or(|d| d.contains(&i));
        // Rows stay in their slots unless the top line moved.
        let in_place = dirty.is_some()
            && count > 0
            && self.rows.len() == count
            && self.rows[0].line == row(0).0;
        let mut stats = SyncStats {
            in_place,
            ..SyncStats::default()
        };
        if let (true, Some(dirty)) = (in_place, &dirty) {
            for &i in dirty.range(..count) {
                let (line, source) = row(i);
                let p = &mut self.rows[i];
                p.line = line;
                stats.rows_compared += 1;
                if p.source != *source {
                    prepare_into(p, line, source, cols, theme, palette, &mut shape);
                    stats.rows_prepared += 1;
                }
            }
            self.last_sync = stats;
            return stats;
        }
        // A marked slot's old row may serve another slot showing its line.
        let mut old: Vec<Option<PreparedRow<S>>> = std::mem::take(&mut self.rows)
            .into_iter()
            .map(Some)
            .collect();
        let by_line: HashMap<LineId, usize> = old
            .iter()
            .enumerate()
            .filter(|&(i, _)| i >= count || marked(i))
            .filter_map(|(i, p)| Some((p.as_ref()?.line?, i)))
            .collect();
        let mut rows = Vec::with_capacity(count);
        for i in 0..count {
            let (line, source) = row(i);
            if !marked(i)
                && let Some(mut kept) = old.get_mut(i).and_then(Option::take)
            {
                kept.line = line;
                rows.push(kept);
                continue;
            }
            let here = old.get(i).is_some_and(|p| {
                p.as_ref().is_some_and(|p| {
                    stats.rows_compared += 1;
                    p.source == *source
                })
            });
            let from = if here {
                Some(i)
            } else {
                line.and_then(|l| by_line.get(&l).copied()).filter(|&j| {
                    old[j].as_ref().is_some_and(|p| {
                        p.line == line && {
                            stats.rows_compared += 1;
                            p.source == *source
                        }
                    })
                })
            };
            let prepared = match from.and_then(|j| old[j].take()) {
                Some(mut kept) => {
                    kept.line = line;
                    kept
                }
                None => {
                    stats.rows_prepared += 1;
                    prepare(line, source, cols, theme, palette, &mut shape)
                }
            };
            rows.push(prepared);
        }
        self.rows = rows;
        self.last_sync = stats;
        stats
    }
}

fn prepare<S>(
    line: Option<LineId>,
    row: &Row,
    cols: usize,
    theme: &TerminalTheme,
    palette: &BTreeMap<u8, Rgb>,
    shape: &mut impl FnMut(&str, bool, bool) -> S,
) -> PreparedRow<S> {
    let mut out = PreparedRow {
        line,
        source: Row {
            wrapped: false,
            cells: Vec::new(),
        },
        backgrounds: Vec::new(),
        powerline: false,
        glyphs: Vec::new(),
        underlines: Vec::new(),
        strikes: Vec::new(),
    };
    prepare_into(&mut out, line, row, cols, theme, palette, shape);
    out
}

fn prepare_into<S>(
    out: &mut PreparedRow<S>,
    line: Option<LineId>,
    row: &Row,
    cols: usize,
    theme: &TerminalTheme,
    palette: &BTreeMap<u8, Rgb>,
    shape: &mut impl FnMut(&str, bool, bool) -> S,
) {
    out.line = line;
    out.source.wrapped = row.wrapped;
    out.source.cells.clone_from(&row.cells);
    out.backgrounds.clear();
    out.powerline = false;
    out.glyphs.clear();
    out.underlines.clear();
    out.strikes.clear();
    let blank = Cell {
        text: CompactString::const_new(" "),
        width: Width::Single,
        fg: chasm_shim_protocol::Color::fg(),
        bg: chasm_shim_protocol::Color::bg(),
        underline: None,
        flags: 0,
        link: None,
    };
    for col in 0..cols {
        let cell = row.cells.get(col).unwrap_or(&blank);
        let has = |flag: u16| cell.flags & flag != 0;
        let (fg, bg) = cell_colors(cell, theme, palette);
        if bg != theme.background {
            push_span(&mut out.backgrounds, col, hsla(bg));
        }
        if has(Cell::FLAG_HIDDEN) {
            continue;
        }
        let fg = hsla(fg);
        let text = cell.text.as_str();
        out.powerline |= text.chars().next().is_some_and(is_powerline);
        if cell.width != Width::Spacer && !text.trim().is_empty() {
            let wide = cell.width == Width::Wide
                && col + 1 < cols
                && row
                    .cells
                    .get(col + 1)
                    .is_some_and(|c| c.width == Width::Spacer);
            out.glyphs.push(Glyph {
                col,
                cols: if wide { 2 } else { 1 },
                color: fg,
                shape: shape(text, has(Cell::FLAG_BOLD), has(Cell::FLAG_ITALIC)),
            });
        }
        if let Some(kind) = underline_kind(cell.flags) {
            let color = cell
                .underline
                .map_or(fg, |c| hsla(theme.resolve(c, palette)));
            match out.underlines.last_mut() {
                Some((k, span))
                    if *k == kind && span.color == color && span.col + span.cols == col =>
                {
                    span.cols += 1;
                }
                _ => out.underlines.push((
                    kind,
                    Span {
                        col,
                        cols: 1,
                        color,
                    },
                )),
            }
        }
        if has(Cell::FLAG_STRIKEOUT) {
            push_span(&mut out.strikes, col, fg);
        }
    }
}

/// Whether `c` is one of the powerline glyphs Ghostty won't extend a row's
/// background past.
fn is_powerline(c: char) -> bool {
    matches!(u32::from(c), 0xE0B0..=0xE0C8 | 0xE0CA | 0xE0CC..=0xE0D2 | 0xE0D4)
}

/// The foreground and background `cell` is painted with.
pub fn cell_colors(cell: &Cell, theme: &TerminalTheme, palette: &BTreeMap<u8, Rgb>) -> (Rgb, Rgb) {
    let mut fg = theme.resolve(cell.fg, palette);
    let mut bg = theme.resolve(cell.bg, palette);
    if cell.flags & Cell::FLAG_INVERSE != 0 {
        std::mem::swap(&mut fg, &mut bg);
    }
    if cell.flags & Cell::FLAG_DIM != 0 {
        fg = mix(bg, fg, DIM);
    }
    (fg, bg)
}

fn push_span(spans: &mut Vec<Span>, col: usize, color: Hsla) {
    match spans.last_mut() {
        Some(span) if span.color == color && span.col + span.cols == col => span.cols += 1,
        _ => spans.push(Span {
            col,
            cols: 1,
            color,
        }),
    }
}

/// The underline a cell's flags ask for. The terminal sets at most one;
/// a curl wins if several are set.
fn underline_kind(flags: u16) -> Option<UnderlineKind> {
    [
        (Cell::FLAG_UNDERCURL, UnderlineKind::Curl),
        (Cell::FLAG_DOUBLE_UNDERLINE, UnderlineKind::Double),
        (Cell::FLAG_DOTTED_UNDERLINE, UnderlineKind::Dotted),
        (Cell::FLAG_DASHED_UNDERLINE, UnderlineKind::Dashed),
        (Cell::FLAG_UNDERLINE, UnderlineKind::Single),
    ]
    .into_iter()
    .find(|(flag, _)| flags & flag != 0)
    .map(|(_, kind)| kind)
}

#[cfg(test)]
mod tests {
    use chasm_shim_protocol::{Color, Cursor, CursorShape, Frame};

    use super::*;

    fn cell(text: &str) -> Cell {
        Cell {
            text: text.into(),
            width: Width::Single,
            fg: Color::fg(),
            bg: Color::bg(),
            underline: None,
            flags: 0,
            link: None,
        }
    }

    fn row(text: &str) -> Row {
        Row {
            wrapped: false,
            cells: text.chars().map(|c| cell(&c.to_string())).collect(),
        }
    }

    fn frame(rev: u64, full: bool, rows: Vec<(u16, Row)>) -> Frame {
        Frame {
            stream_gen: 1,
            rev,
            full,
            size: (8, 3),
            cursor: Cursor {
                col: 0,
                row: 0,
                shape: CursorShape::Block,
                visible: true,
                blinking: false,
            },
            alt_screen: false,
            history_len: 0,
            rows,
            palette: None,
            title: None,
            history_start: 0,
            history_gen: None,
            modes: None,
            palette_resets: Vec::new(),
            default_colors: None,
            links: Vec::new(),
            shift: None,
            packed: None,
        }
    }

    /// Syncs, recording the graphemes shaped.
    fn sync(grid: &mut Grid<u32>, screen: &Screen) -> (SyncStats, Vec<String>) {
        sync_at(grid, screen, 0)
    }

    /// [`sync`] with the screen's first row line `top`.
    fn sync_at(grid: &mut Grid<u32>, screen: &Screen, top: u64) -> (SyncStats, Vec<String>) {
        let mut shaped = Vec::new();
        let stats = grid.sync(screen, top, &TerminalTheme::default(), |text, _, _| {
            shaped.push(text.to_string());
            0
        });
        (stats, shaped)
    }

    #[test]
    fn changing_one_row_prepares_only_that_row() {
        let mut screen = Screen::from_full(&frame(
            1,
            true,
            vec![(0, row("abc")), (1, row("def")), (2, row("ghi"))],
        ))
        .unwrap();
        let mut grid = Grid::default();
        let (stats, shaped) = sync(&mut grid, &screen);
        assert_eq!(stats.rows_prepared, 3);
        assert_eq!(shaped.len(), 9);

        // A delta changing row 1, with rows 1 and 2 marked.
        screen
            .apply(&frame(2, false, vec![(1, row("dXa"))]))
            .unwrap();
        grid.mark_rows([1, 2]);
        let (stats, shaped) = sync(&mut grid, &screen);
        assert_eq!(stats.rows_prepared, 1);
        assert!(stats.in_place);
        assert_eq!(shaped, ["d", "X", "a"]);

        // A cursor-only delta prepares nothing.
        let mut moved = frame(3, false, Vec::new());
        moved.cursor.col = 2;
        screen.apply(&moved).unwrap();
        let stats = sync(&mut grid, &screen).0;
        assert_eq!(stats.rows_prepared, 0);
        assert_eq!(stats.rows_compared, 0);
        assert!(stats.in_place);

        // A changed row that isn't marked is left as it was, until any row
        // may have changed.
        screen
            .apply(&frame(4, false, vec![(0, row("abX"))]))
            .unwrap();
        assert_eq!(sync(&mut grid, &screen).0.rows_prepared, 0);
        grid.mark_all();
        assert_eq!(sync(&mut grid, &screen).0.rows_prepared, 1);

        // A palette change recolours every row.
        let mut recolored = frame(5, false, Vec::new());
        recolored.palette = Some(vec![(1, Rgb { r: 1, g: 2, b: 3 })]);
        screen.apply(&recolored).unwrap();
        assert_eq!(sync(&mut grid, &screen).0.rows_prepared, 3);
    }

    #[test]
    fn rows_scrolled_to_another_slot_keep_their_preparation() {
        let mut screen = Screen::from_full(&frame(
            1,
            true,
            vec![(0, row("abc")), (1, row("def")), (2, row("ghi"))],
        ))
        .unwrap();
        let mut grid = Grid::default();
        sync_at(&mut grid, &screen, 10);

        // Output scrolls a line: every slot changes, one line is new.
        screen
            .apply(&frame(
                2,
                false,
                vec![(0, row("def")), (1, row("ghi")), (2, row("jkl"))],
            ))
            .unwrap();
        grid.mark_rows([0, 1, 2]);
        let (stats, shaped) = sync_at(&mut grid, &screen, 11);
        assert_eq!(stats.rows_prepared, 1);
        assert_eq!(shaped, ["j", "k", "l"]);
        let texts: Vec<usize> = grid.rows().iter().map(|r| r.glyphs.len()).collect();
        assert_eq!(texts, [3, 3, 3]);

        // A line whose cells changed as it moved is prepared again.
        screen
            .apply(&frame(
                3,
                false,
                vec![(0, row("ghX")), (1, row("jkl")), (2, row("mno"))],
            ))
            .unwrap();
        grid.mark_all();
        assert_eq!(sync_at(&mut grid, &screen, 12).0.rows_prepared, 2);
    }

    #[test]
    fn rows_a_scrolling_region_moved_keep_their_preparation() {
        let mut screen = Screen::from_full(&frame(
            1,
            true,
            vec![(0, row("abc")), (1, row("def")), (2, row("ghi"))],
        ))
        .unwrap();
        let mut grid = Grid::default();
        sync(&mut grid, &screen);
        let mut scroll = |grid: &mut Grid<u32>, rev, top, bottom, delta, rows: Vec<(u16, Row)>| {
            let mut f = frame(rev, false, rows);
            f.shift = Some(RowShift { top, bottom, delta });
            screen.apply(&f).unwrap();
            grid.shift(&[f.shift.unwrap()], Some(LineId::Primary(0)));
            // The top line stays put, so the rows are synced in place.
            assert_eq!(grid.rows()[0].line, Some(LineId::Primary(0)));
            grid.mark_rows(f.rows.iter().map(|(i, _)| usize::from(*i)));
            let (stats, shaped) = sync(grid, &screen);
            assert!(stats.in_place);
            assert_eq!(stats.rows_compared, f.rows.len());
            let sources: Vec<_> = grid.rows().iter().map(|r| r.source.clone()).collect();
            assert_eq!(sources, screen.rows);
            (stats.rows_prepared, shaped)
        };

        // A region of the top two rows scrolls up a line; the last row
        // stays, and so does the top line's number.
        let (prepared, shaped) = scroll(&mut grid, 2, 0, 2, 1, vec![(1, row("jkl"))]);
        assert_eq!(
            (prepared, shaped),
            (1, vec!["j".into(), "k".into(), "l".into()])
        );
        // And down a line.
        assert_eq!(scroll(&mut grid, 3, 0, 2, -1, vec![(0, row("mno"))]).0, 1);
        // The whole screen, two lines at once.
        let rows = vec![(1, row("pqr")), (2, row("stu"))];
        assert_eq!(scroll(&mut grid, 4, 0, 3, 2, rows).0, 2);
    }

    #[test]
    fn primary_scroll_with_shift_stays_in_place_without_comparing_unchanged_rows() {
        let mut screen = Screen::from_full(&frame(
            1,
            true,
            vec![(0, row("abc")), (1, row("def")), (2, row("ghi"))],
        ))
        .unwrap();
        let mut grid = Grid::default();
        sync_at(&mut grid, &screen, 10);

        // Primary scroll: history_len increases by 1, top moves from 10 to 11.
        let mut f = frame(2, false, vec![(2, row("jkl"))]);
        f.history_len = 1;
        f.shift = Some(RowShift {
            top: 0,
            bottom: 3,
            delta: 1,
        });
        screen.apply(&f).unwrap();
        grid.shift(&[f.shift.unwrap()], Some(LineId::Primary(11)));
        grid.mark_rows(f.rows.iter().map(|(i, _)| usize::from(*i)));
        let (stats, shaped) = sync_at(&mut grid, &screen, 11);
        assert!(stats.in_place);
        assert_eq!(stats.rows_compared, 1);
        assert_eq!(stats.rows_prepared, 1);
        assert_eq!(shaped, ["j", "k", "l"]);
        let sources: Vec<_> = grid.rows().iter().map(|r| r.source.clone()).collect();
        assert_eq!(sources, screen.rows);
    }

    #[test]
    fn inverse_swaps_and_hidden_keeps_only_the_background() {
        let mut inverse = cell("i");
        inverse.flags = Cell::FLAG_INVERSE;
        let mut hidden = cell("h");
        hidden.flags = Cell::FLAG_HIDDEN | Cell::FLAG_UNDERLINE;
        hidden.bg = Color::Indexed(2);
        let screen = Screen::from_full(&frame(
            1,
            true,
            vec![(
                0,
                Row {
                    wrapped: false,
                    cells: vec![inverse, hidden],
                },
            )],
        ))
        .unwrap();
        let mut grid = Grid::default();
        sync(&mut grid, &screen);
        let theme = TerminalTheme::default();
        let row = &grid.rows()[0];
        assert_eq!(row.glyphs.len(), 1);
        assert_eq!(row.glyphs[0].color, hsla(theme.background));
        let bgs: Vec<_> = row.backgrounds.iter().map(|s| s.color).collect();
        assert_eq!(bgs, [hsla(theme.foreground), hsla(theme.ansi[2])]);
        assert!(row.underlines.is_empty());
    }
}
