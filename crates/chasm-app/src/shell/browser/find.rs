//! Find on page in the embedded browser: `find` while the browser has focus
//! opens the shared find bar over the page's top right corner and drives the
//! platform web engine's native find (WKWebView on macOS, WebKitGTK on Linux)
//! without modifying the page's DOM.

use chasm_editor::{Editor, EditorEvent};
use chasm_ui::find_bar::{self, query_style};
use chasm_ui::float::Floats as _;
use gpui::{App, ClickEvent, Context, Div, Entity, Focusable, Subscription, Window, actions, div};

use super::{Browser, Mode};
use crate::dev_control::maybe_target;
use crate::style;
use gpui::prelude::*;

actions!(
    browser_find,
    [
        /// Opens the page's find bar, or selects its query.
        Find,
        /// Moves to the next match on the page.
        FindNext,
        /// Moves to the previous match on the page.
        FindPrevious,
        /// Closes the page's find bar.
        CloseFind,
    ]
);

/// The find bar's key context.
pub(super) const FIND_CONTEXT: &str = "BrowserFind";

/// Maximum matches asked of the web engine before showing `<cap>+`.
pub(super) const MAX_MATCHES: u32 = 1000;

/// Binds Enter, Shift+Enter and Esc in the find bar, over the editor's own.
pub(super) fn bind_keys(cx: &mut App) {
    find_bar::bind_keys(cx, FIND_CONTEXT, FindNext, FindPrevious, CloseFind);
}

/// What the web engine reported for the current find query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Found {
    /// Whether at least one match was found.
    pub matched: bool,
    /// 0-based index of the active match, when the engine reports it.
    pub current: Option<usize>,
    /// Total matches found (capped at [`MAX_MATCHES`] when `capped` is set),
    /// or `None` when the engine only reports whether a match exists.
    pub total: Option<usize>,
    /// Whether the page has more than [`MAX_MATCHES`] matches.
    pub capped: bool,
}

pub(super) struct FindState {
    pub(super) editor: Entity<Editor>,
    pub(super) query: String,
    pub(super) result: Option<Found>,
    /// Whether the engine currently has an active search for this document,
    /// so incremental edits keep the current match index on macOS.
    active: bool,
    _edits: Subscription,
}

impl FindState {
    fn new(cx: &mut Context<Browser>) -> Self {
        let editor = cx.new(|cx| chasm_ui::theme::editor("", |_| query_style(), cx));
        let edits = cx.subscribe(&editor, |this: &mut Browser, _, event, cx| {
            if matches!(event, EditorEvent::Edited) {
                this.find_edited(cx);
            }
        });
        Self {
            editor,
            query: String::new(),
            result: None,
            active: false,
            _edits: edits,
        }
    }

    /// Formats the match count for [`find_bar::count`].
    pub(super) fn count(&self) -> Option<(String, bool)> {
        if self.query.is_empty() {
            return None;
        }
        let found = self.result?;
        if !found.matched {
            return Some(("No matches".to_owned(), true));
        }
        let total = found.total?;
        let more = if found.capped { "+" } else { "" };
        let label = match found.current {
            Some(i) => format!("{}/{total}{more}", i + 1),
            None => format!("{total}{more}"),
        };
        Some((label, false))
    }
}

