//! Renders a [`markup::Document`] as GPUI elements.
//!
//! Callers parse when the text changes and keep the document; they own
//! scrolling, padding and backgrounds around the body.

mod highlight;
pub mod table;

use std::cell::LazyCell;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::{Duration, Instant};

pub use highlight::{Lookup, lookup as highlight_lookup, stats as highlight_stats};
pub use table::{Room as TableRoom, Tables};
use table::{TableBlock, TableLook, TableRowBlock, table_grid, table_pieces};

use gpui::{
    AnyElement, App, ClipboardItem, Div, ElementId, Entity, FontFeatures, FontWeight, Global, Hsla,
    MouseButton, Pixels, Point, SharedString, Window, div, prelude::*, px, relative, rgba, svg,
};
pub use markup::highlight::Token;
use markup::quote::leaves;
pub use markup::quote::{Fold, Part, folds, parts};
use markup::{AlertKind, Alignment, Block, Document, Grid, Length, List, Picture, Span, Table};

use chasm_ui::assets::{
    ALERT_CAUTION_ICON, ALERT_IMPORTANT_ICON, ALERT_NOTE_ICON, ALERT_TIP_ICON, ALERT_WARNING_ICON,
    CHECK_ICON, CHEVRON_DOWN_ICON, CHEVRON_RIGHT_ICON,
};
use chasm_ui::fade::Hover;
use chasm_ui::inline_text::{Chip, Fade, InlineText, Link, Segment, Trailing, is_emoji};
use chasm_ui::selectable::{Select, TextRegistry, TextSelection};
use chasm_ui::tip::Beside as _;

/// Visual parameters of a markdown body.
pub struct MarkupStyle {
    /// Whether the page is dark, which picks among an image's sources.
    pub dark: bool,
    /// The page background behind the body.
    pub background: Hsla,
    pub font_family: SharedString,
    pub mono_family: SharedString,
    /// OpenType features of code blocks' mono text.
    pub mono_features: FontFeatures,
    /// OpenType features of the body text.
    pub text_features: FontFeatures,
    pub text_size: Pixels,
    /// Relative to `text_size`.
    pub line_height: f32,
    /// Heading font sizes for levels 1 to 6, relative to `text_size`.
    pub heading_scale: [f32; 6],
    /// Levels up to this one get a rule underneath.
    pub heading_rule_max_level: u8,
    pub heading_weight: FontWeight,
    /// Relative to the heading's size.
    pub heading_line_height: f32,
    /// Level 6 headings take `muted_color`.
    pub muted_h6: bool,
    /// `None` keeps the text color.
    pub heading_color: Option<Hsla>,
    pub block_gap: Pixels,
    pub heading_gap: Pixels,
    pub strong_weight: FontWeight,
    /// `None` keeps the surrounding color.
    pub strong_color: Option<Hsla>,
    /// Gap between items of a tight list.
    pub tight_item_gap: Pixels,
    /// Gap between a tight list item's text and a block in it that isn't
    /// running text, and between such a block and the next item.
    pub tight_block_gap: Pixels,
    /// Gap between two blocks of running text (paragraphs, headings and
    /// lists); other blocks are `block_gap` apart.
    pub text_gap: Pixels,
    /// Offset of an item's text from the list's left edge.
    pub list_indent: Pixels,
    pub bullet: Bullet,
    /// Bullets' and item numbers' color; `None` is the text color.
    pub marker_color: Option<Hsla>,
    /// Space between an ordered item's number and its text.
    pub ordered_marker_gap: Pixels,
    pub text_color: Hsla,
    pub muted_color: Hsla,
    pub link_color: Hsla,
    pub link_underline: bool,
    pub border_color: Hsla,
    pub heading_rule_color: Hsla,
    pub inline_code: InlineBox,
    /// Emoji size relative to the text.
    pub emoji_scale: f32,
    pub code_background: Hsla,
    pub code_text_size: Pixels,
    pub code_line_height: f32,
    pub code_padding: Pixels,
    /// The code's top, horizontal and bottom padding, in place of
    /// `code_padding` on every side.
    pub code_inset: Option<(Pixels, Pixels, Pixels)>,
    /// A strip above a fenced block naming its language and optional file.
    pub code_header: Option<CodeHeader>,
    /// Wrap and Copy controls in the header or, for a headerless block,
    /// revealed on hover in a reserved column at the right edge.
    pub code_copy: Option<CodeCopy>,
    /// A button beside those, in `code_copy`'s look, on each block of
    /// commands that [`markup::commands::to_run`] finds can run.
    pub code_run: Option<CodeRun>,
    /// A Copy button, in `code_copy`'s look, on each quote not inside
    /// another, that copies its markdown without the `>` markers. It sits
    /// at the quote's top right, in a column of its own, shown while the
    /// pointer is on the quote.
    pub quote_copy: bool,
    pub code_border: Option<Hsla>,
    /// Wrap long code lines instead of scrolling them sideways.
    pub code_wraps: bool,
    /// How a suggested change shows.
    pub suggestion: Suggestion,
    /// Colors of code in a language with a grammar; `None` leaves code
    /// uncolored.
    pub syntax: Option<SyntaxColors>,
    /// Stronger backgrounds behind changed words in a closed `diff` or
    /// `patch` block; `None` leaves diff lines uniformly colored.
    pub diff_marks: Option<DiffMarks>,
    pub radius: Pixels,
    pub quote_bar_width: Pixels,
    pub quote_bar_color: Hsla,
    pub quote_bar_radius: Pixels,
    pub quote_padding: Pixels,
    pub quote_text_color: Hsla,
    /// How ordered lists number their items at list depths 0, 1 and 2,
    /// repeating deeper down.
    pub numbering: [Numbering; 3],
    pub table_stripe: Hsla,
    /// Horizontal and vertical padding of a table cell.
    pub table_cell_padding: (Pixels, Pixels),
    /// Fits a table too wide for the body to the room its surface has,
    /// with the controls that widen it and show it as cards. `None`
    /// leaves every table a grid sharing the body's width.
    pub tables: Option<TableTools>,
    /// Space above and below a thematic break.
    pub rule_padding: Pixels,
    /// The scale [`MarkupStyle::zoomed`] applied, which alerts' padding
    /// and icons and task list checkboxes follow.
    pub zoom: f32,
    pub rule_height: Pixels,
    pub rule_color: Hsla,
    pub checkbox_checked: Hsla,
    pub checkbox_check: Hsla,
    pub checkbox_unchecked_background: Hsla,
    pub checkbox_unchecked_border: Hsla,
    pub alert_colors: AlertColors,
    /// Makes what cites a file or a commit a link to it: words of plain
    /// text, inline code and link targets (see [`markup::file_links`]).
    /// Called with the text and whether it is a word of plain text; `None`
    /// links none.
    pub file_links: Option<FileLinks>,
    /// Resolves web and mail links the app opens itself. `None`, for all
    /// or for one, leaves them to the system.
    pub web_link: Option<ExplicitLink>,
    /// Resolves explicit link destinations left over after web, mail and
    /// source-file links.
    pub explicit_link: Option<ExplicitLink>,
    /// The link a web or mail address becomes, if any, in place of one that
    /// opens it as it stands.
    pub url_link: Option<UrlLink>,
    /// A preview and fallback link for an image in a text leaf.
    pub image: Option<ImagePreview>,
    /// Sets images next to each other in their text side by side, where
    /// there is room, rather than one under another.
    pub image_rows: bool,
    /// Which details show what they hold. `None` shows it in all.
    pub disclosure: Option<Disclosure>,
    /// A card under its paragraph for what an explicit link or an image
    /// names, such as a local video, tried before [`Self::image`] and the
    /// other resolvers.
    pub link_card: Option<LinkCard>,
}

/// The link to the file `text` cites, if it cites one that exists.
pub type FileLinks = Rc<dyn Fn(&str, bool) -> Option<Link>>;
/// The link to a web or mail address, if it may be one.
pub type UrlLink = Rc<dyn Fn(&str) -> Option<Link>>;
/// Its arguments are the image's source, the body it is in and how the
/// document says it shows.
pub type ImagePreview =
    Rc<dyn Fn(&str, Option<usize>, Option<&Picture>) -> Option<(RenderPreview, Link)>>;
pub type ToggleDetails = Rc<dyn Fn(usize, usize, &mut Window, &mut App)>;
/// Which details of a surface show what they hold. Both are called with
/// the body the details are in and their place among its [`folds`].
#[derive(Clone)]
pub struct Disclosure {
    pub is_open: Rc<dyn Fn(usize, usize) -> bool>,
    pub toggle: ToggleDetails,
}

/// The card for a link or image to `target`, given its text and the
/// body it is in, and the link that opens `target` from its text and its
/// card.
pub type LinkCard = Rc<dyn Fn(&str, &str, Option<usize>) -> Option<(RenderPreview, Link)>>;
/// Returns the preview only when its pixels are available for this frame.
pub type RenderPreview = Box<dyn FnOnce(&mut Window, &mut App) -> Option<Preview>>;

/// An image drawn in place of its alt text.
pub struct Preview {
    pub element: Div,
    /// Shows the image larger. A click on an image that links only to its
    /// own source does this instead of following the link; one inside
    /// another link still goes where that link says.
    pub zoom: Option<Zoom>,
}

/// Opens an image at a size its detail can be read at.
pub type Zoom = Rc<dyn Fn(&mut Window, &mut App)>;

/// A fallback for explicit destinations in the context of the rendered document.
pub type ExplicitLink = Rc<dyn Fn(&str) -> Option<Link>>;

/// The look of a [`Block::Suggestion`]: the lines it would take out, then
/// those it would put in.
#[derive(Clone, Default)]
pub struct Suggestion {
    pub removed: Rc<[SharedString]>,
    pub removed_background: Hsla,
    pub added_background: Hsla,
}

/// The strip above a code block that names its language, with a rule
/// under it in `code_border`'s color.
#[derive(Clone)]
pub struct CodeHeader {
    pub height: Pixels,
    pub padding_x: Pixels,
    pub text_size: Pixels,
    pub color: Hsla,
}

/// How [`MarkupStyle::tables`] lays out a table that doesn't fit the body
/// with no cell wrapped. Its columns take widths that make it as short
/// as it can be at the body's width. Where the surface has more room
/// than the body, a button widens the table into it, and where cells
/// hold prose, another shows a card per row in place of the table, which
/// is also how a table starts out whose columns are too narrow to read
/// prose in. The buttons are square icon buttons at the table's top right corner,
/// shown while the pointer is on the table.
#[derive(Clone)]
pub struct TableTools {
    /// The surface's room and what the user chose for its tables. A body
    /// is known by its id, so bodies that keep their choices have ids of
    /// their own.
    pub tables: Tables,
    pub cards_icon: SharedString,
    pub table_icon: SharedString,
    pub widen_icon: SharedString,
    pub narrow_icon: SharedString,
    pub icon_size: Pixels,
    /// A button's side.
    pub height: Pixels,
    pub radius: Pixels,
    /// Until the pointer is on the button.
    pub color: Hsla,
    pub hover_color: Hsla,
    pub hover_background: Hsla,
}

/// Runs the commands it is given.
pub type RunCode = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// The "Run in terminal" button on commands.
#[derive(Clone)]
pub struct CodeRun {
    pub icon: SharedString,
    /// Runs the command it is given, as the user clicked for.
    pub run: RunCode,
}

/// The look of [`MarkupStyle::code_copy`]'s button: a square icon button
/// with a "Copy code" tooltip, then a check and "Copied" for
/// [`CodeCopy::copied_for`].
#[derive(Clone)]
pub struct CodeCopy {
    pub wrap_icon: SharedString,
    pub icon: SharedString,
    pub copied_icon: SharedString,
    pub icon_size: Pixels,
    /// The button's side.
    pub height: Pixels,
    pub radius: Pixels,
    /// The corner button's distance from the block's top and right edges.
    pub inset: Pixels,
    /// Until the pointer is on the button.
    pub color: Hsla,
    pub hover_color: Hsla,
    pub hover_background: Hsla,
    pub copied_color: Hsla,
    pub copied_for: Duration,
}

#[derive(Clone, Copy)]
pub enum Numbering {
    Decimal,
    /// a, b, … z, aa.
    Alpha,
    /// Lowercase roman numerals.
    Roman,
}

/// Bullets are a disc, a ring and a square by depth, like CSS list markers.
pub struct Bullet {
    pub size: Pixels,
    /// Offset of the bullet's left edge from the list's left edge.
    pub left: Pixels,
    /// Offset of the bullet's top edge from the top of the item's first
    /// line.
    pub top: Pixels,
    pub ring_width: Pixels,
}

/// Stronger backgrounds behind changed words in a `diff` or `patch` code block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiffMarks {
    pub removed: Hsla,
    pub added: Hsla,
}

