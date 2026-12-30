//! The transcript's minimap (`.mmap`): a stack of prompt ticks centred
//! beside the transcript. Each tick sits in an 11px row with no gap to the
//! next, so the pointer is always on one. A click on a tick jumps to its
//! prompt.
//!
//! A press held on the rail scrubs, as a scrollbar's thumb drags: the
//! transcript goes to each prompt the pointer passes, with its preview
//! beside the rail, wherever the pointer goes until the button is let go;
//! above or below the rail it holds the first or last prompt. A long
//! chat's rail scrubs through every prompt, not only those its ticks
//! sample. A prompt on a page not loaded yet is gone to once the scrub
//! rests on it or ends there, so passing over earlier prompts loads no
//! pages.
//!
//! Up to [`MAX_TICKS`] prompts, each has a tick, and the pointer on one
//! previews its turn beside the rail. Past that, the ticks sample the
//! chat evenly, and resting on the rail opens a list of every prompt
//! instead (`.mlist`): filterable, with the prompts in view marked, ↑↓
//! and ↵ to pick one and Esc to close. It closes once the pointer has
//! left both the rail and the list, unless its filter has focus.
//!
//! The rail covers every prompt: those on pages the transcript hasn't
//! loaded come from chasmd as their text and times, and a jump to one
//! loads pages until it arrives. It keeps its preview or list across
//! re-renders, such as a reply streaming or a page arriving, until the
//! count of prompts changes.

use std::cell::Cell;
use std::ops::{ControlFlow, Range};
use std::rc::Rc;
use std::time::{Duration, Instant};

use chasm_client::TimelineView;
use chasm_editor::{Editor, EditorEvent};
use chasm_model::{ItemBody, ItemId, ItemStatus, ScopeId};
use chasm_protocol::{FetchBody, FetchId, FetchReq, PageCursor, PromptSummary};
use gpui::{
    App, Bounds, ClickEvent, Context, DispatchPhase, Entity, FocusHandle, Focusable,
    HighlightStyle, KeyBinding, ListOffset, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Rems, Rgba, ScrollHandle, SharedString, StyledText, Subscription, Task,
    Window, actions, canvas, div, prelude::*, px,
};

use super::ChatView;
use super::markdown::{Parsed, TextPart};
use super::model::RowKey;
use crate::icons::{Icon, covers_ink, icon};
use crate::style;
use crate::style::Typed as _;

actions!(
    chat,
    [
        /// The prompt above in the minimap's list.
        RailUp,
        /// The prompt below in the minimap's list.
        RailDown,
        /// Jumps to the minimap list's prompt.
        RailPick,
        /// Closes the minimap's list.
        CloseRail,
    ]
);

/// The minimap list's key context.
pub(super) const LIST_CONTEXT: &str = "ChatRail";

/// Binds the minimap list's keys, over its filter's own: call after
/// [`chasm_editor::init`].
pub fn init(cx: &mut App) {
    let field = format!("{LIST_CONTEXT} > Editor");
    for ctx in [Some(LIST_CONTEXT), Some(field.as_str())] {
        cx.bind_keys([
            KeyBinding::new("up", RailUp, ctx),
            KeyBinding::new("down", RailDown, ctx),
            KeyBinding::new("enter", RailPick, ctx),
            KeyBinding::new("escape", CloseRail, ctx),
        ]);
    }
}

/// The most ticks the rail draws; a longer chat is sampled and listed.
pub(super) const MAX_TICKS: usize = 20;
/// Each tick's row: a 2px tick with padding either side.
const PITCH: f32 = 11.;
/// The rail's width, and its distance from the pane's right edge.
const RAIL_WIDTH: Pixels = px(26.);
const RAIL_RIGHT: Pixels = px(10.);
/// A tick's width at rest and while the rail is in use.
const TICK: f32 = 10.;
const TICK_WIDE: f32 = 20.;
/// The list's size in design pixels, and the gap between it and the
/// rail.
const LIST_WIDTH: Rems = style::r(340.);
const LIST_HEIGHT: f32 = 420.;
const LIST_GAP: Pixels = px(8.);
/// The list's header, above its rows, and each row's height.
const LIST_HEADER: f32 = 40.;
const LIST_ROW: f32 = 26.;
/// The preview shows this much of a reply, and the list this much of a
/// prompt.
const REPLY_CHARS: usize = 400;
const PROMPT_CHARS: usize = 200;
/// The space a jump leaves above the prompt it goes to.
const JUMP_MARGIN: Pixels = px(16.);

/// A prompt this close to where a jump puts it is the one the view is at.
const SAME_SPOT: Pixels = px(1.);
/// How long a scrub rests on an earlier prompt before its pages load.
const SCRUB_SETTLE: Duration = Duration::from_millis(250);

/// The prompts the rail's ticks stand for, of `prompts`: each one up to
/// [`MAX_TICKS`], else that many sampled evenly, the first and last
/// included.
pub(super) fn ticks(prompts: usize) -> Vec<usize> {
    if prompts <= MAX_TICKS {
        return (0..prompts).collect();
    }
    (0..MAX_TICKS)
        .map(|k| (k as f32 / (MAX_TICKS - 1) as f32 * (prompts - 1) as f32).round() as usize)
        .collect()
}

/// The prompt, of `prompts`, a scrub is on at `y` down the rail from its
/// top. Each tick's middle is its own prompt, and between ticks the
/// prompts run evenly, so a sampled rail passes every one. Past either
/// end it holds the first or last.
pub(super) fn scrubbed(y: Pixels, prompts: usize) -> usize {
    let rows = prompts.min(MAX_TICKS);
    if rows < 2 {
        return 0;
    }
    let last = (rows - 1) as f32;
    let at = ((f32::from(y) - PITCH / 2.) / PITCH).clamp(0., last);
    (at / last * (prompts - 1) as f32).round() as usize
}

/// The tick nearest prompt `i` of `prompts`.
pub(super) fn tick_of(i: usize, prompts: usize) -> usize {
    let rows = prompts.min(MAX_TICKS);
    if rows < 2 {
        return 0;
    }
    (i as f32 / (prompts - 1) as f32 * (rows - 1) as f32).round() as usize
}

/// Whether tick `k` of `ticks` is lit: whether any prompt it stands for,
/// from its own up to the next tick's, has its turn in view.
pub(super) fn tick_lit(ticks: &[usize], k: usize, in_view: &[bool]) -> bool {
    let from = ticks[k];
    let to = (ticks.get(k + 1).copied())
        .unwrap_or(in_view.len())
        .max(from + 1)
        .min(in_view.len());
    in_view.get(from..to).is_some_and(|v| v.iter().any(|v| *v))
}

/// The prompts whose text holds `query`, ignoring case, with where in it:
/// all of them for an empty one.
pub(super) fn filter(texts: &[SharedString], query: &str) -> Vec<(usize, Option<Range<usize>>)> {
    let query = query.trim().to_lowercase();
    (texts.iter().enumerate())
        .filter_map(|(i, text)| {
            if query.is_empty() {
                return Some((i, None));
            }
            let lower = text.to_lowercase();
            let at = lower.find(&query)?;
            // Lowercasing can move bytes; then the match isn't marked.
            let range = (lower.len() == text.len()).then(|| at..at + query.len());
            Some((i, range))
        })
        .collect()
}

/// The list's count: all of them, or how many match of all.
pub(super) fn count_label(shown: usize, all: usize, filtering: bool) -> String {
    if filtering {
        format!("{shown} of {all}")
    } else {
        all.to_string()
    }
}

/// The keyboard's row after a step `down` or up from `at`, of `rows`.
pub(super) fn step(at: Option<usize>, rows: usize, down: bool) -> Option<usize> {
    if rows == 0 {
        return None;
    }
    Some(match (at, down) {
        (None, _) => 0,
        (Some(at), true) => (at + 1).min(rows - 1),
        (Some(at), false) => at.saturating_sub(1),
    })
}

