//! The window that opens a file of the worktree in view by name.
//!
//! It lists what [`crate::files`] does for `@`, git's tracked and not
//! ignored files or every file not hidden, without the directories. With
//! nothing typed come the files opened lately, then those changed since the
//! last commit. Typing finds files by name and path ([`crate::file_search`]),
//! and `name:200` opens one at that line.
//!
//! A long list is searched off the main thread. Until the answer is in,
//! what was found before stays, and ↵ waits for the answer.

use std::path::PathBuf;

use chasm_editor::{Editor, EditorEvent};
use chasm_ui::in_view::in_view;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    MouseButton, MouseDownEvent, SharedString, Subscription, Task, Window, div, prelude::*, px,
};

use crate::chooser::{self, Confirm, ConfirmOther, Dismiss, Next, Previous, key_hint};
use crate::file_search::{self, Query};
use crate::files::{Changed, FileIndex, Paths};
use crate::hosts::HostId;
use crate::icons::{Icon, icon};
use crate::prefix::Cmd;
use crate::style;
use crate::style::Typed as _;

/// A chooser with a key of its own, `open-in-editor`'s.
const KEY_CONTEXT: &str = "Chooser FilePicker";

/// Where [`EditFile`] is bound.
pub const EDIT_CONTEXTS: [&str; 2] = ["FilePicker", "FilePicker > Editor"];

/// The most changed files listed before anything is typed.
const CHANGED: usize = 50;

/// The longest list searched on the main thread.
const SEARCH_INLINE: usize = 5_000;

/// The panel's width when the window has room, in rems.
const WIDTH: f32 = 760.;

/// Below this panel width the footer names fewer keys, in rems.
const NARROW_BELOW: f32 = 520.;

/// How tall a row is.
const ROW: f32 = 34.;

/// Opens the chosen file in the editor, asked for by this key.
#[derive(Clone, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = file_picker, no_json)]
pub struct EditFile(pub String);

/// What ended the picker, with the key that did, if one did: it is still
/// down when the picker goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilePickerEvent {
    Chose {
        /// Relative to the picker's root.
        path: String,
        line: Option<u32>,
        /// In the editor rather than the viewer.
        edit: bool,
        key: Option<String>,
    },
    Dismissed(Option<&'static str>),
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    path: String,
    /// The characters of `path` that matched, by index.
    hits: Vec<usize>,
    /// Heads the rows from this one on.
    heading: Option<&'static str>,
}

impl Row {
    fn plain(path: &str) -> Self {
        Self {
            path: path.to_owned(),
            hits: Vec::new(),
            heading: None,
        }
    }
}

pub struct FilePicker {
    /// The machine `root` is on.
    host: HostId,
    root: PathBuf,
    /// The files opened lately, the latest first.
    recent: Vec<String>,
    /// The file the viewer shows.
    current: Option<String>,
    /// The files' names, once read.
    names: Option<Paths>,
    /// The same with what git says changed, which can take longer.
    changes: Option<Paths>,
    query: Entity<Editor>,
    /// The query as typed now.
    typed: Query,
    rows: Vec<Row>,
    /// `rows` answer the query as typed now, not an earlier one.
    answered: bool,
    /// Why the last answer had no rows. It stays until the next answer, so
    /// the window keeps its height while a search runs.
    status: Option<&'static str>,
    /// The search whose answer shows next.
    searching: Option<Task<()>>,
    /// A choice made before the answer came: whether in the editor, and its
    /// key.
    pending: Option<(bool, Option<String>)>,
    selected: usize,
    scroll: chasm_ui::reveal::Reveal,
    focus: FocusHandle,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<FilePickerEvent> for FilePicker {}

impl Focusable for FilePicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl FilePicker {
    pub fn new(
        host: HostId,
        root: PathBuf,
        recent: Vec<String>,
        current: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| chasm_ui::theme::editor("", |_| chooser::query_style(), cx));
        let edits = cx.subscribe(&query, |this, _, event, cx| {
            if matches!(event, EditorEvent::Edited) {
                this.query_changed(cx);
            }
        });
        window.focus(&query.read(cx).focus_handle(cx), cx);
        let index = FileIndex::global(cx);
        let read = cx.observe(&index, |this, _, cx| this.files_changed(cx));
        let mut this = Self {
            host,
            root,
            recent,
            current,
            names: None,
            changes: None,
            query,
            typed: Query::default(),
            rows: Vec::new(),
            answered: false,
            status: None,
            searching: None,
            pending: None,
            selected: 0,
            scroll: chasm_ui::reveal::Reveal::new(),
            focus: cx.focus_handle(),
            _subscriptions: [edits, read],
        };
        this.files_changed(cx);
        this
    }

