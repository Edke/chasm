//! Mouse and trackpad on a terminal view: reports to the program, local
//! selection, scrollback and hyperlinks.
//!
//! A button press picks who gets the whole gesture, through its release:
//!
//! 1. ⌘ (Ctrl off macOS) on a link, an OSC 8 one, a plain URL or a file
//!    reference in the text (see [`crate::links`]), opens it on release
//!    over the same link, even when the program asked for mouse reports.
//!    The view's [`LinkRouter`](crate::view::LinkRouter) says which links open and where, and
//!    Shift held too inverts where; without one, `http`, `https` and
//!    `file` URLs open. Holding ⌘ underlines the whole link, shows a
//!    pointing hand and a hint of where it goes. A right click on a URL
//!    asks for its menu (open, copy) unless the program has the mouse and
//!    ⌘, Shift and Option are up.
//! 2. When the program asked for mouse reports and the view shows the live
//!    screen, the program gets presses, releases and motion as cells, for
//!    the shim to encode. Shift or Option keeps the gesture local.
//! 3. Otherwise the left button selects: drag for cells, double-click for
//!    words, triple-click for lines. Shift-click extends the selection
//!    there. Dragging past the top or bottom edge scrolls. With
//!    [`TerminalSettings::copy_on_select`] on, the release copies a selection that isn't
//!    empty, which stays selected.
//!
//! The wheel goes to the program when it can take input, the view is
//! live, no selection is being dragged, neither Shift nor Option is held,
//! and the program asked for mouse reports or, on the alternate screen,
//! for alternate scroll (the shim sends it arrow keys). Otherwise it
//! scrolls through the primary screen's history. A program that exited,
//! or whose connection failed, gets no mouse reports.

use std::ops::Range;
use std::time::Duration;

use chasm_shim_protocol::{Button, InputEvent, Modes, MouseKind};
use chasm_ui::tokens::ty::{self, Typed};
use chasm_ui::tokens::{border, color};
use gpui::{
    App, Context, CursorStyle, DispatchPhase, Div, Entity, Focusable, Hitbox, InteractiveElement,
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Point, ScrollDelta, ScrollEvent, SharedString, Styled, Task, TouchPhase, Window, actions, div,
    point, px,
};

use crate::geometry::CellGeometry;
use crate::keyboard::{KEY_CONTEXT, Scroll, mods};
use crate::links::{self, Link, Target};
use crate::pane::TerminalSettings;
use crate::selection::{Mode, Point as SelectionPoint, Selection};
use crate::view::{CopyTargets, TerminalView, ViewRequest};

actions!(
    terminal,
    [
        /// Copies the selection to the clipboard.
        Copy
    ]
);

/// How often dragging past an edge scrolls.
const AUTOSCROLL_EVERY: Duration = Duration::from_millis(50);
/// Lines a wheel notch scrolls through history.
const LINES_PER_NOTCH: f32 = 3.;
/// Wheel reports sent for one scroll event at most.
const MAX_REPORTS: i32 = 10;

#[derive(Debug, Default)]
enum Gesture {
    #[default]
    None,
    /// The program gets this button's motion and release.
    Report {
        button: Button,
        cell: (u16, u16),
    },
    Select,
    /// ⌘ pressed on this link, with Shift if `inverted`.
    Link {
        link: Link,
        inverted: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    /// To the program: both axes as mouse reports, or only vertical steps
    /// for alternate scroll, which the shim sends as arrow keys.
    Program {
        horizontal: bool,
    },
    History,
}

/// Pointer state a view keeps between events.
#[derive(Default)]
pub struct Pointer {
    gesture: Gesture,
    /// Scrolled pixels not yet a whole line, and where they go.
    scrolled: Point<f32>,
    route: Option<Route>,
    /// The last cell buttonless motion was reported in.
    motion_cell: Option<(u16, u16)>,
    /// The link under the pointer while ⌘ is held.
    pub hover: Option<Hover>,
    /// Lines to scroll per tick while dragging past an edge, towards
    /// history when positive.
    autoscroll_lines: i64,
    autoscroll: Option<Task<()>>,
    last_position: Point<Pixels>,
}

impl Pointer {
    /// Forgets a gesture in progress.
    pub fn cancel(&mut self) {
        self.gesture = Gesture::None;
        self.autoscroll = None;
        self.autoscroll_lines = 0;
        self.motion_cell = None;
        self.scrolled = Point::default();
    }
}

/// A link under the pointer that opens, and where it goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Hover {
    pub link: Link,
    /// Shift was held, inverting where it goes.
    pub inverted: bool,
    /// Where it goes, as the [`LinkRouter`](crate::view::LinkRouter) says.
    pub hint: SharedString,
}

/// Where a link goes without a [`LinkRouter`](crate::view::LinkRouter): web and file URLs open in
/// the system's browser.
fn default_route(target: &Target) -> Option<SharedString> {
    match target {
        Target::Url(uri) if links::openable(uri) => Some("Open in the browser".into()),
        _ => None,
    }
}

/// Whether `m` holds the key that opens links: ⌘ on macOS, Ctrl elsewhere.
pub(crate) fn link_key(m: Modifiers, cx: &App) -> bool {
    m.secondary(cx)
}

