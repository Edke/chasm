//! Find in the transcript: `find` while a chat has focus opens a bar over its
//! top right corner (`.findbar`).
//!
//! It searches the text the transcript draws as selectable paragraphs:
//! prompts and their open pasted texts, replies, plans, and tool calls'
//! headers, input and output, each paragraph as [`selectable`] keys it.
//! The text comes from the timeline, the parsed markdown and what was read
//! of outputs and pastes, not from drawn rows, so rows the list hasn't
//! laid out are searched too, as are a folded prompt whole and the calls
//! of a closed card or run. Output not read whole is searched as far as it
//! was read, and the bar says so. While a query is open, the main scope's
//! earlier pages load one after another until the transcript's start is
//! shown; until then the count says more may come.
//!
//! ↵ steps to the next match down the transcript and ⇧↵ to the one up,
//! wrapping. A step opens what hides the match, scrolls its row into view
//! and, once it is laid out, centers the match's line, scrolling the well
//! it is in first. Esc closes the bar and gives focus back to where it
//! was.
//!
//! [`selectable`]: chasm_ui::selectable

use crate::chat::viewer::ImageHost as _;
use std::collections::HashMap;
use std::ops::Range;

use chasm_editor::{Editor, EditorEvent};
use chasm_model::{ItemBody, ItemId, ItemStatus, ScopeId, SpoolPos};
use chasm_protocol::TimelineRow;
use chasm_ui::selectable::{FoundParagraphs, FoundRanges, Key, Pos};
use gpui::{
    App, ClickEvent, Context, Entity, FocusHandle, Focusable, Subscription, Window, actions, div,
    prelude::*,
};

pub(super) use chasm_ui::find_bar::{self, query_style};

use super::ChatView;
use super::model::{Row, RowKey};
use super::rows::Well;
use crate::icons::covers_ink;
use crate::style;
use crate::style::Typed as _;

actions!(
    chat,
    [
        /// Opens the transcript's find bar, or selects its query.
        FindInChat,
        /// The next match down the transcript.
        FindNext,
        /// The next match up the transcript.
        FindPrevious,
        /// Closes the find bar.
        CloseFind,
    ]
);

/// A chat's key context, around its transcript and composer.
pub const CHAT_CONTEXT: &str = "Chat";
/// The find bar's key context.
pub(super) const FIND_CONTEXT: &str = "ChatFind";

/// Binds the find bar's keys, over the editor's own: call after
/// [`chasm_editor::init`].
pub fn init(cx: &mut App) {
    find_bar::bind_keys(cx, FIND_CONTEXT, FindNext, FindPrevious, CloseFind);
}

/// One match: where it is in the transcript and in its paragraph.
struct Hit {
    /// The row it is in, by index and key.
    row: usize,
    key: RowKey,
    /// Its paragraph's selection key.
    para: Key,
    /// Bytes of the paragraph's text.
    range: Range<usize>,
    /// In a folded prompt, how much of its text shows: up to its
    /// paragraph `.0`, of which the first `.1` bytes.
    folded: Option<(usize, usize)>,
    /// The tool card it is in, which opens to show it, if it is in one.
    /// A call of a closed run shows on a row of its own once the run
    /// opens; until then `key` is that row's and `row` the run's.
    card: bool,
    /// The well of `key`'s row it is in, which scrolls on its own.
    well: Option<Well>,
}

/// One entry per projected row, including those with no matches. A page
/// prepend moves the rows and their cumulative counts, not the ranges.
#[derive(Default)]
struct Hits {
    rows: Vec<(RowKey, RowHits)>,
    highlights: FoundParagraphs,
}

struct RowHits {
    ver: u64,
    /// A separate card is searched as if open. Toggling its disclosure
    /// changes the row version but leaves the tool revision alone.
    tool_rev: Option<chasm_protocol::ItemRev>,
    /// Rendered text of a prompt with mentions or pasted text can change
    /// independently of its revision. Keep a fingerprint, not another copy.
    prompt: Option<u64>,
    end: usize,
    paras: Vec<ParaHits>,
    folded: Option<(usize, usize)>,
    unread: bool,
    outputs: Vec<(ItemId, SpoolPos, bool)>,
}

struct ParaHits {
    slot: usize,
    n: usize,
    card: Option<RowKey>,
    well: Option<Well>,
    /// Exclusive match index in the transcript.
    end: usize,
    ranges: FoundRanges,
}

impl ParaHits {
    fn first(&self) -> usize {
        self.end - self.ranges.len()
    }
}

impl Hits {
    fn len(&self) -> usize {
        self.rows.last().map_or(0, |(_, r)| r.end)
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of matches before the given row.
    fn before(&self, row: usize) -> usize {
        self.rows[..row.min(self.rows.len())]
            .last()
            .map_or(0, |(_, r)| r.end)
    }

    fn get(&self, index: usize) -> Option<Hit> {
        let row = self.rows.partition_point(|(_, r)| r.end <= index);
        let (key, r) = self.rows.get(row)?;
        let p = &r.paras[r.paras.partition_point(|p| p.end <= index)];
        Some(Hit {
            row,
            key: p.card.as_ref().unwrap_or(key).clone(),
            para: (row * 2 + p.slot, p.n),
            range: p.ranges[index - p.first()].clone(),
            folded: r.folded,
            card: p.card.is_some(),
            well: p.well,
        })
    }

    /// Find the occurrence and its current key. An inline card's run
    /// is named by its only call, the same id as its separate item row.
    fn position(&self, hit: &Hit, start: usize) -> Option<(usize, &RowKey)> {
        for (key, row) in &self.rows[start..] {
            for p in &row.paras {
                let key = p.card.as_ref().unwrap_or(key);
                let same = match (&hit.key, key) {
                    (RowKey::Run(a, x), RowKey::Item(b, y))
                    | (RowKey::Item(a, x), RowKey::Run(b, y)) => {
                        hit.card && p.card.is_some() && a == b && x == y
                    }
                    _ => key == &hit.key,
                };
                if same
                    && (p.slot, p.n) == (hit.para.0 % 2, hit.para.1)
                    && let Ok(i) = p.ranges.binary_search_by_key(&hit.range.start, |r| r.start)
                {
                    return Some((p.first() + i, key));
                }
            }
        }
        None
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = Hit> + '_ {
        (0..self.len()).map(|i| self.get(i).unwrap())
    }
}

/// A paragraph of a row's searchable text.
#[derive(Hash)]
struct Para {
    /// Its body slot: 0 or 1, the row's two selection bodies.
    slot: usize,
    /// Its number in the body.
    n: usize,
    text: String,
    /// The tool card it is in, if any, by its row's key; for a call of a
    /// closed run, the row it has once the run opens.
    card: Option<RowKey>,
    well: Option<Well>,
}

/// The searchable text of a row.
#[derive(Default)]
struct RowText {
    tool_rev: Option<chasm_protocol::ItemRev>,
    paras: Vec<Para>,
    /// For a folded prompt, how much of its text shows, as in [`Hit`].
    folded: Option<(usize, usize)>,
    /// Prompt decorations and pasted text can change without a new row version.
    volatile: bool,
    /// Whether a tool output in it is searched only as far as it was read.
    unread: bool,
    /// Full outputs can arrive independently of the timeline revision.
    outputs: Vec<(ItemId, SpoolPos, bool)>,
}

impl RowText {
    /// `texts` as paragraphs of body slot `slot`, numbered from 1 as the
    /// markup renderer numbers them.
    fn numbered(slot: usize, texts: Vec<String>) -> Vec<Para> {
        (texts.into_iter().enumerate())
            .map(|(i, text)| Para {
                slot,
                n: i + 1,
                text,
                card: None,
                well: None,
            })
            .collect()
    }

