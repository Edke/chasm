//! Smooth in-place turn-end folding: when a watched turn finishes, its final
//! answer and status row stay pixel-still while the visible step slice closes
//! over 260 ms into the `Worked for` header. Offscreen rows are never laid out.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use chasm_model::{ItemBody, ItemId, ScopeId, TurnId};
use chasm_ui::selectable::TextSelection;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, Context, Element, ElementId, Entity,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Style, Window, div, point,
    prelude::*, px, relative, size,
};

use super::ChatView;
use super::model::{Row, RowKey};
use crate::style;

/// Duration of folding steps closed in place.
const FOLD_CLOSE: Duration = Duration::from_millis(260);
/// Duration of manually opening a fold in place.
const FOLD_OPEN: Duration = Duration::from_millis(220);
/// Maximum number of preview rows rendered inside a manual-open curtain so
/// opening a huge turn never lays out offscreen rows.
const MAX_OPEN_PREVIEW: usize = 12;

/// Active fold transition on a single `RowKey::Run`.
enum FoldAnim {
    /// Steps closing smoothly into a folded `RowKey::Run` header.
    Closing {
        started: Instant,
        duration: Duration,
        from_height: Pixels,
        /// Visible step rows captured right before folding (never offscreen).
        rows: Vec<Row>,
        /// True when anchored to the bottom of the fold (tail-following);
        /// false when anchored to the top header (scrolled-up manual close).
        from_bottom: bool,
    },
    /// A folded `RowKey::Run` opening smoothly before splicing its real rows.
    Opening {
        started: Instant,
        duration: Duration,
        /// Capped target height (at most the viewport room above/below).
        max_height: Pixels,
        /// Up to [`MAX_OPEN_PREVIEW`] step rows that fill the visible slice.
        rows: Vec<Row>,
        from_bottom: bool,
    },
}

impl FoldAnim {
    fn progress(&self, now: Instant) -> f32 {
        let (started, duration) = match self {
            Self::Closing {
                started, duration, ..
            }
            | Self::Opening {
                started, duration, ..
            } => (*started, *duration),
        };
        let t = now.saturating_duration_since(started).as_secs_f32() / duration.as_secs_f32();
        t.clamp(0., 1.)
    }

    fn finished(&self, now: Instant) -> bool {
        self.progress(now) >= 1.
    }
}

/// Per-view turn-folding animation state.
pub(super) struct TurnFoldState {
    /// Last running turn seen by this view; `None` until the view has watched a
    /// live turn run (so opening an already-finished chat animates nothing).
    pub(super) last_running: Option<TurnId>,
    /// Active row animations keyed by the `RowKey::Run` being animated.
    anims: HashMap<RowKey, FoldAnim>,
    /// Guard flag while rendering ghost step rows inside a closing/opening
    /// curtain so they never touch live selection bodies.
    pub(super) rendering_ghost: bool,
    /// Isolated selection sink for ghost rows rendered inside a curtain.
    pub(super) ghost_selection: Entity<TextSelection>,
    /// Last measured height of an active curtain, for smooth mid-flight
    /// reversal if clicked again while opening/closing.
    last_height: HashMap<RowKey, Rc<Cell<Pixels>>>,
}

impl TurnFoldState {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            last_running: None,
            anims: HashMap::new(),
            rendering_ghost: false,
            ghost_selection: cx.new(TextSelection::new),
            last_height: HashMap::new(),
        }
    }

    pub(super) fn has_active(&self) -> bool {
        !self.anims.is_empty()
    }

    pub(super) fn clear_anims(&mut self) {
        self.anims.clear();
        self.last_height.clear();
    }

    pub(super) fn clear_key(&mut self, key: &RowKey) {
        self.anims.remove(key);
        self.last_height.remove(key);
    }
}

fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    1. - (1. - t).powi(3)
}

fn row_turn(row: &Row, view: &chasm_client::TimelineView) -> Option<TurnId> {
    if let Some(turn) = row.fold {
        return Some(turn);
    }
    match &row.key {
        RowKey::Files(turn) => Some(*turn),
        RowKey::Item(ScopeId::Main {}, id) | RowKey::Part(ScopeId::Main {}, id, _) => {
            view.get(id).and_then(|r| r.item.turn)
        }
        RowKey::Run(ScopeId::Main {}, _)
        | RowKey::Live(ScopeId::Main {}, _)
        | RowKey::Explored(ScopeId::Main {}, _) => row
            .members
            .first()
            .and_then(|id| view.get(id))
            .and_then(|r| r.item.turn),
        _ => None,
    }
}

