//! Quoting rendered markup back as Markdown.
//!
//! A renderer draws a block's text as selectable paragraphs, its
//! [`leaves`], whose text has no Markdown syntax left. [`markdown`] turns a
//! selection of them back into Markdown-ish text: paragraphs stay apart,
//! list items keep their markers and inline code its backticks.
//! [`blockquote`] makes that a quote and [`append`] adds it to a draft.

use std::ops::Range;

use crate::{Block, List, ListItem, Span};

/// A part of a document: a top-level block, one item of a top-level list,
/// or one row of a top-level table. A long document can be laid out a part
/// at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Block,
    Item(usize),
    /// Row `0` is the table's header; `1..=rows.len()` are its body rows.
    TableRow(usize),
}

/// The parts `block` is cut into: itself, each item of a list, or each row
/// of a multi-column table.
pub fn parts(block: &Block) -> Vec<Part> {
    match block {
        Block::List(list) if !list.items.is_empty() => {
            (0..list.items.len()).map(Part::Item).collect()
        }
        Block::Table(table) if table.alignments.len() >= 2 && !table.rows.is_empty() => {
            (0..=table.rows.len()).map(Part::TableRow).collect()
        }
        _ => vec![Part::Block],
    }
}

/// One paragraph of text as a renderer draws it: a paragraph, heading or
/// table cell as its spans read, code and HTML as their source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub text: String,
    /// The byte ranges of `text` that are inline code.
    pub code: Vec<Range<usize>>,
    /// The indent and marker of the list item it starts, such as `- ` or
    /// `  2. `.
    pub marker: Option<String>,
    /// What separates it from the leaf before it.
    pub sep: &'static str,
}

/// The text leaves of part `part` of `block`, in reading order.
pub fn leaves(block: &Block, part: Part) -> Vec<Leaf> {
    let mut walk = Walk::default();
    match (part, block) {
        (Part::Item(ix), Block::List(list)) => walk.item(list, ix),
        (Part::TableRow(ix), Block::Table(table)) => walk.table_row(table, ix),
        _ => walk.block(block),
    }
    walk.out
}

/// A [`Block::Details`] in a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fold {
    /// Its summary's text.
    pub summary: String,
    /// Whether it shows its blocks at first.
    pub open: bool,
    /// The [`leaves`] of what it hides, by their place in the block's.
    pub leaves: Range<usize>,
}

/// The details in `block`, in reading order, each before those in it.
pub fn folds(block: &Block) -> Vec<Fold> {
    fn any(blocks: &[Block]) -> bool {
        blocks.iter().any(has)
    }
    fn has(block: &Block) -> bool {
        match block {
            Block::Details { .. } => true,
            Block::Aligned { block, .. } => has(block),
            Block::Quote { blocks, .. } | Block::Alert { blocks, .. } => any(blocks),
            Block::List(list) => list.items.iter().any(|item| any(&item.blocks)),
            Block::Grid(grid) => grid.rows.iter().flatten().any(|cell| any(&cell.blocks)),
            _ => false,
        }
    }
    if !has(block) {
        return Vec::new();
    }
    let mut walk = Walk::default();
    walk.block(block);
    walk.folds
}

/// The Markdown of all the text in `blocks`.
pub(crate) fn text(blocks: &[Block]) -> String {
    let mut walk = Walk::default();
    blocks.iter().for_each(|block| walk.block(block));
    let whole: Vec<_> = (walk.out.iter())
        .map(|leaf| (leaf, 0..leaf.text.len()))
        .collect();
    markdown(&whole)
}

#[derive(Default)]
struct Walk {
    out: Vec<Leaf>,
    folds: Vec<Fold>,
    /// Whether each list the walk is in is tight, innermost last.
    tight: Vec<bool>,
    /// Where the content of each list item the walk is in starts,
    /// innermost last: its marker's width past the one around it.
    indent: Vec<String>,
    marker: Option<String>,
    sep: Option<&'static str>,
}