    fn search(self, query: &str, ver: u64, old: Option<RowHits>) -> RowHits {
        let prompt = self
            .volatile
            .then(|| super::model::rehash(ver, (&self.paras, self.folded)));
        if let Some(old) = old
            && old.prompt == prompt
        {
            return old;
        }
        let paras = self
            .paras
            .into_iter()
            .filter_map(|p| {
                let ranges = matches(&p.text, query);
                (!ranges.is_empty()).then(|| ParaHits {
                    slot: p.slot,
                    n: p.n,
                    card: p.card,
                    well: p.well,
                    end: 0,
                    ranges: ranges.into(),
                })
            })
            .collect();
        RowHits {
            ver,
            tool_rev: self.tool_rev,
            prompt,
            end: 0,
            paras,
            folded: self.folded,
            unread: self.unread,
            outputs: self.outputs,
        }
    }
}

pub(super) struct Find {
    editor: Entity<Editor>,
    query: String,
    hits: Hits,
    pub current: Option<usize>,
    /// Earlier pages are still to load, so more matches may come.
    partial: bool,
    /// Some tool output is searched only as far as it was read.
    unread: bool,
    /// The current match was opened up and is to be revealed once the
    /// rows show it.
    opening: bool,
    /// [`super::attachments::texts_settled`] when it last searched, as an
    /// open pasted text read since may match.
    pub texts_settled: u64,
    #[cfg(any(test, feature = "test-support"))]
    searched: usize,
    /// Directories used to shorten tool commands and paths.
    dirs: Vec<String>,
    /// What had focus when the bar opened.
    restore: Option<FocusHandle>,
    _edits: Subscription,
}

impl Find {
    /// What the find field holds.
    #[cfg(test)]
    pub(super) fn field_text<'a>(&self, cx: &'a gpui::App) -> &'a str {
        self.editor.read(cx).text()
    }

    /// The bar with `query` in its field.
    fn new(query: &str, cx: &mut Context<ChatView>) -> Self {
        let editor = cx.new(|cx| chasm_ui::theme::editor(query, |_| query_style(), cx));
        let edits = cx.subscribe(&editor, |this: &mut ChatView, _, event, cx| {
            if matches!(event, EditorEvent::Edited) {
                this.find_edited(cx);
            }
        });
        Self {
            editor,
            query: query.to_owned(),
            hits: Hits::default(),
            current: None,
            partial: false,
            unread: false,
            opening: false,
            texts_settled: 0,
            #[cfg(any(test, feature = "test-support"))]
            searched: 0,
            dirs: Vec::new(),
            restore: None,
            _edits: edits,
        }
    }

    /// The count to show, and whether it says nothing matches.
    fn count(&self) -> Option<(String, bool)> {
        if self.query.is_empty() {
            return None;
        }
        let more = if self.partial { "+" } else { "" };
        Some(match (self.current, self.hits.len()) {
            (_, 0) if self.partial => ("Searching…".to_owned(), false),
            (_, 0) => ("No matches".to_owned(), true),
            (Some(i), n) => (format!("{}/{n}{more}", i + 1), false),
            (None, n) => (format!("{n}{more}"), false),
        })
    }
}

/// The ranges of `hay` that match `needle` in either case, in order and
/// without overlapping. Offsets are `hay`'s own, whatever lowercasing
/// does to lengths.
pub fn matches(hay: &str, needle: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    if needle.is_ascii() && hay.is_ascii() {
        let (h, n) = (hay.as_bytes(), needle.as_bytes());
        let mut at = 0;
        while at + n.len() <= h.len() {
            if h[at..at + n.len()].eq_ignore_ascii_case(n) {
                out.push(at..at + n.len());
                at += n.len();
            } else {
                at += 1;
            }
        }
        return out;
    }
    let folded: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    let mut starts = hay.char_indices().map(|(i, _)| i).peekable();
    while let Some(start) = starts.next() {
        let mut want = folded.iter();
        let mut end = start;
        let mut chars = hay[start..].char_indices();
        let found = loop {
            if want.as_slice().is_empty() {
                break true;
            }
            let Some((i, c)) = chars.next() else {
                break false;
            };
            if !c.to_lowercase().all(|l| want.next() == Some(&l)) {
                break false;
            }
            end = start + i + c.len_utf8();
        };
        if found && end > start {
            out.push(start..end);
            while starts.peek().is_some_and(|&next| next < end) {
                starts.next();
            }
        }
    }
    out
}

