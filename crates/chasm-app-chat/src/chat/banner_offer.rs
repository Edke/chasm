//! One-time offer to turn on notification banners, shown directly above
//! the composer in the chat whose agent finished or needed the user while
//! another app was in front.
//!
//! `chasm-app` owns the offer's state and persistence in its notifier and
//! installs [`BannerOffer`] as a global; each chat observes it and draws
//! the card when it belongs to that chat and no approval, question or
//! private-input request is open.

use std::time::Instant;

use chasm_model::{Harness, SessionId};
use gpui::{
    AnyElement, App, ClickEvent, Context, MouseButton, SharedString, Window, div, prelude::*, px,
};

use super::ChatView;
use super::dock::dock_row;
use super::ui::{self, Tone, button};
use crate::control::maybe_target;
use crate::harness;
use crate::hosts::HostId;
use crate::icons::{Icon, beside_text, icon};
use crate::style::{self, Typed as _};

/// Why the offer is shown in its chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferCause {
    /// The agent finished a turn while another app was in front.
    Finished,
    /// The agent needed the user without an approval or question to answer.
    NeededYou,
    /// The agent waited on an approval, question or secret raised at
    /// `since_ms`. `waited_ms` is `None` while the request is open and
    /// fixed once it closes.
    Waited {
        since_ms: i64,
        waited_ms: Option<u64>,
    },
}

/// The offer currently waiting for an answer in one chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub host: HostId,
    pub session: SessionId,
    pub cause: OfferCause,
    /// `true` while macOS's permission prompt is waiting for the user.
    pub asking: bool,
}

/// What the app's notifier gives every chat: the active offer (if any) and
/// the hooks for answering it.
#[derive(Clone)]
pub struct BannerOffer {
    pub offer: Option<Offer>,
    pub accept: fn(&mut App),
    pub decline: fn(&mut App),
    pub freeze_wait: fn(&HostId, SessionId, u64, &mut App),
}

impl gpui::Global for BannerOffer {}

/// Formats the wait duration in natural English for "waited {d} for that
/// answer", or `None` for under a second.
pub(crate) fn format_wait(ms: u64) -> Option<String> {
    let secs = ms / 1000;
    if secs == 0 {
        return None;
    }
    if secs < 60 {
        return Some(if secs == 1 {
            "1 second".to_owned()
        } else {
            format!("{secs} seconds")
        });
    }
    let mins = (secs + 30) / 60;
    if mins < 60 {
        return Some(if mins == 1 {
            "1 minute".to_owned()
        } else {
            format!("{mins} minutes")
        });
    }
    let hours = mins / 60;
    let rem = mins % 60;
    let h = if hours == 1 {
        "1 hour".to_owned()
    } else {
        format!("{hours} hours")
    };
    if rem == 0 {
        Some(h)
    } else {
        let m = if rem == 1 {
            "1 minute".to_owned()
        } else {
            format!("{rem} minutes")
        };
        Some(format!("{h} {m}"))
    }
}

/// The sentence shown in the offer card.
pub(crate) fn offer_text(
    harness: Harness,
    cause: &OfferCause,
    asking: bool,
    now_ms: i64,
) -> String {
    if asking {
        return "Choose Allow in the macOS message at the top right.".to_owned();
    }
    let name = harness::short_name(harness);
    match cause {
        OfferCause::Finished => {
            format!("{name} finished while you were away. Show a notification next time?")
        }
        OfferCause::NeededYou => {
            format!("{name} needed you while you were away. Show a notification next time?")
        }
        OfferCause::Waited {
            since_ms,
            waited_ms,
        } => {
            let ms = waited_ms.unwrap_or_else(|| now_ms.saturating_sub(*since_ms).max(0) as u64);
            match format_wait(ms) {
                Some(wait) => {
                    format!("{name} waited {wait} for that answer. Show a notification next time?")
                }
                None => {
                    format!("{name} waited for that answer. Show a notification next time?")
                }
            }
        }
    }
}