fn is_foldable_step_row(
    row: &Row,
    turn: TurnId,
    final_reply: Option<&ItemId>,
    view: &chasm_client::TimelineView,
) -> bool {
    if row_turn(row, view) != Some(turn) {
        return false;
    }
    match &row.key {
        RowKey::Run(ScopeId::Main {}, _)
        | RowKey::Live(ScopeId::Main {}, _)
        | RowKey::Explored(ScopeId::Main {}, _) => true,
        RowKey::Item(ScopeId::Main {}, id) | RowKey::Part(ScopeId::Main {}, id, _) => {
            if final_reply == Some(id) {
                return false;
            }
            let Some(tr) = view.get(id) else {
                return false;
            };
            !matches!(
                tr.item.body,
                ItemBody::UserMessage { .. }
                    | ItemBody::Notice { .. }
                    | ItemBody::AsyncQuestions { .. }
                    | ItemBody::SubagentReport { .. }
                    | ItemBody::Subagent { .. }
                    | ItemBody::Plan { .. }
            ) && !super::subagent_type::defines_subagent(&tr.item.body)
                && super::status_items::item_checked(&tr.item.body).is_none()
        }
        _ => false,
    }
}

/// A curtain element that smoothly animates a fold row closing or opening in
/// place, snapping its height to whole device pixels so rows above and below
/// never shimmer or jump.
struct FoldCurtain {
    header: AnyElement,
    steps: AnyElement,
    edge_height: Pixels,
    eased: f32,
    closing: bool,
    from_bottom: bool,
    bg: gpui::Rgba,
    record: Option<Rc<Cell<Pixels>>>,
}

impl FoldCurtain {
    fn closing(
        header: AnyElement,
        steps: AnyElement,
        from_height: Pixels,
        raw: f32,
        from_bottom: bool,
        record: Option<Rc<Cell<Pixels>>>,
    ) -> Self {
        Self {
            header,
            steps,
            edge_height: from_height,
            eased: ease_out_cubic(raw),
            closing: true,
            from_bottom,
            bg: style::bg(),
            record,
        }
    }

    fn opening(
        header: AnyElement,
        steps: AnyElement,
        max_height: Pixels,
        raw: f32,
        from_bottom: bool,
        record: Option<Rc<Cell<Pixels>>>,
    ) -> Self {
        Self {
            header,
            steps,
            edge_height: max_height,
            eased: ease_out_cubic(raw),
            closing: false,
            from_bottom,
            bg: style::bg(),
            record,
        }
    }
}