impl ChatView {
    /// Opens the find bar, or selects its query if open.
    pub(super) fn open_find(
        &mut self,
        _: &FindInChat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A session not yet run has no transcript; one being rewound has
        // the rewind dock's keys only.
        if self.blank_facts(cx).is_some() || self.rewinding() {
            return;
        }
        // Not behind the image viewer or the output view.
        self.dismiss_viewer(window, cx);
        self.dismiss_output(window, cx);
        self.dismiss_pasted(window, cx);
        if self.find.is_none() {
            let mut find = Find::new("", cx);
            find.restore = window.focused(cx);
            self.find = Some(find);
        }
        let editor = self.find.as_ref().map(|f| f.editor.clone());
        if let Some(editor) = editor {
            let len = editor.read(cx).text().len();
            editor.update(cx, |e, cx| e.select_range(0..len, cx));
            window.focus(&editor.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// The open bar's query field.
    pub(super) fn find_editor(&self) -> Option<Entity<Editor>> {
        self.find.as_ref().map(|f| f.editor.clone())
    }

    /// Opens the find bar on the first of `phrases` that rows `rows` draw,
    /// at its first match there. Whether they draw one.
    pub(super) fn find_in(
        &mut self,
        rows: Range<usize>,
        phrases: &[String],
        cx: &mut Context<Self>,
    ) -> bool {
        let all = std::mem::take(&mut self.rows);
        let texts: Vec<_> = (all[rows.clone()].iter())
            .map(|row| self.row_text(row, cx))
            .collect();
        self.rows = all;
        let drawn = |phrase: &&String| {
            (texts.iter().flat_map(|t| &t.paras)).any(|p| !matches(&p.text, phrase).is_empty())
        };
        let Some(phrase) = phrases.iter().find(drawn) else {
            return false;
        };
        let mut find = Find::new(phrase, cx);
        find.restore = self.find.take().and_then(|f| f.restore);
        self.find = Some(find);
        self.search(0, cx);
        if let Some(find) = &mut self.find {
            find.current = Some(find.hits.before(rows.start));
        }
        self.show_found(None, cx);
        true
    }

    /// Closes the find bar, its matches no longer tinted, and gives focus
    /// back.
    pub(super) fn close_find(
        &mut self,
        _: &CloseFind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(find) = self.find.take() else {
            return;
        };
        self.selection.update(cx, |s, cx| {
            s.set_found(FoundParagraphs::default(), None, false, cx)
        });
        // While the agent asks, focus goes where the question's keys work.
        let back = if self.asking(cx) {
            Some(self.selection.focus_handle(cx))
        } else {
            find.restore
                .filter(|_| self.mode == super::Mode::Active)
                .or_else(|| self.composer_focus(cx))
        };
        if let Some(handle) = back {
            window.focus(&handle, cx);
        }
        cx.notify();
    }

    fn find_next(&mut self, _: &FindNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step_find(true, cx);
    }

    fn find_previous(&mut self, _: &FindPrevious, _: &mut Window, cx: &mut Context<Self>) {
        self.step_find(false, cx);
    }

    /// Moves to the next match down the transcript, or up, wrapping.
    pub(super) fn step_find(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        let n = find.hits.len();
        if n == 0 {
            return;
        }
        find.current = Some(match (find.current, down) {
            (None, _) => 0,
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
        });
        self.show_found(None, cx);
    }

    fn find_edited(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        find.query = find.editor.read(cx).text().to_owned();
        find.hits = Hits::default();
        find.current = None;
        find.opening = false;
        self.search(0, cx);
        // A new query starts at the last match at or above the view's
        // bottom, nearest what was being read.
        let bottom = self.last_visible_row();
        let Some(find) = &mut self.find else { return };
        if !find.hits.is_empty() {
            let at = find.hits.before(bottom + 1);
            find.current = Some(at.saturating_sub(1));
            self.show_found(None, cx);
        } else {
            self.publish_found(false, cx);
        }
        cx.notify();
    }

    /// The last row at least partly in view, as last laid out.
    pub(super) fn last_visible_row(&self) -> usize {
        self.rows_in_view()
            .map_or(self.rows.len().saturating_sub(1), |(_, last)| last)
    }

    /// Searches the rows again after they changed, keeping the current
    /// match where it still is, and loads the next earlier page while
    /// there is one.
    pub(super) fn refresh_find(&mut self, cx: &mut Context<Self>) {
        self.refresh_find_from(0, cx);
    }

    pub(super) fn refresh_find_from(&mut self, start: usize, cx: &mut Context<Self>) {
        let Some(find) = &self.find else { return };
        if find.query.is_empty() {
            return;
        }
        let was = find.current.and_then(|i| find.hits.get(i));
        let open_card = was.as_ref().is_some_and(|hit| {
            hit.card && find.hits.rows[hit.row].0 == hit.key && self.model.is_open(&hit.key)
        });
        let had = !find.hits.is_empty();
        let start = self.search(start, cx);
        let Some(find) = &mut self.find else { return };
        if !had && !find.hits.is_empty() {
            // The first matches, found on a page that came in: they are
            // gone to as a new query's are.
            let bottom = self.last_visible_row();
            let Some(find) = &mut self.find else { return };
            let at = find.hits.before(bottom + 1);
            find.current = Some(at.saturating_sub(1));
            self.show_found(None, cx);
            return;
        }
        // The match being read stays current while it is there; gone, the
        // next one in its row or after, by row identity.
        let opening = std::mem::take(&mut find.opening);
        if was.as_ref().is_some_and(|hit| hit.row < start) {
            if opening {
                self.show_found(None, cx);
            } else {
                self.publish_found(false, cx);
            }
            return;
        }
        if let Some(hit) = &was
            && let Some((index, key)) = find.hits.position(hit, start)
        {
            find.current = Some(index);
            if open_card && *key != hit.key {
                self.show_found((!opening).then_some(hit), cx);
                return;
            }
        } else {
            find.current = was.and_then(|hit| {
                let row = self.rows.iter().position(|r| r.key == hit.key)?;
                let hits = &find.hits;
                (!hits.is_empty()).then(|| hits.before(row).min(hits.len() - 1))
            });
        }
        if opening && find.current.is_some() {
            self.show_found(None, cx);
            return;
        }
        self.publish_found(false, cx);
    }

    /// A reveal leaves all match offsets before its first row intact.
    /// Search from there, rebuilding the suffix whose row indexes or
    /// cumulative match counts may have shifted.
    fn search(&mut self, start: usize, cx: &mut Context<Self>) -> usize {
        let dirs = self.dirs();
        let Some(find) = &mut self.find else { return 0 };
        let query = find.query.clone();
        let mut hits = std::mem::take(&mut find.hits);
        let start = if find.dirs != dirs || query.is_empty() {
            0
        } else {
            start.min(hits.rows.len())
        };
        let mut old: HashMap<_, _> = hits.rows.drain(start..).collect();
        if find.dirs != dirs {
            old.clear();
            find.dirs = dirs;
        }
        // A reply reveal cannot change tool output availability.
        // Output fetches invalidate the full projection.
        let mut unread = start > 0 && find.unread;
        let older = !query.is_empty() && self.has_older(cx);
        if !query.is_empty() {
            let rows = std::mem::take(&mut self.rows);
            hits.rows.reserve(rows.len() - start);
            let kept = hits
                .highlights
                .partition_point(|((body, _), _)| *body < start * 2);
            let mut highlights = Vec::new();
            for (ix, row) in rows.iter().enumerate().skip(start) {
                let cached = old.remove(&row.key).filter(|hits| {
                    (hits.ver == row.ver || self.same_tool(row, hits, cx))
                        && hits
                            .outputs
                            .iter()
                            .all(|(id, pos, loaded)| self.loaded(id, pos) == *loaded)
                });
                let mut found = match cached {
                    Some(hits) if hits.prompt.is_none() => hits,
                    _ => self.row_text(row, cx).search(&query, row.ver, cached),
                };
                found.ver = row.ver;
                unread |= found.unread;
                found.end = hits.len();
                for p in &mut found.paras {
                    found.end += p.ranges.len();
                    p.end = found.end;
                    // A call of a closed run draws none of its paragraphs.
                    if p.card.as_ref().is_none_or(|card| *card == row.key) {
                        highlights.push(((ix * 2 + p.slot, p.n), p.ranges.clone()));
                    }
                }
                hits.rows.push((row.key.clone(), found));
            }
            if kept != hits.highlights.len() || !highlights.is_empty() {
                let mut all = hits.highlights[..kept].to_vec();
                all.extend(highlights);
                hits.highlights = all.into();
            }
            self.rows = rows;
            if older {
                self.load_older(&ScopeId::Main {}, cx);
            }
        }
        if let Some(find) = &mut self.find {
            #[cfg(any(test, feature = "test-support"))]
            {
                find.searched = hits.rows.len() - start;
            }
            find.hits = hits;
            find.partial = older;
            find.unread = unread;
        }
        start
    }

    fn same_tool(&self, row: &Row, hits: &RowHits, cx: &App) -> bool {
        let (RowKey::Item(scope, id), Some(rev)) = (&row.key, hits.tool_rev) else {
            return false;
        };
        self.view(self.hub.read(cx), scope)
            .and_then(|v| v.get(id))
            .is_some_and(|item| item.rev == rev)
    }

    fn loaded(&self, id: &ItemId, pos: &SpoolPos) -> bool {
        matches!(
            self.outputs.get(id, pos),
            Some(super::output::Output::Loaded(_))
        )
    }

    /// Whether the main scope has earlier pages to load.
    fn has_older(&self, cx: &App) -> bool {
        self.view(self.hub.read(cx), &ScopeId::Main {})
            .is_some_and(|v| v.older.is_some())
    }

    /// The text `row` draws as selectable paragraphs.
    fn row_text(&mut self, row: &Row, cx: &mut Context<Self>) -> RowText {
        let (scope, id, n) = match &row.key {
            RowKey::Item(scope, id) => (scope, id, 0),
            RowKey::Part(scope, id, n) => (scope, id, *n),
            RowKey::Run(scope, _) | RowKey::Explored(scope, _) => {
                return self.run_text(row, scope, cx);
            }
            _ => return RowText::default(),
        };
        let hub = self.hub.clone();
        let Some(item) = self.view(hub.read(cx), scope).and_then(|v| v.get(id)) else {
            return RowText::default();
        };
        let streaming = item.item.status == ItemStatus::Streaming;
        match &item.item.body {
            // A skill's call, a subagent type's definition, a wake-up's
            // set-up and a status bar item's check draw rows of their own, not a card.
            ItemBody::ToolCall {
                tool: chasm_model::ToolKind::Skill,
                ..
            } => RowText::default(),
            body if super::subagent_type::defines_subagent(body) => RowText::default(),
            body @ ItemBody::ToolCall { .. } if super::wakeups::wake_up_set(body).is_some() => {
                RowText::default()
            }
            ItemBody::ToolCall { .. } if self.model.is_item_card(id) => RowText::default(),
            ItemBody::ToolCall { .. } => {
                let item = item.clone();
                RowText {
                    tool_rev: Some(item.rev),
                    ..self.calls_text(&[(&item, row.key.clone())])
                }
            }
            ItemBody::UserMessage {
                text,
                source,
                attachments,
                ..
            } => {
                // A report on a request reads as a line of what chasmd says
                // of it, not of its text.
                if super::agent_report::on_request(source.as_ref()).is_some_and(
                    |(session, request)| self.workers.read(cx).draws_line(session, request),
                ) {
                    return RowText::default();
                }
                let attachments = attachments.clone();
                let mut volatile = !attachments.is_empty();
                // A folded report shows none of its text but its gist:
                // any match in it opens it.
                let report =
                    super::agent_report::AgentReport::folding(text, source.as_ref()).is_some();
                // The text the bubble draws.
                let text = super::rows::bubble_text(text, source.as_ref()).to_owned();
                let reply = chasm_model::async_questions::display(&text);
                let text = reply.as_deref().unwrap_or(&text);
                let text = chasm_model::browser_note::shown_with(text, &attachments);
                let open = self.model.is_open(&row.key);
                // The paragraphs as the bubble draws them, with its
                // mentions' chips.
                let mut paras = |text: &str| -> Vec<String> {
                    let doc = self.prompt_docs.get(text);
                    let shown = self.prompt_decorations(&doc, cx);
                    if shown.is_empty() {
                        return chasm_markup_view::doc_texts(&doc);
                    }
                    volatile = true;
                    let blocks = super::markdown::reword(&doc.blocks, &|run| {
                        let segments = shown.get(&run.as_ptr())?;
                        Some(segments.iter().map(|s| s.text.as_ref()).collect())
                    });
                    chasm_markup_view::doc_texts(&markup::Document { blocks })
                };
                let full = paras(text);
                // Where the folded text ends: its last paragraph and that
                // paragraph's length.
                let folded = match report {
                    true => (!open).then_some((0, 0)),
                    false => (!open)
                        .then(|| super::rows::folded_prompt(text))
                        .flatten()
                        .map(|shown| {
                            let shown = paras(&shown);
                            // Markup cut by the fold can read differently from
                            // the whole text; any match then opens the prompt.
                            let prefix = shown.split_last().is_some_and(|(last, rest)| {
                                full.starts_with(rest)
                                    && full.get(rest.len()).is_some_and(|p| p.starts_with(last))
                            });
                            match prefix {
                                true => (shown.len(), shown.last().map_or(0, String::len)),
                                false => (0, 0),
                            }
                        }),
                };
                // Its open pasted texts, as far as their panels show them.
                let mut paras = RowText::numbered(0, full);
                for (i, a) in attachments.iter().enumerate() {
                    let (Some(slot), Some(blob)) =
                        (self.pasted.get_mut(&(row.key.clone(), i)), a.blob())
                    else {
                        continue;
                    };
                    if let super::attachments::Pasted::Shown(shown) =
                        super::attachments::TextPreview::for_chip(slot, blob, cx)
                    {
                        paras.push(Para {
                            slot: 1,
                            n: i,
                            text: shown.text.to_string(),
                            card: None,
                            well: Some(Well::Pasted(i)),
                        });
                    }
                }
                RowText {
                    paras,
                    folded,
                    volatile,
                    ..RowText::default()
                }
            }
            ItemBody::AssistantText { text, .. } => {
                let parsed = match self.markdown.peek(id) {
                    Some(parsed) => parsed,
                    None => {
                        let shown = self.reveals.shown(id, text, item.item.status);
                        let streaming = shown.status == ItemStatus::Streaming;
                        self.markdown.get(id, shown.text, streaming)
                    }
                };
                let paras = parsed
                    .parts
                    .get(n)
                    .map(|part| chasm_markup_view::part_texts(parsed.block(part), part.part))
                    .unwrap_or_default();
                RowText {
                    paras: RowText::numbered(0, paras),
                    ..RowText::default()
                }
            }
            ItemBody::AsyncQuestions { context, questions } => {
                let parsed = self.markdown.get(id, context, false);
                let mut paras =
                    RowText::numbered(0, chasm_markup_view::blocks_texts(&parsed.settled));
                let lines = questions
                    .iter()
                    .flat_map(|q| std::iter::once(&q.title).chain(&q.options));
                paras.extend(RowText::numbered(1, lines.cloned().collect()));
                RowText {
                    paras,
                    ..RowText::default()
                }
            }
            ItemBody::Plan { markdown } => {
                let parsed = self.markdown.get(id, markdown, streaming);
                let mut paras =
                    RowText::numbered(0, chasm_markup_view::blocks_texts(&parsed.settled));
                if let Some(tail) = &parsed.tail {
                    paras.extend(RowText::numbered(1, chasm_markup_view::blocks_texts(tail)));
                }
                RowText {
                    paras,
                    ..RowText::default()
                }
            }
            _ => RowText::default(),
        }
    }

    /// A run's inline card, or the cards its calls draw on separate rows
    /// once the run opens. Search those calls here only while folded.
    fn run_text(&mut self, row: &Row, scope: &ScopeId, cx: &mut Context<Self>) -> RowText {
        let hub = self.hub.clone();
        let Some(view) = self.view(hub.read(cx), scope) else {
            return RowText::default();
        };
        let calls: Vec<_> = match row.members.as_slice() {
            [one] if row.inline_card() => (view.get(one).map(|m| (m.clone(), row.key.clone())))
                .into_iter()
                .collect(),
            _ if self.model.is_open(&row.key) => Vec::new(),
            members => (members.iter())
                .filter_map(|m| view.get(m))
                .map(|m| (m.clone(), RowKey::Item(scope.clone(), m.item.id.clone())))
                .collect(),
        };
        let calls: Vec<_> = calls
            .iter()
            .map(|(call, key)| (call, key.clone()))
            .collect();
        self.calls_text(&calls)
    }

    /// The text of tool `calls`, each with the row key of its card, as
    /// their cards draw it open.
    fn calls_text(&mut self, calls: &[(&TimelineRow, RowKey)]) -> RowText {
        let mut text = RowText::default();
        for (call, card) in calls {
            let item = &call.item;
            let ItemBody::ToolCall {
                tool,
                name,
                input,
                result,
                live_tail,
                ..
            } = &item.body
            else {
                continue;
            };
            if let Some(pos) = result.as_ref().and_then(|r| r.full.as_ref()) {
                text.outputs
                    .push((item.id.clone(), pos.clone(), self.loaded(&item.id, pos)));
            }
            let edit = super::diff::Edit {
                id: &item.id,
                cumulative: None,
                rev: call.rev,
                tool: *tool,
                input,
                result: result.as_ref(),
            };
            let state = super::rows::tool_state(item.status, result.as_ref());
            let (paras, unread) = self.tool_paragraphs(
                name,
                &edit,
                state,
                live_tail.as_deref(),
                matches!(card, RowKey::Run(..)),
            );
            text.unread |= unread;
            text.paras
                .extend(paras.into_iter().map(|(n, well, text)| Para {
                    slot: 0,
                    n,
                    text,
                    card: Some(card.clone()),
                    well,
                }));
        }
        text
    }

    /// Tints the matches, the current one strongly, and with `reveal`
    /// scrolls to it.
    fn publish_found(&mut self, reveal: bool, cx: &mut Context<Self>) {
        let Some(find) = &self.find else { return };
        let ranges = find.hits.highlights.clone();
        let current = find
            .current
            .and_then(|i| find.hits.get(i))
            .filter(|h| self.rows[h.row].key == h.key)
            .map(|h| Pos {
                key: h.para,
                offset: h.range.start,
            });
        self.selection
            .update(cx, |s, cx| s.set_found(ranges, current, reveal, cx));
    }

    /// Opens the current match's prompt or card and run. When moving a
    /// card, preserve the reader's scroll position and any pending reveal.
    fn show_found(&mut self, moved_from: Option<&Hit>, cx: &mut Context<Self>) {
        let Some(hit) = self.find.as_ref().and_then(|f| f.hits.get(f.current?)) else {
            return;
        };
        if hit.card {
            let row = self.rows.get(hit.row).map(|r| r.key.clone());
            let mut opened = false;
            // A call of a closed run gets a row of its own as the run
            // opens; the match is revealed once it has it.
            if let Some(run) = row.filter(|r| *r != hit.key)
                && !self.model.is_open(&run)
            {
                self.toggle(run, cx);
                opened = true;
            }
            if !self.model.is_open(&hit.key) {
                self.toggle(hit.key.clone(), cx);
            }
            if let Some(old) = moved_from
                && let Some(well) = hit.well
                && let Some(handle) = self.wells.remove(&(old.key.clone(), well))
            {
                // A step still waiting for paint targets this same handle.
                self.wells.insert((hit.key, well), handle);
                self.publish_found(false, cx);
                return;
            }
            if opened {
                if let Some(find) = &mut self.find {
                    find.opening = true;
                }
                return;
            }
        }
        let hidden = |(para, len): (usize, usize)| {
            hit.para.1 > para || (hit.para.1 == para && hit.range.end > len)
        };
        // The fold hides only the prompt's own text, in its first body.
        if hit.para.0 % 2 == 0 && hit.folded.is_some_and(hidden) {
            self.toggle(hit.key.clone(), cx);
        }
        let well = hit.well.map(|well| {
            (self.wells.entry((hit.key.clone(), well)))
                .or_default()
                .clone()
        });
        *self.reveal_well.borrow_mut() = well;
        // The canvas after the rows scrolls once it sees where they put
        // the match.
        self.reveal.set((self.reveal.get().0, 0));
        self.publish_found(true, cx);
        cx.notify();
    }

    /// The find bar, over the transcript's top right corner (`.findbar`).
    pub(super) fn render_find(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let find = self.find.as_ref()?;
        let focused = find.editor.focus_handle(cx).contains_focused(window, cx);
        let unread = (find.unread && !find.query.is_empty()).then(|| {
            div()
                .occlude()
                .px(style::space::S8)
                .py(style::space::S2)
                .bg(style::panel2())
                .border_1()
                .border_color(style::edge())
                .rounded(style::radius::R5)
                .ty(style::ty::CAPTION)
                .text_color(style::faint())
                .child("Searching loaded output only")
        });
        let bar = find_bar::compose(find_bar::FindBar {
            id: "chat-find",
            context: FIND_CONTEXT,
            focused,
            editor: find.editor.clone().into_any_element(),
            count: find.count().map(|(label, none)| (label.into(), none)),
            count_selector: None,
            toggles: Vec::new(),
            previous_id: "find-previous",
            previous_tooltip: Box::new(|_, cx| {
                crate::tooltip::command("Previous match", crate::prefix::Cmd::FindPrev, cx)
            }),
            on_previous: Box::new(
                cx.listener(|this, _: &ClickEvent, _, cx| this.step_find(false, cx)),
            ),
            next_id: "find-next",
            next_tooltip: Box::new(|_, cx| {
                crate::tooltip::command("Next match", crate::prefix::Cmd::FindNext, cx)
            }),
            on_next: Box::new(cx.listener(|this, _: &ClickEvent, _, cx| this.step_find(true, cx))),
            close_id: "find-close",
            on_close: Box::new(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.close_find(&CloseFind, window, cx)
            })),
        })
        .on_action(cx.listener(Self::open_find))
        .on_action(cx.listener(Self::close_find))
        .on_action(cx.listener(Self::find_next))
        .on_action(cx.listener(Self::find_previous));
        Some(
            div()
                .absolute()
                .top(style::space::S10)
                .right(style::r(42.))
                .flex()
                .flex_col()
                .items_end()
                .gap(style::space::S4)
                .child(covers_ink(bar))
                .children(unread.map(covers_ink)),
        )
    }

    /// Whether the find bar's query has focus.
    pub(super) fn find_focused(&self, window: &Window, cx: &App) -> bool {
        self.find
            .as_ref()
            .is_some_and(|f| f.editor.focus_handle(cx).contains_focused(window, cx))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use chasm_model::{Item, ItemBody, ItemId, ItemStatus, ScopeId};
    use chasm_protocol::{ItemRev, PageCursor, TimelinePos, TimelineRow};
    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::super::tests::{live, mount_split, reply, serve_live, session};
    use super::super::{ChatView, timeline};
    use super::*;
    use crate::sync::SyncHub;
    use gpui::KeyBinding;

    pub(in crate::chat) fn prompt(pos: u64, text: &str) -> TimelineRow {
        TimelineRow {
            pos: TimelinePos(pos),
            rev: ItemRev { epoch: 1, n: 1 },
            item: Item {
                id: ItemId::user(&format!("i{pos}")),
                scope: ScopeId::Main {},
                parent: None,
                turn: None,
                status: ItemStatus::Complete,
                at_ms: 0,
                body: ItemBody::UserMessage {
                    text: text.into(),
                    action: None,
                    attachments: Vec::new(),
                    source: None,
                    steers: None,
                },
            },
            text_total: None,
        }
    }

    /// Turns `from..to` of a transcript: a prompt and a reply of a few
    /// paragraphs each, the word "zebra" in the reply of each turn of
    /// `zebras`.
    pub(in crate::chat) fn turns(from: u64, to: u64, zebras: &[u64]) -> Vec<TimelineRow> {
        (from..to)
            .flat_map(|t| {
                let animal = if zebras.contains(&t) {
                    "zebra"
                } else {
                    "horse"
                };
                let text = format!(
                    "Turn {t} starts here.\n\n- one point\n- another point\n\n\
                     The {animal} ran across the field.",
                );
                [
                    prompt(t * 2, &format!("Question {t}")),
                    reply(t * 2 + 1, &text, ItemStatus::Complete),
                ]
            })
            .collect()
    }

    /// chasmd's snapshot of the first chat's main scope holding `rows`,
    /// with earlier ones before `older`.
    pub(in crate::chat) fn serve(
        cx: &mut VisualTestContext,
        rows: Vec<TimelineRow>,
        older: Option<u64>,
    ) {
        use chasm_client::Event;
        use chasm_protocol::{ServerMsg, SubId, TopicSnapshot};
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let handle = hub.read_with(cx, |hub, _| {
            hub.handle(&timeline(session(1), ScopeId::Main {})).unwrap()
        });
        let len = rows.len() as u64 + older.unwrap_or(0);
        let events = vec![
            Event::Resubscribed {
                handle,
                sub: SubId(201),
            },
            Event::Topic {
                handle,
                msg: ServerMsg::Snapshot {
                    sub: SubId(201),
                    seq: 0,
                    body: TopicSnapshot::Timeline {
                        rows,
                        len,
                        older: older.map(cursor),
                    },
                },
            },
        ];
        hub.update(cx, |hub, cx| hub.apply_events(events, cx));
        cx.run_until_parked_with_frame();
    }

    fn cursor(before: u64) -> PageCursor {
        PageCursor {
            epoch: 1,
            before: TimelinePos(before),
        }
    }

    /// Opens the first chat's find bar with ⌘F from its composer and
    /// types `query`.
    fn find(chat: &Entity<ChatView>, query: &str, cx: &mut VisualTestContext) {
        let composer = chat.read_with(cx, |c, cx| c.composer_focus(cx).unwrap());
        cx.update(|window, cx| {
            cx.bind_keys([KeyBinding::new("cmd-f", FindInChat, Some(CHAT_CONTEXT))]);
            window.focus(&composer, cx)
        });
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input(query);
        frames(cx);
    }

    /// Draws frames until the chat stops asking for them.
    pub(in crate::chat) fn frames(cx: &mut VisualTestContext) {
        for _ in 0..8 {
            cx.run_until_parked_with_frame();
            if !cx.run_frame() {
                break;
            }
        }
        cx.run_until_parked_with_frame();
    }

    /// The matches' rows, the current one's index, and whether more may
    /// come.
    fn found(
        chat: &Entity<ChatView>,
        cx: &mut VisualTestContext,
    ) -> (Vec<usize>, Option<usize>, bool) {
        chat.read_with(cx, |c, _| {
            let f = c.find.as_ref().unwrap();
            (f.hits.iter().map(|h| h.row).collect(), f.current, f.partial)
        })
    }

    /// Whether row `ix` was painted inside the transcript's viewport.
    pub(in crate::chat) fn in_view(
        chat: &Entity<ChatView>,
        ix: usize,
        cx: &mut VisualTestContext,
    ) -> bool {
        chat.read_with(cx, |c, _| {
            c.rows_in_view()
                .is_some_and(|(first, last)| (first..=last).contains(&ix))
        })
    }

    #[gpui::test]
    fn finds_across_a_long_transcript_and_jumps_out_of_view(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        serve(cx, turns(0, 150, &[3, 149]), None);
        let chat = &chats[0];

        find(chat, "ZEBRA", cx);
        let (rows, current, partial) = found(chat, cx);
        // Both found, the early one in a row never laid out.
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(!partial);
        assert!(!in_view(chat, rows[0], cx), "row {} is in view", rows[0]);
        // A new query starts at the match nearest the view's bottom.
        assert_eq!(current, Some(1));
        assert!(in_view(chat, rows[1], cx));

        // ↵ wraps to the first and scrolls to it, the match placed in the
        // viewport.
        cx.simulate_keystrokes("enter");
        frames(cx);
        assert_eq!(found(chat, cx).1, Some(0));
        assert!(in_view(chat, rows[0], cx), "row {} isn't in view", rows[0]);
        let (rect, viewport) = chat.read_with(cx, |c, cx| {
            let (_, _, rect) = c.selection.read(cx).found_reveal().unwrap();
            (
                rect.expect("the match was laid out"),
                c.list.viewport_bounds(),
            )
        });
        assert!(
            viewport.contains(&rect.origin),
            "{rect:?} not in {viewport:?}"
        );

        // ⇧↵ goes back; Esc closes the bar and gives the composer focus.
        cx.simulate_keystrokes("shift-enter");
        frames(cx);
        assert_eq!(found(chat, cx).1, Some(1));
        assert!(in_view(chat, rows[1], cx));
        cx.simulate_keystrokes("escape");
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.find.is_none()));
        let composer = chat.read_with(cx, |c, cx| c.composer_focus(cx).unwrap());
        assert!(cx.update(|window, _| composer.is_focused(window)));
    }