    /// Takes the files as last read: their names as soon as they are in,
    /// then what changed. The highlighted file stays so.
    fn files_changed(&mut self, cx: &mut Context<Self>) {
        let (names, changes) =
            FileIndex::global(cx).update(cx, |index, cx| index.on(&self.host, &self.root, cx));
        self.names = names.or(self.names.take());
        self.changes = changes.or(self.changes.take());
        let kept = (self.answered)
            .then(|| self.rows.get(self.selected).map(|r| r.path.clone()))
            .flatten();
        self.search(kept, cx);
    }

    fn query_changed(&mut self, cx: &mut Context<Self>) {
        let typed = Query::parse(self.query.read(cx).text());
        self.pending = None;
        // Only the line changed: the files found and the one chosen stay.
        let same = typed.words == self.typed.words;
        self.typed = typed;
        if !same {
            self.search(None, cx);
        }
        cx.notify();
    }

    /// Finds what is typed, then highlights `keep` if it is found, else the
    /// best match.
    fn search(&mut self, keep: Option<String>, cx: &mut Context<Self>) {
        self.searching = None;
        if self.typed.words.is_empty() {
            let rows = self.untyped();
            return self.show(rows, keep, cx);
        }
        self.answered = false;
        let Some(names) = self.names.clone() else {
            return cx.notify();
        };
        let (words, recent) = (self.typed.words.clone(), self.recent.clone());
        let find = move || -> Vec<Row> {
            (file_search::search(&names, &words, &recent).into_iter())
                .map(|found| Row {
                    path: found.path,
                    hits: found.hits,
                    heading: None,
                })
                .collect()
        };
        if self
            .names
            .as_ref()
            .is_some_and(|n| n.iter().len() <= SEARCH_INLINE)
        {
            return self.show(find(), keep, cx);
        }
        let found = cx.background_spawn(async move { find() });
        self.searching = Some(cx.spawn(async move |this, cx| {
            let rows = found.await;
            this.update(cx, |this, cx| this.show(rows, keep, cx)).ok();
        }));
    }

    /// The files opened lately, then those changed.
    fn untyped(&self) -> Vec<Row> {
        let listed = |path: &str| self.names.as_ref().is_none_or(|n| n.contains(path));
        let recent = self.recent.iter().filter(|p| listed(p));
        let mut rows: Vec<Row> = recent.map(|p| Row::plain(p)).collect();
        if let Some(first) = rows.first_mut() {
            first.heading = Some("Recently opened");
        }
        let changed = (self.changes.iter())
            .flat_map(|c| &c.changed)
            .filter(|c| !self.recent.contains(&c.path))
            .take(CHANGED);
        let at = rows.len();
        rows.extend(changed.map(|c| Row::plain(&c.path)));
        if let Some(first) = rows.get_mut(at) {
            first.heading = Some("Changed in this worktree");
        }
        rows
    }

    fn show(&mut self, rows: Vec<Row>, keep: Option<String>, cx: &mut Context<Self>) {
        self.rows = rows;
        self.answered = true;
        let names = self.names.as_ref().filter(|_| self.rows.is_empty());
        self.status = names.map(|names| match self.typed.words.is_empty() {
            false => "No file matches.",
            true if names.iter().len() == 0 => "This folder has no files.",
            true => "Type a file's name, or part of its path.",
        });
        let kept = keep.and_then(|path| self.rows.iter().position(|r| r.path == path));
        // With nothing typed, ↵ goes back to the file before the one shown.
        let first = || match (self.typed.words.is_empty(), &self.current, &self.rows[..]) {
            (true, Some(current), [first, _, ..]) if first.path == *current => 1,
            _ => 0,
        };
        self.selected = kept.unwrap_or_else(first);
        // Under a heading, which goes with the first row, from the top.
        self.scroll.scroll_to_item(kept.unwrap_or_default());
        if let Some((edit, key)) = self.pending.take() {
            self.choose(self.selected, edit, key, cx);
        }
        cx.notify();
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let n = self.rows.len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + by).rem_euclid(n as isize) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    /// Chooses the highlighted file, or once the query's answer comes, its
    /// best match: never one an earlier query found.
    fn confirm(&mut self, edit: bool, key: &str, cx: &mut Context<Self>) {
        let key = Some(key.to_owned());
        match self.answered {
            true => self.choose(self.selected, edit, key, cx),
            false => self.pending = Some((edit, key)),
        }
    }