impl DiffMarks {
    fn github(dark: bool) -> Self {
        let c = |light, dark_hex| rgba(if dark { dark_hex } else { light }).into();
        Self {
            removed: c(0xff818266, 0xf8514966),
            added: c(0xabf2bcff, 0x2ea04366),
        }
    }
}

/// Colors of highlighted code by [`Token`] class.
#[derive(Clone, Debug, PartialEq)]
pub struct SyntaxColors {
    /// By the class's number. `None` keeps the text's color.
    colors: [Option<Hsla>; Token::ALL.len() + 1],
    pub italic_comments: bool,
}

impl SyntaxColors {
    pub fn new(color: impl Fn(Token) -> Option<Hsla>) -> Self {
        let mut colors = [None; Token::ALL.len() + 1];
        for token in Token::ALL {
            colors[token as usize] = color(token);
        }
        Self {
            colors,
            italic_comments: false,
        }
    }

    /// Primer's `prettylights` syntax colors, as GitHub highlights code.
    fn github(dark: bool) -> Self {
        Self::new(|token| {
            let (light, dark_hex) = match token {
                Token::Comment => (0x59636eff, 0x9198a1ff),
                Token::Keyword
                | Token::Import
                | Token::Return
                | Token::Declaration
                | Token::FunctionKeyword
                | Token::Operator
                | Token::Escape => (0xcf222eff, 0xff7b72ff),
                Token::String | Token::Regexp => (0x0a3069ff, 0xa5d6ffff),
                Token::RegexpEscape | Token::Key => (0x116329ff, 0x7ee787ff),
                Token::Tag => (0x0550aeff, 0x7ee787ff),
                Token::Number
                | Token::Boolean
                | Token::Constant
                | Token::BuiltinType
                | Token::BuiltinVariable
                | Token::Attribute
                | Token::Heading => (0x0550aeff, 0x79c0ffff),
                Token::Type | Token::Variable => (0x953800ff, 0xffa657ff),
                Token::Function | Token::BuiltinFunction | Token::Macro | Token::Annotation => {
                    (0x6639baff, 0xd2a8ffff)
                }
                Token::ListMarker => (0x3b2300ff, 0xf2cc60ff),
                Token::Inserted => (0x116329ff, 0xaff5b4ff),
                Token::Deleted => (0x82071eff, 0xffdcd7ff),
                Token::Changed => (0x953800ff, 0xffdfb6ff),
                Token::DiffRange => (0x8250dfff, 0xd2a8ffff),
                Token::Invalid => (0x82071eff, 0xf85149ff),
                Token::Punctuation
                | Token::TagPunctuation
                | Token::Identifier
                | Token::Parameter
                | Token::Property
                | Token::Bold
                | Token::Italic => return None,
            };
            Some(rgba(if dark { dark_hex } else { light }).into())
        })
    }

    /// The color of `token`, or `None` for that of the text around it.
    pub fn color(&self, token: Token) -> Option<Hsla> {
        self.colors[token as usize]
    }

    /// `segment` drawn as `token`.
    pub fn style(&self, segment: &mut Segment, token: Token) {
        let bold = matches!(
            token,
            Token::RegexpEscape | Token::Heading | Token::Bold | Token::DiffRange
        );
        segment.color = self.color(token);
        segment.weight = bold.then_some(FontWeight::BOLD);
        segment.italic =
            token == Token::Italic || (token == Token::Comment && self.italic_comments);
    }
}

/// A run drawn in a box of its own, such as inline code.
pub struct InlineBox {
    /// Font size relative to the surrounding text.
    pub scale: f32,
    /// `None` keeps the surrounding color.
    pub color: Option<Hsla>,
    pub chip: Chip,
}

#[derive(Debug, PartialEq)]
pub struct AlertColors {
    pub note: Hsla,
    pub tip: Hsla,
    pub important: Hsla,
    pub warning: Hsla,
    pub caution: Hsla,
}

impl AlertColors {
    fn get(&self, kind: AlertKind) -> Hsla {
        match kind {
            AlertKind::Note => self.note,
            AlertKind::Tip => self.tip,
            AlertKind::Important => self.important,
            AlertKind::Warning => self.warning,
            AlertKind::Caution => self.caution,
        }
    }
}

impl InlineBox {
    fn zoomed(self, zoom: f32) -> Self {
        Self {
            chip: self.chip.zoomed(zoom),
            ..self
        }
    }
}

impl MarkupStyle {
    /// The space above `block` after `prev` among siblings `gap` apart: none
    /// at the start, wider above headings, and closer between text blocks.
    pub fn gap_before(&self, block: &Block, prev: Option<&Block>, gap: Pixels) -> Pixels {
        let (block, prev) = (unaligned(block), prev.map(unaligned));
        match block {
            _ if prev.is_none() => px(0.),
            Block::Heading { .. } => self.heading_gap,
            _ if prev.is_some_and(is_text) && is_text(block) => self.text_gap.min(gap),
            _ => gap,
        }
    }

    /// [`Self::gap_before`] among the blocks of a tight list's item.
    fn tight_gap_before(&self, block: &Block, prev: Option<&Block>) -> Pixels {
        match (unaligned(block), prev) {
            (_, None) => px(0.),
            (Block::Heading { .. }, _) => self.heading_gap,
            (block, Some(prev)) if is_text(block) && !ends_in_box(prev) => self.tight_item_gap,
            _ => self.tight_block_gap,
        }
    }

    /// The style with its text and the space between and around blocks
    /// scaled by `zoom`. Rules, borders and corners keep their size.
    pub fn zoomed(self, zoom: f32) -> Self {
        let (pad_x, pad_y) = self.table_cell_padding;
        Self {
            text_size: self.text_size * zoom,
            block_gap: self.block_gap * zoom,
            heading_gap: self.heading_gap * zoom,
            tight_item_gap: self.tight_item_gap * zoom,
            tight_block_gap: self.tight_block_gap * zoom,
            text_gap: self.text_gap * zoom,
            list_indent: self.list_indent * zoom,
            bullet: Bullet {
                size: self.bullet.size * zoom,
                left: self.bullet.left * zoom,
                top: self.bullet.top * zoom,
                ring_width: self.bullet.ring_width,
            },
            ordered_marker_gap: self.ordered_marker_gap * zoom,
            inline_code: self.inline_code.zoomed(zoom),
            code_text_size: self.code_text_size * zoom,
            code_padding: self.code_padding * zoom,
            code_inset: self
                .code_inset
                .map(|(top, x, bottom)| (top * zoom, x * zoom, bottom * zoom)),
            code_header: self.code_header.map(|h| CodeHeader {
                height: h.height * zoom,
                padding_x: h.padding_x * zoom,
                text_size: h.text_size * zoom,
                color: h.color,
            }),
            code_run: self.code_run,
            code_copy: self.code_copy.map(|c| CodeCopy {
                icon_size: c.icon_size * zoom,
                height: c.height * zoom,
                inset: c.inset * zoom,
                ..c
            }),
            tables: self.tables.map(|t| TableTools {
                icon_size: t.icon_size * zoom,
                height: t.height * zoom,
                ..t
            }),
            quote_padding: self.quote_padding * zoom,
            table_cell_padding: (pad_x * zoom, pad_y * zoom),
            rule_padding: self.rule_padding * zoom,
            zoom: self.zoom * zoom,
            ..self
        }
    }

    /// GitHub's markdown body in Primer's light or dark colors.
    pub fn github(dark: bool) -> Self {
        let c = |light: u32, dark_hex: u32| -> Hsla {
            rgba(if dark { dark_hex } else { light }).into()
        };
        Self {
            dark,
            background: c(0xffffffff, 0x0d1117ff),
            font_family: chasm_ui::tokens::font::ui_font(),
            mono_family: chasm_ui::tokens::font::code_mono(),
            mono_features: FontFeatures::default(),
            text_features: FontFeatures::default(),
            text_size: px(14.),
            line_height: 1.5,
            heading_scale: [2., 1.5, 1.25, 1., 0.875, 0.85],
            heading_rule_max_level: 2,
            heading_weight: FontWeight::SEMIBOLD,
            heading_line_height: 1.25,
            muted_h6: true,
            heading_color: None,
            block_gap: px(16.),
            heading_gap: px(24.),
            strong_weight: FontWeight::SEMIBOLD,
            strong_color: None,
            tight_item_gap: px(3.5),
            tight_block_gap: px(10.),
            text_gap: px(16.),
            list_indent: px(28.),
            bullet: Bullet {
                size: px(5.),
                left: px(14.),
                top: px(9.),
                ring_width: px(1.),
            },
            marker_color: None,
            ordered_marker_gap: px(6.),
            text_color: c(0x1f2328ff, 0xe6edf3ff),
            muted_color: c(0x59636eff, 0x9198a1ff),
            link_color: c(0x0969daff, 0x4493f8ff),
            link_underline: false,
            border_color: c(0xd1d9e0ff, 0x3d444dff),
            heading_rule_color: c(0xd1d9e0b3, 0x3d444db3),
            // `code` is 85% with .2em .4em padding in its own size.
            inline_code: InlineBox {
                scale: 0.85,
                color: None,
                chip: Chip {
                    background: c(0x818b981f, 0x656c7633),
                    border: None,
                    radius: px(6.),
                    pad_x: px(14. * 0.85 * 0.4),
                    pad_top: px(14. * 0.85 * 0.2),
                    pad_bottom: px(14. * 0.85 * 0.2),
                    icon: None,
                    joins_next: false,
                },
            },
            emoji_scale: 1.,
            code_background: c(0xf6f8faff, 0x151b23ff),
            code_text_size: px(11.9),
            code_line_height: 1.45,
            code_padding: px(16.),
            code_inset: None,
            code_header: None,
            code_copy: None,
            code_run: None,
            quote_copy: false,
            code_border: None,
            code_wraps: false,
            suggestion: Suggestion::default(),
            syntax: Some(SyntaxColors::github(dark)),
            diff_marks: Some(DiffMarks::github(dark)),
            radius: px(6.),
            quote_bar_width: px(3.5),
            quote_bar_color: c(0xd1d9e0ff, 0x3d444dff),
            quote_bar_radius: px(0.),
            quote_padding: px(14.),
            quote_text_color: c(0x59636eff, 0x9198a1ff),
            numbering: [Numbering::Decimal, Numbering::Roman, Numbering::Alpha],
            table_stripe: c(0xf6f8faff, 0x151b23ff),
            tables: None,
            table_cell_padding: (px(13.), px(6.)),
            rule_padding: px(8.),
            zoom: 1.,
            rule_height: px(1.),
            rule_color: c(0xd1d9e0ff, 0x3d444dff),
            checkbox_checked: c(0x0969daff, 0x4493f8ff),
            checkbox_check: gpui::white(),
            // The browser's own checkbox.
            checkbox_unchecked_background: c(0xffffffff, 0x3b3b3bff),
            checkbox_unchecked_border: c(0x767676ff, 0x858585ff),
            alert_colors: AlertColors {
                note: c(0x0969daff, 0x4493f8ff),
                tip: c(0x1a7f37ff, 0x3fb950ff),
                important: c(0x8250dfff, 0xab7df8ff),
                warning: c(0x9a6700ff, 0xd29922ff),
                caution: c(0xd1242fff, 0xf85149ff),
            },
            file_links: None,
            web_link: None,
            explicit_link: None,
            url_link: None,
            image: None,
            image_rows: false,
            disclosure: None,
            link_card: None,
        }
    }
}

/// Starts loading the highlighting grammars in the background, so the first
/// code block doesn't wait for them. Call once at startup.
pub fn init(cx: &mut App) {
    cx.background_executor()
        .spawn(async { markup::highlight::load() })
        .detach();
}

/// Makes a body's text selectable as body `body` of a surface's selection,
/// highlighted in `color`.
#[derive(Clone)]
pub struct SelectBody {
    pub state: Entity<TextSelection>,
    pub body: usize,
    pub color: Hsla,
    pub registry: Option<TextRegistry>,
}

/// Renders `doc` at the width its parent gives it. `id` must be unique among
/// bodies shown together, such as chat messages in one list.
pub fn render(
    doc: &Document,
    style: &MarkupStyle,
    id: impl Into<ElementId>,
    select: Option<SelectBody>,
) -> AnyElement {
    let mut renderer = Renderer::new(style, select);
    let id = id.into();
    renderer.body_key = body_key(&id);
    let blocks = renderer.body(doc);
    root(style).id(id).children(blocks).into_any_element()
}