/// An open list of the prompts.
struct List {
    filter: Entity<Editor>,
    query: String,
    /// The row the keyboard is on, of those shown.
    at: Option<usize>,
    rows: ScrollHandle,
    /// What had focus before the filter.
    restore: Option<FocusHandle>,
    _subscriptions: [Subscription; 2],
}

/// A press held on the rail.
#[derive(Default)]
struct Scrub {
    /// The prompt under the pointer.
    at: Option<usize>,
    /// An earlier prompt the scrub is on, gone to once it rests or ends.
    pending: Option<usize>,
    settle: Option<Task<()>>,
}

/// The minimap's state between frames.
#[derive(Default)]
pub(super) struct Minimap {
    /// The rows of the main scope's loaded prompts, in order.
    pub prompts: Vec<usize>,
    /// The prompts on pages not loaded yet, oldest first; they come
    /// before [`Self::prompts`].
    pub earlier: Vec<PromptSummary>,
    /// The ask for [`Self::earlier`] on its way, and the page it lists
    /// the prompts before.
    asking: Option<(FetchId, PageCursor)>,
    /// The page an ask failed for, on the connection it was made on.
    failed: Option<(u64, PageCursor)>,
    /// The page [`Self::earlier`] was listed before.
    listed: Option<PageCursor>,
    /// The earlier prompt a jump loads pages until.
    jump: Option<ItemId>,
    /// "Previous message" waits for the prompts before the first loaded
    /// one to be listed.
    previous: bool,
    /// The turn, counting from 1, a jump goes to once the prompts are
    /// counted ([`ChatView::go_to_turn`]).
    pub turn: Option<super::message_link::TurnAt>,
    /// The count of prompts the preview and the list were shown with.
    count: usize,
    /// The tick under the pointer, of a chat short enough for previews.
    pub hovered: Option<usize>,
    /// Reuse the last line until the parse changes, including on reveal ticks.
    reply_preview: Option<(std::rc::Weak<[TextPart]>, SharedString)>,
    over_rail: bool,
    over_list: bool,
    list: Option<List>,
    opening: Option<Task<()>>,
    closing: Option<Task<()>>,
    /// Whether the ticks are wide, and since when, for their easing.
    wide: bool,
    since: Option<Instant>,
    scrub: Option<Scrub>,
    /// Where the rail was last drawn, in the window.
    rail: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl Minimap {
    /// Takes the loaded prompts' rows.
    pub(super) fn set_prompts(&mut self, prompts: Vec<usize>) {
        self.prompts = prompts;
        self.recount();
    }

    /// A new count of prompts drops the preview and the list.
    fn recount(&mut self) {
        let count = self.len();
        if count != self.count {
            self.hovered = None;
            self.list = None;
            self.opening = None;
            self.closing = None;
        }
        self.count = count;
    }

    /// The count of prompts, loaded or not.
    pub(super) fn len(&self) -> usize {
        self.earlier.len() + self.prompts.len()
    }

    /// Whether the list of prompts is open.
    #[cfg(test)]
    pub(super) fn list_open(&self) -> bool {
        self.list.is_some()
    }

    /// The ask for the earlier prompts on its way.
    #[cfg(test)]
    pub(super) fn asking(&self) -> Option<FetchId> {
        self.asking.map(|(req, _)| req)
    }

    /// The list's filter field.
    #[cfg(test)]
    pub(super) fn filter_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.list.as_ref().map(|l| l.filter.focus_handle(cx))
    }

    fn long(&self) -> bool {
        self.len() > MAX_TICKS
    }

    /// Whether every prompt is counted: [`Self::earlier`] lists those on
    /// pages before `older`, the page the transcript loads next, if any.
    pub(super) fn counted(&self, older: Option<PageCursor>) -> bool {
        older.is_none_or(|older| {
            self.listed
                .is_some_and(|c| c.epoch == older.epoch && older.before <= c.before)
        })
    }
}

impl ChatView {
    /// The rows of the main scope's prompts.
    pub(super) fn prompt_rows(&self, cx: &App) -> Vec<usize> {
        let hub = self.hub.read(cx);
        let Some(view) = self.view(hub, &ScopeId::Main {}) else {
            return Vec::new();
        };
        (self.rows.iter().enumerate())
            .filter(|(_, r)| match &r.key {
                RowKey::Item(ScopeId::Main {}, id) => view
                    .get(id)
                    .is_some_and(|t| matches!(t.item.body, ItemBody::UserMessage { .. })),
                _ => false,
            })
            .map(|(ix, _)| ix)
            .collect()
    }

    /// Which prompts' turns, from the prompt to the next one, are in view.
    pub(super) fn turns_in_view(&self) -> Vec<bool> {
        let (earlier, prompts) = (self.minimap.earlier.len(), &self.minimap.prompts);
        let mut out = vec![false; earlier + prompts.len()];
        let Some((first, last)) = self.rows_in_view() else {
            return out;
        };
        // The last earlier prompt's turn goes on in the loaded rows above
        // the first loaded prompt.
        let start = prompts.first().copied().unwrap_or(self.rows.len());
        if earlier > 0 {
            out[earlier - 1] = (first..=last)
                .take_while(|r| *r < start)
                .any(|r| !matches!(self.rows[r].key, RowKey::Older(_)));
        }
        for (k, &row) in prompts.iter().enumerate() {
            let end = prompts.get(k + 1).copied().unwrap_or(self.rows.len());
            out[earlier + k] = row <= last && end > first;
        }
        out
    }

    /// When the latest main-scope item of `rows` started.
    fn last_at(&self, view: &TimelineView, rows: Range<usize>) -> Option<i64> {
        (self.rows[rows].iter())
            .flat_map(|r| match &r.key {
                RowKey::Item(ScopeId::Main {}, id)
                | RowKey::Part(ScopeId::Main {}, id, _)
                | RowKey::Run(ScopeId::Main {}, id)
                | RowKey::Live(ScopeId::Main {}, id) => {
                    std::iter::once(id).chain(r.members.iter()).collect()
                }
                _ => Vec::new(),
            })
            .filter_map(|id| view.get(id).map(|t| t.item.at_ms))
            .max()
    }

    /// Each prompt's text on a line, and how long its turn took, in
    /// seconds.
    fn prompt_texts(&self, cx: &App) -> Vec<(SharedString, Option<i64>)> {
        let hub = self.hub.read(cx);
        let Some(view) = self.view(hub, &ScopeId::Main {}) else {
            return Vec::new();
        };
        let prompts = &self.minimap.prompts;
        let earlier = &self.minimap.earlier;
        // The last earlier prompt's turn may end in the loaded rows.
        let start = prompts.first().copied().unwrap_or(self.rows.len());
        let seam = self.last_at(view, 0..start);
        let secs = |from: i64, to: Option<i64>| to.map(|at| (at - from) / 1000).filter(|s| *s > 0);
        let earlier = earlier.iter().enumerate().map(|(k, p)| {
            let last = match k + 1 == earlier.len() {
                true => p.reply_ms.max(seam),
                false => p.reply_ms,
            };
            (one_line(&p.text, PROMPT_CHARS).into(), secs(p.at_ms, last))
        });
        let loaded = (prompts.iter().enumerate()).map(|(k, &row)| {
            let RowKey::Item(_, id) = &self.rows[row].key else {
                return (SharedString::default(), None);
            };
            let Some(prompt) = view.get(id).map(|t| &t.item) else {
                return (SharedString::default(), None);
            };
            let text = match &prompt.body {
                ItemBody::UserMessage {
                    text,
                    source,
                    attachments,
                    ..
                } => one_line(shown(text, source.as_ref(), attachments), PROMPT_CHARS),
                _ => String::new(),
            };
            // From the prompt to the start of the turn's last item.
            let end = prompts.get(k + 1).copied().unwrap_or(self.rows.len());
            let last = self.last_at(view, row + 1..end);
            (text.into(), secs(prompt.at_ms, last))
        });
        earlier.chain(loaded).collect()
    }

