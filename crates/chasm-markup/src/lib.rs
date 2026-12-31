//! Platform-neutral block tree for message bodies.
//!
//! GitHub-flavored markdown parses into a [`Document`]; renderers read the
//! tree without knowing the syntax it came from. The tree holds structure and
//! semantics only, no colors, sizes or fonts.

pub mod commands;
pub mod diff_words;
pub mod fences;
pub mod file_links;
pub mod github;
pub mod highlight;
mod html;
pub mod quote;
pub mod review;
pub mod terminal;

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Document {
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Block {
    Paragraph(Vec<Span>),
    Heading {
        /// 1 to 6.
        level: u8,
        spans: Vec<Span>,
    },
    List(List),
    Quote {
        blocks: Vec<Block>,
        /// The quote's markdown as written, its `>` markers removed and
        /// any quote inside one level less deep. Empty for a quote inside
        /// another quote, which copies as part of the outer one.
        source: String,
    },
    Alert {
        kind: AlertKind,
        blocks: Vec<Block>,
    },
    Code {
        /// First word of the fence info string, if any.
        lang: Option<String>,
        /// Display-only label from the fence metadata.
        filename: Option<String>,
        /// The code as displayed, excluding the fence's final newline.
        text: String,
        /// Blank lines hidden at the end of a prompt's code, retained for copying.
        trailing_blank_lines: String,
        /// Its closing fence is there: without one, the end of the code may
        /// be missing.
        closed: bool,
    },
    /// The lines a review comment suggests in place of those it is on; none
    /// to remove them.
    Suggestion(Vec<String>),
    Table(Table),
    Rule,
    /// Raw HTML shown as written; it is never interpreted.
    Html(String),
    /// A block set to the center, right or left, unlike those around it.
    /// Only files have these and the blocks below, which their HTML makes.
    Aligned {
        align: Alignment,
        block: Box<Block>,
    },
    /// A summary that shows and hides the blocks under it.
    Details {
        /// Whether they show at first.
        open: bool,
        summary: Vec<Span>,
        blocks: Vec<Block>,
    },
    Grid(Grid),
}

/// A table whose cells hold blocks, or that has no header.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Grid {
    /// The width each column asks for.
    pub widths: Vec<Option<Length>>,
    /// The cells of each row, whose spans add up to the columns.
    pub rows: Vec<Vec<GridCell>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GridCell {
    pub header: bool,
    pub align: Alignment,
    /// How many columns it is across.
    pub span: u16,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Length {
    Pixels(u32),
    /// Of the room there is, 1 to 100.
    Percent(u8),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct List {
    /// Number of the first item for ordered lists; `None` for bullet lists.
    pub start: Option<u64>,
    /// Tight lists have no blank lines between items.
    pub tight: bool,
    pub items: Vec<ListItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ListItem {
    /// `Some(checked)` for task list items.
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    pub fn label(self) -> &'static str {
        match self {
            AlertKind::Note => "Note",
            AlertKind::Tip => "Tip",
            AlertKind::Important => "Important",
            AlertKind::Warning => "Warning",
            AlertKind::Caution => "Caution",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Table {
    /// One entry per column.
    pub alignments: Vec<Alignment>,
    /// Header cells, one per column.
    pub header: Vec<Vec<Span>>,
    /// Body rows; every row has one cell per column.
    pub rows: Vec<Vec<Vec<Span>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Alignment {
    None,
    Left,
    Center,
    Right,
}

/// A run of text with uniform styling. Inline content is a flat sequence of
/// spans; nesting such as a bold word inside a link is expressed by each span
/// carrying all styles that apply to it. Line breaks are `\n` in `text`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Span {
    pub text: String,
    pub style: SpanStyle,
    pub link: Option<String>,
    /// Image source, independent of the link around its alt text.
    pub image: Option<String>,
    /// How the image shows, where the document says.
    pub picture: Option<Box<Picture>>,
}

/// What HTML says of an image beyond its source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Picture {
    pub width: Option<Length>,
    pub height: Option<Length>,
    /// The sources to show in its place on a dark and on a light page.
    pub dark: Option<String>,
    pub light: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SpanStyle {
    pub strong: bool,
    pub emph: bool,
    pub strike: bool,
    pub code: bool,
    /// A key to press.
    pub kbd: bool,
    pub sub: bool,
    pub sup: bool,
}

impl SpanStyle {
    /// Both styles at once.
    fn or(self, other: Self) -> Self {
        Self {
            strong: self.strong || other.strong,
            emph: self.emph || other.emph,
            strike: self.strike || other.strike,
            code: self.code || other.code,
            kbd: self.kbd || other.kbd,
            sub: self.sub || other.sub,
            sup: self.sup || other.sup,
        }
    }
}

/// Appends `text` to `out`, extending the last span when its style and link
/// match.
fn push_span(out: &mut Vec<Span>, text: &str, style: SpanStyle, link: Option<&str>) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.image.is_none()
        && last.style == style
        && last.link.as_deref() == link
    {
        last.text.push_str(text);
        return;
    }
    out.push(Span {
        text: text.to_owned(),
        style,
        link: link.map(str::to_owned),
        image: None,
        picture: None,
    });
}
