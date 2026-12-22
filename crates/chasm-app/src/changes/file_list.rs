//! The file list beside the diff: the tree of changed files and a row of it.

use super::*;
use crate::style::Pressable;

impl ChangesView {
    pub(super) fn file_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let changes = match &self.listing {
            Listing::Loading => return loading("changes-loading", "Reading the changes…"),
            Listing::Failed(why) => return message(why),
            Listing::Ready(changes) => changes,
        };
        if let Some(why) = &changes.unavailable {
            return message(&format!("This turn's changes can't be shown: {why}."));
        }
        if changes.files.is_empty() {
            return message("No changes.");
        }
        if !self.tree_open {
            return div().into_any_element();
        }
        let count = self.tree_shown.len();
        let share = self.tree_share(cx);
        let content = tree_split::content_height(count, self.hide_tests);
        div()
            .debug_selector(|| "changes-tree".into())
            .flex()
            .flex_col()
            .map(|d| match share {
                None => d.max_h(relative(0.32)),
                // Never taller than its rows, nor kept taller by its
                // least; the line keeps the share between the two.
                Some(share) => d
                    .flex_none()
                    .h(relative(share))
                    .max_h(style::r(content + 1.))
                    .min_h(style::r(content.min(tree_split::least_height()))),
            })
            .py(style::space::S4)
            .border_b_1()
            .border_color(style::border())
            .child(
                uniform_list(
                    "changes-files",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range.map(|i| this.tree_row(i, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.tree_scroll)
                .map(|list| match share {
                    None => list.h(style::r(tree_split::ROW * count.min(12) as f32)),
                    Some(_) => list.flex_1().min_h_0(),
                }),
            )
            .child(chasm_ui::scroll_edges::scroll_edges(
                "changes-file-list-edges",
                &self.tree_scroll,
            ))
            .when(self.hide_tests, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(style::space::S6)
                        .h(style::height::H24)
                        .px(style::space::S12)
                        .ty(style::ty::CAPTION)
                        .text_color(style::faint())
                        .child(format!(
                            "{} hidden",
                            plural(self.tests(), "test file", "test files")
                        ))
                        .child(
                            div()
                                .id("changes-show-tests")
                                .text_color(style::accent())
                                .cursor_pointer()
                                .hover(|d| d.underline())
                                .on_click(cx.listener(|this, _, _, cx| this.set_tests(false, cx)))
                                .child("Show"),
                        ),
                )
            })
            .into_any_element()
    }

    pub(super) fn tree_row(&self, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let indent = |depth: usize| px(12. + 14. * depth as f32);
        let base = div()
            .id(("changes-row", i))
            .w_full()
            .h(style::r(tree_split::ROW))
            .flex()
            .items_center()
            .gap(style::space::S6)
            .pr(style::space::S12)
            .ty(style::ty::LABEL)
            .whitespace_nowrap();
        let Some(&at) = self.tree_shown.get(i) else {
            return base.into_any_element();
        };
        let Some(row) = self.rows.get(at) else {
            return base.into_any_element();
        };
        match row {
            TreeRow::Dir { name, path, depth } => {
                let collapsed = self.collapsed.contains(path);
                let path = path.clone();
                base.debug_selector(|| format!("changes-dir-{path}"))
                    .pl(indent(*depth))
                    .cursor_pointer()
                    .hover(|d| d.bg(style::hover()))
                    .child(
                        crate::icons::icon(
                            if collapsed {
                                crate::icons::Icon::ChevronRight
                            } else {
                                crate::icons::Icon::ChevronDown
                            },
                            style::icon::I11,
                        )
                        .flex_none()
                        .text_color(style::faint()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(style::muted())
                            .child(format!("{name}/")),
                    )
                    .when(collapsed, |d| {
                        // What it hides, so nothing is out of sight unsaid.
                        let files = self.files();
                        let under: Vec<usize> = tree::files_under(&self.rows, at).collect();
                        let lines = (under.iter())
                            .filter_map(|&f| files.get(f)?.lines)
                            .reduce(|(a, d), (a2, d2)| (a + a2, d + d2));
                        d.child(
                            div()
                                .ty(style::ty::CAPTION)
                                .text_color(style::faint())
                                .child(plural(under.len(), "file", "files")),
                        )
                        .children(lines.map(counts))
                    })
                    .children(crate::dev_control::maybe_target(|| {
                        format!("tree-dir-{path}")
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_dir(&path, cx)))
                    .into_any_element()
            }
            TreeRow::File { index, depth } => {
                let index = *index;
                let Some(file) = self.files().get(index) else {
                    return base.into_any_element();
                };
                let on = self.viewing.is_none() && self.current() == Some(index);
                let commented = self.comments_on(&file.path).count();
                let whitespace_only = self.ignore_whitespace && file.whitespace_only;
                let color = status_color(file.status);
                let letter = file.status.to_string();
                let name = match &file.old_path {
                    Some(old) => format!("{} ← {}", basename(&file.path), old),
                    None => basename(&file.path).to_owned(),
                };
                let group: SharedString = format!("changes-row-{}-{i}", cx.entity_id()).into();
                base.pl(indent(*depth))
                    .group(group.clone())
                    .child(Hover::probe(group.clone()))
                    .on_mouse_down(MouseButton::Right, self.file_menu_listener(index, cx))
                    .cursor_pointer()
                    .when(on, |d| d.bg(style::sel()))
                    .when(!on, |d| d.tinted_with(style::hover(), style::sel()))
                    .child(
                        div()
                            .w(style::r(10.))
                            .ty(style::ty::CAPTION)
                            .text_color(color)
                            .child(letter),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(match (whitespace_only, on) {
                                (true, _) => style::faint(),
                                (false, true) => style::strong(),
                                (false, false) => style::text(),
                            })
                            .child(name),
                    )
                    .child(self.copy_path_button(index, &group, cx))
                    .when(commented > 0, |d| {
                        d.child(
                            div()
                                .ty(style::ty::CAPTION)
                                .text_color(style::accent())
                                .child(format!("● {commented}")),
                        )
                    })
                    .when(whitespace_only, |d| {
                        d.child(
                            div()
                                .ty(style::ty::CAPTION)
                                .text_color(style::faint())
                                .child("whitespace only"),
                        )
                    })
                    .when(!whitespace_only, |d| d.children(file.lines.map(counts)))
                    .children(crate::dev_control::maybe_target(|| {
                        format!("diff-file-{index}")
                    }))
                    .children(
                        crate::dev_control::when_enabled(|| {
                            (on && matches!(
                                self.patches.get(&file.path),
                                Some(Patch::Ready { stale: false, .. })
                            ))
                            .then(|| {
                                crate::dev_control::maybe_target(|| {
                                    format!("diff-selected-{index}")
                                })
                            })
                            .flatten()
                        })
                        .flatten(),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.select(index, cx)))
                    .into_any_element()
            }
        }
    }
}