/// Renders shared `blocks` at the width their parent gives them, avoiding
/// cloning into a [`Document`].
pub fn render_blocks(
    blocks: &[Rc<Block>],
    style: &MarkupStyle,
    id: impl Into<ElementId>,
    select: Option<SelectBody>,
) -> AnyElement {
    let mut renderer = Renderer::new(style, select);
    let id = id.into();
    renderer.body_key = body_key(&id);
    let mut prev: Option<&Block> = None;
    let elems: Vec<AnyElement> = blocks
        .iter()
        .map(|block| {
            let block = block.as_ref();
            let gap = style.gap_before(block, prev, style.block_gap);
            prev = Some(block);
            let elem = renderer.block(block);
            div().w_full().pt(gap).child(elem).into_any_element()
        })
        .collect();
    root(style).id(id).children(elems).into_any_element()
}

/// What shows a run of plain text in place of its words, such as chips
/// for the files it mentions; `None` shows it as it reads. The segments'
/// text may differ from the run's.
pub type Decorate<'a> = &'a dyn Fn(&str) -> Option<Vec<Segment>>;

/// [`render`] with runs of plain text shown as `decorate` says, and the
/// text in its parent's color, for a body on a surface whose text color
/// changes, such as a highlighted row. Bullets, links and other marks keep
/// the style's colors.
pub fn render_decorated(
    doc: &Document,
    style: &MarkupStyle,
    id: impl Into<ElementId>,
    select: Option<SelectBody>,
    decorate: Decorate,
) -> AnyElement {
    let mut renderer = Renderer::new(style, select);
    let id = id.into();
    renderer.body_key = body_key(&id);
    renderer.decorate = Some(decorate);
    let blocks = renderer.body(doc);
    uncolored_root(style)
        .id(id)
        .children(blocks)
        .into_any_element()
}

/// Part `part` of `block`, which follows `prev`, as [`render`] would show
/// it there, with `trailing` after its last text if [`ends_in_text`] says
/// it ends in text, and its texts fading in as `fade` says.
#[allow(clippy::too_many_arguments)]
pub fn render_part(
    block: &Block,
    prev: Option<&Block>,
    part: Part,
    style: &MarkupStyle,
    id: impl Into<ElementId>,
    select: Option<SelectBody>,
    trailing: Option<Trailing>,
    fade: Option<Fade>,
) -> AnyElement {
    let mut renderer = Renderer::new(style, select);
    let id = id.into();
    renderer.body_key = body_key(&id);
    let texts = LazyCell::new(|| part_texts(block, part));
    if trailing.is_some() && ends_in_text(block, part) {
        renderer.trail_at = Some(texts.len());
        renderer.trailing = trailing;
    }
    if let Some(fade) = fade {
        // Each text fades by the characters after it.
        let mut after = 0;
        let mut fades: Vec<Option<Fade>> = (texts.iter().rev())
            .map(|text| {
                let fade = fade.before(after);
                after += text.chars().count();
                fade
            })
            .collect();
        fades.reverse();
        renderer.fades = fades;
    }
    let (gap, body) = match (part, block) {
        (Part::Item(ix), Block::List(list)) => {
            let gap = if ix == 0 {
                renderer.gap_before(block, prev, style.block_gap)
            } else {
                px(0.)
            };
            let item = renderer.list_item(list, ix);
            (gap, item)
        }
        (Part::TableRow(ix), Block::Table(table)) => {
            let gap = if ix == 0 {
                renderer.gap_before(block, prev, style.block_gap)
            } else {
                px(0.)
            };
            let row = renderer.table_row(table, ix);
            (gap, row)
        }
        _ => (
            renderer.gap_before(block, prev, style.block_gap),
            renderer.block(block),
        ),
    };
    root(style)
        .id(id)
        .child(div().w_full().pt(gap).child(body))
        .into_any_element()
}

/// The text of each selectable paragraph of part `part` of `block`, in the
/// order and as joined as [`render_part`] numbers and draws them: headings,
/// paragraphs and table cells as their spans read, code and HTML as their
/// source.
pub fn part_texts(block: &Block, part: Part) -> Vec<String> {
    leaves(block, part)
        .into_iter()
        .map(|leaf| leaf.text)
        .collect()
}

/// [`part_texts`] of every block of `doc`, as [`render`] numbers them.
pub fn doc_texts(doc: &Document) -> Vec<String> {
    (doc.blocks.iter())
        .flat_map(|block| part_texts(block, Part::Block))
        .collect()
}

/// [`part_texts`] of every shared block in `blocks`, as [`render_blocks`]
/// numbers them.
pub fn blocks_texts(blocks: &[Rc<Block>]) -> Vec<String> {
    blocks
        .iter()
        .flat_map(|block| part_texts(block, Part::Block))
        .collect()
}

/// Whether part `part` of `block` ends in text, which a trailing box can
/// follow, rather than in a rule or nothing.
pub fn ends_in_text(block: &Block, part: Part) -> bool {
    fn last(blocks: &[Block]) -> bool {
        blocks.last().is_some_and(|b| ends_in_text(b, Part::Block))
    }
    match (part, block) {
        (Part::Item(ix), Block::List(list)) => list.items.get(ix).is_some_and(|i| last(&i.blocks)),
        (
            _,
            Block::Paragraph(_)
            | Block::Heading { .. }
            | Block::Code { .. }
            | Block::Suggestion(_)
            | Block::Html(_),
        ) => true,
        (_, Block::Quote { blocks, .. } | Block::Alert { blocks, .. }) => last(blocks),
        (_, Block::List(list)) => list.items.last().is_some_and(|i| last(&i.blocks)),
        (Part::TableRow(ix), Block::Table(table)) => {
            if ix == 0 {
                !table.header.is_empty()
            } else {
                table.rows.get(ix - 1).is_some_and(|r| !r.is_empty())
            }
        }
        (_, Block::Table(table)) => !table.header.is_empty(),
        (_, Block::Aligned { block, .. }) => ends_in_text(block, Part::Block),
        (_, Block::Rule | Block::Details { .. } | Block::Grid(_)) => false,
    }
}

/// A body's id as [`table::Key`] holds it.
fn body_key(id: &ElementId) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

/// The body's container, in the style's text settings.
fn root(style: &MarkupStyle) -> Div {
    uncolored_root(style).text_color(style.text_color)
}

fn uncolored_root(style: &MarkupStyle) -> Div {
    div()
        .w_full()
        .min_w_0()
        .font_family(style.font_family.clone())
        .font_features(style.text_features.clone())
        .text_size(style.text_size)
        .line_height(relative(style.line_height))
}

struct Renderer<'a> {
    style: &'a MarkupStyle,
    /// Element ids are scoped by the body's root id, so a counter suffices.
    next_id: u64,
    list_depth: usize,
    /// Quotes the block being rendered is inside.
    quote_depth: usize,
    /// The quotes among those of `quote_depth`, whose tables know their room.
    quotes: usize,
    /// Alerts the block being rendered is inside.
    alert_depth: usize,
    /// The body's id, hashed, which names its tables to
    /// [`MarkupStyle::tables`].
    body_key: u64,
    /// Details rendered so far, which numbers the next.
    details: usize,
    /// How the text being rendered is aligned.
    align: Alignment,
    /// Font size of the heading whose text is being rendered.
    heading_size: Option<Pixels>,
    select: Option<SelectBody>,
    /// Selectable paragraphs rendered so far, which numbers the next.
    paragraphs: usize,
    /// Text leaves rendered so far, selectable or not, in the order
    /// [`part_texts`] lists them.
    leaves: usize,
    /// The leaf, counting from 1, that `trailing` follows.
    trail_at: Option<usize>,
    trailing: Option<Trailing>,
    /// How each text leaf fades in, by leaf.
    fades: Vec<Option<Fade>>,
    decorate: Option<Decorate<'a>>,
}

impl<'a> Renderer<'a> {
    fn new(style: &'a MarkupStyle, select: Option<SelectBody>) -> Self {
        Self {
            style,
            next_id: 0,
            list_depth: 0,
            quote_depth: 0,
            quotes: 0,
            alert_depth: 0,
            body_key: 0,
            details: 0,
            align: Alignment::None,
            heading_size: None,
            select,
            paragraphs: 0,
            leaves: 0,
            trail_at: None,
            trailing: None,
            fades: Vec::new(),
            decorate: None,
        }
    }

    fn body(&mut self, doc: &Document) -> Vec<AnyElement> {
        self.blocks(&doc.blocks, self.style.block_gap)
    }

    /// Counts a text leaf, giving it the trailing box if it is the one
    /// the box follows.
    fn leaf(&mut self) -> Option<Trailing> {
        self.leaves += 1;
        (self.trail_at == Some(self.leaves))
            .then(|| self.trailing.take())
            .flatten()
    }

    /// How the leaf last counted fades in.
    fn fade(&self) -> Option<Fade> {
        self.fades
            .get(self.leaves.checked_sub(1)?)
            .cloned()
            .flatten()
    }

    /// What makes the next paragraph selectable, in reading order.
    fn select(&mut self) -> Option<Select> {
        let body = self.select.as_ref()?;
        self.paragraphs += 1;
        Some(Select {
            state: body.state.clone(),
            key: (body.body, self.paragraphs),
            color: body.color,
            registry: body.registry.clone(),
        })
    }

    /// `text` in the surrounding style, selectable like other paragraphs.
    fn plain(&mut self, text: &str) -> AnyElement {
        let segment = Segment {
            text: SharedString::from(text.to_owned()),
            ..Segment::default()
        };
        let trailing = self.leaf();
        let select = self.select();
        let fade = self.fade();
        CachedText {
            at: self.leaves,
            segments: vec![segment],
            select,
            trailing,
            fade,
        }
        .into_any_element()
    }

    /// `text`, code in `lang`, in the surrounding style, highlighted when the
    /// style has [`MarkupStyle::syntax`] colors and `lang` a grammar, once
    /// its tokens are known (see [`highlight`]).
    fn code(&mut self, lang: Option<&str>, text: &str, diff_words: bool) -> AnyElement {
        let colors = (self.style.syntax.as_ref())
            .zip(lang.filter(|l| !l.is_empty()))
            .filter(|_| text.len() <= markup::highlight::MAX_LEN);
        let Some((colors, lang)) = colors else {
            return self.plain(text);
        };
        let trailing = self.leaf();
        highlight::Code {
            at: self.leaves,
            lang: SharedString::from(lang.to_owned()),
            text: SharedString::from(text.to_owned()),
            colors: colors.clone(),
            diff_marks: diff_words.then_some(self.style.diff_marks).flatten(),
            trailing,
            select: self.select(),
            fade: self.fade(),
        }
        .into_any_element()
    }

    fn id(&mut self) -> ElementId {
        self.next_id += 1;
        ElementId::Integer(self.next_id)
    }

    fn gap_before(&self, block: &Block, prev: Option<&Block>, gap: Pixels) -> Pixels {
        self.style.gap_before(block, prev, gap)
    }

    /// Renders sibling blocks, separated by `gap` (wider above headings).
    fn blocks(&mut self, blocks: &[Block], gap: Pixels) -> Vec<AnyElement> {
        self.blocks_spaced(blocks, |style, block, prev| {
            style.gap_before(block, prev, gap)
        })
    }

    /// Renders sibling blocks, each `gap` below the one before it.
    fn blocks_spaced(
        &mut self,
        blocks: &[Block],
        gap: impl Fn(&MarkupStyle, &Block, Option<&Block>) -> Pixels,
    ) -> Vec<AnyElement> {
        let mut prev: Option<&Block> = None;
        blocks
            .iter()
            .map(|block| {
                let gap = gap(self.style, block, prev);
                prev = Some(block);
                let block = self.block(block);
                div().w_full().pt(gap).child(block).into_any_element()
            })
            .collect()
    }