    /// Scrolls to prompt `k`; to an earlier one once the pages down to it
    /// have loaded.
    pub(super) fn go_to_prompt(&mut self, k: usize, cx: &mut Context<Self>) {
        let earlier = self.minimap.earlier.len();
        self.cancel_jump();
        if let Some(p) = self.minimap.earlier.get(k) {
            let id = p.id.clone();
            self.jump_to_earlier(&id, cx);
        } else if let Some(&row) = self.minimap.prompts.get(k - earlier) {
            self.scroll_to_prompt(row);
        }
        cx.notify();
    }

    /// Goes to the prompt above the top of the view, or `forward` to the one
    /// below it, and past the last to the transcript's end, which it then
    /// follows. While a jump waits for its page, it goes on from that jump's
    /// prompt.
    pub fn step_message(&mut self, forward: bool, cx: &mut Context<Self>) {
        let m = &self.minimap;
        let earlier = m.earlier.len();
        let pending = (m.jump.as_ref()).and_then(|id| m.earlier.iter().position(|p| p.id == *id));
        let to = match (pending, forward) {
            (Some(k), true) => Some(k + 1),
            (Some(k), false) => k.checked_sub(1),
            (None, true) if self.at_end() => None,
            (None, true) => self.top_in_view().and_then(|(ix, offset)| {
                (m.prompts.iter())
                    .position(|&row| self.prompt_offset(row) > (ix, offset + SAME_SPOT))
                    .map(|k| earlier + k)
            }),
            (None, false) => (self.top_in_view())
                .and_then(|(ix, offset)| {
                    (m.prompts.iter())
                        .rposition(|&row| self.prompt_offset(row) < (ix, offset - SAME_SPOT))
                        .map(|k| earlier + k)
                })
                .or(earlier.checked_sub(1)),
        };
        match to {
            Some(k) if k < self.minimap.len() => self.go_to_prompt(k, cx),
            _ if forward => self.jump_to_bottom(cx),
            // The first prompt known may not be the first of the chat.
            _ => {
                let older = (self.view(self.hub.read(cx), &ScopeId::Main {})).and_then(|v| v.older);
                self.minimap.previous = pending.is_none() && !self.minimap.counted(older);
            }
        }
    }

    /// Whether the transcript is at its end, where the list has no row at
    /// its top.
    fn at_end(&self) -> bool {
        self.list.is_following_tail()
            || self.list.logical_scroll_top().item_ix >= self.list.item_count()
    }

    /// The row at the top of the view and how much of it is above: where the
    /// list was last told to scroll, or at the end where it was painted.
    fn top_in_view(&self) -> Option<(usize, Pixels)> {
        if self.at_end() {
            return Some((self.rows_in_view()?.0, self.shown.cut.get()));
        }
        let top = self.list.logical_scroll_top();
        Some((top.item_ix, top.offset_in_item))
    }

    /// Loads pages until the earlier prompt `id` arrives, if it is one;
    /// whether it is.
    pub(super) fn jump_to_earlier(&mut self, id: &ItemId, cx: &mut Context<Self>) -> bool {
        if !self.minimap.earlier.iter().any(|p| p.id == *id) {
            return false;
        }
        self.minimap.jump = Some(id.clone());
        self.load_older(&ScopeId::Main {}, cx);
        true
    }

    /// Whether a jump waits for an earlier page.
    pub(super) fn jumping(&self) -> bool {
        self.minimap.jump.is_some()
    }

    /// Gives up a jump still on its way: to an earlier prompt or to a
    /// message a search found.
    pub(super) fn cancel_jump(&mut self) {
        self.sought = None;
        self.minimap.jump = None;
        self.minimap.previous = false;
    }

