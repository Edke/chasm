//! Marking up an image with arrows, boxes, highlights and numbered callouts.
//! Done appends a copy of a local preview or replaces a draft image as one
//! step of the composer's undo. The callouts' words go with it for the
//! agent ([`chasm_model::browser_note`]). Until the prompt is sent the chat
//! keeps the marks, so the image opens again as it was with them still
//! editable.

pub(crate) mod marks;
mod raster;
#[cfg(target_os = "macos")]
pub use raster::drawn;

use crate::chat::viewer::ImageHost as _;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chasm_editor::Editor;
use chasm_model::{Attachment, BlobId};
use chasm_ui::{fade::Hover, tip::Beside as _};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, Entity, EventEmitter, FocusHandle,
    Focusable, KeyBinding, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ObjectFit, PinchEvent, Pixels, Point, RenderImage, ScrollDelta, ScrollEvent,
    SharedString, Subscription, Task, Window, actions, anchored, deferred, div, img, point,
    prelude::*, px, rgb, size,
};

use self::marks::{Mark, Marks, Metrics, P, Rect, Shape, Tool};
use self::raster::Preview;
use super::ChatView;
use super::ui::{self, Cap, Tone};
use super::viewer::{ActualImageSize, FitImage, ZoomImageIn, ZoomImageOut};
use crate::icons::{Icon, icon};
use crate::image_stage::{Stage, Zoom};
use crate::style;
use crate::style::Typed as _;
use chasm_ui::tokens::color::ink;

actions!(
    chat,
    [
        /// Draws the marks into the image and puts it in the draft.
        MarkupDone,
        /// Closes the markup, leaving the image as it was.
        MarkupCancel,
        PickMoveTool,
        PickArrowTool,
        PickBoxTool,
        PickHighlightTool,
        PickTextTool,
        /// Goes on to the next ink, for the selected mark too.
        CycleInk,
        DeleteMark,
        UndoMark,
        RedoMark,
        NudgeLeft,
        NudgeRight,
        NudgeUp,
        NudgeDown,
        NudgeLeftFar,
        NudgeRightFar,
        NudgeUpFar,
        NudgeDownFar,
        /// Keeps the callout being typed.
        CommitCallout,
        /// Drops the callout being typed, or its changes.
        CancelCallout,
    ]
);

/// The overlay's key context.
const CONTEXT: &str = "ChatMarkup";
/// Its context's other part while no callout is typed: single letters
/// pick tools then, and are text otherwise.
const CANVAS: &str = "MarkupCanvas";
/// The callout field's context.
const FIELD: &str = "MarkupCallout";

const DONE_KEY: &str = chasm_editor::by_platform!("⌘↵", "Ctrl+↵");
const UNDO_KEY: &str = chasm_editor::by_platform!("⌘Z", "Ctrl+Z");
const REDO_KEY: &str = chasm_editor::by_platform!("⇧⌘Z", "Ctrl+Shift+Z");

pub fn init(cx: &mut App) {
    let canvas = Some(CANVAS);
    cx.bind_keys([
        KeyBinding::new(chasm_editor::secondary!("enter"), MarkupDone, Some(CONTEXT)),
        KeyBinding::new("escape", MarkupCancel, canvas),
        KeyBinding::new("v", PickMoveTool, canvas),
        KeyBinding::new("a", PickArrowTool, canvas),
        KeyBinding::new("r", PickBoxTool, canvas),
        KeyBinding::new("h", PickHighlightTool, canvas),
        KeyBinding::new("t", PickTextTool, canvas),
        KeyBinding::new("c", CycleInk, canvas),
        KeyBinding::new("backspace", DeleteMark, canvas),
        KeyBinding::new("delete", DeleteMark, canvas),
        KeyBinding::new(chasm_editor::secondary!("z"), UndoMark, canvas),
        KeyBinding::new(chasm_editor::secondary!("shift-z"), RedoMark, canvas),
        KeyBinding::new("left", NudgeLeft, canvas),
        KeyBinding::new("right", NudgeRight, canvas),
        KeyBinding::new("up", NudgeUp, canvas),
        KeyBinding::new("down", NudgeDown, canvas),
        KeyBinding::new("shift-left", NudgeLeftFar, canvas),
        KeyBinding::new("shift-right", NudgeRightFar, canvas),
        KeyBinding::new("shift-up", NudgeUpFar, canvas),
        KeyBinding::new("shift-down", NudgeDownFar, canvas),
        KeyBinding::new("=", ZoomImageIn, canvas),
        KeyBinding::new("+", ZoomImageIn, canvas),
        KeyBinding::new(chasm_editor::secondary!("="), ZoomImageIn, canvas),
        KeyBinding::new(chasm_editor::secondary!("+"), ZoomImageIn, canvas),
        KeyBinding::new("-", ZoomImageOut, canvas),
        KeyBinding::new(chasm_editor::secondary!("-"), ZoomImageOut, canvas),
        KeyBinding::new("0", FitImage, canvas),
        KeyBinding::new(chasm_editor::secondary!("0"), FitImage, canvas),
        KeyBinding::new("1", ActualImageSize, canvas),
        KeyBinding::new(chasm_editor::secondary!("1"), ActualImageSize, canvas),
        KeyBinding::new("enter", CommitCallout, Some("MarkupCallout > Editor")),
        KeyBinding::new("escape", CancelCallout, Some("MarkupCallout > Editor")),
    ]);
}

/// What the overlay asks of the chat.
pub enum MarkupEvent {
    LoadFailed,
    /// Done, with the marks to draw.
    Done(Vec<Mark>),
    /// Closed without them; the marks this visit added or changed, if it
    /// did.
    Cancel(Option<Vec<Mark>>),
}

/// A drag on the picture.
enum Gesture {
    /// Space held: moves the magnified picture.
    Pan {
        at: Point<Pixels>,
        pan: Point<Pixels>,
    },
    /// Draws a new mark, not yet among the marks. `straight` while shift
    /// makes the highlight a straight line.
    Draw { from: P, mark: Mark, straight: bool },
    /// Moves mark `ix` from where it was, `before` the marks then.
    Move {
        ix: usize,
        from: P,
        origin: Shape,
        before: Vec<Mark>,
    },
}

/// A callout being typed: a new one at `at`, or mark `ix`.
struct Typing {
    ix: Option<usize>,
    at: P,
    ink: usize,
    editor: Entity<Editor>,
    /// The text size its editor was last given, in screen pixels.
    size: f32,
}

/// The markup overlay over the window.
pub struct Markup {
    image: Attachment,
    density: f32,
    full: Option<Arc<RenderImage>>,
    _load: Option<Task<()>>,
    marks: Marks,
    /// The marks it opened with, to tell whether this visit changed them.
    opened: Vec<Mark>,
    tool: Tool,
    ink: usize,
    selected: Option<usize>,
    gesture: Option<Gesture>,
    typing: Option<Typing>,
    zoom: Zoom,
    space: bool,
    /// The marks drawn as the picture's overlay, and each callout's area.
    layer: Option<(Preview, Arc<RenderImage>)>,
    boxes: Vec<Option<Rect>>,
    /// Layers replaced, to drop from the GPU's atlas.
    stale: Vec<Arc<RenderImage>>,
    /// One raster job at a time. Editing invalidates its requested crop.
    drawing: Option<Task<()>>,
    requested: Option<Preview>,
    focus: FocusHandle,
    _blur: Subscription,
}

impl Preview {
    fn visible(
        bounds: Bounds<Pixels>,
        viewport: gpui::Size<Pixels>,
        natural: (u32, u32),
        scale: f32,
    ) -> Self {
        let axis = |origin: Pixels, length: Pixels, limit: Pixels| {
            let start = (-f32::from(origin) * scale).round().max(0.);
            let end = (f32::from(length.min(limit - origin)) * scale).round();
            (start, (end - start).max(1.) as u32)
        };
        let (x, width) = axis(bounds.origin.x, bounds.size.width, viewport.width);
        let (y, height) = axis(bounds.origin.y, bounds.size.height, viewport.height);
        Self {
            natural,
            scale: f32::from(bounds.size.width) / natural.0 as f32 * scale,
            x,
            y,
            width,
            height,
        }
    }

    /// Keep the previous crop anchored to the picture during a redraw.
    fn placed(self, bounds: Bounds<Pixels>, per: f32) -> Bounds<Pixels> {
        let ratio = per / self.scale;
        Bounds::new(
            bounds.origin + point(px(self.x * ratio), px(self.y * ratio)),
            size(
                px(self.width as f32 * ratio),
                px(self.height as f32 * ratio),
            ),
        )
    }
}