impl Browser {
    /// Opens the find bar on a live page, or focuses and selects its query if
    /// already open.
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Live) || self.dialog.is_some() {
            return;
        }
        if self.find.is_none() {
            self.find = Some(FindState::new(cx));
        }
        // On macOS the native WKWebView stays first responder while GPUI
        // focus moves within the same Browser pane; resign it so typing goes
        // to the find field.
        self.host.return_focus();
        if let Some(editor) = self.find.as_ref().map(|f| f.editor.clone()) {
            let len = editor.read(cx).text().len();
            editor.update(cx, |e, cx| e.select_range(0..len, cx));
            window.focus(&editor.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// Closes the find bar, clears highlights and returns focus to the page.
    pub(super) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_none() {
            return;
        }
        self.host.find_clear();
        if matches!(self.mode, Mode::Live) && self.takes_input() {
            self.host.focus_when_shown(&self.focus, window, cx);
        }
        cx.notify();
    }

    /// Closes the find bar and clears highlights without changing focus (for
    /// example, before freezing the page for Annotate).
    pub(super) fn dismiss_find(&mut self) {
        if self.find.take().is_some() {
            self.host.find_clear();
        }
    }

    /// Steps to the next or previous match on the page.
    pub(super) fn step_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Live) || self.dialog.is_some() {
            return;
        }
        let Some(find) = &mut self.find else { return };
        if find.query.is_empty() {
            return;
        }
        find.active = true;
        let query = find.query.clone();
        self.host.find_step(&query, forward);
        cx.notify();
    }

    fn find_edited(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        let query = find.editor.read(cx).text().to_owned();
        if query == find.query {
            return;
        }
        find.query = query.clone();
        find.result = None;
        if query.is_empty() {
            find.active = false;
            self.host.find_clear();
        } else {
            let keep_index = find.active;
            find.active = true;
            self.host.find(&query, keep_index);
        }
        cx.notify();
    }

    /// Records the web engine's latest find outcome for the open query.
    pub(super) fn hear_found(&mut self, found: Found, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        if find.query.is_empty() {
            return;
        }
        find.result = Some(found);
        cx.notify();
    }

    /// Clears stale match state when a page begins loading or fails to load.
    pub(super) fn on_page_loading(&mut self) {
        if let Some(find) = &mut self.find {
            find.result = None;
            find.active = false;
        }
    }

    /// Re-runs an open find query after a page finishes loading or reloading.
    pub(super) fn on_page_loaded(&mut self) {
        let Some(find) = &mut self.find else { return };
        if find.query.is_empty() {
            return;
        }
        find.result = None;
        find.active = true;
        let query = find.query.clone();
        self.host.find(&query, false);
    }

    /// Renders the floating find bar over the top right corner of the page.
    pub(super) fn find_bar(&self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        if !matches!(self.mode, Mode::Live) {
            return None;
        }
        let find = self.find.as_ref()?;
        let focused = find.editor.focus_handle(cx).contains_focused(window, cx);
        let editor = div()
            .relative()
            .child(find.editor.clone())
            .children(maybe_target(|| "browser-find-field"))
            .into_any_element();
        let bar = find_bar::compose(find_bar::FindBar {
            id: "browser-find",
            context: FIND_CONTEXT,
            focused,
            editor,
            count: find.count().map(|(label, none)| (label.into(), none)),
            count_selector: Some("browser-find-count"),
            toggles: Vec::new(),
            previous_id: "browser-find-previous",
            previous_tooltip: Box::new(|_, cx| {
                crate::tooltip::command("Previous match", crate::prefix::Cmd::FindPrev, cx)
            }),
            on_previous: Box::new(cx.listener(|b, _: &ClickEvent, _, cx| b.step_find(false, cx))),
            next_id: "browser-find-next",
            next_tooltip: Box::new(|_, cx| {
                crate::tooltip::command("Next match", crate::prefix::Cmd::FindNext, cx)
            }),
            on_next: Box::new(cx.listener(|b, _: &ClickEvent, _, cx| b.step_find(true, cx))),
            close_id: "browser-find-close",
            on_close: Box::new(
                cx.listener(|b, _: &ClickEvent, window, cx| b.close_find(window, cx)),
            ),
        })
        .floats()
        .children(maybe_target(|| "browser-find"))
        .on_action(cx.listener(|b, _: &CloseFind, window, cx| b.close_find(window, cx)))
        .on_action(cx.listener(|b, _: &FindNext, _, cx| b.step_find(true, cx)))
        .on_action(cx.listener(|b, _: &FindPrevious, _, cx| b.step_find(false, cx)))
        .min_w_0();
        Some(
            div()
                .absolute()
                .top(style::space::S10)
                .left(style::space::S10)
                .right(style::r(18.))
                .flex()
                .justify_end()
                .child(bar),
        )
    }
}
