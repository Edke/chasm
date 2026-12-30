//! The picker as Move to worktree… shows it: the field names a new branch,
//! or finds one of the project's other worktrees.
//!
//! In the main checkout it opens with a free name made from the session's
//! title, selected, so Enter alone makes a worktree and typing replaces it.
//! In a worktree it opens empty, with the main checkout first.
//!
//! What the move does besides, such as stopping background tasks, comes
//! from chasmd, which runs git for it. The dialog is as tall from the first
//! as it stays: it waits a moment for that answer before it shows, and
//! lines that come later still take their room from the list.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chasm_model::SessionId;
use chasm_protocol::{
    CheckoutBranch, FetchBody, FetchReq, MoveOptions, MoveTarget, SessionStatus, WorktreeRef,
};
use gpui::{Context, Entity, MouseButton, SharedString, Stateful, Task, Window, div, prelude::*};

use super::{BranchPicker, Known, Mode, Picked, PickerEvent, Row, Short as _, Shown, hint};
use crate::chooser::{KEY_CONTEXT, key_hint, list_max_h};
use crate::icons::{Icon, icon};
use crate::sidebar::SidebarModel;
use crate::sidebar::model::{AgentRow, WorktreeGroup};
use crate::style;
use crate::style::Typed as _;
use crate::sync::{Fetched, SyncHub};

/// How long the dialog waits for what the move does before it shows.
const HOLD: Duration = style::motion::LOADING_DELAY;

/// The name offered for a session whose title has no word to make one of.
const UNNAMED: &str = "new-worktree";

// The heights that decide the dialog's, in the design's pixels.
const ROW: f32 = 34.;
const GAP: f32 = 2.;
const PAD: f32 = 6.;
const HEADING: f32 = 28.;
const LINE: f32 = 20.;
const LINE_GAP: f32 = 4.;
const LINES_PAD: f32 = 9.;

/// The session that moves, and what is known of moving it.
pub(super) struct Moving {
    session: SessionId,
    from: WorktreeRef,
    options: Option<MoveOptions>,
    /// The uncommitted changes come along to a new worktree.
    bring: bool,
    /// The name offered, until something else is typed.
    suggested: String,
    edited: bool,
    /// The agent is at work, so the move waits for its turn to end.
    waits: bool,
    opened: Instant,
    /// How tall the list opened, and how tall the lines under it were when
    /// the dialog first showed.
    list: f32,
    lines: Cell<Option<f32>>,
    _hold: Task<()>,
}

/// The new worktree a move that was refused was to make.
#[derive(Clone, Debug, PartialEq)]
pub struct Wanted {
    pub name: String,
    pub with_changes: bool,
}

/// Why a row that is listed can't be picked.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Refused {
    name: Option<String>,
    why: String,
}

/// A line of what the move does besides moving.
#[derive(Clone, Debug, PartialEq)]
enum Line {
    /// Offers to bring this many files' changes, named.
    Bring(String, String),
    /// They stay, and why where that needs saying.
    Stay(String, Option<String>),
    /// The background tasks that stop, and the first of them.
    Stops(String, String),
}

fn changes(n: u32) -> String {
    match n {
        1 => "1 uncommitted change".into(),
        n => format!("{n} uncommitted changes"),
    }
}

fn lines(options: &MoveOptions, to: Option<&Picked>) -> Vec<Line> {
    let mut out = Vec::new();
    if options.changed > 0 {
        let what = changes(options.changed);
        let stay = if options.changed == 1 {
            "stays"
        } else {
            "stay"
        };
        let stay = |why| Line::Stay(format!("{what} {stay} in {}", options.from), why);
        out.push(match (to, &options.changes_blocked) {
            (Some(Picked::Worktree(_)), _) => stay(None),
            (_, Some(why)) => stay(Some(why.clone())),
            _ => {
                let names = (options.files.iter())
                    .map(|path| crate::paths::basename(path))
                    .collect::<Vec<_>>();
                Line::Bring(format!("Bring {what}"), names.join(", "))
            }
        });
    }
    if let Some(first) = options.tasks.first() {
        let n = options.tasks.len();
        let tasks = if n == 1 { "task" } else { "tasks" };
        out.push(Line::Stops(
            format!("Stops {n} background {tasks}"),
            first.clone(),
        ));
    }
    out
}