    /// Goes on with a jump to an earlier prompt once rows changed: to the
    /// prompt once it is loaded, else to the next older page. Rewinding,
    /// the transcript goes to where the conversation would end instead.
    pub(super) fn resume_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.minimap.jump.clone() else {
            return;
        };
        let loaded = self
            .rows
            .iter()
            .position(|r| matches!(&r.key, RowKey::Item(ScopeId::Main {}, item) if *item == id));
        if let Some(row) = loaded {
            self.minimap.jump = None;
            match self.rewinding() {
                true => self.follow_cut(window, cx),
                false => self.scroll_to_prompt(row),
            }
        } else if self.minimap.earlier.iter().any(|p| p.id == id) {
            self.load_older(&ScopeId::Main {}, cx);
        } else {
            self.minimap.jump = None;
        }
    }

    /// Scrolls to the prompt at `row`, [`JUMP_MARGIN`] below the top: into
    /// the space the row keeps above it.
    pub(super) fn scroll_to_prompt(&mut self, row: usize) {
        let (item_ix, offset_in_item) = self.prompt_offset(row);
        self.list.scroll_to(ListOffset {
            item_ix,
            offset_in_item,
        });
    }

    /// Where the list scrolls to for the prompt at `row`.
    fn prompt_offset(&self, row: usize) -> (usize, Pixels) {
        let gap = self.rows.get(row).map_or(px(0.), |r| {
            super::rows::row_gap(r.gap).to_pixels(chasm_ui::tokens::REM * self.zoom)
        });
        (row, (gap - JUMP_MARGIN).max(px(0.)))
    }

    /// Asks chasmd for the prompts on pages not loaded yet, unless it
    /// listed them or is asked already, and lets go of those loaded since.
    pub(super) fn list_earlier(&mut self, cx: &mut Context<Self>) {
        let older = (self.view(self.hub.read(cx), &ScopeId::Main {})).and_then(|v| v.older);
        let m = &mut self.minimap;
        let connection = self.hub.read(cx).state().connection();
        let Some(older) = older else {
            m.earlier.clear();
            m.listed = None;
            m.asking = None;
            return;
        };
        m.earlier.retain(|p| p.pos < older.before);
        // What's kept is listed only before the loaded pages, should they
        // shrink again.
        if let Some(listed) = &mut m.listed
            && listed.epoch == older.epoch
            && older.before < listed.before
        {
            *listed = older;
        }
        let covers = |c: &PageCursor| c.epoch == older.epoch && older.before <= c.before;
        if m.listed.as_ref().is_some_and(covers)
            || m.asking.as_ref().is_some_and(|(_, c)| covers(c))
            || m.failed.as_ref() == Some(&(connection, older))
        {
            return;
        }
        let what = FetchReq::SessionPrompts {
            session: self.session,
            before: older.before,
        };
        let me = cx.weak_entity();
        let req = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(what, me, Self::earlier_listed));
        self.minimap.asking = Some((req, older));
    }

    /// Takes the earlier prompts chasmd listed. A failed ask is made again
    /// once the transcript's pages or the connection change.
    pub(super) fn earlier_listed(
        &mut self,
        fetched: &crate::sync::Fetched,
        cx: &mut Context<Self>,
    ) {
        let Some((req, cursor)) = self.minimap.asking else {
            return;
        };
        if fetched.req != req {
            return;
        }
        self.minimap.asking = None;
        let Ok(FetchBody::SessionPrompts { prompts }) = &fetched.body else {
            let connection = self.hub.read(cx).state().connection();
            self.minimap.failed = Some((connection, cursor));
            return;
        };
        self.minimap.failed = None;
        self.minimap.listed = Some(cursor);
        self.minimap.earlier = prompts.clone();
        self.list_earlier(cx);
        self.minimap.recount();
        self.resume_turn(cx);
        self.refresh_rewind(cx);
        if std::mem::take(&mut self.minimap.previous) {
            self.step_message(false, cx);
        }
        cx.notify();
    }

    /// Whether a text selection is being dragged in the transcript.
    fn selecting(&self, cx: &App) -> bool {
        self.selection.read(cx).dragging()
    }

    /// The pointer came onto the rail or left it.
    fn hover_rail(&mut self, over: bool, window: &mut Window, cx: &mut Context<Self>) {
        let m = &mut self.minimap;
        m.over_rail = over;
        if m.scrub.is_some() {
            // The scrub keeps the preview, and leaves the list shut.
            return;
        }
        if over {
            m.closing = None;
            if m.long() && m.list.is_none() && m.opening.is_none() {
                m.opening = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(style::motion::RAIL_LIST_OPEN)
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        this.minimap.opening = None;
                        if this.minimap.over_rail && this.minimap.scrub.is_none() {
                            this.open_rail_list(window, cx);
                        }
                    })
                    .ok();
                }));
            }
        } else {
            m.opening = None;
            m.hovered = None;
            self.close_rail_soon(window, cx);
        }
        cx.notify();
    }

    /// The pointer came onto the list or left it.
    fn hover_list(&mut self, over: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.minimap.over_list = over;
        if over {
            self.minimap.closing = None;
        } else {
            self.close_rail_soon(window, cx);
        }
    }

    /// A press on the rail at `y` in the window starts a scrub there.
    fn press_rail(&mut self, y: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        self.minimap.opening = None;
        self.close_rail(&CloseRail, window, cx);
        self.minimap.scrub = Some(Scrub::default());
        self.scrub_to(y, cx);
    }

    /// The scrub moved to `y` in the window: to the prompt there, or, of
    /// an earlier one, once it rests there.
    pub(super) fn scrub_to(&mut self, y: Pixels, cx: &mut Context<Self>) {
        let n = self.minimap.len();
        let (Some(rail), Some(scrub)) = (self.minimap.rail.get(), &mut self.minimap.scrub) else {
            return;
        };
        if n == 0 {
            return;
        }
        let i = scrubbed(y - rail.top(), n);
        if scrub.at == Some(i) {
            return;
        }
        scrub.at = Some(i);
        self.minimap.hovered = Some(tick_of(i, n));
        if i < self.minimap.earlier.len() {
            scrub.pending = Some(i);
            scrub.settle = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SCRUB_SETTLE).await;
                this.update(cx, |this, cx| this.settle_scrub(cx)).ok();
            }));
        } else {
            scrub.pending = None;
            scrub.settle = None;
            self.go_to_prompt(i, cx);
        }
        cx.notify();
    }

    /// Goes to the earlier prompt the scrub is on.
    fn settle_scrub(&mut self, cx: &mut Context<Self>) {
        let Some(scrub) = &mut self.minimap.scrub else {
            return;
        };
        scrub.settle = None;
        if let Some(i) = scrub.pending.take() {
            self.go_to_prompt(i, cx);
        }
    }

    /// The press on the rail was let go.
    pub(super) fn end_scrub(&mut self, cx: &mut Context<Self>) {
        if self.minimap.scrub.is_none() {
            return;
        }
        self.settle_scrub(cx);
        let m = &mut self.minimap;
        m.scrub = None;
        if !m.over_rail || m.long() {
            m.hovered = None;
        }
        cx.notify();
    }

    /// Closes the list a moment after the pointer and focus have both left
    /// it and the rail, unless either comes back.
    fn close_rail_soon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rail_list_idle(window, cx) || self.minimap.closing.is_some() {
            return;
        }
        self.minimap.closing = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(style::motion::RAIL_LIST_CLOSE)
                .await;
            this.update_in(cx, |this, window, cx| {
                this.minimap.closing = None;
                if this.rail_list_idle(window, cx) {
                    this.minimap.list = None;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Whether the list is open with neither the pointer nor focus on it
    /// or the rail.
    fn rail_list_idle(&self, window: &Window, cx: &App) -> bool {
        let m = &self.minimap;
        m.list.as_ref().is_some_and(|list| {
            !m.over_rail
                && !m.over_list
                && !list.filter.focus_handle(cx).contains_focused(window, cx)
        })
    }

    fn open_rail_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let filter = cx.new(|cx| chasm_ui::theme::editor("", |_| super::find::query_style(), cx));
        let edits = cx.subscribe(&filter, |this: &mut ChatView, _, event, cx| {
            if matches!(event, EditorEvent::Edited) {
                this.rail_filtered(cx);
            }
        });
        let blurs = cx.on_focus_out(&filter.focus_handle(cx), window, |this, _, window, cx| {
            this.close_rail_soon(window, cx)
        });
        let rows = ScrollHandle::new();
        // Your place in the middle of the list.
        let n = self.minimap.len();
        if let Some(place) = self.turns_in_view().iter().position(|v| *v) {
            let shown = (LIST_HEIGHT - LIST_HEADER).min(n as f32 * LIST_ROW);
            let y = (place as f32 * LIST_ROW + LIST_ROW / 2. - shown / 2.)
                .clamp(0., (n as f32 * LIST_ROW - shown).max(0.));
            rows.set_offset(gpui::point(px(0.), px(-y * self.zoom)));
        }
        self.minimap.list = Some(List {
            filter,
            query: String::new(),
            at: None,
            rows,
            restore: window.focused(cx),
            _subscriptions: [edits, blurs],
        });
        cx.notify();
    }

    fn rail_filtered(&mut self, cx: &mut Context<Self>) {
        let Some(list) = &mut self.minimap.list else {
            return;
        };
        list.query = list.filter.read(cx).text().to_owned();
        list.at = (!list.query.trim().is_empty()).then_some(0);
        list.rows.set_offset(gpui::point(px(0.), px(0.)));
        cx.notify();
    }

    /// The prompts the list shows, by index.
    fn rail_list_rows(&self, cx: &App) -> Vec<usize> {
        let Some(list) = &self.minimap.list else {
            return Vec::new();
        };
        let texts: Vec<_> = self.prompt_texts(cx).into_iter().map(|(t, _)| t).collect();
        filter(&texts, &list.query)
            .into_iter()
            .map(|(i, _)| i)
            .collect()
    }

    fn rail_step(&mut self, down: bool, cx: &mut Context<Self>) {
        let rows = self.rail_list_rows(cx).len();
        let Some(list) = &mut self.minimap.list else {
            return;
        };
        list.at = step(list.at, rows, down);
        if let Some(at) = list.at {
            list.rows.scroll_to_item(at);
        }
        cx.notify();
    }

    fn rail_up(&mut self, _: &RailUp, _: &mut Window, cx: &mut Context<Self>) {
        self.rail_step(false, cx);
    }

    fn rail_down(&mut self, _: &RailDown, _: &mut Window, cx: &mut Context<Self>) {
        self.rail_step(true, cx);
    }

    fn rail_pick(&mut self, _: &RailPick, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rail_list_rows(cx);
        let at = self.minimap.list.as_ref().and_then(|l| l.at).unwrap_or(0);
        if let Some(&k) = rows.get(at) {
            self.go_to_prompt(k, cx);
            self.close_rail(&CloseRail, window, cx);
        }
    }

    fn close_rail(&mut self, _: &CloseRail, window: &mut Window, cx: &mut Context<Self>) {
        let Some(list) = self.minimap.list.take() else {
            return;
        };
        self.minimap.closing = None;
        if list.filter.focus_handle(cx).contains_focused(window, cx) {
            let back = (list.restore)
                .filter(|_| self.mode == super::Mode::Active)
                .or_else(|| self.composer_focus(cx));
            if let Some(handle) = back {
                window.focus(&handle, cx);
            }
        }
        cx.notify();
    }

    /// The rail beside the transcript, with two prompts or more, and its
    /// list while open.
    pub(super) fn render_minimap(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let n = self.minimap.len();
        if n < 2 {
            return None;
        }
        let ids = ticks(n);
        let in_view = self.turns_in_view();

        // The ticks ease between their widths at rest and in use.
        let scrub = self.minimap.scrub.as_ref().map(|s| s.at);
        let scrubbing = scrub.is_some();
        let wide = self.minimap.over_rail || self.minimap.list.is_some() || scrubbing;
        if wide != self.minimap.wide {
            self.minimap.wide = wide;
            self.minimap.since = Some(Instant::now());
        }
        let t = (self.minimap.since)
            .map_or(1., |since| {
                since.elapsed().as_secs_f32() / style::motion::TICK.as_secs_f32()
            })
            .min(1.);
        if t < 1. {
            window.request_animation_frame();
        }
        let eased = 1. - (1. - t) * (1. - t);
        let (from, to) = if wide {
            (TICK, TICK_WIDE)
        } else {
            (TICK_WIDE, TICK)
        };
        let width = from + (to - from) * eased;

        let selecting = self.selecting(cx);
        let hovered = self.minimap.hovered;
        // A scrub previews its prompt on a sampled rail too.
        let previewed = match scrub {
            Some(at) => hovered.zip(at),
            None => hovered
                .filter(|_| !self.minimap.long())
                .map(|k| (k, ids[k])),
        };
        let preview = previewed.and_then(|(k, i)| self.render_preview(k, i, cx));
        let ticks = (0..ids.len()).map(|k| {
            let lit = tick_lit(&ids, k, &in_view);
            let color: Rgba = match () {
                _ if hovered == Some(k) => style::accent(),
                _ if lit && wide => style::strong(),
                _ if lit => style::alpha(style::text(), 0.5),
                _ => style::alpha(style::text(), 0.22),
            };
            div()
                .id(("minimap-tick", k))
                .h(px(PITCH))
                .flex_none()
                .flex()
                .items_center()
                .justify_end()
                .pr(px(3.))
                .when(!selecting, |tick| tick.cursor_pointer())
                .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                    if *over && this.selecting(cx) || this.minimap.scrub.is_some() {
                        return;
                    }
                    let m = &mut this.minimap;
                    if *over && !m.long() {
                        m.hovered = Some(k);
                    } else if !*over && m.hovered == Some(k) {
                        m.hovered = None;
                    }
                    cx.notify();
                }))
                .child(div().w(px(width)).h(px(2.)).rounded(px(1.)).bg(color))
        });

        // Where the rail is, and while a scrub holds, the pointer's moves
        // and release wherever they are.
        let bounds = self.minimap.rail.clone();
        let me = cx.weak_entity();
        let track = canvas(
            move |rail, _, _| bounds.set(Some(rail)),
            move |_, _, window, _| {
                if !scrubbing {
                    return;
                }
                let moved = me.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    (moved.update(cx, |this, cx| match e.pressed_button {
                        Some(MouseButton::Left) => this.scrub_to(e.position.y, cx),
                        _ => this.end_scrub(cx),
                    }))
                    .ok();
                });
                let released = me.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && e.button == MouseButton::Left {
                        released.update(cx, |this, cx| this.end_scrub(cx)).ok();
                    }
                });
            },
        )
        .absolute()
        .size_full();

        let rail = div()
            .id("minimap")
            .relative()
            .w(RAIL_WIDTH)
            .flex()
            .flex_col()
            // A selection dragged across the rail goes on as if it weren't
            // there: the rail neither widens nor previews.
            .on_hover(cx.listener(|this, over: &bool, window, cx| {
                if !*over || !this.selecting(cx) {
                    this.hover_rail(*over, window, cx)
                }
            }))
            // A press on the rail scrubs, and doesn't start a selection.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.press_rail(e.position.y, window, cx);
                }),
            )
            .debug_selector(|| "minimap-rail".into())
            .children(ticks)
            .child(track)
            .children(preview.map(covers_ink));

        let list = self.render_rail_list(&in_view, window, cx);
        Some(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right(RAIL_RIGHT)
                .flex()
                .items_center()
                .child(rail)
                .children(list.map(|list| {
                    // Centred on the rail and kept inside the pane.
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right(RAIL_WIDTH + LIST_GAP)
                        .py(style::r(8.))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .child(covers_ink(list))
                })),
        )
    }

    /// The preview beside tick `k`, of prompt `i`: the prompt, its turn's
    /// last reply, and where the turn is.
    fn render_preview(&mut self, k: usize, i: usize, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let n = self.minimap.len();
        let (prompt, reply) = self.turn_preview(i, cx)?;
        let secs = self.prompt_texts(cx).get(i).and_then(|(_, s)| *s);
        let place = match secs {
            Some(secs) => format!("Turn {} of {n} · {}", i + 1, super::dock::duration(secs)),
            None => format!("Turn {} of {n}", i + 1),
        };
        Some(
            div()
                .absolute()
                .right(RAIL_WIDTH + LIST_GAP)
                .top(px(k as f32 * PITCH + PITCH / 2. - 16.))
                .w(style::r(290.))
                .flex()
                .flex_col()
                .gap(style::r(5.))
                .pt(style::r(9.))
                .px(style::r(11.))
                .pb(style::r(10.))
                .bg(style::panel2())
                .border_1()
                .border_color(style::edge())
                .rounded(style::radius::R8)
                .shadow(popup_shadow())
                .ty(style::ty::LABEL)
                .child(
                    div()
                        .text_color(style::strong())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .line_clamp(2)
                        .child(prompt),
                )
                .children(
                    reply.map(|reply| div().text_color(style::muted()).line_clamp(3).child(reply)),
                )
                .child(
                    div()
                        .text_color(style::faint())
                        .ty(style::ty::CAPTION)
                        .child(place),
                ),
        )
    }

    /// The list of prompts, while open.
    fn render_rail_list(
        &self,
        in_view: &[bool],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let list = self.minimap.list.as_ref()?;
        let focused = list.filter.focus_handle(cx).contains_focused(window, cx);
        let texts = self.prompt_texts(cx);
        let all = texts.len();
        let names: Vec<_> = texts.iter().map(|(t, _)| t.clone()).collect();
        let shown = filter(&names, &list.query);
        let filtering = !list.query.trim().is_empty();
        let count = count_label(shown.len(), all, filtering);
        let rows = (shown.iter().enumerate()).map(|(r, (i, range))| {
            let i = *i;
            let (text, secs) = texts[i].clone();
            let here = in_view.get(i).copied().unwrap_or(false);
            let highlights = range.clone().map(|range| {
                let mark = HighlightStyle {
                    color: Some(style::accent().into()),
                    font_weight: Some(gpui::FontWeight::SEMIBOLD),
                    ..Default::default()
                };
                (range, mark)
            });
            div()
                .id(("minimap-row", i))
                .relative()
                .flex_none()
                .h(style::r(LIST_ROW))
                .px(style::r(8.))
                .flex()
                .items_center()
                .gap(style::r(8.))
                .rounded(style::radius::R5)
                .cursor_pointer()
                .text_color(style::text2())
                .hover(|s| s.bg(style::sel()).text_color(style::text()))
                .when(list.at == Some(r), |d| {
                    d.bg(style::sel()).text_color(style::text())
                })
                // Your place: an accent bar and bold text, apart from the fill.
                .when(here, |d| {
                    d.child(
                        div()
                            .absolute()
                            .left(px(1.))
                            .top(style::r(6.))
                            .bottom(style::r(6.))
                            .w(px(2.))
                            .rounded(px(1.))
                            .bg(style::accent()),
                    )
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.go_to_prompt(i, cx);
                }))
                .child(
                    div()
                        .flex_none()
                        .min_w(style::r(18.))
                        .text_right()
                        .text_color(style::faint())
                        .child((i + 1).to_string()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .when(here, |d| {
                            d.text_color(style::accent())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                        })
                        .child(StyledText::new(text).with_highlights(highlights)),
                )
                .children(secs.map(|secs| {
                    div()
                        .flex_none()
                        .text_color(style::faint())
                        .ty(style::ty::CAPTION)
                        .child(super::dock::duration(secs))
                }))
        });
        let placeholder = list.query.is_empty().then(|| {
            div()
                .absolute()
                .top_0()
                .left_0()
                .text_color(style::faint())
                .child("Filter your messages")
        });
        let field = div()
            .flex_none()
            .mt(style::r(8.))
            .mx(style::r(8.))
            .mb(style::r(4.))
            .px(style::r(8.))
            .h(style::height::H28)
            .flex()
            .items_center()
            .gap(style::r(7.))
            .border_1()
            .border_color(if focused {
                style::edge()
            } else {
                style::border()
            })
            .rounded(style::radius::R6)
            .bg(style::bg())
            .text_color(style::faint())
            .child(icon(Icon::Search, style::icon::I12).text_color(style::faint()))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .children(placeholder)
                    .child(list.filter.clone()),
            )
            .child(div().flex_none().ty(style::ty::CAPTION).child(count));
        let none = shown.is_empty().then(|| {
            div()
                .pt(style::r(6.))
                .px(style::r(8.))
                .pb(style::r(8.))
                .text_color(style::faint())
                .child("No messages match")
        });
        Some(
            div()
                .id("minimap-list")
                .debug_selector(|| "minimap-list".into())
                .key_context(LIST_CONTEXT)
                .on_action(cx.listener(Self::rail_up))
                .on_action(cx.listener(Self::rail_down))
                .on_action(cx.listener(Self::rail_pick))
                .on_action(cx.listener(Self::close_rail))
                .on_hover(
                    cx.listener(|this, over: &bool, window, cx| this.hover_list(*over, window, cx)),
                )
                .occlude()
                .flex_shrink(1.)
                .min_h_0()
                .w(LIST_WIDTH)
                .max_h(style::r(LIST_HEIGHT))
                .flex()
                .flex_col()
                .bg(style::panel2())
                .border_1()
                .border_color(style::edge())
                .rounded(style::radius::R8)
                .shadow(popup_shadow())
                .ty(style::ty::LABEL)
                .child(field)
                .child(
                    div()
                        .id("minimap-rows")
                        .flex_shrink(1.)
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&list.rows)
                        .px(style::r(4.))
                        .pb(style::r(4.))
                        .flex()
                        .flex_col()
                        .children(rows)
                        .children(none)
                        .child(chasm_ui::scroll_edges::scroll_edges(
                            "chat-minimap-edges",
                            &list.rows,
                        )),
                ),
        )
    }

    /// Prompt `k`'s text and the start of its turn's last reply, each on
    /// a line; only the text of an earlier prompt.
    fn turn_preview(
        &mut self,
        k: usize,
        cx: &mut Context<Self>,
    ) -> Option<(SharedString, Option<SharedString>)> {
        if let Some(p) = self.minimap.earlier.get(k) {
            return Some((one_line(&p.text, usize::MAX).into(), None));
        }
        let k = k - self.minimap.earlier.len();
        let row = *self.minimap.prompts.get(k)?;
        let end = (self.minimap.prompts.get(k + 1).copied()).unwrap_or(self.rows.len());
        let hub = self.hub.clone();
        let hub = hub.read(cx);
        let view = self.view(hub, &ScopeId::Main {})?;
        let RowKey::Item(_, id) = &self.rows.get(row)?.key else {
            return None;
        };
        let ItemBody::UserMessage {
            text,
            source,
            attachments,
            ..
        } = &view.get(id)?.item.body
        else {
            return None;
        };
        let prompt = one_line(shown(text, source.as_ref(), attachments), usize::MAX);
        let reply = self.rows[row + 1..end].iter().rev().find_map(|r| {
            let (RowKey::Item(ScopeId::Main {}, id) | RowKey::Part(ScopeId::Main {}, id, _)) =
                &r.key
            else {
                return None;
            };
            let row = view.get(id)?;
            let ItemBody::AssistantText { text, .. } = &row.item.body else {
                return None;
            };
            Some((id, text, row.text_total, row.item.status))
        });
        let reply = reply.map(|(id, text, total, status)| {
            // As it reads, without the markup.
            let parsed = self.markdown.peek(id).unwrap_or_else(|| {
                let (text, _) = self.outputs.reply_text(id, text, total);
                let shown = self.reveals.shown(id, text, status);
                self.markdown
                    .get(id, shown.text, shown.status == ItemStatus::Streaming)
            });
            let parts = std::rc::Rc::downgrade(&parsed.parts);
            if let Some((previous, preview)) = &self.minimap.reply_preview
                && previous.ptr_eq(&parts)
            {
                return preview.clone();
            }
            let preview = SharedString::from(reply_line(&parsed));
            self.minimap.reply_preview = Some((parts, preview.clone()));
            preview
        });
        Some((prompt.into(), reply))
    }
}

