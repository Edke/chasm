//! The unchanged lines around a file's hunks: rows that say how many there
//! are, and showing them.
//!
//! A patch names the two versions it compares ([`PatchEnds`]), and chasmd
//! answers lines of those versions only, so what is shown never mixes with
//! another. What is unchanged is part of the version before, so lines shown
//! stay when the file is edited elsewhere: they are kept by their number in
//! that version, and shown where the patch read since still leaves them out.
//!
//! Rows that are shown become lines of the hunks they are next to, in the
//! [`Prepared`] everything else reads, so comments, find, selecting and side
//! by side take them as any other line.

use std::collections::BTreeMap;
use std::rc::Rc;

use super::*;
use crate::chat::diff::{Hidden, Hunk, Row, Sign};
use crate::icons::{Icon, icon};

/// Lines a click shows.
const STEP: u32 = 20;

/// Lines shown around a comment on lines that weren't.
const AROUND: u32 = 3;

/// The keys that show more lines and all of them, as they are shown.
pub(super) const MORE_KEY: &str = "E";
pub(super) const ALL_KEY: &str = "⇧E";

/// Unchanged lines shown, by their number in the old file.
pub(super) type Shown = BTreeMap<u32, String>;

/// The unchanged lines around a patch's hunks.
pub(super) struct Unchanged {
    ends: PatchEnds,
    /// The patch's own hunks.
    hunks: Rc<[Hunk]>,
    shown: Shown,
    /// The row each of `hunks` starts at.
    starts: Vec<usize>,
}

impl Unchanged {
    pub(super) fn approx_bytes(&self) -> usize {
        let hunks: usize = self
            .hunks
            .iter()
            .map(|h| {
                std::mem::size_of::<Hunk>()
                    + h.lines
                        .iter()
                        .map(|(_, l)| l.len() + std::mem::size_of::<(Sign, String)>())
                        .sum::<usize>()
            })
            .sum();
        let shown: usize = self
            .shown
            .values()
            .map(|l| l.len() + std::mem::size_of::<(u32, String)>())
            .sum();
        hunks + shown + self.starts.len() * std::mem::size_of::<usize>()
    }
}

/// Lines asked for and not answered yet.
pub(super) struct Asked {
    id: FetchId,
    path: String,
    ends: PatchEnds,
    ignore_whitespace: bool,
    /// By their numbers in the old file.
    lines: Range<u32>,
}

#[cfg(test)]
impl Asked {
    pub(super) fn id(&self) -> FetchId {
        self.id
    }
}

/// Which of the lines of a row to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Which {
    /// The last ones, over the change after them.
    Last,
    /// The first ones, under the change before them.
    First,
    All,
}

/// A row of unchanged lines, and whether there is a change on each side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Gap {
    lines: Hidden,
    before: bool,
    after: bool,
}

impl Gap {
    /// The lines `which` names, by their numbers in the old file.
    fn range(&self, which: Which) -> Range<u32> {
        let (start, end) = (self.lines.old, self.lines.old + self.lines.count);
        match which {
            _ if !self.long() => start..end,
            Which::All => start..end,
            Which::Last => end - STEP..end,
            Which::First => start..start + STEP,
        }
    }

    /// There are more lines than a click shows.
    fn long(&self) -> bool {
        self.lines.count > STEP
    }

    /// What a click on the row shows.
    fn usual(&self) -> Which {
        match self.after {
            true => Which::Last,
            false => Which::First,
        }
    }
}

impl Unchanged {
    /// `hunks` of the file at `path` with the lines `shown` around them,
    /// ready to draw; none if the hunks don't tell what is between them.
    pub(super) fn new(
        path: &str,
        hunks: &[Hunk],
        ends: PatchEnds,
        shown: Shown,
    ) -> Option<(Prepared, Self)> {
        Self::lay(path, hunks.into(), ends, shown)
    }

