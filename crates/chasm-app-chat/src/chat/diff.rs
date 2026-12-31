//! File edits as diffs (`.dl`): a line-number column, the sign, then the
//! line highlighted for its file's language, rows tinted by what they
//! added or removed and a "⋯" row between hunks.
//!
//! Where the hunks come from:
//!
//! - A result whose harness reports hunks with their positions (Claude's
//!   `structuredPatch`) shows them as reported, numbered.
//! - A Write without them shows its content as a new file, from line 1.
//! - An Edit without them (agy, or a Claude edit still running or failed)
//!   shows each replacement as a hunk with its unchanged first and last
//!   lines as context, unnumbered, since nothing says where in the file it
//!   is.
//!
//! An edit's rows are built once per item revision and highlighted once
//! through the fenced-code cache: one text per side, the old file's lines
//! (unchanged and removed) and the new file's (unchanged and added), so a
//! removed line never changes how an added one parses.
//!
//! Where removed lines are followed by added ones, the words that changed
//! have a stronger background ([`words`]). A block's are worked out when the
//! first of its rows is drawn, or when its rows are laid side by side.

use markup::diff_words as words;

use std::cell::OnceCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use chasm_markup_view::{Lookup, SyntaxColors, highlight_lookup};
use chasm_model::{ActionId, Harness, ItemBody, ItemId, ScopeId, ToolKind, ToolResult, TurnId};
use chasm_protocol::{ChangedFile, FilePatch, ItemRev, TimelineRow, WorktreeRef};
use chasm_ui::inline_text::{InlineText, Segment};
use chasm_ui::scheme;
use chasm_ui::selectable::Select;
use chasm_ui::tip::Beside as _;
use gpui::{
    AnyElement, App, Context, EntityId, MouseButton, MouseDownEvent, Rgba, SharedString, div,
    prelude::*,
};
use serde_json::Value;

use super::ChatView;
use super::model::{RowKey, edit_path};
use super::output::{CopyOf, Copying};
use super::rows::{Well, text_control};
use super::turn_changes::{LazyPatch, Shows};
use super::ui;
use crate::file_actions::{
    FileDiff, FileMenuRequested, FileTarget, TurnFileDiff, copy_path_button, file_button,
};
use crate::icons::Icon;
use crate::style;
use crate::style::Typed as _;
use chasm_ui::fade::Hover;

/// Rows of one edit shown; the rest are counted.
pub(super) const DIFF_ROWS: usize = 500;
/// Edits kept prepared before the least recently drawn is dropped.
const CAPACITY: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sign {
    Same,
    Added,
    Removed,
}

/// Part of an edit: its lines, and where it starts in the old and the new
/// file if known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub start: Option<(u32, u32)>,
    pub lines: Vec<(Sign, String)>,
}

/// The hunks of a call of `tool` with `input` and `result`.
pub(super) fn hunks(tool: ToolKind, input: &Value, result: Option<&ToolResult>) -> Vec<Hunk> {
    if let Some(result) = result
        && !result.patch.is_empty()
    {
        return patch_hunks(&result.patch);
    }
    let field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    match tool {
        ToolKind::Write => vec![Hunk {
            start: Some((1, 1)),
            lines: (field(input, "content").lines())
                .map(|l| (Sign::Added, l.to_owned()))
                .collect(),
        }],
        _ => {
            let edits = match input.get("edits").and_then(Value::as_array) {
                Some(edits) => edits.iter().collect(),
                None => vec![input],
            };
            (edits.into_iter())
                .map(|e| replacement(&field(e, "old_string"), &field(e, "new_string")))
                .filter(|h| !h.lines.is_empty())
                .collect()
        }
    }
}

/// The hunks of a unified diff whose hunks say where they are.
pub fn patch_hunks(patch: &[chasm_model::Hunk]) -> Vec<Hunk> {
    (patch.iter())
        .map(|hunk| Hunk {
            start: Some((hunk.old_start, hunk.new_start)),
            lines: (hunk.lines.iter())
                // `\ No newline at end of file` is no line.
                .filter(|line| !line.starts_with('\\'))
                .map(|line| {
                    let sign = match line.as_bytes().first() {
                        Some(b'+') => Sign::Added,
                        Some(b'-') => Sign::Removed,
                        _ => Sign::Same,
                    };
                    (sign, line.get(1..).unwrap_or("").to_owned())
                })
                .collect(),
        })
        .collect()
}

/// Lines of a replacement aligned line by line; past this many pairs of
/// changed lines, the old ones are shown removed and the new added.
const ALIGN_MAX: usize = 250_000;

/// `old` replaced by `new`, the lines both keep as context.
fn replacement(old: &str, new: &str) -> Hunk {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = (old[head..].iter().rev())
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let line = |sign, l: &&str| (sign, (*l).to_owned());
    let mut out: Vec<_> = new[..head].iter().map(|l| line(Sign::Same, l)).collect();
    let (a, b) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    if a.len() * b.len() <= ALIGN_MAX {
        // The longest run of lines both share, by its lengths from each end.
        let mut longest = vec![vec![0u32; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                longest[i][j] = match a[i] == b[j] {
                    true => longest[i + 1][j + 1] + 1,
                    false => longest[i + 1][j].max(longest[i][j + 1]),
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            if i < a.len() && j < b.len() && a[i] == b[j] {
                out.push(line(Sign::Same, &b[j]));
                (i, j) = (i + 1, j + 1);
            } else if j == b.len() || (i < a.len() && longest[i + 1][j] >= longest[i][j + 1]) {
                out.push(line(Sign::Removed, &a[i]));
                i += 1;
            } else {
                out.push(line(Sign::Added, &b[j]));
                j += 1;
            }
        }
    } else {
        out.extend(a.iter().map(|l| line(Sign::Removed, l)));
        out.extend(b.iter().map(|l| line(Sign::Added, l)));
    }
    out.extend(new[new.len() - tail..].iter().map(|l| line(Sign::Same, l)));
    Hunk {
        start: None,
        lines: out,
    }
}

/// One row of a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    /// Between hunks.
    Gap,
    /// Unchanged lines that can be shown.
    Hidden(Hidden),
    Line {
        sign: Sign,
        /// The new file's line, or the old file's for a removed line.
        number: Option<u32>,
        /// Which side's text the line is in: the new file's, or for a
        /// removed line the old file's.
        new: bool,
        range: Range<usize>,
        /// Its line in the old file and in the new, where it is in them and
        /// the hunk says where that is: a removed line has no new one, an
        /// added line no old one.
        at: (Option<u32>, Option<u32>),
        /// The hunk it is in, by its order in the edit.
        hunk: usize,
        /// The new file's line a click on it opens the file at, where the
        /// hunk says: its own, or for a removed line the one now where it
        /// was.
        line: Option<u32>,
    },
}

/// `count` unchanged lines not shown, from line `old` of the old file and
/// line `new` of the new one on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hidden {
    pub old: u32,
    pub new: u32,
    pub count: u32,
}

/// Removed rows and the added ones right after them.
struct Block {
    /// Its first row, the first added one and the one past its last.
    removed: usize,
    added: usize,
    end: usize,
    compared: OnceCell<Compared>,
}

/// What comparing a block's lines told.
struct Compared {
    /// Each row's changed words.
    words: Vec<Words>,
    beside: Vec<words::Beside>,
}

/// The changed parts of a row's text, in order.
pub(crate) type Words = Rc<[Range<usize>]>;

/// The blocks of `rows` that have both removed and added rows, in order.
fn blocks(rows: &[Row]) -> Vec<Block> {
    let run = |from: usize, of: Sign| {
        (rows[from..].iter())
            .take_while(|row| matches!(row, Row::Line { sign, .. } if *sign == of))
            .count()
    };
    let mut out = Vec::new();
    let mut at = 0;
    while at < rows.len() {
        let added = at + run(at, Sign::Removed);
        let end = added + run(added, Sign::Added);
        if at < added && added < end {
            out.push(Block {
                removed: at,
                added,
                end,
                compared: OnceCell::new(),
            });
        }
        at = end.max(at + 1);
    }
    out
}

/// An edit's rows, ready to draw, and their highlighting once known.
pub struct Prepared {
    lang: SharedString,
    /// The sides used to style the rows. Only removed rows draw from the old text.
    sides: [SharedString; 2],
    pub rows: Vec<Row>,
    blocks: Vec<Block>,
    pub added: usize,
    pub removed: usize,
    /// Rows past [`DIFF_ROWS`], not shown.
    pub hidden: usize,
    /// Where each hunk starts in the old file and the new, if known.
    starts: Vec<Option<(u32, u32)>>,
    /// The first row of each line of the old file and of the new, by its
    /// number, once one is asked for.
    numbered: std::cell::OnceCell<[HashMap<u32, usize>; 2]>,
    /// Each side's tokens as looked up last.
    tokens: [Option<markup::highlight::Tokens>; 2],
    /// Rows' code styled with `tokens`, by row and last-access tick; at most [`STYLED_ROWS`].
    styled: HashMap<usize, (Rc<[Segment]>, u64)>,
    /// Monotonic counter for LRU eviction of `styled`.
    styled_clock: u64,
    /// The theme colour revision `styled` was built under.
    styled_revision: Option<u64>,
    /// Sides whose highlighting is known, so `tokens` has it.
    ready: usize,
    /// `styled` holds rows as they were styled before more lines were
    /// shown, until all of the sides' highlighting is known.
    carried: bool,
    settled: bool,
}

/// The rows a [`Prepared`] keeps styled, so a long diff costs the rows
/// drawn, not all of them.
const STYLED_ROWS: usize = 1024;