/// A floating popup's shadow.
fn popup_shadow() -> Vec<gpui::BoxShadow> {
    vec![chasm_ui::shadow(
        style::shadows::float_shadow().into(),
        12.,
        32.,
        0.,
    )]
}

/// What the chat shows of a prompt of `text` from `source`, sent with
/// `attachments`: without an agent's header, and of a browser note the
/// comment. chasmd lists earlier prompts as shown already.
fn shown<'a>(
    text: &'a str,
    source: Option<&'a chasm_model::PromptSource>,
    attachments: &[chasm_model::Attachment],
) -> &'a str {
    chasm_model::browser_note::shown_with(without_header(text, source), attachments)
}

/// A prompt's words on one line, cut after `chars` characters. A report
/// chasm sent on another agent says who and what happened, as its card's
/// header does, before what it says.
fn one_line(text: &str, chars: usize) -> String {
    let report = super::agent_report::AgentReport::parse(text)
        .map(|report| format!("{}: {}", report.head, report.body));
    let text = report.as_deref().unwrap_or(text);
    let reply = chasm_model::async_questions::display(text);
    let text = reply.as_deref().unwrap_or(text);
    let mut line = Line::new(chars);
    let _ = line.leaf(text.chars());
    line.text
}

/// Read directly from the parsed reply so even a single large leaf only
/// contributes the characters that fit in the preview.
fn reply_line(parsed: &Parsed) -> String {
    let mut line = Line::new(REPLY_CHARS);
    for block in parsed
        .settled
        .iter()
        .chain(parsed.tail.iter().flat_map(|t| t.iter()))
    {
        if line.blocks(std::slice::from_ref(block.as_ref())).is_break() {
            return line.text;
        }
    }
    // Only a whole question reply can be decoded. Keep the decoder's
    // input bounded even when a code block contains a large JSON example.
    match chasm_model::async_questions::display(&line.text) {
        Some(reply) => one_line(&reply, REPLY_CHARS),
        None => line.text,
    }
}