fn lines_height(n: usize) -> f32 {
    match n {
        0 => 0.,
        n => 2. * LINES_PAD + n as f32 * LINE + (n - 1) as f32 * LINE_GAP,
    }
}

fn list_height(rows: usize, heading: bool) -> f32 {
    let headings = usize::from(heading);
    let gaps = (rows + headings).saturating_sub(1) as f32;
    2. * PAD + rows as f32 * ROW + headings as f32 * HEADING + gaps * GAP
}

/// A branch name made of `title` that isn't `taken`.
fn suggest(title: Option<&str>, taken: impl Fn(&str) -> bool) -> String {
    let base = title
        .and_then(chasm_worktree::naming::fallback)
        .unwrap_or_else(|| UNNAMED.to_owned());
    if !taken(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken(name))
        .expect("some number is free")
}

fn at_work(row: &AgentRow) -> bool {
    row.open_request.is_some()
        || matches!(
            row.status,
            SessionStatus::Working {} | SessionStatus::Blocked {}
        )
}

/// Whether the branch or worktree `name` is there. File systems that don't
/// tell cases apart don't for branches either.
fn taken(name: &str, branches: Option<&[CheckoutBranch]>, worktrees: &[WorktreeGroup]) -> bool {
    (branches.into_iter().flatten()).any(|b| b.short().eq_ignore_ascii_case(name))
        || (worktrees.iter()).any(|w| w.label.eq_ignore_ascii_case(name))
}

impl BranchPicker {
    /// Lists where `session`, which is in `from`, can move. `options` is
    /// what chasmd said of that shortly before, if it was asked. `again` is
    /// what was asked for last, if that was refused.
    pub fn to_move(
        hub: Entity<SyncHub>,
        model: Rc<SidebarModel>,
        (session, from): (SessionId, WorktreeRef),
        options: Option<MoveOptions>,
        again: Option<Wanted>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let project = from.project.clone();
        let mut this = Self::new(hub, Mode::Move, model, vec![project], "", window, cx);
        let bring = again.as_ref().is_some_and(|a| a.with_changes);
        let waits = options.as_ref().is_some_and(|o| o.waits);
        this.moving = Some(Moving {
            session,
            from,
            options,
            bring,
            suggested: String::new(),
            edited: again.is_some(),
            waits,
            opened: Instant::now(),
            list: 0.,
            lines: Cell::new(None),
            _hold: cx.spawn(async move |this, cx| {
                cx.background_executor().timer(HOLD).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }),
        });
        this.see_agent();
        if let Some(Wanted { name, .. }) = again {
            this.query.update(cx, |e, cx| {
                e.set_text(&name, cx);
                e.select_range(0..name.len(), cx);
            });
        }
        this.suggest(cx);
        this.rebuild(false, cx);
        let heading = this.moving_heading(cx);
        if let Some(moving) = &mut this.moving {
            // Room for a typed name's row, and for a worktree it matches.
            moving.list = list_height(this.shown.rows.len(), heading).max(list_height(2, true));
        }
        this.ask_options(cx);
        this
    }

    /// Follows the sidebar's `model`: the worktrees there are, and whether
    /// the agent is at work.
    pub fn set_model(&mut self, model: Rc<SidebarModel>, cx: &mut Context<Self>) {
        self.model = model;
        // A turn that started or ended leaves other changes and tasks.
        if self.see_agent() {
            self.ask_options(cx);
        }
        self.rebuild(true, cx);
    }

    /// Notes whether the agent is at work; returns whether that changed.
    fn see_agent(&mut self) -> bool {
        let Some(moving) = &mut self.moving else {
            return false;
        };
        let Some(row) = self.model.agent(moving.session) else {
            return false;
        };
        let was = std::mem::replace(&mut moving.waits, at_work(row));
        was != moving.waits
    }

