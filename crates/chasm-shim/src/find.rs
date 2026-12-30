//! Answers `Find`: matches of a query in the lines `GetRows` serves, the
//! primary screen's scrollback and (unless the alternate screen is
//! active) its viewport.
//!
//! A match may span soft-wrapped rows but never a line break. Skipping
//! spacer cells counts each wide character once. Blanks after a line's
//! last text are left out, so they don't match.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::Line;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::{Cell, Flags};
use chasm_shim_protocol::{FindMatch, FindQuery, Found, MAX_FIND_QUERY};
use regex::{Regex, RegexBuilder};
use std::collections::VecDeque;

use crate::vt::Core;

/// Most matches one answer carries; past it the oldest are left out.
pub const MAX_MATCHES: usize = 10_000;
/// Most memory a compiled query may take.
const MAX_REGEX_SIZE: usize = 1 << 20;

/// Empty queries cancel without waiting behind searches. Never retain
/// oversized strings in the worker queue.
pub(crate) fn immediate(query: &FindQuery, generation: impl FnOnce() -> u64) -> Option<Found> {
    let invalid = query.query.len() > MAX_FIND_QUERY;
    (invalid || query.query.is_empty()).then(|| Found {
        id: query.id,
        history_gen: generation(),
        error: invalid.then(|| format!("longer than {MAX_FIND_QUERY} bytes")),
        ..Found::default()
    })
}

fn compile(query: &FindQuery) -> Result<Regex, String> {
    let pattern = if query.regex {
        query.query.clone()
    } else {
        regex::escape(&query.query)
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(!query.case_sensitive)
        .size_limit(MAX_REGEX_SIZE)
        .build()
        .map_err(|e| match e {
            regex::Error::Syntax(s) => s.lines().last().unwrap_or("invalid").trim().to_owned(),
            other => other.to_string(),
        })
}

/// Copy history in short critical sections. The mutable viewport fits in
/// MAX_CELLS and is taken in one piece so edits can't splice its rows.
const BATCH_CELLS: usize = 16_384;

/// Cell extras are shared by Arc. Cloning the viewport and one batch
/// bounds the number retained without copying mark strings under lock.
#[derive(Default)]
pub(crate) struct Batch {
    rows: Vec<Cell>,
    viewport: Vec<Cell>,
    viewport_rev: u64,
    cols: usize,
    generation: u64,
    alt: bool,
    oldest: u64,
    first: u64,
    next: u64,
    top: u64,
    end: u64,
    metadata_only: bool,
}

impl Batch {
    fn copy_viewport(&mut self, core: &Core) {
        let grid = core.primary_grid();
        self.viewport_rev = core.rev();
        self.viewport.clear();
        for line in 0..grid.screen_lines() {
            self.viewport
                .extend_from_slice(&grid[Line(line as i32)][..]);
        }
    }

    /// Freeze the viewport before reading immutable history. An output
    /// burst can extend the last logical line beyond the original bottom.
    pub(crate) fn read(&mut self, core: &Core) -> bool {
        let grid = core.primary_grid();
        let alt = core.mode().contains(TermMode::ALT_SCREEN);
        self.oldest = core.history_start();
        let top = self.oldest + core.history_len();
        if self.cols == 0 {
            self.generation = core.history_gen();
            if self.metadata_only {
                return true;
            }
            self.cols = grid.columns();
            self.alt = alt;
            self.next = self.oldest;
            self.top = top;
            self.end = top;
            if !alt {
                self.end += grid.screen_lines() as u64;
                self.copy_viewport(core);
            }
        } else if self.generation != core.history_gen() || self.alt != alt {
            return false;
        }
        self.first = self.next.max(self.oldest);
        if self.first >= self.top {
            if self.next < self.end {
                // Pick up in-place edits once, without restarting history.
                // After a scroll the original bottom could split a wrap.
                if top == self.top && core.rev() != self.viewport_rev {
                    self.copy_viewport(core);
                }
                self.first = self.top;
                self.next = self.end;
                std::mem::swap(&mut self.rows, &mut self.viewport);
            }
            return true;
        }
        self.next = self.top.min(self.first + (BATCH_CELLS / self.cols) as u64);
        for abs in self.first..self.next {
            core.copy_primary_row(abs, &mut self.rows);
        }
        true
    }
}

/// Layout entries are cell widths (including zero for spacers), followed
/// by one MARK per additional scalar belonging to that cell.
const MARK: u8 = 3;

#[derive(Default)]
struct LogicalLine {
    text: String,
    /// Empty when every scalar advances one cell, regardless of UTF-8 length.
    layout: Vec<u8>,
    first: u64,
    cols: usize,
}

impl LogicalLine {
    fn clear(&mut self, first: u64) {
        self.first = first;
        self.text.clear();
        self.layout.clear();
    }

    fn append(&mut self, abs: u64, row: &[Cell]) {
        self.cols = row.len();
        self.text.reserve(row.len());
        let base = (abs - self.first) as usize * self.cols;
        for (col, cell) in row.iter().enumerate() {
            let width = if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                0
            } else if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            let marks = cell.zerowidth().unwrap_or_default();
            if !self.layout.is_empty() || width != 1 || !marks.is_empty() {
                if self.layout.is_empty() {
                    self.layout.resize(base + col, 1);
                }
                self.layout.push(width);
                if width != 0 {
                    self.layout.extend(std::iter::repeat_n(MARK, marks.len()));
                }
            }
            if width != 0 {
                self.text.push(cell.c);
                self.text.extend(marks);
            }
        }
    }

    fn positions(&self) -> impl Iterator<Item = (usize, (u64, u16, u16))> + '_ {
        let mut chars = self.text.chars();
        let mut layout = self.layout.iter().copied().peekable();
        (0usize..)
            .map_while(move |index| {
                let width = layout.next().unwrap_or(1);
                if width == 0 {
                    return Some(None);
                }
                chars.next()?;
                while layout.next_if_eq(&MARK).is_some() {
                    chars.next()?;
                }
                let end = self.text.len() - chars.as_str().len();
                let line = self.first + (index / self.cols) as u64;
                let col = (index % self.cols) as u16;
                Some(Some((end, (line, col, u16::from(width)))))
            })
            .flatten()
    }

    fn matches(
        &self,
        regex: &Regex,
        cancelled: &impl Fn() -> bool,
        out: &mut VecDeque<FindMatch>,
        last_dropped: &mut Option<u64>,
    ) -> bool {
        // Endpoints arrive in order. Matches within combining marks can
        // share a cell, so keep its position until we pass its last byte.
        let mut positions = self.positions().peekable();
        let mut at = |byte: usize| {
            while positions.next_if(|p| p.0 <= byte).is_some() {}
            positions.peek().expect("match within line").1
        };
        if cancelled() {
            return false;
        }
        for m in regex.find_iter(self.text.trim_end_matches(' ')) {
            if cancelled() {
                return false;
            }
            if m.is_empty() {
                continue;
            }
            let (start_line, start_col, _) = at(m.start());
            let (end_line, last_col, wide) = at(m.end() - 1);
            if out.len() == MAX_MATCHES {
                *last_dropped = out.pop_front().map(|m| m.start_line);
            }
            out.push_back(FindMatch {
                start_line,
                start_col,
                end_line,
                end_col: last_col + wide,
            });
        }
        !cancelled()
    }
}