struct Line {
    text: String,
    left: usize,
}

impl Line {
    fn new(left: usize) -> Self {
        Self {
            text: String::new(),
            left,
        }
    }

    fn push(&mut self, c: char) -> ControlFlow<()> {
        if self.left == 0 {
            self.text.push('…');
            return ControlFlow::Break(());
        }
        self.text.push(c);
        self.left -= 1;
        ControlFlow::Continue(())
    }

    /// Separate leaves and words with one space. Wait for the next word
    /// so trailing whitespace alone never adds an ellipsis.
    fn leaf(&mut self, chars: impl Iterator<Item = char>) -> ControlFlow<()> {
        let mut space = !self.text.is_empty();
        for c in chars {
            if c.is_whitespace() {
                space = !self.text.is_empty();
                continue;
            }
            if space {
                self.push(' ')?;
                space = false;
            }
            self.push(c)?;
        }
        ControlFlow::Continue(())
    }

    fn blocks(&mut self, blocks: &[markup::Block]) -> ControlFlow<()> {
        use markup::Block;

        fn spans(spans: &[markup::Span]) -> impl Iterator<Item = char> {
            spans.iter().flat_map(|span| span.text.chars())
        }
        for block in blocks {
            match block {
                Block::Paragraph(s) | Block::Heading { spans: s, .. } => self.leaf(spans(s))?,
                Block::Code { text, .. } | Block::Html(text) => self.leaf(text.chars())?,
                Block::Suggestion(lines) => self.leaf(lines.iter().flat_map(|l| l.chars()))?,
                Block::Quote { blocks, .. } | Block::Alert { blocks, .. } => self.blocks(blocks)?,
                Block::List(list) => {
                    for item in &list.items {
                        self.blocks(&item.blocks)?;
                    }
                }
                Block::Table(table) => {
                    for cell in std::iter::once(&table.header).chain(&table.rows).flatten() {
                        self.leaf(spans(cell))?;
                    }
                }
                Block::Aligned { block, .. } => self.blocks(std::slice::from_ref(block))?,
                Block::Details {
                    summary, blocks, ..
                } => {
                    self.leaf(spans(summary))?;
                    self.blocks(blocks)?;
                }
                Block::Grid(grid) => {
                    for cell in grid.rows.iter().flatten() {
                        self.blocks(&cell.blocks)?;
                    }
                }
                Block::Rule => {}
            }
        }
        ControlFlow::Continue(())
    }
}