impl Prepared {
    pub fn new(path: &str, hunks: &[Hunk]) -> Self {
        Self::capped(path, hunks, DIFF_ROWS)
    }

    /// `hunks` of the file at `path`, at most `cap` rows shown.
    pub fn capped(path: &str, hunks: &[Hunk], cap: usize) -> Self {
        Self::build(path, hunks, None, cap)
    }

    /// `hunks` of the file at `path`, all rows shown, with the unchanged
    /// lines `hidden` before each and after the last.
    pub fn with_hidden(path: &str, hunks: &[Hunk], hidden: &[Option<Hidden>]) -> Self {
        Self::build(path, hunks, Some(hidden), usize::MAX)
    }

    fn build(path: &str, hunks: &[Hunk], gaps: Option<&[Option<Hidden>]>, cap: usize) -> Self {
        let gap = |i: usize| (*gaps?.get(i)?).map(Row::Hidden);
        let mut sides = [String::new(), String::new()];
        let mut rows = Vec::new();
        let (mut added, mut removed, mut hidden) = (0, 0, 0);
        for (i, hunk) in hunks.iter().enumerate() {
            if gaps.is_some() {
                rows.extend(gap(i));
            } else if i > 0 {
                if rows.len() < cap {
                    rows.push(Row::Gap);
                } else {
                    hidden += 1;
                }
            }
            let (mut old, mut new) = hunk.start.unwrap_or_default();
            let known = hunk.start.is_some();
            for (sign, text) in &hunk.lines {
                let number = match sign {
                    Sign::Removed => old,
                    _ => new,
                };
                match sign {
                    Sign::Added => added += 1,
                    Sign::Removed => removed += 1,
                    Sign::Same => {}
                }
                if *sign != Sign::Added {
                    old += 1;
                }
                if *sign != Sign::Removed {
                    new += 1;
                }
                if rows.len() >= cap {
                    hidden += 1;
                    continue;
                }
                // An unchanged line is in both texts and draws from the new.
                let mut range = 0..0;
                for (side, text_side) in sides.iter_mut().enumerate() {
                    let wanted = match sign {
                        Sign::Same => true,
                        Sign::Added => side == 1,
                        Sign::Removed => side == 0,
                    };
                    if wanted {
                        range = text_side.len()..text_side.len() + text.len();
                        text_side.push_str(text);
                        text_side.push('\n');
                    }
                }
                let (was, is) = (
                    old - u32::from(*sign != Sign::Added),
                    new - u32::from(*sign != Sign::Removed),
                );
                rows.push(Row::Line {
                    sign: *sign,
                    number: known.then_some(number),
                    new: *sign != Sign::Removed,
                    range,
                    at: match (known, sign) {
                        (false, _) => (None, None),
                        (true, Sign::Added) => (None, Some(is)),
                        (true, Sign::Removed) => (Some(was), None),
                        (true, Sign::Same) => (Some(was), Some(is)),
                    },
                    hunk: i,
                    line: known.then_some(match sign {
                        Sign::Removed => new,
                        _ => is,
                    }),
                });
            }
        }
        rows.extend(gap(hunks.len()));
        let [old, new] = sides;
        let old = if removed > 0 {
            old.into()
        } else {
            SharedString::default()
        };
        Self {
            lang: lang(path).into(),
            sides: [old, new.into()],
            blocks: blocks(&rows),
            rows,
            added,
            removed,
            hidden,
            starts: hunks.iter().map(|h| h.start).collect(),
            numbered: Default::default(),
            tokens: [None, None],
            styled: HashMap::new(),
            styled_clock: 0,
            styled_revision: None,
            ready: 0,
            carried: false,
            settled: false,
        }
    }

    /// The row of line `number` of the `new` file, or of the old one.
    pub fn row_of(&self, new: bool, number: u32) -> Option<usize> {
        let numbered = self.numbered.get_or_init(|| {
            let mut all = [HashMap::new(), HashMap::new()];
            for (row, line) in self.rows.iter().enumerate() {
                if let Row::Line { at, .. } = line {
                    for (all, number) in all.iter_mut().zip([at.0, at.1]) {
                        number.map(|number| all.entry(number).or_insert(row));
                    }
                }
            }
            all
        });
        numbered[usize::from(new)].get(&number).copied()
    }

    /// Draws the rows of `old`, which went to `rows` here, as they were
    /// styled there until this one's highlighting is known.
    pub fn carry_styles(&mut self, old: &Prepared, rows: &[Option<usize>]) {
        self.styled = (old.styled.iter())
            .filter_map(|(row, (styled, used))| {
                Some(((*rows.get(*row)?)?, (styled.clone(), *used)))
            })
            .collect();
        self.styled_clock = old.styled_clock;
        self.styled_revision = old.styled_revision;
        self.carried = true;
    }

    /// Its rows as a unified diff of the file at `path`.
    pub fn unified(&self, path: &str) -> String {
        let mut hunks: Vec<Hunk> = (self.starts.iter())
            .map(|&start| Hunk {
                start,
                lines: Vec::new(),
            })
            .collect();
        for (i, row) in self.rows.iter().enumerate() {
            if let (Row::Line { sign, hunk, .. }, Some(text)) = (row, self.text(i))
                && let Some(hunk) = hunks.get_mut(*hunk)
            {
                hunk.lines.push((*sign, text.to_owned()));
            }
        }
        let mut out = format!("--- a/{path}\n+++ b/{path}\n");
        unified(&hunks, &mut out);
        out
    }

    /// The new file's line of its first change, where its hunk says.
    pub(crate) fn first_change(&self) -> Option<u32> {
        self.rows.iter().find_map(|row| match row {
            Row::Line { sign, line, .. } if *sign != Sign::Same => Some(*line),
            _ => None,
        })?
    }

    /// Row `row`'s text, without its sign.
    pub fn text(&self, row: usize) -> Option<&str> {
        let Some(Row::Line { new, range, .. }) = self.rows.get(row) else {
            return None;
        };
        self.sides[usize::from(*new)].get(range.clone())
    }

    /// The changed words of row `row`, where its line was replaced by one
    /// like it or replaced one.
    pub fn words(&self, row: usize) -> Option<Words> {
        let block = self.block(row)?;
        let words = self.compared(block).words.get(row - block.removed)?;
        (!words.is_empty()).then(|| words.clone())
    }

    /// The rows of the block that starts at `row` side by side, removed
    /// ones and added ones, either missing; `None` if none starts there.
    pub fn beside(
        &self,
        row: usize,
    ) -> Option<impl Iterator<Item = (Option<usize>, Option<usize>)>> {
        let block = self.block(row).filter(|b| b.removed == row)?;
        let (removed, added) = (block.removed, block.added);
        Some(
            (self.compared(block).beside.iter())
                .map(move |(old, new)| (old.map(|k| removed + k), new.map(|k| added + k))),
        )
    }

    /// The block row `row` is in.
    fn block(&self, row: usize) -> Option<&Block> {
        let ix = self.blocks.partition_point(|b| b.end <= row);
        self.blocks.get(ix).filter(|b| b.removed <= row)
    }

    fn compared<'a>(&'a self, block: &'a Block) -> &'a Compared {
        block.compared.get_or_init(|| {
            let lines = |rows: Range<usize>| -> Vec<&str> {
                rows.map(|row| self.text(row).unwrap_or("")).collect()
            };
            let (words, beside) = words::changed(
                &lines(block.removed..block.added),
                &lines(block.added..block.end),
            );
            Compared {
                words: words.into_iter().flatten().map(Rc::from).collect(),
                beside,
            }
        })
    }

    /// Releases the styled copies of the rows. Their text and syntax tokens
    /// stay available to draw them again.
    pub fn drop_styled_rows(&mut self) {
        self.styled = HashMap::new();
        self.styled_clock = 0;
        self.styled_revision = None;
    }

    /// Approximate heap bytes retained by this prepared diff.
    pub fn approx_bytes(&self) -> usize {
        let sides = self.sides[0].len() + self.sides[1].len();
        let rows = self.rows.len() * std::mem::size_of::<Row>();
        let blocks = self.blocks.len() * std::mem::size_of::<Block>()
            + self
                .blocks
                .iter()
                .filter_map(|b| b.compared.get())
                .map(|c| {
                    c.words
                        .iter()
                        .map(|w| w.len() * std::mem::size_of::<Range<usize>>())
                        .sum::<usize>()
                        + c.beside.len() * std::mem::size_of::<words::Beside>()
                })
                .sum::<usize>();
        let numbered = self.numbered.get().map_or(0, |maps| {
            (maps[0].len() + maps[1].len())
                * (std::mem::size_of::<u32>() + std::mem::size_of::<usize>())
        });
        let styled: usize = self
            .styled
            .values()
            .map(|(segs, _)| {
                segs.len() * std::mem::size_of::<Segment>()
                    + segs.iter().map(|s| s.text.len()).sum::<usize>()
            })
            .sum();
        sides + rows + blocks + numbered + styled
    }

    /// Ensures `styled` matches the current theme revision and syntax tokens.
    fn prepare_styling(&mut self, colors: Option<&SyntaxColors>, view: EntityId, cx: &mut App) {
        let rev = chasm_ui::theme::color_revision(cx);
        if self.styled_revision != Some(rev) {
            self.drop_styled_rows();
            self.styled_revision = Some(rev);
        }
        self.look_up(colors, view, cx);
    }

