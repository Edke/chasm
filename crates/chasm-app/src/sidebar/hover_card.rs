//! The card of a badge in a line: resting the pointer on the badge shows
//! it, after [`DWELL`]. The card stays while the pointer is on the badge or
//! the card, and for [`GRACE`] after it leaves both, so the pointer can
//! cross the gap between them. Pressing a badge that does something ends
//! the card, and starts none until the pointer leaves it.
//!
//! One card shows at a time across the app: the hover's state is kept per
//! thread, as GPUI keeps windows on the main thread, keyed by window and
//! badge.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use chasm_ui::float::Floats as _;
use gpui::{
    Anchor, App, Bounds, Div, Pixels, SharedString, Stateful, Task, Window, WindowId, anchored,
    canvas, deferred, div, point, prelude::*, px,
};

use crate::style;

/// How long the pointer rests on a badge before its card shows.
pub const DWELL: Duration = Duration::from_millis(400);
/// How long a card stays after the pointer leaves it and its badge.
pub const GRACE: Duration = Duration::from_millis(350);
/// The gap between a badge and its card, in design pixels.
const GAP: f32 = 6.;
const WIDTH: f32 = 312.;

/// What a badge's card is of.
pub trait Card: Clone + 'static {
    /// The card's name for tests.
    const NAME: &'static str;

    /// The pointer came onto the badge.
    fn rested(&self, _: &mut App) {}

    /// The card opens. It holds what this gives while it shows.
    fn opened(&self, _: &mut Window, _: &mut App) -> Option<Box<dyn Any>> {
        None
    }

    /// The card's content.
    fn draw(&self, window: &mut Window, cx: &mut App) -> Div;
}

type Key = (WindowId, SharedString);

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Dwelling(Key),
    /// The card shows, staying while the pointer is on the `badge` or the
    /// `card`, and going [`GRACE`] after it is on neither. Each is
    /// reported apart, in no set order, as the pointer crosses from one
    /// to the other.
    Open {
        key: Key,
        opened: Instant,
        badge: bool,
        card: bool,
        /// What [`Card::opened`] gave.
        held: Option<Box<dyn Any>>,
    },
}

#[derive(Default)]
struct Hover {
    phase: Phase,
    /// A badge pressed under the pointer: no card until it leaves.
    suppressed: Option<Key>,
    /// Where the badge the pointer rests on was last drawn before its card
    /// opened. The card stays there while it shows, though the badge may
    /// move as its row's hover ends.
    anchor: Option<Bounds<Pixels>>,
    /// Where that badge was last drawn.
    badge_at: Option<Bounds<Pixels>>,
    /// Opens or closes the card; dropping it cancels that.
    timer: Option<Task<()>>,
    /// The badge whose rest or card ended last, and when.
    ended: Option<(Key, i64)>,
}

impl Hover {
    fn target(&self) -> Option<&Key> {
        match &self.phase {
            Phase::Idle => None,
            Phase::Dwelling(key) | Phase::Open { key, .. } => Some(key),
        }
    }

    fn shown(&self) -> Option<&Key> {
        match &self.phase {
            Phase::Open { key, .. } => Some(key),
            _ => None,
        }
    }

    /// Ends the card or rest, giving what it held, which is dropped once
    /// the hover is let go of.
    #[must_use]
    fn end(&mut self) -> Phase {
        self.timer = None;
        if let Some(key) = self.target() {
            self.ended = Some((key.clone(), super::now_ms()));
        }
        std::mem::take(&mut self.phase)
    }
}

thread_local! {
    static HOVER: RefCell<Hover> = RefCell::new(Hover::default());
}

/// Whether a badge's card shows in `window`.
pub fn shows(window: &Window) -> bool {
    let id = window.window_handle().window_id();
    HOVER.with_borrow(|h| h.shown().is_some_and(|(window, _)| *window == id))
}

/// Whether the pointer rests on a badge in `window`, whose card is about to
/// show or does.
pub fn rests(window: &Window) -> bool {
    let id = window.window_handle().window_id();
    HOVER.with_borrow(|h| h.target().is_some_and(|(window, _)| *window == id))
}

/// Where the pointer is, or was last, for the badge `id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rest {
    /// On the badge or its card.
    On,
    /// On neither since then, and on no other badge after.
    Ended(i64),
    Off,
}

/// Whether the pointer rests on the badge `id` or its card, in any window.
pub fn rest(id: &SharedString) -> Rest {
    HOVER.with_borrow(|h| match (h.target(), &h.ended) {
        (Some((_, on)), _) if on == id => Rest::On,
        (_, Some(((_, was), at))) if was == id => Rest::Ended(*at),
        _ => Rest::Off,
    })
}