    fn block(&mut self, block: &Block) -> AnyElement {
        let style = self.style;
        match block {
            Block::Paragraph(spans) => self.text(spans),
            Block::Heading { level, spans } => {
                let scale = style.heading_scale[(*level as usize).clamp(1, 6) - 1];
                self.heading_size = Some(style.text_size * scale);
                let text = self.text(spans);
                self.heading_size = None;
                div()
                    .text_size(style.text_size * scale)
                    .line_height(relative(style.heading_line_height))
                    .font_weight(style.heading_weight)
                    .when_some(style.heading_color, |this, color| this.text_color(color))
                    .when(*level == 6 && style.muted_h6, |this| {
                        this.text_color(style.muted_color)
                    })
                    .when(*level <= style.heading_rule_max_level, |this| {
                        this.pb(style.text_size * scale * 0.3)
                            .border_b_1()
                            .border_color(style.heading_rule_color)
                    })
                    .child(text)
                    .into_any_element()
            }
            Block::List(list) => self.list(list),
            Block::Quote { blocks, source } => {
                self.quote_depth += 1;
                self.quotes += 1;
                let body = self.blocks(blocks, style.block_gap);
                self.quotes -= 1;
                self.quote_depth -= 1;
                let frame = div()
                    .relative()
                    .pl(style.quote_bar_width + style.quote_padding)
                    .pr(style.quote_padding)
                    .text_color(style.quote_text_color)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(style.quote_bar_width)
                            .rounded(style.quote_bar_radius)
                            .bg(style.quote_bar_color),
                    );
                match &style.code_copy {
                    Some(look) if style.quote_copy && self.quote_depth == 0 => QuoteBlock {
                        id: self.id(),
                        source: SharedString::from(source.clone()),
                        look: look.clone(),
                        frame,
                        body,
                    }
                    .into_any_element(),
                    _ => frame.children(body).into_any_element(),
                }
            }
            Block::Alert { kind, blocks } => {
                let color = style.alert_colors.get(*kind);
                div()
                    .border_l(style.quote_bar_width)
                    .border_color(color)
                    .py(px(8.) * style.zoom)
                    .px(px(16.) * style.zoom)
                    .child(
                        // A one-line-high title with its octicon, a
                        // paragraph's margin above the body.
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.) * style.zoom)
                            .mb(px(16.) * style.zoom)
                            .line_height(relative(1.))
                            .text_color(color)
                            .font_weight(FontWeight::MEDIUM)
                            .child(
                                svg()
                                    .path(alert_icon(*kind))
                                    .size(px(16.) * style.zoom)
                                    .flex_none()
                                    .text_color(color),
                            )
                            .child(kind.label()),
                    )
                    .children({
                        self.alert_depth += 1;
                        let body = self.blocks(blocks, style.block_gap);
                        self.alert_depth -= 1;
                        body
                    })
                    .into_any_element()
            }
            Block::Code {
                lang,
                filename,
                text,
                trailing_blank_lines,
                closed,
            } => {
                let run = (style.code_run.as_ref().filter(|_| *closed)).and_then(|run| {
                    let command = markup::commands::to_run(lang.as_deref()?, text)?;
                    Some((run.clone(), SharedString::from(command)))
                });
                let is_diff = is_diff_lang(lang.as_deref());
                let code = self.code(lang.as_deref(), text, *closed && is_diff);
                let content = div()
                    .font_family(style.mono_family.clone())
                    .font_features(style.mono_features.clone())
                    .text_size(style.code_text_size)
                    .line_height(relative(style.code_line_height))
                    .child(code);
                let header = style
                    .code_header
                    .as_ref()
                    .zip(lang.as_deref().filter(|l| !l.is_empty()))
                    .map(|(h, lang)| {
                        div()
                            .flex_none()
                            .h(h.height)
                            .px(h.padding_x)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(h.padding_x)
                            .when_some(style.code_border, |this, color| {
                                this.border_b_1().border_color(color)
                            })
                            .text_size(h.text_size)
                            .text_color(h.color)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(lang.to_owned())),
                            )
                            .when_some(filename.as_ref(), |header, name| {
                                // Keep the basename visible as the pane narrows.
                                header.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis_start()
                                        .child(SharedString::from(name.clone())),
                                )
                            })
                    });
                CodeBlock {
                    id: self.id(),
                    text: SharedString::from(format!("{text}{trailing_blank_lines}")),
                    copy: style.code_copy.clone(),
                    run,
                    frame: self.code_box().flex().flex_col().overflow_hidden(),
                    header,
                    content,
                    inset: self.code_inset(div()),
                    background: style.code_background,
                    default_wrap: style.code_wraps || is_diff,
                }
                .into_any_element()
            }
            Block::Suggestion(lines) => self.suggestion(lines),
            Block::Table(table) => self.table(table),
            Block::Rule => div()
                .py(style.rule_padding)
                .child(div().h(style.rule_height).bg(style.rule_color))
                .into_any_element(),
            Block::Aligned { align, block } => {
                let around = std::mem::replace(&mut self.align, *align);
                let block = self.block(block);
                self.align = around;
                aligned(div(), *align).child(block).into_any_element()
            }
            Block::Details {
                summary, blocks, ..
            } => self.details(summary, blocks),
            Block::Grid(grid) => self.grid(grid),
            Block::Html(html) => div()
                .text_color(style.muted_color)
                .font_family(style.mono_family.clone())
                .font_features(style.mono_features.clone())
                .text_size(style.code_text_size)
                .child(self.plain(html))
                .into_any_element(),
        }
    }

    /// The lines a change takes out and puts in, each after its sign, under
    /// what they are. Only what it puts in is part of the text.
    fn suggestion(&mut self, lines: &[String]) -> AnyElement {
        let style = self.style;
        let (x, y) = match style.code_inset {
            Some((top, x, _)) => (x, top / 2.),
            None => (style.code_padding, style.code_padding / 2.),
        };
        let row = |sign: &'static str, background: Hsla, line: AnyElement| {
            div()
                .flex()
                .px(x)
                .bg(background)
                .child(div().flex_none().child(sign))
                .child(div().flex_1().min_w_0().pl(x / 2.).child(line))
        };
        let removed = (style.suggestion.removed.iter())
            .map(|line| {
                let segment = Segment {
                    text: line.clone(),
                    ..Segment::default()
                };
                let line = InlineText::new(vec![segment]).into_any_element();
                row("−", style.suggestion.removed_background, line)
            })
            .collect::<Vec<_>>();
        let added = (lines.iter())
            .map(|line| {
                let line = self.plain(line);
                row("+", style.suggestion.added_background, line)
            })
            .collect::<Vec<_>>();
        let label = match lines.is_empty() {
            true => "Suggested change: remove these lines",
            false => "Suggested change",
        };
        let empty = removed.is_empty() && added.is_empty();
        let rows = div()
            .font_family(style.mono_family.clone())
            .font_features(style.mono_features.clone())
            .text_size(style.code_text_size)
            .line_height(relative(style.code_line_height))
            .children(removed)
            .children(added);
        let copy = (style.code_copy.as_ref()).filter(|_| !lines.is_empty());
        let buttons = copy.map(|look| SuggestionCopy {
            id: self.id(),
            look: look.clone(),
            text: SharedString::from(lines.join("\n")),
        });
        self.code_box()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(x)
                    .py(y)
                    .when(!empty, |d| {
                        d.border_b_1()
                            .border_color(style.code_border.unwrap_or(style.border_color))
                    })
                    .text_color(style.muted_color)
                    .text_size(style.code_text_size)
                    .child(div().min_w_0().truncate().child(label))
                    .children(buttons),
            )
            .child(rows)
            .into_any_element()
    }

    /// A summary with a chevron that a click opens, and what it holds
    /// while open.
    fn details(&mut self, summary: &[Span], blocks: &[Block]) -> AnyElement {
        let style = self.style;
        let ix = self.details;
        self.details += 1;
        let body = self.select.as_ref().map_or(0, |s| s.body);
        let open = (style.disclosure.as_ref()).is_none_or(|d| (d.is_open)(body, ix));
        let line = style.text_size * style.line_height;
        let size = px(11.) * style.zoom;
        let chevron = if open {
            CHEVRON_DOWN_ICON
        } else {
            CHEVRON_RIGHT_ICON
        };
        let text = self.text(summary);
        let selection = self.select.as_ref().map(|s| s.state.clone());
        let head = div()
            .id(self.id())
            .debug_selector(move || format!("details-{body}-{ix}"))
            .flex()
            .gap(px(5.) * style.zoom)
            .child(
                div()
                    .flex_none()
                    .h(line)
                    .flex()
                    .items_center()
                    .child(svg().path(chevron).size(size).text_color(style.muted_color)),
            )
            // Centered, the summary starts at its chevron all the same.
            .child(aligned(div().min_w_0(), Alignment::Left).child(text))
            .when(self.align == Alignment::Center, |d| d.justify_center())
            .when(self.align == Alignment::Right, |d| d.justify_end())
            .when_some(style.disclosure.clone(), |head, disclosure| {
                head.role(gpui::Role::Button)
                    .aria_expanded(open)
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        // A click that ends a drag selected text.
                        if !selection.as_ref().is_some_and(|s| s.read(cx).moved()) {
                            (disclosure.toggle)(body, ix, window, cx);
                        }
                    })
            });
        let held = if open {
            self.blocks(blocks, style.block_gap)
        } else {
            self.pass(blocks);
            Vec::new()
        };
        div()
            .child(head)
            .when(!held.is_empty(), |d| {
                d.child(div().pt(style.block_gap).children(held))
            })
            .into_any_element()
    }

    /// Counts what is in `blocks`, which aren't rendered, so that what
    /// follows is numbered as if they were.
    fn pass(&mut self, blocks: &[Block]) {
        for block in blocks {
            let leaves = leaves(block, Part::Block).len();
            self.leaves += leaves;
            if self.select.is_some() {
                self.paragraphs += leaves;
            }
            self.details += folds(block).len();
        }
    }

    /// A table of blocks. Its columns take the widths they ask for and
    /// share the rest evenly, or without any widths or images, are as wide
    /// as their content.
    fn grid(&mut self, grid: &Grid) -> AnyElement {
        let style = self.style;
        let (pad_x, pad_y) = style.table_cell_padding;
        let sized = grid.widths.iter().any(Option::is_some)
            || grid
                .rows
                .iter()
                .flatten()
                .any(|cell| holds_image(&cell.blocks));
        // A nested table is as plain as one in a quote.
        self.quote_depth += 1;
        let mut rows = Vec::new();
        for (r, row) in grid.rows.iter().enumerate() {
            let mut column = 0;
            let mut cells = Vec::new();
            for (c, cell) in row.iter().enumerate() {
                let around = std::mem::replace(&mut self.align, cell.align);
                let blocks = self.blocks(&cell.blocks, style.text_gap);
                self.align = around;
                let span = cell.span as usize;
                let widths = grid.widths.get(column..column + span).unwrap_or_default();
                column += span;
                let held = aligned(div(), cell.align)
                    .debug_selector(|| format!("grid-cell-{r}-{c}"))
                    .min_w_0()
                    .px(pad_x)
                    .py(pad_y)
                    .border_r_1()
                    .border_b_1()
                    .border_color(style.border_color)
                    .when(r == 0, |d| d.border_t_1())
                    .when(c == 0, |d| d.border_l_1())
                    .when(r % 2 == 1, |d| d.bg(style.table_stripe))
                    .when(cell.header, |d| d.font_weight(style.strong_weight))
                    .children(blocks);
                cells.push(match sized {
                    true => cell_width(held, widths, style.zoom),
                    false => held.col_span(cell.span),
                });
            }
            rows.push(cells);
        }
        self.quote_depth -= 1;
        let table = div().w_full().min_w_0();
        if sized {
            table.children(rows.into_iter().map(|cells| div().flex().children(cells)))
        } else {
            table
                .grid()
                .grid_cols_max_content(grid.widths.len() as u16)
                .children(rows.into_iter().flatten())
        }
        .into_any_element()
    }

    fn code_box(&self) -> gpui::Div {
        let style = self.style;
        div()
            .rounded(style.radius)
            .bg(style.code_background)
            .when_some(style.code_border, |this, color| {
                this.border_1().border_color(color)
            })
    }

    /// `body` padded as code in a block is.
    fn code_inset(&self, body: gpui::Div) -> gpui::Div {
        let style = self.style;
        match style.code_inset {
            Some((top, x, bottom)) => body.pt(top).px(x).pb(bottom),
            None => body.p(style.code_padding),
        }
    }

    fn list(&mut self, list: &List) -> AnyElement {
        // Stack items and their full-width blocks in normal flow. Nested
        // flex columns also measure the text at intrinsic widths.
        let items = (0..list.items.len())
            .map(|ix| self.list_item(list, ix))
            .collect::<Vec<_>>();
        div().children(items).into_any_element()
    }

    /// Item `ix` of `list`, with its marker, spaced from the one before.
    fn list_item(&mut self, list: &List, ix: usize) -> AnyElement {
        let style = self.style;
        let item = &list.items[ix];
        let item_gap = match list.tight {
            true if follows_box(list, ix) => style.tight_block_gap,
            true => style.tight_item_gap,
            false => style.block_gap,
        };
        let bullet_kind = self.list_depth % 3;
        let numbering = style.numbering[self.list_depth % 3];
        self.list_depth += 1;
        let marker = match (item.task, list.start) {
            // GitHub pulls the checkbox 1.4em left of the text.
            (Some(checked), _) => div()
                .pl(style.list_indent - style.text_size * 1.4)
                .child(self.checkbox(checked))
                .into_any_element(),
            (None, Some(start)) => div()
                .flex()
                .justify_end()
                .pr(style.ordered_marker_gap)
                .when_some(style.marker_color, |this, color| this.text_color(color))
                .child(format!("{}.", ordered_marker(start + ix as u64, numbering)))
                .into_any_element(),
            (None, None) => bullet(
                &style.bullet,
                bullet_kind,
                style.marker_color.unwrap_or(style.text_color),
            ),
        };
        let blocks = match list.tight {
            true => self.blocks_spaced(&item.blocks, MarkupStyle::tight_gap_before),
            false => self.blocks(&item.blocks, style.block_gap),
        };
        self.list_depth -= 1;
        div()
            .when(ix > 0, |this| this.pt(item_gap))
            .flex()
            .child(div().w(style.list_indent).flex_none().child(marker))
            .child(div().flex_1().min_w_0().children(blocks))
            .into_any_element()
    }

    /// A task list item's checkbox.
    fn checkbox(&mut self, checked: bool) -> AnyElement {
        let style = self.style;
        let size = px(13.) * style.zoom;
        // Centered on the text rather than the line box, whose center sits
        // above the text's because of the space reserved for descenders.
        let top = (style.text_size * style.line_height - size) / 2. + px(1.);
        let parts = checkbox_parts(style, checked);
        let check = div()
            .size(size)
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .border_1()
            .bg(parts.background)
            .border_color(parts.border)
            .children(parts.icon);
        div()
            .h(style.text_size * style.line_height)
            .pt(top)
            .child(check)
            .into_any_element()
    }

    fn table(&mut self, table: &Table) -> AnyElement {
        match self.fitted_table(table) {
            Some(table) => table,
            None => self.grid_table(table),
        }
    }

    /// The table with each column as wide as its content, sharing the
    /// body's width where that isn't enough.
    fn grid_table(&mut self, table: &Table) -> AnyElement {
        let look = TableLook::of(self.style, table);
        let rows = std::iter::once(&table.header).chain(&table.rows);
        let cells = rows
            .map(|row| row.iter().map(|spans| self.text(spans)).collect())
            .collect();
        table_grid(&look, cells).into_any_element()
    }

    /// The table laid out for the room [`MarkupStyle::tables`] says it
    /// has, less what the quotes around it take, where the surface says.
    /// How much less a list, an alert or a cell leaves isn't known.
    fn fitted_table(&mut self, table: &Table) -> Option<AnyElement> {
        let tools = self.style.tables.clone()?;
        let mut room = tools.tables.room()?;
        let cells = self.quote_depth - self.quotes;
        let nested = self.list_depth + self.alert_depth + cells > 0;
        if nested || table.alignments.len() < 2 || table.rows.is_empty() {
            return None;
        }
        if self.quotes > 0 {
            let style = self.style;
            let frame = style.quote_bar_width + style.quote_padding * 2.;
            let copy = (style.code_copy.as_ref().filter(|_| style.quote_copy))
                .map_or(px(0.), |look| look.inset + look.height);
            room.column = (room.column - frame * self.quotes as f32 - copy).max(px(0.));
            // Wider, it would leave the quote.
            room.pane = room.column;
        }
        let key = (self.body_key, self.leaves);
        let rows = || std::iter::once(&table.header).chain(&table.rows);
        let pieces = rows()
            .enumerate()
            .map(|(row_ix, row)| {
                row.iter()
                    .map(|spans| table_pieces(spans, row_ix == 0))
                    .collect()
            })
            .collect();
        let labels = (table.header.iter())
            .map(|spans| self.segments(spans).0)
            .collect();
        let cells = rows()
            .map(|row| row.iter().map(|spans| self.text(spans)).collect())
            .collect();
        Some(
            TableBlock {
                id: self.id(),
                scroll_id: self.id(),
                key,
                tools,
                room,
                look: TableLook::of(self.style, table),
                pieces,
                labels,
                cells,
            }
            .into_any_element(),
        )
    }

    /// Renders a single virtualized row (`row_ix == 0` for header, `1..=rows.len()`
    /// for body) of a top-level table, sharing [`table::Metrics`] and [`table::Plan`]
    /// across all rows via [`Tables`].
    fn table_row(&mut self, table: &Table, row_ix: usize) -> AnyElement {
        let row = if row_ix == 0 {
            &table.header
        } else {
            match table.rows.get(row_ix - 1) {
                Some(row) => row,
                None => return div().into_any_element(),
            }
        };
        let Some(tools) = self.style.tables.clone() else {
            let look = TableLook::of(self.style, table);
            let cells: Vec<AnyElement> = row.iter().map(|spans| self.text(spans)).collect();
            return table_grid(&look, vec![cells]).into_any_element();
        };
        let Some(room) = tools.tables.room() else {
            let look = TableLook::of(self.style, table);
            let cells: Vec<AnyElement> = row.iter().map(|spans| self.text(spans)).collect();
            return table_grid(&look, vec![cells]).into_any_element();
        };
        let look = TableLook::of(self.style, table);
        let content_key = table_content_key(table);
        let key = (content_key, 0);
        let metrics_key = (
            table as *const Table as usize,
            content_key ^ look.measure_stamp(),
        );
        // Only build `pieces` across all rows on a metrics cache miss (once per table).
        let build_pieces = tools.tables.cached_metrics(metrics_key).is_none().then(|| {
            let mut flat = Vec::with_capacity((table.rows.len() + 1) * table.alignments.len());
            for (r, row) in std::iter::once(&table.header)
                .chain(&table.rows)
                .enumerate()
            {
                for spans in row {
                    flat.push(table_pieces(spans, r == 0));
                }
            }
            Box::new(move || flat) as Box<dyn FnOnce() -> Vec<Vec<table::Piece>>>
        });
        let labels = if row_ix > 0 {
            table
                .header
                .iter()
                .map(|spans| self.segments(spans).0)
                .collect()
        } else {
            Vec::new()
        };
        let cells: Vec<AnyElement> = row.iter().map(|spans| self.text(spans)).collect();
        TableRowBlock {
            row_ix,
            key,
            metrics_key,
            tools,
            room,
            look,
            build_pieces,
            labels,
            cells,
        }
        .into_any_element()
    }

    /// Inline content as one wrapped paragraph; web and mail links, and
    /// what cites a file, open on click.
    fn text(&mut self, spans: &[Span]) -> AnyElement {
        let (segments, images) = self.segments(spans);
        let trailing = self.leaf();
        let select = self.select();
        let fade = self.fade();
        if images.is_empty() {
            return CachedText {
                at: self.leaves,
                segments,
                select,
                trailing,
                fade,
            }
            .into_any_element();
        }
        ImageParagraph {
            id: self.id(),
            segments,
            images,
            select,
            trailing,
            fade,
            align: self.align,
            row: self.style.image_rows,
        }
        .into_any_element()
    }

    /// How `spans` show.
    fn segments(&self, spans: &[Span]) -> (Vec<Segment>, Vec<Image>) {
        let style = self.style;
        let files = style.file_links.as_ref();
        let explicit = style.explicit_link.as_ref();
        let body = self.select.as_ref().map(|s| s.body);
        let card = |target: &str, text: &str| style.link_card.as_ref()?(target, text, body);
        let mut segments = Vec::new();
        let mut images = Vec::new();
        // The card a run of spans with the same link shows, under its first.
        let mut run: Option<(&str, Link)> = None;
        for (i, span) in spans.iter().enumerate() {
            let first = segments.len();
            let fallback = span.image.as_deref().and_then(|src| {
                let own = span.link.as_deref() == Some(src);
                let picture = span.picture.as_deref();
                let themed =
                    picture.and_then(|p| if style.dark { &p.dark } else { &p.light }.as_deref());
                let src = themed.unwrap_or(src);
                let (preview, link) = match card(src, &span.text) {
                    Some(card) => card,
                    None => style.image.as_ref()?(src, body, picture)?,
                };
                images.push(Image {
                    segment: segments.len(),
                    render: preview,
                    own,
                    keep: false,
                });
                own.then_some(link)
            });
            let carded = match span.link.as_deref() {
                Some(url) if span.image.is_none() && !is_openable(url) => match &run {
                    Some((at, link)) if *at == url => Some(link.clone()),
                    _ => {
                        let same = |s: &&Span| s.link == span.link && s.image.is_none();
                        let text: String = spans[i..]
                            .iter()
                            .take_while(same)
                            .map(|s| &*s.text)
                            .collect();
                        card(url, &text).map(|(render, link)| {
                            // Alone in its paragraph, the link's text gives
                            // way to its card, as an image's alt text does.
                            let alone = spans
                                .iter()
                                .enumerate()
                                .all(|(j, s)| j == i || s.text.trim().is_empty());
                            images.push(Image {
                                segment: segments.len(),
                                render,
                                own: true,
                                keep: !alone,
                            });
                            link
                        })
                    }
                },
                _ => None,
            };
            run = span.link.as_deref().zip(carded.clone());
            let link = match span.link.as_deref() {
                Some(url) if is_openable(url) => match &style.url_link {
                    Some(link) => link(url),
                    None => (style.web_link.as_ref())
                        .and_then(|resolve| resolve(url))
                        .or_else(|| Some(Link::Url(url.to_owned().into()))),
                },
                Some(_) if fallback.is_some() => fallback,
                Some(_) if carded.is_some() => carded,
                Some(url) => files
                    .and_then(|files| files(url, false))
                    .or_else(|| explicit.and_then(|resolve| resolve(url))),
                None if span.style.code => files.and_then(|files| files(&span.text, false)),
                None => None,
            };
            let base = Segment {
                weight: span.style.strong.then_some(style.strong_weight),
                color: style.strong_color.filter(|_| span.style.strong),
                italic: span.style.emph,
                strike: span.style.strike,
                ..Segment::default()
            };
            if span.style.code || span.style.kbd {
                // Code in a heading keeps the heading's size, with less
                // padding.
                let heading_code = self.heading_size.map(|size| InlineBox {
                    scale: 1.,
                    color: style.inline_code.color,
                    chip: Chip {
                        pad_x: size * 0.2,
                        pad_top: px(0.),
                        pad_bottom: px(0.),
                        ..style.inline_code.chip.clone()
                    },
                });
                let inline = heading_code.as_ref().unwrap_or(&style.inline_code);
                segments.push(Segment {
                    text: span.text.clone().into(),
                    scale: Some(inline.scale),
                    color: match link {
                        Some(_) => Some(style.link_color),
                        None => inline.color,
                    },
                    chip: Some(Chip {
                        border: match span.style.kbd {
                            true => Some(style.border_color),
                            false => inline.chip.border,
                        },
                        ..inline.chip.clone()
                    }),
                    family: Some(style.mono_family.clone()),
                    features: Some(style.mono_features.clone()),
                    link,
                    ..base
                });
            } else if span.link.is_some() {
                segments.push(Segment {
                    text: span.text.clone().into(),
                    color: link.as_ref().map(|_| style.link_color).or(base.color),
                    underline: link.is_some() && style.link_underline,
                    link,
                    ..base
                });
            } else {
                let plain = |segments: &mut Vec<Segment>, text: &str| {
                    for (run, kind) in runs(text) {
                        segments.push(Segment {
                            text: run.to_owned().into(),
                            scale: (kind == Run::Emoji).then_some(style.emoji_scale),
                            ..base.clone()
                        });
                    }
                };
                if let Some(decorated) = self.decorate.and_then(|d| d(&span.text)) {
                    for segment in decorated {
                        match segment.chip.is_none() && segment.color.is_none() {
                            true => plain(&mut segments, &segment.text),
                            false => segments.push(Segment {
                                weight: base.weight,
                                italic: base.italic,
                                ..segment
                            }),
                        }
                    }
                    continue;
                }
                let mut at = 0;
                let cited = files.into_iter().flat_map(|files| {
                    markup::file_links::candidates(&span.text)
                        .into_iter()
                        .filter_map(|range| Some((files(&span.text[range.clone()], true)?, range)))
                });
                for (link, range) in cited.collect::<Vec<_>>() {
                    plain(&mut segments, &span.text[at..range.start]);
                    segments.push(Segment {
                        text: span.text[range.clone()].to_owned().into(),
                        color: Some(style.link_color),
                        underline: style.link_underline,
                        link: Some(link),
                        ..base.clone()
                    });
                    at = range.end;
                }
                plain(&mut segments, &span.text[at..]);
            }
            if span.style.sub || span.style.sup {
                for segment in &mut segments[first..] {
                    segment.scale = Some(segment.scale.unwrap_or(1.) * SCRIPT);
                    segment.rise = if span.style.sub { -0.15 } else { 0.35 };
                }
            }
        }
        (segments, images)
    }
}