    fn lay(
        path: &str,
        hunks: Rc<[Hunk]>,
        ends: PatchEnds,
        shown: Shown,
    ) -> Option<(Prepared, Self)> {
        let mut laid = Laid::default();
        // The next line of each file.
        let (mut old, mut new) = (1u32, 1u32);
        let mut starts = Vec::with_capacity(hunks.len());
        for hunk in hunks.iter() {
            let count = |not: Sign| hunk.lines.iter().filter(|(s, _)| *s != not).count() as u32;
            let (olds, news) = (count(Sign::Added), count(Sign::Removed));
            // A side with no lines starts at the line before it.
            let (at_old, at_new) = hunk.start?;
            let to_old = at_old + u32::from(olds == 0);
            let to_new = at_new + u32::from(news == 0);
            if to_old.checked_sub(old)? != to_new.checked_sub(new)? {
                return None;
            }
            laid.unchanged((old, new), to_old, &shown);
            starts.push(laid.rows);
            laid.lines((to_old, to_new), hunk.lines.iter().cloned());
            (old, new) = (to_old + olds, to_new + news);
        }
        laid.unchanged((old, new), old + ends.after, &shown);
        laid.gaps.resize(laid.hunks.len() + 1, None);
        let prepared = Prepared::with_hidden(path, &laid.hunks, &laid.gaps);
        let around = Self {
            ends,
            hunks,
            shown,
            starts,
        };
        Some((prepared, around))
    }

    /// The lines shown that `patch`, read again, has as they are.
    pub(super) fn kept(&self, patch: &FilePatch, ignore_whitespace: bool) -> Shown {
        match patch {
            FilePatch::Hunks {
                ends: Some(ends), ..
            } if self.same(ends, ignore_whitespace) => self.shown.clone(),
            _ => Shown::new(),
        }
    }

    /// The unchanged lines of a patch between `ends` are those of this
    /// one's versions: they are the old file's, but for their whitespace
    /// where that isn't compared.
    fn same(&self, ends: &PatchEnds, ignore_whitespace: bool) -> bool {
        self.ends.old == ends.old && (!ignore_whitespace || self.ends.new == ends.new)
    }
}

/// Hunks and what is between them, laid out from the top.
#[derive(Default)]
struct Laid {
    hunks: Vec<Hunk>,
    /// The lines not shown before each hunk, and after the last.
    gaps: Vec<Option<Hidden>>,
    rows: usize,
}

impl Laid {
    /// The unchanged lines from `old` and `new` up to `end` of the old file.
    fn unchanged(&mut self, (old, new): (u32, u32), end: u32, shown: &Shown) {
        let mut at = old;
        for (&line, text) in shown.range(old..end.max(old)) {
            self.hide(at, line, new + (at - old));
            self.lines((line, new + (line - old)), [(Sign::Same, text.clone())]);
            at = line + 1;
        }
        self.hide(at, end, new + (at - old));
    }

    /// The lines from `old` up to `end` aren't shown.
    fn hide(&mut self, old: u32, end: u32, new: u32) {
        if old >= end {
            return;
        }
        self.gaps.resize(self.hunks.len(), None);
        self.gaps.push(Some(Hidden {
            old,
            new,
            count: end - old,
        }));
        self.rows += 1;
    }

    /// Lines from `start` on, in the hunk before them unless lines
    /// between aren't shown.
    fn lines(&mut self, start: (u32, u32), lines: impl IntoIterator<Item = (Sign, String)>) {
        if self.hunks.is_empty() || self.gaps.len() > self.hunks.len() {
            self.hunks.push(Hunk {
                start: Some(start),
                lines: Vec::new(),
            });
        }
        let hunk = self.hunks.last_mut().expect("one was pushed");
        let before = hunk.lines.len();
        hunk.lines.extend(lines);
        self.rows += hunk.lines.len() - before;
    }
}

/// Where each line of `old` is in `new`, which has the same ones and more
/// unchanged ones between them.
fn went(old: &Prepared, new: &Prepared) -> Vec<Option<usize>> {
    let mut next = 0;
    (0..old.rows.len())
        .map(|row| {
            let line = review::line(old, row)?;
            let id = (line.sign, line.old, line.new);
            let at = (next..new.rows.len()).find(|&row| {
                review::line(new, row).is_some_and(|l| (l.sign, l.old, l.new) == id)
            })?;
            next = at + 1;
            Some(at)
        })
        .collect()
}