    fn add_page(cx: &mut VisualTestContext, rows: Vec<TimelineRow>) {
        add_page_at(cx, 1, rows);
    }

    /// The page of `rows` before the loaded ones, as the main scope's
    /// update `seq`.
    pub(in crate::chat) fn add_page_at(
        cx: &mut VisualTestContext,
        seq: u64,
        rows: Vec<TimelineRow>,
    ) {
        use chasm_client::Event;
        use chasm_protocol::{ServerMsg, SubId};
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let handle = hub.read_with(cx, |hub, _| {
            hub.handle(&timeline(session(1), ScopeId::Main {})).unwrap()
        });
        let page = Event::Topic {
            handle,
            msg: ServerMsg::PageAdded {
                sub: SubId(201),
                seq,
                rows,
                older: None,
            },
        };
        hub.update(cx, |hub, cx| hub.apply_events(vec![page], cx));
        frames(cx);
    }

    #[gpui::test]
    fn a_first_match_on_an_earlier_page_is_gone_to(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        // The latest 20 turns show; 10 earlier ones are on a page.
        serve(cx, turns(10, 30, &[]), Some(20));
        let chat = &chats[0];

        find(chat, "zebra", cx);
        let (rows, current, partial) = found(chat, cx);
        assert_eq!((rows.len(), current, partial), (0, None, true));

        add_page(cx, turns(0, 10, &[2]));
        let (rows, current, partial) = found(chat, cx);
        assert_eq!((rows.len(), current, partial), (1, Some(0), false));
        assert!(in_view(chat, rows[0], cx), "row {} isn't in view", rows[0]);
    }