    /// Evicts the least-recently-used quarter of `styled` when at capacity,
    /// preserving recently drawn rows' `Rc` identities for `InlineText::keep_shape`.
    fn evict_styled(&mut self) {
        if self.styled.len() < STYLED_ROWS {
            return;
        }
        let mut used: Vec<u64> = self.styled.values().map(|(_, used)| *used).collect();
        let drop_ix = used.len() / 4;
        let (_, cutoff, _) = used.select_nth_unstable(drop_ix);
        let cutoff = *cutoff;
        self.styled.retain(|_, (_, used)| *used > cutoff);
    }

    fn styled_row(&mut self, row: usize, colors: Option<&SyntaxColors>) -> Rc<[Segment]> {
        if row >= self.rows.len() {
            return Rc::default();
        }
        self.styled_clock += 1;
        let clock = self.styled_clock;
        if let Some((styled, used)) = self.styled.get_mut(&row) {
            *used = clock;
            return styled.clone();
        }
        self.evict_styled();
        let styled: Rc<[Segment]> = self.style(row, colors).into();
        self.styled.insert(row, (styled.clone(), clock));
        styled
    }

    /// Row `row`'s code, highlighted in `colors` once the fenced-code cache
    /// has its tokens; until then plain, and `view` draws again when they're
    /// ready.
    pub fn segment(
        &mut self,
        row: usize,
        colors: Option<&SyntaxColors>,
        view: EntityId,
        cx: &mut App,
    ) -> Rc<[Segment]> {
        self.prepare_styling(colors, view, cx);
        self.styled_row(row, colors)
    }

    /// The code of the rows in `rows`, highlighted in `colors` once the
    /// fenced-code cache has its tokens; until then plain, and `view` draws
    /// again when they're ready.
    pub fn segments(
        &mut self,
        rows: Range<usize>,
        colors: Option<&SyntaxColors>,
        view: EntityId,
        cx: &mut App,
    ) -> Vec<Rc<[Segment]>> {
        self.prepare_styling(colors, view, cx);
        let rows = rows.start.min(self.rows.len())..rows.end.min(self.rows.len());
        rows.map(|i| self.styled_row(i, colors)).collect()
    }

    /// Takes the sides' tokens from the fenced-code cache, dropping rows
    /// styled without them, until both are known.
    fn look_up(&mut self, colors: Option<&SyntaxColors>, view: EntityId, cx: &mut App) {
        if self.settled {
            return;
        }
        let mut tokens = [None, None];
        let mut pending = false;
        let mut ready = 0;
        for (side, text) in self.sides.iter().enumerate() {
            if colors.is_none() || self.lang.is_empty() || text.is_empty() {
                continue;
            }
            match highlight_lookup(&self.lang, text, view, cx) {
                Lookup::Ready(t) => {
                    ready += 1;
                    tokens[side] = t;
                }
                Lookup::Pending => pending = true,
            }
        }
        // A side ready while the other is pending shows now: the other
        // may come back without tokens, which draws nothing again.
        if ready != self.ready && !(self.carried && pending) {
            self.tokens = tokens;
            self.styled.clear();
            self.ready = ready;
        }
        self.settled = !pending;
    }

    /// Row `row`'s code cut into its tokens, each in its color; a side
    /// without tokens is plain.
    fn style(&self, row: usize, colors: Option<&SyntaxColors>) -> Vec<Segment> {
        let Some(Row::Line { new, range, .. }) = self.rows.get(row) else {
            return Vec::new();
        };
        let side = usize::from(*new);
        let text = &self.sides[side];
        let piece = |r: Range<usize>| Segment {
            text: SharedString::from(text[r].to_owned()),
            ..Segment::default()
        };
        let mut out = Vec::new();
        let mut at = range.start;
        if let (Some(tokens), Some(colors)) = (&self.tokens[side], colors) {
            // A side's tokens come in its text's order.
            let first = tokens.partition_point(|(r, _)| r.end <= range.start);
            for (r, token) in tokens[first..]
                .iter()
                .take_while(|(r, _)| r.start < range.end)
            {
                let (start, end) = (r.start.max(range.start), r.end.min(range.end));
                if at < start {
                    out.push(piece(at..start));
                }
                let mut segment = piece(start..end);
                colors.style(&mut segment, *token);
                out.push(segment);
                at = end;
            }
        }
        if at < range.end {
            out.push(piece(at..range.end));
        }
        out
    }
}

/// The language a file is highlighted in: its extension, else its name
/// (`Dockerfile`, `Makefile`).
fn lang(path: &str) -> &str {
    let name = crate::paths::basename(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext,
        _ => name.trim_start_matches('.'),
    }
}

/// A tool's own patch and its file's cumulative patch can both be open.
type EditKey = (ItemId, ItemRev, Option<ItemRev>);

/// Prepared edits, by item and revision.
#[derive(Default)]
pub(super) struct DiffCache {
    entries: HashMap<EditKey, (Prepared, u64)>,
    /// Lazily loaded git turn patches prepared for rendering, by prompt and
    /// worktree-relative path.
    git_entries: HashMap<(ActionId, String), (Prepared, u64)>,
    /// Each edit's lines added and removed, kept past `entries`: a card
    /// counts all its turn's edits each time it draws. `None` for an edit
    /// with no rows to show.
    counts: HashMap<EditKey, Option<(usize, usize)>>,
    clock: u64,
    /// Edits prepared, for tests.
    pub prepares: usize,
}

/// A call drawn as a diff: the item and revision it is, and its tool,
/// input and result.
pub(super) struct Edit<'a> {
    pub id: &'a ItemId,
    pub rev: ItemRev,
    pub tool: ToolKind,
    pub input: &'a Value,
    pub result: Option<&'a ToolResult>,
    pub cumulative: Option<(ItemRev, &'a str)>,
}

impl Edit<'_> {
    fn key(&self) -> EditKey {
        (
            self.id.clone(),
            self.rev,
            self.cumulative.map(|(rev, _)| rev),
        )
    }
}

impl DiffCache {
    /// `edit` prepared, preparing it if it wasn't at this revision.
    pub fn get(&mut self, edit: &Edit) -> &mut Prepared {
        self.clock += 1;
        let clock = self.clock;
        let key = edit.key();
        if !self.entries.contains_key(&key) {
            self.prepares += 1;
            let path = edit.input.get("file_path").and_then(Value::as_str);
            let hunks = match edit.cumulative {
                Some((_, diff)) => patch_hunks(&chasm_model::hunks(diff)),
                None => hunks(edit.tool, edit.input, edit.result),
            };
            let prepared = Prepared::new(path.unwrap_or(""), &hunks);
            self.entries.insert(key.clone(), (prepared, clock));
            self.evict();
        }
        let entry = self.entries.get_mut(&key).expect("just inserted");
        entry.1 = clock;
        &mut entry.0
    }

    /// `edit`'s lines added and removed, or `None` if it has no rows.
    pub fn counts(&mut self, edit: &Edit) -> Option<(usize, usize)> {
        let key = edit.key();
        if let Some(counts) = self.counts.get(&key) {
            return *counts;
        }
        let prepared = self.get(edit);
        let counts = (!prepared.rows.is_empty()).then_some((prepared.added, prepared.removed));
        self.counts.insert(key, counts);
        counts
    }

    fn evict(&mut self) {
        if self.entries.len() > CAPACITY {
            let mut used: Vec<u64> = self.entries.values().map(|(_, used)| *used).collect();
            used.sort_unstable();
            let cutoff = used[used.len() / 4];
            self.entries.retain(|_, (_, used)| *used > cutoff);
        }
        if self.git_entries.len() > CAPACITY {
            let mut used: Vec<u64> = self.git_entries.values().map(|(_, used)| *used).collect();
            used.sort_unstable();
            let cutoff = used[used.len() / 4];
            self.git_entries.retain(|_, (_, used)| *used > cutoff);
        }
    }

