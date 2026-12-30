//! The editor entity: actions, mouse handling, native text input and the
//! public API.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Action, AnyElement, App, Bounds, ClipboardItem, Context, CursorStyle, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, Font, Hsla, KeyBinding, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, SharedString, UTF16Selection, Window,
    actions, anchored, deferred, div, font, prelude::*, px, rgb, rgba,
};

type PasteHandler = Rc<dyn Fn(&mut ClipboardItem, &mut Window, &mut App) -> bool>;

/// What the next paste reads instead of the system clipboard, once: a
/// test or a dev-control client pastes through it without touching the
/// user's clipboard.
#[derive(Default)]
pub struct ClipboardOverride(pub Option<ClipboardItem>);

impl gpui::Global for ClipboardOverride {}

/// The clipboard as a paste reads it: [`ClipboardOverride`]'s item if set.
fn peek_clipboard(cx: &App) -> Option<ClipboardItem> {
    cx.try_global::<ClipboardOverride>()
        .and_then(|o| o.0.clone())
        .or_else(|| cx.read_clipboard(gpui::ClipboardKind::Standard))
}

/// What a paste reads, taking [`ClipboardOverride`]'s item.
pub fn take_clipboard(cx: &mut App) -> Option<ClipboardItem> {
    cx.try_global::<ClipboardOverride>()
        .is_some_and(|o| o.0.is_some())
        .then(|| cx.global_mut::<ClipboardOverride>().0.take())
        .flatten()
        .or_else(|| cx.read_clipboard(gpui::ClipboardKind::Standard))
}

/// Monotonic token tracking the latest in-app PRIMARY selection so an
/// asynchronous scrollback copy never overwrites a newer selection.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[derive(Default)]
struct PrimaryGeneration(u64);

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl gpui::Global for PrimaryGeneration {}

/// Reads non-empty text from the Linux/FreeBSD PRIMARY selection.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn read_primary_text(cx: &App) -> Option<String> {
    cx.read_clipboard(gpui::ClipboardKind::Primary)
        .and_then(|item| item.text())
        .filter(|text| !text.is_empty())
}

/// Reserves a PRIMARY selection generation for a selection finishing now.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn reserve_primary_generation(cx: &mut App) -> u64 {
    let state = cx.default_global::<PrimaryGeneration>();
    state.0 = state.0.wrapping_add(1);
    state.0
}

/// Writes non-empty `text` to the Linux/FreeBSD PRIMARY selection.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn write_primary_text(cx: &mut App, text: impl Into<String>) {
    let text = text.into();
    if !text.is_empty() {
        let _ = reserve_primary_generation(cx);
        cx.write_clipboard(
            gpui::ClipboardKind::Primary,
            ClipboardItem::new_string(text),
        );
    }
}

/// Writes non-empty `text` to PRIMARY only if `generation` is still the latest
/// reserved in-app PRIMARY selection.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn write_primary_text_if_current(cx: &mut App, generation: u64, text: impl Into<String>) {
    let text = text.into();
    if !text.is_empty() && cx.default_global::<PrimaryGeneration>().0 == generation {
        cx.write_clipboard(
            gpui::ClipboardKind::Primary,
            ClipboardItem::new_string(text),
        );
    }
}
use crate::buffer::{
    Affinity, Buffer, Edits, Selection, normalize_line_endings, offset_from_utf16, offset_to_utf16,
};
use crate::chips::{self, Chip};
use crate::element::{EditorElement, Layout, MeasureCache};
use crate::movement::RowGeometry;
use crate::movement::{Granularity, drag_selection, is_word};

actions!(
    editor,
    [
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToLineStart,
        DeleteToLineEnd,
        Newline,
        Tab,
        Indent,
        Outdent,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        LineStart,
        LineEnd,
        SelectLineStart,
        SelectLineEnd,
        DocumentStart,
        DocumentEnd,
        SelectDocumentStart,
        SelectDocumentEnd,
        PageUp,
        PageDown,
        SelectAll,
        Copy,
        Cut,
        Paste,
        PasteAsText,
        Undo,
        Redo,
        ShowCharacterPalette,
        DismissMenu,
    ]
);

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
actions!(editor, [PastePrimary]);

const KEY_CONTEXT: &str = "Editor";
/// Binds the platform text-editing shortcuts. Call once at startup.
pub fn init(cx: &mut App) {
    cx.bind_keys(bindings());
}

/// What the editor does on `key`, for a binding over the editor to give the
/// key back with; `None` if the editor leaves it alone.
pub fn action_for(key: &gpui::Keystroke) -> Option<Box<dyn Action>> {
    bindings()
        .into_iter()
        .find(|b| match b.keystrokes() {
            [k] => k.inner().modifiers == key.modifiers && k.inner().key == key.key,
            _ => false,
        })
        .map(|b| b.action().boxed_clone())
}