    #[gpui::test]
    fn a_folded_report_is_searched_whole_and_a_match_opens_it(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        let mut report = prompt(
            6,
            "[Agent w finished its turn, sent through chasm.]\n\n\
             Added the retry.\n\n## Changes\n\n- a\n- b\n- c\n\nzebra ran 30 times.",
        );
        let ItemBody::UserMessage { source, .. } = &mut report.item.body else {
            unreachable!()
        };
        *source = Some(chasm_model::PromptSource::Chasm {
            reason: chasm_model::ChasmSource::Report {
                session: "01JEB6Q8Z3M4N5P6Q7R8S9T001".parse().unwrap(),
                request: None,
            },
        });
        let mut rows = turns(0, 3, &[]);
        rows.push(report);
        serve(cx, rows, None);
        let chat = &chats[0];
        cx.run_until_parked_with_frame();
        // Folded, it shows its header and gist, not its text.
        assert!(cx.debug_bounds("agent-report").is_some());
        let key = chat.read_with(cx, |c, _| c.rows.last().unwrap().key.clone());
        assert!(!chat.read_with(cx, |c, _| c.model.is_open(&key)));

        // Its header isn't searched; its hidden text is, and going to a
        // match there opens it.
        find(chat, "sent through", cx);
        assert!(found(chat, cx).0.is_empty());
        find(chat, "zebra", cx);
        let (rows, current, _) = found(chat, cx);
        assert_eq!(current, Some(0));
        assert_eq!(chat.read_with(cx, |c, _| c.rows[rows[0]].key.clone()), key);
        assert!(chat.read_with(cx, |c, _| c.model.is_open(&key)));

        // Its link folds it again.
        cx.run_until_parked_with_frame();
        let link = cx.debug_bounds("agent-report-read").unwrap().center();
        cx.simulate_click(link, gpui::Modifiers::none());
        assert!(!chat.read_with(cx, |c, _| c.model.is_open(&key)));
    }