    pub fn git_first_change(&self, prompt: ActionId, path: &str) -> Option<u32> {
        self.git_entries
            .get(&(prompt, path.to_owned()))
            .and_then(|(prepared, _)| prepared.first_change())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn git_rows(
        &mut self,
        prompt: ActionId,
        path: &str,
        hunks: &[chasm_model::Hunk],
        colors: Option<&SyntaxColors>,
        view: EntityId,
        select: Option<&Select>,
        open: Option<OpenLine>,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        self.clock += 1;
        let clock = self.clock;
        let key = (prompt, path.to_owned());
        if !self.git_entries.contains_key(&key) {
            let prepared = Prepared::new(path, &patch_hunks(hunks));
            self.git_entries.insert(key.clone(), (prepared, clock));
            self.evict();
        }
        let entry = self.git_entries.get_mut(&key).expect("just inserted");
        entry.1 = clock;
        let prepared = &mut entry.0;
        let segments = prepared.segments(0..prepared.rows.len(), colors, view, cx);
        let words: Vec<_> = (0..prepared.rows.len())
            .map(|row| prepared.words(row))
            .collect();
        let mut out: Vec<AnyElement> = (prepared.rows.iter().zip(segments).zip(words))
            .enumerate()
            .map(|(i, ((row, code), words))| {
                let select = matches!(row, Row::Line { .. }).then_some(select).flatten();
                let select = select.map(|select| Select {
                    key: (select.key.0, select.key.1 + i),
                    ..select.clone()
                });
                draw_row(row, code, words, select, open.clone())
            })
            .collect();
        if prepared.hidden > 0 {
            out.push(
                div()
                    .pl(style::space::S10)
                    .py(style::space::S4)
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(format!("{} more lines not shown", prepared.hidden))
                    .into_any_element(),
            );
        }
        out
    }

    /// `edit`'s rows, highlighted when known, with a note under them for
    /// rows not shown.
    /// Each row's code is a paragraph of `select`'s body, from its key on.
    /// How many rows [`Self::rows`] draws for `edit`.
    pub fn row_count(&mut self, edit: &Edit) -> usize {
        let prepared = self.get(edit);
        prepared.rows.len() + usize::from(prepared.hidden > 0)
    }

    pub fn rows(
        &mut self,
        edit: &Edit,
        colors: Option<&SyntaxColors>,
        view: EntityId,
        select: Option<&Select>,
        open: Option<OpenLine>,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        let prepared = self.get(edit);
        let segments = prepared.segments(0..prepared.rows.len(), colors, view, cx);
        let words: Vec<_> = (0..prepared.rows.len())
            .map(|row| prepared.words(row))
            .collect();
        let mut out: Vec<AnyElement> = (prepared.rows.iter().zip(segments).zip(words))
            .enumerate()
            .map(|(i, ((row, code), words))| {
                // A gap between hunks has no text to copy.
                let select = matches!(row, Row::Line { .. }).then_some(select).flatten();
                let select = select.map(|select| Select {
                    key: (select.key.0, select.key.1 + i),
                    ..select.clone()
                });
                draw_row(row, code, words, select, open.clone())
            })
            .collect();
        if prepared.hidden > 0 {
            out.push(
                div()
                    .pl(style::space::S10)
                    .py(style::space::S4)
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(format!("{} more lines not shown", prepared.hidden))
                    .into_any_element(),
            );
        }
        out
    }
}

/// Opens a diff's file at a line, or at its top for `None`, on a click
/// on a row of it.
pub(crate) type OpenLine = Rc<dyn Fn(Option<u32>, &mut gpui::Window, &mut App)>;

/// Shared or borrowed styled segments passed to [`draw_row`].
pub trait IntoSegments {
    fn into_segments(self) -> Rc<[Segment]>;
}

impl IntoSegments for Rc<[Segment]> {
    fn into_segments(self) -> Rc<[Segment]> {
        self
    }
}

impl IntoSegments for &Rc<[Segment]> {
    fn into_segments(self) -> Rc<[Segment]> {
        Rc::clone(self)
    }
}

impl IntoSegments for &[Segment] {
    fn into_segments(self) -> Rc<[Segment]> {
        Rc::from(self)
    }
}

/// One row: the number in 4ch, a space, the sign in 2ch, then the code,
/// which alone is selectable, `words` of it marked. With `open` and `select`, whose key names
/// it, a line opens its file at it on a click.
pub fn draw_row(
    row: &Row,
    code: impl IntoSegments,
    words: Option<Words>,
    select: Option<Select>,
    open: Option<OpenLine>,
) -> AnyElement {
    let (sign, number, line) = match row {
        Row::Gap | Row::Hidden(_) => (Sign::Same, None, None),
        Row::Line {
            sign, number, line, ..
        } => (*sign, *number, *line),
    };
    let opens = match (row, &select, open) {
        (Row::Line { .. }, Some(select), Some(open)) => Some((select.key, open)),
        _ => None,
    };
    let (bg, bar, gutter) = tint(sign);
    let mark = mark(sign);
    let over = hovered(sign);
    let number = match (row, number) {
        (Row::Gap | Row::Hidden(_), _) => format!("{:>4} ", "⋯"),
        (_, Some(n)) => format!("{n:>4} "),
        (_, None) => " ".repeat(5),
    };
    let sign = match sign {
        Sign::Added => "+ ",
        Sign::Removed => "− ",
        Sign::Same => "  ",
    };
    let tinted = |text: String| Segment {
        text: text.into(),
        color: Some(gutter.into()),
        ..Segment::default()
    };
    let gutter = InlineText::new(vec![tinted(number), tinted(sign.to_owned())]);
    let code = code.into_segments();
    let keep = !code.is_empty();
    let code = InlineText::new(code)
        .marked(words.unwrap_or_default(), mark.into())
        .selectable(select);
    let code = if keep { code.keep_shape() } else { code };
    let code = match opens {
        Some(_) => code.inherit_cursor(),
        None => code,
    };
    let row = div()
        .flex()
        .pl(style::space::S8)
        .pr(style::space::S12)
        .border_l_2()
        .border_color(bar)
        .bg(bg)
        .text_color(style::text2())
        .ty(style::ty::CAPTION.code())
        .whitespace_nowrap()
        .child(div().flex_none().child(gutter))
        .child(div().flex_none().child(code));
    match opens {
        Some(((body, n), open)) => row
            .id(gpui::ElementId::NamedInteger(
                format!("diff-line-{body}").into(),
                n as u64,
            ))
            .cursor_pointer()
            .hover(move |s| s.bg(over))
            .on_click(move |_, window, cx| open(line, window, cx))
            .into_any_element(),
        None => row.into_any_element(),
    }
}

/// A clickable row's background under the pointer, by its sign.
fn hovered(sign: Sign) -> Rgba {
    match sign {
        Sign::Added => style::alpha(style::run(), 0.22),
        Sign::Removed => style::alpha(style::fail(), 0.2),
        Sign::Same => style::hover(),
    }
}

/// A row's background, the bar at its left edge, and its gutter's text
/// colour, by its sign.
pub fn tint(sign: Sign) -> (Rgba, Rgba, Rgba) {
    match sign {
        Sign::Added => (
            style::alpha(style::run(), scheme::DIFF_ADDED_TINT),
            style::alpha(style::run(), 0.6),
            style::diff_added(),
        ),
        Sign::Removed => (
            style::alpha(style::fail(), scheme::DIFF_REMOVED_TINT),
            style::alpha(style::fail(), 0.6),
            style::diff_removed(),
        ),
        Sign::Same => (transparent(), transparent(), style::faint()),
    }
}

/// The background of a row's changed words, by its sign.
pub fn mark(sign: Sign) -> Rgba {
    match sign {
        Sign::Added => style::diff_added_mark(),
        Sign::Removed => style::diff_removed_mark(),
        Sign::Same => transparent(),
    }
}

/// An `@@` header for a hunk at `old` and `new` of `olds` and `news`
/// lines; an empty side starts on the line before it.
fn header((old, new): (u32, u32), olds: usize, news: usize, out: &mut String) {
    let at = |start: u32, n: usize| {
        if n == 0 {
            start.saturating_sub(1)
        } else {
            start
        }
    };
    out.push_str(&format!(
        "@@ -{},{olds} +{},{news} @@\n",
        at(old, olds),
        at(new, news)
    ));
}

/// `edit` as a unified diff of its file: the hunks its harness reported
/// as they were, `\ No newline` lines and all, else its hunks with a bare
/// `@@` for those without a position.
fn unified_edit(edit: &Edit, path: &str, harness: Harness, out: &mut String) {
    if let Some((_, diff)) = edit.cumulative {
        out.push_str(diff);
        if !diff.ends_with('\n') {
            out.push('\n');
        }
        return;
    }
    match (harness, edit.tool) {
        (Harness::Codex, ToolKind::Write) => {
            out.push_str(&format!("--- /dev/null\n+++ b/{path}\n"))
        }
        (Harness::Codex, _) if edit.input["kind"] == "delete" => {
            out.push_str(&format!("--- a/{path}\n+++ /dev/null\n"));
        }
        _ => out.push_str(&format!("--- a/{path}\n+++ b/{path}\n")),
    }
    match edit.result.filter(|r| !r.patch.is_empty()) {
        Some(result) => {
            for hunk in &result.patch {
                let count = |sign| {
                    hunk.lines
                        .iter()
                        .filter(|l| l.starts_with([' ', sign]))
                        .count()
                };
                header(
                    (hunk.old_start, hunk.new_start),
                    count('-'),
                    count('+'),
                    out,
                );
                for line in &hunk.lines {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        None => unified(&hunks(edit.tool, edit.input, edit.result), out),
    }
}

/// `hunks` as a unified diff's hunks, under an `@@` header each; one
/// without a position has a bare `@@`.
fn unified(hunks: &[Hunk], out: &mut String) {
    for hunk in hunks {
        let count = |sign: Sign| hunk.lines.iter().filter(|(s, _)| *s != sign).count();
        match hunk.start {
            Some(start) => header(start, count(Sign::Added), count(Sign::Removed), out),
            None => out.push_str("@@\n"),
        }
        for (sign, text) in &hunk.lines {
            out.push(match sign {
                Sign::Same => ' ',
                Sign::Added => '+',
                Sign::Removed => '-',
            });
            out.push_str(text);
            out.push('\n');
        }
    }
}

/// Files in first-edit order. A cumulative patch replaces all the calls
/// for its file in both the card and the diff copied from it.
fn by_file(rows: &[TimelineRow]) -> Vec<(&str, Vec<Edit<'_>>)> {
    let net = rows.iter().find_map(|row| match &row.item.body {
        ItemBody::TurnDiff { files } => Some((row.rev, files)),
        _ => None,
    });
    let mut files: Vec<(&str, Vec<Edit>)> = Vec::new();
    for row in rows {
        let ItemBody::ToolCall {
            tool,
            input,
            result,
            ..
        } = &row.item.body
        else {
            continue;
        };
        let path = edit_path(row);
        let cumulative = net.and_then(|(rev, patches)| Some((rev, patches.get(path)?.as_str())));
        let edit = Edit {
            id: &row.item.id,
            rev: row.rev,
            tool: *tool,
            input,
            result: result.as_ref(),
            cumulative,
        };
        match files.iter_mut().find(|(p, _)| *p == path) {
            Some(_) if cumulative.is_some() => continue,
            Some((_, e)) => e.push(edit),
            None => files.push((path, vec![edit])),
        }
    }
    files
}

/// Normalizes `.` and `..` segments in a path without touching the filesystem,
/// so `./src/a.rs` and `src/a.rs` resolve to the same key.
pub(super) fn normalize_path(path: &str) -> String {
    let abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !abs {
                    parts.push("..");
                }
            }
            p => parts.push(p),
        }
    }
    if abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

/// Resolves a tool-edit path to a normalized worktree-relative path if it
/// lies inside `worktree_root`; returns `None` for paths outside the worktree.
pub(super) fn worktree_rel(worktree_root: &str, cwd: &str, path: &str) -> Option<String> {
    let root = normalize_path(worktree_root);
    let abs = if path.starts_with('/') {
        normalize_path(path)
    } else {
        normalize_path(&format!("{}/{path}", cwd.trim_end_matches('/')))
    };
    abs.strip_prefix(&root)
        .and_then(|rest| rest.strip_prefix('/'))
        .map(str::to_owned)
}

/// Matches a normalized worktree-relative path against git's changed files,
/// checking both the current path and `old_path` (for renames).
pub(super) fn find_git_file<'a>(files: &'a [ChangedFile], rel: &str) -> Option<&'a ChangedFile> {
    files
        .iter()
        .find(|f| f.path == rel || f.old_path.as_deref() == Some(rel))
}