    fn ask_options(&mut self, cx: &mut Context<Self>) {
        let Some(moving) = &self.moving else {
            return;
        };
        let request = FetchReq::MoveOptions {
            session: moving.session,
        };
        let me = cx.weak_entity();
        self.hub.update(cx, |hub, _| {
            hub.fetch_to(request, me, Self::options_fetched)
        });
    }

    fn options_fetched(&mut self, fetched: &Fetched, cx: &mut Context<Self>) {
        // Without an answer chasmd still says why it refuses a move.
        if let (Some(moving), Ok(FetchBody::MoveOptions { options })) =
            (&mut self.moving, &fetched.body)
        {
            moving.options = Some(options.clone());
            self.rebuild(true, cx);
        }
    }

    fn worktrees(&self) -> &[WorktreeGroup] {
        (self.model.projects.iter())
            .find(|p| p.id == *self.project())
            .map_or(&[], |p| &p.worktrees)
    }

    /// Puts a free name made from the session's title in the field, while
    /// the user hasn't typed another. Only in the main checkout: from a
    /// worktree the likely move is back.
    pub(super) fn suggest(&mut self, cx: &mut Context<Self>) {
        let Some(moving) = self.moving.as_ref().filter(|m| !m.edited) else {
            return;
        };
        let here = |w: &WorktreeGroup| w.main && w.path == moving.from.path;
        if !self.worktrees().iter().any(here) {
            return;
        }
        let title = (self.model.agent(moving.session))
            .filter(|row| row.titled)
            .map(|row| row.title.as_str());
        let branches = self.known(cx).and_then(|k| k.branches.as_deref());
        let name = suggest(title, |name| taken(name, branches, self.worktrees()));
        if name == moving.suggested {
            return;
        }
        if let Some(moving) = &mut self.moving {
            moving.suggested.clone_from(&name);
        }
        self.query.update(cx, |e, cx| {
            e.set_text(&name, cx);
            e.select_range(0..name.len(), cx);
        });
    }

    /// Notes what the user types in place of the name offered.
    pub(super) fn typed(&mut self, cx: &mut Context<Self>) {
        let text = self.query.read(cx).text().to_string();
        if let Some(moving) = &mut self.moving {
            moving.edited |= text != moving.suggested;
        }
    }

    /// Whether the worktrees listed have a heading: they do under the row
    /// of the name in the field.
    fn moving_heading(&self, cx: &gpui::App) -> bool {
        let others = self.shown.rows.iter().any(|r| !r.is_new());
        others
            && (self.shown.refused.is_some() || self.shown.rows.first().is_some_and(Row::is_new))
            && !self.query.read(cx).text().trim().is_empty()
    }

    pub(super) fn list_moves(&self, moving: &Moving, known: &Known, query: &str) -> Shown {
        if let Some(why) = moving.options.as_ref().and_then(|o| o.blocked.clone()) {
            return Shown {
                none: Some(format!("It can't move: {why}.")),
                ..Shown::default()
            };
        }
        let worktrees = self.worktrees();
        let row = |w: &WorktreeGroup| Row {
            id: w.path.clone(),
            what: Picked::Worktree(WorktreeRef {
                project: self.project().clone(),
                path: w.path.clone(),
            }),
            ..Row::new_branch(&w.label)
        };
        let is_here = |w: &WorktreeGroup| w.path == moving.from.path;
        let mut out = Shown::default();
        let named = worktrees.iter().find(|w| w.label == query);
        let refuse = |name: Option<&str>, why: &str| {
            Some(Refused {
                name: name.map(str::to_owned),
                why: why.to_owned(),
            })
        };
        match named {
            Some(w) if is_here(w) => out.refused = refuse(Some(query), "the chat is here"),
            Some(w) => {
                out.rows.push(row(w));
                return out;
            }
            None if query.is_empty() => {}
            None if super::invalid_name(query) => {
                out.refused = refuse(None, "not a valid branch name");
            }
            None if taken(query, known.branches.as_deref(), &[]) => {
                out.refused = refuse(None, "there is a branch of that name");
            }
            None => out.rows.push(Row::new_branch(query)),
        }
        let sought = query.to_lowercase();
        let mut others: Vec<&WorktreeGroup> = (worktrees.iter())
            .filter(|w| !is_here(w))
            .filter(|w| !moving.edited || w.label.to_lowercase().contains(&sought))
            .collect();
        others.sort_by_key(|w| !w.main);
        out.rows.extend(others.into_iter().map(row));
        if out.rows.is_empty() && out.refused.is_none() {
            out.none = Some("No other worktree. Type a name for a new one.".into());
        }
        out
    }