/// Gives `f` what the card that shows holds, if it is a `T` or nothing.
pub fn held<T: 'static, R>(f: impl FnOnce(Option<&T>) -> R) -> Option<R> {
    HOVER.with_borrow(|h| match &h.phase {
        Phase::Open { held, .. } => match held {
            Some(held) => Some(f(Some(held.downcast_ref()?))),
            None => Some(f(None)),
        },
        _ => None,
    })
}

/// The card that shows holds `now` from here on.
pub fn hold(now: Option<Box<dyn Any>>) {
    let _was = HOVER.with_borrow_mut(|h| match &mut h.phase {
        Phase::Open { held, .. } => std::mem::replace(held, now),
        _ => now,
    });
}

fn key(id: &SharedString, window: &Window) -> Key {
    (window.window_handle().window_id(), id.clone())
}

/// The pointer came onto `id`'s badge, whose card is `card`.
fn entered<C: Card>(id: &SharedString, of: &C, window: &mut Window, cx: &mut App) {
    let key = key(id, window);
    let mut was = Phase::Idle;
    let wait = HOVER.with_borrow_mut(|h| {
        if h.suppressed.as_ref() == Some(&key) {
            return false;
        }
        match &mut h.phase {
            Phase::Open { key: k, badge, .. } if *k == key => {
                *badge = true;
                h.timer = None;
                false
            }
            Phase::Dwelling(k) if *k == key => false,
            _ => {
                was = h.end();
                h.phase = Phase::Dwelling(key.clone());
                h.anchor = None;
                h.badge_at = None;
                // The badge says where it is as it is drawn.
                window.refresh();
                true
            }
        }
    });
    drop(was);
    if !wait {
        return;
    }
    of.rested(cx);
    let of = of.clone();
    let timer = window.spawn(cx, async move |cx| {
        cx.background_executor().timer(DWELL).await;
        let _ = cx.update(|window, cx| {
            let rests = HOVER.with_borrow(|h| matches!(&h.phase, Phase::Dwelling(k) if *k == key));
            if !rests {
                return;
            }
            let held = of.opened(window, cx);
            let opened = HOVER.with_borrow_mut(|h| match &h.phase {
                Phase::Dwelling(k) if *k == key => {
                    h.phase = Phase::Open {
                        key: key.clone(),
                        opened: Instant::now(),
                        badge: true,
                        card: false,
                        held,
                    };
                    h.timer = None;
                    true
                }
                _ => false,
            });
            if opened {
                window.refresh();
            }
        });
    });
    HOVER.with_borrow_mut(|h| h.timer = Some(timer));
}

/// Where the pointer is for `key`'s card: on its badge, on the card, or,
/// with neither, off both.
#[derive(Clone, Copy, PartialEq)]
enum Spot {
    Badge(bool),
    Card(bool),
    Neither,
}

/// The pointer came onto or left `key`'s badge or card. Off the badge, a
/// rest ends at once; off both, the card goes after [`GRACE`].
fn moved(key: Key, spot: Spot, window: &mut Window, cx: &mut App) {
    let mut was = Phase::Idle;
    let close = HOVER.with_borrow_mut(|h| {
        if spot == Spot::Badge(false) && h.suppressed.as_ref() == Some(&key) {
            h.suppressed = None;
        }
        match &mut h.phase {
            Phase::Dwelling(k) if *k == key && spot != Spot::Card(true) => {
                was = h.end();
                // The card of the row around the badge may show now.
                window.refresh();
                false
            }
            Phase::Open {
                key: k,
                badge,
                card,
                ..
            } if *k == key => {
                match spot {
                    Spot::Badge(on) => *badge = on,
                    Spot::Card(on) => *card = on,
                    Spot::Neither => (*badge, *card) = (false, false),
                }
                if *badge || *card {
                    h.timer = None;
                    false
                } else {
                    // A close already on its way keeps its time.
                    h.timer.is_none()
                }
            }
            _ => false,
        }
    });
    drop(was);
    if !close {
        return;
    }
    let timer = window.spawn(cx, async move |cx| {
        cx.background_executor().timer(GRACE).await;
        let _ = cx.update(|window, _| {
            let was = HOVER.with_borrow_mut(|h| match &h.phase {
                Phase::Open {
                    key: k,
                    badge,
                    card,
                    ..
                } if *k == key && !*badge && !*card => Some(h.end()),
                _ => None,
            });
            if was.is_some() {
                window.refresh();
            }
        });
    });
    HOVER.with_borrow_mut(|h| h.timer = Some(timer));
}

/// `id`'s badge was pressed: its card or rest ends, and it starts none
/// until the pointer leaves it.
pub fn pressed(id: &SharedString, window: &mut Window) {
    let key = key(id, window);
    HOVER.with_borrow_mut(|h| h.suppressed = Some(key));
    close(window);
}