impl ChatView {
    /// The rows of `members` in the main transcript.
    fn member_rows(&self, members: &[ItemId], cx: &App) -> Vec<TimelineRow> {
        match self.view(self.hub.read(cx), &ScopeId::Main {}) {
            Some(view) => members
                .iter()
                .filter_map(|m| view.get(m))
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    /// `path` from the session's directory.
    fn relative<'p>(&self, path: &'p str) -> &'p str {
        let cwd = self.facts.as_ref().map(|f| f.cwd.trim_end_matches('/'));
        cwd.and_then(|cwd| path.strip_prefix(cwd)?.strip_prefix('/'))
            .unwrap_or(path)
    }

    /// The file an edit names at `path`, with `diff`, in the session's
    /// worktree.
    pub(super) fn file_target(
        &self,
        path: &str,
        diff: Option<FileDiff>,
        cx: &App,
    ) -> Option<FileTarget> {
        let cwd = &self.facts.as_ref()?.cwd;
        let (root, _) = self.files_root()?;
        let host = self.host_id(cx);
        Some(FileTarget::at_on(host, root.to_str()?, cwd, path, diff))
    }

    /// What a click on a row of a diff of the file an edit names at `path`
    /// does: opens the file at the row's line in the changes panel's
    /// viewer, or in the editor with [`EDIT_CLICK`](super::file_links::EDIT_CLICK).
    /// A click ending a drag only selects.
    pub(super) fn line_opener(&self, path: &str, cx: &Context<Self>) -> Option<OpenLine> {
        if path.is_empty() {
            return None;
        }
        let cwd = &self.facts.as_ref()?.cwd;
        let path = std::path::Path::new(cwd).join(path);
        let chat = cx.weak_entity();
        Some(Rc::new(move |line, window, cx| {
            let edit = window.modifiers().secondary(cx);
            let path = path.clone();
            chat.update(cx, |chat, cx| {
                if chat.dragged(cx) {
                    return;
                }
                let worktree = chat.worktree();
                match edit {
                    true => cx.emit(super::EditFile {
                        worktree,
                        path,
                        line,
                    }),
                    false => cx.emit(super::ViewFile {
                        worktree,
                        path,
                        line,
                    }),
                }
            })
            .ok();
        }))
    }