    fn choose(&mut self, at: usize, edit: bool, key: Option<String>, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get(at) {
            cx.emit(FilePickerEvent::Chose {
                path: row.path.clone(),
                line: self.typed.line,
                edit,
                key,
            });
        }
    }

    fn change(&self, path: &str) -> Option<&Changed> {
        self.changes.as_ref()?.change(path)
    }

    /// A row, under its heading if it has one: one item of the list, so it
    /// scrolls into view whole. Its line is built only while in view.
    fn row(&self, at: usize, row: &Row, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let line = in_view(style::r(ROW), move |_, cx| {
            div().children(this.update(cx, |this, cx| {
                let row = this.rows.get(at)?;
                Some(this.line(at, row, cx))
            }))
        });
        let Some(heading) = row.heading else {
            return line.into_any_element();
        };
        div()
            .flex_none()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .px(style::r(10.))
                    .pt(style::r(if at == 0 { 4. } else { 8. }))
                    .pb(style::r(4.))
                    .ty(style::ty::CAPTION)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(style::muted())
                    .child(heading),
            )
            .child(line)
            .into_any_element()
    }

    fn line(&self, at: usize, row: &Row, cx: &Context<Self>) -> impl IntoElement + use<> {
        #[cfg(test)]
        tests::BUILT_ROWS.with(|n| n.set(n.get() + 1));
        let selected = at == self.selected;
        let base = style::ty::CODE;
        let start = row.path.rfind('/').map_or(0, |i| i + 1);
        let (dir, name) = row.path.split_at(start);
        let split = dir.chars().count();
        let name_hits: Vec<usize> = (row.hits.iter())
            .filter_map(|i| i.checked_sub(split))
            .collect();
        let dir_hits: Vec<usize> = row.hits.iter().copied().filter(|i| *i < split).collect();
        let marked = crate::chat::composer::marked;
        let change = self.change(&row.path).map(|c| match c.added {
            true => ("A", style::run()),
            false => ("M", style::wait()),
        });
        let path = row.path.clone();
        div()
            .id(("file-row", at))
            .flex_none()
            .h(style::r(ROW))
            .px(style::r(10.))
            .flex()
            .items_center()
            .gap(style::r(10.))
            .rounded(style::radius::R7)
            .cursor_pointer()
            .when(selected, |d| d.bg(style::sel()))
            // The pointer moves the highlight, so only one row is lit.
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.selected != at {
                    this.selected = at;
                    cx.notify();
                }
            }))
            // The file as drawn, whatever answer has come since.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    cx.emit(FilePickerEvent::Chose {
                        path: path.clone(),
                        line: this.typed.line,
                        edit: e.modifiers.secondary(cx),
                        key: None,
                    });
                }),
            )
            .when(selected && self.answered, |d| {
                d.children(crate::dev_control::maybe_target(|| "file-picker-selected"))
            })
            .child(
                icon(Icon::File, style::icon::I13)
                    .flex_none()
                    .text_color(style::faint()),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .ty(base)
                    .text_color(style::text())
                    .child(marked(name, &name_hits, &[])),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis_start()
                    .text_color(style::faint())
                    .child(marked(dir.trim_end_matches('/'), &dir_hits, &[]))
                    .beside(style::ty::CAPTION.mono(), base),
            )
            .when(self.current.as_ref() == Some(&row.path), |d| {
                d.child(chooser::tag("current"))
            })
            .children(change.map(|(letter, color)| {
                div()
                    .flex_none()
                    .w(style::r(10.))
                    .text_center()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .child(letter)
                    .beside(style::ty::CAPTION.mono(), base)
            }))
    }
}