/// Cells of a displayed row: the row and the columns.
pub(crate) type RowCells = (usize, Range<usize>);

/// A cell under the pointer, clamped to the grid.
#[derive(Clone, Copy, Debug)]
struct Hit {
    col: usize,
    row: usize,
    /// The column boundary nearest the pointer.
    boundary: usize,
}

impl Hit {
    fn cell(self) -> (u16, u16) {
        (self.col as u16, self.row as u16)
    }
}

fn button(b: MouseButton) -> Option<Button> {
    match b {
        MouseButton::Left => Some(Button::Left),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Right => Some(Button::Right),
        MouseButton::Navigate(_) => None,
    }
}

/// Shift or Option: the user wants the gesture, not the program.
fn local_override(m: Modifiers) -> bool {
    m.shift || m.alt
}

/// Where the wheel goes, given whether the program may have it (`open`:
/// it takes input and nothing keeps the wheel local) and its `modes` on
/// the screen shown: to the program when it asked for mouse reports, or
/// for alternate scroll on the alternate screen; else to history.
fn wheel_route(open: bool, modes: Option<Modes>, alt_screen: bool) -> Route {
    match modes {
        Some(m) if open && m.intersects(Modes::MOUSE_ANY) => Route::Program { horizontal: true },
        Some(m) if open && alt_screen && m.contains(Modes::ALTERNATE_SCROLL) => {
            Route::Program { horizontal: false }
        }
        _ => Route::History,
    }
}

/// Adds what a pane's focused element handles for its view: ⌘C, and ⌘
/// pressed or released over a link.
pub fn pane_listeners(div: Div, view: &Entity<TerminalView>) -> Div {
    let copy = view.clone();
    let hover = view.clone();
    div.key_context(KEY_CONTEXT)
        .on_action(move |_: &Copy, _, cx| copy.update(cx, |view, cx| view.copy(cx)))
        .on_modifiers_changed(move |event, window, cx| {
            let position = window.mouse_position();
            hover.update(cx, |view, cx| {
                view.update_hover(position, event.modifiers, cx);
            });
        })
}

/// Where the link under the pointer goes while ⌘ is held, and what it
/// is, to draw in a corner of the pane, as a browser shows where a link
/// goes.
pub fn link_hint(view: &Entity<TerminalView>, cx: &App) -> Option<Div> {
    let hover = view.read(cx).pointer.hover.as_ref()?;
    let text = format!("{} · {}", hover.hint, hover.link.target.shown());
    Some(
        div()
            .absolute()
            .bottom_0()
            .left_0()
            .max_w_full()
            .px_2()
            .py_0p5()
            .bg(color::alpha(color::panel(), 0.94))
            .border_t(border::HAIRLINE)
            .border_r(border::HAIRLINE)
            .border_color(color::edge())
            .ty(ty::LABEL)
            .text_color(color::text())
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(SharedString::from(text)),
    )
}

/// Registers the pointer listeners of `view`'s element, painted in
/// `hitbox` with `geometry`. Called while painting.
pub fn paint(
    view: &Entity<TerminalView>,
    hitbox: &Hitbox,
    geometry: CellGeometry,
    window: &mut Window,
    cx: &mut App,
) {
    let state = view.read(cx);
    let style = if state.pointer.hover.is_some() {
        CursorStyle::PointingHand
    } else if state.reporting().is_some() && !local_override(window.modifiers()) {
        CursorStyle::Arrow
    } else {
        CursorStyle::IBeam
    };
    window.set_cursor_style(style, hitbox);

    window.on_mouse_event({
        let (view, hitbox) = (view.clone(), hitbox.clone());
        move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                return;
            }
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            if view.update(cx, |view, cx| view.mouse_down(event, &geometry, cx)) {
                window.capture_pointer(hitbox.id);
                cx.stop_propagation();
            }
        }
    });
    window.on_mouse_event({
        let (view, hitbox) = (view.clone(), hitbox.clone());
        move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let hovered = hitbox.is_hovered(window);
            view.update(cx, |view, cx| {
                view.mouse_move(event, hovered, &geometry, cx);
            });
        }
    });
    window.on_mouse_event({
        let view = view.clone();
        move |event: &MouseUpEvent, phase, _, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            view.update(cx, |view, cx| view.mouse_up(event, &geometry, cx));
        }
    });
    window.on_mouse_event({
        let (view, hitbox) = (view.clone(), hitbox.clone());
        move |event: &ScrollEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.should_handle_scroll(window) {
                return;
            }
            view.update(cx, |view, cx| view.scroll_wheel(event, &geometry, cx));
            cx.stop_propagation();
        }
    });
}

impl TerminalView {
    /// The program's modes, when it gets mouse reports.
    pub(crate) fn reporting(&self) -> Option<Modes> {
        let modes = self.screen()?.modes?;
        (self.takes_input && self.is_live() && modes.intersects(Modes::MOUSE_ANY)).then_some(modes)
    }