    /// Where the row `at` is among the list's children.
    pub(super) fn child_of(&self, at: usize, cx: &gpui::App) -> usize {
        if self.moving.is_none() {
            return at;
        }
        let refused = usize::from(self.shown.refused.is_some());
        let heads = self.moving_heading(cx) && !self.shown.rows[at].is_new();
        at + refused + usize::from(heads)
    }

    /// Turns bringing the uncommitted changes along on or off, where that
    /// is offered.
    pub(super) fn toggle_bring(&mut self, cx: &mut Context<Self>) {
        let offered = (self.moving_lines().iter()).any(|l| matches!(l, Line::Bring(..)));
        if let Some(moving) = self.moving.as_mut().filter(|_| offered) {
            moving.bring = !moving.bring;
            cx.notify();
        }
    }

    fn moving_lines(&self) -> Vec<Line> {
        let to = self.selected.and_then(|at| self.shown.rows.get(at));
        (self.moving.as_ref())
            .and_then(|m| m.options.as_ref())
            .filter(|o| o.blocked.is_none())
            .map(|o| lines(o, to.map(|r| &r.what)))
            .unwrap_or_default()
    }

    /// The move to `row`.
    pub(super) fn move_to(&self, row: &Row, key: Option<&'static str>) -> Option<PickerEvent> {
        let moving = self.moving.as_ref()?;
        let (to, new) = match &row.what {
            Picked::New(name) => {
                let name = name.clone();
                (MoveTarget::NewBranch { name, base: None }, true)
            }
            Picked::Worktree(w) => {
                let path = w.path.clone();
                (MoveTarget::Worktree { path }, false)
            }
            Picked::Branch(_) | Picked::Pull(_) => return None,
        };
        let offered = (self.moving_lines().iter()).any(|l| matches!(l, Line::Bring(..)));
        Some(PickerEvent::Move {
            session: moving.session,
            to,
            with_changes: new && moving.bring && offered,
            key,
        })
    }

    /// Whether the dialog still waits to show for what the move does.
    fn held(&self) -> bool {
        (self.moving.as_ref()).is_some_and(|m| m.options.is_none() && m.opened.elapsed() < HOLD)
    }

    fn moving_row(&self, at: usize, row: &Row, cx: &Context<Self>) -> Stateful<gpui::Div> {
        let (glyph, text, end) = match &row.what {
            Picked::New(_) => {
                let options = self.moving.as_ref().and_then(|m| m.options.as_ref());
                let base = (options.and_then(|o| o.base.as_ref()))
                    .or_else(|| self.known(cx)?.base.as_ref());
                (
                    Icon::Plus,
                    div().ty(style::ty::UI).child("New worktree"),
                    base.map(|base| format!("from {base}")),
                )
            }
            _ => {
                let main = (self.worktrees().iter()).any(|w| w.main && w.path == row.id);
                (
                    Icon::Branch,
                    div()
                        .ty_beside(style::ty::CODE, style::ty::UI, cx)
                        .child(SharedString::from(row.name.clone())),
                    main.then(|| "main checkout".to_owned()),
                )
            }
        };
        self.line(at, cx)
            .child(icon(glyph, style::icon::I13).text_color(style::muted()))
            .child(text.flex_1().min_w_0().truncate().text_color(style::text()))
            .children(end.map(|text| row_end(text, cx)))
    }