#[cfg(target_os = "macos")]
fn bindings() -> Vec<KeyBinding> {
    let ctx = Some(KEY_CONTEXT);
    vec![
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("shift-backspace", Backspace, ctx),
        KeyBinding::new("ctrl-h", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("ctrl-d", Delete, ctx),
        KeyBinding::new("alt-backspace", DeleteWordLeft, ctx),
        KeyBinding::new("alt-delete", DeleteWordRight, ctx),
        KeyBinding::new("cmd-backspace", DeleteToLineStart, ctx),
        KeyBinding::new("cmd-delete", DeleteToLineEnd, ctx),
        KeyBinding::new("ctrl-k", DeleteToLineEnd, ctx),
        KeyBinding::new("enter", Newline, ctx),
        KeyBinding::new("shift-enter", Newline, ctx),
        KeyBinding::new("tab", Tab, ctx),
        KeyBinding::new("shift-tab", Outdent, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("ctrl-b", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("ctrl-f", Right, ctx),
        KeyBinding::new("up", Up, ctx),
        KeyBinding::new("ctrl-p", Up, ctx),
        KeyBinding::new("down", Down, ctx),
        KeyBinding::new("ctrl-n", Down, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("shift-up", SelectUp, ctx),
        KeyBinding::new("shift-down", SelectDown, ctx),
        KeyBinding::new("alt-left", WordLeft, ctx),
        KeyBinding::new("alt-right", WordRight, ctx),
        KeyBinding::new("alt-shift-left", SelectWordLeft, ctx),
        KeyBinding::new("alt-shift-right", SelectWordRight, ctx),
        KeyBinding::new("cmd-left", LineStart, ctx),
        KeyBinding::new("home", LineStart, ctx),
        KeyBinding::new("ctrl-a", LineStart, ctx),
        KeyBinding::new("cmd-right", LineEnd, ctx),
        KeyBinding::new("end", LineEnd, ctx),
        KeyBinding::new("ctrl-e", LineEnd, ctx),
        KeyBinding::new("ctrl-shift-a", SelectLineStart, ctx),
        KeyBinding::new("ctrl-shift-e", SelectLineEnd, ctx),
        KeyBinding::new("cmd-shift-left", SelectLineStart, ctx),
        KeyBinding::new("shift-home", SelectLineStart, ctx),
        KeyBinding::new("cmd-shift-right", SelectLineEnd, ctx),
        KeyBinding::new("shift-end", SelectLineEnd, ctx),
        KeyBinding::new("cmd-up", DocumentStart, ctx),
        KeyBinding::new("cmd-down", DocumentEnd, ctx),
        KeyBinding::new("cmd-shift-up", SelectDocumentStart, ctx),
        KeyBinding::new("cmd-shift-down", SelectDocumentEnd, ctx),
        KeyBinding::new("pageup", PageUp, ctx),
        KeyBinding::new("pagedown", PageDown, ctx),
        KeyBinding::new("cmd-]", Indent, ctx),
        KeyBinding::new("cmd-[", Outdent, ctx),
        KeyBinding::new("cmd-a", SelectAll, ctx),
        KeyBinding::new("cmd-c", Copy, ctx),
        KeyBinding::new("cmd-x", Cut, ctx),
        KeyBinding::new("cmd-v", Paste, ctx),
        KeyBinding::new("cmd-shift-v", PasteAsText, ctx),
        // Without a context, so the host can undo from outside an editor.
        KeyBinding::new("cmd-z", Undo, None),
        KeyBinding::new("cmd-shift-z", Redo, None),
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, ctx),
        KeyBinding::new("escape", DismissMenu, ctx),
    ]
}

/// Linux and Windows share Ctrl-based bindings.
#[cfg(not(target_os = "macos"))]
fn bindings() -> Vec<KeyBinding> {
    ctrl_bindings()
}

#[cfg(not(target_os = "macos"))]
fn ctrl_bindings() -> Vec<KeyBinding> {
    let ctx = Some(KEY_CONTEXT);
    vec![
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("shift-backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("ctrl-backspace", DeleteWordLeft, ctx),
        KeyBinding::new("ctrl-delete", DeleteWordRight, ctx),
        KeyBinding::new("enter", Newline, ctx),
        KeyBinding::new("shift-enter", Newline, ctx),
        KeyBinding::new("tab", Tab, ctx),
        KeyBinding::new("shift-tab", Outdent, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("up", Up, ctx),
        KeyBinding::new("down", Down, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("shift-up", SelectUp, ctx),
        KeyBinding::new("shift-down", SelectDown, ctx),
        KeyBinding::new("ctrl-left", WordLeft, ctx),
        KeyBinding::new("ctrl-right", WordRight, ctx),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, ctx),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, ctx),
        KeyBinding::new("home", LineStart, ctx),
        KeyBinding::new("end", LineEnd, ctx),
        KeyBinding::new("shift-home", SelectLineStart, ctx),
        KeyBinding::new("shift-end", SelectLineEnd, ctx),
        KeyBinding::new("ctrl-home", DocumentStart, ctx),
        KeyBinding::new("ctrl-end", DocumentEnd, ctx),
        KeyBinding::new("ctrl-shift-home", SelectDocumentStart, ctx),
        KeyBinding::new("ctrl-shift-end", SelectDocumentEnd, ctx),
        KeyBinding::new("pageup", PageUp, ctx),
        KeyBinding::new("pagedown", PageDown, ctx),
        KeyBinding::new("ctrl-]", Indent, ctx),
        KeyBinding::new("ctrl-[", Outdent, ctx),
        KeyBinding::new("ctrl-a", SelectAll, ctx),
        KeyBinding::new("ctrl-c", Copy, ctx),
        KeyBinding::new("ctrl-x", Cut, ctx),
        KeyBinding::new("ctrl-v", Paste, ctx),
        KeyBinding::new("ctrl-shift-v", PasteAsText, ctx),
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        KeyBinding::new("shift-insert", PastePrimary, ctx),
        // A terminal needs Ctrl+Z for suspend and Ctrl+Y for yank.
        KeyBinding::new("ctrl-z", Undo, ctx),
        KeyBinding::new("ctrl-shift-z", Redo, ctx),
        KeyBinding::new("ctrl-y", Redo, ctx),
        KeyBinding::new("escape", DismissMenu, ctx),
    ]
}

/// One item of the editor's context menu; `action: None` is a separator.
pub struct ContextMenuItem {
    pub label: SharedString,
    pub action: Option<Box<dyn Action>>,
    pub enabled: bool,
}

/// Draws the context menu's panel from its items. Picking an item should
/// dispatch its action, which reaches the editor since it has focus.
pub type ContextMenuRenderer =
    Rc<dyn Fn(Vec<ContextMenuItem>, &mut Window, &mut App) -> AnyElement>;

/// Whether a chip, by its text, has the host's menu.
type ChipHasMenu = Box<dyn Fn(&str) -> bool>;

/// Emitted after the change it describes has been applied.
#[derive(Clone, Debug, PartialEq)]
pub enum EditorEvent {
    /// The text changed.
    Edited,
    /// IME composition started or ended, possibly without an edit.
    CompositionChanged,
    /// The selected byte range changed, including to or from empty.
    SelectionChanged(Range<usize>),
    /// The extra selections changed; see [`Editor::extra_selections`].
    ExtraSelectionsChanged,
    /// A plain click on a chip in the editable text.
    ChipClicked(Range<usize>),
    /// A right-click on a chip, at a point in window coordinates, with
    /// [`Editor::set_chip_menus`] on.
    ChipMenu(Range<usize>, Point<Pixels>),
    /// An edit [`Editor::paste_text_marked`] made was undone, by its mark.
    Undone(u64),
    /// An edit [`Editor::paste_text_marked`] made was redone, by its mark.
    Redone(u64),
}

/// Fonts, colours and metrics. The default is the light draft editor.
#[derive(Clone, PartialEq)]
pub struct EditorStyle {
    pub font: Font,
    pub font_size: Pixels,
    pub line_height: Pixels,
    pub padding_x: Pixels,
    pub padding_top: Pixels,
    pub padding_bottom: Pixels,
    pub text: Hsla,
    /// The color of all text while read-only. Without one, text keeps its
    /// usual colors, faded.
    pub read_only_text: Option<Hsla>,
    pub faint: Hsla,
    pub caret: Hsla,
    pub selection: Hsla,
    pub inactive_selection: Hsla,
    /// Size the editor to its text, up to the available width, instead of
    /// filling its parent and scrolling. Scroll events then pass through to
    /// what contains it.
    pub fit_content: bool,
    /// Fill the parent's width and grow with the text, from the first number
    /// of rows to the second, scrolling past that.
    pub grow_rows: Option<(usize, usize)>,
}

impl EditorStyle {
    /// The style as an editor in `window` draws it: its line height on
    /// whole device pixels, as GPUI's own text has it. A field then sits
    /// in a row just as a label of its size does, their text on one
    /// baseline at every text size.
    pub fn snapped(&self, window: &Window) -> Self {
        Self {
            line_height: window.pixel_snap(self.line_height),
            ..self.clone()
        }
    }
}

impl Default for EditorStyle {
    fn default() -> Self {
        Self {
            // gpui doesn't resolve "SF Mono" on macOS.
            font: font(crate::platform::mono()),
            font_size: px(12.5),
            line_height: px(12.5 * 1.65),
            padding_x: px(24.),
            padding_top: px(20.),
            padding_bottom: px(40.),
            text: rgb(0x2a2a2e).into(),
            read_only_text: None,
            faint: rgba(0x3c3c4373).into(),
            caret: rgb(0x0a6cf5).into(),
            selection: rgb(0xb3d4ff).into(),
            inactive_selection: rgb(0xdcdce0).into(),
            fit_content: false,
            grow_rows: None,
        }
    }
}

pub struct Editor {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) style: EditorStyle,
    pub(crate) buffer: Buffer,
    pub(crate) read_only: bool,
    /// See [`Editor::continue_lists`].
    continues_lists: bool,
    pub(crate) scroll_y: Pixels,
    /// Set when the caret moved, so the next layout scrolls it into view.
    pub(crate) autoscroll: bool,
    /// The last painted layout; may be a revision behind the buffer.
    pub(crate) layout: Option<Rc<Layout>>,
    /// Cached text measurements shared between `request_layout` (`wrapped_rows`
    /// / `fit_size`) and `prepaint`, so unchanged frames and flex probes do not
    /// reshape the buffer.
    pub(crate) measure_cache: RefCell<MeasureCache>,
    /// A mouse drag selection is in progress.
    selecting: bool,
    /// A plain click that focuses the editor selects all of its text;
    /// see [`Editor::set_select_all_on_focus_click`].
    select_all_on_focus_click: bool,
    /// Whether a right-click on a chip, by its text, asks the host for
    /// its menu; see [`Editor::set_chip_menus`].
    chip_menus: Option<ChipHasMenu>,
    /// The press under way focused the editor, so its release selects
    /// all unless it dragged out a selection first.
    focusing_press: bool,
    /// The chip and its bounds when a single press began.
    pressed_chip: Option<(Range<usize>, Bounds<Pixels>)>,
    /// What the drag selects by, and the unit it started on.
    drag: (Granularity, Range<usize>),
    /// Where the dragging pointer last was, in window coordinates.
    drag_pointer: Point<Pixels>,
    /// Set while a drag is held above or below the visible text, which
    /// keeps scrolling and selecting toward the pointer.
    drag_scrolling: bool,
    /// Ranges selected besides the selection, in document order; see
    /// [`Editor::extra_selections`].
    extra_selections: Vec<Range<usize>>,
    /// What the last events reported, to emit only real changes.
    reported_revision: u64,
    reported_composing: bool,
    reported_selection: Range<usize>,
    reported_extra_selections: Vec<Range<usize>>,
    /// Whether the blinking caret is in its visible phase.
    pub(crate) caret_on: bool,
    /// Set by each paint of the focused editor; the blink stops when a
    /// period passes without one.
    painted_focused: bool,
    blinking: bool,
    /// Bumped when the caret moves or the text changes, which ends the
    /// running blink so the caret stays solid while the user types.
    blink_epoch: u64,
    /// Where the open context menu was requested, in window coordinates.
    context_menu: Option<Point<Pixels>>,
    /// Sees each paste first; see [`Editor::set_paste_handler`].
    paste_handler: Option<PasteHandler>,
    menu_renderer: Option<ContextMenuRenderer>,
    pub(crate) decorations: Option<Decorations>,
    /// Ranges drawn in a color and a heavier weight; see
    /// [`Editor::set_emphasis`].
    pub(crate) emphasis: Option<Decorations>,
    chips: Option<Chips>,
    /// How chips are kept apart from the text; see
    /// [`Editor::set_chip_spacing`].
    chip_spacing: Option<ChipSpacing>,
    /// Where the held chips are, followed through edits until the host
    /// sets the chips again.
    held: Vec<Range<usize>>,
    /// Held chips in the text just pasted.
    pasted_chips: Vec<Range<usize>>,
    /// The text was edited and its chips aren't spaced since.
    unspaced: bool,
    /// Changes to chips or emphasis can reshape lines without editing text.
    pub(crate) shaping_epoch: u64,
    /// Builds a chip's tooltip from its text.
    chip_tip: Option<ChipTip>,
    /// Where the caret was when changes were last reported.
    reported_head: usize,
    /// Text the next layout scrolls into view.
    pub(crate) reveal: Option<Range<usize>>,
    /// Placeholder text drawn in `style.faint` when empty and not composing.
    pub(crate) placeholder: Option<SharedString>,
}

/// Builds the view of a chip's tooltip from its text and the chip's
/// bounds on the row the pointer is on, in window coordinates.
pub type ChipTip = Rc<dyn Fn(SharedString, Bounds<Pixels>, &mut Window, &mut App) -> gpui::AnyView>;

/// What the host knows of the text its chips stand for; see
/// [`Editor::set_chip_spacing`].
struct ChipSpacing {
    gaps: Box<ChipGaps>,
    pasted: Box<ChipsInText>,
}

/// Where a text needs a space, for the chips at the ranges given.
type ChipGaps = dyn Fn(&str, &[Range<usize>]) -> Vec<usize>;
/// Where a text has chips.
type ChipsInText = dyn Fn(&str) -> Vec<Range<usize>>;

/// The last text copied from an editor with held chips in it, and where
/// they are in it.
struct CopiedChips {
    text: String,
    chips: Vec<Range<usize>>,
}

impl gpui::Global for CopiedChips {}

/// Ranges of the text shown as chips; see [`Editor::set_chips`].
pub(crate) struct Chips {
    pub(crate) list: Vec<Chip>,
    /// The buffer revision the chips are for; they show only on it.
    revision: u64,
}

/// Pills behind ranges of the text; see [`Editor::set_decorations`].
pub(crate) struct Decorations {
    pub(crate) ranges: Vec<(Range<usize>, Hsla)>,
    /// The buffer revision the ranges are for; they show only on it.
    pub(crate) revision: u64,
}

/// How long the caret stays on, and then off, while blinking.
const BLINK_PERIOD: Duration = Duration::from_millis(530);
/// How often a drag held outside the text scrolls it by a row.
const DRAG_SCROLL_PERIOD: Duration = Duration::from_millis(50);

impl EventEmitter<EditorEvent> for Editor {}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Editor {
    pub fn new(text: &str, cx: &mut Context<Self>) -> Self {
        let clock = cx.background_executor().clone();
        let buffer = Buffer::with_clock(text, move || clock.now());
        Self {
            focus_handle: cx.focus_handle(),
            style: EditorStyle::default(),
            reported_revision: buffer.revision(),
            reported_composing: false,
            buffer,
            read_only: false,
            continues_lists: false,
            scroll_y: Pixels::ZERO,
            autoscroll: false,
            layout: None,
            measure_cache: RefCell::default(),
            selecting: false,
            select_all_on_focus_click: false,
            chip_menus: None,
            focusing_press: false,
            pressed_chip: None,
            drag: (Granularity::Char, 0..0),
            drag_pointer: Point::default(),
            drag_scrolling: false,
            context_menu: None,
            paste_handler: None,
            menu_renderer: None,
            reported_selection: 0..0,
            extra_selections: Vec::new(),
            reported_extra_selections: Vec::new(),
            caret_on: true,
            painted_focused: false,
            blinking: false,
            blink_epoch: 0,
            decorations: None,
            emphasis: None,
            chips: None,
            chip_spacing: None,
            held: Vec::new(),
            pasted_chips: Vec::new(),
            unspaced: false,
            shaping_epoch: 0,
            chip_tip: None,
            reported_head: 0,
            reveal: None,
            placeholder: None,
        }
    }

    /// Called by each paint of the focused editor: starts the caret
    /// blinking after a period without caret movement or edits.
    /// It holds solid while motion is reduced.
    pub(crate) fn painted_focused(&mut self, cx: &mut Context<Self>) {
        self.painted_focused = true;
        if self.blinking || cx.reduce_motion() {
            return;
        }
        self.blinking = true;
        let epoch = self.blink_epoch;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(BLINK_PERIOD).await;
                let go = this
                    .update(cx, |this, cx| this.blink(epoch, cx))
                    .unwrap_or(false);
                if !go {
                    break;
                }
            }
        })
        .detach();
    }

    /// Toggles the caret; false ends the blink.
    fn blink(&mut self, epoch: u64, cx: &mut Context<Self>) -> bool {
        if epoch != self.blink_epoch {
            return false;
        }
        if !self.painted_focused || cx.reduce_motion() {
            self.blinking = false;
            if !self.caret_on {
                self.caret_on = true;
                cx.notify();
            }
            return false;
        }
        self.painted_focused = false;
        self.caret_on = !self.caret_on;
        cx.notify();
        true
    }

    /// Shows the caret solid and restarts the blink from the beginning.
    fn reset_blink(&mut self) {
        self.blink_epoch += 1;
        self.blinking = false;
        self.caret_on = true;
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    /// The text as it is sent or saved: without an empty list item at its
    /// end that came by itself (see [`Editor::continue_lists`]) and was the
    /// last edit. A marker the user typed stays.
    pub fn text_to_send(&self) -> &str {
        self.buffer.text_to_send()
    }

    /// Enables the right-click menu (Cut, Copy, Paste, Select All), drawn by
    /// `renderer`.
    pub fn set_context_menu(&mut self, renderer: ContextMenuRenderer) {
        self.menu_renderer = Some(renderer);
    }

    pub fn set_style(&mut self, style: EditorStyle, cx: &mut Context<Self>) {
        self.style = style;
        cx.notify();
    }

    /// Sets placeholder text drawn in `style.faint` when the editor is empty
    /// and not composing. Passing an empty string clears it.
    pub fn set_placeholder(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        if self.sync_placeholder(text) {
            cx.notify();
        }
    }

    /// Updates placeholder text without notifying, for use during a parent
    /// view's `render` before the editor paints in the same frame. Returns
    /// `true` if the placeholder changed.
    pub fn sync_placeholder(&mut self, text: impl Into<SharedString>) -> bool {
        let text: SharedString = text.into();
        let next = (!text.is_empty()).then_some(text);
        if self.placeholder != next {
            self.placeholder = next;
            true
        } else {
            false
        }
    }

    /// Loads `text` with an empty undo history and the caret at the start.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buffer.set_text(text);
        self.scroll_y = Pixels::ZERO;
        self.after_change(None, false, cx);
    }

    /// Whether the text is taller than the editor shows, as it last laid
    /// the text out, so it scrolls.
    pub fn overflows(&self) -> bool {
        self.layout
            .as_ref()
            .is_some_and(|layout| layout.content_height > layout.bounds.size.height + px(0.5))
    }

    /// Whether the caret is on the text's first (`down` false) or last
    /// (`down` true) visual row, as it last laid the text out, soft wraps
    /// included; by its lines until the text it has is laid out. With a
    /// selection, the edge in that direction counts.
    pub fn caret_on_edge_row(&self, down: bool) -> bool {
        let selection = self.buffer.selection();
        let range = selection.range();
        let (offset, affinity) = match (range.is_empty(), down) {
            (true, _) => (selection.head, selection.affinity),
            (false, false) => (range.start, Affinity::Downstream),
            (false, true) => (range.end, Affinity::Downstream),
        };
        match &self.layout {
            Some(layout) if layout.revision == self.buffer.revision() => {
                let (row, _) = layout.position(offset, affinity);
                if down {
                    row + 1 >= layout.row_count()
                } else {
                    row == 0
                }
            }
            _ => {
                let text = self.buffer.text();
                if down {
                    !text[offset..].contains('\n')
                } else {
                    !text[..offset].contains('\n')
                }
            }
        }
    }

    /// The selection as an ordered byte range.
    pub fn selected_range(&self) -> Range<usize> {
        self.buffer.selection().range()
    }

    /// Selects `range`, scrolling it into view.
    pub fn select_range(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        self.buffer.select_range(range, false);
        self.after_change(None, true, cx);
    }

    /// Ranges selected besides the selection, in document order and not
    /// overlapping each other. Dragging with the secondary modifier (⌘ on
    /// macOS) adds the selection to them and starts a new one; a plain click
    /// or Escape drops them, and so does any edit, which would leave them
    /// pointing at other text.
    pub fn extra_selections(&self) -> &[Range<usize>] {
        &self.extra_selections
    }

    /// Every selected range in document order: the extra selections, less
    /// those the selection overlaps, and the selection unless it's empty.
    pub fn selected_ranges(&self) -> Vec<Range<usize>> {
        all_ranges(&self.extra_selections, self.selected_range())
    }

    /// Replaces `range` with `text` as one undo step, leaving the caret after
    /// it. Applies in read-only mode too.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        self.buffer.replace_range(range, text);
        self.after_change(None, true, cx);
    }

    /// Replaces the whole text as one undo step, keeping the selection where
    /// the text around it is unchanged. Applies in read-only mode too.
    pub fn replace_all(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buffer.replace_all(text);
        self.after_change(None, false, cx);
    }

    /// Undoes the last edit, as the Undo action does with the editor
    /// focused. Returns false when read-only or there's nothing to undo.
    pub fn undo(&mut self, cx: &mut Context<Self>) -> bool {
        self.history_step(None, cx, true)
    }

    /// Redoes the last undone edit; see [`Editor::undo`].
    pub fn redo(&mut self, cx: &mut Context<Self>) -> bool {
        self.history_step(None, cx, false)
    }

    /// Draws a rounded pill in its color behind each of `ranges` of the
    /// current text, such as the names of files a prompt mentions. They
    /// show only while the text is unchanged: set them again after an edit.
    pub fn set_decorations(&mut self, ranges: Vec<(Range<usize>, Hsla)>, cx: &mut Context<Self>) {
        let revision = self.buffer.revision();
        let same = self.decorations.as_ref().map(|d| (&d.ranges, d.revision));
        if same == Some((&ranges, revision)) || (ranges.is_empty() && self.decorations.is_none()) {
            return;
        }
        self.decorations = (!ranges.is_empty()).then_some(Decorations { ranges, revision });
        cx.notify();
    }

    /// Draws each of `ranges` of the current text in its color and a medium
    /// weight, such as a prompt's command. Unlike a chip it leaves the text
    /// as it is: the caret moves through it. Like decorations, they show
    /// only while the text is unchanged: set them again after an edit.
    pub fn set_emphasis(&mut self, ranges: Vec<(Range<usize>, Hsla)>, cx: &mut Context<Self>) {
        let revision = self.buffer.revision();
        if self.emphasis() == ranges {
            if ranges.is_empty() {
                self.emphasis = None;
            }
            return;
        }
        self.shaping_epoch += 1;
        self.emphasis = (!ranges.is_empty()).then_some(Decorations { ranges, revision });
        cx.notify();
    }

    /// The ranges drawn with [`Editor::set_emphasis`], while the text is
    /// unchanged.
    pub fn emphasis(&self) -> &[(Range<usize>, Hsla)] {
        let revision = self.buffer.revision();
        self.emphasis
            .as_ref()
            .filter(|d| d.revision == revision)
            .map_or(&[], |d| &d.ranges)
    }

    /// Shows each of `chips` in place of its range of the current text:
    /// a label in a box, which the caret steps over, a selection takes in
    /// whole and Backspace or Delete next to it deletes whole. The text
    /// stays as it is, and copying copies it. Like decorations, chips show
    /// only while the text is unchanged: set them again after an edit.
    pub fn set_chips(&mut self, chips: Vec<Chip>, cx: &mut Context<Self>) {
        let revision = self.buffer.revision();
        let chips = chips::valid(self.buffer.text(), chips);
        // Text being composed may touch a chip until it is committed.
        if !self.is_composing() {
            self.held = (chips.iter().filter(|c| c.held))
                .map(|c| c.range.clone())
                .collect();
        }
        if self.chips() == chips {
            if chips.is_empty() {
                self.chips = None;
            }
            return;
        }
        self.shaping_epoch += 1;
        self.chips = (!chips.is_empty()).then_some(Chips {
            list: chips,
            revision,
        });
        // A caret placed before the chips came may be inside one.
        let selection = self.buffer.selection();
        let ranges = self.chip_ranges();
        let snapped = chips::snap(&ranges, selection, selection.head);
        if snapped != selection {
            self.buffer.set_selection(snapped);
            self.after_change(None, false, cx);
        }
        cx.notify();
    }

    /// Shows a tooltip built by `tip` from a chip's [`Chip::tooltip`]
    /// and its bounds while the pointer rests on it.
    pub fn set_chip_tooltip(
        &mut self,
        tip: impl Fn(SharedString, Bounds<Pixels>, &mut Window, &mut App) -> gpui::AnyView + 'static,
    ) {
        self.chip_tip = Some(Rc::new(tip));
    }

    /// Keeps held chips apart from what is typed, pasted or left against
    /// them. After each user edit `gaps` is given the text and where the held
    /// chips are in it, and says where it needs a space for them to stay
    /// chips, ascending; the spaces are part of the edit. `pasted` says
    /// which parts of a pasted text are chips wherever they are pasted.
    pub fn set_chip_spacing(
        &mut self,
        gaps: impl Fn(&str, &[Range<usize>]) -> Vec<usize> + 'static,
        pasted: impl Fn(&str) -> Vec<Range<usize>> + 'static,
    ) {
        self.chip_spacing = Some(ChipSpacing {
            gaps: Box::new(gaps),
            pasted: Box::new(pasted),
        });
    }

    /// Where the held chips are in the current text, also those that text
    /// being composed touches.
    pub fn held_chips(&self) -> &[Range<usize>] {
        &self.held
    }

    /// Follows the held chips through the edits since the last call, and
    /// puts in the spaces they need once no text is being composed.
    fn space_chips(&mut self) {
        match self.buffer.take_edits() {
            Edits::Replaced => {
                self.held.clear();
                self.unspaced = false;
            }
            Edits::Each(edits) => {
                for (range, new) in &edits {
                    chips::follow(&mut self.held, range, *new);
                }
                self.unspaced |= !edits.is_empty();
            }
        }
        self.held.append(&mut self.pasted_chips);
        if !self.unspaced || self.is_composing() {
            return;
        }
        self.unspaced = false;
        let Some(spacing) = self.chip_spacing.as_ref().filter(|_| !self.held.is_empty()) else {
            return;
        };
        self.held.sort_by_key(|r| r.start);
        let gaps = (spacing.gaps)(self.buffer.text(), &self.held);
        if gaps.is_empty() {
            return;
        }
        self.buffer.insert_spaces(&gaps);
        for range in &mut self.held {
            let before = gaps.iter().filter(|at| **at <= range.start).count();
            *range = range.start + before..range.end + before;
        }
    }

    /// The held chips a paste of `text` brings, by where they are in it.
    fn chips_in_paste(&self, text: &str, cx: &App) -> Vec<Range<usize>> {
        let Some(spacing) = &self.chip_spacing else {
            return Vec::new();
        };
        match cx.try_global::<CopiedChips>() {
            Some(copied) if copied.text == text => copied.chips.clone(),
            _ => (spacing.pasted)(text),
        }
    }

    /// Remembers the held chips in the selection, about to be copied.
    fn remember_chips(&self, cx: &mut App) {
        let selection = self.selected_range();
        let chips: Vec<_> = (self.held.iter())
            .filter(|r| selection.start <= r.start && r.end <= selection.end)
            .map(|r| r.start - selection.start..r.end - selection.start)
            .collect();
        if !chips.is_empty() {
            cx.set_global(CopiedChips {
                text: self.buffer.selected_text().to_owned(),
                chips,
            });
        }
    }

    /// The chips shown: none until set again after an edit.
    pub fn chips(&self) -> &[Chip] {
        self.current_chips().map_or(&[], |c| &c.list)
    }

    /// The chips, if they are for the current text.
    pub(crate) fn current_chips(&self) -> Option<&Chips> {
        self.chips
            .as_ref()
            .filter(|c| c.revision == self.buffer.revision())
    }

    /// The ranges of the current chips, in order.
    fn chip_ranges(&self) -> Vec<Range<usize>> {
        self.current_chips()
            .map(|c| c.list.iter().map(|c| c.range.clone()).collect())
            .unwrap_or_default()
    }

    /// The range to delete when a whole chip must be taken instead.
    fn chip_deletion(&self, forward: bool) -> Option<Range<usize>> {
        let ranges = self.chip_ranges();
        if ranges.is_empty() {
            return None;
        }
        let selection = self.buffer.selection();
        if selection.is_empty() {
            chips::deleted(&ranges, selection.head, forward)
        } else {
            let range = selection.range();
            ranges
                .iter()
                .any(|chip| chip.start < range.end && range.start < chip.end)
                .then(|| chips::widen(&ranges, range))
        }
    }

    /// Scrolls `range` into view on the next layout, leaving the selection
    /// where it is.
    pub fn reveal(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        self.reveal = Some(range);
        cx.notify();
    }

    /// The editor's bounds in the window as last laid out; the text sits
    /// inside them, `padding_x` from either side.
    pub fn bounds(&self) -> Option<Bounds<Pixels>> {
        self.layout.as_ref().map(|layout| layout.bounds)
    }

    /// Where a caret at buffer offset `offset` would be, in window
    /// coordinates; `None` when the text changed since the last frame.
    pub fn offset_bounds(&self, offset: usize) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        if layout.revision != self.buffer.revision() || offset > self.text().len() {
            return None;
        }
        Some(layout.caret_bounds(offset, Affinity::Downstream))
    }

    /// A mouse drag selection is in progress; the selection isn't final.
    pub fn is_selecting(&self) -> bool {
        self.selecting
    }

    /// Whether the input method has marked text in the editor.
    pub fn is_composing(&self) -> bool {
        self.buffer.marked().is_some()
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Makes a plain click that focuses the editor select all of its
    /// text, as a browser's address bar does. Once focused, clicks place
    /// the caret; a drag, or a double or triple click, selects as usual.
    pub fn set_select_all_on_focus_click(&mut self, on: bool) {
        self.select_all_on_focus_click = on;
    }

    /// Makes a right-click on a chip whose text `has_menu` accepts emit
    /// [`EditorEvent::ChipMenu`] for the host's own menu, instead of
    /// opening the editor's.
    pub fn set_chip_menus(&mut self, has_menu: impl Fn(&str) -> bool + 'static) {
        self.chip_menus = Some(Box::new(has_menu));
    }

    /// Has a new line in a Markdown list item start the next one, and in an
    /// empty item end the list: for text written for an agent.
    pub fn continue_lists(&mut self) {
        self.continues_lists = true;
    }

    /// Blocks user edits; selection, copying and the replace methods still
    /// work.
    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        if read_only {
            self.buffer.end_composition();
        }
        self.read_only = read_only;
        self.after_change(None, false, cx);
    }

    /// Reports what changed since the last call and schedules a repaint.
    fn after_change(
        &mut self,
        window: Option<&mut Window>,
        autoscroll: bool,
        cx: &mut Context<Self>,
    ) {
        self.space_chips();
        let revision = self.buffer.revision();
        let edited = revision != self.reported_revision;
        // No end of the selection rests inside a chip.
        if !edited && self.current_chips().is_some() {
            let selection = self.buffer.selection();
            let snapped = chips::snap(&self.chip_ranges(), selection, self.reported_head);
            if snapped != selection {
                self.buffer.set_selection(snapped);
            }
        }
        self.reported_head = self.buffer.selection().head;
        if edited {
            self.extra_selections.clear();
        }
        let selection = self.selected_range();
        let selection_changed = selection != self.reported_selection;
        let extra_changed = self.extra_selections != self.reported_extra_selections;
        self.reported_revision = revision;
        self.reported_selection = selection.clone();
        if extra_changed {
            self.reported_extra_selections = self.extra_selections.clone();
        }
        if edited {
            cx.emit(EditorEvent::Edited);
        }
        if extra_changed {
            cx.emit(EditorEvent::ExtraSelectionsChanged);
        }
        if selection_changed {
            cx.emit(EditorEvent::SelectionChanged(selection));
        }
        let composing = self.is_composing();
        if self.reported_composing != composing {
            self.reported_composing = composing;
            cx.emit(EditorEvent::CompositionChanged);
        }
        if let Some(window) = window {
            if edited {
                window.notify_text_input_changed(&self.focus_handle);
            }
            if selection_changed {
                window.notify_text_selection_changed(&self.focus_handle);
            }
            window.invalidate_character_coordinates();
        }
        if edited || selection_changed {
            self.reset_blink();
        }
        self.autoscroll |= autoscroll;
        cx.notify();
    }

    /// Runs a caret movement, then reports it.
    fn movement(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Buffer),
    ) {
        f(&mut self.buffer);
        self.after_change(Some(window), true, cx);
    }

    /// Runs a movement that needs the laid-out rows. Before the first paint
    /// there are none, and the movement is skipped.
    fn row_movement(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Buffer, &Layout),
    ) {
        let Some(layout) = self.layout.clone() else {
            return;
        };
        f(&mut self.buffer, &layout);
        self.after_change(Some(window), true, cx);
    }

    /// Runs a user edit unless read-only.
    fn user_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Buffer),
    ) {
        if self.read_only {
            return;
        }
        f(&mut self.buffer);
        self.after_change(Some(window), true, cx);
    }

    /// Runs deletion `f` back from the caret, or `forward`, taking a chip
    /// it would cut into whole.
    fn delete_by(
        &mut self,
        forward: bool,
        f: impl FnOnce(&mut Buffer),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(range) = self.chip_deletion(forward) {
            self.user_edit(window, cx, |b| b.replace_range(range, ""));
        } else {
            self.user_edit(window, cx, f);
        }
    }

    /// Undoes (`undo`) or redoes one step unless read-only, reporting a
    /// marked one's mark. Returns whether it did.
    fn history_step(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
        undo: bool,
    ) -> bool {
        if self.read_only {
            return false;
        }
        // Finishing an unchanged composition can discard the top step.
        // Read the mark from the transaction that actually moved.
        let (stepped, mark) = match undo {
            true => (self.buffer.undo(), self.buffer.redo_mark()),
            false => (self.buffer.redo(), self.buffer.undo_mark()),
        };
        if !stepped {
            return false;
        }
        self.after_change(window, true, cx);
        if let Some(mark) = mark {
            cx.emit(match undo {
                true => EditorEvent::Undone(mark),
                false => EditorEvent::Redone(mark),
            });
        }
        true
    }

    fn page_rows(&self) -> isize {
        self.layout.as_ref().map_or(1, |layout| {
            ((layout.bounds.size.height / layout.line_height) as isize - 1).max(1)
        })
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.selecting = false;
        self.focusing_press = false;
        self.pressed_chip = None;
        self.buffer.select_all();
        self.after_change(Some(window), false, cx);
    }

    /// Selects the whole text and focuses the editor.
    pub fn focus_and_select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle(cx), cx);
        self.select_all(&SelectAll, window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let text = self.buffer.selected_text();
        if !text.is_empty() {
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string(text.to_string()),
            );
            self.remember_chips(cx);
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.remember_chips(cx);
        if let Some(text) = self.buffer.cut() {
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string(text),
            );
            self.after_change(Some(window), true, cx);
        }
    }

    /// Has Tab stop at it, in the order it is drawn, where the host moves
    /// the focus with Tab.
    pub fn set_tab_stop(&mut self) {
        self.focus_handle = self.focus_handle.clone().tab_index(0).tab_stop(true);
    }

    /// Gives each paste to `handler` first, which returns whether it took
    /// it; text it leaves is pasted as usual. The handler can't update the
    /// editor, which is being updated.
    pub fn set_paste_handler(
        &mut self,
        handler: impl Fn(&mut ClipboardItem, &mut Window, &mut App) -> bool + 'static,
    ) {
        self.paste_handler = Some(Rc::new(handler));
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut item) = take_clipboard(cx) else {
            return;
        };
        if let Some(handler) = self.paste_handler.clone()
            && handler(&mut item, window, cx)
        {
            return;
        }
        if let Some(text) = item.text().filter(|text| !text.is_empty()) {
            self.paste_text(&text, window, cx);
        }
    }

    /// Pastes the clipboard's text as it is, past the paste handler; a
    /// clipboard without text pastes as usual.
    fn paste_as_text(&mut self, _: &PasteAsText, window: &mut Window, cx: &mut Context<Self>) {
        match peek_clipboard(cx).and_then(|item| item.text()) {
            Some(text) if !text.is_empty() => {
                take_clipboard(cx);
                self.paste_text(&text, window, cx);
            }
            _ => self.paste(&Paste, window, cx),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn paste_primary(&mut self, _: &PastePrimary, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if let Some(text) = read_primary_text(cx) {
            self.paste_text(&text, window, cx);
        }
    }

    /// Inserts `text` at the selection, as a paste of it would.
    pub fn paste_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.read_only && !text.is_empty() {
            let text = normalize_line_endings(text);
            let start = self.selected_range().start;
            self.pasted_chips = (self.chips_in_paste(&text, cx).into_iter())
                .map(|r| start + r.start..start + r.end)
                .collect();
            self.user_edit(window, cx, |b| b.paste(&text));
        }
    }

    /// Inserts `text` at the selection as [`Editor::paste_text`] does, as
    /// an undo step of its own whose undoing and redoing emit
    /// [`EditorEvent::Undone`] and [`EditorEvent::Redone`] with `mark`.
    pub fn paste_text_marked(
        &mut self,
        text: &str,
        mark: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.user_edit(window, cx, |b| b.paste_marked(text, mark));
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        #[cfg_attr(not(target_os = "macos"), expect(unused_variables))] window: &mut Window,
        _: &mut Context<Self>,
    ) {
        #[cfg(target_os = "macos")]
        window.show_character_palette();
    }

    fn hit(&self, position: Point<Pixels>) -> Option<(usize, Affinity)> {
        Some(self.layout.as_ref()?.hit(position))
    }

    /// The chip at `position`, as laid out for the text as it is: its
    /// range and the bounds of its row there.
    fn chip_at(&self, position: Point<Pixels>) -> Option<(Range<usize>, Bounds<Pixels>)> {
        (self.layout.as_ref())
            .filter(|layout| {
                layout.revision == self.buffer.revision() && self.current_chips().is_some()
            })
            .and_then(|layout| layout.chip_at(position))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focusing_press = self.select_all_on_focus_click
            && !self.focus_handle.is_focused(window)
            && event.click_count == 1
            && !event.modifiers.modified();
        window.focus(&self.focus_handle, cx);
        let Some((offset, affinity)) = self.hit(event.position) else {
            return;
        };
        let granularity = Granularity::from_click_count(event.click_count);
        let chip = self.chip_at(event.position);
        self.pressed_chip = chip
            .clone()
            .filter(|_| !self.read_only && event.click_count == 1 && !event.modifiers.modified());
        // The secondary modifier keeps the selection and adds a new one;
        // a plain press drops the extra ones. Shift extends the selection
        // and leaves them.
        if event.modifiers.secondary(cx) {
            let range = self.selected_range();
            if !range.is_empty() {
                add_range(&mut self.extra_selections, range);
            }
        } else if !event.modifiers.shift {
            self.extra_selections.clear();
        }
        if granularity == Granularity::Char {
            let anchor = if event.modifiers.shift {
                self.buffer.selection().anchor
            } else {
                offset
            };
            self.buffer.set_selection(Selection {
                anchor,
                head: offset,
                affinity,
            });
            self.drag = (granularity, anchor..anchor);
        } else {
            let unit = match (granularity, chip) {
                (Granularity::Word, Some((range, _))) => range,
                _ => granularity.unit(self.buffer.text(), offset),
            };
            self.buffer.select_range(unit.clone(), false);
            self.drag = (granularity, unit);
        }
        self.selecting = true;
        self.after_change(Some(window), false, cx);
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn on_middle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focusing_press = false;
        self.selecting = false;
        self.pressed_chip = None;
        self.close_context_menu(cx);
        window.focus(&self.focus_handle, cx);
        cx.stop_propagation();
        if self.read_only {
            return;
        }
        let Some((offset, affinity)) = self.hit(event.position) else {
            return;
        };
        let Some(text) = read_primary_text(cx) else {
            return;
        };
        let mut selection = Selection {
            anchor: offset,
            head: offset,
            affinity,
        };
        if self.current_chips().is_some() {
            selection = chips::snap(&self.chip_ranges(), selection, self.reported_head);
        }
        self.buffer.set_selection(selection);
        self.paste_text(&text, window, cx);
    }

    /// Opens the context menu. As in AppKit, a right-click outside the
    /// selection first selects the word under the pointer, or places the
    /// caret there when it isn't on a word.
    fn on_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(has_menu) = &self.chip_menus
            && let Some((range, _)) = self.chip_at(event.position)
            && has_menu(&self.buffer.text()[range.clone()])
        {
            self.close_context_menu(cx);
            cx.stop_propagation();
            cx.emit(EditorEvent::ChipMenu(range, event.position));
            return;
        }
        if self.menu_renderer.is_none() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        if let Some((offset, affinity)) = self.hit(event.position) {
            let selection = self.buffer.selection().range();
            if selection.is_empty() || !(selection.start..=selection.end).contains(&offset) {
                let text = self.buffer.text();
                let word = Granularity::Word.unit(text, offset);
                if is_word(&text[word.clone()]) {
                    self.buffer.select_range(word, false);
                } else {
                    self.buffer.set_selection(Selection {
                        anchor: offset,
                        head: offset,
                        affinity,
                    });
                }
            }
        }
        self.context_menu = Some(event.position);
        cx.stop_propagation();
        self.after_change(Some(window), false, cx);
    }

    fn context_menu_items(&self, cx: &App) -> Vec<ContextMenuItem> {
        let selected = !self.buffer.selection().is_empty();
        let item = |label: &'static str, action: Box<dyn Action>, enabled| ContextMenuItem {
            label: label.into(),
            action: Some(action),
            enabled,
        };
        let mut items = Vec::new();
        if !self.read_only {
            items.push(item("Cut", Box::new(Cut), selected));
        }
        items.push(item("Copy", Box::new(Copy), selected));
        if !self.read_only {
            let handles = self.paste_handler.is_some();
            let can_paste = peek_clipboard(cx).is_some_and(|item| {
                handles && !item.entries().is_empty()
                    || item.text().is_some_and(|text| !text.is_empty())
            });
            items.push(item("Paste", Box::new(Paste), can_paste));
            // Only a host that turns pastes into something else needs it.
            if handles {
                let has_text = peek_clipboard(cx)
                    .and_then(|item| item.text())
                    .is_some_and(|text| !text.is_empty());
                items.push(item("Paste as Text", Box::new(PasteAsText), has_text));
            }
        }
        items.push(ContextMenuItem {
            label: SharedString::default(),
            action: None,
            enabled: false,
        });
        items.push(item("Select All", Box::new(SelectAll), true));
        items
    }

    fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    /// Closes the context menu, or else drops the extra selections.
    fn dismiss_menu(&mut self, _: &DismissMenu, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dismiss(window, cx) {
            cx.propagate();
        }
    }

    /// What Escape does in the editor: closes its context menu, else drops
    /// the extra selections. Whether there was either.
    pub fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.context_menu.is_some() {
            self.close_context_menu(cx);
        } else if !self.extra_selections.is_empty() {
            self.extra_selections.clear();
            self.after_change(Some(window), false, cx);
        } else {
            return false;
        }
        true
    }

    fn render_context_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let position = self.context_menu?;
        let renderer = self.menu_renderer.clone()?;
        let panel = renderer(self.context_menu_items(cx), window, cx);
        Some(
            deferred(
                anchored()
                    .position(position)
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        div()
                            .occlude()
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                this.close_context_menu(cx);
                            }))
                            // Items handle the click first, then the menu closes.
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.close_context_menu(cx)),
                            )
                            .child(panel),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// Extends a drag selection. Called for every mouse move in the window,
    /// so the drag keeps going when the pointer leaves the editor.
    pub(crate) fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        self.drag_pointer = event.position;
        self.extend_drag(window, cx);
        if self.drag_outside() && !self.drag_scrolling {
            self.drag_scrolling = true;
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(DRAG_SCROLL_PERIOD).await;
                    let go = this
                        .update_in(cx, |this, window, cx| {
                            if !this.selecting || !this.drag_outside() {
                                return false;
                            }
                            this.extend_drag(window, cx);
                            true
                        })
                        .unwrap_or(false);
                    if !go {
                        break;
                    }
                }
                this.update(cx, |this, _| this.drag_scrolling = false).ok();
            })
            .detach();
        }
    }

    /// Whether the dragging pointer is above or below the visible text of a
    /// scrolling editor.
    fn drag_outside(&self) -> bool {
        let Some(layout) = &self.layout else {
            return false;
        };
        let y = self.drag_pointer.y;
        !self.style.fit_content && (y < layout.bounds.top() || y > layout.bounds.bottom())
    }

    /// Selects from the drag's origin to the pointer, scrolling the head into
    /// view; held outside the text, each call reaches one row further.
    fn extend_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((head, affinity)) = self.hit(self.drag_pointer) else {
            return;
        };
        let selection = match &self.drag {
            (Granularity::Char, origin) => Selection {
                anchor: origin.start,
                head,
                affinity,
            },
            (granularity, origin) => {
                drag_selection(self.buffer.text(), origin.clone(), head, *granularity)
            }
        };
        self.buffer.set_selection(selection);
        self.after_change(Some(window), true, cx);
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.focusing_press) && self.selected_range().is_empty() {
            self.selecting = false;
            self.pressed_chip = None;
            self.select_all(&SelectAll, window, cx);
            return;
        }
        if self.selecting {
            self.selecting = false;
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            {
                let text = self.buffer.selected_text();
                if !text.is_empty() {
                    write_primary_text(cx, text);
                }
            }
            if let Some((range, bounds)) = self.pressed_chip.take()
                && bounds.contains(&event.position)
                && self.selected_range().is_empty()
                && self.chips().iter().any(|chip| chip.range == range)
            {
                cx.emit(EditorEvent::ChipClicked(range));
            }
            cx.notify();
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let line_height = self.style.line_height;
        let viewport = self.layout.as_ref().map(|l| l.bounds.size);
        let viewport = viewport.unwrap_or_default();
        self.scroll_y -= event.delta.pixel_delta(line_height, viewport).y;
        cx.notify();
    }

    /// A box over each row of each chip with a tooltip, which shows it on
    /// hover, where the chips were last laid out.
    fn chip_tips(&self) -> Vec<AnyElement> {
        let (Some(tip), Some(layout)) = (&self.chip_tip, &self.layout) else {
            return Vec::new();
        };
        if layout.revision != self.buffer.revision() || self.current_chips().is_none() {
            return Vec::new();
        }
        let origin = layout.bounds.origin;
        let mut out = Vec::new();
        for (ix, (chip, rects)) in layout.chip_rects().into_iter().enumerate() {
            let Some(text) = chip.tooltip.clone() else {
                continue;
            };
            for (row, rect) in rects.into_iter().enumerate() {
                let (tip, text) = (tip.clone(), text.clone());
                out.push(
                    div()
                        .id(("chip-tip", ix * 64 + row))
                        .absolute()
                        .left(rect.left() - origin.x)
                        .top(rect.top() - origin.y)
                        .w(rect.size.width)
                        .h(rect.size.height)
                        .tooltip(move |window, cx| tip(text.clone(), rect, window, cx))
                        .into_any_element(),
                );
            }
        }
        out
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let text = self.buffer.text();
        offset_from_utf16(text, range.start)..offset_from_utf16(text, range.end)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let text = self.buffer.text();
        offset_to_utf16(text, range.start)..offset_to_utf16(text, range.end)
    }
}

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        adjusted_range.replace(self.range_to_utf16(&range));
        Some(self.buffer.text()[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let selection = self.buffer.selection();
        Some(UTF16Selection {
            range: self.range_to_utf16(&selection.range()),
            reversed: selection.reversed(),
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.buffer
            .marked()
            .map(|range| self.range_to_utf16(&range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.end_composition();
        self.after_change(Some(window), false, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // macOS delivers typed text here even when input is not accepted.
        if self.read_only {
            return;
        }
        crate::timing::input(cx.entity_id());
        let _timing = crate::timing::span("input-handler");
        let range = range_utf16.map(|r| self.range_from_utf16(&r));
        self.buffer.insert_in(range, text);
        self.after_change(Some(window), true, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range_utf16.map(|r| self.range_from_utf16(&r));
        // The selected range is relative to the new text, in UTF-16.
        let selected = new_selected_range_utf16
            .map(|r| offset_from_utf16(new_text, r.start)..offset_from_utf16(new_text, r.end));
        self.buffer.compose(range, new_text, selected);
        self.after_change(Some(window), true, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Native input asks before the next paint, so a layout one revision
        // behind is still the best answer: a composition's start is unchanged.
        let layout = self.layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        if range.is_empty() {
            return Some(layout.caret_bounds(range.start, Affinity::Downstream));
        }
        layout.range_rects(range, false).into_iter().next()
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        self.layout
            .as_ref()
            .map_or_else(Vec::new, |layout| layout.range_rects(range, false))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let (offset, _) = self.hit(point)?;
        Some(offset_to_utf16(self.buffer.text(), offset))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.range_from_utf16(&range_utf16);
        self.buffer.select_range(range, false);
        self.after_change(Some(window), true, cx);
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(offset_to_utf16(self.buffer.text(), self.buffer.len()))
    }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        !self.read_only
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let context_menu = self.render_context_menu(window, cx);
        let chip_tips = self.chip_tips();
        let el = div()
            .id("editor")
            .relative()
            .size_full()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(|this, _: &Backspace, window, cx| {
                this.delete_by(false, Buffer::backspace, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Delete, window, cx| {
                this.delete_by(true, Buffer::delete_forward, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteWordLeft, window, cx| {
                this.delete_by(false, Buffer::delete_word_left, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteWordRight, window, cx| {
                this.delete_by(true, Buffer::delete_word_right, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Newline, window, cx| {
                if this.continues_lists {
                    this.user_edit(window, cx, Buffer::new_line_in_lists);
                } else {
                    this.user_edit(window, cx, |b| b.insert("\n"));
                }
            }))
            .on_action(cx.listener(|this, _: &Tab, window, cx| {
                this.user_edit(window, cx, Buffer::tab);
            }))
            .on_action(cx.listener(|this, _: &Indent, window, cx| {
                this.user_edit(window, cx, Buffer::indent_lines);
            }))
            .on_action(cx.listener(|this, _: &Outdent, window, cx| {
                this.user_edit(window, cx, Buffer::outdent_lines);
            }))
            // An editable field keeps its undo keys even with nothing to
            // undo; past a read-only one the host may undo something else.
            .on_action(cx.listener(|this, _: &Undo, window, cx| {
                if this.read_only {
                    cx.propagate();
                } else {
                    this.history_step(Some(window), cx, true);
                }
            }))
            .on_action(cx.listener(|this, _: &Redo, window, cx| {
                if this.read_only {
                    cx.propagate();
                } else {
                    this.history_step(Some(window), cx, false);
                }
            }))
            .on_action(cx.listener(|this, _: &DeleteToLineStart, window, cx| {
                if !this.read_only {
                    this.row_movement(window, cx, |b, rows| b.delete_to_row_start(rows));
                }
            }))
            .on_action(cx.listener(|this, _: &DeleteToLineEnd, window, cx| {
                if !this.read_only {
                    this.row_movement(window, cx, |b, rows| b.delete_to_row_end(rows));
                }
            }))
            .on_action(cx.listener(|this, _: &Left, window, cx| {
                this.movement(window, cx, |b| b.move_left(false));
            }))
            .on_action(cx.listener(|this, _: &Right, window, cx| {
                this.movement(window, cx, |b| b.move_right(false));
            }))
            .on_action(cx.listener(|this, _: &SelectLeft, window, cx| {
                this.movement(window, cx, |b| b.move_left(true));
            }))
            .on_action(cx.listener(|this, _: &SelectRight, window, cx| {
                this.movement(window, cx, |b| b.move_right(true));
            }))
            .on_action(cx.listener(|this, _: &WordLeft, window, cx| {
                this.movement(window, cx, |b| b.move_word_left(false));
            }))
            .on_action(cx.listener(|this, _: &WordRight, window, cx| {
                this.movement(window, cx, |b| b.move_word_right(false));
            }))
            .on_action(cx.listener(|this, _: &SelectWordLeft, window, cx| {
                this.movement(window, cx, |b| b.move_word_left(true));
            }))
            .on_action(cx.listener(|this, _: &SelectWordRight, window, cx| {
                this.movement(window, cx, |b| b.move_word_right(true));
            }))
            .on_action(cx.listener(|this, _: &DocumentStart, window, cx| {
                this.movement(window, cx, |b| b.move_to_start(false));
            }))
            .on_action(cx.listener(|this, _: &DocumentEnd, window, cx| {
                this.movement(window, cx, |b| b.move_to_end(false));
            }))
            .on_action(cx.listener(|this, _: &SelectDocumentStart, window, cx| {
                this.movement(window, cx, |b| b.move_to_start(true));
            }))
            .on_action(cx.listener(|this, _: &SelectDocumentEnd, window, cx| {
                this.movement(window, cx, |b| b.move_to_end(true));
            }))
            .on_action(cx.listener(|this, _: &Up, window, cx| {
                this.row_movement(window, cx, |b, rows| b.move_vertically(rows, -1, false));
            }))
            .on_action(cx.listener(|this, _: &Down, window, cx| {
                this.row_movement(window, cx, |b, rows| b.move_vertically(rows, 1, false));
            }))
            .on_action(cx.listener(|this, _: &SelectUp, window, cx| {
                this.row_movement(window, cx, |b, rows| b.move_vertically(rows, -1, true));
            }))
            .on_action(cx.listener(|this, _: &SelectDown, window, cx| {
                this.row_movement(window, cx, |b, rows| b.move_vertically(rows, 1, true));
            }))
            .on_action(cx.listener(|this, _: &LineStart, window, cx| {
                this.row_movement(window, cx, |b, rows| b.move_to_row_start(rows, false));
            }))
            .on_action(cx.listener(|this, _: &LineEnd, window, cx| {
                this.row_movement(window, cx, |b, rows| b.move_to_row_end(rows, false));
            }))
            .on_action(cx.listener(|this, _: &SelectLineStart, window, cx| {
                this.row_movement(window, cx, |b, rows| b.move_to_row_start(rows, true));
            }))
            .on_action(cx.listener(|this, _: &SelectLineEnd, window, cx| {
                this.row_movement(window, cx, |b, rows| b.move_to_row_end(rows, true));
            }))
            .on_action(cx.listener(|this, _: &PageUp, window, cx| {
                let delta = -this.page_rows();
                this.row_movement(window, cx, |b, rows| b.move_vertically(rows, delta, false));
            }))
            .on_action(cx.listener(|this, _: &PageDown, window, cx| {
                let delta = this.page_rows();
                this.row_movement(window, cx, |b, rows| b.move_vertically(rows, delta, false));
            }))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::paste_as_text))
            .on_action(cx.listener(Self::show_character_palette))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            .on_action(cx.listener(Self::dismiss_menu))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up));
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let el = el
            .on_action(cx.listener(Self::paste_primary))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_middle_mouse_down));
        el.when(!self.style.fit_content, |editor| {
            editor.on_scroll(cx.listener(Self::on_scroll))
        })
        .child(EditorElement {
            editor: cx.entity(),
        })
        .children(chip_tips)
        .children(context_menu)
    }
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Adds non-empty `range` to `ranges`, replacing the ones it overlaps and
/// keeping them in document order.
fn add_range(ranges: &mut Vec<Range<usize>>, range: Range<usize>) {
    if range.is_empty() {
        return;
    }
    ranges.retain(|other| !overlaps(other, &range));
    let at = ranges.partition_point(|other| other.start < range.start);
    ranges.insert(at, range);
}

/// `extra`, less the ranges `selection` overlaps, with `selection` unless
/// it's empty, in document order.
fn all_ranges(extra: &[Range<usize>], selection: Range<usize>) -> Vec<Range<usize>> {
    let mut ranges = extra.to_vec();
    add_range(&mut ranges, selection);
    ranges
}

#[cfg(test)]
mod tests;