    /// The files listed by a turn's card, merging tool edits with the turn's
    /// frozen git snapshot in card order and deduplicating aliases/renames.
    fn card_entries<'a>(
        &self,
        rows: &'a [TimelineRow],
        git_card: Option<(ActionId, WorktreeRef, Vec<ChangedFile>)>,
    ) -> Vec<CardEntry<'a>> {
        let cwd = self.facts.as_ref().map(|f| f.cwd.as_str()).unwrap_or("");
        let mut entries: Vec<CardEntry<'_>> = Vec::new();
        let mut matched_git: HashMap<String, usize> = HashMap::new();
        for (path, edits) in by_file(rows) {
            let matched = git_card.as_ref().and_then(|(prompt, worktree, files)| {
                let rel = worktree_rel(&worktree.path, cwd, path)?;
                let gf = find_git_file(files, &rel)?;
                Some((*prompt, worktree.clone(), gf.clone()))
            });
            if let Some((_, _, ref gf)) = matched
                && let Some(&existing) = matched_git.get(&gf.path)
            {
                // Another raw tool path resolved to the same git file (e.g.
                // `./a.rs` and `/w/a.rs`, or old/new name across a rename).
                entries[existing].edits.extend(edits);
                continue;
            }
            if let Some((_, _, ref gf)) = matched {
                matched_git.insert(gf.path.clone(), entries.len());
            }
            let display_path = match &matched {
                Some((_, worktree, gf)) if gf.old_path.is_some() => {
                    format!("{}/{}", worktree.path.trim_end_matches('/'), gf.path)
                }
                _ => path.to_owned(),
            };
            entries.push(CardEntry {
                path: display_path,
                edits,
                git: matched,
            });
        }
        if let Some((prompt, worktree, files)) = git_card {
            let root = worktree.path.trim_end_matches('/');
            for gf in files {
                if matched_git.contains_key(&gf.path) {
                    continue;
                }
                let path = format!("{root}/{}", gf.path);
                entries.push(CardEntry {
                    path,
                    edits: Vec::new(),
                    git: Some((prompt, worktree.clone(), gf)),
                });
            }
        }
        entries
    }

    /// Starts copying the unified diff of every file in `turn`'s card,
    /// fetching any unloaded git file patches on demand.
    fn start_copy_diff(&mut self, turn: TurnId, members: &[ItemId], cx: &mut Context<Self>) {
        let rows = self.member_rows(members, cx);
        let git_card = self.turn_card_files(turn, cx);
        let entries = self.card_entries(&rows, git_card);
        let mut to_fetch = Vec::new();
        let mut loading = false;
        for entry in &entries {
            let Some((prompt, worktree, gf)) = &entry.git else {
                continue;
            };
            match self.file_patch_state(*prompt, &gf.path) {
                Some(LazyPatch::Ready(FilePatch::Hunks { .. })) => {}
                Some(LazyPatch::Ready(_)) => {
                    return self.copy_failed(CopyOf::Diff(turn), cx);
                }
                Some(LazyPatch::Loading) => {
                    loading = true;
                }
                None | Some(LazyPatch::Failed) => {
                    to_fetch.push((*prompt, worktree.clone(), gf.clone()));
                }
            }
        }
        for (prompt, worktree, gf) in to_fetch {
            self.fetch_file_patch(prompt, &worktree, &gf, cx);
            loading = true;
        }
        if loading {
            self.copy = Some((CopyOf::Diff(turn), Copying::LoadingDiff(members.to_vec())));
            self.copy_timer = None;
            cx.notify();
            return;
        }
        match self.assemble_diff(turn, members, cx) {
            DiffCopy::Ready(diff) => self.copied(CopyOf::Diff(turn), diff, cx),
            DiffCopy::Unavailable => self.copy_failed(CopyOf::Diff(turn), cx),
            DiffCopy::Pending => {}
        }
    }

    /// Finishes a card's "Copy diff" that was waiting on git file patches.
    pub(super) fn finish_diff_copy(&mut self, cx: &mut Context<Self>) {
        let Some((CopyOf::Diff(turn), Copying::LoadingDiff(members))) = &self.copy else {
            return;
        };
        let (turn, members) = (*turn, members.clone());
        match self.assemble_diff(turn, &members, cx) {
            DiffCopy::Pending => {}
            DiffCopy::Ready(diff) => self.copied(CopyOf::Diff(turn), diff, cx),
            DiffCopy::Unavailable => self.copy_failed(CopyOf::Diff(turn), cx),
        }
    }

    /// Assembles the unified diff of every file in `turn`'s card once all of
    /// its git patches have settled.
    fn assemble_diff(&self, turn: TurnId, members: &[ItemId], cx: &App) -> DiffCopy {
        let rows = self.member_rows(members, cx);
        let git_card = self.turn_card_files(turn, cx);
        let entries = self.card_entries(&rows, git_card);
        if entries.is_empty() {
            return DiffCopy::Unavailable;
        }
        let mut out = String::new();
        let mut pending = false;
        for entry in &entries {
            if let Some((prompt, _, gf)) = &entry.git {
                match self.file_patch_state(*prompt, &gf.path) {
                    Some(LazyPatch::Ready(FilePatch::Hunks { hunks, .. })) => {
                        unified_hunks(gf, hunks, &mut out);
                    }
                    Some(LazyPatch::Loading) | None => pending = true,
                    Some(LazyPatch::Ready(_)) | Some(LazyPatch::Failed) => {
                        return DiffCopy::Unavailable;
                    }
                }
            } else {
                let path = self.relative(&entry.path).trim_start_matches('/');
                for edit in &entry.edits {
                    unified_edit(edit, path, self.harness(), &mut out);
                }
            }
        }
        if pending {
            DiffCopy::Pending
        } else {
            DiffCopy::Ready(out)
        }
    }

    /// The diff offered by a file row's right-click "Copy diff" menu item:
    /// ready if already available, deferred to a `ChangedFile` fetch if not
    /// yet loaded, or `None` (disabled, matching the Changes panel) if already
    /// known to have no text diff.
    fn file_menu_diff(
        &self,
        turn: TurnId,
        members: &[ItemId],
        only: &str,
        cx: &App,
    ) -> Option<FileDiff> {
        let rows = self.member_rows(members, cx);
        let git_card = self.turn_card_files(turn, cx);
        let entries = self.card_entries(&rows, git_card);
        let entry = entries.into_iter().find(|e| e.path == only)?;
        if let Some((prompt, worktree, gf)) = entry.git {
            match self.file_patch_state(prompt, &gf.path) {
                Some(LazyPatch::Ready(FilePatch::Hunks { hunks, .. })) => {
                    let mut out = String::new();
                    unified_hunks(&gf, hunks, &mut out);
                    Some(FileDiff::Ready(out))
                }
                Some(LazyPatch::Ready(_)) => None,
                None | Some(LazyPatch::Loading | LazyPatch::Failed) => {
                    Some(FileDiff::Turn(Box::new(TurnFileDiff {
                        worktree,
                        session: self.session,
                        prompt,
                        path: gf.path,
                        old_path: gf.old_path,
                        status: gf.status,
                    })))
                }
            }
        } else {
            let mut out = String::new();
            let path = self.relative(&entry.path).trim_start_matches('/');
            for edit in &entry.edits {
                unified_edit(edit, path, self.harness(), &mut out);
            }
            (!out.is_empty()).then_some(FileDiff::Ready(out))
        }
    }

    /// The files a turn edited (`.cf`): how many and the lines changed,
    /// buttons showing them in the changes panel, if it can, and copying
    /// the diff, then a row per file that opens to its edits.
    pub(super) fn files_card(
        &mut self,
        key: &RowKey,
        turn: TurnId,
        members: &[ItemId],
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        struct CardFile<'a> {
            path: String,
            edits: Vec<Edit<'a>>,
            git: Option<(ActionId, WorktreeRef, ChangedFile)>,
            counts: (usize, usize),
        }

        let rows = self.member_rows(members, cx);
        let git_card = self.turn_card_files(turn, cx);
        // The files' diff rows are paragraphs of the row's selection.
        let mut next = 0;
        let card_files: Vec<CardFile<'_>> = self
            .card_entries(&rows, git_card)
            .into_iter()
            .map(|entry| {
                let counts = match &entry.git {
                    Some((_, _, gf)) => gf
                        .lines
                        .map(|(a, d)| (a as usize, d as usize))
                        .unwrap_or_default(),
                    None => entry.edits.iter().fold((0, 0), |(a, d), e| {
                        let (added, removed) = self.diffs.counts(e).unwrap_or_default();
                        (a + added, d + removed)
                    }),
                };
                CardFile {
                    path: entry.path,
                    edits: entry.edits,
                    git: entry.git,
                    counts,
                }
            })
            .collect();
        let total = (card_files.iter()).fold((0, 0), |(a, d), f| (a + f.counts.0, d + f.counts.1));
        let copied = members.to_vec();
        let n = card_files.len();
        let shows = self.turn_shown(turn, cx);
        let header = div()
            .flex()
            // Too narrow for both, the buttons go under the counts.
            .flex_wrap()
            .items_center()
            .pl(style::space::S10)
            .pr(style::space::S4)
            .bg(style::panel())
            .text_color(style::text2())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(style::height::H30)
                    .mr(style::space::S8)
                    .child(format!("{n} changed file{}", if n == 1 { "" } else { "s" }))
                    .child(ui::change_counts(total, style::space::S6, style::ty::LABEL)),
            )
            .child(
                div()
                    .flex_none()
                    .ml_auto()
                    .flex()
                    .items_center()
                    .h(style::height::H30)
                    .children(shows.clone().map(|shows| show_changes_button(shows, cx)))
                    .child(self.copy_control(
                        "copy-diff",
                        "Copy diff",
                        CopyOf::Diff(turn),
                        move |this, cx| {
                            this.start_copy_diff(turn, &copied, cx);
                        },
                        cx,
                    )),
            );
        let mut card = div()
            .flex()
            .flex_col()
            .border_1()
            .border_color(style::border())
            .rounded(style::radius::R8)
            .overflow_hidden()
            .ty(style::ty::LABEL)
            .child(header);
        for (i, file) in card_files.iter().enumerate() {
            let path = file.path.as_str();
            let edits = &file.edits;
            // A file whose edits changed no line has no diff to open.
            let opens = file.counts != (0, 0);
            let open = opens && self.model.is_file_open(turn, path);
            let which = file_well(path);
            let shown = self.relative(path);
            let (dir, name) = match shown.rfind('/') {
                Some(j) => shown.split_at(j + 1),
                None => ("", shown),
            };
            let toggle_path = path.to_string();
            let group: SharedString = format!("cf-{}-{turn:?}-{i}", cx.entity_id()).into();
            let of = CopyOf::Path(turn, path.to_string());
            let copied = self.copying(&of).is_some();
            let menu_path = path.to_string();
            let menu_members = members.to_vec();
            let menu_line = (edits.first())
                .and_then(|e| self.diffs.get(e).first_change())
                .or_else(|| {
                    let (prompt, _, gf) = file.git.as_ref()?;
                    self.diffs.git_first_change(*prompt, &gf.path)
                });
            let shown_file =
                (shows.clone()).and_then(|shows| Some((self.file_shown(&shows, path, cx)?, shows)));
            let menu_turn = (shown_file.as_ref()).map(|(_, shows)| (self.session, shows.prompt));
            let open_diff = shown_file.map(|(file, shows)| {
                file_button(
                    &format!("file-diff-{i}"),
                    &group,
                    Icon::Changes,
                    "Open diff",
                    style::faint(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    // Not a click on the row, which opens or closes it.
                    cx.stop_propagation();
                    this.open_turn_changes(shows.clone(), Some(file.clone()), cx);
                }))
                .children(crate::control::maybe_target(|| format!("file-diff-{i}")))
                .map(|button| Hover::revealed(button, &group))
            });
            let copy_path = path.to_string();
            let copy = copy_path_button(&format!("file-copy-{i}"), &group, copied).on_click(
                cx.listener(move |this, _, _, cx| {
                    // Not a click on the row, which opens or closes it.
                    cx.stop_propagation();
                    if let Some(file) = this.file_target(&copy_path, None, cx) {
                        this.copied(of.clone(), file.path, cx);
                    }
                }),
            );
            card = card.child(
                div()
                    .id(("file", i))
                    .debug_selector(move || format!("card-file-{i}"))
                    .group(group.clone())
                    .child(Hover::probe(group))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            let diff = this.file_menu_diff(turn, &menu_members, &menu_path, cx);
                            if let Some(mut file) = this.file_target(&menu_path, diff, cx) {
                                file.line = menu_line;
                                file.turn = menu_turn;
                                let at = event.position;
                                cx.emit(FileMenuRequested { file, at });
                            }
                        }),
                    )
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(style::height::H28)
                    .px(style::space::S10)
                    .border_t_1()
                    .border_color(style::border())
                    .when(opens, |row| {
                        row.cursor_pointer().hover(|s| s.bg(style::panel()))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !opens || this.dragged(cx) {
                            return;
                        }
                        // A file opened again starts at its top.
                        this.wells.remove(&(RowKey::Files(turn), which));
                        this.selection
                            .update(cx, |s, _| s.forget_body(ix * 2..ix * 2 + 2));
                        this.model.toggle_file(turn, &toggle_path);
                        this.invalidate(cx);
                    }))
                    // Without a chevron the name keeps its place.
                    .child(
                        div()
                            .flex_none()
                            .size(style::icon::I12)
                            .when(opens, |d| d.child(ui::chevron(open, style::icon::I12))),
                    )
                    .child(
                        div()
                            .flex_initial()
                            .min_w_0()
                            .truncate()
                            .ty(style::ty::CODE)
                            .text_color(style::text())
                            .child(name.to_owned()),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_color(style::muted())
                                    .child(dir.to_owned())
                                    .beside(style::ty::CAPTION.mono(), style::ty::CODE),
                            )
                            // Over the names, which need the room in a
                            // narrow chat.
                            .child(
                                div()
                                    .absolute()
                                    .right_0()
                                    .top_0()
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .children(open_diff.map(|b| b.bg(style::panel())))
                                    .child(copy.bg(style::panel())),
                            ),
                    )
                    .child(ui::change_counts(
                        file.counts,
                        style::space::S6,
                        style::ty::CODE,
                    )),
            );
            if open {
                let mut body = Vec::new();
                if let Some((prompt, worktree, gf)) = &file.git {
                    enum Outcome {
                        Hunks(Vec<chasm_model::Hunk>),
                        Note(&'static str),
                        Fallback(bool),
                    }
                    let outcome = match self.ensure_file_patch(*prompt, worktree, gf, cx) {
                        LazyPatch::Ready(FilePatch::Hunks { hunks, .. }) => {
                            Outcome::Hunks(hunks.clone())
                        }
                        LazyPatch::Ready(FilePatch::Binary {}) => Outcome::Note("Binary file"),
                        LazyPatch::Ready(FilePatch::TooLarge {}) => {
                            Outcome::Note("Diff too large to show")
                        }
                        LazyPatch::Ready(FilePatch::Unchanged {}) => {
                            Outcome::Note("No content changes")
                        }
                        LazyPatch::Loading => Outcome::Fallback(true),
                        LazyPatch::Failed => Outcome::Fallback(false),
                    };
                    match outcome {
                        Outcome::Hunks(hunks) => {
                            let select = self.select_at(ix, next);
                            let view = cx.entity_id();
                            let colors = style::well_syntax_colors();
                            let opener = self.line_opener(path, cx);
                            let rows = self.diffs.git_rows(
                                *prompt,
                                &gf.path,
                                &hunks,
                                Some(&colors),
                                view,
                                Some(&select),
                                opener,
                                cx,
                            );
                            next += rows.len();
                            body.extend(rows);
                        }
                        Outcome::Note(msg) => {
                            body.push(diff_note(msg));
                        }
                        Outcome::Fallback(loading) => {
                            if !edits.is_empty() {
                                for edit in edits {
                                    let select = self.select_at(ix, next);
                                    let rows = self.diff_rows(edit, Some(&select), cx);
                                    next += rows.len();
                                    if !body.is_empty() && !rows.is_empty() {
                                        body.push(draw_row(
                                            &Row::Gap,
                                            Rc::<[Segment]>::default(),
                                            None,
                                            None,
                                            None,
                                        ));
                                    }
                                    body.extend(rows);
                                }
                            } else {
                                body.push(diff_note(if loading {
                                    "Loading diff…"
                                } else {
                                    "Diff unavailable"
                                }));
                            }
                        }
                    }
                } else {
                    for edit in edits {
                        let select = self.select_at(ix, next);
                        let rows = self.diff_rows(edit, Some(&select), cx);
                        next += rows.len();
                        if !body.is_empty() && !rows.is_empty() {
                            body.push(draw_row(
                                &Row::Gap,
                                Rc::<[Segment]>::default(),
                                None,
                                None,
                                None,
                            ));
                        }
                        body.extend(rows);
                    }
                }
                let well = well(body);
                card = card.child(self.capped(key, which, well, false, cx));
            }
        }
        card.into_any_element()
    }
}