impl ChangesView {
    /// The rows the patch's own hunks start at, of the file at `path`.
    pub(super) fn hunk_rows(&self, path: &str) -> Vec<usize> {
        match self.patches.get(path) {
            Some(Patch::Ready {
                unchanged: Some(around),
                ..
            }) => around.starts.clone(),
            Some(Patch::Ready { prepared, .. }) => {
                let gaps = (prepared.rows.iter().enumerate())
                    .filter(|(_, row)| matches!(row, Row::Gap))
                    .map(|(at, _)| at + 1);
                std::iter::once(0).chain(gaps).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The unchanged lines row `row` of the file at `path` stands for.
    pub(super) fn hidden_at(&self, path: &str, row: usize) -> Option<Gap> {
        let Some(Patch::Ready { prepared, .. }) = self.patches.get(path) else {
            return None;
        };
        let Row::Hidden(lines) = *prepared.rows.get(row)? else {
            return None;
        };
        Some(Gap {
            lines,
            before: row > 0,
            after: row + 1 < prepared.rows.len(),
        })
    }

    /// The unchanged lines right above hunk `k` of the file at `index`.
    pub(super) fn hidden_over(&self, index: usize, k: usize) -> Option<Gap> {
        let path = &self.files().get(index)?.path;
        let Some(Patch::Ready {
            unchanged: Some(around),
            ..
        }) = self.patches.get(path)
        else {
            return None;
        };
        self.hidden_at(path, around.starts.get(k)?.checked_sub(1)?)
    }

    /// The unchanged lines `item` stands for, and its file.
    fn hidden_in(&self, item: Item) -> Option<(usize, Gap)> {
        let path = |index: usize| Some(self.files().get(index)?.path.as_str());
        match item {
            Item::Row(f, row) => Some((f, self.hidden_at(path(f)?, row)?)),
            Item::Pair(f, k) => {
                let row = self.pairs.get(path(f)?)?.get(k)?.old?;
                Some((f, self.hidden_at(path(f)?, row)?))
            }
            Item::Hunk(f, k) => Some((f, self.hidden_over(f, k)?)),
            _ => None,
        }
    }

    /// The unchanged lines the keys show: the first in view.
    fn keys_gap(&self) -> Option<(usize, Gap)> {
        let view = self.list.viewport_bounds();
        let covered = self.headed();
        (self.items.iter().enumerate())
            .skip(self.list.logical_scroll_top().item_ix)
            .map_while(|(ix, item)| Some((item, self.list.bounds_for_item(ix)?)))
            .take_while(|(_, at)| at.top() < view.bottom())
            .filter(|(_, at)| at.bottom() > view.top() + covered)
            .find_map(|(item, _)| self.hidden_in(*item))
    }

    pub(super) fn key_show_more(&mut self, all: bool, cx: &mut Context<Self>) {
        if self.whole().is_some() || (self.viewing.is_none() && !self.keys_apply()) {
            return;
        }
        if let Some((index, gap)) = self.keys_gap() {
            let which = if all { Which::All } else { gap.usual() };
            self.show_gap(index, gap, which, cx);
        }
    }

    fn show_gap(&mut self, index: usize, gap: Gap, which: Which, cx: &mut Context<Self>) {
        self.ask_lines(index, gap.range(which), cx);
    }

    /// Asks for `lines` of the old version of the file at `index`, unless
    /// some of them are asked for.
    fn ask_lines(&mut self, index: usize, lines: Range<u32>, cx: &mut Context<Self>) {
        let Some(FetchReq::ChangedFile {
            worktree,
            scope,
            path,
            old_path,
            ignore_whitespace,
        }) = self.patch_want(index)
        else {
            return;
        };
        let Some(Patch::Ready {
            unchanged: Some(around),
            ..
        }) = self.patches.get(&path)
        else {
            return;
        };
        let overlaps =
            |a: &Asked| a.path == path && a.lines.start < lines.end && lines.start < a.lines.end;
        if lines.is_empty() || self.showing_more.iter().any(overlaps) {
            return;
        }
        let ends = around.ends.clone();
        let what = FetchReq::UnchangedLines {
            worktree,
            scope,
            path: path.clone(),
            old_path,
            ignore_whitespace,
            ends: ends.clone(),
            start: lines.start,
            count: lines.end - lines.start,
        };
        let me = cx.weak_entity();
        let id = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(what, me, Self::fetched));
        self.showing_more.push(Asked {
            id,
            path,
            ends,
            ignore_whitespace,
            lines,
        });
    }

    /// Takes the answer `fetched` if it is of unchanged lines asked for.
    pub(super) fn more_fetched(&mut self, fetched: &Fetched, cx: &mut Context<Self>) -> bool {
        let at = (self.showing_more.iter()).position(|a| a.id == fetched.req);
        let Some(at) = at else {
            return false;
        };
        let asked = self.showing_more.remove(at);
        let fixed = settled(&self.scope);
        let index = self.files().iter().position(|f| f.path == asked.path);
        let current = match self.patches.get_mut(&asked.path) {
            Some(Patch::Ready {
                unchanged: Some(around),
                stale,
                ..
            }) if asked.ignore_whitespace == self.ignore_whitespace
                && around.same(&asked.ends, asked.ignore_whitespace) =>
            {
                Some(stale)
            }
            _ => None,
        };
        let (Some(index), Some(stale)) = (index, current) else {
            // Of a version no longer shown. Threads can be on lines of the
            // one that is.
            self.show_threads(Some(&asked.path), cx);
            self.relist_path(&asked.path);
            self.arrive(cx);
            cx.notify();
            return true;
        };
        match &fetched.body {
            Ok(FetchBody::UnchangedLines { lines }) => {
                // Threads on others of them waited for these.
                if self.show_lines(index, asked.lines.start, lines, cx) && !lines.is_empty() {
                    self.show_threads(Some(&asked.path), cx);
                }
            }
            // The file changed since its patch was read, which is read again.
            Err(chasm_protocol::FetchError::NotFound {}) if !fixed => *stale = true,
            other => {
                let why = match other {
                    Err(e) => fetch_error(e),
                    Ok(other) => format!("chasmd answered {other:?}"),
                };
                cx.emit(ChangesEvent::Failed(format!(
                    "The unchanged lines can't be shown: {why}"
                )));
            }
        }
        // A thread whose lines don't show goes over the file.
        self.relist_path(&asked.path);
        if fetched.body.is_err() {
            self.going.take_if(|(path, _)| *path == asked.path);
        }
        self.arrive(cx);
        cx.notify();
        true
    }

    /// Shows `lines`, from line `start` of the old version on, of the file at
    /// `index`. What is above them stays where it is, or what is in view if
    /// they are over it. False if they don't fit in.
    fn show_lines(
        &mut self,
        index: usize,
        start: u32,
        lines: &[String],
        cx: &mut Context<Self>,
    ) -> bool {
        let path = self.files()[index].path.clone();
        let Some(Patch::Ready {
            prepared,
            stale,
            source,
            unchanged: Some(around),
            ids,
            ..
        }) = self.patches.get(&path)
        else {
            return false;
        };
        let mut shown = around.shown.clone();
        shown.extend((start..).zip(lines.iter().cloned()));
        let (hunks, ends) = (around.hunks.clone(), around.ends.clone());
        let Some((mut now, around)) = Unchanged::lay(&path, hunks, ends, shown) else {
            return false;
        };
        now.hidden = prepared.hidden;
        let rows = went(prepared, &now);
        now.carry_styles(prepared, &rows);
        let patch = Patch::Ready {
            widest: widest(&now),
            prepared: Box::new(now),
            stale: *stale,
            source: source.clone(),
            unchanged: Some(around),
            ids: ids.clone(),
        };
        let at = (self.items.iter()).position(|item| {
            self.hidden_in(*item)
                .is_some_and(|(f, gap)| f == index && gap.range(Which::All).contains(&start))
        });
        let (mut top, before) = (self.list.logical_scroll_top(), self.items.len());
        let old = self.patches.insert(path.clone(), patch);
        self.follow_lines(&path, old.as_ref(), Some(&rows));
        self.follow_behind(&path, &rows);
        self.selection.update(cx, |selection, cx| {
            let to = |(key, n): selectable::Key| {
                if key >> 40 != index {
                    return Some((key, n));
                }
                let row = (key & ((1 << 40) - 1)) >> 2;
                let row = (*rows.get(row)?)?;
                Some(((index << 40) | (row << 2) | (key & 3), n))
            };
            selection.move_keys(to, cx);
        });
        if let Some(items) = self.relist_file(index) {
            self.list.remeasure_items(items);
        }
        if let Some(at) = at {
            if top.item_ix > at {
                top.item_ix = (top.item_ix + self.items.len()).saturating_sub(before);
            }
            self.list.scroll_to(top);
        }
        self.refind_moved(index, &rows, cx);
        cx.notify();
        true
    }

    /// Shows the lines of the comments written on unchanged lines of the
    /// file whose patch `what` asked for, where they aren't shown.
    pub(super) fn show_commented(&mut self, what: &FetchReq, cx: &mut Context<Self>) {
        let FetchReq::ChangedFile { path, .. } = what else {
            return;
        };
        let here = |home: &Option<ChangeScope>| home.as_ref() == Some(&self.scope);
        let saved = (self.comments_on(path))
            .filter(|c| !c.lost && here(&c.home))
            .map(|c| c.anchor.clone());
        let draft = (self.drafting.as_ref())
            .filter(|d| d.path == *path && !d.lost && here(&d.home))
            .map(|d| d.anchor.clone());
        for anchor in saved.chain(draft).collect::<Vec<_>>() {
            self.show_anchor(path, &anchor, cx);
        }
    }

    /// Shows the lines of the comment being gone to if they are among the
    /// unchanged ones; false if they aren't.
    pub(super) fn show_going(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((path, Goal::Comment(anchor))) = self.going.clone() else {
            return false;
        };
        self.show_anchor(&path, &anchor, cx)
    }

    /// Asks for the lines of `anchor` in the file at `path` that aren't
    /// shown, with a few around them; false if there are none.
    fn show_anchor(&mut self, path: &str, anchor: &Anchor, cx: &mut Context<Self>) -> bool {
        self.show_lines_of(path, anchor.first, anchor.last, cx)
    }

    /// Unchanged lines of the file at `path` are asked for.
    pub(super) fn showing_lines_of(&self, path: &str) -> bool {
        self.showing_more.iter().any(|a| a.path == path)
    }

    /// [`Self::show_anchor`] for the lines from `first` to `last`, each by
    /// its number in the new version, or without that in the old one.
    pub(super) fn show_lines_of(
        &mut self,
        path: &str,
        first: (Option<u32>, Option<u32>),
        last: (Option<u32>, Option<u32>),
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self.files().iter().position(|f| f.path == path) else {
            return false;
        };
        let Some(Patch::Ready { prepared, .. }) = self.patches.get(path) else {
            return false;
        };
        // The lines an end is among, and its number in the old version.
        let hidden = |(old, new): (Option<u32>, Option<u32>)| {
            (prepared.rows.iter()).find_map(|row| match (row, old, new) {
                (Row::Hidden(h), _, Some(new)) if (h.new..h.new + h.count).contains(&new) => {
                    Some((*h, h.old + (new - h.new)))
                }
                (Row::Hidden(h), Some(old), None) if (h.old..h.old + h.count).contains(&old) => {
                    Some((*h, old))
                }
                _ => None,
            })
        };
        let (first, last) = (hidden(first), hidden(last));
        let Some((gap, _)) = first.or(last) else {
            return false;
        };
        let (start, end) = (gap.old, gap.old + gap.count);
        let from = first.map_or(start, |(_, line)| line.saturating_sub(AROUND).max(start));
        let to = last.map_or(end, |(_, line)| (line + 1 + AROUND).min(end));
        self.ask_lines(index, from..to.max(from + 1), cx);
        true
    }

    /// The row that stands for the unchanged lines `gap` of the file at
    /// `index`.
    pub(super) fn hidden_row(&self, index: usize, gap: Gap, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id(("changes-unchanged", key(index, gap)))
            .w_full()
            .h(style::height::H22)
            .flex()
            .items_center()
            .bg(style::mix(style::panel2(), 0.55, style::bg()))
            .ty(style::ty::CAPTION.code())
            .text_color(style::faint())
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(|d| d.bg(style::mix(style::panel2(), 0.7, style::hover())))
            // Clicks in a row are more lines, not a word selected.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.click_gap(index, gap, gap.usual(), window, cx)
            }))
            .child(self.show_more(index, gap, cx))
            .into_any_element()
    }

    fn click_gap(
        &mut self,
        index: usize,
        gap: Gap,
        which: Which,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        // A comment being written keeps the keys.
        if self.drafting.is_none() {
            window.focus(&self.focus, cx);
        }
        self.show_gap(index, gap, which, cx);
    }

    /// How many unchanged lines `gap` of the file at `index` has, and what
    /// shows them: up from the change after them, down from the one before,
    /// or all.
    pub(super) fn show_more(&self, index: usize, gap: Gap, cx: &mut Context<Self>) -> AnyElement {
        let id = |what: &str| format!("changes-unchanged-{what}-{index}-{}", gap.lines.old);
        let panel = cx.weak_entity();
        let control = |what: &str, which: Which, tip: String, key: Option<&'static str>| {
            let id = id(what);
            let panel = panel.clone();
            div()
                .id(gpui::ElementId::Name(id.clone().into()))
                .debug_selector(|| id.clone())
                .relative()
                .flex_none()
                .h(style::height::H18)
                .flex()
                .items_center()
                .justify_center()
                .rounded(style::radius::R4)
                .cursor_pointer()
                .tooltip_beside(move |_, cx| {
                    // Asked as it opens: the list can't tell what is in view
                    // while it draws its rows.
                    let keyed =
                        |panel: Entity<Self>| panel.read(cx).keys_gap() == Some((index, gap));
                    let key = key.filter(|_| panel.upgrade().is_some_and(keyed));
                    crate::tooltip::keyed(tip.clone(), key, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.click_gap(index, gap, which, window, cx)
                }))
                .children(crate::control::maybe_target(|| id.clone()))
        };
        let arrow = |what: &str, which: Which, glyph: Icon, tip: String| {
            control(what, which, tip, None)
                .w(style::height::H18)
                .hover(|d| d.bg(style::hover()))
                .child(icon(glyph, style::icon::I11).text_color(style::muted()))
        };
        let count = gap.lines.count as usize;
        let more = match gap.long() {
            true => format!("Show {STEP} more lines"),
            false => "Show them".to_owned(),
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .child(
                // As wide as the numbers and signs of the code under it.
                div()
                    .w(style::r(6. + 7. * 7.25))
                    .flex_none()
                    .flex()
                    .justify_center()
                    .when(gap.long() && gap.before, |d| {
                        d.child(arrow(
                            "down",
                            Which::First,
                            Icon::ChevronDown,
                            format!("Show {STEP} lines after the change above"),
                        ))
                    })
                    .when(gap.long() && gap.after, |d| {
                        d.child(arrow(
                            "up",
                            Which::Last,
                            Icon::ChevronUp,
                            format!("Show {STEP} lines before the change below"),
                        ))
                    }),
            )
            .child(
                control("more", gap.usual(), more, Some(MORE_KEY))
                    .hover(|d| d.text_color(style::text()))
                    .child(format!(
                        "⋯ {}",
                        plural(count, "unchanged line", "unchanged lines")
                    )),
            )
            .when(gap.long(), |d| {
                d.child(
                    control(
                        "all",
                        Which::All,
                        format!("Show all {count}"),
                        Some(ALL_KEY),
                    )
                    .ml(style::space::S12)
                    .text_color(style::muted())
                    .hover(|d| d.text_color(style::text()))
                    .child("Show all"),
                )
            })
            .into_any_element()
    }
}

/// Tells a file's rows of unchanged lines apart, and from other files'.
fn key(index: usize, gap: Gap) -> usize {
    (index << 32) | gap.lines.old as usize
}