/// Copying a changed file's path, and its menu.
impl ChangesView {
    /// The file at `index` of the listing, with its diff once read.
    pub(super) fn file_target(&self, index: usize) -> Option<FileTarget> {
        let root = &self.worktree.as_ref()?.path;
        let path = &self.files().get(index)?.path;
        let diff = match self.patches.get(path) {
            Some(Patch::Ready { prepared, .. }) => Some(prepared.unified(path)),
            _ => None,
        };
        Some(FileTarget::at(root, root, path, diff))
    }

    /// The button on the row of the file at `index` that copies its path,
    /// shown while the pointer is on the row's `group`.
    pub(super) fn copy_path_button(
        &self,
        index: usize,
        group: &SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let path = self.files().get(index).map(|f| f.path.clone());
        let copied = path.is_some() && self.copied.as_ref().map(|(p, _)| p) == path.as_ref();
        copy_path_button(&format!("{group}-copy-path"), group, copied).on_click(cx.listener(
            move |this, _, _, cx| {
                // Not a click on the row, which shows or folds the file.
                cx.stop_propagation();
                this.copy_path(index, cx);
            },
        ))
    }

    /// Puts the path of the file at `index` on the clipboard, and has its
    /// buttons say so for a moment.
    pub(super) fn copy_path(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(file) = self.file_target(index) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(file.path.clone()));
        let path = file.path;
        let wait = cx.spawn({
            let path = path.clone();
            async move |this, cx| {
                cx.background_executor().timer(COPIED_SHOWN).await;
                this.update(cx, |this, cx| {
                    if this.copied.as_ref().is_some_and(|(p, _)| *p == path) {
                        this.copied = None;
                        cx.notify();
                    }
                })
                .ok();
            }
        });
        self.copied = Some((path, wait));
        cx.notify();
    }

    /// Asks for the menu of the file at `index` where the right button
    /// went down.
    pub(super) fn file_menu_listener(
        &self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            if let Some(file) = this.file_target(index) {
                let at = event.position;
                cx.emit(ChangesEvent::FileMenu(FileMenuRequested { file, at }));
            }
        })
    }
}