    #[gpui::test]
    fn a_prompt_is_searched_as_its_bubble_shows_it(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        let mut rows = turns(0, 3, &[]);
        rows.push(prompt(6, "look:\n```sh\nzebra *.rs\n```\n**bold** zebra"));
        serve(cx, rows, None);
        let chat = &chats[0];
        let hits = |query: &str, cx: &mut VisualTestContext| {
            find(chat, query, cx);
            chat.read_with(cx, |c, _| {
                let hits = &c.find.as_ref().unwrap().hits;
                hits.iter()
                    .map(|h| (h.para.1, h.range.clone()))
                    .collect::<Vec<_>>()
            })
        };
        // The paragraph, the code and the paragraph after it.
        assert_eq!(hits("zebra", cx), [(2, 0..5), (3, 5..10)]);
        assert_eq!(hits("```", cx), []);
        assert_eq!(hits("**", cx), []);
        assert_eq!(hits("*.rs", cx), [(2, 6..10)]);
    }

    /// A finished command at `pos` that printed `output`, all of it
    /// unless `cut`.
    pub(in crate::chat) fn command(
        pos: u64,
        command: &str,
        output: &str,
        cut: bool,
    ) -> TimelineRow {
        use chasm_model::{RunSeq, SpoolFile, SpoolPos, ToolKind, ToolOutcome, ToolResult};
        let mut row = prompt(pos, "");
        row.item.id = ItemId::user(&format!("c{pos}"));
        row.item.body = ItemBody::ToolCall {
            tool: ToolKind::Bash,
            name: "Bash".into(),
            input: serde_json::json!({ "command": command }),
            result: Some(ToolResult {
                outcome: ToolOutcome::Success,
                preview: output.into(),
                full: cut.then_some(SpoolPos {
                    run: RunSeq(1),
                    file: SpoolFile::Out,
                    offset: 0,
                    len: 1 << 20,
                }),
                patch: Vec::new(),
                exit_code: Some(0),
                images: Vec::new(),
            }),
            ended_ms: Some(0),
            live_tail: None,
        };
        row
    }