impl EventEmitter<MarkupEvent> for Markup {}

impl Markup {
    /// Opens over `image` with `list`'s marks; `opened` are the marks the
    /// image had, which a cancel compares them with.
    fn new(
        image: Attachment,
        list: Vec<Mark>,
        opened: Vec<Mark>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let density = super::attachments::images::density(&image, cx);
        let load = super::attachments::images::load(&image, None, cx).map(|read| {
            cx.spawn(async move |this, cx| {
                let full = read.await;
                this.update(cx, |this, cx| {
                    if full.is_none() {
                        cx.emit(MarkupEvent::LoadFailed);
                    }
                    this.full = full;
                    cx.notify();
                })
                .ok();
            })
        });
        cx.background_spawn(async { raster::warm() }).detach();
        let focus = cx.focus_handle();
        // After the click or key that opened it, which may focus the
        // composer as it ends.
        let first = focus.clone();
        window.defer(cx, move |window, cx| window.focus(&first, cx));
        let blur = cx.on_blur(&focus, window, |this: &mut Self, window, cx| {
            this.space = false;
            // Told before the frame is over, when a notification asks for
            // no other.
            cx.defer_in(window, |_, _, cx| cx.notify());
        });
        let mut markup = Markup {
            image,
            density,
            full: None,
            _load: load,
            opened,
            marks: Marks::new(list),
            tool: Tool::Arrow,
            ink: 0,
            selected: None,
            gesture: None,
            typing: None,
            zoom: Zoom::default(),
            space: false,
            layer: None,
            boxes: Vec::new(),
            stale: Vec::new(),
            drawing: None,
            requested: None,
            focus,
            _blur: blur,
        };
        markup.zoom = markup.stage(window).attachment_zoom();
        markup
    }

    fn natural(&self) -> (u32, u32) {
        match &self.image {
            Attachment::Image { width, height, .. } => ((*width).max(1), (*height).max(1)),
            _ => (1, 1),
        }
    }

    fn metrics(&self) -> Metrics {
        let (w, h) = self.natural();
        Metrics::of(w as f32, h as f32)
    }

    fn stage(&self, window: &Window) -> Stage {
        let (w, h) = self.natural();
        let rem = window.rem_size();
        let content = crate::titlebar::content_bounds(window);
        let (x, y) = (
            super::viewer::MARGIN_X.to_pixels(rem),
            super::viewer::MARGIN_Y.to_pixels(rem),
        );
        Stage {
            image: size(w as f32, h as f32),
            area: Bounds::new(
                content.origin + point(x, y),
                size(
                    (content.size.width - x * 2.).max(px(1.)),
                    (content.size.height - y * 2.).max(px(1.)),
                ),
            ),
            scale: window.scale_factor(),
            density: self.density,
        }
    }

    /// Where the picture is drawn, and screen pixels per image pixel.
    fn placed(&self, window: &Window) -> (Bounds<Pixels>, f32) {
        let stage = self.stage(window);
        let mut zoom = self.zoom;
        stage.settle(&mut zoom);
        let bounds = stage.bounds(&zoom);
        let per = f32::from(bounds.size.width) / self.natural().0 as f32;
        (bounds, per)
    }

    fn to_image(&self, at: Point<Pixels>, window: &Window) -> P {
        let (bounds, per) = self.placed(window);
        point(
            f32::from(at.x - bounds.origin.x) / per,
            f32::from(at.y - bounds.origin.y) / per,
        )
    }

    fn to_screen(p: P, bounds: Bounds<Pixels>, per: f32) -> Point<Pixels> {
        point(
            bounds.origin.x + px(p.x * per),
            bounds.origin.y + px(p.y * per),
        )
    }

    /// The marks as drawn now: with the one being drawn.
    fn shown(&self) -> Vec<Mark> {
        let mut list = self.marks.list.clone();
        if let Some(Gesture::Draw { mark, .. }) = &self.gesture {
            list.push(mark.clone());
        }
        list
    }

    fn draw_layer(&mut self, view: Preview, cx: &mut Context<Self>) {
        if self.drawing.is_some() || self.requested == Some(view) {
            return;
        }
        self.requested = Some(view);
        let list = self.shown();
        if list.is_empty() {
            if let Some((_, image)) = self.layer.take() {
                self.stale.push(image);
            }
            self.boxes.clear();
            return;
        }
        let skip = self.typing.as_ref().and_then(|t| t.ix);
        let task = cx.background_spawn(async move { raster::layer(view, &list, skip) });
        self.drawing = Some(cx.spawn(async move |this, cx| {
            let layer = task.await;
            this.update(cx, |this, cx| {
                this.drawing = None;
                if let Some(layer) = layer
                    && let Some(pixels) =
                        image::RgbaImage::from_raw(view.width, view.height, layer.bgra)
                {
                    let image = Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]));
                    if let Some((_, old)) = this.layer.replace((view, image)) {
                        this.stale.push(old);
                    }
                    this.boxes = layer.boxes;
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Gives up its bitmaps, for the GPU's atlas to drop.
    fn bitmaps(&mut self) -> Vec<Arc<RenderImage>> {
        (self.stale.drain(..))
            .chain(self.layer.take().map(|(_, image)| image))
            .chain(self.full.take())
            .collect()
    }

    /// Drops its bitmaps from the GPU's atlas, as it closes.
    fn release(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for image in self.bitmaps() {
            cx.drop_image(image, Some(window));
        }
    }

    /// The marks as they would be if the callout being typed were kept, if
    /// the visit changed them.
    fn changed(&self, cx: &App) -> Option<Vec<Mark>> {
        let mut list = self.marks.list.clone();
        if let Some(t) = &self.typing {
            match (Self::kept_text(t, cx), t.ix) {
                (Some(text), _) => Self::put_typed(&mut list, t, text),
                // An emptied callout goes, as keeping it would.
                (None, Some(ix)) if ix < list.len() => {
                    list.remove(ix);
                }
                (None, _) => {}
            }
        }
        (list != self.opened).then_some(list)
    }

    /// The text of the callout being typed as keeping it gives it, or
    /// `None` if that is empty.
    fn kept_text(t: &Typing, cx: &App) -> Option<String> {
        let typed: String = (t.editor.read(cx).text().chars())
            .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
            .collect();
        let mut text = chasm_model::browser_note::callout(&typed);
        if let Some(text) = &mut text
            && text.len() > chasm_model::browser_note::MAX_CALLOUT
        {
            let mut end = chasm_model::browser_note::MAX_CALLOUT;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            *text = chasm_model::browser_note::callout(text).unwrap_or_default();
        }
        text
    }

    /// Puts the callout being typed into `list` with `text`: a new one is
    /// added, and mark `ix` takes the text and ink.
    fn put_typed(list: &mut Vec<Mark>, t: &Typing, text: String) {
        match t.ix {
            Some(ix) => {
                if let Some(mark) = list.get_mut(ix) {
                    mark.ink = t.ink;
                    if let Shape::Callout { text: old, .. } = &mut mark.shape {
                        *old = text;
                    }
                }
            }
            None => list.push(Mark {
                shape: Shape::Callout { at: t.at, text },
                ink: t.ink,
            }),
        }
    }

    /// Ends what a change to the marks would cut across: the drag under
    /// way is dropped, and the callout being typed is kept.
    fn settle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.end_gesture(false, cx);
        self.commit_typing(window, cx);
    }

    fn done(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settle(window, cx);
        cx.emit(MarkupEvent::Done(self.marks.list.clone()));
    }

    /// Esc: drops a drag under way, and otherwise closes.
    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.gesture.is_some() {
            self.end_gesture(false, cx);
            return;
        }
        cx.emit(MarkupEvent::Cancel(self.changed(cx)));
    }

    fn pick_tool(&mut self, tool: Tool, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_typing(window, cx);
        self.tool = tool;
        if tool != Tool::Move {
            self.selected = None;
        }
        cx.notify();
    }

    /// The ink the swatches show and Cycle Ink moves on from: the callout
    /// being typed's, else the selected mark's, else the picked one.
    fn current_ink(&self) -> usize {
        match (&self.typing, self.selected) {
            (Some(t), _) => t.ink,
            (None, Some(ix)) => self.marks.list.get(ix).map_or(self.ink, |m| m.ink),
            (None, None) => self.ink,
        }
    }

    fn pick_ink(&mut self, ink: usize, cx: &mut Context<Self>) {
        self.ink = ink;
        if let Some(t) = &mut self.typing {
            t.ink = ink;
            // The ink is applied to a mark on commit, so Esc can drop it.
            if t.size > 0. {
                let size = t.size;
                t.editor
                    .update(cx, |e, cx| e.set_style(field_style(ink, size), cx));
            }
            cx.notify();
            return;
        }
        if let Some(ix) = self.selected.filter(|&ix| ix < self.marks.list.len()) {
            self.marks.edit(|l| l[ix].ink = ink);
            self.requested = None;
        }
        cx.notify();
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_none() {
            return;
        }
        self.settle(window, cx);
        if let Some(ix) = self
            .selected
            .take()
            .filter(|&ix| ix < self.marks.list.len())
        {
            self.marks.edit(|l| {
                l.remove(ix);
            });
        }
        self.requested = None;
        cx.notify();
    }

    fn step(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.settle(window, cx);
        let stepped = if back {
            self.marks.undo()
        } else {
            self.marks.redo()
        };
        if stepped {
            self.selected = None;
            self.requested = None;
            cx.notify();
        }
    }

    fn nudge(&mut self, dx: f32, dy: f32, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_none() {
            return;
        }
        self.settle(window, cx);
        if let Some(ix) = self.selected.filter(|&ix| ix < self.marks.list.len()) {
            self.marks
                .edit(|l| l[ix].shape = marks::moved(&l[ix].shape, point(dx, dy)));
            self.requested = None;
            cx.notify();
        }
    }

    fn zoom_with(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&Stage, &mut Zoom),
    ) {
        let stage = self.stage(window);
        stage.settle(&mut self.zoom);
        change(&stage, &mut self.zoom);
        stage.settle(&mut self.zoom);
        cx.notify();
    }

    fn step_zoom(&mut self, closer: bool, window: &Window, cx: &mut Context<Self>) {
        self.zoom_with(window, cx, |stage, zoom| {
            let level = stage.step(zoom, closer);
            stage.zoom_to(zoom, level, stage.area.center());
        });
    }

    fn magnify(&mut self, by: f32, at: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        self.zoom_with(window, cx, |stage, zoom| {
            stage.zoom_to(zoom, stage.level(zoom) * by.clamp(0.5, 2.), at);
        });
    }

    fn scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let at = event.position;
        let held = event.modifiers.platform || event.modifiers.control;
        match event.delta {
            ScrollDelta::Lines(by) | ScrollDelta::Pages(by) => {
                self.magnify((by.y * 0.2).exp(), at, window, cx)
            }
            ScrollDelta::Pixels(by) if held => {
                self.magnify((f32::from(by.y) * 0.01).exp(), at, window, cx)
            }
            ScrollDelta::Pixels(by) => self.zoom_with(window, cx, |_, zoom| zoom.pan += by),
        }
    }