    fn hit(&self, g: &CellGeometry, position: Point<Pixels>) -> Option<Hit> {
        let screen = self.screen()?;
        let cols = usize::from(screen.size.0);
        let rows = screen.rows.len();
        if cols == 0 || rows == 0 {
            return None;
        }
        let at = point(position.x.max(g.col_x(0)), position.y.max(g.row_y(0)));
        let (col, row) = g.cell_at(at)?;
        let (boundary, _) = g.cell_at(at + point(g.cell_size().width / 2., px(0.)))?;
        Some(Hit {
            col: col.min(cols - 1),
            row: row.min(rows - 1),
            boundary: boundary.min(cols),
        })
    }

    /// The link that opens on the displayed cell at `position`, which
    /// must be inside the grid: a press, release or hover beside an edge
    /// link isn't on it. An OSC 8 link wins over one in the text, and of
    /// those the first the router opens. `inverted` asks where with Shift.
    fn link_at(
        &self,
        g: &CellGeometry,
        position: Point<Pixels>,
        inverted: bool,
        cx: &App,
    ) -> Option<Hover> {
        let screen = self.screen()?;
        let (col, r) = g.cell_at(position)?;
        if col >= usize::from(screen.size.0) || r >= screen.rows.len() {
            return None;
        }
        let (line, row, rowlinks) = self.display_row(r)?;
        let found = match row.cells.get(col)?.link {
            Some(id) => vec![self.hyperlink(rowlinks.get(&id)?, screen.rows.len())],
            None => {
                let rows = |l| self.scroll.row(screen, l).map(|(row, _)| row);
                let (joined, hit) = links::wrapped_rows(line, rows)?;
                links::links_at(&joined, hit, col)
            }
        };
        // The link hovered still is where it was: no need to ask again.
        if let Some(hover) = &self.pointer.hover
            && hover.inverted == inverted
            && found.contains(&hover.link)
        {
            return Some(hover.clone());
        }
        let route = |target: &Target| match &self.link_router {
            Some(router) => router(target, inverted, cx),
            None => default_route(target),
        };
        found.into_iter().find_map(|link| {
            let hint = route(&link.target)?;
            Some(Hover {
                link,
                inverted,
                hint,
            })
        })
    }

    /// The cells of an OSC 8 link, `uri`, on the first `rows` displayed
    /// rows.
    fn hyperlink(&self, uri: &str, rows: usize) -> Link {
        let mut spans = Vec::new();
        for r in 0..rows {
            let Some((line, row, rowlinks)) = self.display_row(r) else {
                continue;
            };
            let mut start = None;
            for c in 0..=row.cells.len() {
                let on = row
                    .cells
                    .get(c)
                    .and_then(|cell| rowlinks.get(&cell.link?))
                    .is_some_and(|u| u == uri);
                match (on, start) {
                    (true, None) => start = Some(c),
                    (false, Some(s)) => {
                        spans.push((line, s..c));
                        start = None;
                    }
                    _ => {}
                }
            }
        }
        Link {
            target: Target::Url(uri.to_owned()),
            spans,
        }
    }

    /// Ends the pointer gesture without its release event, releasing a
    /// button reported to the program so that it isn't left held.
    pub(crate) fn cancel_pointer(&mut self, cx: &mut Context<Self>) {
        if let Gesture::Report { button, cell } = self.pointer.gesture
            && self.reporting().is_some()
        {
            let size = self.screen().map_or((1, 1), |s| s.size);
            let cell = (
                cell.0.min(size.0.saturating_sub(1)),
                cell.1.min(size.1.saturating_sub(1)),
            );
            cx.emit(self.report(button, MouseKind::Release, cell, Modifiers::default()));
        }
        self.pointer.cancel();
    }

    fn report(
        &self,
        button: Button,
        kind: MouseKind,
        cell: (u16, u16),
        m: Modifiers,
    ) -> ViewRequest {
        ViewRequest::Input(InputEvent::Mouse {
            col: cell.0,
            row: cell.1,
            button,
            kind,
            mods: mods(m),
        })
    }