impl Walk {
    fn block(&mut self, block: &Block) {
        match block {
            Block::Paragraph(spans) | Block::Heading { spans, .. } => self.spans(spans),
            Block::Code { text, .. } | Block::Html(text) => self.push(text.clone(), Vec::new()),
            Block::Suggestion(lines) => {
                for line in lines {
                    self.push(line.clone(), Vec::new());
                }
            }
            Block::Quote { blocks, .. } | Block::Alert { blocks, .. } => {
                for block in blocks {
                    self.block(block);
                }
            }
            Block::List(list) => {
                for ix in 0..list.items.len() {
                    self.item(list, ix);
                }
            }
            Block::Table(table) => {
                let rows = std::iter::once(&table.header).chain(&table.rows);
                for (r, row) in rows.enumerate() {
                    for (c, cell) in row.iter().enumerate() {
                        self.sep = match (r, c) {
                            (0, 0) => self.sep.take(),
                            (_, 0) => Some("\n"),
                            _ => Some(" | "),
                        };
                        self.spans(cell);
                    }
                }
            }
            Block::Rule => {}
            Block::Aligned { block, .. } => self.block(block),
            Block::Details {
                open,
                summary,
                blocks,
            } => {
                self.spans(summary);
                let fold = self.folds.len();
                self.folds.push(Fold {
                    summary: self.out.last().map_or(String::new(), |l| l.text.clone()),
                    open: *open,
                    leaves: 0..0,
                });
                let start = self.out.len();
                for block in blocks {
                    self.block(block);
                }
                self.folds[fold].leaves = start..self.out.len();
            }
            Block::Grid(grid) => {
                for (r, row) in grid.rows.iter().enumerate() {
                    for (c, cell) in row.iter().enumerate() {
                        let mut sep = match (r, c) {
                            (0, 0) => self.sep.take(),
                            (_, 0) => Some("\n"),
                            _ => Some(" | "),
                        };
                        for block in &cell.blocks {
                            self.sep = sep.take().or(self.sep.take());
                            self.block(block);
                        }
                    }
                }
            }
        }
    }

    fn table_row(&mut self, table: &crate::Table, ix: usize) {
        let row = if ix == 0 {
            Some(&table.header)
        } else {
            table.rows.get(ix - 1)
        };
        let Some(row) = row else {
            return;
        };
        for (c, cell) in row.iter().enumerate() {
            self.sep = match (ix, c) {
                (0, 0) => self.sep.take(),
                (_, 0) => Some("\n"),
                _ => Some(" | "),
            };
            self.spans(cell);
        }
    }

    fn item(&mut self, list: &List, ix: usize) {
        let Some(item) = list.items.get(ix) else {
            return;
        };
        let indent = self.indent.last().cloned().unwrap_or_default();
        let (marker, width) = marker(list, item, ix);
        self.indent.push(indent.clone() + &" ".repeat(width));
        self.marker = Some(indent + &marker);
        self.sep = Some(match (ix, list.tight) {
            (0, _) => self.sep(),
            (_, true) => "\n",
            (_, false) => "\n\n",
        });
        self.tight.push(list.tight);
        for block in &item.blocks {
            self.block(block);
        }
        self.tight.pop();
        self.indent.pop();
        // An item with no text leaves nothing to mark.
        self.marker = None;
        self.sep = None;
    }

    fn spans(&mut self, spans: &[Span]) {
        let mut text = String::new();
        let mut code = Vec::new();
        for span in spans {
            if span.style.code {
                code.push(text.len()..text.len() + span.text.len());
            }
            text.push_str(&span.text);
        }
        self.push(text, code);
    }

    /// What separates a block from the one before it: a blank line, but
    /// inside a tight list, a line break.
    fn sep(&self) -> &'static str {
        match self.tight.last() {
            Some(true) => "\n",
            _ => "\n\n",
        }
    }

    fn push(&mut self, text: String, code: Vec<Range<usize>>) {
        let sep = self.sep.take().unwrap_or(self.sep());
        self.out.push(Leaf {
            text,
            code,
            marker: self.marker.take(),
            sep,
        });
    }
}