#[derive(Debug, PartialEq)]
enum Run {
    Text,
    Emoji,
}

/// Splits plain text into emoji and other text.
fn runs(text: &str) -> Vec<(&str, Run)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((ix, c)) = chars.next() {
        if !is_emoji(c) {
            continue;
        }
        let mut end = ix + c.len_utf8();
        // Variation selectors, joiners and the pictographs they join.
        while let Some(&(at, n)) = chars.peek() {
            if !(is_emoji(n) || matches!(n, '\u{fe0f}' | '\u{200d}' | '\u{20e3}')) {
                break;
            }
            end = at + n.len_utf8();
            chars.next();
        }
        if start < ix {
            out.push((&text[start..ix], Run::Text));
        }
        out.push((&text[ix..end], Run::Emoji));
        start = end;
    }
    if start < text.len() {
        out.push((&text[start..], Run::Text));
    }
    out
}

struct CheckboxParts {
    background: Hsla,
    border: Hsla,
    icon: Option<gpui::Svg>,
}

/// The visual parts of a task list checkbox for `checked`.
fn checkbox_parts(style: &MarkupStyle, checked: bool) -> CheckboxParts {
    if checked {
        CheckboxParts {
            background: style.checkbox_checked,
            border: style.checkbox_checked,
            icon: Some(
                svg()
                    .path(CHECK_ICON)
                    .size(px(11.) * style.zoom)
                    .text_color(style.checkbox_check),
            ),
        }
    } else {
        CheckboxParts {
            background: style.checkbox_unchecked_background,
            border: style.checkbox_unchecked_border,
            icon: None,
        }
    }
}