/// Ends the card or rest.
pub fn close(window: &mut Window) {
    drop(HOVER.with_borrow_mut(Hover::end));
    window.refresh();
}

/// Wires `badge`, whose element ID is `id`, to the hover, and shows `card`
/// under it, or over it where there's no room below. A badge that does
/// something reports its presses with [`pressed`].
pub fn hook<C: Card>(badge: Stateful<Div>, id: SharedString, card: C) -> Stateful<Div> {
    let entering = card.clone();
    let on_hover = id.clone();
    let drawn = id.clone();
    let held = SharedString::from(format!("{id}-card-held"));
    badge
        .on_hover(move |hovered, window, cx| {
            if *hovered {
                entered(&on_hover, &entering, window, cx);
            } else {
                moved(key(&on_hover, window), Spot::Badge(false), window, cx);
            }
        })
        .child(
            canvas(
                move |bounds, window, cx| {
                    let key = key(&drawn, window);
                    let rests = HOVER.with_borrow_mut(|h| {
                        let rests = h.target() == Some(&key);
                        if rests {
                            h.badge_at = Some(bounds);
                            if matches!(h.phase, Phase::Dwelling(_)) {
                                h.anchor = Some(bounds);
                            }
                        }
                        rests
                    });
                    // Here, as one laid out only to be measured isn't drawn.
                    if rests {
                        window.use_keyed_state(held, cx, |_, _| Drawn(key));
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
        .child(Gate { id, card })
}

/// Kept while the badge the pointer rests on is drawn. One that stops being
/// drawn takes its card along, which must hold nothing then, nor be back
/// with the badge.
struct Drawn(Key);

impl Drop for Drawn {
    fn drop(&mut self) {
        // What the card held is dropped after the hover is let go of.
        let _ = HOVER.try_with(|h| {
            let mut h = h.try_borrow_mut().ok()?;
            let its = h.target() == Some(&self.0);
            its.then(|| h.end())
        });
    }
}

/// The card, drawn only in the window and for the badge it shows for.
#[derive(IntoElement)]
struct Gate<C: Card> {
    id: SharedString,
    card: C,
}

impl<C: Card> RenderOnce for Gate<C> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = key(&self.id, window);
        let open = HOVER.with_borrow(|h| match &h.phase {
            Phase::Open { key: k, opened, .. } if *k == key => h.anchor.map(|a| (a, *opened)),
            _ => None,
        });
        let Some((anchor, opened)) = open else {
            return div().into_any_element();
        };
        let shown = chasm_ui::fade::fade_in(opened, window);
        if shown < 1. {
            window.on_next_frame(|window, _| window.refresh());
        }
        let gap = style::r(GAP).to_pixels(window.rem_size());
        let hovered = key.clone();
        let content = self.card.draw(window, cx);
        let mut panel = surface()
            .opacity(shown)
            .child(content)
            .id(SharedString::from(format!("{}-card", self.id)))
            .debug_selector(|| C::NAME.into())
            .occlude()
            .floats()
            .on_hover(move |on, window, cx| {
                moved(hovered.clone(), Spot::Card(*on), window, cx);
            });
        // Over the card, the pointer isn't on the badge's list or row.
        panel = panel.on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let stale = Rc::new(Cell::new(None::<Bounds<Pixels>>));
        let seen = stale.clone();
        let panel = panel.child(
            // A badge that stopped being drawn can't report the pointer
            // leaving it: a card the pointer is on neither it nor its
            // badge goes as if the pointer left.
            canvas(
                move |bounds, _, _| seen.set(Some(bounds)),
                move |_, _, window, cx| {
                    let at = window.mouse_position();
                    let badge = HOVER.with_borrow(|h| h.badge_at);
                    let on = [stale.get(), badge]
                        .iter()
                        .flatten()
                        .any(|b| b.contains(&at));
                    if !on {
                        moved(key.clone(), Spot::Neither, window, cx);
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
        // Over everything, chooser and menus included.
        deferred(
            anchored()
                .attach(anchor, Anchor::BottomLeft)
                .anchor(Anchor::TopLeft)
                .offset(point(px(0.), gap))
                .snap_to_window_with_margin(px(8.))
                .child(panel),
        )
        .with_priority(4)
        .into_any_element()
    }
}

/// The ground a card's content is on.
fn surface() -> Div {
    div()
        .w(style::r(WIDTH))
        // A badge stands in a line that doesn't wrap, and its card in it.
        .whitespace_normal()
        .flex()
        .flex_col()
        .rounded(style::radius::R8)
        .border_1()
        .border_color(style::edge())
        .bg(style::panel2())
        .shadow(vec![
            chasm_ui::shadow(style::shadow().into(), 0., 0., 1.),
            chasm_ui::shadow(style::alpha(style::shadow(), 0.55).into(), 16., 40., 0.),
        ])
        .cursor_default()
}