    /// The current match, the key of the row it is on now, and the text
    /// its paragraph was drawn with, if it was.
    fn current(
        chat: &Entity<ChatView>,
        cx: &mut VisualTestContext,
    ) -> (Hit, RowKey, Option<String>) {
        chat.read_with(cx, |c, cx| {
            let f = c.find.as_ref().unwrap();
            let hit = f.hits.get(f.current.unwrap()).unwrap();
            let row = c.rows[hit.row].key.clone();
            let drawn = (c.selection.read(cx).paragraphs())
                .find(|(key, _)| *key == hit.para)
                .map(|(_, text)| text.to_owned());
            (hit, row, drawn)
        })
    }

    #[gpui::test]
    fn a_changed_call_invalidates_a_closed_runs_miss(cx: &mut TestAppContext) {
        use chasm_client::Event;
        use chasm_protocol::{Op, Row, ServerMsg, SubId};
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        let chat = &chats[0];
        serve(
            cx,
            vec![command(0, "ls", "a", false), command(1, "ls", "b", false)],
            None,
        );
        find(chat, "z", cx);
        assert!(found(chat, cx).0.is_empty());

        let mut changed = command(1, "ls", "zzz", false);
        changed.rev.n += 1;
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let handle = hub.read_with(cx, |hub, _| {
            hub.handle(&timeline(session(1), ScopeId::Main {})).unwrap()
        });
        let delta = Event::Topic {
            handle,
            msg: ServerMsg::Delta {
                sub: SubId(201),
                seq: 1,
                ops: vec![Op::Upsert(Box::new(Row::Item(changed)))],
            },
        };
        hub.update(cx, |hub, cx| hub.apply_events(vec![delta], cx));
        frames(cx);
        assert_eq!(found(chat, cx).1, Some(2));
        let (hit, key, drawn) = current(chat, cx);
        assert_eq!(hit.key, key);
        assert_eq!(hit.range, 2..3);
        assert_eq!(drawn.as_deref(), Some("zzz"));
        for (key, start) in [("enter", 0), ("shift-enter", 2)] {
            cx.simulate_keystrokes(key);
            frames(cx);
            assert_eq!(current(chat, cx).0.range.start, start);
        }
    }