struct CardEntry<'a> {
    path: String,
    edits: Vec<Edit<'a>>,
    git: Option<(ActionId, WorktreeRef, ChangedFile)>,
}

enum DiffCopy {
    Pending,
    Ready(String),
    Unavailable,
}

fn diff_note(text: &str) -> AnyElement {
    div()
        .px(style::space::S10)
        .py(style::space::S6)
        .ty(style::ty::CAPTION)
        .text_color(style::faint())
        .child(text.to_owned())
        .into_any_element()
}

fn unified_hunks(file: &ChangedFile, hunks: &[chasm_model::Hunk], out: &mut String) {
    unified_patch(
        file.status,
        &file.path,
        file.old_path.as_deref(),
        hunks,
        out,
    );
}

/// Formats git `hunks` for one file as a unified diff.
pub fn unified_patch(
    status: char,
    path: &str,
    old_path: Option<&str>,
    hunks: &[chasm_model::Hunk],
    out: &mut String,
) {
    match status {
        'A' => out.push_str(&format!("--- /dev/null\n+++ b/{path}\n")),
        'D' => out.push_str(&format!("--- a/{path}\n+++ /dev/null\n")),
        'R' | 'C' => {
            let old = old_path.unwrap_or(path);
            out.push_str(&format!("--- a/{old}\n+++ b/{path}\n"));
        }
        _ => out.push_str(&format!("--- a/{path}\n+++ b/{path}\n")),
    }
    for hunk in hunks {
        let count = |sign| {
            hunk.lines
                .iter()
                .filter(|l| l.starts_with([' ', sign]))
                .count()
        };
        header(
            (hunk.old_start, hunk.new_start),
            count('-'),
            count('+'),
            out,
        );
        for line in &hunk.lines {
            out.push_str(line);
            out.push('\n');
        }
    }
}

/// The button in a files card's header that shows the turn in the changes
/// panel.
fn show_changes_button(shows: Shows, cx: &Context<ChatView>) -> gpui::Stateful<gpui::Div> {
    const ID: &str = "show-changes";
    text_control(ID, Some(Icon::Changes), "Show changes", style::muted())
        .tooltip_beside(|_, cx| crate::tooltip::text("Show this turn in the Changes panel", cx))
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.open_turn_changes(shows.clone(), None, cx);
        }))
        .children(crate::control::maybe_target(|| ID))
}

/// A well of diff rows. The rows are as wide as the longest line and the
/// well scrolls sideways to it, so no line is clipped; every row's tint
/// spans that width.
pub fn well(rows: Vec<AnyElement>) -> gpui::Div {
    div()
        .border_t_1()
        .border_color(style::border())
        .bg(style::well())
        .flex()
        // As tall as its rows, not the well, which scrolls down them.
        .items_start()
        .child(
            div()
                .flex_none()
                .min_w_full()
                // Unpadded, so the rows' tints meet the card's edges.
                .flex()
                .flex_col()
                .children(rows),
        )
}

/// The well of a file's edits in its turn's card.
fn file_well(path: &str) -> Well {
    let mut h = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(path, &mut h);
    Well::File(std::hash::Hasher::finish(&h))
}

fn transparent() -> Rgba {
    style::alpha(style::run(), 0.)
}

#[cfg(test)]
mod tests {
    use chasm_model::{Hunk as Reported, ToolOutcome};
    use serde_json::json;

    use super::*;

    /// Every row's text, its changed words in brackets.
    fn worded(prepared: &mut Prepared) -> Vec<String> {
        (0..prepared.rows.len())
            .map(|row| {
                let words = prepared.words(row).unwrap_or_default();
                let mut text = prepared.text(row).unwrap_or("⋯").to_owned();
                for range in words.iter().rev() {
                    text.insert(range.end, ']');
                    text.insert(range.start, '[');
                }
                text
            })
            .collect()
    }

    #[test]
    fn only_the_changed_words_of_a_replaced_line_are_marked() {
        let edit = replacement(
            "let a = 1;\nlet wait = limit.unwrap_or(30);\nend",
            "let a = 1;\nlet wait = limit.unwrap_or(60);\nend",
        );
        let mut prepared = Prepared::new("a.rs", &[edit.clone(), edit]);
        let once = [
            "let a = 1;",
            "let wait = limit.unwrap_or([30]);",
            "let wait = limit.unwrap_or([60]);",
            "end",
        ];
        let both: Vec<_> = once.into_iter().chain(["⋯"]).chain(once).collect();
        // Whichever row is drawn first.
        assert!(prepared.words(7).is_some());
        assert_eq!(worded(&mut prepared), both);
    }

    fn numbered(prepared: &Prepared) -> Vec<String> {
        (prepared.rows.iter())
            .map(|row| match row {
                Row::Gap | Row::Hidden(_) => "⋯".to_owned(),
                Row::Line {
                    sign,
                    number,
                    new,
                    range,
                    ..
                } => {
                    let sign = match sign {
                        Sign::Added => '+',
                        Sign::Removed => '-',
                        Sign::Same => ' ',
                    };
                    let number = number.map_or("_".to_owned(), |n| n.to_string());
                    let text = &prepared.sides[usize::from(*new)][range.clone()];
                    format!("{number}{sign}{text}")
                }
            })
            .collect()
    }

    fn result(patch: Vec<Reported>) -> ToolResult {
        ToolResult {
            outcome: ToolOutcome::Success,
            preview: String::new(),
            full: None,
            patch,
            exit_code: None,
            images: Vec::new(),
        }
    }

    fn reported(old_start: u32, new_start: u32, lines: &[&str]) -> Reported {
        Reported {
            old_start,
            new_start,
            lines: lines.iter().map(|l| (*l).to_owned()).collect(),
        }
    }

    #[test]
    fn hunks_number_the_new_file_and_the_old_for_removed_lines() {
        let result = result(vec![
            reported(10, 10, &[" a", "-b", "-c", "+B", " d"]),
            reported(40, 39, &[" x", "+y", "\\ No newline at end of file"]),
        ]);
        let edit = hunks(ToolKind::Edit, &json!({}), Some(&result));
        let prepared = Prepared::new("src/a.rs", &edit);
        assert_eq!(
            numbered(&prepared),
            ["10 a", "11-b", "12-c", "11+B", "12 d", "⋯", "39 x", "40+y"]
        );
        assert_eq!((prepared.added, prepared.removed), (2, 2));
        assert_eq!(&*prepared.lang, "rs");
        // A file's menu opens it at its first change.
        assert_eq!(prepared.first_change(), Some(11));
    }

    #[test]
    fn an_edit_without_hunks_is_unnumbered_with_its_shared_lines_as_context() {
        let input = json!({"edits": [
            {"old_string": "fn a() {\n    1\n}", "new_string": "fn a() {\n    2\n}"},
            {"old_string": "x", "new_string": "y\nz"},
        ]});
        let prepared = Prepared::new("a.rs", &hunks(ToolKind::Edit, &input, None));
        assert_eq!(
            numbered(&prepared),
            [
                "_ fn a() {",
                "_-    1",
                "_+    2",
                "_ }",
                "⋯",
                "_-x",
                "_+y",
                "_+z"
            ]
        );
        // Nothing says where it is, so it opens at the file's top.
        assert_eq!(prepared.first_change(), None);
        let single = json!({"old_string": "a", "new_string": "b"});
        let prepared = Prepared::new("a.rs", &hunks(ToolKind::Edit, &single, None));
        assert_eq!(numbered(&prepared), ["_-a", "_+b"]);
        // A line kept between changed ones is context, once.
        let kept = json!({"old_string": "a\nkeep\nb", "new_string": "A\nkeep\nB"});
        let prepared = Prepared::new("a.rs", &hunks(ToolKind::Edit, &kept, None));
        assert_eq!(numbered(&prepared), ["_-a", "_+A", "_ keep", "_-b", "_+B"]);
        assert_eq!((prepared.added, prepared.removed), (2, 2));
    }