impl Render for FilePicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scroll.retry(window);
        let typed = !self.typed.words.is_empty();
        let rows: Vec<_> = (self.rows.iter().enumerate())
            .map(|(at, row)| self.row(at, row, cx))
            .collect();
        let status = self.status;
        // Until the first answer from the files, not only until they are in.
        let reading =
            self.names.is_none() || (!self.answered && self.rows.is_empty() && status.is_none());
        let panel_w = style::r(WIDTH)
            .to_pixels(window.rem_size())
            .min(window.viewport_size().width - px(48.));
        let narrow = panel_w < style::r(NARROW_BELOW).to_pixels(window.rem_size());
        let enter: SharedString = match self.typed.line {
            Some(line) => format!("open at line {line}").into(),
            None => "open".into(),
        };
        let edit_key: SharedString = crate::keymap::direct_shortcut(Cmd::OpenInEditor, cx)
            .unwrap_or_else(|| chasm_editor::by_platform!("⌘↵", "Ctrl+↵").to_owned())
            .into();
        let max_h = chooser::list_max_h(window);
        self.query.update(cx, |e, _| {
            e.sync_placeholder(match narrow {
                true => "Open file…",
                false => "Open file…  name, path or name:line",
            })
        });
        crate::sheet::modal_shell(
            crate::sheet::ModalShell {
                backdrop_id: "file-picker-backdrop".into(),
                panel_id: "file-picker".into(),
                key_context: KEY_CONTEXT,
                focus: &self.focus,
                width: style::r(WIDTH),
                align: crate::sheet::ModalAlign::Top(0.13),
                clip: true,
                stop_panel_click: true,
                in_place: false,
            },
            window,
            |panel| {
                panel
                    .child(crate::sheet::picker_header(
                        Icon::File,
                        self.query.clone().into_any_element(),
                        None,
                    ))
                    .child(
                        div()
                            .id("file-picker-list")
                            .track_scroll(&self.scroll)
                            .max_h(max_h)
                            .overflow_y_scroll()
                            .p(style::r(6.))
                            .flex()
                            .flex_col()
                            .gap(style::r(2.))
                            .border_t_1()
                            .border_color(style::border())
                            .children(status.map(|text| {
                                div()
                                    .debug_selector(|| "file-picker-status".to_owned())
                                    .px(style::r(14.))
                                    .py(style::r(18.))
                                    .ty(style::ty::LABEL)
                                    .text_color(style::faint())
                                    .child(text)
                            }))
                            .children(rows)
                            .when(reading && (typed || self.rows.is_empty()), |d| {
                                d.child(chasm_ui::fade::after_loading_delay(
                                    "file-picker-reading",
                                    div()
                                        .px(style::r(14.))
                                        .py(style::r(18.))
                                        .ty(style::ty::LABEL)
                                        .child(crate::chat::ui::shimmer("Reading the files…")),
                                ))
                            })
                            .child(chasm_ui::scroll_edges::scroll_edges(
                                "file-picker-edges",
                                &self.scroll,
                            )),
                    )
                    .child(
                        crate::sheet::picker_footer()
                            .when(!narrow, |d| d.child(key_hint(&["↑", "↓"], "choose")))
                            .child(key_hint(&["↵"], enter))
                            .child(key_hint(&[edit_key], "open in editor"))
                            .child(div().flex_1())
                            .child(key_hint(&["esc"], "close")),
                    )
                    .into_any_element()
            },
        )
        .on_action(cx.listener(|this, _: &Next, _, cx| this.step(1, cx)))
        .on_action(cx.listener(|this, _: &Previous, _, cx| this.step(-1, cx)))
        .on_action(cx.listener(|this, _: &Confirm, _, cx| this.confirm(false, "enter", cx)))
        .on_action(cx.listener(|this, _: &ConfirmOther, _, cx| this.confirm(true, "enter", cx)))
        .on_action(cx.listener(|this, EditFile(key), _, cx| this.confirm(true, key, cx)))
        .on_action(
            cx.listener(|_, _: &Dismiss, _, cx| {
                cx.emit(FilePickerEvent::Dismissed(Some("escape")))
            }),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.emit(FilePickerEvent::Dismissed(None))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static BUILT_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[gpui::test]
    fn a_long_file_list_builds_only_visible_rows(cx: &mut gpui::TestAppContext) {
        let recent: Vec<String> = (0..60)
            .map(|i| format!("src/module_{i:02}/file.rs"))
            .collect();
        BUILT_ROWS.with(|n| n.set(0));
        let (_, cx) = cx.add_window_view(|window, cx| {
            FilePicker::new(
                HostId::Local,
                PathBuf::from("/tmp/none"),
                recent,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked_with_frame();
        let built = BUILT_ROWS.with(std::cell::Cell::get);
        assert!(
            built > 0 && built < 35,
            "expected only visible rows to be built out of 60, got {built}"
        );
    }
}