    /// Starts typing a callout: mark `ix`, or a new one numbered at `p`.
    fn type_callout(
        &mut self,
        ix: Option<usize>,
        p: P,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let m = self.metrics();
        let (at, text, ink) = match ix.map(|ix| &self.marks.list[ix]) {
            Some(Mark {
                shape: Shape::Callout { at, text },
                ink,
            }) => (*at, text.clone(), *ink),
            Some(_) => return,
            None if marks::callouts(&self.marks.list).len()
                >= chasm_model::browser_note::MAX_CALLOUTS =>
            {
                return;
            }
            None => (marks::callout_at(p, &m), String::new(), self.ink),
        };
        let editor = cx.new(|cx| {
            let mut editor = chasm_ui::theme::editor(&text, move |_| field_style(ink, 12.), cx);
            let end = text.len();
            editor.select_range(end..end, cx);
            editor
        });
        // After the press that placed it, which focuses the overlay.
        let field = editor.focus_handle(cx);
        window.defer(cx, move |window, cx| window.focus(&field, cx));
        self.selected = ix;
        self.space = false;
        self.typing = Some(Typing {
            ix,
            at,
            ink,
            editor,
            size: 0.,
        });
        self.requested = None;
        cx.notify();
    }

    /// Keeps the callout being typed: an emptied one is removed.
    fn commit_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.typing.take() else {
            return;
        };
        match (t.ix, Self::kept_text(&t, cx)) {
            (_, Some(text)) => self.marks.edit(|l| Self::put_typed(l, &t, text)),
            (Some(ix), None) => {
                self.marks.edit(|l| {
                    if ix < l.len() {
                        l.remove(ix);
                    }
                });
                self.selected = None;
            }
            (None, None) => {}
        }
        window.focus(&self.focus, cx);
        self.requested = None;
        cx.notify();
    }

    fn cancel_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing.take().is_some() {
            window.focus(&self.focus, cx);
            self.requested = None;
            cx.notify();
        }
    }

    /// Ends the drag under way, keeping what it did if `keep`.
    fn end_gesture(&mut self, keep: bool, cx: &mut Context<Self>) {
        match self.gesture.take() {
            Some(Gesture::Draw { from, mark, .. }) if keep => {
                let m = self.metrics();
                let big = match &mark.shape {
                    Shape::Arrow { to, .. } => {
                        let d = *to - from;
                        (d.x * d.x + d.y * d.y).sqrt() > m.stroke * 2.
                    }
                    Shape::Box { to, .. } => {
                        (to.x - from.x).abs() > m.stroke && (to.y - from.y).abs() > m.stroke
                    }
                    _ => true,
                };
                if big {
                    self.marks.edit(|l| l.push(mark));
                }
            }
            Some(Gesture::Move { before, .. }) if keep => self.marks.record(before),
            Some(Gesture::Move { before, .. }) => self.marks.list = before,
            _ => {}
        }
        self.requested = None;
        cx.notify();
    }

    fn press(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing.is_some() {
            self.commit_typing(window, cx);
            return;
        }
        window.focus(&self.focus, cx);
        if self.space {
            self.gesture = Some(Gesture::Pan {
                at: event.position,
                pan: self.zoom.pan,
            });
            cx.notify();
            return;
        }
        let p = self.to_image(event.position, window);
        let m = self.metrics();
        let (_, per) = self.placed(window);
        let slack = 4. / per;
        let hit = marks::hit(&self.marks.list, p, slack, &m, &self.boxes);
        let callout = |ix: usize| matches!(self.marks.list[ix].shape, Shape::Callout { .. });
        let (w, h) = self.natural();
        let on_image = (0.0..w as f32).contains(&p.x) && (0.0..h as f32).contains(&p.y);
        let ink = self.ink;
        match self.tool {
            Tool::Move => match hit {
                Some(ix) if event.click_count >= 2 && callout(ix) => {
                    self.type_callout(Some(ix), p, window, cx)
                }
                Some(ix) => {
                    self.selected = Some(ix);
                    self.gesture = Some(Gesture::Move {
                        ix,
                        from: p,
                        origin: self.marks.list[ix].shape.clone(),
                        before: self.marks.list.clone(),
                    });
                }
                None => self.selected = None,
            },
            Tool::Text => match hit {
                Some(ix) if callout(ix) => self.type_callout(Some(ix), p, window, cx),
                _ if on_image => self.type_callout(None, p, window, cx),
                _ => {}
            },
            Tool::Arrow if on_image => {
                self.gesture = Some(Gesture::Draw {
                    from: p,
                    mark: Mark {
                        shape: Shape::Arrow { from: p, to: p },
                        ink,
                    },
                    straight: false,
                })
            }
            Tool::Box if on_image => {
                self.gesture = Some(Gesture::Draw {
                    from: p,
                    mark: Mark {
                        shape: Shape::Box { from: p, to: p },
                        ink,
                    },
                    straight: false,
                })
            }
            Tool::Highlight if on_image => {
                self.gesture = Some(Gesture::Draw {
                    from: p,
                    mark: Mark {
                        shape: Shape::Highlight { points: vec![p] },
                        ink,
                    },
                    straight: false,
                });
                self.requested = None;
            }
            Tool::Arrow | Tool::Box | Tool::Highlight => {}
        }
        cx.notify();
    }

    fn drag(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.gesture.is_none() {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.end_gesture(true, cx);
            return;
        }
        let p = self.to_image(event.position, window);
        let shift = event.modifiers.shift;
        let min_step = self.metrics().stroke * 0.5;
        match &mut self.gesture {
            Some(Gesture::Pan { at, pan }) => {
                let pan = *pan + (event.position - *at);
                self.zoom_with(window, cx, |_, zoom| zoom.pan = pan);
                return;
            }
            Some(Gesture::Draw {
                from,
                mark,
                straight,
            }) => match &mut mark.shape {
                Shape::Arrow { to, .. } => *to = if shift { marks::snap45(*from, p) } else { p },
                Shape::Box { to, .. } => *to = if shift { marks::square(*from, p) } else { p },
                Shape::Highlight { points } => {
                    if shift {
                        *points = vec![*from, marks::snap45(*from, p)];
                        *straight = true;
                    } else if *straight {
                        // Freehand again from where the stroke began.
                        *points = vec![*from, p];
                        *straight = false;
                    } else if (points.last()).is_none_or(|last| {
                        let d = p - *last;
                        (d.x * d.x + d.y * d.y).sqrt() >= min_step
                    }) {
                        points.push(p);
                    }
                }
                Shape::Callout { .. } => {}
            },
            Some(Gesture::Move {
                ix, from, origin, ..
            }) => {
                let shape = marks::moved(origin, p - *from);
                if let Some(mark) = self.marks.list.get_mut(*ix) {
                    mark.shape = shape;
                }
            }
            None => {}
        }
        self.requested = None;
        cx.notify();
    }

    fn release_press(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.gesture.is_some() {
            self.end_gesture(true, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let m = event.keystroke.modifiers;
        let bare = !(m.platform || m.control || m.alt || m.function || m.shift);
        if event.keystroke.key == "space" && bare && self.typing.is_none() && !self.space {
            self.space = true;
            cx.notify();
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "space" && self.space {
            self.space = false;
            cx.notify();
        }
    }

    /// The callout being typed, as its field over the picture.
    fn field(
        &mut self,
        bounds: Bounds<Pixels>,
        per: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let m = self.metrics();
        let number = match self.typing.as_ref()?.ix {
            Some(ix) => marks::number(&self.marks.list, ix),
            None => marks::callouts(&self.marks.list).len() + 1,
        };
        let t = self.typing.as_mut()?;
        let text_px = m.text * per;
        if (t.size - text_px).abs() > 0.01 {
            t.size = text_px;
            let ink = t.ink;
            t.editor
                .update(cx, |e, cx| e.set_style(field_style(ink, text_px), cx));
        }
        let text = t.editor.read(cx).text().to_owned();
        let lines = text.lines().count().max(1) + usize::from(text.ends_with('\n'));
        let width = marks::estimate(&text, &m).max(m.text * 3.) + m.text;
        let b = marks::callout_box(t.at, lines, width, &m);
        // Over the window's content, where the markup is.
        let at =
            Self::to_screen(t.at, bounds, per) - crate::titlebar::content_bounds(window).origin;
        let i = t.ink % ink::INKS.len();
        let badge = b.badge_r * 2. * per;
        Some(
            div()
                .absolute()
                .left(at.x - px(m.halo * per))
                .top(at.y - px(m.halo * per))
                .w(px(b.rect.w * per + m.halo * per * 2.))
                .min_h(px(b.rect.h * per + m.halo * per * 2.))
                .rounded(px((b.radius + m.halo) * per))
                .border(px(m.halo * 2. * per))
                .border_color(rgb(ink::halo(i)))
                .bg(ink::ink(i))
                .flex()
                .items_start()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .w(px((b.text_x - t.at.x) * per - m.halo * per))
                        .h(px(m.cap() * per - m.halo * per * 2.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size(px(badge))
                                .rounded_full()
                                .bg(rgb(ink::halo(i)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(ink::ink(i))
                                // Scaled to the image, as the callout is drawn into it.
                                .text_size(px(m.text * 0.78 * per)) // text-role: ok
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(SharedString::from(number.to_string())),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .pt(px((m.cap() - m.line()) / 2. * per - m.halo * per))
                        .pr(px(m.text * 0.5 * per))
                        .key_context(FIELD)
                        .on_action(cx.listener(|this, _: &CommitCallout, window, cx| {
                            this.commit_typing(window, cx)
                        }))
                        .on_action(cx.listener(|this, _: &CancelCallout, window, cx| {
                            this.cancel_typing(window, cx)
                        }))
                        .child(t.editor.clone()),
                )
                .into_any_element(),
        )
    }
}

/// The callout field's look, in ink `ink`, its text `size` pixels.
fn field_style(ink: usize, size: f32) -> chasm_editor::EditorStyle {
    let i = ink % ink::INKS.len();
    let on: gpui::Hsla = rgb(ink::on(i)).into();
    let role = style::ty::UI;
    chasm_editor::EditorStyle {
        font: gpui::Font {
            weight: gpui::FontWeight::SEMIBOLD,
            features: role.features(),
            ..gpui::font(role.family())
        },
        font_size: px(size.max(1.)),
        line_height: px(size.max(1.) * 1.3),
        text: on,
        caret: on,
        selection: on.opacity(0.3),
        inactive_selection: on.opacity(0.2),
        grow_rows: Some((1, 12)),
        ..chasm_ui::theme::Palette::current().inline_editor_style(role)
    }
}

impl gpui::Render for Markup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stage = self.stage(window);
        let mut zoom = self.zoom;
        stage.settle(&mut zoom);
        let level = stage.level(&zoom);
        let (bounds, per) = self.placed(window);
        // Over the window's content, inside the frame it draws itself.
        let content = crate::titlebar::content_bounds(window);
        let viewport = content.size;
        let (w, h) = self.natural();
        let local = Bounds::new(bounds.origin - content.origin, bounds.size);
        self.draw_layer(Preview::visible(local, viewport, (w, h), stage.scale), cx);
        for image in self.stale.drain(..) {
            cx.drop_image(image, Some(window));
        }
        let name = match &self.image {
            Attachment::Image { name: Some(n), .. } => n.clone(),
            _ => "Image".to_owned(),
        };
        let count = self.marks.list.len();
        let caption = match count {
            0 => format!("{name}  {w}×{h}"),
            1 => format!("{name}  {w}×{h} · 1 mark"),
            n => format!("{name}  {w}×{h} · {n} marks"),
        };

        // At `b` in window coordinates.
        let placed = |b: Bounds<Pixels>| {
            div()
                .absolute()
                .left(b.origin.x - content.origin.x)
                .top(b.origin.y - content.origin.y)
                .w(b.size.width)
                .h(b.size.height)
        };
        let source = match (&self.full, &self.image) {
            (Some(full), _) => Some(full.clone()),
            (None, image) => image
                .blob()
                .and_then(|b| super::attachments::images::cached(b, cx)),
        };
        let picture = placed(bounds)
            .debug_selector(|| "markup-picture".to_owned())
            .map(|d| match source {
                Some(source) => d.child(img(source).size_full().object_fit(ObjectFit::Fill)),
                None => d.bg(style::panel()),
            });
        let edge = placed(bounds.dilate(px(1.)))
            .border_1()
            .border_color(style::border());
        let layer = self.layer.clone().map(|(view, layer)| {
            placed(view.placed(bounds, per))
                .child(img(layer).size_full().object_fit(ObjectFit::Fill))
        });
        let m = self.metrics();
        let selection = self
            .selected
            .filter(|_| self.typing.is_none())
            .and_then(|ix| self.marks.list.get(ix).map(|mark| (ix, mark)))
            .map(|(ix, mark)| {
                let r = marks::bounds(mark, &m, self.boxes.get(ix).copied().flatten());
                let at = Self::to_screen(point(r.x, r.y), bounds, per);
                placed(Bounds::new(at, size(px(r.w * per), px(r.h * per))).dilate(px(4.)))
                    .border_1()
                    .border_dashed()
                    .border_color(style::accent())
                    .rounded(style::radius::R4)
            });
        let field = self.field(bounds, per, window, cx);

        let cursor = match (self.space, &self.gesture, self.tool) {
            (_, Some(Gesture::Pan { .. }), _) => CursorStyle::ClosedHand,
            (true, ..) => CursorStyle::OpenHand,
            (_, Some(Gesture::Move { .. }), _) => CursorStyle::ClosedHand,
            (_, _, Tool::Move) => CursorStyle::Arrow,
            (_, _, Tool::Text) => CursorStyle::IBeam,
            _ => CursorStyle::Crosshair,
        };

        let surface = || {
            div()
                .flex()
                .items_center()
                .rounded(style::radius::R8)
                .border_1()
                .border_color(style::border())
                .bg(style::panel())
                .shadow(crate::style::modal_shadow())
                .cursor(CursorStyle::Arrow)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        };
        let button = |id: SharedString, label: SharedString| {
            div()
                .id(id.clone())
                .debug_selector(move || id.to_string())
                .role(gpui::Role::Button)
                .aria_label(label)
                .flex_none()
                .h(style::height::H24)
                .min_w(style::height::H24)
                .px(style::space::S6)
                .flex()
                .items_center()
                .justify_center()
                .gap(style::space::S4)
                .rounded(style::radius::R5)
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .cursor_pointer()
                .hover(|s| s.bg(style::hover()).text_color(style::text()))
        };
        let glyph = |glyph| icon(glyph, style::icon::I11).text_color(style::muted());
        let rule = || {
            div()
                .flex_none()
                .w(px(1.))
                .h(style::height::H16)
                .mx(style::space::S2)
                .bg(style::border())
        };

        let tools =
            Tool::ALL.map(|tool| {
                let on = self.tool == tool;
                let glyph_for = match tool {
                    Tool::Move => Icon::Pointer,
                    Tool::Arrow => Icon::ArrowUpRight,
                    Tool::Box => Icon::Rectangle,
                    Tool::Highlight => Icon::Highlighter,
                    Tool::Text => Icon::Type,
                };
                button(
                    format!("markup-tool-{}", tool.label().to_lowercase()).into(),
                    tool.label().into(),
                )
                .when(on, |b| b.bg(style::sel()).text_color(style::text()))
                .child(icon(glyph_for, style::icon::I11).text_color(if on {
                    style::text()
                } else {
                    style::muted()
                }))
                .child(tool.label())
                .child(div().text_color(style::faint()).child(tool.key()))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.pick_tool(tool, window, cx)
                }))
                .into_any_element()
            });
        let current = self.current_ink();
        let swatches = (0..ink::INKS.len()).map(|i| {
            let on = current == i;
            div()
                .id(("markup-ink", i))
                .debug_selector(move || format!("markup-ink-{i}"))
                .role(gpui::Role::Button)
                .aria_label(ink::NAMES[i])
                .flex_none()
                .size(style::height::H24)
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .cursor_pointer()
                .when(on, |d| d.border_1().border_color(style::text()))
                .hover(|s| s.bg(style::hover()))
                .child(
                    div()
                        .size(style::r(14.))
                        .rounded_full()
                        .bg(ink::ink(i))
                        .border_1()
                        .border_color(style::edge()),
                )
                .tooltip_beside(move |_, cx| crate::tooltip::keyed(ink::NAMES[i], Some("C"), cx))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.pick_ink(i, cx)))
                .into_any_element()
        });
        let (can_undo, can_redo) = (self.marks.can_undo(), self.marks.can_redo());
        let at_fit = zoom.level.is_none();
        let reset = match at_fit {
            true => button("markup-actual".into(), "Actual size".into())
                .child("1:1")
                .when(stage.fits_actual(), |d| d.opacity(0.4))
                .tooltip_beside(|_, cx| crate::tooltip::keyed("Actual size", Some("1"), cx))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.zoom_with(window, cx, |stage, zoom| {
                        stage.zoom_to(zoom, 1., stage.area.center())
                    })
                })),
            false => button("markup-fit".into(), "Fit to window".into())
                .child("Fit")
                .tooltip_beside(|_, cx| crate::tooltip::keyed("Fit to window", Some("0"), cx))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.zoom_with(window, cx, |_, zoom| *zoom = Zoom::default())
                })),
        };
        let toolbar =
            surface()
                .max_w(viewport.width - super::viewer::MARGIN_X.to_pixels(window.rem_size()))
                .h(style::height::H32)
                .px(style::space::S4)
                .gap(style::space::S2)
                .children(tools)
                .child(rule())
                .children(swatches)
                .child(rule())
                .child(
                    button("markup-undo".into(), "Undo".into())
                        .child(glyph(Icon::Undo))
                        .when(!can_undo, |d| d.opacity(0.4))
                        .tooltip_beside(|_, cx| crate::tooltip::keyed("Undo", Some(UNDO_KEY), cx))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.step(true, window, cx)
                        })),
                )
                .child(
                    button("markup-redo".into(), "Redo".into())
                        .child(glyph(Icon::Redo))
                        .when(!can_redo, |d| d.opacity(0.4))
                        .tooltip_beside(|_, cx| crate::tooltip::keyed("Redo", Some(REDO_KEY), cx))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.step(false, window, cx)
                        })),
                )
                .child(rule())
                .child(
                    button("markup-zoom-out".into(), "Zoom out".into())
                        .child(glyph(Icon::Minus))
                        .tooltip_beside(|_, cx| crate::tooltip::keyed("Zoom out", Some("-"), cx))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.step_zoom(false, window, cx)
                        })),
                )
                .child(
                    div()
                        .flex_none()
                        .w(style::r(40.))
                        .flex()
                        .justify_center()
                        .ty(style::ty::CAPTION)
                        .text_color(style::text())
                        .debug_selector(|| "markup-level".to_owned())
                        .child(SharedString::from(format!("{:.0}%", level * 100.))),
                )
                .child(
                    button("markup-zoom-in".into(), "Zoom in".into())
                        .child(glyph(Icon::Plus))
                        .tooltip_beside(|_, cx| crate::tooltip::keyed("Zoom in", Some("+"), cx))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.step_zoom(true, window, cx)
                        })),
                )
                .child(reset);
        let title = surface()
            .h(style::height::H32)
            .px(style::space::S10)
            .max_w(viewport.width / 2.)
            .ty(style::ty::CAPTION)
            .text_color(style::text())
            .debug_selector(|| "markup-caption".to_owned())
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(SharedString::from(caption)),
            );
        let actions = surface()
            .h(style::height::H32)
            .px(style::space::S4)
            .gap(style::space::S4)
            .child(
                ui::button("markup-cancel", "Cancel", Tone::Secondary, true)
                    .h(style::height::H24)
                    .debug_selector(|| "markup-cancel".to_owned())
                    .child(ui::kbd("esc", Cap::Fill))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.end_gesture(false, cx);
                        let changed = this.changed(cx);
                        cx.emit(MarkupEvent::Cancel(changed));
                    })),
            )
            .child(
                ui::button("markup-done", "Done", Tone::Primary, true)
                    .h(style::height::H24)
                    .child(ui::kbd(DONE_KEY, Cap::OnAccent))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.done(window, cx)))
                    .children(crate::control::maybe_target(|| "markup-done")),
            );

        let context = if self.typing.is_some() {
            CONTEXT.to_owned()
        } else {
            format!("{CONTEXT} {CANVAS}")
        };
        let shown: SharedString = "markup".into();
        div()
            .id("markup")
            .key_context(context.as_str())
            .track_focus(&self.focus)
            .role(gpui::Role::Dialog)
            .aria_label(SharedString::from(format!("Mark up {name}")))
            .on_action(cx.listener(|this, _: &MarkupDone, window, cx| this.done(window, cx)))
            .on_action(cx.listener(|this, _: &MarkupCancel, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &PickMoveTool, window, cx| {
                this.pick_tool(Tool::Move, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PickArrowTool, window, cx| {
                this.pick_tool(Tool::Arrow, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PickBoxTool, window, cx| {
                this.pick_tool(Tool::Box, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PickHighlightTool, window, cx| {
                this.pick_tool(Tool::Highlight, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PickTextTool, window, cx| {
                this.pick_tool(Tool::Text, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CycleInk, _, cx| {
                this.pick_ink((this.current_ink() + 1) % ink::INKS.len(), cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteMark, window, cx| this.delete(window, cx)))
            .on_action(cx.listener(|this, _: &UndoMark, window, cx| this.step(true, window, cx)))
            .on_action(cx.listener(|this, _: &RedoMark, window, cx| this.step(false, window, cx)))
            .on_action(
                cx.listener(|this, _: &NudgeLeft, window, cx| this.nudge(-1., 0., window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NudgeRight, window, cx| this.nudge(1., 0., window, cx)),
            )
            .on_action(cx.listener(|this, _: &NudgeUp, window, cx| this.nudge(0., -1., window, cx)))
            .on_action(
                cx.listener(|this, _: &NudgeDown, window, cx| this.nudge(0., 1., window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NudgeLeftFar, window, cx| this.nudge(-10., 0., window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NudgeRightFar, window, cx| this.nudge(10., 0., window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NudgeUpFar, window, cx| this.nudge(0., -10., window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NudgeDownFar, window, cx| this.nudge(0., 10., window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ZoomImageIn, window, cx| this.step_zoom(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ZoomImageOut, window, cx| this.step_zoom(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &FitImage, window, cx| {
                this.zoom_with(window, cx, |_, zoom| *zoom = Zoom::default())
            }))
            .on_action(cx.listener(|this, _: &ActualImageSize, window, cx| {
                this.zoom_with(window, cx, |stage, zoom| {
                    stage.zoom_to(zoom, 1., stage.area.center())
                })
            }))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::press))
            .on_mouse_move(cx.listener(Self::drag))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::release_press))
            .on_scroll(cx.listener(Self::scroll))
            .on_pinch(cx.listener(|this, event: &PinchEvent, window, cx| {
                this.magnify(1. + event.delta, event.position, window, cx)
            }))
            .occlude()
            .child(chasm_ui::float::mark())
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .overflow_hidden()
            .bg(style::lightbox_scrim())
            .map(|d| crate::titlebar::rounded(d, crate::titlebar::content_corners(window)))
            .cursor(cursor)
            .child(edge)
            .child(picture)
            .children(layer)
            .children(selection)
            .children(field)
            .child(
                div()
                    .absolute()
                    .top(style::space::S12)
                    .left(style::space::S12)
                    .child(title),
            )
            .child(
                div()
                    .absolute()
                    .top(style::space::S12)
                    .right(style::space::S12)
                    .child(actions),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(style::space::S12)
                    .flex()
                    .justify_center()
                    .child(toolbar),
            )
            .child(Hover::appearance(shown.clone()))
            .map(|d| Hover::appearing(d, &shown))
    }
}

/// A draft image marked up: the image the marks are drawn on, and them.
#[derive(Clone)]
pub(super) struct Memory {
    pub original: Attachment,
    pub marks: Vec<Mark>,
}

/// The markup open over the chat.
pub(super) struct Open {
    view: Entity<Markup>,
    /// None for a local preview whose marked copy goes into the draft.
    target: Option<Attachment>,
    original: Attachment,
    restore: Option<FocusHandle>,
    _events: Subscription,
}

/// A markup closed with its changes, which the toast's Undo opens again.
pub(super) struct Discarded {
    target: Attachment,
    original: Attachment,
    marks: Vec<Mark>,
}

/// The chat asks its host to say the markup was discarded, with an Undo
/// that opens it again ([`ChatView::reopen_markup`]).
pub struct MarkupDiscarded;

impl EventEmitter<MarkupDiscarded> for ChatView {}

/// The chat's markup state.
#[derive(Default)]
pub(super) struct State {
    pub open: Option<Open>,
    /// The marks of each draft image marked up, by its blob.
    pub memory: HashMap<BlobId, Memory>,
    pub discarded: Option<Discarded>,
    /// When the toast's Undo asked for the markup back. The ask lapses if
    /// the chat isn't drawn soon after.
    pub reopen: Option<Instant>,
    /// The flattens in flight, by the blob of the draft image each is for.
    /// The draft isn't sent while any runs.
    pub flattening: HashMap<BlobId, Task<()>>,
}

/// How long a toast's Undo waits for the chat to be drawn.
const REOPEN_WINDOW: Duration = Duration::from_secs(2);

impl ChatView {
    /// Whether an image is being marked up, or its marks drawn into it.
    pub fn marking_up(&self) -> bool {
        self.marking.open.is_some() || !self.marking.flattening.is_empty()
    }

    /// How many marks draft image `a` was drawn with, if it was marked up
    /// here.
    pub(super) fn marked(&self, a: &Attachment) -> Option<usize> {
        let blob = a.blob()?;
        (self.marking.memory.get(blob)).map(|m| m.marks.len())
    }

    /// Opens draft image `target` to mark it up: the image it was drawn
    /// on with its marks, if it was marked up here.
    pub(super) fn open_markup(
        &mut self,
        target: &Attachment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !target.is_image() || self.answering.is_some() || self.mode != super::Mode::Active {
            return;
        }
        let (original, list) = match target.blob().and_then(|b| self.marking.memory.get(b)) {
            Some(m) => (m.original.clone(), m.marks.clone()),
            None => (target.clone(), Vec::new()),
        };
        self.show_markup(Some(target.clone()), original, list, window, cx);
    }

    pub(super) fn show_markup(
        &mut self,
        target: Option<Attachment>,
        original: Attachment,
        list: Vec<Mark>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_markup(window, cx);
        if target.is_some() {
            self.dismiss_viewer(window, cx);
        }
        let restore = window.focused(cx);
        let opened = target
            .as_ref()
            .and_then(Attachment::blob)
            .and_then(|b| self.marking.memory.get(b))
            .map(|m| m.marks.clone())
            .unwrap_or_default();
        let view = cx.new(|cx| Markup::new(original.clone(), list, opened, window, cx));
        let events =
            cx.subscribe_in(
                &view,
                window,
                |this, _, event: &MarkupEvent, window, cx| match event {
                    MarkupEvent::Done(list) => this.finish_markup(list.clone(), window, cx),
                    MarkupEvent::LoadFailed => {
                        if let Some(viewer) = &mut this.viewer {
                            viewer.markup_error = Some("Couldn't load the image for markup".into());
                            this.close_markup(window, cx);
                        }
                    }
                    MarkupEvent::Cancel(changed) => {
                        let open = this.close_markup(window, cx);
                        if let Some(Open {
                            target: Some(target),
                            original,
                            ..
                        }) = open
                            && let Some(marks) = changed
                        {
                            this.marking.discarded = Some(Discarded {
                                target,
                                original,
                                marks: marks.clone(),
                            });
                            cx.emit(MarkupDiscarded);
                        }
                    }
                },
            );
        self.marking.open = Some(Open {
            view,
            target,
            original,
            restore,
            _events: events,
        });
        cx.notify();
    }

    /// Closes the markup and restores focus, including to a local preview.
    fn close_markup(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Open> {
        let open = self.marking.open.take()?;
        open.view.update(cx, |m, cx| m.release(window, cx));
        if let Some(restore) = &open.restore {
            window.focus(restore, cx);
        }
        cx.notify();
        Some(open)
    }

    /// Drops the open markup's bitmaps from the GPU's atlas, as the chat
    /// goes.
    pub(super) fn release_markup(&mut self, cx: &mut App) {
        if let Some(open) = self.marking.open.take() {
            let images = open.view.update(cx, |m, _| m.bitmaps());
            cx.defer(move |cx| {
                for image in images {
                    cx.drop_image(image, None);
                }
            });
        }
    }

    /// The Undo of "Markup discarded": the markup opens again with the
    /// marks it closed with, once the chat is drawn.
    pub fn reopen_markup(&mut self, cx: &mut Context<Self>) {
        if self.marking.discarded.is_some() {
            self.marking.reopen = Some(Instant::now());
            cx.notify();
        }
    }

    pub(super) fn reopen_discarded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(asked) = self.marking.reopen.take() else {
            return;
        };
        if asked.elapsed() > REOPEN_WINDOW {
            return;
        }
        let Some(d) = self.marking.discarded.take() else {
            return;
        };
        if self.draft_attachments(cx).contains(&d.target) {
            self.show_markup(Some(d.target), d.original, d.marks, window, cx);
        }
    }

    /// Draws `list` into the image off the main thread, and puts the
    /// result in the draft, replacing only images opened from the draft.
    fn finish_markup(&mut self, list: Vec<Mark>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Open {
            target, original, ..
        }) = self.close_markup(window, cx)
        else {
            return;
        };
        if target.is_none() {
            if list.is_empty() || !self.can_mark_local(cx) {
                return;
            }
            self.dismiss_viewer(window, cx);
        }
        // Focus the composer before rendering so typing can continue.
        let handle = self.editor.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        if let Some(target) = &target {
            let remembered = target
                .blob()
                .and_then(|b| self.marking.memory.get(b))
                .map_or(&[][..], |m| m.marks.as_slice());
            if remembered == list {
                return;
            }
            if list.is_empty() {
                self.replace_attachment(target, original, window, cx);
                return;
            }
        }
        let Some(paths) = super::attachments::paths(cx) else {
            return;
        };
        let Attachment::Image {
            blob,
            width,
            height,
            name,
            layout,
            ..
        } = original.clone()
        else {
            return;
        };
        let density = super::attachments::images::density(&original, cx);
        let callouts = marks::callouts(&list);
        let drawn = list.clone();
        let task = cx.background_spawn(async move {
            let path = chasm_core::attachments::path(&paths, blob.as_str());
            let bytes = std::fs::read(&path).map_err(|e| format!("cannot read the image: {e}"))?;
            let png = raster::flatten(&bytes, width, height, &drawn, density)?;
            let made = super::attachments::import(
                &paths,
                super::attachments::Pending::Image { bytes: png, name },
            )?;
            Ok::<_, String>(match made {
                Attachment::Image {
                    blob,
                    media_type,
                    width,
                    height,
                    bytes,
                    name,
                    ..
                } => Attachment::Image {
                    blob,
                    media_type,
                    width,
                    height,
                    bytes,
                    name,
                    layout,
                    callouts: (!callouts.is_empty()).then_some(callouts),
                },
                other => other,
            })
        });
        let Some(target) = target else {
            let session = self.session;
            let import = cx.spawn(async move |this, cx| {
                let made = task.await;
                if let Ok(image) = &made
                    && let Some(blob) = image.blob()
                {
                    let _ = this.update(cx, |this, _| {
                        this.marking.memory.insert(
                            blob.clone(),
                            Memory {
                                original,
                                marks: list,
                            },
                        );
                    });
                }
                vec![made]
            });
            self.actions.update(cx, |a, cx| {
                a.queue_import(session, a.editing(session), import, cx)
            });
            return;
        };
        let window_handle = window.window_handle();
        let Some(key) = target.blob().cloned() else {
            return;
        };
        let done = key.clone();
        let flatten = cx.spawn(async move |this, cx| {
            let mut made = task.await;
            // The tile shows the old picture until it has the new one.
            if let Ok(made) = &made
                && let Some(preview) = cx.update(|cx| super::attachments::preview(made, cx))
            {
                preview.await;
            }
            if let Ok(image) = made {
                let sending = this.update(cx, |this, cx| {
                    this.actions
                        .read(cx)
                        .upload(vec![crate::remote_files::Upload::new(image)], cx)
                });
                made = match sending {
                    Ok(sending) => sending.await.remove(0),
                    Err(_) => return,
                };
            }
            cx.update_window(window_handle, |_, window, cx| {
                this.update(cx, |this, cx| {
                    this.marking.flattening.remove(&done);
                    cx.notify();
                    match made {
                        Ok(made) => {
                            if let Some(blob) = made.blob().cloned() {
                                this.marking.memory.insert(
                                    blob,
                                    Memory {
                                        original,
                                        marks: list,
                                    },
                                );
                            }
                            this.replace_attachment(&target, made, window, cx);
                        }
                        Err(e) => {
                            let session = this.session;
                            this.actions.update(cx, |a, cx| {
                                a.set_notice(
                                    session,
                                    format!("Couldn't mark up the image: {e}"),
                                    cx,
                                )
                            });
                        }
                    }
                })
                .ok();
            })
            .ok();
        });
        self.marking.flattening.insert(key, flatten);
    }

    /// The markup over the window, while open.
    pub(super) fn render_markup(&self, window: &Window) -> Option<AnyElement> {
        let open = self.marking.open.as_ref()?;
        Some(
            deferred(
                anchored()
                    // Inside the window's own frame, where it draws one.
                    .position(crate::titlebar::content_bounds(window).origin)
                    .child(open.view.clone()),
            )
            .with_priority(3)
            .into_any_element(),
        )
    }

    /// Whether the markup is open.
    #[cfg(test)]
    pub(super) fn markup_view(&self) -> Option<Entity<Markup>> {
        self.marking.open.as_ref().map(|o| o.view.clone())
    }
}

#[cfg(test)]
impl Markup {
    pub(super) fn marks(&self) -> &[Mark] {
        &self.marks.list
    }

    pub(super) fn tool(&self) -> Tool {
        self.tool
    }

    pub(super) fn typing(&self) -> bool {
        self.typing.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::tests::{asked, chips, live, store};
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    /// A chat whose draft has one 400×300 image.
    fn drafted(
        cx: &mut TestAppContext,
    ) -> (
        Entity<ChatView>,
        VisualTestContext,
        tempfile::TempDir,
        Attachment,
    ) {
        let (chat, mut window_cx) = asked(cx, live(1, ""));
        let cx = &mut window_cx;
        let (home, paths) = store(cx);
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(400, 300, image::Rgba([200, 200, 200, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let pending = super::super::attachments::Pending::Image {
            bytes: png,
            name: Some("shot.png".into()),
        };
        let image = super::super::attachments::import(&paths, pending).unwrap();
        chat.update(cx, |chat, cx| {
            let session = chat.session;
            (chat.actions).update(cx, |a, cx| {
                a.set_attachments(session, vec![image.clone()], cx)
            });
        });
        cx.run_until_parked_with_frame();
        (chat, window_cx, home, image)
    }

    fn open(
        chat: &Entity<ChatView>,
        image: &Attachment,
        cx: &mut VisualTestContext,
    ) -> Entity<Markup> {
        chat.update_in(cx, |chat, window, cx| chat.open_markup(image, window, cx));
        cx.run_until_parked_with_frame();
        chat.read_with(cx, |chat, _| chat.markup_view())
            .expect("the markup opens")
    }

    /// A point `x`, `y` of the way across the picture.
    fn on_picture(cx: &mut VisualTestContext, x: f32, y: f32) -> Point<Pixels> {
        let b = cx
            .debug_bounds("markup-picture")
            .expect("the picture shows");
        point(
            b.origin.x + b.size.width * x,
            b.origin.y + b.size.height * y,
        )
    }

    /// Counts the chat's [`MarkupDiscarded`] events.
    fn count_discards(
        chat: &Entity<ChatView>,
        cx: &mut VisualTestContext,
    ) -> std::rc::Rc<std::cell::Cell<usize>> {
        let discarded = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = discarded.clone();
        cx.update(|_, cx| {
            cx.subscribe(chat, move |_, _: &MarkupDiscarded, _| {
                counted.set(counted.get() + 1)
            })
            .detach();
        });
        discarded
    }

    fn drag(cx: &mut VisualTestContext, from: Point<Pixels>, to: Point<Pixels>) {
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        let mid = point((from.x + to.x) / 2., (from.y + to.y) / 2.);
        for at in [mid, to] {
            cx.simulate_mouse_move(at, MouseButton::Left, Modifiers::none());
        }
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        cx.run_until_parked_with_frame();
    }

    #[gpui::test]
    fn done_puts_the_marked_image_in_the_draft_as_one_undo_step(cx: &mut TestAppContext) {
        let (chat, mut cx, _home, image) = drafted(cx);
        let cx = &mut cx;
        let markup = open(&chat, &image, cx);
        assert_eq!(markup.read_with(cx, |m, _| m.tool()), Tool::Arrow);
        let (a, b) = (on_picture(cx, 0.2, 0.2), on_picture(cx, 0.6, 0.5));
        drag(cx, a, b);
        // The tool stays for the next mark.
        let (a, b) = (on_picture(cx, 0.1, 0.8), on_picture(cx, 0.4, 0.9));
        drag(cx, a, b);
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 2);
        // A callout, typed where it is placed.
        cx.simulate_keystrokes("t");
        let at = on_picture(cx, 0.7, 0.2);
        cx.simulate_click(at, Modifiers::none());
        assert!(markup.read_with(cx, |m, _| m.typing()));
        // Letters are its text, not tools.
        cx.simulate_input("save at ");
        cx.simulate_keystrokes("shift-enter");
        cx.simulate_input("top");
        cx.simulate_keystrokes("enter");
        assert!(!markup.read_with(cx, |m, _| m.typing()));
        assert_eq!(markup.read_with(cx, |m, _| m.tool()), Tool::Text);
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 3);

        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
        cx.run_until_parked_with_frame();
        assert!(chat.read_with(cx, |chat, _| chat.markup_view()).is_none());
        let marked = chips(&chat, cx);
        let [
            Attachment::Image {
                blob,
                width: 400,
                height: 300,
                name,
                callouts,
                ..
            },
        ] = &marked[..]
        else {
            panic!("{marked:?}")
        };
        assert_ne!(Some(blob), image.blob());
        assert_eq!(name.as_deref(), Some("shot.png"));
        assert_eq!(callouts.as_deref(), Some(&["save at\ntop".to_owned()][..]));
        assert_eq!(
            chat.read_with(cx, |chat, _| chat.marked(&marked[0])),
            Some(3)
        );
        // The composer has focus, and its undo brings the image back.
        cx.simulate_keystrokes(chasm_editor::secondary!("z"));
        assert_eq!(chips(&chat, cx), std::slice::from_ref(&image));
        cx.simulate_keystrokes(chasm_editor::secondary!("shift-z"));
        assert_eq!(chips(&chat, cx), marked);

        // Opened again, it shows the image it drew on with its marks.
        let markup = open(&chat, &marked[0], cx);
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 3);
        markup.read_with(cx, |m, _| assert_eq!(&m.image, &image));
        // Its marks are editable, though their history is this visit's.
        assert!(!markup.read_with(cx, |m, _| m.marks.can_undo()));
        // Taking every mark away puts the image back as it was.
        markup.update(cx, |m, _| m.marks.edit(|l| l.clear()));
        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
        cx.run_until_parked_with_frame();
        assert_eq!(chips(&chat, cx), std::slice::from_ref(&image));
    }

    #[gpui::test]
    fn cancel_changes_nothing_and_its_undo_reopens_the_marks(cx: &mut TestAppContext) {
        let (chat, mut cx, _home, image) = drafted(cx);
        let cx = &mut cx;
        let discarded = count_discards(&chat, cx);
        // Closed unchanged, it says nothing.
        open(&chat, &image, cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked_with_frame();
        assert!(chat.read_with(cx, |chat, _| chat.markup_view()).is_none());
        assert_eq!(discarded.get(), 0);

        let markup = open(&chat, &image, cx);
        cx.simulate_keystrokes("r");
        let (a, b) = (on_picture(cx, 0.2, 0.2), on_picture(cx, 0.6, 0.5));
        drag(cx, a, b);
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 1);
        // A click on the scrim around the picture keeps it open.
        cx.simulate_click(point(px(4.), px(200.)), Modifiers::none());
        assert!(chat.read_with(cx, |chat, _| chat.markup_view()).is_some());
        // Esc ends a drag first.
        cx.simulate_mouse_down(a, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(b, MouseButton::Left, Modifiers::none());
        cx.simulate_keystrokes("escape");
        assert!(chat.read_with(cx, |chat, _| chat.markup_view()).is_some());
        cx.simulate_mouse_up(b, MouseButton::Left, Modifiers::none());
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 1);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked_with_frame();
        assert!(chat.read_with(cx, |chat, _| chat.markup_view()).is_none());
        assert_eq!(chips(&chat, cx), std::slice::from_ref(&image));
        assert_eq!(discarded.get(), 1);

        chat.update(cx, |chat, cx| chat.reopen_markup(cx));
        cx.run_until_parked_with_frame();
        let markup = chat.read_with(cx, |chat, _| chat.markup_view()).unwrap();
        assert!(matches!(
            markup.read_with(cx, |m, _| m.marks().to_vec())[..],
            [Mark {
                shape: Shape::Box { .. },
                ink: 0
            }]
        ));
        // Cancelled again, they are still changes the image hasn't got.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked_with_frame();
        assert_eq!(discarded.get(), 2);
    }

    #[gpui::test]
    fn undo_while_a_callout_is_typed_leaves_no_stale_index(cx: &mut TestAppContext) {
        let (chat, mut cx, _home, image) = drafted(cx);
        let cx = &mut cx;
        let markup = open(&chat, &image, cx);
        let (a, b) = (on_picture(cx, 0.2, 0.2), on_picture(cx, 0.6, 0.5));
        drag(cx, a, b);
        cx.simulate_keystrokes("t");
        let at = on_picture(cx, 0.7, 0.2);
        cx.simulate_click(at, Modifiers::none());
        cx.simulate_input("one");
        cx.simulate_keystrokes("enter");
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 2);
        // Typing the callout again, at index 1, while Undo takes it away.
        markup.update_in(cx, |m, window, cx| {
            m.type_callout(Some(1), point(0., 0.), window, cx)
        });
        cx.run_until_parked_with_frame();
        let undo = cx
            .debug_bounds("markup-undo")
            .expect("the undo button shows");
        cx.simulate_click(undo.center(), Modifiers::none());
        cx.run_until_parked_with_frame();
        assert!(!markup.read_with(cx, |m, _| m.typing()));
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 1);
    }

    #[gpui::test]
    fn undo_during_a_move_drag_drops_the_drag(cx: &mut TestAppContext) {
        let (chat, mut cx, _home, image) = drafted(cx);
        let cx = &mut cx;
        let markup = open(&chat, &image, cx);
        let (a, b) = (on_picture(cx, 0.2, 0.2), on_picture(cx, 0.6, 0.5));
        drag(cx, a, b);
        let (a, b) = (on_picture(cx, 0.1, 0.8), on_picture(cx, 0.4, 0.9));
        drag(cx, a, b);
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 2);
        // Grab the second arrow, then undo its drawing mid-drag.
        cx.simulate_keystrokes("v");
        let (on, up) = (on_picture(cx, 0.25, 0.85), on_picture(cx, 0.3, 0.6));
        cx.simulate_mouse_down(on, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(up, MouseButton::Left, Modifiers::none());
        cx.simulate_keystrokes(chasm_editor::secondary!("z"));
        let rest = on_picture(cx, 0.5, 0.6);
        cx.simulate_mouse_move(rest, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(rest, MouseButton::Left, Modifiers::none());
        cx.run_until_parked_with_frame();
        assert_eq!(markup.read_with(cx, |m, _| m.marks().len()), 1);
    }

    #[gpui::test]
    fn cancel_while_typing_a_callout_says_it_was_discarded(cx: &mut TestAppContext) {
        let (chat, mut cx, _home, image) = drafted(cx);
        let cx = &mut cx;
        let discarded = count_discards(&chat, cx);
        open(&chat, &image, cx);
        cx.simulate_keystrokes("t");
        let at = on_picture(cx, 0.5, 0.5);
        cx.simulate_click(at, Modifiers::none());
        cx.run_until_parked_with_frame();
        cx.simulate_input("unsaved");
        let cancel = cx
            .debug_bounds("markup-cancel")
            .expect("the cancel button shows");
        cx.simulate_click(cancel.center(), Modifiers::none());
        cx.run_until_parked_with_frame();
        assert!(chat.read_with(cx, |chat, _| chat.markup_view()).is_none());
        assert_eq!(discarded.get(), 1);
        assert_eq!(chips(&chat, cx), std::slice::from_ref(&image));
    }

    #[gpui::test]
    fn images_marked_up_back_to_back_are_both_replaced(cx: &mut TestAppContext) {
        let (chat, mut cx, _home, first) = drafted(cx);
        let cx = &mut cx;
        let paths = cx
            .update(|_, cx| super::super::attachments::paths(cx))
            .unwrap();
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(400, 300, image::Rgba([20, 90, 200, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let second = super::super::attachments::import(
            &paths,
            super::super::attachments::Pending::Image {
                bytes: png,
                name: Some("other.png".into()),
            },
        )
        .unwrap();
        chat.update(cx, |chat, cx| {
            let session = chat.session;
            let list = vec![first.clone(), second.clone()];
            (chat.actions).update(cx, |a, cx| a.set_attachments(session, list, cx));
        });
        cx.run_until_parked_with_frame();
        let markup = open(&chat, &first, cx);
        let (a, b) = (on_picture(cx, 0.2, 0.2), on_picture(cx, 0.6, 0.5));
        drag(cx, a, b);
        let list = markup.read_with(cx, |m, _| m.marks().to_vec());
        chat.update_in(cx, |chat, window, cx| {
            chat.finish_markup(list.clone(), window, cx);
            // The first is still being drawn when the second is done.
            chat.open_markup(&second, window, cx);
            chat.finish_markup(list.clone(), window, cx);
            assert!(chat.composer_importing(cx));
        });
        cx.run_until_parked_with_frame();
        let marked = chips(&chat, cx);
        assert_eq!(marked.len(), 2);
        assert!(marked.iter().all(|a| a != &first && a != &second));
        assert!(
            marked
                .iter()
                .all(|a| chat.read_with(cx, |c, _| c.marked(a)) == Some(1))
        );
        assert!(!chat.read_with(cx, |c, cx| c.composer_importing(cx)));
    }

    #[gpui::test]
    fn markup_and_viewer_draw_in_a_blank_session(cx: &mut TestAppContext) {
        let (chat, mut cx, _home, image) = drafted(cx);
        let cx = &mut cx;
        chat.update(cx, |chat, cx| {
            let mut f = crate::chat::tests::facts(chasm_model::Harness::Claude, "/tmp".into());
            f.blank = true;
            chat.facts = Some(f);
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert!(
            chat.read_with(cx, |chat, cx| chat.blank_facts(cx).is_some()),
            "session should be blank"
        );

        open(&chat, &image, cx);
        assert!(
            cx.debug_bounds("markup-picture").is_some(),
            "markup overlay must draw over a blank session"
        );
        cx.simulate_keystrokes("escape");
        cx.run_until_parked_with_frame();
        assert!(chat.read_with(cx, |chat, _| chat.markup_view()).is_none());

        chat.update_in(cx, |chat, window, cx| {
            chat.open_image(image.clone(), window, cx)
        });
        cx.run_until_parked_with_frame();
        assert!(
            cx.debug_bounds("image-caption").is_some(),
            "image viewer must draw over a blank session"
        );
    }
}