fn alert_icon(kind: AlertKind) -> &'static str {
    match kind {
        AlertKind::Note => ALERT_NOTE_ICON,
        AlertKind::Tip => ALERT_TIP_ICON,
        AlertKind::Important => ALERT_IMPORTANT_ICON,
        AlertKind::Warning => ALERT_WARNING_ICON,
        AlertKind::Caution => ALERT_CAUTION_ICON,
    }
}

/// The size of a sub- or superscript relative to the text around it.
const SCRIPT: f32 = 0.8;

/// `element` with its text aligned as `align` says.
fn aligned(element: Div, align: Alignment) -> Div {
    match align {
        Alignment::None => element,
        Alignment::Left => element.text_left(),
        Alignment::Center => element.text_center(),
        Alignment::Right => element.text_right(),
    }
}

/// The block `block` aligns, or itself.
fn unaligned(block: &Block) -> &Block {
    match block {
        Block::Aligned { block, .. } => unaligned(block),
        block => block,
    }
}

fn holds_image(blocks: &[Block]) -> bool {
    blocks.iter().any(|block| match unaligned(block) {
        Block::Paragraph(spans) | Block::Heading { spans, .. } => {
            spans.iter().any(|s| s.image.is_some())
        }
        Block::Quote { blocks, .. } | Block::Details { blocks, .. } => holds_image(blocks),
        Block::List(list) => list.items.iter().any(|item| holds_image(&item.blocks)),
        Block::Grid(_) => true,
        _ => false,
    })
}

/// `cell` as wide as the columns it is across ask for.
fn cell_width(cell: Div, widths: &[Option<Length>], zoom: f32) -> Div {
    let percent = |w: &Option<Length>| match w {
        Some(Length::Percent(n)) => Some(f32::from(*n) / 100.),
        _ => None,
    };
    let pixels = |w: &Option<Length>| match w {
        Some(Length::Pixels(n)) => Some(*n as f32),
        _ => None,
    };
    if let Some(part) = widths.iter().map(percent).sum::<Option<f32>>() {
        cell.w(relative(part))
    } else if let Some(width) = widths.iter().map(pixels).sum::<Option<f32>>() {
        cell.w(px(width) * zoom)
    } else {
        // A share of what is left for each column.
        let mut cell = cell.flex_1();
        cell.style().flex_grow = Some(widths.len().max(1) as f32);
        cell
    }
}

fn is_text(block: &Block) -> bool {
    matches!(
        block,
        Block::Paragraph(_) | Block::Heading { .. } | Block::List(_)
    )
}

/// Whether `block` ends in something other than running text, such as code
/// or a table, looking into the last item of a list.
fn ends_in_box(block: &Block) -> bool {
    match unaligned(block) {
        Block::List(list) => list.items.last().is_some_and(item_ends_in_box),
        block => !is_text(block),
    }
}

fn item_ends_in_box(item: &markup::ListItem) -> bool {
    item.blocks.last().is_some_and(ends_in_box)
}

/// Whether the item before item `ix` of `list` ends in something other than
/// running text, which sets the gap between them in a tight list.
pub fn follows_box(list: &List, ix: usize) -> bool {
    ix.checked_sub(1)
        .is_some_and(|prev| item_ends_in_box(&list.items[prev]))
}

/// A disc, ring or square (`kind` 0, 1, 2) in CSS list marker style.
fn bullet(bullet: &Bullet, kind: usize, color: Hsla) -> AnyElement {
    let shape = div().size(bullet.size).ml(bullet.left).mt(bullet.top);
    match kind {
        1 => shape
            .rounded_full()
            .border(bullet.ring_width)
            .border_color(color),
        0 => shape.rounded_full().bg(color),
        _ => shape.bg(color),
    }
    .into_any_element()
}

/// The marker for item `number` of an ordered list; numbers out of the
/// numbering's range fall back to decimal.
fn ordered_marker(number: u64, numbering: Numbering) -> String {
    match numbering {
        Numbering::Alpha if number > 0 => {
            let mut n = number;
            let mut letters = Vec::new();
            while n > 0 {
                n -= 1;
                letters.push(b'a' + (n % 26) as u8);
                n /= 26;
            }
            letters.iter().rev().map(|&b| b as char).collect()
        }
        Numbering::Roman if (1..4000).contains(&number) => {
            let mut n = number;
            let mut out = String::new();
            for (value, numeral) in [
                (1000, "m"),
                (900, "cm"),
                (500, "d"),
                (400, "cd"),
                (100, "c"),
                (90, "xc"),
                (50, "l"),
                (40, "xl"),
                (10, "x"),
                (9, "ix"),
                (5, "v"),
                (4, "iv"),
                (1, "i"),
            ] {
                while n >= value {
                    out.push_str(numeral);
                    n -= value;
                }
            }
            out
        }
        _ => number.to_string(),
    }
}

/// An image among a paragraph's segments.
struct Image {
    /// The segment that holds its alt text.
    segment: usize,
    render: RenderPreview,
    /// Whether its link goes to its own source rather than to a destination
    /// the document wrapped it in.
    own: bool,
    /// Whether its text stays in the paragraph, linked, with the card
    /// under it.
    keep: bool,
}

/// Resolve the image and its fallback together so remeasurement sees
/// exactly the content that will be painted.
#[derive(IntoElement)]
struct ImageParagraph {
    id: ElementId,
    segments: Vec<Segment>,
    images: Vec<Image>,
    select: Option<Select>,
    trailing: Option<Trailing>,
    fade: Option<Fade>,
    align: Alignment,
    /// Whether its images go side by side.
    row: bool,
}

impl RenderOnce for ImageParagraph {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut previews = Vec::new();
        let mut images = self.images.into_iter().peekable();
        let mut end = 0;
        for (ix, alt) in self.segments.iter_mut().enumerate() {
            let start = end;
            end += alt.text.len();
            let Some(image) = images.next_if(|image| image.segment == ix) else {
                continue;
            };
            let Some(Preview { element, zoom }) = (image.render)(window, cx) else {
                continue;
            };
            let mut preview = element.id(ix).aria_label(alt.text.clone());
            let link = match image.keep {
                true => alt.link.clone(),
                false => {
                    alt.hidden = true;
                    if let Some(select) = &self.select {
                        preview = preview.child(select.clone().replacement(start..end));
                    }
                    alt.link.take()
                }
            };
            // A click that ends a drag over the image selected its text.
            let selection = self.select.as_ref().map(|s| s.state.clone());
            // A card, which doesn't zoom, has the menu of its link. An image
            // has its own.
            if zoom.is_none()
                && let Some(Link::Action(action)) = &link
                && action.menu.is_some()
            {
                let action = action.clone();
                preview = preview.on_mouse_down(MouseButton::Right, move |event, window, cx| {
                    if let Some(menu) = &action.menu {
                        cx.stop_propagation();
                        menu(event.position, window, cx);
                    }
                });
            }
            if let Some(zoom) = zoom.filter(|_| image.own || link.is_none()) {
                preview = preview.role(gpui::Role::Button).cursor_pointer().on_click(
                    move |_, window, cx| {
                        if !selection.as_ref().is_some_and(|s| {
                            let s = s.read(cx);
                            s.moved() || s.range().is_some()
                        }) {
                            zoom(window, cx);
                        }
                    },
                );
            } else if let Some(link) = link {
                if let Link::Action(action) = &link {
                    let action = action.clone();
                    preview =
                        preview.tooltip_beside(move |window, cx| (action.tooltip)(window, cx));
                }
                preview = preview.role(gpui::Role::Link).cursor_pointer().on_click(
                    move |_, window, cx| {
                        if !selection.as_ref().is_some_and(|s| {
                            let s = s.read(cx);
                            s.moved() || s.range().is_some()
                        }) {
                            link.open(window, cx);
                        }
                    },
                );
            } else {
                preview = preview.role(gpui::Role::Image);
            }
            previews.push(preview);
        }
        // The spaces between images in a row take no line of their own.
        if self.row
            && !previews.is_empty()
            && (self.segments.iter()).all(|s| s.hidden || s.text.trim().is_empty())
        {
            self.segments.iter_mut().for_each(|s| s.hidden = true);
        }
        let replaced = self.segments.last().is_some_and(|s| s.hidden);
        let text = InlineText::new(self.segments)
            .blank_line(replaced.then_some(px(0.)))
            .selectable(self.select)
            .trailing(self.trailing)
            .fade(self.fade);
        div()
            .id(self.id)
            .flex()
            .flex_col()
            .w_full()
            .child(text)
            .map(|d| match self.row {
                true => d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_x(px(4.))
                        .when(self.align == Alignment::Center, |d| d.justify_center())
                        .when(self.align == Alignment::Right, |d| d.justify_end())
                        .children(previews),
                ),
                false => d.children(previews),
            })
    }
}

fn is_diff_lang(lang: Option<&str>) -> bool {
    lang.is_some_and(|l| l.eq_ignore_ascii_case("diff") || l.eq_ignore_ascii_case("patch"))
}

/// Web and mail links can go straight to the system opener. Other targets
/// go through the renderer's optional link resolvers.
fn is_openable(url: &str) -> bool {
    ["https://", "http://", "mailto:"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    })
}

/// A code block defers layout until it can read its wrap override.
#[derive(IntoElement)]
struct CodeBlock {
    id: ElementId,
    text: SharedString,
    copy: Option<CodeCopy>,
    /// What runs its commands, and those.
    run: Option<(CodeRun, SharedString)>,
    frame: Div,
    header: Option<Div>,
    content: Div,
    inset: Div,
    background: Hsla,
    default_wrap: bool,
}

impl RenderOnce for CodeBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // The body scopes this id to the message part. Neither its text nor
        // the presence of highlighting participates in the key.
        let choice = self
            .copy
            .as_ref()
            .map(|_| window.use_keyed_state(self.id.clone(), cx, |_, _| None::<bool>));
        let wrapped = choice
            .as_ref()
            .and_then(|state| *state.read(cx))
            .unwrap_or(self.default_wrap);
        let body = if wrapped {
            self.inset
                .debug_selector(|| "wrapped-code".into())
                .child(self.content)
                .into_any_element()
        } else {
            chasm_ui::scroll_edges::shaded(
                self.inset
                    .debug_selector(|| "scrollable-code".into())
                    .id(self.id.clone())
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .flex()
                    .child(self.content.flex_none().whitespace_nowrap()),
            )
            .fading_into(self.background)
            .into_any_element()
        };
        let (Some(look), Some(choice)) = (self.copy, choice) else {
            return self.frame.children(self.header).child(body);
        };
        let copied = window.use_keyed_state(self.id, cx, |_, _| CopyState::default());
        // Unique on screen, as hover groups must be.
        let group = SharedString::from(format!("code-copy-{}", copied.entity_id()));
        let (shown, since) = {
            let state = copied.read(cx);
            (state.at.is_some(), state.edge)
        };
        let one_line = !self.text.trim_end().contains('\n');
        let count = if self.run.is_some() { 3. } else { 2. };
        // The first, so the others are where they are on every block.
        let run = (self.run).map(|(run, command)| run_button(&look, run, command));
        let buttons = div()
            .id(group.clone())
            .flex()
            .flex_none()
            .children(run)
            .child(wrap_button(&look, wrapped, choice))
            .child(copy_button(
                &look, "code", shown, since, copied, self.text, &group,
            ));
        match self.header {
            Some(header) => self.frame.child(header.child(buttons)).child(body),
            None => {
                let block = SharedString::from(format!("{group}-block"));
                let buttons = if shown {
                    buttons
                } else {
                    Hover::revealed(buttons, &block)
                };
                let column = div()
                    .flex_none()
                    .w(look.height * count + look.inset)
                    .flex()
                    .justify_start()
                    .when(one_line, |d| d.items_center())
                    .when(!one_line, |d| d.items_start().pt(look.inset))
                    .child(buttons);
                self.frame
                    .group(block.clone())
                    .child(Hover::probe(block))
                    .child(
                        div()
                            .flex()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .debug_selector(|| "code-body".to_owned())
                                    .child(body),
                            )
                            .child(column),
                    )
            }
        }
    }
}