/// The Markdown of `pieces`, each a leaf and the byte range of its text
/// selected, in reading order. Each list item it reaches has its marker
/// and inline code its backticks, except in a selection inside one leaf.
/// Markers are indented from the first's, trailing spaces are dropped and
/// blank lines run to one.
pub fn markdown(pieces: &[(&Leaf, Range<usize>)]) -> String {
    let pieces: Vec<(&Leaf, Range<usize>)> = pieces
        .iter()
        .map(|(leaf, range)| {
            (
                *leaf,
                boundary(&leaf.text, range.start)..boundary(&leaf.text, range.end),
            )
        })
        .filter(|(_, range)| !range.is_empty())
        .collect();
    // One paragraph's text has no marker, and inside one code span no
    // backticks, as a selection inside one element of a page.
    let one = pieces.len() == 1;
    let base = (pieces.first())
        .and_then(|(leaf, _)| leaf.marker.as_ref())
        .map_or(0, |marker| marker.len() - marker.trim_start().len());
    let mut out = String::new();
    for (ix, (leaf, range)) in pieces.iter().enumerate() {
        if ix > 0 {
            out.push_str(leaf.sep);
        }
        if let Some(marker) = leaf.marker.as_ref().filter(|_| !one) {
            let indent = marker.len() - marker.trim_start().len();
            out.push_str(&marker[indent.min(base)..]);
        }
        let in_code = |code: &Range<usize>| code.start <= range.start && range.end <= code.end;
        if one && leaf.code.iter().any(in_code) {
            out.push_str(&leaf.text[range.clone()]);
            continue;
        }
        let mut at = range.start;
        for code in &leaf.code {
            let (start, end) = (code.start.max(range.start), code.end.min(range.end));
            if start >= end {
                continue;
            }
            out.push_str(&leaf.text[at..start]);
            out.push_str(&inline_code(&leaf.text[start..end]));
            at = end;
        }
        out.push_str(&leaf.text[at..range.end]);
    }
    tidy(&out)
}

/// The marker of `item`, number `ix` of `list`, and how far what is in the
/// item is indented.
pub(crate) fn marker(list: &List, item: &ListItem, ix: usize) -> (String, usize) {
    let marker = match (item.task, list.start) {
        (Some(true), _) => "- [x] ".to_owned(),
        (Some(false), _) => "- [ ] ".to_owned(),
        (None, Some(start)) => format!("{}. ", start + ix as u64),
        (None, None) => "- ".to_owned(),
    };
    // A task's content is nested under its `- `, not its checkbox.
    let width = if item.task.is_some() { 2 } else { marker.len() };
    (marker, width)
}