/// Only `read` needs the live terminal. None means the request was
/// cancelled or the rows were renumbered while the worker was scanning.
pub(crate) fn find(
    query: &FindQuery,
    mut read: impl FnMut(&mut Batch) -> bool,
    cancelled: impl Fn() -> bool,
) -> Option<Found> {
    let mut found = Found {
        id: query.id,
        ..Found::default()
    };
    let mut batch = Batch::default();
    let regex = match compile(query) {
        Ok(regex) => regex,
        Err(e) => {
            batch.metadata_only = true;
            read(&mut batch);
            found.history_gen = batch.generation;
            found.error = Some(e);
            return Some(found);
        }
    };
    let mut line = LogicalLine::default();
    let mut out = VecDeque::<FindMatch>::new();
    let mut last_dropped = None;
    loop {
        let next = batch.next;
        if cancelled() || !read(&mut batch) {
            return None;
        }
        found.history_gen = batch.generation;
        if batch.rows.is_empty() {
            found.truncated = last_dropped.is_some_and(|abs| abs >= batch.oldest);
            found.matches = out
                .into_iter()
                .filter(|m| m.start_line >= batch.oldest)
                .collect();
            return Some(found);
        }
        if next == 0 || batch.first != next {
            line.clear(batch.first);
        }
        for (i, row) in batch.rows.chunks_exact(batch.cols).enumerate() {
            if cancelled() {
                return None;
            }
            let abs = batch.first + i as u64;
            line.append(abs, row);
            if abs + 1 == batch.end || !row.last().unwrap().flags.contains(Flags::WRAPLINE) {
                if !line.matches(&regex, &cancelled, &mut out, &mut last_dropped) {
                    return None;
                }
                line.clear(abs + 1);
            }
        }
        batch.rows.clear();
    }
}