/// A prompt another agent sent without the header that names it, or an
/// automation's without what chasmd says around it.
pub(super) fn without_header<'a>(
    text: &'a str,
    source: Option<&'a chasm_model::PromptSource>,
) -> &'a str {
    match source {
        Some(chasm_model::PromptSource::Agent { .. }) => chasm_model::without_agent_header(text),
        _ => chasm_model::PromptSource::prompt(source, text),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    use chasm_model::ItemStatus;
    use chasm_protocol::{ItemRev, TimelineRow};
    use gpui::{Modifiers, MouseButton, Point, TestAppContext, VisualTestContext};

    use super::super::find::tests::{frames, in_view, prompt, serve};
    use super::super::tests::{live, mount_split, reply, serve_live, session};
    use super::super::timeline;
    use crate::sync::SyncHub;

    /// `n` turns, each a prompt "Question t" and a reply, the last reply
    /// still streaming.
    fn chat(n: u64) -> Vec<TimelineRow> {
        (0..n)
            .flat_map(|t| {
                let status = if t + 1 == n {
                    ItemStatus::Streaming
                } else {
                    ItemStatus::Complete
                };
                [
                    prompt(t * 2, &format!("Question {t}")),
                    reply(t * 2 + 1, &format!("Answer {t}."), status),
                ]
            })
            .collect()
    }

    /// Mounts chats, the first holding `n` turns, scrolled to its end.
    fn mount(n: u64, cx: &mut TestAppContext) -> (Entity<ChatView>, VisualTestContext) {
        let (chats, mut window_cx) = mount_split(cx);
        let cx = &mut window_cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        serve(cx, chat(n), None);
        frames(cx);
        (chats[0].clone(), window_cx)
    }

    /// The middle of tick `k`, and a point left of the list.
    fn tick(k: usize, cx: &mut VisualTestContext) -> Point<Pixels> {
        let rail = cx.debug_bounds("minimap-rail").expect("the rail shows");
        gpui::point(
            rail.center().x,
            rail.top() + px(k as f32 * PITCH + PITCH / 2.),
        )
    }

    fn away(cx: &mut VisualTestContext) -> Point<Pixels> {
        let rail = cx.debug_bounds("minimap-rail").unwrap();
        gpui::point(rail.left() - px(400.), rail.top())
    }

    fn hover(at: Point<Pixels>, cx: &mut VisualTestContext) {
        cx.simulate_mouse_move(at, None, Modifiers::none());
        cx.run_until_parked_with_frame();
    }

    fn open(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> bool {
        chat.read_with(cx, |c, _| c.minimap.list_open())
    }

    /// The last reply grows by a delta, as it streams.
    fn stream(more: &str, cx: &mut VisualTestContext, n: u64) {
        use chasm_client::Event;
        use chasm_protocol::{Op, Row, ServerMsg, SubId};
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let handle = hub.read_with(cx, |hub, _| {
            hub.handle(&timeline(session(1), ScopeId::Main {})).unwrap()
        });
        let mut row = reply(
            n * 2 - 1,
            &format!("Answer {}. {more}", n - 1),
            ItemStatus::Streaming,
        );
        row.rev = ItemRev { epoch: 1, n: 2 };
        let msg = ServerMsg::Delta {
            sub: SubId(201),
            seq: 1,
            ops: vec![Op::Upsert(Box::new(Row::Item(row)))],
        };
        hub.update(cx, |hub, cx| {
            hub.apply_events(vec![Event::Topic { handle, msg }], cx)
        });
        frames(cx);
    }

    /// chasmd lists the ten prompts on the page before those loaded.
    fn list_ten_earlier(chat: &Entity<ChatView>, cx: &mut VisualTestContext) {
        use chasm_protocol::TimelinePos;
        let (req, _) = chat.read_with(cx, |c, _| c.minimap.asking.unwrap());
        let prompts = (0..10)
            .map(|t| PromptSummary {
                id: ItemId::user(&format!("i{}", t * 2)),
                pos: TimelinePos(t * 2),
                text: format!("Question {t}"),
                at_ms: 0,
                reply_ms: None,
                attachments: Vec::new(),
                rewindable: false,
            })
            .collect();
        let body = Ok(FetchBody::SessionPrompts { prompts });
        chat.update(cx, |c, cx| {
            c.earlier_listed(&crate::sync::Fetched { req, body }, cx)
        });
        frames(cx);
    }

    /// A chat whose earlier pages aren't loaded lists their prompts as
    /// chasmd tells them, and a jump to one loads the page and leaves
    /// [`JUMP_MARGIN`] above it.
    #[gpui::test]
    fn earlier_pages_prompts_are_listed_and_jumped_to(cx: &mut TestAppContext) {
        use chasm_client::Event;
        use chasm_protocol::{ServerMsg, SubId, TimelinePos};

        use super::super::find::tests::turns;
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        // The latest 20 turns show; 10 earlier ones are on a page.
        serve(cx, turns(10, 30, &[]), Some(20));
        frames(cx);
        let chat = chats[0].clone();
        let (req, before) = chat.read_with(cx, |c, _| c.minimap.asking.unwrap());
        assert_eq!(before.before, TimelinePos(20));
        // A failed ask isn't made again on the same connection, and is
        // once that changes.
        let failed = Err(chasm_protocol::FetchError::Internal {
            message: "disconnected".into(),
        });
        chat.update(cx, |c, cx| {
            c.earlier_listed(&crate::sync::Fetched { req, body: failed }, cx);
            c.list_earlier(cx);
            assert!(c.minimap.asking.is_none());
            c.minimap.failed.as_mut().unwrap().0 += 1;
            c.list_earlier(cx);
        });
        list_ten_earlier(&chat, cx);
        let texts = chat.read_with(cx, |c, cx| c.prompt_texts(cx));
        assert_eq!(texts.len(), 30);
        assert_eq!(texts[0].0.as_ref(), "Question 0");
        assert_eq!(texts[29].0.as_ref(), "Question 29");
        let lit = chat.read_with(cx, |c, _| c.turns_in_view());
        assert!(!lit[..10].iter().any(|v| *v));

        // A jump to the third waits for the page, then goes to it.
        chat.update(cx, |c, cx| c.go_to_prompt(2, cx));
        assert!(chat.read_with(cx, |c, _| c.jumping()));
        // A link to a turn still waits on it.
        assert!(chat.read_with(cx, |c, _| c.turn_pending()));
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let handle = hub.read_with(cx, |hub, _| {
            hub.handle(&timeline(session(1), ScopeId::Main {})).unwrap()
        });
        let page = Event::Topic {
            handle,
            msg: ServerMsg::PageAdded {
                sub: SubId(201),
                seq: 1,
                rows: turns(0, 10, &[]),
                older: None,
            },
        };
        hub.update(cx, |hub, cx| hub.apply_events(vec![page], cx));
        frames(cx);
        let (jumping, earlier, count) = chat.read_with(cx, |c, _| {
            (c.jumping(), c.minimap.earlier.len(), c.minimap.len())
        });
        assert_eq!((jumping, earlier, count), (false, 0, 30));
        assert!(!chat.read_with(cx, |c, _| c.turn_pending()));
        let row = chat.read_with(cx, |c, _| c.minimap.prompts[2]);
        assert!(in_view(&chat, row, cx));
        let (top, gap, viewport) = chat.read_with(cx, |c, _| {
            (
                c.list.bounds_for_item(row).unwrap().top(),
                super::super::rows::row_gap(c.rows[row].gap).to_pixels(chasm_ui::tokens::REM),
                c.list.viewport_bounds().top(),
            )
        });
        assert_eq!(top + gap, viewport + JUMP_MARGIN);
    }

    fn step(chat: &Entity<ChatView>, forward: bool, cx: &mut VisualTestContext) {
        chat.update(cx, |c, cx| c.step_message(forward, cx));
        frames(cx);
    }

    /// The prompt the view is at, as a jump leaves it.
    fn at_prompt(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> Option<usize> {
        chat.read_with(cx, |c, _| {
            let top = c.top_in_view()?;
            (c.minimap.prompts.iter())
                .position(|&row| c.prompt_offset(row) == top)
                .map(|k| c.minimap.earlier.len() + k)
        })
    }

    fn follows(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> bool {
        chat.read_with(cx, |c, _| c.list.is_following_tail())
    }

    /// Three turns with replies many screens long, then one of a line,
    /// still streaming.
    fn mount_long(cx: &mut TestAppContext) -> (Entity<ChatView>, VisualTestContext) {
        let (chats, mut window_cx) = mount_split(cx);
        let cx = &mut window_cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        let mut rows: Vec<_> = (0..3)
            .flat_map(|t| {
                let text = "A paragraph.\n\n".repeat(200);
                [
                    prompt(t * 2, &format!("Question {t}")),
                    reply(t * 2 + 1, &text, ItemStatus::Complete),
                ]
            })
            .collect();
        rows.push(prompt(6, "Question 3"));
        rows.push(reply(7, "Answer 3.", ItemStatus::Streaming));
        serve(cx, rows, None);
        frames(cx);
        (chats[0].clone(), window_cx)
    }

    /// Previous goes back a prompt at a time and stays at the first; Next
    /// goes the other way and ends up following the end.
    #[gpui::test]
    fn stepping_goes_through_every_prompt_and_ends_at_the_end(cx: &mut TestAppContext) {
        let (chat, mut cx) = mount_long(cx);
        let cx = &mut cx;
        assert!(follows(&chat, cx));
        // The last prompt is in view, so the one above is that of the
        // reply cut off at the top.
        for at in [2, 1, 0, 0] {
            step(&chat, false, cx);
            assert_eq!(at_prompt(&chat, cx), Some(at));
            assert!(!follows(&chat, cx));
        }
        for at in [1, 2] {
            step(&chat, true, cx);
            assert_eq!(at_prompt(&chat, cx), Some(at));
        }
        // The last can't reach the top: the view ends up at the end.
        step(&chat, true, cx);
        step(&chat, true, cx);
        assert!(follows(&chat, cx));

        // Keys pressed faster than frames are drawn each count.
        chat.update(cx, |c, cx| {
            c.step_message(false, cx);
            c.step_message(false, cx);
        });
        frames(cx);
        assert_eq!(at_prompt(&chat, cx), Some(1));
    }

    #[gpui::test]
    fn the_list_filters_and_picks_with_the_keyboard(cx: &mut TestAppContext) {
        let (chat, mut cx) = mount(28, cx);
        let cx = &mut cx;
        hover(tick(0, cx), cx);
        cx.advance_clock(Duration::from_millis(201));
        frames(cx);
        // The last turn is in view: your place.
        let here = chat.read_with(cx, |c, _| c.turns_in_view());
        assert!(here[27]);
        assert!(!here[0]);
        let rows = |cx: &mut VisualTestContext| chat.read_with(cx, |c, cx| c.rail_list_rows(cx));
        assert_eq!(rows(cx).len(), 28);

        let filter = chat.read_with(cx, |c, cx| c.minimap.filter_focus(cx).unwrap());
        cx.update(|window, cx| window.focus(&filter, cx));
        cx.simulate_input("question 1");
        frames(cx);
        stream("And more.", cx, 28);
        assert!(open(&chat, cx), "the list closed as the reply streamed");
        assert_eq!(rows(cx), vec![1, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]);
        let label = chat.read_with(cx, |c, cx| {
            let m = &c.minimap;
            count_label(c.rail_list_rows(cx).len(), m.prompts.len(), true)
        });
        assert_eq!(label, "11 of 28");

        // Focus in the filter keeps the list open with the pointer away.
        hover(away(cx), cx);
        cx.advance_clock(Duration::from_millis(300));
        cx.run_until_parked_with_frame();
        assert!(open(&chat, cx));

        // The first match is the keyboard's; ↓↓↑ ↵ picks the second,
        // "Question 10".
        cx.simulate_keystrokes("down down up enter");
        frames(cx);
        assert!(!open(&chat, cx), "↵ closes the list");
        let row = chat.read_with(cx, |c, _| c.minimap.prompts[10]);
        assert!(in_view(&chat, row, cx), "didn't jump to prompt 10");

        // Nothing matching says so; Esc closes.
        hover(tick(0, cx), cx);
        cx.advance_clock(Duration::from_millis(201));
        frames(cx);
        let filter = chat.read_with(cx, |c, cx| c.minimap.filter_focus(cx).unwrap());
        cx.update(|window, cx| window.focus(&filter, cx));
        cx.simulate_input("zebra");
        frames(cx);
        assert!(rows(cx).is_empty());
        cx.simulate_keystrokes("escape");
        frames(cx);
        assert!(!open(&chat, cx), "Esc didn't close the list");
    }

    fn press(at: Point<Pixels>, cx: &mut VisualTestContext) {
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        frames(cx);
    }

    fn drag(at: Point<Pixels>, cx: &mut VisualTestContext) {
        cx.simulate_mouse_move(at, MouseButton::Left, Modifiers::none());
        frames(cx);
    }

    fn release(at: Point<Pixels>, cx: &mut VisualTestContext) {
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        frames(cx);
    }

    /// Whether loaded prompt `k` is in view.
    fn prompt_in_view(chat: &Entity<ChatView>, k: usize, cx: &mut VisualTestContext) -> bool {
        let row = chat.read_with(cx, |c, _| c.minimap.prompts[k]);
        in_view(chat, row, cx)
    }

    /// Scrubbing over prompts on pages not loaded loads nothing until it
    /// rests on one or ends there.
    #[gpui::test]
    fn a_scrub_loads_earlier_pages_only_once_it_settles(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        serve(cx, super::super::find::tests::turns(10, 30, &[]), Some(20));
        frames(cx);
        let chat = chats[0].clone();
        list_ten_earlier(&chat, cx);
        let jumping = |cx: &mut VisualTestContext| chat.read_with(cx, |c, _| c.jumping());
        // Ticks 0 to 5 stand for earlier prompts.
        assert!(ticks(30)[5] < 10);

        press(tick(0, cx), cx);
        for k in 1..=5 {
            cx.advance_clock(Duration::from_millis(100));
            drag(tick(k, cx), cx);
            assert!(!jumping(cx), "tick {k} loaded a page mid-scrub");
        }
        // Resting on one goes to it.
        cx.advance_clock(SCRUB_SETTLE);
        frames(cx);
        assert!(jumping(cx), "a rest didn't go to the prompt");
        // Back on a loaded prompt, the jump gives way to it.
        drag(tick(19, cx), cx);
        assert!(!jumping(cx));
        assert!(prompt_in_view(&chat, 19, cx));
        // Letting go on an earlier prompt goes to it at once.
        drag(tick(2, cx), cx);
        assert!(!jumping(cx));
        release(tick(2, cx), cx);
        assert!(jumping(cx), "the release didn't go to the prompt");
    }
}
