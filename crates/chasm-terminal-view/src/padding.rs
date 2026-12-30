//! What colours the padding round a terminal's grid, after Ghostty's
//! `window-padding-color`.
//!
//! The padding is the terminal's background, which is the program's own
//! when it set one (OSC 11). Extending, each edge's padding takes the
//! background of the cells beside it: the space left and right of a row
//! takes its first and last cells' backgrounds, and the space above the
//! first row and below the last, those rows' backgrounds column by column.
//! `extend` leaves the space above or below a row the terminal's
//! background unless the whole row has one background that isn't the
//! terminal's and no powerline glyph, so prompts, status lines and text on
//! the terminal's background don't spread into it. Only the edge cells of
//! the prepared rows are read.

use chasm_config::PaddingColor;
use gpui::Hsla;

use crate::grid::{PreparedRow, Span};

/// What to paint over the terminal's background in the padding.
#[cfg(test)]
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PaddingFill {
    /// The first row's backgrounds, stretched over the space above it.
    pub top: Vec<Span>,
    /// The last row's backgrounds, stretched over the space below it.
    pub bottom: Vec<Span>,
    /// Beside each row, its first and last cells' backgrounds; `None` for
    /// the terminal's.
    pub sides: Vec<(Option<Hsla>, Option<Hsla>)>,
}

/// The spans of `row` that may spread into the top or bottom padding.
pub(crate) fn edge_spans<S>(
    mode: PaddingColor,
    row: Option<&PreparedRow<S>>,
    cols: usize,
) -> &[Span] {
    if mode == PaddingColor::Background || cols == 0 {
        return &[];
    }
    match row {
        Some(row) if mode == PaddingColor::ExtendAlways || uniform(row, cols) => &row.backgrounds,
        _ => &[],
    }
}

/// The first and last cell backgrounds of `row` for the left and right
/// padding; `None` where the cell uses the terminal's background.
pub(crate) fn side_colors<S>(row: &PreparedRow<S>, cols: usize) -> (Option<Hsla>, Option<Hsla>) {
    let first = row.backgrounds.first().filter(|s| s.col == 0);
    let last = row.backgrounds.last().filter(|s| s.col + s.cols >= cols);
    (first.map(|s| s.color), last.map(|s| s.color))
}

/// The padding of `rows`, `cols` cells wide.
#[cfg(test)]
pub(crate) fn fill<S>(mode: PaddingColor, rows: &[PreparedRow<S>], cols: usize) -> PaddingFill {
    if mode == PaddingColor::Background || cols == 0 {
        return PaddingFill::default();
    }
    PaddingFill {
        top: edge_spans(mode, rows.first(), cols).to_vec(),
        bottom: edge_spans(mode, rows.last(), cols).to_vec(),
        sides: rows.iter().map(|row| side_colors(row, cols)).collect(),
    }
}

/// Whether `row`'s background may spread above or below it under
/// `extend`: one colour across every cell, not the terminal's, and no
/// powerline glyph.
fn uniform<S>(row: &PreparedRow<S>, cols: usize) -> bool {
    !row.powerline && matches!(row.backgrounds.as_slice(), [s] if s.col == 0 && s.cols >= cols)
}

#[cfg(test)]
mod tests {
    use chasm_shim_protocol::{Cell, Color, Cursor, CursorShape, Frame, Rgb, Row, Screen, Width};

    use super::*;
    use crate::grid::Grid;
    use crate::theme::{TerminalTheme, hsla};

    const COLS: u16 = 4;
    const BLUE: Rgb = Rgb {
        r: 0x1a,
        g: 0x1b,
        b: 0x25,
    };
    const RED: Rgb = Rgb {
        r: 0x80,
        g: 0,
        b: 0,
    };

    fn cell(text: &str, bg: Option<Rgb>) -> Cell {
        Cell {
            text: text.into(),
            width: Width::Single,
            fg: Color::fg(),
            bg: bg.map_or(Color::bg(), Color::Rgb),
            underline: None,
            flags: 0,
            link: None,
        }
    }

    /// A row of `COLS` cells: `text`'s characters, padded with spaces, on
    /// the backgrounds `bg` gives each column.
    fn row(text: &str, bg: impl Fn(usize) -> Option<Rgb>) -> Row {
        let chars: Vec<char> = text.chars().collect();
        Row {
            wrapped: false,
            cells: (0..usize::from(COLS))
                .map(|c| cell(&chars.get(c).unwrap_or(&' ').to_string(), bg(c)))
                .collect(),
        }
    }

    fn on(color: Rgb) -> impl Fn(usize) -> Option<Rgb> {
        move |_| Some(color)
    }

    /// The padding of a screen of `rows`, the program's background `bg`
    /// (OSC 11) over the theme's.
    fn padding(mode: PaddingColor, rows: Vec<Row>) -> PaddingFill {
        let frame = Frame {
            stream_gen: 1,
            rev: 1,
            full: true,
            size: (COLS, rows.len() as u16),
            cursor: Cursor {
                col: 0,
                row: 0,
                shape: CursorShape::Block,
                visible: true,
                blinking: false,
            },
            alt_screen: true,
            history_len: 0,
            rows: (0..).zip(rows).collect(),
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
        };
        let screen = Screen::from_full(&frame).unwrap();
        let theme = TerminalTheme::default();
        let mut grid = Grid::<u32>::default();
        grid.sync(&screen, 0, &theme, |_, _, _| 0);
        fill(mode, grid.rows(), usize::from(COLS))
    }

    #[test]
    fn mixed_or_default_edge_rows_keep_the_background_above_and_below() {
        let status = |c: usize| Some(if c < 2 { RED } else { BLUE });
        let prompt = |c: usize| (c == 0).then_some(RED);
        let rows = vec![row("tabs", status), row("", on(BLUE)), row("$", prompt)];
        let fill = padding(PaddingColor::Extend, rows.clone());
        assert!(fill.top.is_empty() && fill.bottom.is_empty());
        // The sides still take each row's edge cells, the terminal's
        // background where they have it.
        assert_eq!(
            fill.sides,
            [
                (Some(hsla(RED)), Some(hsla(BLUE))),
                (Some(hsla(BLUE)), Some(hsla(BLUE))),
                (Some(hsla(RED)), None),
            ]
        );
        // `extend-always` stretches them column by column regardless.
        let always = padding(PaddingColor::ExtendAlways, rows);
        let cols = |spans: &[Span]| spans.iter().map(|s| (s.col, s.cols)).collect::<Vec<_>>();
        assert_eq!(cols(&always.top), [(0, 2), (2, 2)]);
        assert_eq!(cols(&always.bottom), [(0, 1)]);
    }
}