#[cfg(test)]
mod tests {
    use chasm_shim_protocol::{Event, FindMatch, FindQuery, Found};

    use super::*;
    use crate::frames::get_rows;

    fn feed(core: &mut Core, bytes: &[u8]) {
        let mut out = Vec::new();
        core.feed(bytes, &mut out);
    }

    fn run(core: &Core, query: &str, regex: bool, case_sensitive: bool) -> Found {
        let query = FindQuery {
            id: 1,
            query: query.into(),
            regex,
            case_sensitive,
        };
        immediate(&query, || core.history_gen())
            .or_else(|| find(&query, |batch| batch.read(core), || false))
            .unwrap()
    }

    /// The text of line `abs`, as `GetRows` serves it.
    fn line_text(core: &Core, abs: u64) -> String {
        let Event::Rows { rows, .. } = get_rows(core, abs, 1) else {
            unreachable!()
        };
        rows[0].cells.iter().map(|c| c.text.as_str()).collect()
    }

    #[test]
    fn matches_run_across_wrapped_rows_but_not_line_breaks() {
        let mut core = Core::new(10, 5);
        // "abcdefghNEEDLE" wraps after 10 columns; the second copy is cut
        // by a line break.
        feed(&mut core, b"abcdefghNEEDLE\r\nxxxxxxxxNEE\r\nDLE\r\n");
        let found = run(&core, "needle", false, false);
        let start = core.history_start();
        let top = |m: &FindMatch| {
            (
                m.start_line - start,
                m.start_col,
                m.end_line - start,
                m.end_col,
            )
        };
        assert_eq!(
            found.matches.iter().map(top).collect::<Vec<_>>(),
            [(0, 8, 1, 4)]
        );
    }

    #[test]
    fn case_and_regex_are_asked_for() {
        let mut core = Core::new(40, 5);
        feed(&mut core, b"Foo foo f.o\r\n");
        assert_eq!(run(&core, "FOO", false, false).matches.len(), 2);
        assert_eq!(run(&core, "Foo", false, true).matches.len(), 1);
        // Literal text matches regex metacharacters as themselves.
        assert_eq!(run(&core, "f.o", false, false).matches.len(), 1);
        assert_eq!(run(&core, "f.o", true, false).matches.len(), 3);
        let bad = run(&core, "f(o", true, false);
        assert_eq!(bad.history_gen, core.history_gen());
        assert!(bad.matches.is_empty());
        assert!(bad.error.is_some());
        assert!(run(&core, "", false, false).matches.is_empty());
        // Blanks past the text don't match.
        assert!(run(&core, "o  ", false, false).matches.is_empty());
    }

    #[test]
    fn matches_can_share_a_cell_and_cross_wide_character_padding() {
        let mut core = Core::new(4, 3);
        // The wide character wraps, leaving padding in the last column.
        feed(&mut core, "abe\u{301}日x".as_bytes());
        let found = run(&core, "e|\u{301}日|x", true, true);
        let spans: Vec<_> = found
            .matches
            .iter()
            .map(|m| (m.start_line, m.start_col, m.end_line, m.end_col))
            .collect();
        assert_eq!(spans, [(0, 2, 0, 3), (0, 2, 1, 2), (1, 2, 1, 3)]);
    }

    #[test]
    fn the_alternate_screen_leaves_only_primary_history() {
        let mut core = Core::new(20, 3);
        feed(&mut core, b"old marker\r\n1\r\n2\r\n3\r\nlive marker");
        feed(&mut core, b"\x1b[?1049h\x1b[Halt marker");
        let found = run(&core, "marker", false, false);
        let [m] = found.matches[..] else {
            panic!("{:?}", found.matches)
        };
        assert!(line_text(&core, m.start_line).starts_with("old marker"));
    }

    #[test]
    fn in_place_edits_during_history_scan_update_viewport_matches() {
        let mut core = Core::with_history(64, 3, 600);
        feed(&mut core, "filler\r\n".repeat(498).as_bytes());
        // "nee" ends history and "old" starts the viewport.
        feed(
            &mut core,
            ("x".repeat(61) + "neeold\r\nneedle\r\nblank").as_bytes(),
        );
        let query = FindQuery {
            query: "needle".into(),
            ..FindQuery::default()
        };
        let before = run(&core, "needle", false, false);
        assert_eq!(before.matches[0].start_line, 500);
        let mut reads = 0;
        let found = find(
            &query,
            |batch| {
                reads += 1;
                if reads == 2 {
                    feed(&mut core, b"\x1b[Hdle\x1b[B\rabsent");
                }
                batch.read(&core)
            },
            || false,
        )
        .unwrap();
        assert_eq!(reads, 498usize.div_ceil(BATCH_CELLS / 64) + 2);
        assert_eq!(found.history_gen, before.history_gen);
        assert_eq!(
            found.matches,
            [FindMatch {
                start_line: 498,
                start_col: 61,
                end_line: 499,
                end_col: 3,
            }]
        );
    }