impl Element for FoldCurtain {
    type RequestLayoutState = (Pixels, Pixels);
    type PrepaintState = (Pixels, Pixels);

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, (Pixels, Pixels)) {
        let width = window.viewport_size().width;
        let space = size(AvailableSpace::Definite(width), AvailableSpace::MinContent);
        let hdr_h = self.header.layout_as_root(space, window, cx).height;
        let steps_h = self.steps.layout_as_root(space, window, cx).height;
        let target = if self.closing {
            let from = self.edge_height.max(hdr_h);
            from + (hdr_h - from) * self.eased
        } else {
            let full = (hdr_h + steps_h).min(self.edge_height.max(hdr_h));
            hdr_h + (full - hdr_h) * self.eased
        };
        let scale = window.scale_factor();
        let snapped = px((f32::from(target) * scale).round() / scale);
        if let Some(record) = &self.record {
            record.set(snapped);
        }
        let mut style = Style {
            flex_shrink: 0.,
            ..Style::default()
        };
        style.size.width = relative(1.).into();
        style.size.height = snapped.into();
        (window.request_layout(style, [], cx), (hdr_h, steps_h))
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut (Pixels, Pixels),
        window: &mut Window,
        cx: &mut App,
    ) -> (Pixels, Pixels) {
        let space = size(
            AvailableSpace::Definite(bounds.size.width),
            AvailableSpace::MinContent,
        );
        let hdr_h = self.header.layout_as_root(space, window, cx).height;
        let steps_h = self.steps.layout_as_root(space, window, cx).height;
        *state = (hdr_h, steps_h);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            let steps_y = if self.closing {
                if self.from_bottom {
                    bounds.bottom() - steps_h
                } else {
                    bounds.top()
                }
            } else if self.from_bottom {
                bounds.bottom() - steps_h
            } else {
                bounds.top() + hdr_h
            };
            self.steps
                .prepaint_at(point(bounds.origin.x, steps_y), window, cx);
            self.header.prepaint_at(bounds.origin, window, cx);
        });
        (hdr_h, steps_h)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (Pixels, Pixels),
        (hdr_h, _steps_h): &mut (Pixels, Pixels),
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            self.steps.paint(window, cx);
            // Solid `bg` backing behind the header from frame 0 so the closing
            // steps tuck cleanly underneath `Worked for` with zero double-exposed
            // text overlap, plus a soft bottom fade skirt.
            let hdr_bounds = Bounds {
                origin: bounds.origin,
                size: size(bounds.size.width, *hdr_h),
            };
            window.paint_quad(gpui::fill(hdr_bounds, self.bg));
            let skirt_h = px(14.).min((bounds.size.height - *hdr_h).max(px(0.)));
            if skirt_h > px(0.5) {
                let skirt_bounds = Bounds {
                    origin: point(bounds.origin.x, bounds.origin.y + *hdr_h),
                    size: size(bounds.size.width, skirt_h),
                };
                let grad = gpui::linear_gradient(
                    180.,
                    gpui::linear_color_stop(self.bg, 0.),
                    gpui::linear_color_stop(style::alpha(self.bg, 0.), 1.),
                );
                window.paint_quad(gpui::fill(skirt_bounds, grad));
            }
            self.header.paint(window, cx);
        });
    }
}