fn run_button(look: &CodeCopy, run: CodeRun, command: SharedString) -> gpui::Stateful<Div> {
    let (hover, hover_color) = (look.hover_background, look.hover_color);
    div()
        .id("run-code")
        .debug_selector(|| "run-code".to_owned())
        .group("run-code")
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(look.height)
        .rounded(look.radius)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(
            svg()
                .path(run.icon)
                .size(look.icon_size)
                .text_color(look.color)
                .group_hover("run-code", move |s| s.text_color(hover_color)),
        )
        .tooltip_beside(|_, cx| {
            chasm_ui::tip::labelled("Run in terminal", None::<SharedString>, cx)
        })
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            // A double click runs it once.
            if event.click_count() < 2 {
                (run.run)(&command, window, cx);
            }
        })
}

/// The button that copies what a suggested change puts in.
#[derive(IntoElement)]
struct SuggestionCopy {
    id: ElementId,
    look: CodeCopy,
    text: SharedString,
}

impl RenderOnce for SuggestionCopy {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let copied = window.use_keyed_state(self.id, cx, |_, _| CopyState::default());
        let group = SharedString::from(format!("suggestion-copy-{}", copied.entity_id()));
        let (shown, since) = {
            let state = copied.read(cx);
            (state.at.is_some(), state.edge)
        };
        copy_button(&self.look, "code", shown, since, copied, self.text, &group)
    }
}

fn wrap_button(
    look: &CodeCopy,
    wrapped: bool,
    choice: Entity<Option<bool>>,
) -> gpui::Stateful<Div> {
    let label = if wrapped {
        "Disable line wrap"
    } else {
        "Wrap lines"
    };
    let hover = look.hover_background;
    div()
        .id("wrap-code")
        .debug_selector(move || if wrapped { "unwrap-code" } else { "wrap-code" }.to_owned())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(look.height)
        .rounded(look.radius)
        .cursor_pointer()
        .when(wrapped, |d| d.bg(hover))
        .hover(move |s| s.bg(hover))
        .child(
            svg()
                .path(look.wrap_icon.clone())
                .size(look.icon_size)
                .text_color(if wrapped {
                    look.hover_color
                } else {
                    look.color
                }),
        )
        .tooltip_beside(move |_, cx| chasm_ui::tip::labelled(label, None::<SharedString>, cx))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            choice.update(cx, |choice, cx| {
                *choice = Some(!wrapped);
                cx.notify();
            });
        })
}

/// A quote not inside another, with [`MarkupStyle::quote_copy`]'s
/// button, which copies `source`, and a note of it for a right-click
/// menu (see [`pressed_quote`]).
#[derive(IntoElement)]
struct QuoteBlock {
    id: ElementId,
    source: SharedString,
    look: CodeCopy,
    /// The quote's box and bar.
    frame: Div,
    body: Vec<AnyElement>,
}

impl RenderOnce for QuoteBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let look = self.look;
        let copied = window.use_keyed_state(self.id, cx, |_, _| CopyState::default());
        // Unique on screen, as hover groups must be.
        let group = SharedString::from(format!("quote-copy-{}", copied.entity_id()));
        let (shown, since) = {
            let state = copied.read(cx);
            (state.at.is_some(), state.edge)
        };
        let source = self.source.clone();
        let button = copy_button(&look, "quote", shown, since, copied, self.source, &group);
        let block = SharedString::from(format!("{group}-block"));
        let button = if shown {
            button
        } else {
            Hover::revealed(button, &block)
        };
        self.frame
            .group(block.clone())
            .debug_selector(|| "quote".to_owned())
            .child(Hover::probe(block))
            .child(
                div()
                    .flex()
                    .gap(look.inset)
                    .child(div().flex_1().min_w_0().children(self.body))
                    .child(div().flex_none().w(look.height).child(button)),
            )
            .on_mouse_down(MouseButton::Right, move |event, _, cx| {
                cx.set_global(PressedQuote {
                    at: event.position,
                    source: source.clone(),
                });
            })
    }
}

/// The quote the latest right-click pressed on, if it has a Copy button.
struct PressedQuote {
    at: Point<Pixels>,
    source: SharedString,
}

impl Global for PressedQuote {}

/// The markdown [`MarkupStyle::quote_copy`] copies of the quote a
/// right-click at `at` pressed on, for a menu that the click opens: quotes
/// note it before the elements around them hear of the click.
pub fn pressed_quote(at: Point<Pixels>, cx: &App) -> Option<SharedString> {
    let pressed = cx.try_global::<PressedQuote>()?;
    (pressed.at == at).then(|| pressed.source.clone())
}

/// Whether a code block or quote just copied, and when that last changed.
#[derive(Default)]
struct CopyState {
    /// When the latest copy was made, while the button says so.
    at: Option<Instant>,
    /// When the button began or stopped saying so, for its crossfade.
    edge: Option<Instant>,
}

/// The Copy button of a code block or quote, `kind`, of `text`, saying
/// "Copied" while `shown`: `copied` holds when it last copied, for
/// [`CodeCopy::copied_for`].
fn copy_button(
    look: &CodeCopy,
    kind: &'static str,
    shown: bool,
    since: Option<Instant>,
    copied: Entity<CopyState>,
    text: SharedString,
    group: &SharedString,
) -> gpui::Stateful<Div> {
    let label = SharedString::from(if shown {
        "Copied".to_owned()
    } else {
        format!("Copy {kind}")
    });
    let (hover_color, copied_for) = (look.hover_color, look.copied_for);
    div()
        .id(SharedString::from(format!("copy-{kind}")))
        .debug_selector(move || {
            if shown {
                format!("{kind}-copied")
            } else {
                format!("copy-{kind}")
            }
        })
        .group(group.clone())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(look.height)
        .rounded(look.radius)
        .cursor_pointer()
        .when(!shown, |d| d.hover(|s| s.bg(look.hover_background)))
        .child(chasm_ui::fade::crossfade(
            format!("{group}-glyph"),
            look.icon_size,
            svg()
                .path(look.icon.clone())
                .size(look.icon_size)
                .flex_none()
                .text_color(look.color)
                .group_hover(group.clone(), |s| s.text_color(hover_color)),
            svg()
                .path(look.copied_icon.clone())
                .size(look.icon_size)
                .flex_none()
                .text_color(look.copied_color),
            shown,
            since,
        ))
        .tooltip_beside(move |_, cx| {
            chasm_ui::tip::labelled(label.clone(), None::<SharedString>, cx)
        })
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string(text.to_string()),
            );
            let at = Instant::now();
            copied.update(cx, |c, cx| {
                if c.at.is_none() {
                    c.edge = Some(at);
                }
                c.at = Some(at);
                cx.notify();
            });
            let copied = copied.clone();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(copied_for).await;
                copied.update(cx, |c, cx| {
                    // A later copy keeps it for its own time.
                    if c.at == Some(at) {
                        c.at = None;
                        c.edge = Some(Instant::now());
                        cx.notify();
                    }
                });
            })
            .detach();
        })
}

/// O(1) content fingerprint for a table, shared across all virtualized rows of
/// the same table so they share choices, metrics, and horizontal scroll state.
fn table_content_key(table: &Table) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    table.alignments.hash(&mut hasher);
    table.header.hash(&mut hasher);
    table.rows.len().hash(&mut hasher);
    if let Some(first) = table.rows.first() {
        first.hash(&mut hasher);
    }
    hasher.finish()
}

/// Keeps an [`InlineText`]'s `Rc<[Segment]>` across frames while the segments'
/// content and styling match, so [`InlineText::keep_shape`] skips text shaping
/// and line breaking on redraws.
struct CachedText {
    at: usize,
    segments: Vec<Segment>,
    select: Option<Select>,
    trailing: Option<Trailing>,
    fade: Option<Fade>,
}

impl gpui::Element for CachedText {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::named_usize("cached-text", self.at))
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (gpui::LayoutId, AnyElement) {
        let id = id.expect("cached-text has an id");
        let segments = window.with_element_state(id, |last: Option<Rc<[Segment]>>, _| {
            let kept = match last {
                Some(prev) if same_segments(&prev, &self.segments) => {
                    #[cfg(test)]
                    tests::PROSE_REUSES.with(|n| n.set(n.get() + 1));
                    prev
                }
                _ => Rc::from(std::mem::take(&mut self.segments)),
            };
            (kept.clone(), kept)
        });
        let mut text = InlineText::new(segments)
            .keep_shape()
            .selectable(self.select.take())
            .trailing(self.trailing.take())
            .fade(self.fade.take())
            .into_any_element();
        (text.request_layout(window, cx), text)
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        text: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        text.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        text: &mut AnyElement,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        text.paint(window, cx);
    }
}

fn same_segments(a: &[Segment], b: &[Segment]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).all(|(x, y)| {
        x.text == y.text
            && x.hidden == y.hidden
            && x.family == y.family
            && x.features == y.features
            && x.weight == y.weight
            && x.italic == y.italic
            && x.scale.map(f32::to_bits) == y.scale.map(f32::to_bits)
            && x.rise.to_bits() == y.rise.to_bits()
            && x.color == y.color
            && x.strike == y.strike
            && x.underline == y.underline
            && same_chip(&x.chip, &y.chip)
            && same_link(&x.link, &y.link)
    })
}

fn same_chip(a: &Option<Chip>, b: &Option<Chip>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.background == y.background
                && x.border == y.border
                && x.radius == y.radius
                && x.pad_x == y.pad_x
                && x.pad_top == y.pad_top
                && x.pad_bottom == y.pad_bottom
                && x.joins_next == y.joins_next
                && match (&x.icon, &y.icon) {
                    (None, None) => true,
                    (Some(ix), Some(iy)) => {
                        ix.path == iy.path
                            && ix.size == iy.size
                            && ix.gap == iy.gap
                            && ix.color == iy.color
                    }
                    _ => false,
                }
        }
        _ => false,
    }
}