    #[test]
    fn output_cannot_create_an_artificial_end_of_line() {
        let mut core = Core::new(8, 2);
        feed(&mut core, b"old\r\nmid\r\nxx");
        let query = FindQuery {
            query: "needle$".into(),
            regex: true,
            ..FindQuery::default()
        };
        let mut reads = 0;
        let found = find(
            &query,
            |batch| {
                reads += 1;
                if reads == 2 {
                    feed(&mut core, b"needlesuffix");
                }
                batch.read(&core)
            },
            || false,
        )
        .unwrap();
        assert!(found.matches.is_empty(), "{found:?}");
    }

    #[test]
    fn a_megabyte_wrapped_ascii_line_needs_no_position_table() {
        let mut core = Core::new(154, 24);
        feed(&mut core, &vec![b'x'; 1 << 20]);
        assert!(run(&core, "missing", false, false).matches.is_empty());
        let found = run(&core, "x{3}$", true, true);
        let last = (1 << 20) - 1;
        assert_eq!(
            found.matches,
            [FindMatch {
                start_line: (last - 2) / 154,
                start_col: ((last - 2) % 154) as u16,
                end_line: last / 154,
                end_col: (last % 154 + 1) as u16,
            }]
        );
    }

    #[test]
    fn a_wrapped_match_crosses_a_batch_with_wide_padding_and_marks() {
        let mut core = Core::with_history(64, 3, 1000);
        let text = "x".repeat(BATCH_CELLS - 3) + "ae\u{301}日" + &"x".repeat(512);
        feed(&mut core, text.as_bytes());
        let found = run(&core, "e\\p{M}日", true, true);
        assert_eq!(
            found.matches,
            [FindMatch {
                start_line: 255,
                start_col: 62,
                end_line: 256,
                end_col: 2,
            }]
        );
    }

    #[test]
    fn scrolling_between_every_batch_preserves_the_end_and_drops_evictions() {
        let mut core = Core::with_history(64, 3, 600);
        feed(&mut core, "marker\r\n".repeat(602).as_bytes());
        let query = FindQuery {
            query: "marker".into(),
            ..FindQuery::default()
        };
        let mut reads = 0;
        let found = find(
            &query,
            |batch| {
                if reads > 0 {
                    feed(&mut core, b"marker\r\n");
                }
                reads += 1;
                assert!(reads <= 6);
                batch.read(&core)
            },
            || false,
        )
        .unwrap();
        assert!(reads >= 4);
        assert_eq!(
            found.matches.first().unwrap().start_line,
            core.history_start()
        );
        assert_eq!(found.matches.last().unwrap().start_line, 601);
    }

    #[test]
    fn resizing_and_switching_screens_cannot_mix_batches() {
        let mut core = Core::with_history(64, 3, 600);
        feed(&mut core, "marker\r\n".repeat(500).as_bytes());
        feed(&mut core, b"marker");
        let query = FindQuery {
            query: "marker".into(),
            ..FindQuery::default()
        };
        for size in [60, 61, 62, 63, 64] {
            let mut reads = 0;
            let found = find(
                &query,
                |batch| {
                    reads += 1;
                    if reads == 2 {
                        if size == 64 {
                            feed(&mut core, b"\x1b[?1049halt marker");
                        } else {
                            core.resize(size, 4, &mut Vec::new());
                        }
                    }
                    batch.read(&core)
                },
                || false,
            );
            assert!(found.is_none());
            assert_eq!(reads, 2);
        }
        let found = run(&core, "marker", false, false);
        assert_eq!(found.history_gen, core.history_gen());
        assert_eq!(found.matches.len(), core.history_len() as usize);
    }

    #[test]
    fn the_newest_matches_are_kept() {
        let mut core = Core::with_history(20, 5, 20_000);
        for _ in 0..(MAX_MATCHES + 5) {
            feed(&mut core, b"x\r\n");
        }
        let found = run(&core, "x", false, false);
        assert!(found.truncated);
        assert_eq!(found.matches.len(), MAX_MATCHES);
        let last = found.matches.last().unwrap();
        let first = found.matches.first().unwrap();
        assert_eq!(last.start_line - first.start_line, MAX_MATCHES as u64 - 1);
        assert!(line_text(&core, last.start_line).starts_with('x'));
    }
}