impl ChatView {
    /// Captures only the step rows of `indices` currently intersecting the
    /// viewport (never laying out offscreen rows) and returns
    /// `(from_height, visible_rows)`.
    fn capture_visible_rows(&self, indices: &[usize]) -> Option<(Pixels, Vec<Row>)> {
        let viewport = self.list.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return None;
        }
        let painted = self.shown.bounds.borrow();
        let mut visible = Vec::new();
        let mut top: Option<Pixels> = None;
        let mut bottom: Option<Pixels> = None;
        for &ix in indices {
            let Some(bounds) = painted
                .get(&ix)
                .copied()
                .or_else(|| self.list.bounds_for_item(ix))
            else {
                continue;
            };
            if bounds.bottom() <= viewport.top() || bounds.top() >= viewport.bottom() {
                continue;
            }
            let Some(row) = self.rows.get(ix) else {
                continue;
            };
            top = Some(match top {
                Some(t) => t.min(bounds.top()),
                None => bounds.top(),
            });
            bottom = Some(match bottom {
                Some(b) => b.max(bounds.bottom()),
                None => bounds.bottom(),
            });
            visible.push(row.clone());
        }
        let (top, bottom) = (top?, bottom?);
        let clipped_top = top.max(viewport.top());
        let height = (bottom - clipped_top).max(px(0.));
        (!visible.is_empty() && height > px(0.)).then_some((height, visible))
    }

    fn selection_in_rows(&self, indices: &[usize], cx: &App) -> bool {
        let Some((start, end)) = self.selection.read(cx).range() else {
            return false;
        };
        let (lo, hi) = (start.key.0 / 2, end.key.0 / 2);
        indices.iter().any(|&ix| ix >= lo && ix <= hi)
    }

    fn reading_rows_scrolled_up(&self, indices: &[usize]) -> bool {
        if !self.scrolled_up() {
            return false;
        }
        let Some((first_vis, last_vis)) = self.rows_in_view() else {
            return false;
        };
        indices.iter().any(|&ix| ix >= first_vis && ix <= last_vis)
    }

    fn step_row_indices(&self, turn: TurnId, cx: &App) -> Vec<usize> {
        let Some(view) = self.view(self.hub.read(cx), &ScopeId::Main {}) else {
            return Vec::new();
        };
        let final_reply = super::model::turn_final_reply(view, turn);
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, r)| is_foldable_step_row(r, turn, final_reply.as_ref(), view))
            .map(|(ix, _)| ix)
            .collect()
    }

    /// Runs before `project_rows`: releases any turns held open once a new
    /// prompt is sent, and captures visible steps of a just-finished turn so
    /// they close smoothly in place (or holds them open if the user is reading
    /// them scrolled up or holds a text selection inside them).
    pub(super) fn prepare_turn_fold(
        &mut self,
        running: Option<TurnId>,
        cx: &App,
    ) -> Vec<(TurnId, Pixels, Vec<Row>)> {
        let mut pending_closes = Vec::new();
        let reduced = cx.reduce_motion();

        let sending = !self.sent.is_empty()
            || self
                .actions
                .read(cx)
                .prompts
                .all(self.session)
                .next()
                .is_some()
            || (running.is_some() && running != self.turn_fold.last_running);
        if sending && self.model.has_held_open() {
            for turn in self.model.held_turns() {
                let indices = self.step_row_indices(turn, cx);
                if self.selection_in_rows(&indices, cx) {
                    continue;
                }
                self.model.release_turn(turn);
                if !reduced && let Some((from_h, visible)) = self.capture_visible_rows(&indices) {
                    pending_closes.push((turn, from_h, visible));
                }
            }
            if !pending_closes.is_empty() {
                self.glide.borrow_mut().skip();
            }
        }

        // Only animate turns this view actually watched run.
        let finished = self
            .turn_fold
            .last_running
            .filter(|t| Some(*t) != running && !self.rows.is_empty());
        let Some(turn) = finished else {
            return pending_closes;
        };
        let Some(view) = self.view(self.hub.read(cx), &ScopeId::Main {}) else {
            return pending_closes;
        };
        if !super::model::turn_ran_foldable_tool(view, turn) {
            return pending_closes;
        }
        let indices = self.step_row_indices(turn, cx);
        if indices.is_empty() {
            return pending_closes;
        }
        if self.selection_in_rows(&indices, cx) || self.reading_rows_scrolled_up(&indices) {
            // Keep the running rows untouched so nothing moves or vanishes
            // under a scrolled-up reader or active text selection.
            self.model.hold_open(turn);
            return pending_closes;
        }
        self.glide.borrow_mut().skip();
        if !reduced && let Some((from_h, visible)) = self.capture_visible_rows(&indices) {
            pending_closes.push((turn, from_h, visible));
        }
        pending_closes
    }

    /// Attaches pending closing animations to their newly-projected fold rows.
    pub(super) fn attach_closing_anims(
        &mut self,
        pending: Vec<(TurnId, Pixels, Vec<Row>)>,
        rows: &[Row],
    ) {
        let now = Instant::now();
        let from_bottom = !self.scrolled_up();
        for (turn, from_height, visible) in pending {
            if let Some(fold_row) = rows.iter().find(|r| r.fold == Some(turn)) {
                self.turn_fold.anims.insert(
                    fold_row.key.clone(),
                    FoldAnim::Closing {
                        started: now,
                        duration: FOLD_CLOSE,
                        from_height,
                        rows: visible,
                        from_bottom,
                    },
                );
            }
        }
    }

    /// Silently folds any turns held open when leaving the chat so returning
    /// opens cleanly at rest with no animation.
    pub(super) fn fold_held_on_leave(&mut self) {
        if self.model.release_held() {
            self.turn_fold.clear_anims();
            self.dirty = true;
        }
    }

    /// Smoothly toggles a finished turn's `RowKey::Run` fold open or closed.
    /// Returns `true` if handled here, `false` to fall through to default toggle.
    pub(super) fn toggle_turn_fold(&mut self, key: &RowKey, cx: &mut Context<Self>) -> bool {
        if cx.reduce_motion() {
            return false;
        }
        let Some(ix) = self.rows.iter().position(|r| r.key == *key) else {
            return false;
        };
        if self.rows[ix].fold.is_none() {
            return false;
        }
        let is_open = self.model.is_open(key);
        let from_bottom = !self.scrolled_up();
        let viewport_h = self.list.viewport_bounds().size.height;

        // Mid-flight reversal if clicked while already opening.
        if let Some(FoldAnim::Opening { rows, .. }) = self.turn_fold.anims.remove(key) {
            let cur_h = self
                .turn_fold
                .last_height
                .remove(key)
                .map_or(px(120.), |c| c.get());
            self.turn_fold.anims.insert(
                key.clone(),
                FoldAnim::Closing {
                    started: Instant::now(),
                    duration: FOLD_CLOSE,
                    from_height: cur_h,
                    rows,
                    from_bottom,
                },
            );
            self.glide.borrow_mut().skip();
            self.list.remeasure_items(ix..ix + 1);
            cx.notify();
            return true;
        }

        if self.turn_fold.anims.remove(key).is_some() {
            self.turn_fold.last_height.remove(key);
        }

        if is_open {
            let members: HashSet<ItemId> = self.rows[ix].members.iter().cloned().collect();
            let mut indices = vec![ix];
            for (j, r) in self.rows.iter().enumerate().skip(ix + 1) {
                let belongs = match &r.key {
                    RowKey::Item(ScopeId::Main {}, id) | RowKey::Part(ScopeId::Main {}, id, _) => {
                        members.contains(id)
                    }
                    RowKey::Explored(ScopeId::Main {}, _) => {
                        r.members.iter().any(|id| members.contains(id))
                    }
                    _ => false,
                };
                if belongs {
                    indices.push(j);
                } else {
                    break;
                }
            }
            let captured = self.capture_visible_rows(&indices);
            self.wells.retain(|(k, _), _| *k != *key);
            self.selection
                .update(cx, |s, _| s.forget_body(ix * 2..ix * 2 + 2));
            self.model.toggle(key.clone());
            self.glide.borrow_mut().skip();
            if let Some((from_height, visible)) = captured {
                self.turn_fold.anims.insert(
                    key.clone(),
                    FoldAnim::Closing {
                        started: Instant::now(),
                        duration: FOLD_CLOSE,
                        from_height,
                        rows: visible,
                        from_bottom,
                    },
                );
            }
            self.invalidate(cx);
            return true;
        }

        let preview_rows = self.preview_fold_rows(key, from_bottom, cx);
        if preview_rows.is_empty() || viewport_h <= px(0.) {
            return false;
        }
        let max_height = {
            let painted = self.shown.bounds.borrow();
            let row_bounds = painted
                .get(&ix)
                .copied()
                .or_else(|| self.list.bounds_for_item(ix));
            if from_bottom {
                row_bounds.map_or(viewport_h * 0.75, |b| {
                    (b.bottom() - self.list.viewport_bounds().top()).max(px(160.))
                })
            } else {
                row_bounds.map_or(viewport_h * 0.75, |b| {
                    (self.list.viewport_bounds().bottom() - b.top()).max(px(160.))
                })
            }
        };
        self.glide.borrow_mut().skip();
        self.turn_fold.anims.insert(
            key.clone(),
            FoldAnim::Opening {
                started: Instant::now(),
                duration: FOLD_OPEN,
                max_height,
                rows: preview_rows,
                from_bottom,
            },
        );
        self.list.remeasure_items(ix..ix + 1);
        cx.notify();
        true
    }

    fn preview_fold_rows(&self, key: &RowKey, from_bottom: bool, cx: &App) -> Vec<Row> {
        let Some(row) = self.rows.iter().find(|r| r.key == *key) else {
            return Vec::new();
        };
        let Some(view) = self.view(self.hub.read(cx), &ScopeId::Main {}) else {
            return Vec::new();
        };
        let members: Vec<&chasm_protocol::TimelineRow> =
            row.members.iter().filter_map(|id| view.get(id)).collect();
        let slice: &[&chasm_protocol::TimelineRow] = if members.len() <= MAX_OPEN_PREVIEW {
            &members
        } else if from_bottom {
            &members[members.len() - MAX_OPEN_PREVIEW..]
        } else {
            &members[..MAX_OPEN_PREVIEW]
        };
        slice
            .iter()
            .map(|tr| {
                let mut r = Row {
                    key: RowKey::Item(ScopeId::Main {}, tr.item.id.clone()),
                    members: Vec::new(),
                    images: Vec::new(),
                    inline_images: Vec::new(),
                    held: false,
                    fold: None,
                    worked: None,
                    ends_turn: false,
                    depth: 0,
                    gap: super::model::Gap::Tight,
                    ver: 0,
                };
                if !matches!(tr.item.body, ItemBody::ToolCall { .. }) {
                    r.gap = super::model::Gap::Normal;
                }
                r
            })
            .collect()
    }

    /// Advances active fold animations on each render frame, requesting the
    /// next frame and remeasuring only the animating row.
    pub(super) fn tick_turn_folds(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.turn_fold.has_active() {
            return;
        }
        let now = Instant::now();
        let reduced = cx.reduce_motion();
        let mut finished_keys = Vec::new();
        let mut completed_opens = Vec::new();
        let mut remeasure = Vec::new();

        for (key, anim) in &self.turn_fold.anims {
            if let Some(ix) = self.rows.iter().position(|r| r.key == *key) {
                remeasure.push(ix);
            }
            if reduced || anim.finished(now) {
                finished_keys.push(key.clone());
                if matches!(anim, FoldAnim::Opening { .. }) {
                    completed_opens.push(key.clone());
                }
            }
        }
        for key in finished_keys {
            self.turn_fold.anims.remove(&key);
            self.turn_fold.last_height.remove(&key);
        }
        for key in completed_opens {
            if !self.model.is_open(&key) {
                self.model.toggle(key);
                self.dirty = true;
            }
        }
        if !remeasure.is_empty() {
            self.glide.borrow_mut().skip();
            for ix in remeasure {
                if ix < self.rows.len() {
                    self.list.remeasure_items(ix..ix + 1);
                }
            }
        }
        if self.turn_fold.has_active() {
            window.request_animation_frame();
        }
    }

    /// Wraps a fold row in its active curtain element when animating.
    pub(super) fn animate_fold_row(
        &mut self,
        row: &Row,
        rendered: AnyElement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(anim) = self.turn_fold.anims.get(&row.key) else {
            return rendered;
        };
        let now = Instant::now();
        match anim {
            FoldAnim::Closing {
                from_height,
                rows,
                from_bottom,
                ..
            } => {
                let raw = anim.progress(now);
                let from_height = *from_height;
                let from_bottom = *from_bottom;
                let ghost_rows = rows.clone();
                let steps_alpha = (1. - ease_out_cubic(raw)).powf(1.35).clamp(0., 1.);
                let steps = self.render_ghost_steps(&ghost_rows, steps_alpha, window, cx);
                let cell = self
                    .turn_fold
                    .last_height
                    .entry(row.key.clone())
                    .or_insert_with(|| Rc::new(Cell::new(from_height)))
                    .clone();
                FoldCurtain::closing(rendered, steps, from_height, raw, from_bottom, Some(cell))
                    .into_any_element()
            }
            FoldAnim::Opening {
                max_height,
                rows,
                from_bottom,
                ..
            } => {
                let raw = anim.progress(now);
                let max_height = *max_height;
                let from_bottom = *from_bottom;
                let ghost_rows = rows.clone();
                let steps_alpha = ease_out_cubic(raw);
                let steps = self.render_ghost_steps(&ghost_rows, steps_alpha, window, cx);
                let cell = self
                    .turn_fold
                    .last_height
                    .entry(row.key.clone())
                    .or_insert_with(|| Rc::new(Cell::new(px(0.))))
                    .clone();
                FoldCurtain::opening(rendered, steps, max_height, raw, from_bottom, Some(cell))
                    .into_any_element()
            }
        }
    }

    fn render_ghost_steps(
        &mut self,
        rows: &[Row],
        opacity: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let was_ghost = self.turn_fold.rendering_ghost;
        self.turn_fold.rendering_ghost = true;
        let mut stack = div().flex().flex_col().w_full().relative().opacity(opacity);
        for (i, r) in rows.iter().enumerate() {
            let el = self.render_row_of(r.clone(), 100_000 + i, window, cx);
            stack = stack.child(el);
        }
        self.turn_fold.rendering_ghost = was_ghost;
        stack
            .child(div().absolute().inset_0().block_mouse_except_scroll())
            .into_any_element()
    }
}