impl ChatView {
    /// The one-time banner offer card for this chat, hidden while any
    /// approval, question or secret request is open or leaving.
    pub(super) fn banner_offer_card(
        &self,
        blocked: bool,
        requests_clear: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let hook = cx.try_global::<BannerOffer>()?.clone();
        let offer = hook.offer.as_ref()?;
        if self.hub.read(cx).host() != &offer.host || self.session != offer.session {
            self.banner_offer_landed.set(None);
            return None;
        }
        // Freeze the real wait duration as soon as the request closes, even
        // while the approval card is still fading out.
        if requests_clear
            && let OfferCause::Waited {
                since_ms,
                waited_ms: None,
            } = offer.cause
        {
            let freeze = hook.freeze_wait;
            let host = offer.host.clone();
            let session = offer.session;
            let waited = self.as_of.ms().saturating_sub(since_ms).max(0) as u64;
            cx.defer(move |cx| freeze(&host, session, waited, cx));
        }
        if blocked {
            self.banner_offer_landed.set(None);
            return None;
        }

        let landed_at = self.banner_offer_landed.get().unwrap_or_else(|| {
            let now = Instant::now();
            self.banner_offer_landed.set(Some(now));
            now
        });
        let landing = if cx.reduce_motion() || landed_at.elapsed() >= style::motion::LAND {
            None
        } else {
            Some(ui::ease_out(
                landed_at.elapsed().as_secs_f32() / style::motion::LAND.as_secs_f32(),
            ))
        };

        let text = offer_text(self.harness(), &offer.cause, offer.asking, self.as_of.ms());
        let accept = hook.accept;
        let decline = hook.decline;

        let turn_on = button("banner-offer-turn-on", "Turn on", Tone::Secondary, true)
            .relative()
            .debug_selector(|| "banner-offer-turn-on".into())
            .children(maybe_target(|| "banner-offer-turn-on"))
            .on_click(move |_: &ClickEvent, _, cx| accept(cx));

        let no_thanks = div()
            .id("banner-offer-no-thanks")
            .relative()
            .debug_selector(|| "banner-offer-no-thanks".into())
            .children(maybe_target(|| "banner-offer-no-thanks"))
            .flex_none()
            .h(style::height::H26)
            .px(style::space::S8)
            .flex()
            .items_center()
            .rounded(style::radius::R5)
            .ty(style::ty::LABEL)
            .whitespace_nowrap()
            .text_color(style::muted())
            .cursor_pointer()
            .hover(|s| s.bg(style::hover()).text_color(style::text()))
            .active(|s| s.bg(style::press()).text_color(style::text()))
            .on_click(move |_: &ClickEvent, _, cx| decline(cx))
            .child("No thanks");

        let card = div()
            .id("banner-offer")
            .relative()
            .debug_selector(|| "banner-offer".into())
            .children(maybe_target(|| "banner-offer"))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap_y(style::space::S8)
            .gap_x(style::space::S10)
            .min_h(style::r(42.))
            .pl(style::space::S14)
            .pr(style::space::S8)
            .py(style::space::S7)
            .border_1()
            .border_color(style::border())
            .rounded(style::radius::R10)
            .bg(style::panel())
            .ty(style::ty::UI)
            .text_color(style::text2())
            // Never take focus or move the composer's caret.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .child(
                div()
                    .flex_grow(1.)
                    .flex_shrink(1.)
                    .flex_basis(style::r(260.))
                    .min_w_0()
                    .flex()
                    .items_start()
                    .gap(style::space::S10)
                    .child(
                        div()
                            .flex_none()
                            .h(style::ty::UI.line)
                            .flex()
                            .items_center()
                            .child(beside_text(
                                icon(Icon::Bell, style::icon::I14).text_color(style::muted()),
                                style::ty::UI,
                                cx,
                            )),
                    )
                    .child(div().flex_1().min_w_0().child(SharedString::from(text))),
            )
            .when(!offer.asking, |d| {
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(style::space::S6)
                        .child(turn_on)
                        .child(no_thanks),
                )
            });

        if landing.is_some() {
            window.request_animation_frame();
        }
        Some(
            dock_row()
                .child(
                    div()
                        .when_some(landing, |d, t| {
                            // Offset, not margin: the card's height never animates.
                            d.relative()
                                .top(px(style::motion::LAND_RISE * (1. - t)))
                                .opacity(t)
                        })
                        .child(card),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_duration_formats_naturally() {
        assert_eq!(format_wait(0), None);
        assert_eq!(format_wait(999), None);
        assert_eq!(format_wait(1_000).as_deref(), Some("1 second"));
        assert_eq!(format_wait(42_000).as_deref(), Some("42 seconds"));
        assert_eq!(format_wait(60_000).as_deref(), Some("1 minute"));
        assert_eq!(format_wait(360_000).as_deref(), Some("6 minutes"));
        assert_eq!(format_wait(3_600_000).as_deref(), Some("1 hour"));
        assert_eq!(format_wait(4_500_000).as_deref(), Some("1 hour 15 minutes"));
        assert_eq!(format_wait(7_200_000).as_deref(), Some("2 hours"));
    }

    #[test]
    fn offer_copy_uses_agent_name_and_real_wait() {
        assert_eq!(
            offer_text(Harness::Claude, &OfferCause::Finished, false, 0),
            "Claude finished while you were away. Show a notification next time?"
        );
        assert_eq!(
            offer_text(
                Harness::Claude,
                &OfferCause::Waited {
                    since_ms: 1_000,
                    waited_ms: Some(360_000),
                },
                false,
                500_000,
            ),
            "Claude waited 6 minutes for that answer. Show a notification next time?"
        );
        assert_eq!(
            offer_text(Harness::Codex, &OfferCause::NeededYou, false, 0),
            "Codex needed you while you were away. Show a notification next time?"
        );
        assert_eq!(
            offer_text(Harness::Claude, &OfferCause::Finished, true, 0),
            "Choose Allow in the macOS message at the top right."
        );
    }

    #[gpui::test]
    fn hidden_behind_approval_and_keeps_composer_focus_and_draft(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        use crate::chat::{
            find,
            tests::{approval, asked, live, serve_live, session, text},
        };
        use gpui::{Focusable as _, Modifiers};

        static ACCEPTS: AtomicUsize = AtomicUsize::new(0);
        static DECLINES: AtomicUsize = AtomicUsize::new(0);
        static FROZEN_MS: AtomicU64 = AtomicU64::new(0);

        ACCEPTS.store(0, Ordering::SeqCst);
        DECLINES.store(0, Ordering::SeqCst);
        FROZEN_MS.store(0, Ordering::SeqCst);

        let mut snapshot = live(1, "");
        snapshot.state.open_requests = vec![approval("req-1", "npm test")];
        let (chat, mut cx) = asked(cx, snapshot);
        let cx = &mut cx;

        let target_session = session(1);
        let now_ms = crate::times::now_ms();
        cx.update(|_, cx| {
            cx.set_global(BannerOffer {
                offer: Some(Offer {
                    host: HostId::Local,
                    session: target_session,
                    cause: OfferCause::Waited {
                        since_ms: now_ms - 360_000,
                        waited_ms: None,
                    },
                    asking: false,
                }),
                accept: |_| {
                    ACCEPTS.fetch_add(1, Ordering::SeqCst);
                },
                decline: |_| {
                    DECLINES.fetch_add(1, Ordering::SeqCst);
                },
                freeze_wait: |_, _, ms, _| {
                    FROZEN_MS.store(ms.max(1), Ordering::SeqCst);
                },
            });
        });
        find::tests::frames(cx);

        // Type a draft and put the caret in the middle while composer has focus.
        let editor_focus = chat.read_with(cx, |chat, cx| chat.editor.focus_handle(cx));
        cx.update(|window, cx| window.focus(&editor_focus, cx));
        cx.simulate_input("keep this draft");
        cx.simulate_keystrokes("left left left left left");
        let caret_before = chat.read_with(cx, |chat, cx| chat.editor.read(cx).selected_range());
        assert_eq!(text(&chat, cx), "keep this draft");
        assert_eq!(caret_before, 10..10);

        // Hidden while an approval request is open.
        assert!(
            cx.debug_bounds("banner-offer").is_none(),
            "offer must stay hidden while approval is open"
        );

        // Close the approval: the offer takes its place and freezes the wait.
        serve_live(cx, vec![(1, live(1, "keep this draft"))], 1);
        find::tests::frames(cx);
        assert!(
            FROZEN_MS.load(Ordering::SeqCst) > 0,
            "wait duration should freeze once approval closes"
        );
        let card = cx
            .debug_bounds("banner-offer")
            .expect("offer appears once approval closes");

        // Clicking the card body keeps focus, caret, and draft in the composer.
        cx.simulate_click(
            card.origin + gpui::point(px(12.), px(12.)),
            Modifiers::none(),
        );
        find::tests::frames(cx);
        assert_eq!(cx.update(|w, cx| w.focused(cx)), Some(editor_focus.clone()));
        assert_eq!(text(&chat, cx), "keep this draft");
        assert_eq!(
            chat.read_with(cx, |chat, cx| chat.editor.read(cx).selected_range()),
            caret_before
        );

        // Clicking Turn on fires the hook and keeps composer focus, caret, and draft.
        let turn_on = cx.debug_bounds("banner-offer-turn-on").unwrap().center();
        cx.simulate_click(turn_on, Modifiers::none());
        find::tests::frames(cx);
        assert_eq!(ACCEPTS.load(Ordering::SeqCst), 1);
        assert_eq!(cx.update(|w, cx| w.focused(cx)), Some(editor_focus.clone()));
        assert_eq!(text(&chat, cx), "keep this draft");
        assert_eq!(
            chat.read_with(cx, |chat, cx| chat.editor.read(cx).selected_range()),
            caret_before
        );

        // Clicking No thanks fires the hook and keeps composer focus, caret, and draft.
        let no_thanks = cx.debug_bounds("banner-offer-no-thanks").unwrap().center();
        cx.simulate_click(no_thanks, Modifiers::none());
        find::tests::frames(cx);
        assert_eq!(DECLINES.load(Ordering::SeqCst), 1);
        assert_eq!(cx.update(|w, cx| w.focused(cx)), Some(editor_focus));
        assert_eq!(text(&chat, cx), "keep this draft");
        assert_eq!(
            chat.read_with(cx, |chat, cx| chat.editor.read(cx).selected_range()),
            caret_before
        );

        // A click whose press starts during the landing animation and whose
        // release lands after it finishes must still fire.
        chat.read_with(cx, |chat, _| {
            chat.banner_offer_landed.set(Some(Instant::now()));
        });
        cx.run_until_parked_with_frame();
        let turn_on = cx.debug_bounds("banner-offer-turn-on").unwrap().center();
        cx.simulate_mouse_down(turn_on, MouseButton::Left, Modifiers::none());
        chat.read_with(cx, |chat, _| {
            chat.banner_offer_landed
                .set(Some(Instant::now() - style::motion::LAND));
        });
        cx.run_until_parked_with_frame();
        cx.simulate_mouse_up(turn_on, MouseButton::Left, Modifiers::none());
        find::tests::frames(cx);
        assert_eq!(ACCEPTS.load(Ordering::SeqCst), 2);
    }
}