    /// Returns whether the view takes the gesture.
    fn mouse_down(
        &mut self,
        event: &MouseDownEvent,
        g: &CellGeometry,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(hit) = self.hit(g, event.position) else {
            return false;
        };
        let m = event.modifiers;
        // One gesture at a time. A press of the button that started it
        // means its release was lost (say, to another window).
        let started_by = match &self.pointer.gesture {
            Gesture::None => None,
            Gesture::Report { button: b, .. } => Some(*b),
            Gesture::Select | Gesture::Link { .. } => Some(Button::Left),
        };
        match started_by {
            None => {}
            Some(b) if button(event.button) == Some(b) => self.cancel_pointer(cx),
            Some(_) => return false,
        }
        self.pointer.last_position = event.position;
        let link_key = link_key(m, cx);
        if link_key
            && event.button == MouseButton::Left
            && let Some(hover) = self.link_at(g, event.position, m.shift, cx)
        {
            self.pointer.gesture = Gesture::Link {
                link: hover.link,
                inverted: hover.inverted,
            };
            return true;
        }
        if event.button == MouseButton::Right
            && (self.reporting().is_none() || link_key || local_override(m))
        {
            let link = match self.link_at(g, event.position, false, cx) {
                Some(Hover {
                    link:
                        Link {
                            target: Target::Url(uri),
                            ..
                        },
                    ..
                }) => Some(uri),
                _ => None,
            };
            cx.emit(ViewRequest::ContextMenu {
                link,
                selection: self.has_selection(),
                at: event.position,
            });
            return true;
        }
        if self.reporting().is_some()
            && !local_override(m)
            && let Some(button) = button(event.button)
        {
            self.clear_selection();
            self.pointer.gesture = Gesture::Report {
                button,
                cell: hit.cell(),
            };
            cx.emit(self.report(button, MouseKind::Press, hit.cell(), m));
            cx.notify();
            return true;
        }
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if event.button == MouseButton::Middle {
            cx.emit(ViewRequest::PastePrimary);
            return true;
        }
        if event.button != MouseButton::Left {
            return false;
        }
        let Some(screen) = &self.screen else {
            return false;
        };
        let Some(line) = self.scroll.line(screen, hit.row) else {
            return false;
        };
        let mode = match event.click_count {
            0 | 1 => Mode::Cells,
            2 => Mode::Words,
            _ => Mode::Lines,
        };
        let cols = usize::from(screen.size.0);
        let at = SelectionPoint {
            line,
            col: hit.boundary,
        };
        let scroll = &self.scroll;
        let rows = |l| scroll.row(screen, l).map(|(row, _)| row);
        match &mut self.selection {
            // Shift-click goes on with the selection there, in its mode.
            Some(selection)
                if m.shift
                    && mode == Mode::Cells
                    && !selection.is_empty()
                    && scroll.exists(screen, selection.end.line)
                    && selection.start.line.same_screen(line) =>
            {
                selection.extend(at, hit.col, cols, rows);
            }
            _ => {
                self.selection = Some(Selection::new(mode, at, hit.col, cols, rows));
                self.copy.clear_for_new_selection();
            }
        }
        self.pointer.gesture = Gesture::Select;
        cx.notify();
        true
    }

