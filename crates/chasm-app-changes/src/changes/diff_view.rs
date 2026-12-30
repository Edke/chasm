//! The diff itself: the list of files, their headers and code rows.

use super::conflict::{self, Part, Version};
use super::items::On;
use super::*;
use crate::icons::covers_ink;
use chasm_ui::selectable::{Column, ColumnOf, Key};

impl ChangesView {
    /// The list drawn: the file's lines, or the diff's items.
    pub(super) fn shown_list(&self) -> &ListState {
        if let Some(rendered) = self.rendered() {
            return &rendered.list;
        }
        self.whole().map_or(&self.list, |v| &v.list)
    }

    pub(super) fn apply_paging(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pages = std::mem::take(&mut self.pending_pages);
        let more = style::r(std::mem::take(&mut self.pending_scroll)).to_pixels(window.rem_size());
        if pages == 0 && more == px(0.) {
            return;
        }
        let selection = match self.rendered() {
            Some(rendered) => &rendered.selection,
            None => self.whole().map_or(&self.selection, |v| &v.selection),
        };
        let ours = [selection, &self.said.in_diff, &self.said.in_list];
        if !self.focus.is_focused(window)
            && !(ours.iter()).any(|s| s.focus_handle(cx).is_focused(window))
        {
            return;
        }
        if self.keys_in_list() {
            let page = self.tray_scroll.bounds().size.height * 0.9;
            return self.scroll_list(page * pages as f32 + more, cx);
        }
        let list = self.shown_list().clone();
        let viewport = list.viewport_bounds().size;
        let mut height = viewport.height;
        if self.one_scroll() {
            // The pinned file header covers the top of the list.
            height -= style::height::H30.to_pixels(window.rem_size());
            self.went_to = None;
        }
        let distance = height.max(px(0.)) * 0.9 * pages as f32 + more;
        // A rendered file's blocks are measured as they are drawn.
        if self.rendered().is_some() || (distance >= px(0.) && distance <= viewport.height) {
            return list.scroll_by(distance);
        }
        let path = self.whole().map(|v| v.path.clone());
        self.scroll_measured(&list, path.as_deref(), distance, window, cx);
    }

    /// Scrolls `list` by `distance`: the diff's, or that of the file shown
    /// whole at `path`.
    pub(super) fn scroll_measured(
        &mut self,
        list: &ListState,
        path: Option<&str>,
        distance: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let width = list.viewport_bounds().size.width;
        // After a jump or several keystrokes in one frame, scroll_by can
        // cross unmeasured rows, counting them as zero height. Measure
        // only the missing rows on the way to the new top.
        let mut top = list.logical_scroll_top();
        // bounds_for_item only reports rows at or below the logical top.
        list.scroll_to(ListOffset::default());
        let mut row_height = |ix| {
            use gpui::AvailableSpace::{Definite, MinContent};
            if let Some(bounds) = list.bounds_for_item(ix) {
                return bounds.size.height;
            }
            let mut row = match path {
                Some(path) => self.code_row(None, path, ix, None, cx),
                None => self.item(ix, cx),
            };
            row.layout_as_root(gpui::size(Definite(width), MinContent), window, cx)
                .height
        };
        top.offset_in_item += distance;
        while top.offset_in_item < px(0.) && top.item_ix > 0 {
            top.item_ix -= 1;
            top.offset_in_item += row_height(top.item_ix);
        }
        while distance > px(0.) && top.item_ix < list.item_count() {
            let height = row_height(top.item_ix);
            if top.offset_in_item < height {
                break;
            }
            top.offset_in_item -= height;
            top.item_ix += 1;
        }
        top.offset_in_item = top.offset_in_item.max(px(0.));
        list.scroll_to(top);
    }