fn same_link(a: &Option<Link>, b: &Option<Link>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Link::Url(x)), Some(Link::Url(y))) => x == y,
        (Some(Link::Action(x)), Some(Link::Action(y))) => {
            x.target == y.target && x.shift == y.shift
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::is_openable;

    use gpui::{ParentElement as _, Styled as _};

    /// The chat's look, with the buttons on code but Run.
    fn look() -> super::MarkupStyle {
        let mut style = super::MarkupStyle::github(true);
        style.code_header = Some(super::CodeHeader {
            height: gpui::px(26.),
            padding_x: gpui::px(14.),
            text_size: gpui::px(11.),
            color: gpui::black(),
        });
        style.code_copy = Some(super::CodeCopy {
            icon: "copy.svg".into(),
            wrap_icon: "wrap.svg".into(),
            copied_icon: "check.svg".into(),
            icon_size: gpui::px(12.),
            height: gpui::px(20.),
            radius: gpui::px(5.),
            inset: gpui::px(5.),
            color: gpui::black(),
            hover_color: gpui::black(),
            hover_background: gpui::white(),
            copied_color: gpui::black(),
            copied_for: std::time::Duration::from_millis(1500),
        });
        style.quote_copy = true;
        style
    }

    /// A body of `markdown` in the chat's look, with a Copy button.
    struct Body(markup::Document, gpui::Pixels);

    impl gpui::Render for Body {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let style = look();
            gpui::div()
                .w(self.1)
                .child(super::render(&self.0, &style, "body", None))
        }
    }

    #[gpui::test]
    fn a_code_blocks_copy_button_copies_its_code_and_says_so(cx: &mut gpui::TestAppContext) {
        let doc = markup::github::parse_prompt(
            "Run:\n\n```sh\nssh -t cachy 'sudo poweroff'\n\n \t\n```\n",
        );
        let (_, mut cx) = cx.add_window_view(|_, _| Body(doc, gpui::px(600.)));
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        let button = cx.debug_bounds("copy-code").expect("a Copy button");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.run_until_parked_with_frame();
        assert_eq!(
            cx.read(|cx| cx.read_clipboard(gpui::ClipboardKind::Standard))
                .and_then(|c| c.text())
                .as_deref(),
            Some("ssh -t cachy 'sudo poweroff'\n\n \t")
        );
        assert!(cx.debug_bounds("code-copied").is_some());
        cx.advance_clock(std::time::Duration::from_millis(1600));
        cx.run_until_parked_with_frame();
        assert!(cx.debug_bounds("copy-code").is_some());
        assert!(cx.debug_bounds("code-copied").is_none());
    }

    #[gpui::test]
    fn diff_blocks_start_wrapped_and_unwrap_independently_while_other_code_stays_unwrapped(
        cx: &mut gpui::TestAppContext,
    ) {
        let diff_text = "-Chasm runs the coding agent CLIs (**Claude Code**, **Codex**).\n\
                         +Chasm runs the coding agent CLIs (Claude Code, Codex).";
        let md = format!("```rust\nlet x = 1;\n```\n\n```diff\n{diff_text}\n```");
        let doc = markup::github::parse_reply(&md);
        let (_, mut cx) = cx.add_window_view(|_, _| Body(doc, gpui::px(400.)));
        let cx = &mut cx;
        cx.run_until_parked_with_frame();

        // The rust block starts unwrapped and the diff block starts wrapped.
        assert!(cx.debug_bounds("scrollable-code").is_some());
        assert!(cx.debug_bounds("wrapped-code").is_some());
        assert!(cx.debug_bounds("wrap-code").is_some());
        assert!(cx.debug_bounds("unwrap-code").is_some());

        // Copy button on the diff block (last) copies its exact text.
        let copy = cx.debug_bounds("copy-code").expect("a Copy button");
        cx.simulate_click(copy.center(), gpui::Modifiers::none());
        cx.run_until_parked_with_frame();
        assert_eq!(
            cx.read(|cx| cx.read_clipboard(gpui::ClipboardKind::Standard))
                .and_then(|c| c.text())
                .as_deref(),
            Some(diff_text)
        );

        // Clicking the diff block's wrap button unwraps it; the rust block stays unwrapped.
        let unwrap = cx.debug_bounds("unwrap-code").expect("an Unwrap button");
        cx.simulate_click(unwrap.center(), gpui::Modifiers::none());
        cx.run_until_parked_with_frame();
        assert!(cx.debug_bounds("wrapped-code").is_none());
        assert!(cx.debug_bounds("unwrap-code").is_none());
    }

    /// Its buttons fit in a narrow body, Copy and Wrap where they are on
    /// other blocks, and a click runs the commands alone.
    #[gpui::test]
    fn a_block_of_commands_runs_at_a_click(cx: &mut gpui::TestAppContext) {
        struct Commands(std::rc::Rc<std::cell::RefCell<Vec<String>>>);
        impl gpui::Render for Commands {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                let ran = self.0.clone();
                let mut style = look();
                style.code_run = Some(super::CodeRun {
                    icon: "play.svg".into(),
                    run: std::rc::Rc::new(move |command, _, _| {
                        ran.borrow_mut().push(command.to_owned())
                    }),
                });
                let doc = markup::github::parse_reply("```shell-session\n$ ls  # all\na b\n```");
                gpui::div()
                    .w(gpui::px(130.))
                    .child(super::render(&doc, &style, "body", None))
            }
        }
        let ran = std::rc::Rc::default();
        let (_, mut cx) = cx.add_window_view(|_, _| Commands(std::rc::Rc::clone(&ran)));
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        let run = cx.debug_bounds("run-code").unwrap();
        let wrap = cx.debug_bounds("wrap-code").unwrap();
        let copy = cx.debug_bounds("copy-code").unwrap();
        assert!(run.right() <= wrap.left() && wrap.right() <= copy.left());
        assert!(run.left() >= gpui::px(0.) && copy.right() <= gpui::px(130.));
        cx.simulate_click(run.center(), gpui::Modifiers::none());
        assert_eq!(*ran.borrow(), ["ls"]);
    }

    #[gpui::test]
    fn a_right_click_in_a_quote_notes_its_markdown(cx: &mut gpui::TestAppContext) {
        let doc = markup::github::parse("before\n\n> - one\n> - two\n");
        let (_, mut cx) = cx.add_window_view(|_, _| Body(doc, gpui::px(600.)));
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        let quote = cx.debug_bounds("quote").expect("a quote");
        let at = quote.center();
        cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked_with_frame();
        let noted = cx.update(|_, cx| super::pressed_quote(at, cx));
        assert_eq!(noted.as_deref(), Some("- one\n- two"));
        let elsewhere = cx.update(|_, cx| super::pressed_quote(quote.origin, cx));
        assert_eq!(elsewhere, None);
    }

    /// A body whose tables fit a column in a pane, as a chat's replies do.
    #[test]
    fn lists_paragraph_texts_as_they_read() {
        use super::{Part, doc_texts, ends_in_text, part_texts};
        let doc = markup::github::parse(
            "# Some **bold** title\n\n- one `code`\n- [two](https://x.y)\n\n  > quoted\n\n\
             ```rust\nfn a() {}\n```\n\n| a | b |\n|---|---|\n| c | d |\n\n---\n",
        );
        assert_eq!(
            doc_texts(&doc),
            [
                "Some bold title",
                "one code",
                "two",
                "quoted",
                "fn a() {}",
                "a",
                "b",
                "c",
                "d"
            ]
        );
        assert_eq!(part_texts(&doc.blocks[1], Part::Item(1)), ["two", "quoted"]);
        assert!(ends_in_text(&doc.blocks[1], Part::Item(0)));
        assert!(ends_in_text(&doc.blocks[3], Part::Block));
        assert!(!ends_in_text(doc.blocks.last().unwrap(), Part::Block));
    }

    #[test]
    fn links_what_cites_a_file_and_keeps_the_text() {
        use chasm_ui::inline_text::{Link, LinkAction};
        let mut style = super::MarkupStyle::github(true);
        style.file_links = Some(std::rc::Rc::new(|text: &str, plain: bool| {
            let cite = markup::file_links::parse(text, plain)?;
            ["src/a.rs", "justfile"]
                .contains(&cite.path.as_str())
                .then(|| {
                    Link::Action(std::rc::Rc::new(LinkAction {
                        shift: false,
                        target: cite.path.into(),
                        open: Box::new(|_, _| {}),
                        tooltip: Box::new(|_, _| unreachable!()),
                        menu: None,
                    }))
                })
        }));
        style.explicit_link = Some(std::rc::Rc::new(|target| match target {
            "docs/plan.md" => Some(Link::Url("file:///docs/plan.md".into())),
            "src/missing.rs" => None,
            _ => panic!("unexpected fallback for {target}"),
        }));
        style.link_underline = true;
        let text = "See src/a.rs:4, src/b.rs and `justfile` or [it](src/a.rs#L2), \
                    [missing](src/missing.rs), [web](https://x.y) 🎉. \
                    docs/plan.md and `docs/plan.md` or [Plan](docs/plan.md)";
        let doc = markup::github::parse(text);
        let markup::Block::Paragraph(spans) = &doc.blocks[0] else {
            panic!("a paragraph");
        };
        let (segments, _) = super::Renderer::new(&style, None).segments(spans);
        let missing = segments.iter().find(|s| s.text == "missing").unwrap();
        assert!(missing.color.is_none() && !missing.underline);
        let plan = segments.iter().find(|s| s.text == "Plan").unwrap();
        assert_eq!(plan.color, Some(style.link_color));
        assert!(plan.underline);
        let linked: Vec<(&str, Option<&str>)> = segments
            .iter()
            .filter_map(|s| {
                let target = match s.link.as_ref()? {
                    Link::Url(_) => None,
                    Link::Action(action) => Some(action.target.as_ref()),
                };
                Some((s.text.as_ref(), target))
            })
            .collect();
        assert_eq!(
            linked,
            [
                ("src/a.rs:4", Some("src/a.rs")),
                ("justfile", Some("justfile")),
                ("it", Some("src/a.rs")),
                ("web", None),
                ("Plan", None),
            ]
        );
        let joined: String = segments.iter().map(|s| s.text.as_ref()).collect();
        let (plain, _) =
            super::Renderer::new(&super::MarkupStyle::github(true), None).segments(spans);
        assert_eq!(
            joined,
            plain.iter().map(|s| s.text.as_ref()).collect::<String>()
        );
    }

    /// A link with a card keeps its text, linked, unless it is alone in
    /// its paragraph; a run of spans under one link has one card, labelled
    /// with the whole run; an image with a card shows it for its alt text.
    #[test]
    fn cards_go_under_their_links() {
        use chasm_ui::inline_text::{Link, LinkAction};
        let mut style = super::MarkupStyle::github(true);
        let labels = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        style.link_card = Some({
            let labels = labels.clone();
            std::rc::Rc::new(move |target: &str, text: &str, _| {
                target.ends_with(".mp4").then(|| {
                    labels.borrow_mut().push(text.to_owned());
                    let render: super::RenderPreview = Box::new(|_, _| None);
                    let link = Link::Action(std::rc::Rc::new(LinkAction {
                        shift: false,
                        target: target.to_owned().into(),
                        open: Box::new(|_, _| {}),
                        tooltip: Box::new(|_, _| unreachable!()),
                        menu: None,
                    }));
                    (render, link)
                })
            })
        });
        let cards = |markdown: &str| {
            let doc = markup::github::parse(markdown);
            let markup::Block::Paragraph(spans) = &doc.blocks[0] else {
                panic!("a paragraph");
            };
            let (segments, images) = super::Renderer::new(&style, None).segments(spans);
            let linked: Vec<String> = segments
                .iter()
                .filter(|s| matches!(&s.link, Some(Link::Action(a)) if a.target.ends_with(".mp4")))
                .map(|s| s.text.to_string())
                .collect();
            let kept: Vec<(usize, bool)> = images.iter().map(|i| (i.segment, i.keep)).collect();
            (linked, kept, labels.take())
        };
        assert_eq!(
            cards("[Watch **the** run](/a.mp4) — 33 seconds, [notes](/a.md)."),
            (
                vec!["Watch ".into(), "the".into(), " run".into()],
                vec![(0, true)],
                vec!["Watch the run".into()]
            )
        );
        assert_eq!(
            cards("[Watch the run](/a.mp4)"),
            (
                vec!["Watch the run".into()],
                vec![(0, false)],
                vec!["Watch the run".into()]
            )
        );
        assert_eq!(
            cards("See ![The run](/a.mp4)"),
            (
                vec!["The run".into()],
                vec![(1, false)],
                vec!["The run".into()]
            )
        );
        assert_eq!(cards("[Plan](/a.md)"), (vec![], vec![], vec![]));
    }

    #[test]
    fn opens_only_web_and_mail_links() {
        assert!(is_openable("https://example.com"));
        assert!(is_openable("HTTP://example.com"));
        assert!(is_openable("mailto:a@example.com"));
        assert!(!is_openable("file:///etc/hosts"));
        assert!(!is_openable("javascript:alert(1)"));
        assert!(!is_openable("docs/design.md"));
        assert!(!is_openable("#section"));
        assert!(!is_openable("ht"));
    }

    #[test]
    fn table_rows_split_into_virtualized_parts_with_matching_leaves() {
        let mut md = String::from("| Col A | Col B | Col C |\n| --- | --- | --- |\n");
        for i in 1..=60 {
            md.push_str(&format!("| row {i} | val {i} | note {i} |\n"));
        }
        let doc = markup::github::parse(&md);
        assert_eq!(doc.blocks.len(), 1);
        let parts = super::parts(&doc.blocks[0]);
        assert_eq!(parts.len(), 61);
        assert_eq!(parts[0], super::Part::TableRow(0));
        assert_eq!(parts[60], super::Part::TableRow(60));
        let all_from_parts: Vec<String> = parts
            .iter()
            .flat_map(|p| super::part_texts(&doc.blocks[0], *p))
            .collect();
        assert_eq!(all_from_parts, super::doc_texts(&doc));
    }

    thread_local! {
        pub(super) static PROSE_REUSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[gpui::test]
    fn prose_reuses_shaped_segments_across_redraws(cx: &mut gpui::TestAppContext) {
        use std::cell::Cell;
        use std::rc::Rc;

        struct View {
            doc: markup::Document,
            style: super::MarkupStyle,
            renders: Rc<Cell<usize>>,
        }
        impl gpui::Render for View {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                self.renders.set(self.renders.get() + 1);
                super::render(&self.doc, &self.style, "prose-cache", None)
            }
        }
        PROSE_REUSES.with(|n| n.set(0));
        let renders = Rc::new(Cell::new(0));
        let (view, mut cx) = cx.add_window_view(|_, _| View {
            doc: markup::github::parse("Hello **world** with `code` and a [link](https://x.y)."),
            style: super::MarkupStyle::github(true),
            renders: renders.clone(),
        });
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        assert_eq!(renders.get(), 1);
        assert_eq!(PROSE_REUSES.with(Cell::get), 0);
        // Redrawing unchanged prose reuses the kept Rc<[Segment]> on every frame.
        for _ in 0..5 {
            view.update(cx, |_, cx| cx.notify());
            cx.run_until_parked_with_frame();
        }
        assert_eq!(renders.get(), 6);
        assert_eq!(PROSE_REUSES.with(Cell::get), 5);
        // Changing the text invalidates the kept Rc<[Segment]> and does not reuse.
        view.update(cx, |v, cx| {
            v.doc = markup::github::parse("Updated **text**.");
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(PROSE_REUSES.with(Cell::get), 5);
    }
}