    fn mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        hovered: bool,
        g: &CellGeometry,
        cx: &mut Context<Self>,
    ) {
        self.pointer.last_position = event.position;
        match &self.pointer.gesture {
            Gesture::Report { button, cell } => {
                let (button, cell) = (*button, *cell);
                let drag = Modes::MOUSE_DRAG | Modes::MOUSE_MOTION;
                if let (Some(modes), Some(hit)) = (self.reporting(), self.hit(g, event.position))
                    && modes.intersects(drag)
                    && hit.cell() != cell
                {
                    self.pointer.gesture = Gesture::Report {
                        button,
                        cell: hit.cell(),
                    };
                    cx.emit(self.report(button, MouseKind::Motion, hit.cell(), event.modifiers));
                }
            }
            Gesture::Select => {
                self.extend_selection(event.position, g);
                let top = g.row_y(0);
                let rows = self.screen().map_or(0, |s| s.rows.len());
                let bottom = g.row_y(rows);
                let cell = f32::from(g.cell_size().height).max(1.);
                let lines = if event.position.y < top {
                    1 + (f32::from(top - event.position.y) / cell) as i64
                } else if event.position.y > bottom {
                    -1 - (f32::from(event.position.y - bottom) / cell) as i64
                } else {
                    0
                };
                self.set_autoscroll(lines, cx);
                cx.notify();
            }
            Gesture::Link { .. } => {}
            Gesture::None => {
                self.update_hover(event.position, event.modifiers, cx);
                if !hovered || local_override(event.modifiers) || event.pressed_button.is_some() {
                    return;
                }
                if let (Some(modes), Some(hit)) = (self.reporting(), self.hit(g, event.position))
                    && modes.contains(Modes::MOUSE_MOTION)
                    && self.pointer.motion_cell != Some(hit.cell())
                {
                    self.pointer.motion_cell = Some(hit.cell());
                    cx.emit(self.report(
                        Button::None,
                        MouseKind::Motion,
                        hit.cell(),
                        event.modifiers,
                    ));
                }
            }
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, g: &CellGeometry, cx: &mut Context<Self>) {
        // Only the button that started a local gesture ends it.
        if matches!(self.pointer.gesture, Gesture::Select | Gesture::Link { .. })
            && event.button != MouseButton::Left
        {
            return;
        }
        match std::mem::take(&mut self.pointer.gesture) {
            Gesture::None => {}
            Gesture::Report { button: b, cell } => {
                if button(event.button) != Some(b) {
                    self.pointer.gesture = Gesture::Report { button: b, cell };
                    return;
                }
                let cell = self.hit(g, event.position).map_or(cell, Hit::cell);
                cx.emit(self.report(b, MouseKind::Release, cell, event.modifiers));
            }
            Gesture::Select => {
                self.set_autoscroll(0, cx);
                match &self.selection {
                    Some(s) if s.is_empty() => self.clear_selection(),
                    Some(_) => {
                        let targets =
                            CopyTargets::selection(TerminalSettings::get(cx).copy_on_select);
                        self.copy_to(targets, cx);
                    }
                    None => {}
                }
                cx.notify();
            }
            Gesture::Link { link, inverted } => {
                let over = self.link_at(g, event.position, inverted, cx);
                if over.is_some_and(|h| h.link == link) {
                    cx.emit(ViewRequest::OpenLink {
                        target: link.target,
                        inverted,
                    });
                }
            }
        }
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, g: &CellGeometry, cx: &mut Context<Self>) {
        if event.touch_phase == TouchPhase::Started {
            self.pointer.scrolled = Point::default();
        }
        let local = !self.is_live()
            || matches!(self.pointer.gesture, Gesture::Select)
            || local_override(event.modifiers);
        let route = match self.screen() {
            Some(screen) => {
                wheel_route(self.takes_input && !local, screen.modes, screen.alt_screen)
            }
            None => Route::History,
        };
        if self.pointer.route != Some(route) {
            self.pointer.route = Some(route);
            self.pointer.scrolled = Point::default();
        }
        let cell = g.cell_size();
        // Lines are cells on either axis.
        let delta = match event.delta {
            ScrollDelta::Lines(l) => point(cell.width * l.x, cell.height * l.y),
            ScrollDelta::Pixels(p) => p,
            ScrollDelta::Pages(_) => event.delta.pixel_delta(cell.height, g.bounds.size),
        };
        let scrolled = &mut self.pointer.scrolled;
        scrolled.y += f32::from(delta.y);
        scrolled.x += f32::from(delta.x);
        let step = |acc: &mut f32, size: Pixels| {
            let size = f32::from(size).max(1.);
            let lines = (*acc / size).trunc();
            *acc -= lines * size;
            lines as i32
        };
        let lines = step(&mut scrolled.y, cell.height);
        let columns = step(&mut scrolled.x, cell.width);
        match route {
            Route::Program { horizontal } => {
                let Some(hit) = self.hit(g, event.position) else {
                    return;
                };
                let columns = if horizontal { columns } else { 0 };
                let vertical = (lines, Button::WheelUp, Button::WheelDown);
                let horizontal = (columns, Button::WheelLeft, Button::WheelRight);
                for (steps, positive, negative) in [vertical, horizontal] {
                    let button = if steps > 0 { positive } else { negative };
                    for _ in 0..steps.abs().min(MAX_REPORTS) {
                        cx.emit(self.report(button, MouseKind::Press, hit.cell(), event.modifiers));
                    }
                }
            }
            Route::History => {
                let lines = if matches!(event.delta, ScrollDelta::Lines(_)) {
                    (lines as f32 * LINES_PER_NOTCH) as i32
                } else {
                    lines
                };
                if self.scroll_by(i64::from(lines), cx)
                    && matches!(self.pointer.gesture, Gesture::Select)
                {
                    self.extend_selection(event.position, g);
                }
            }
        }
    }

    /// Scrolls as `scroll` says. False if there is no scrollback to scroll,
    /// on the alternate screen or before the first screen: the key is the
    /// program's.
    pub(crate) fn scroll_by_key(&mut self, scroll: Scroll, cx: &mut Context<Self>) -> bool {
        let Some(screen) = self.screen().filter(|s| !s.alt_screen) else {
            return false;
        };
        // A row stays in view, to read on from.
        let page = (screen.rows.len() as i64 - 1).max(1);
        let lines = match scroll {
            Scroll::PageUp => page,
            Scroll::PageDown => -page,
            Scroll::Top => i64::MAX,
            Scroll::Bottom => -i64::MAX,
        };
        if self.scroll_by(lines, cx)
            && matches!(self.pointer.gesture, Gesture::Select)
            && let Some(g) = self.geometry()
        {
            self.extend_selection(self.pointer.last_position, &g);
        }
        true
    }

    /// Scrolls `lines` towards history. Returns whether the view moved.
    fn scroll_by(&mut self, lines: i64, cx: &mut Context<Self>) -> bool {
        let Some(screen) = &self.screen else {
            return false;
        };
        if !self.scroll.scroll(screen, lines) {
            return false;
        }
        self.pointer.hover = None;
        cx.emit(ViewRequest::History);
        cx.notify();
        true
    }

    fn extend_selection(&mut self, position: Point<Pixels>, g: &CellGeometry) {
        let Some(hit) = self.hit(g, position) else {
            return;
        };
        let Some(screen) = &self.screen else {
            return;
        };
        let Some(line) = self.scroll.line(screen, hit.row) else {
            return;
        };
        let cols = usize::from(screen.size.0);
        let scroll = &self.scroll;
        let rows = |l| scroll.row(screen, l).map(|(row, _)| row);
        let at = SelectionPoint {
            line,
            col: hit.boundary,
        };
        if let Some(selection) = &mut self.selection {
            selection.extend(at, hit.col, cols, rows);
        }
    }

    fn set_autoscroll(&mut self, lines: i64, cx: &mut Context<Self>) {
        self.pointer.autoscroll_lines = lines;
        if lines == 0 {
            self.pointer.autoscroll = None;
        } else if self.pointer.autoscroll.is_none() {
            self.pointer.autoscroll = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(AUTOSCROLL_EVERY).await;
                    let ticked = this.update(cx, |view, cx| view.autoscroll_tick(cx));
                    if !ticked.unwrap_or(false) {
                        return;
                    }
                }
            }));
        }
    }

    /// Scrolls while a selection is dragged past an edge. Returns whether
    /// to keep going.
    fn autoscroll_tick(&mut self, cx: &mut Context<Self>) -> bool {
        let lines = self.pointer.autoscroll_lines;
        let (Gesture::Select, Some(g), true) = (&self.pointer.gesture, self.geometry(), lines != 0)
        else {
            // Dropping its own task ends it once this tick returns.
            self.pointer.autoscroll = None;
            return false;
        };
        if self.scroll_by(lines, cx) {
            self.extend_selection(self.pointer.last_position, &g);
        }
        true
    }

    /// Underlines the link under `position` while ⌘ is held.
    pub(crate) fn update_hover(
        &mut self,
        position: Point<Pixels>,
        m: Modifiers,
        cx: &mut Context<Self>,
    ) {
        let hover = match self.geometry() {
            Some(g) if link_key(m, cx) => self.link_at(&g, position, m.shift, cx),
            _ => None,
        };
        if hover != self.pointer.hover {
            self.pointer.hover = hover;
            cx.notify();
        }
    }

    /// The selected cells and the hovered link's cells on displayed rows
    /// `0..rows`, by row.
    pub(crate) fn decorations(&self, rows: usize) -> (Vec<RowCells>, Vec<RowCells>) {
        if self.selection.is_none() && self.pointer.hover.is_none() {
            return (Vec::new(), Vec::new());
        }
        let mut selected = Vec::new();
        let mut linked = Vec::new();
        let cols = self.screen().map_or(0, |s| usize::from(s.size.0));
        for r in 0..rows {
            let Some((line, row, _)) = self.display_row(r) else {
                continue;
            };
            if let Some(cells) = self
                .selection
                .as_ref()
                .and_then(|s| s.cells_on(line, row, cols))
            {
                selected.push((r, cells));
            }
            if let Some(hover) = &self.pointer.hover {
                let on = hover.link.spans.iter().filter(|(l, _)| *l == line);
                linked.extend(on.map(|(_, cols)| (r, cols.clone())));
            }
        }
        (selected, linked)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use chasm_shim::frames::{ClientFrames, Snapshot};
    use chasm_shim::vt::Core;
    use chasm_shim_protocol::Features;
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    use gpui::ClipboardItem;
    use gpui::{AppContext as _, Bounds, TestAppContext, size};

    use super::*;
    use crate::geometry::FontMetrics;

    /// The next of `events` that is already here.
    pub(crate) fn next<T: 'static>(events: &mut gpui::Observation<T>) -> Option<T> {
        use futures_lite::{StreamExt as _, future};
        future::block_on(future::poll_once(events.next())).flatten()
    }

    /// A 20×4 view of what `bytes` draw, and its cells, 10×20 px.
    fn view_of(bytes: &[u8], cx: &mut TestAppContext) -> (Entity<TerminalView>, CellGeometry) {
        let mut core = Core::new(20, 4);
        core.feed(bytes, &mut Vec::new());
        let frame = ClientFrames::new(Features::EMPTY).frame(&Snapshot::of(&mut core), || 1);
        let frame = frame.unwrap();
        let metrics = FontMetrics {
            advance: px(10.),
            line_height: px(20.),
            baseline: px(15.),
            descent: px(4.),
            cap_height: px(10.),
        };
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(200.), px(80.)));
        let view = cx.new(|cx| {
            let mut view = TerminalView::empty(cx);
            view.apply_frame(&frame, cx).unwrap();
            view
        });
        (view, CellGeometry::new(metrics, bounds, 1.))
    }

    /// Just inside the cell at `col`, `row`: on the boundary before it.
    fn at(g: &CellGeometry, col: usize, row: usize) -> Point<Pixels> {
        point(g.col_x(col) + px(1.), g.row_y(row) + px(1.))
    }

    fn down(position: Point<Pixels>, clicks: usize, modifiers: Modifiers) -> MouseDownEvent {
        MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: clicks,
            first_mouse: false,
        }
    }

    fn drag(position: Point<Pixels>, modifiers: Modifiers) -> MouseMoveEvent {
        MouseMoveEvent {
            position,
            pressed_button: Some(MouseButton::Left),
            modifiers,
        }
    }

    fn up(position: Point<Pixels>, clicks: usize, modifiers: Modifiers) -> MouseUpEvent {
        MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: clicks,
        }
    }

    fn clipboard(cx: &mut TestAppContext) -> Option<String> {
        cx.read(|cx| cx.read_clipboard(gpui::ClipboardKind::Standard))
            .and_then(|item| item.text())
    }

    /// Drags from `from` to `to` (cells), with `modifiers`, and returns
    /// the clipboard just before the release and after it.
    fn select(
        view: &Entity<TerminalView>,
        g: &CellGeometry,
        from: (usize, usize),
        to: (usize, usize),
        modifiers: Modifiers,
        cx: &mut TestAppContext,
    ) -> Option<String> {
        view.update(cx, |v, cx| {
            v.mouse_down(&down(at(g, from.0, from.1), 1, modifiers), g, cx);
            v.mouse_move(&drag(at(g, to.0, to.1), modifiers), true, g, cx);
        });
        view.update(cx, |v, cx| {
            v.mouse_up(&up(at(g, to.0, to.1), 1, modifiers), g, cx)
        });
        clipboard(cx)
    }

    #[gpui::test]
    fn the_router_says_which_links_open_and_shift_inverts_them(cx: &mut TestAppContext) {
        // 20 columns: the reference wraps onto the second row.
        let (view, g) = view_of(b"error at src/main.rs:12:5 here", cx);
        // As painted: hover reads where the cells landed.
        view.update(cx, |v, _| v.geometry = Some(g));
        let mut requests = cx.events(&view);
        let link = cx.update(|cx| Modifiers::secondary_key(cx));
        let shifted = Modifiers {
            shift: true,
            ..link
        };
        let hover = |col, m: Modifiers, cx: &mut TestAppContext| {
            view.update(cx, |v, cx| {
                v.update_hover(at(&g, col, 0), m, cx);
                v.pointer.hover.as_ref().map(|h| h.hint.clone())
            })
        };
        // Without a router, a file reference isn't a link.
        assert_eq!(hover(12, link, cx), None);
        let router: crate::view::LinkRouter = std::rc::Rc::new(|target, inverted, _| {
            matches!(target, Target::Path { .. })
                .then(|| if inverted { "editor" } else { "viewer" }.into())
        });
        view.update(cx, |v, cx| v.set_link_router(router, cx));
        assert_eq!(hover(12, link, cx).as_deref(), Some("viewer"));
        assert_eq!(hover(12, shifted, cx).as_deref(), Some("editor"));
        assert_eq!(hover(3, link, cx), None);
        assert_eq!(hover(12, Modifiers::default(), cx), None);
        let target = Target::Path {
            path: "src/main.rs".into(),
            line: Some(12),
            col: Some(5),
        };
        for (m, inverted) in [(link, false), (shifted, true)] {
            view.update(cx, |v, cx| {
                v.mouse_down(&down(at(&g, 12, 0), 1, m), &g, cx);
                v.mouse_up(&up(at(&g, 2, 1), 1, m), &g, cx);
            });
            assert_eq!(
                next(&mut requests).unwrap(),
                ViewRequest::OpenLink {
                    target: target.clone(),
                    inverted
                }
            );
        }
    }

    #[gpui::test]
    fn right_click_asks_for_the_menu_with_its_link_and_keeps_the_selection(
        cx: &mut TestAppContext,
    ) {
        let (view, g) = view_of(b"see http://example.com ok\r\nplain text", cx);
        select(&view, &g, (0, 1), (5, 1), Modifiers::default(), cx);
        let mut requests = cx.events(&view);
        let right = |col, row| MouseDownEvent {
            button: MouseButton::Right,
            ..down(at(&g, col, row), 1, Modifiers::default())
        };
        view.update(cx, |v, cx| {
            assert!(v.mouse_down(&right(6, 0), &g, cx));
            assert!(v.mouse_down(&right(2, 3), &g, cx));
        });
        let menu = |link: Option<&str>, col, row| ViewRequest::ContextMenu {
            link: link.map(str::to_owned),
            selection: true,
            at: at(&g, col, row),
        };
        assert_eq!(
            next(&mut requests).unwrap(),
            menu(Some("http://example.com"), 6, 0)
        );
        assert_eq!(next(&mut requests).unwrap(), menu(None, 2, 3));
        assert!(view.read_with(cx, |v, _| v.has_selection()));
    }

    #[gpui::test]
    fn a_selection_over_a_mouse_reporting_program_is_copied(cx: &mut TestAppContext) {
        // The program asked for clicks: a plain drag is its.
        let (view, g) = view_of(b"\x1b[?1000hhello world", cx);
        let after = select(&view, &g, (0, 0), (5, 0), Modifiers::default(), cx);
        assert_eq!(after, None);
        let after = select(&view, &g, (0, 0), (5, 0), Modifiers::shift(), cx);
        assert_eq!(after.as_deref(), Some("hello"));
        let after = select(&view, &g, (6, 0), (11, 0), Modifiers::alt(), cx);
        assert_eq!(after.as_deref(), Some("world"));
    }

    #[test]
    fn the_wheel_goes_to_programs_that_take_it() {
        let modes = |bits| Some(Modes(bits));
        let both = Route::Program { horizontal: true };
        let vertical = Route::Program { horizontal: false };
        // `less` and `man`: no mouse reports, alternate scroll, which has
        // no horizontal steps.
        assert_eq!(
            wheel_route(true, modes(Modes::ALTERNATE_SCROLL), true),
            vertical
        );
        assert_eq!(wheel_route(true, modes(Modes::MOUSE_CLICK), true), both);
        assert_eq!(wheel_route(true, modes(Modes::MOUSE_CLICK), false), both);
        // A shell on the primary screen, with alternate scroll on as it is
        // by default.
        assert_eq!(
            wheel_route(true, modes(Modes::ALTERNATE_SCROLL), false),
            Route::History
        );
        assert_eq!(wheel_route(true, modes(0), true), Route::History);
        assert_eq!(wheel_route(true, None, true), Route::History);
        // Exited, or kept local: the wheel scrolls history.
        let all = Modes::ALTERNATE_SCROLL | Modes::MOUSE_CLICK;
        assert_eq!(wheel_route(false, modes(all), true), Route::History);
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn primary(cx: &mut TestAppContext) -> Option<String> {
        cx.update(|cx| {
            cx.read_clipboard(gpui::ClipboardKind::Primary)
                .and_then(|item| item.text())
        })
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[gpui::test]
    fn mouse_selection_writes_primary_even_when_copy_on_select_is_off(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(TerminalSettings {
                copy_on_select: false,
                ..TerminalSettings::default()
            });
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string("clipboard-kept".into()),
            );
        });
        let (view, g) = view_of(b"one two three four five", cx);

        // Drag writes PRIMARY without clobbering CLIPBOARD.
        let clip = select(&view, &g, (0, 0), (3, 0), Modifiers::default(), cx);
        assert_eq!(clip.as_deref(), Some("clipboard-kept"));
        assert_eq!(primary(cx).as_deref(), Some("one"));

        // Double-click word and triple-click line write PRIMARY without clobbering CLIPBOARD.
        let m = Modifiers::default();
        for (clicks, expected) in [(2, "three"), (3, "one two three four five")] {
            view.update(cx, |v, cx| {
                v.mouse_down(&down(at(&g, 9, 0), clicks, m), &g, cx);
                v.mouse_up(&up(at(&g, 9, 0), clicks, m), &g, cx);
            });
            assert_eq!(primary(cx).as_deref(), Some(expected));
            assert_eq!(clipboard(cx).as_deref(), Some("clipboard-kept"));
        }

        // Shift-click extend writes PRIMARY without clobbering CLIPBOARD.
        select(&view, &g, (0, 0), (3, 0), m, cx);
        assert_eq!(primary(cx).as_deref(), Some("one"));
        let shift = Modifiers::shift();
        view.update(cx, |v, cx| {
            v.mouse_down(&down(at(&g, 7, 0), 1, shift), &g, cx);
            v.mouse_up(&up(at(&g, 7, 0), 1, shift), &g, cx);
        });
        assert_eq!(primary(cx).as_deref(), Some("one two"));
        assert_eq!(clipboard(cx).as_deref(), Some("clipboard-kept"));

        // Plain click clears selection and leaves PRIMARY untouched.
        select(&view, &g, (1, 0), (1, 0), m, cx);
        assert_eq!(primary(cx).as_deref(), Some("one two"));
        assert_eq!(clipboard(cx).as_deref(), Some("clipboard-kept"));

        // With copy_on_select enabled, mouse selection writes both PRIMARY and CLIPBOARD.
        cx.update(|cx| {
            cx.set_global(TerminalSettings {
                copy_on_select: true,
                ..TerminalSettings::default()
            });
        });
        let clip = select(&view, &g, (4, 0), (7, 0), m, cx);
        assert_eq!(primary(cx).as_deref(), Some("two"));
        assert_eq!(clip.as_deref(), Some("two"));
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[gpui::test]
    fn middle_click_pastes_primary_or_forwards_when_mouse_reporting(cx: &mut TestAppContext) {
        let middle_down = |position, modifiers| MouseDownEvent {
            button: MouseButton::Middle,
            position,
            modifiers,
            click_count: 1,
            first_mouse: false,
        };
        let middle_up = |position, modifiers| MouseUpEvent {
            button: MouseButton::Middle,
            position,
            modifiers,
            click_count: 1,
        };

        // Normal mode: middle click requests PastePrimary.
        let (view, g) = view_of(b"hello world", cx);
        let mut requests = cx.events(&view);
        let handled = view.update(cx, |v, cx| {
            v.mouse_down(&middle_down(at(&g, 2, 0), Modifiers::default()), &g, cx)
        });
        assert!(handled);
        assert_eq!(next(&mut requests).unwrap(), ViewRequest::PastePrimary);
        view.update(cx, |v, cx| {
            v.mouse_up(&middle_up(at(&g, 2, 0), Modifiers::default()), &g, cx)
        });
        assert!(next(&mut requests).is_none());

        // Mouse reporting active: plain middle click forwards to PTY; Shift/Alt override pastes PRIMARY.
        let (view, g) = view_of(b"\x1b[?1000hhello world", cx);
        let mut requests = cx.events(&view);
        view.update(cx, |v, cx| {
            assert!(v.mouse_down(&middle_down(at(&g, 2, 0), Modifiers::default()), &g, cx));
            v.mouse_up(&middle_up(at(&g, 2, 0), Modifiers::default()), &g, cx);
        });
        assert!(matches!(
            next(&mut requests).unwrap(),
            ViewRequest::Input(InputEvent::Mouse {
                button: Button::Middle,
                kind: MouseKind::Press,
                ..
            })
        ));
        assert!(matches!(
            next(&mut requests).unwrap(),
            ViewRequest::Input(InputEvent::Mouse {
                button: Button::Middle,
                kind: MouseKind::Release,
                ..
            })
        ));

        for modifiers in [Modifiers::shift(), Modifiers::alt()] {
            let handled = view.update(cx, |v, cx| {
                v.mouse_down(&middle_down(at(&g, 2, 0), modifiers), &g, cx)
            });
            assert!(handled);
            assert_eq!(next(&mut requests).unwrap(), ViewRequest::PastePrimary);
        }
    }
}