    #[test]
    fn card_counts_draws_and_copies_the_final_diff_once_per_file() {
        let row = |pos, body| TimelineRow {
            pos: chasm_protocol::TimelinePos(pos),
            rev: ItemRev { epoch: 1, n: 1 },
            item: chasm_model::Item {
                id: ItemId::user(&pos.to_string()),
                scope: ScopeId::Main {},
                parent: None,
                turn: None,
                status: chasm_model::ItemStatus::Complete,
                at_ms: 0,
                body,
            },
            text_total: None,
        };
        let edit = |pos, path, lines: &[&str]| {
            row(
                pos,
                ItemBody::ToolCall {
                    tool: ToolKind::Edit,
                    name: "Edit".into(),
                    input: json!({"file_path":path}),
                    result: Some(result(vec![reported(1, 1, lines)])),
                    ended_ms: None,
                    live_tail: None,
                },
            )
        };
        let first = "/other/AGENTS.md";
        let second = "/other/docs/guide.md";
        let a = "--- a//other/AGENTS.md\n+++ b//other/AGENTS.md\n@@ -1 +1,2 @@\n-old\n+one\n+two\n";
        let b = format!(
            "--- a//other/docs/guide.md\n+++ b//other/docs/guide.md\n@@ -20 +20,23 @@\n head\n+final\n{}",
            "+line\n".repeat(21)
        );
        let rows = [
            edit(1, first, &["-old", "+one", "+two"]),
            edit(2, second, &["+draft"]),
            edit(3, second, &["-draft", "+final"]),
            row(
                4,
                ItemBody::TurnDiff {
                    files: [(first.into(), a.into()), (second.into(), b.clone())].into(),
                },
            ),
        ];
        let mut cache = DiffCache::default();
        let fallback = by_file(&rows[..3]);
        assert_eq!(fallback[1].1.len(), 2);
        assert_eq!(cache.counts(&fallback[1].1[0]), Some((1, 0)));
        let files = by_file(&rows);
        assert_eq!(files.len(), 2);
        let mut out = String::new();
        for (path, edits) in &files {
            assert_eq!(edits.len(), 1);
            unified_edit(&edits[0], path, Harness::Codex, &mut out);
        }
        assert_eq!(out, format!("{a}{b}"));
        assert_eq!(cache.counts(&files[0].1[0]), Some((2, 1)));
        assert_eq!(cache.counts(&files[1].1[0]), Some((22, 0)));
        assert_eq!(numbered(cache.get(&files[1].1[0]))[1], "21+final");
        assert_eq!(numbered(cache.get(&fallback[1].1[0])), ["1+draft"]);
    }

    #[test]
    fn long_edits_show_their_first_rows_and_count_the_rest() {
        let content = "x\n".repeat(DIFF_ROWS + 7);
        let input = json!({"content": content});
        let prepared = Prepared::new("a.txt", &hunks(ToolKind::Write, &input, None));
        assert_eq!(prepared.rows.len(), DIFF_ROWS);
        assert_eq!((prepared.hidden, prepared.added), (7, DIFF_ROWS + 7));
    }

    #[test]
    fn copied_hunks_are_unified_diff_hunks() {
        let hunk = |start, lines: &[(Sign, &str)]| Hunk {
            start,
            lines: lines.iter().map(|(s, l)| (*s, (*l).to_owned())).collect(),
        };
        let mut out = String::new();
        unified(
            &[
                hunk(
                    Some((10, 10)),
                    &[(Sign::Same, "a"), (Sign::Removed, "b"), (Sign::Added, "c")],
                ),
                // A new file's hunk starts before its first line on the old side.
                hunk(Some((1, 1)), &[(Sign::Added, "x")]),
                hunk(None, &[(Sign::Removed, "y")]),
            ],
            &mut out,
        );
        assert_eq!(
            out,
            "@@ -10,2 +10,2 @@\n a\n-b\n+c\n@@ -0,0 +1,1 @@\n+x\n@@\n-y\n"
        );
    }

    #[test]
    fn prepared_rows_copy_as_the_patch_they_came_from() {
        let patch = [
            chasm_model::Hunk {
                old_start: 3,
                new_start: 3,
                lines: vec![" a".into(), "-b".into(), "+c".into(), "+d".into()],
            },
            chasm_model::Hunk {
                old_start: 20,
                new_start: 21,
                lines: vec!["-e".into()],
            },
        ];
        let prepared = Prepared::capped("x.rs", &patch_hunks(&patch), usize::MAX);
        assert_eq!(
            prepared.unified("src/x.rs"),
            "--- a/src/x.rs\n+++ b/src/x.rs\n\
             @@ -3,2 +3,3 @@\n a\n-b\n+c\n+d\n\
             @@ -20,1 +20,0 @@\n-e\n"
        );
    }

    #[gpui::test]
    fn styled_lru_eviction_keeps_visible_rows_past_1024(cx: &mut gpui::TestAppContext) {
        let lines: Vec<(Sign, String)> = (0..1500)
            .map(|i| (Sign::Added, format!("let value_{i} = {i};")))
            .collect();
        let hunk = Hunk {
            start: Some((1, 1)),
            lines,
        };
        let mut prepared = Prepared::capped("src/big.rs", &[hunk], usize::MAX);
        let view = cx.new(|_| ()).entity_id();

        cx.update(|cx| {
            chasm_ui::theme::init(cx);
            let mut prev_window: Vec<(usize, Rc<[Segment]>)> = Vec::new();
            let mut overlap_hits = 0usize;
            let mut overlap_total = 0usize;
            // Scroll a 60-row viewport down 10 rows per frame, crossing STYLED_ROWS (1024).
            for top in (0..=1400).step_by(10) {
                let mut curr_window = Vec::with_capacity(60);
                for row in top..top + 60 {
                    let seg = prepared.segment(row, None, view, cx);
                    if let Some((_, prev)) = prev_window.iter().find(|(r, _)| *r == row) {
                        overlap_total += 1;
                        if Rc::ptr_eq(prev, &seg) {
                            overlap_hits += 1;
                        }
                    }
                    curr_window.push((row, seg));
                }
                assert!(
                    prepared.styled.len() <= STYLED_ROWS,
                    "styled cache exceeded STYLED_ROWS: {}",
                    prepared.styled.len()
                );
                prev_window = curr_window;
            }
            // Every overlapping visible row across the entire scroll (including past 1024)
            // must preserve its Rc identity so InlineText::keep_shape() hits.
            assert_eq!(overlap_hits, overlap_total);
            assert!(overlap_total > 5000);

            // Theme change bumps color_revision and invalidates cached Rc identities.
            let before = prepared.segment(1400, None, view, cx);
            chasm_ui::theme::set_preview(Some(chasm_model::config::ThemeId::Nord), cx);
            let after = prepared.segment(1400, None, view, cx);
            assert!(!Rc::ptr_eq(&before, &after));
        });
    }

    #[gpui::test]
    fn draw_row_reuses_and_invalidates_on_theme_zoom_and_text(cx: &mut gpui::TestAppContext) {
        struct Host {
            prepared: Prepared,
            rem: gpui::Pixels,
        }
        impl gpui::Render for Host {
            fn render(
                &mut self,
                window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                window.set_rem_size(self.rem);
                let view = cx.entity_id();
                let segs: Vec<Rc<[Segment]>> = (0..self.prepared.rows.len())
                    .map(|i| self.prepared.segment(i, None, view, cx))
                    .collect();
                let rows: Vec<AnyElement> = self
                    .prepared
                    .rows
                    .iter()
                    .zip(segs)
                    .enumerate()
                    .map(|(i, (row, code))| draw_row(row, code, self.prepared.words(i), None, None))
                    .collect();
                div().id("host").flex().flex_col().children(rows)
            }
        }

        let make = |text: &str| {
            let hunk = Hunk {
                start: Some((1, 1)),
                lines: vec![
                    (Sign::Removed, format!("old {text}")),
                    (Sign::Added, format!("new {text}")),
                ],
            };
            Prepared::new("a.rs", &[hunk])
        };

        cx.update(chasm_ui::theme::init);
        let (view, mut cx) = cx.add_window_view(|_, _| Host {
            prepared: make("alpha"),
            rem: gpui::px(16.),
        });
        cx.run_until_parked_with_frame();
        let first_rc = view.update(&mut cx, |host, cx| {
            let id = cx.entity_id();
            host.prepared.segment(0, None, id, cx)
        });
        // Re-render without changes preserves Rc identity.
        view.update(&mut cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        let second_rc = view.update(&mut cx, |host, cx| {
            let id = cx.entity_id();
            host.prepared.segment(0, None, id, cx)
        });
        assert!(Rc::ptr_eq(&first_rc, &second_rc));

        // Zoom change (rem_size) renders cleanly with updated scale.
        view.update(&mut cx, |host, cx| {
            host.rem = gpui::px(24.);
            cx.notify();
        });
        cx.run_until_parked_with_frame();

        // Theme change invalidates cached Rc.
        cx.update(|_, cx| {
            chasm_ui::theme::set_preview(Some(chasm_model::config::ThemeId::Nord), cx);
        });
        cx.run_until_parked_with_frame();
        let theme_rc = view.update(&mut cx, |host, cx| {
            let id = cx.entity_id();
            host.prepared.segment(0, None, id, cx)
        });
        assert!(!Rc::ptr_eq(&first_rc, &theme_rc));

        // Text change replaces Prepared and invalidates cached Rc.
        view.update(&mut cx, |host, cx| {
            host.prepared = make("beta");
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        let text_rc = view.update(&mut cx, |host, cx| {
            let id = cx.entity_id();
            host.prepared.segment(0, None, id, cx)
        });
        assert!(!Rc::ptr_eq(&theme_rc, &text_rc));
    }
}
