//! Whether a chat folds its steps into summaries or gives each a row of its
//! own, and what stays in place on screen as it switches.
//!
//! The projection does the rest ([`super::model::ChatModel::set_detailed`]).
//! A subagent's transcript in the side pane follows its chat.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{AnyElement, App, Bounds, Context, ListOffset, ListState, Pixels, point, prelude::*};
use gpui::{canvas, div, px, size};

use super::ChatView;
use super::model::{Row, RowKey};

/// `ui.detailed_steps`: how chats the user hasn't switched show their steps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DetailedSteps(pub bool);

impl gpui::Global for DetailedSteps {}

/// Where a list's next layout puts one of its items: its index, and how far
/// below the viewport's top.
pub(super) type Place = Rc<Cell<Option<(usize, Pixels)>>>;

#[derive(Default)]
pub(super) struct Steps {
    /// What the user switched this chat to, over the setting.
    chosen: Option<bool>,
    pub(super) place: Place,
}

/// What a switch leaves where it is.
#[derive(Debug, PartialEq)]
pub(super) enum Hold {
    /// The list's end.
    End,
    /// Row `ix` of the new ones, `top` below the viewport's top.
    Row { ix: usize, top: Pixels },
}

impl ChatView {
    /// Whether every step shows on a row of its own.
    pub fn detailed_steps(&self, cx: &App) -> bool {
        (self.steps.chosen).unwrap_or_else(|| cx.try_global::<DetailedSteps>().is_some_and(|d| d.0))
    }

    /// Shows every step of this chat, or folds them again.
    pub fn toggle_steps(&mut self, cx: &mut Context<Self>) {
        self.steps.chosen = Some(!self.detailed_steps(cx));
        self.invalidate(cx);
    }

    /// The setting changed, which chats the user hasn't switched follow.
    pub(super) fn steps_setting_changed(&mut self, cx: &mut Context<Self>) {
        if self.steps.chosen.is_none() {
            self.invalidate(cx);
        }
    }
}

/// What to leave in place as `new` rows replace `old` ones in `list`, which
/// has `lead` items before them. `None` if the list does so by itself: it
/// follows its end, or shows its start.
pub(super) fn hold(
    list: &ListState,
    lead: usize,
    old: &[Row],
    new: &[Row],
    detailed: bool,
) -> Option<Hold> {
    let start = list.logical_scroll_top().item_ix;
    if list.is_following_tail() || start < lead {
        return None;
    }
    if list.is_scrolled_to_end() == Some(true) {
        return Some(Hold::End);
    }
    let view = list.viewport_bounds();
    let seen: Vec<(&Row, Pixels)> = (start - lead..old.len())
        .map_while(|ix| {
            let top = list.bounds_for_item(ix + lead)?.top();
            (top < view.bottom()).then(|| (&old[ix], top - view.top()))
        })
        .filter(|(row, _)| !matches!(row.key, RowKey::Older(_)))
        .collect();
    let index: HashMap<&RowKey, usize> = (new.iter().enumerate())
        .map(|(ix, r)| (&r.key, ix))
        .collect();
    let same = |(row, top): &(&Row, Pixels)| {
        let ix = *index.get(&row.key)?;
        Some(Hold::Row { ix, top: *top })
    };
    // Steps that fold away leave what stays on screen where it is.
    if !detailed && let Some(kept) = seen.iter().find_map(same) {
        return Some(kept);
    }
    seen.iter().find_map(|at| {
        same(at).or_else(|| {
            Some(Hold::Row {
                ix: stand_in(at.0, new)?,
                top: at.1.max(px(0.)),
            })
        })
    })
}

/// The row of `new` that shows what `row` did: the first step of a summary,
/// or the summary a step went into.
fn stand_in(row: &Row, new: &[Row]) -> Option<usize> {
    let (scope, item) = match &row.key {
        RowKey::Run(scope, _) | RowKey::Explored(scope, _) | RowKey::Live(scope, _) => {
            (scope, row.members.first()?)
        }
        RowKey::Item(scope, id) | RowKey::Part(scope, id, _) => (scope, id),
        _ => return None,
    };
    new.iter().position(|r| match &r.key {
        RowKey::Item(s, id) => s == scope && (id == item || r.members.contains(item)),
        RowKey::Run(s, _) | RowKey::Explored(s, _) | RowKey::Live(s, _) => {
            s == scope && r.members.contains(item)
        }
        _ => false,
    })
}

/// Has `list`, which now holds the new rows after `lead` items, lay out next
/// with `hold` in place.
pub(super) fn keep(hold: Option<Hold>, list: &ListState, lead: usize, place: &Place) {
    match hold {
        None => {}
        Some(Hold::End) => list.scroll_to_end(),
        Some(Hold::Row { ix, top }) => {
            list.scroll_to(ListOffset {
                item_ix: ix + lead,
                offset_in_item: (-top).max(px(0.)),
            });
            if top > px(0.) {
                place.set(Some((ix + lead, top)));
            }
        }
    }
}

/// Item `ix` of a list, which puts it where `place` says if that names it.
/// The list has it at the top, and lays out the items above it, whose heights
/// it doesn't know yet, in the same frame.
pub(super) fn placed(place: &Place, ix: usize, item: AnyElement) -> AnyElement {
    if place.get().is_none_or(|(at, _)| at != ix) {
        return item;
    }
    let place = place.clone();
    div()
        .relative()
        .w_full()
        .child(item)
        .child(
            canvas(
                move |bounds, window, _| {
                    if let Some((_, top)) = place.take() {
                        window.request_autoscroll(Bounds::new(
                            point(bounds.left(), bounds.top() - top),
                            size(bounds.size.width, px(1.)),
                        ));
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .inset_0(),
        )
        .into_any_element()
}