    #[gpui::test]
    fn finds_in_the_output_of_a_call_in_a_closed_run_and_opens_it(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        let mut rows = turns(0, 3, &[]);
        rows.push(command(6, "ls", "a\nb", false));
        rows.push(command(7, "cargo test", "test failed: zebra\nok", false));
        rows.push(reply(8, "Done.", ItemStatus::Complete));
        serve(cx, rows, None);
        let chat = &chats[0];
        let run = chat.read_with(cx, |c, _| {
            (c.rows.iter().find(|r| matches!(r.key, RowKey::Run(..))))
                .map(|r| (r.key.clone(), r.members.len()))
        });
        let (run, members) = run.expect("the calls are a run");
        assert_eq!(members, 2);
        assert!(!chat.read_with(cx, |c, _| c.model.is_open(&run)));

        find(chat, "zebra", cx);
        let (hit, row, drawn) = current(chat, cx);
        // The run and the call opened, the call on a row of its own, and
        // the match is where the card draws it.
        assert!(chat.read_with(cx, |c, _| c.model.is_open(&run)));
        assert!(hit.card && hit.well == Some(Well::Output));
        assert_eq!(row, hit.key);
        assert!(chat.read_with(cx, |c, _| c.model.is_open(&hit.key)));
        let drawn = drawn.expect("the output was drawn");
        assert_eq!(&drawn[hit.range.clone()], "zebra");
        assert!(in_view(chat, hit.row, cx));
    }

    #[gpui::test]
    fn output_not_read_whole_is_searched_as_far_as_it_was(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        let mut rows = turns(0, 3, &[]);
        let call = command(6, "make", "building zebra", true);
        let ItemBody::ToolCall {
            result: Some(result),
            ..
        } = &call.item.body
        else {
            unreachable!()
        };
        let full = result.full.clone().unwrap();
        let id = call.item.id.clone();
        rows.push(call);
        serve(cx, rows, None);
        let chat = &chats[0];

        find(chat, "zebra", cx);
        let found = chat.read_with(cx, |c, _| {
            let f = c.find.as_ref().unwrap();
            (f.hits.len(), f.unread)
        });
        assert_eq!(found, (1, true));

        // Loading the whole output doesn't change the timeline revision.
        chat.update(cx, |c, cx| {
            use chasm_protocol::{FetchBody, FetchId};
            c.outputs.start(id, full, FetchId(9));
            let text = "building zebra and zebra";
            c.outputs.answered(
                FetchId(9),
                &Ok(FetchBody::ItemContent {
                    text: text.into(),
                    offset: 0,
                    total: text.len() as u64,
                }),
            );
            c.invalidate(cx);
        });
        frames(cx);
        chat.read_with(cx, |c, _| {
            let f = c.find.as_ref().unwrap();
            assert_eq!((f.hits.len(), f.unread, f.current), (2, false, Some(0)));
        });
    }

    #[test]
    fn matches_either_case_without_overlapping() {
        assert_eq!(matches("Find the find", "FIND"), [0..4, 9..13]);
        assert_eq!(matches("aaaa", "aa"), [0..2, 2..4]);
        assert!(matches("abc", "").is_empty());
        // Offsets are the text's own, however lowercasing changes lengths.
        assert!(matches("xİy straße", "STRASSE").is_empty());
        assert_eq!(matches("Ünïcode ÜNÏ", "ünï"), [0..5, 10..15]);
    }
}