    fn refused_row(&self, refused: &Refused, cx: &Context<Self>) -> gpui::Div {
        let (glyph, text) = match &refused.name {
            Some(name) => (
                Icon::Branch,
                div()
                    .ty_beside(style::ty::CODE, style::ty::UI, cx)
                    .child(SharedString::from(name.clone())),
            ),
            None => (Icon::Plus, div().ty(style::ty::UI).child("New worktree")),
        };
        div()
            .debug_selector(|| "move-refused".into())
            .children(crate::dev_control::maybe_target(|| "move-refused"))
            .flex_none()
            .h(style::r(ROW))
            .px(style::r(10.))
            .flex()
            .items_center()
            .gap(style::r(10.))
            .child(icon(glyph, style::icon::I13).text_color(style::muted()))
            .child(
                text.flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(style::muted()),
            )
            .child(row_end(refused.why.clone(), cx))
    }

    fn line_of(&self, line: &Line, cx: &Context<Self>) -> gpui::AnyElement {
        let bring = self.moving.as_ref().is_some_and(|m| m.bring);
        let row = || {
            div()
                .flex_none()
                .h(style::r(LINE))
                .min_w_0()
                .flex()
                .items_center()
                .gap(style::space::S8)
                .ty(style::ty::LABEL)
                .text_color(style::text2())
        };
        let aside = |text: &str, role| {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .ty_beside(role, style::ty::LABEL, cx)
                .text_color(style::faint())
                .child(SharedString::from(text.to_owned()))
        };
        let warned = |text: &str| {
            row()
                .child(
                    div()
                        .flex_none()
                        .w(style::r(14.))
                        .flex()
                        .justify_center()
                        .child(icon(Icon::Warn, style::icon::I13).text_color(style::wait())),
                )
                .child(
                    div()
                        .flex_none()
                        .max_w_full()
                        .truncate()
                        .child(SharedString::from(text.to_owned())),
                )
        };
        match line {
            Line::Bring(text, names) => row()
                .id("move-bring")
                .debug_selector(|| "move-bring".into())
                .children(crate::dev_control::maybe_target(|| "move-bring"))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_bring(cx);
                    }),
                )
                .child(
                    crate::sheet::checkbox("move-bring-box", text.clone(), None, bring)
                        .flex_none()
                        .text_color(style::text2()),
                )
                .child(aside(names, style::ty::CAPTION))
                .child(key_hint(&["⇥"], ""))
                .into_any_element(),
            Line::Stay(text, why) => warned(text)
                .debug_selector(|| "move-stay".into())
                .children(why.as_ref().map(|why| aside(why, style::ty::CAPTION)))
                .into_any_element(),
            Line::Stops(text, first) => warned(text)
                .debug_selector(|| "move-stops".into())
                .child(aside(first, style::ty::CAPTION.mono()))
                .into_any_element(),
        }
    }

    pub(super) fn render_move(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        self.query.update(cx, |e, _| {
            e.sync_placeholder("a worktree, or a new branch name")
        });
        let held = self.held();
        let shown = self.moving_lines();
        let under = lines_height(shown.len());
        let (list, waits) = self.moving.as_ref().map_or((0., false), |moving| {
            if !held && moving.lines.get().is_none() {
                moving.lines.set(Some(under));
            }
            // Lines that came or went since take or give the list's room.
            let first = moving.lines.get().unwrap_or(under);
            let least = list_height(1, false);
            ((moving.list + first - under).max(least), moving.waits)
        });
        let rem = window.rem_size();
        let list = style::r(list).to_pixels(rem).min(list_max_h(window));
        let heading = self.moving_heading(cx);
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        if let Some(refused) = &self.shown.refused {
            rows.push(self.refused_row(refused, cx).into_any_element());
        }
        let mut headed = !heading;
        for (at, row) in self.shown.rows.iter().enumerate() {
            if !headed && !row.is_new() {
                headed = true;
                rows.push(
                    div()
                        .flex_none()
                        .h(style::r(HEADING))
                        .px(style::r(10.))
                        .pt(style::r(8.))
                        .ty(style::ty::CAPTION)
                        .text_color(style::faint())
                        .child("Worktrees")
                        .into_any_element(),
                );
            }
            let this = cx.entity();
            rows.push(
                chasm_ui::in_view::in_view(style::r(super::ROW_HEIGHT), move |_, cx| {
                    div().children(this.update(cx, |this, cx| {
                        let row = this.shown.rows.get(at)?;
                        Some(this.moving_row(at, row, cx))
                    }))
                })
                .into_any_element(),
            );
        }
        let none = self.shown.none.clone().map(|text| {
            div()
                .debug_selector(|| "move-none".into())
                .px(style::r(10.))
                .py(style::r(8.))
                .ty(style::ty::LABEL)
                .text_color(style::muted())
                .child(SharedString::from(text))
        });
        let shown: Vec<_> = shown.iter().map(|line| self.line_of(line, cx)).collect();
        self.scroll.retry(window);
        let unsettled = self.scroll.settling() || held;
        let field = div()
            .flex()
            .items_center()
            .gap(style::r(10.))
            .child(
                div()
                    .flex_none()
                    .ty(style::ty::TITLE)
                    .text_color(style::muted())
                    .child("Move to"),
            )
            .child(div().flex_1().min_w_0().child(self.query.clone()));
        let verb = if waits {
            "move when this turn ends"
        } else {
            "move"
        };
        crate::sheet::modal_shell(
            crate::sheet::ModalShell {
                backdrop_id: "move-backdrop".into(),
                panel_id: "move-to-worktree".into(),
                key_context: KEY_CONTEXT,
                focus: &self.focus,
                width: style::r(520.),
                align: crate::sheet::ModalAlign::Top(0.13),
                clip: true,
                stop_panel_click: true,
                in_place: false,
            },
            window,
            |panel| {
                panel
                    .debug_selector(|| "move-to-worktree".into())
                    .children(crate::dev_control::maybe_target(|| "move-to-worktree"))
                    .child(crate::sheet::picker_header(
                        Icon::Branch,
                        field.into_any_element(),
                        None,
                    ))
                    .child(
                        div()
                            .id("move-list")
                            .track_scroll(&self.scroll)
                            .flex_none()
                            .h(list)
                            .overflow_y_scroll()
                            .border_t_1()
                            .border_color(style::border())
                            .p(style::r(PAD))
                            .flex()
                            .flex_col()
                            .gap(style::r(GAP))
                            .children(rows)
                            .children(none)
                            .child(chasm_ui::scroll_edges::scroll_edges(
                                "move-edges",
                                &self.scroll,
                            )),
                    )
                    .when(!shown.is_empty(), |panel| {
                        panel.child(
                            div()
                                .flex_none()
                                .h(style::r(under))
                                .px(style::r(16.))
                                .py(style::r(LINES_PAD))
                                .border_t_1()
                                .border_color(style::border())
                                .flex()
                                .flex_col()
                                .gap(style::r(LINE_GAP))
                                .overflow_hidden()
                                .children(shown),
                        )
                    })
                    .child(
                        crate::sheet::picker_footer()
                            .child(key_hint(&["↑", "↓"], "choose"))
                            .child(hint("move-go", &["↵"], verb).on_click(cx.listener(
                                |this, _, _, cx| this.pick(this.selected, false, None, cx),
                            )))
                            .child(div().flex_1())
                            .child(hint("move-close", &["esc"], "close").on_click(
                                cx.listener(|_, _, _, cx| cx.emit(PickerEvent::Dismissed(None))),
                            )),
                    )
                    .into_any_element()
            },
        )
        .when(unsettled, |d| d.opacity(0.))
    }
}

fn row_end(text: String, cx: &gpui::App) -> gpui::Div {
    div()
        .flex_none()
        .ty_beside(style::ty::CAPTION, style::ty::UI, cx)
        .text_color(style::faint())
        .child(SharedString::from(text))
}

#[cfg(test)]
impl BranchPicker {
    pub fn refused(&self) -> Option<&str> {
        self.shown.refused.as_ref().map(|r| r.why.as_str())
    }

    pub fn typed_text(&self, cx: &gpui::App) -> String {
        self.query.read(cx).text().to_string()
    }
}