/// `text` as inline code, fenced by more backticks than it has in a row.
pub(crate) fn inline_code(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

fn tidy(text: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in text.replace('\r', "").lines() {
        let line = line.trim_end_matches([' ', '\t', '\u{a0}']);
        blank = if line.is_empty() { blank + 1 } else { 0 };
        if blank < 2 {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim().to_owned()
}

/// The byte offset `offset` in `text`, moved back to a char boundary.
fn boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// `text` as a Markdown blockquote: `> ` before each line, and a bare `>`
/// for a blank one.
pub fn blockquote(text: &str) -> String {
    text.lines()
        .map(|line| match line {
            "" => ">".to_owned(),
            line => format!("> {line}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The edit that adds `quote` to the end of `draft`: the range it
/// replaces, which is the draft's trailing whitespace, and the text put
/// there. The quote is a blank line after any text and is followed by a
/// blank line, for the answer to it.
pub fn append(draft: &str, quote: &str) -> (Range<usize>, String) {
    let kept = draft.trim_end().len();
    let before = if kept > 0 { "\n\n" } else { "" };
    (kept..draft.len(), format!("{before}{quote}\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::parse;

    /// The leaves of every part of `doc`'s blocks, in reading order.
    fn doc_leaves(doc: &str) -> Vec<Leaf> {
        let doc = parse(doc);
        (doc.blocks.iter())
            .flat_map(|b| parts(b).into_iter().map(move |p| leaves(b, p)))
            .flatten()
            .collect()
    }

    /// The quote of `doc` from offset `from` of leaf `first` to offset
    /// `to` of leaf `last`, where `None` is the leaf's end.
    fn quote(
        doc: &str,
        (first, from): (usize, usize),
        (last, to): (usize, Option<usize>),
    ) -> String {
        let leaves = doc_leaves(doc);
        let pieces: Vec<_> = (first..=last)
            .map(|ix| {
                let leaf = &leaves[ix];
                let start = if ix == first { from } else { 0 };
                let end = match (ix == last, to) {
                    (true, Some(to)) => to,
                    _ => leaf.text.len(),
                };
                (leaf, start..end)
            })
            .collect();
        markdown(&pieces)
    }

    #[test]
    fn paragraphs_stay_apart() {
        let doc = "First one.\n\nSecond one.\n\nThird.";
        assert_eq!(quote(doc, (0, 6), (1, None)), "one.\n\nSecond one.");
        assert_eq!(
            blockquote(&quote(doc, (0, 0), (2, None))),
            "> First one.\n>\n> Second one.\n>\n> Third."
        );
    }

    #[test]
    fn list_items_keep_their_markers() {
        let doc = "Steps:\n\n1. build it\n2. run `just check`\n   - nested\n3. ship\n\n- a\n- b";
        assert_eq!(
            quote(doc, (0, 0), (4, None)),
            "Steps:\n\n1. build it\n2. run `just check`\n   - nested\n3. ship"
        );
        // Part way into the first item, it still opens with its marker.
        assert_eq!(quote(doc, (1, 6), (2, Some(3))), "1. it\n2. run");
        assert_eq!(quote(doc, (5, 0), (6, None)), "- a\n- b");
        // A loose list keeps its items apart.
        assert_eq!(quote("- a\n\n- b", (0, 0), (1, None)), "- a\n\n- b");
        assert_eq!(quote("7. x\n8. y", (0, 0), (1, None)), "7. x\n8. y");
        assert_eq!(
            quote("- [x] done\n- [ ] not", (0, 0), (1, None)),
            "- [x] done\n- [ ] not"
        );
        assert_eq!(
            quote("1. [x] done\n2. y", (0, 0), (1, None)),
            "- [x] done\n2. y"
        );
        // Nested items keep their nesting from the first one quoted.
        let doc = "- a\n  - b\n    - c\n  - d";
        assert_eq!(quote(doc, (1, 0), (3, None)), "- b\n  - c\n- d");
        // An item with no text marks nothing after it.
        assert_eq!(
            quote("- \n\nafter\n\nmore", (0, 0), (1, None)),
            "after\n\nmore"
        );
    }

    #[test]
    fn inline_code_gets_its_backticks() {
        let doc = "Run `just check` then ``a`b``.\n\nNext.";
        assert_eq!(
            quote(doc, (0, 0), (1, None)),
            "Run `just check` then ``a`b``.\n\nNext."
        );
        // Part of a code span is code too.
        assert_eq!(quote(doc, (0, 4), (0, Some(14))), "just check");
        assert_eq!(quote(doc, (0, 0), (0, Some(8))), "Run `just`");
        assert_eq!(inline_code("`x"), "`` `x ``");
    }

    #[test]
    fn code_blocks_keep_their_lines() {
        let doc = "Try:\n\n```sh\ncargo test   \n\n\n\nmore\n```\n\nDone.";
        assert_eq!(
            quote(doc, (0, 0), (2, None)),
            "Try:\n\ncargo test\n\nmore\n\nDone."
        );
    }

    #[test]
    fn nothing_selected_quotes_nothing() {
        assert_eq!(quote("a\n\nb", (0, 1), (1, Some(0))), "");
        assert_eq!(quote("a\n\n```\n  \n```", (1, 0), (1, None)), "");
        // A cut in a character's middle falls back to its start.
        assert_eq!(quote("héllo", (0, 0), (0, Some(2))), "h");
    }

    #[test]
    fn leaves_follow_the_renderers_paragraphs() {
        let texts: Vec<String> =
            doc_leaves("# T\n\n> q\n\n- a\n  - b\n\n---\n\n| x |\n|---|\n| y |")
                .into_iter()
                .map(|l| l.text)
                .collect();
        assert_eq!(texts, ["T", "q", "a", "b", "x", "y"]);
    }

    #[test]
    fn quotes_append_to_the_draft_in_order() {
        let apply = |draft: &str, quote: &str| {
            let (range, text) = append(draft, quote);
            let mut out = draft.to_owned();
            out.replace_range(range, &text);
            out
        };
        let draft = apply("", "> one");
        assert_eq!(draft, "> one\n\n");
        let draft = apply(&(draft + "yes"), "> two");
        assert_eq!(draft, "> one\n\nyes\n\n> two\n\n");
        assert_eq!(
            apply(&draft, "> three"),
            "> one\n\nyes\n\n> two\n\n> three\n\n"
        );
        assert_eq!(apply("  \n", "> q"), "> q\n\n");
    }
}