    /// Settles side by side and wrapping for the frame, from the width
    /// the diff has in it, or had at the last one while the panel's isn't
    /// told, before anything is drawn by them.
    pub(super) fn settle_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ch = ch_width(window);
        self.ch = ch;
        self.scale = window.scale_factor();
        self.rem = window.rem_size();
        self.cover = style::height::H30.to_pixels(window.rem_size());
        let told = self.told_width.filter(|_| self.rendered().is_none());
        let width = match told {
            Some(width) if self.viewing.is_none() && self.wide() => {
                width - style::r(NAV).to_pixels(window.rem_size())
            }
            Some(width) => width,
            None => match self.shown_list().viewport_bounds().size.width {
                width if width > px(0.) => width,
                _ => self.panel_width(),
            },
        };
        if width != self.width {
            // The list learns its new width as it is drawn: the next
            // frame lays out by it.
            self.width = width;
            window.request_animation_frame();
        }
        let split_on = self.split && self.split_fits(ch);
        if split_on != self.split_on {
            self.split_on = split_on;
            self.relist();
            // A range of one layout can't be one of the other: what is
            // between its ends there differs.
            let columns = split_on.then_some(column_of as ColumnOf);
            (self.selection).update(cx, |s, cx| s.set_columns(columns, cx));
        }
        let wrap_on = self.wrapping(split_on);
        if wrap_on != self.wrap_on {
            self.wrap_on = wrap_on;
            self.scroll_x = px(0.);
            self.list.remeasure();
            if let Some(viewing) = &self.viewing {
                viewing.list.remeasure();
            }
        }
        self.settle_wide();
        self.land(window);
    }

    /// Puts the files' tree beside the diff, or over it, as the panel now
    /// has room.
    pub(super) fn settle_wide(&mut self) {
        let wide = self.wide();
        if wide != self.laid_wide {
            self.laid_wide = wide;
            // The tree's height is another: the file marked stays in sight.
            self.reveal_row(self.current());
        }
    }

    /// The diff: one list of every file shown, the file whose rows are at
    /// the top held above them in the one scroll. Long lines scroll
    /// sideways under a wheel moving more across than down.
    pub(super) fn diff_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let ch = self.ch;
        let wrap_on = self.wrap_on;
        if self.items.is_empty() {
            return div()
                .flex_1()
                .min_h_0()
                .child(self.nothing(cx))
                .into_any_element();
        }
        let widest = (self.shown_files().into_iter())
            .filter_map(|f| match self.patches.get(&self.files()[f].path) {
                Some(Patch::Ready { widest, .. }) => Some(*widest),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let max_x = match wrap_on {
            true => px(0.),
            false => (ch * widest as f32 - px(120.)).max(px(0.)),
        };
        self.scroll_x = self.scroll_x.min(max_x);
        self.says_reading = self.note_reading();
        let sticky = (self.one_scroll())
            .then(|| self.items.get(self.list.logical_scroll_top().item_ix))
            .flatten()
            .filter(|item| item.file() != usize::MAX)
            .map(|item| self.file_header(item.file(), true, cx));
        div()
            .id("changes-diff")
            .debug_selector(|| "changes-diff-area".into())
            .relative()
            .flex_1()
            .min_h_0()
            .bg(style::well())
            .capture_any_mouse_down(cx.listener(|this, _, _, _| this.keys_scroll_list = false))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.open_draft(false, window, cx)),
            )
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.open_draft(false, window, cx)),
            )
            .on_scroll(cx.listener(move |this, event: &ScrollEvent, window, cx| {
                let delta = event
                    .delta
                    .pixel_delta(window.line_height(), this.list.viewport_bounds().size);
                if delta.x.abs() > delta.y.abs() {
                    this.scroll_x = (this.scroll_x - delta.x).clamp(px(0.), max_x);
                    cx.notify();
                }
            }))
            .child(
                selectable::area(&self.selection, cx).size_full().child(
                    selectable::layer(&self.said.in_diff, cx).size_full().child(
                        list(
                            self.list.clone(),
                            cx.processor(|this, ix: usize, _, cx| this.item(ix, cx)),
                        )
                        .size_full()
                        .pb(style::space::S8),
                    ),
                ),
            )
            // Under the sticky header, which has an edge of its own.
            .child(chasm_ui::scroll_edges::scroll_edges(
                "changes-diff-edges",
                &self.list,
            ))
            .children(sticky.map(|header| {
                covers_ink(div().absolute().top_0().left_0().right_0().child(header))
            }))
            .into_any_element()
    }

    /// What there is in place of files: that they are being read, or why
    /// there are none.
    fn nothing(&self, cx: &mut Context<Self>) -> AnyElement {
        let changes = match &self.listing {
            Listing::Loading => return loading("changes-loading", "Reading the changes…"),
            Listing::Failed(why) => return message(why),
            Listing::Ready(changes) => changes,
        };
        if let Some(why) = &changes.unavailable {
            if self.since_departure() {
                let here = crate::hosts::local_name_in_text();
                return message(&format!(
                    "What changed since the files left {here} can't be shown: {why}."
                ));
            }
            let whose = match self.scope {
                ChangeScope::Turn { .. } => "This turn's",
                _ => "These",
            };
            return message(&format!("{whose} changes can't be shown: {why}."));
        }
        if !changes.files.is_empty() {
            return div()
                .flex()
                .flex_wrap()
                .gap_x(style::space::S8)
                .px(style::space::S14)
                .py(style::space::S12)
                .ty(style::ty::LABEL)
                .text_color(style::muted())
                .child("Every changed file here is a test file.")
                .child(
                    div()
                        .id("changes-show-tests-only")
                        .relative()
                        .text_color(style::accent())
                        .cursor_pointer()
                        .hover(|d| d.underline())
                        .on_click(cx.listener(|this, _, _, cx| this.set_tests(false, cx)))
                        .child("Show them")
                        .children(crate::control::maybe_target(|| "changes-show-tests-only")),
                )
                .into_any_element();
        }
        let branch = self.scope == (ChangeScope::Branch {});
        if !branch || self.shown().is_some_and(|s| s.history.base.is_none()) {
            return message("No files changed.");
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(style::space::S4)
            .px(style::space::S20)
            .text_center()
            .child(
                div()
                    .ty(style::ty::UI)
                    .text_color(style::text())
                    .child("Nothing on this branch yet"),
            )
            .child(
                div()
                    .ty(style::ty::LABEL)
                    .text_color(style::muted())
                    .child("Changes show here as soon as an agent or you make one."),
            )
            .into_any_element()
    }

    /// The note that says its file is being read: the first in view, unless
    /// the commits' place says so already.
    pub(super) fn note_reading(&self) -> Option<usize> {
        if self.timeline.unread() {
            return None;
        }
        let top = self.list.logical_scroll_top().item_ix;
        let unread = |item: &Item| match item {
            Item::Note(file) => {
                (self.files().get(*file)).is_some_and(|f| !self.patches.contains_key(&f.path))
            }
            _ => false,
        };
        let below = self.items.iter().skip(top).position(unread)?;
        Some(top + below)
    }

    pub(super) fn item(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(&item) = self.items.get(ix) else {
            return div().into_any_element();
        };
        match item {
            Item::About => return self.about(cx),
            Item::Nothing => return self.nothing(cx),
            Item::Next => return self.next_row(cx),
            _ => {}
        }
        let file = item.file();
        let Some(path) = self.files().get(file).map(|f| f.path.clone()) else {
            return div().into_any_element();
        };
        match item {
            // The file's bar names it.
            Item::Header(_) if self.viewing.is_some() => div().into_any_element(),
            Item::Header(_) => self.file_header(file, false, cx),
            Item::Note(_) => {
                self.want(file, cx);
                if let Some(compare) = self.image_compare(file, cx) {
                    return compare;
                }
                let note = match self.patches.get(&path) {
                    Some(Patch::Note(note)) => note.as_str(),
                    _ => {
                        // As tall as its rows will likely be, so those
                        // arriving move what is under them as little as
                        // can be.
                        let lines = self
                            .files()
                            .get(file)
                            .and_then(|f| Some((f.status, f.lines?)));
                        let rows = lines.map_or(1, |(status, lines)| {
                            review::estimated_rows(status, lines, self.split_on)
                        });
                        let row = style::ty::CAPTION.code().line;
                        return div()
                            .h(gpui::rems(row.0 * rows as f32))
                            .overflow_hidden()
                            .when(self.says_reading == Some(ix), |d| {
                                d.child(chasm_ui::fade::after_loading_delay(
                                    ("changes-file-loading", file),
                                    div()
                                        .px(style::space::S14)
                                        .py(style::space::S10)
                                        .ty(style::ty::LABEL)
                                        .child(crate::chat::ui::shimmer(
                                            "Reading the file's changes…",
                                        )),
                                ))
                            })
                            .into_any_element();
                    }
                };
                div()
                    .px(style::space::S14)
                    .py(style::space::S10)
                    .ty(style::ty::LABEL)
                    .text_color(style::muted())
                    .child(SharedString::from(note.to_owned()))
                    .into_any_element()
            }
            Item::Hunk(_, k) => self.hunk_bar(file, k, cx),
            Item::More(_) => {
                let hidden = match self.patches.get(&path) {
                    Some(Patch::Ready { prepared, .. }) => prepared.hidden,
                    _ => 0,
                };
                div()
                    .pl(style::space::S12)
                    .py(style::space::S4)
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(match hidden {
                        1 => "Later lines not shown".to_owned(),
                        n => format!("{n} more lines not shown"),
                    })
                    .into_any_element()
            }
            Item::Row(_, row) => {
                if matches!(
                    self.patches.get(&path),
                    Some(Patch::Ready { stale: true, .. })
                ) {
                    self.want(file, cx);
                }
                self.code_row(Some(file), &path, row, None, cx)
            }
            Item::About | Item::Nothing | Item::Next => div().into_any_element(),
            Item::Card(_, id) => self.card(id, cx),
            Item::Draft(_) => {
                let column = self.drafting.as_ref().map(|d| d.anchor.column());
                self.draft_card(column.filter(|_| self.split_on), cx)
            }
            Item::Thread(_, key, n) => self.thread_card(key, n, cx),
            Item::Whitespace(_) => div()
                .flex()
                .items_center()
                .gap(style::space::S8)
                .px(style::space::S14)
                .py(style::space::S10)
                .ty(style::ty::LABEL)
                .text_color(style::muted())
                .child("Only whitespace changed.")
                .child(
                    div()
                        .id(("changes-show-whitespace", file))
                        .text_color(style::accent())
                        .cursor_pointer()
                        .hover(|d| d.underline())
                        .on_click(cx.listener(|this, _, _, cx| this.set_whitespace(false, cx)))
                        .child("Show whitespace"),
                )
                .into_any_element(),
            Item::Pair(_, k) => {
                if matches!(
                    self.patches.get(&path),
                    Some(Patch::Ready { stale: true, .. })
                ) {
                    self.want(file, cx);
                }
                let Some(pair) = self.pairs.get(&path).and_then(|p| p.get(k)).copied() else {
                    return div().into_any_element();
                };
                let gap = pair.old == pair.new
                    && (self.patches.get(&path)).is_some_and(|p| match p {
                        Patch::Ready { prepared, .. } => {
                            review::line(prepared, pair.old.unwrap_or(0)).is_none()
                        }
                        Patch::Note(_) => true,
                    });
                if gap {
                    return self.code_row(Some(file), &path, pair.old.unwrap_or(0), None, cx);
                }
                // Stripes 1pt wide, 6pt apart across them, as device pixels.
                let (stripe, apart) = (1.5 * self.scale, 7. * self.scale);
                let mut half = |row: Option<usize>, side: Side| {
                    let half = div().w(relative(0.5)).min_w_0().flex();
                    match row {
                        Some(row) => {
                            half.child(self.code_row(Some(file), &path, row, Some(side), cx))
                        }
                        // An empty slot, hatched.
                        None => half.bg(gpui::pattern_slash(
                            style::alpha(style::text(), 0.03),
                            stripe,
                            apart,
                        )),
                    }
                };
                let old = half(pair.old, Side::Old);
                let new = half(pair.new, Side::New);
                div()
                    .relative()
                    .w_full()
                    .flex()
                    .child(old)
                    .child(new)
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(relative(0.5))
                            .w(px(1.))
                            .bg(style::border()),
                    )
                    .into_any_element()
            }
        }
    }

    /// A file's header: its status, its path clipped from the left, and its
    /// counts; in the one scroll, a click folds it.
    /// The header over the diff of the file at `index`: the one held at
    /// the top if `sticky`, else the one in the list.
    pub(super) fn file_header(
        &self,
        index: usize,
        sticky: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let file = &self.files()[index];
        let (letter, status) = self.status_mark(file);
        let folded = self.folded.contains(&file.path);
        let place = if sticky { "sticky" } else { "item" };
        let group: SharedString = format!("changes-file-{}-{place}-{index}", cx.entity_id()).into();
        let shown = one_line(&file.path).into_owned();
        let dir = shown.len() - basename(&shown).len();
        let path = StyledText::new(SharedString::from(shown))
            .with_highlights([(0..dir, style::faint().into())]);
        div()
            .id(("changes-file", index))
            .w_full()
            .h(style::height::H30)
            .flex()
            .items_center()
            .gap(style::space::S7)
            .pl(style::space::S8)
            .pr(style::space::S12)
            .bg(style::panel2())
            .border_b_1()
            .border_color(style::border())
            .ty(style::ty::CAPTION.code())
            .whitespace_nowrap()
            .group(group.clone())
            .child(Hover::probe(group.clone()))
            .on_mouse_down(MouseButton::Right, self.file_menu_listener(index, cx))
            .when(self.one_scroll(), |d| {
                d.cursor_pointer()
                    .hover(|d| d.bg(style::mix(style::panel2(), 0.7, style::hover())))
                    .on_click(cx.listener(move |this, _, _, cx| this.fold(index, cx)))
                    .child(
                        crate::icons::icon(
                            if folded {
                                crate::icons::Icon::ChevronRight
                            } else {
                                crate::icons::Icon::ChevronDown
                            },
                            style::icon::I11,
                        )
                        .text_color(style::faint()),
                    )
            })
            .child(
                div()
                    .flex_none()
                    .text_color(status)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(letter),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis_start()
                    .text_color(style::text())
                    .child(path),
            )
            .children(self.discard_file_button(place, index, &group, cx))
            .children(self.open_whole_button(place, index, &group, cx))
            .child(self.copy_path_button(index, &group, cx))
            .children(self.waiting_on(&file.path))
            .children(
                (file.lines)
                    .filter(|_| !(self.ignore_whitespace && file.whitespace_only))
                    .map(|lines| counts(lines, style::ty::CAPTION.code())),
            )
            .into_any_element()
    }

    /// Row `row` of the patch of the file at `file`, or of the file shown
    /// whole: its number and sign held at the left, its code scrolled
    /// sideways with the others. In a diff, a click on it opens a comment,
    /// and a drag from its number picks a range of rows for one. In a
    /// whole file, the line it was opened at is marked, and a line the
    /// branch touched has a bar that opens the diff there.
    pub(super) fn code_row(
        &mut self,
        file: Option<usize>,
        path: &str,
        row: usize,
        column: Option<Side>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(file) = file
            && let Some(hidden) = self.hidden_at(path, row)
        {
            return self.hidden_row(file, hidden, cx);
        }
        let view = cx.entity_id();
        // Unique across files and the two columns of side by side.
        let column_bit = match column {
            None => 0,
            Some(Side::Old) => 1,
            Some(Side::New) => 2,
        };
        let key = (file.unwrap_or(0) << 40) | (row << 2) | column_bit;
        let scroll_x = self.scroll_x;
        let wrap = self.wrap_on;
        let ch = self.ch;
        // Side by side has the markers and a version in the same column.
        let labels = (file.filter(|_| column.is_none())).and_then(|_| self.conflict_labels(path));
        let marks = match file {
            Some(_) => self.marks.get(path).cloned().unwrap_or_default(),
            None => Vec::new(),
        };
        let pick = (self.pick.as_ref())
            .filter(|p| p.path == path && file.is_some())
            .map(|p| (p.from.min(p.to), p.from.max(p.to), p.column));
        let opened_at = self
            .viewing
            .as_ref()
            .and_then(|v| v.line)
            .filter(|_| file.is_none());
        let selection = match file {
            Some(_) => self.selection.clone(),
            None => (self.viewing.as_ref()).map_or(self.selection.clone(), |v| v.selection.clone()),
        };
        let select = Some(Select {
            state: selection,
            key: (key, 0),
            color: chasm_ui::theme::Palette::current().selection,
            registry: None,
        });
        if file.is_some() {
            self.touch_patch(path);
        }
        // The whole file's marks are borrowed beside its patch, not cloned.
        let (patch, touched) = match file {
            Some(_) => (self.patches.get_mut(path), None),
            None => match self.viewing.as_mut() {
                Some(v) => (v.patch.as_mut(), Some(&v.marks)),
                None => (None, None),
            },
        };
        let Some(Patch::Ready { prepared, .. }) = patch else {
            return div().into_any_element();
        };
        let code = prepared.segment(row, Some(&self.syntax), view, cx);
        let words = prepared.words(row).unwrap_or_default();
        let prepared = &**prepared;
        let line = review::line(prepared, row);
        let covered = |on: On| {
            (marks.iter()).any(|(placed, side, what)| {
                *what == on && review::covers(prepared, *placed, *side, row, column)
            })
        };
        let picked = match pick {
            Some((a, b, side)) => {
                (a..=b).contains(&row)
                    && (side.is_none() || column.is_none() || side == column)
                    && line.is_some()
            }
            None if file.is_none() => line.is_some_and(|l| l.new.is_some() && l.new == opened_at),
            None => covered(On::Draft),
        };
        let marked = match (covered(On::Comment), covered(On::Thread)) {
            (true, _) => Some(style::accent()),
            (false, true) => Some(style::muted()),
            (false, false) => None,
        };
        let part = labels.as_ref().and_then(|_| conflict::part(prepared, row));
        let sign = match (part, line) {
            (None, Some(line)) => line.sign,
            // Of what is in conflict, neither version is new.
            _ => diff::Sign::Same,
        };
        let (bg, bar, tint) = diff::tint(sign);
        let keep = !code.is_empty();
        let code = InlineText::new(code).marked(words, diff::mark(sign).into());
        let code = if keep { code.keep_shape() } else { code };
        let version = |version| {
            let color = match version {
                Version::Head => style::merged(),
                Version::Before => style::muted(),
                Version::Commit => style::accent(),
            };
            (style::alpha(color, 0.1), color)
        };
        let (bg, bar) = match (part, labels) {
            (Some(Part::Label(of)), Some(labels)) => {
                let (bg, bar) = version(of);
                let (name, more) = labels.of(of);
                return conflict_label(name, more)
                    .bg(bg)
                    .border_color(bar)
                    .into_any_element();
            }
            (Some(Part::End), _) => {
                return div()
                    .w_full()
                    .h(px(1.))
                    .bg(style::border())
                    .into_any_element();
            }
            (Some(Part::Line(of)), _) => version(of),
            _ => (bg, bar),
        };
        // What the branch did at a line of the whole file.
        let mark =
            (line.and_then(|l| l.new)).and_then(|new| Some((new, touched?.get(&new).copied()?)));
        let bar = match mark {
            Some((_, Mark::Added)) => style::diff_added(),
            Some((_, Mark::Changed)) => style::wait(),
            _ => bar,
        };
        let number = line.and_then(|l| match column {
            Some(Side::Old) => l.old,
            Some(Side::New) => l.new,
            None if l.sign == diff::Sign::Removed => l.old,
            None => l.new,
        });
        let number = match (line, number) {
            (None, _) => "⋯".to_owned(),
            (_, Some(n)) => n.to_string(),
            (_, None) => String::new(),
        };
        let path = path.to_owned();
        // A viewed file's lines take no comments.
        let commentable = line.is_some() && file.is_some();
        let target = crate::control::when_enabled(|| {
            let old = column == Some(Side::Old) || sign == diff::Sign::Removed;
            let side = if old { "old:" } else { "" };
            let name = format!("diff-line-{}:{side}{number}", basename(&path));
            crate::control::maybe_target(|| name)
        })
        .flatten();
        let gutter = div()
            .id(("changes-gutter", key))
            .group("changes-gutter")
            .flex_none()
            .flex()
            .pl(style::space::S4)
            .text_color(if picked { style::text() } else { tint })
            .child(
                div()
                    .relative()
                    .w(style::r(5. * 7.25))
                    .pr(style::r(7.25))
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .when(commentable, |d| {
                                d.group_hover("changes-gutter", |s| {
                                    s.text_color(gpui::transparent_black())
                                })
                            })
                            .child(number),
                    )
                    .when(commentable, |d| {
                        d.child(
                            div()
                                .absolute()
                                .right(style::r(7.25))
                                .top_0()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(gpui::transparent_black())
                                .group_hover("changes-gutter", |s| s.text_color(style::accent()))
                                .child("+"),
                        )
                    }),
            )
            .child(div().w(style::r(2. * 7.25)).child(sign_glyph(sign)))
            .when_some(mark, |d, (line, _)| {
                d.cursor_pointer().on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        this.press_apart(event, window, cx);
                        if let Some(viewing) = &mut this.viewing {
                            viewing.line = Some(line);
                        }
                        this.show_tab(Tab::Diff, cx);
                    }),
                )
            })
            .when_some(file.filter(|_| commentable), |d, file| {
                d.cursor_pointer().on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |this, e: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.press(file, row, column, e.modifiers.shift, window, cx);
                    }),
                )
            });
        let accent = style::accent();
        div()
            .id(("changes-line", key))
            .w_full()
            .flex()
            .border_l_2()
            .border_color(if picked { accent } else { bar })
            .bg(if picked {
                style::alpha(accent, 0.2)
            } else {
                bg
            })
            .when(matches!(mark, Some((_, Mark::RemovedAbove))), |d| {
                // A notch at the line's top: lines were removed above it.
                d.child(
                    div()
                        .absolute()
                        .left(px(-2.))
                        .top(px(-1.))
                        .w(style::r(7.))
                        .h(px(2.))
                        .bg(style::diff_removed()),
                )
                .relative()
            })
            .when_some(marked.filter(|_| !picked), |d, color| {
                // An inset bar inside the sign's: the comment's lines.
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(2.))
                        .bg(color),
                )
                .relative()
            })
            .ty(style::ty::CAPTION.code())
            .text_color(style::text2())
            .whitespace_nowrap()
            .on_mouse_move(
                cx.listener(move |this, e: &gpui::MouseMoveEvent, window, cx| {
                    if this.pick.is_none() {
                        return;
                    }
                    if e.pressed_button == Some(gpui::MouseButton::Left) {
                        this.drag_to(&path, row, column, cx);
                    } else {
                        this.open_draft(false, window, cx);
                    }
                }),
            )
            .when_some(file.filter(|_| commentable), |d, file| {
                d.on_click(cx.listener(move |this, e: &gpui::ClickEvent, window, cx| {
                    this.click_line(file, row, column, e.click_count(), window, cx);
                }))
            })
            .child(gutter)
            .when_some(target, |d, target| d.relative().child(target))
            .child(match wrap {
                // Continuation lines hang 4ch in, under the code.
                true => div()
                    .flex_1()
                    .min_w_0()
                    .pr(style::space::S12)
                    .whitespace_normal()
                    .child(code.hanging(ch * 4.).selectable(select)),
                false => div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .pr(style::space::S12)
                    .child(div().ml(-scroll_x).child(code.selectable(select))),
            })
            .into_any_element()
    }
}

/// The line and the column of a code row's paragraph, from the key
/// [`ChangesView::code_row`] gives it.
fn column_of((key, _): Key) -> (usize, Option<Column>) {
    let column = match key & 3 {
        1 => Some(Column::Left),
        2 => Some(Column::Right),
        _ => None,
    };
    (key >> 2, column)
}

/// The line over a version of the lines in conflict.
fn conflict_label(name: String, more: String) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(style::space::S8)
        .border_l_2()
        .pl(style::space::S10)
        .pr(style::space::S12)
        .py(style::space::S2)
        .ty(style::ty::CAPTION)
        .text_color(style::text2())
        .whitespace_nowrap()
        .child(
            div()
                .flex_none()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(style::strong())
                .child(name),
        )
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .child(more),
        )
}
