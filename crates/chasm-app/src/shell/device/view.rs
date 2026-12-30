//! Drawing the pane. The device's outline, the toolbar over it and the line
//! on who has control under it keep their places whatever the device is at.

use std::time::Instant;

use chasm_device_protocol::{
    Actor, Button, Capabilities, Features, Fold, Orientation, Point as DevicePoint,
};
use chasm_protocol::DeviceFeature;
use chasm_ui::menu::{Leads, MenuItem, MenuPanel, MenuTrigger as _, anchored_menu, menu_panel};
use chasm_ui::tip::Beside as _;
use gpui::{
    Anchor, Bounds, ClickEvent, Context, Div, FontWeight, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PinchEvent, Pixels, Render, Rgba, ScrollDelta, ScrollEvent,
    SharedString, Stateful, Window, canvas, div, fill, point, prelude::*, px, size,
};

use super::fitting::Fitting;
use super::follow::{self, Say};
use super::geometry::Placed;
use super::gesture;
use super::lease::{Card, Clock, Offer, Tone};
use super::marks;
use super::phase::Phase;
use super::rim::{self, Rim};
use super::text::{DeviceInput, byte_offset};
use super::timeline::Room;
use super::way::Says;
use super::{DeviceEvent, DevicePane, KEY_CONTEXT, Leave, Menu, Shot};
use crate::chat::ui;
use crate::dev_control::maybe_target;
use crate::icons::{Icon, icon};
use crate::prefix::Cmd;
use crate::style::{self, Typed as _};

/// The least space around the device, in design pixels.
const MARGIN: f32 = 12.;
/// The control line's height, in design pixels.
const STRIP: f32 = 34.;
/// A line of controls under the device.
pub(super) fn strip_row() -> Div {
    div()
        .flex_none()
        .h(style::r(STRIP))
        .px(style::space::S10)
        .flex()
        .items_center()
        .gap(style::space::S8)
        .border_t_1()
        .border_color(style::border())
        .bg(style::panel())
        .ty(style::ty::LABEL)
}

/// The same in a pane with little room across.
fn tight_row(row: Div) -> Div {
    row.px(style::space::S8).gap(style::space::S6)
}

/// The ring around the frame that says who has control.
const RING: Pixels = px(2.);
/// The narrowest and the widest that a card over the device is held to.
const CARD: (Pixels, Pixels) = (px(150.), px(260.));
/// The least room the device's name keeps in the toolbar.
const MODEL: f32 = 72.;
/// The width that the way back to the chat needs in the control strip.
const LEAVE: f32 = 42.;
/// How far a notch of a wheel scrolls, in the device's points.
const NOTCH: f32 = 32.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pick {
    Press(Button),
    Turn(Orientation),
    Fold(Fold),
    Inspect,
    LookBack,
    AddScreenshot,
    CopyScreenshot,
    /// Goes to another menu in this one's place.
    Menu(Menu),
}

/// The features `off` on the device, by what they are and the name that
/// keeps them.
fn off_items(off: &[DeviceFeature]) -> Vec<MenuItem<Pick>> {
    let back = MenuItem::action("Turned off to save memory", Pick::Menu(Menu::More))
        .icon(Icon::ChevronLeft.path(), 14.)
        .leads(Leads::Back);
    let keep = MenuItem::heading("To turn one on, list its name under devices.keep in .chasm.yaml");
    let feature = |f: &DeviceFeature| {
        MenuItem::action(crate::fmt::capitalised(&f.what), Pick::Menu(Menu::Off))
            .detail(f.name.clone())
            .enabled(false)
    };
    [back, MenuItem::separator(), keep]
        .into_iter()
        .chain(off.iter().map(feature))
        .collect()
}

/// The menu of `able` with all the toolbar has, which hides what a narrow
/// pane has no room for, and more, and the way to what is `off`.
pub(super) fn menu_items(
    able: Option<&Capabilities>,
    is_android: bool,
    android_buttons: bool,
    past: bool,
    turned: Orientation,
    fold: Option<Fold>,
    off: &[DeviceFeature],
) -> Vec<MenuItem<Pick>> {
    use chasm_device_protocol::Availability::Available;
    let buttons = able.is_some_and(|c| c.buttons == Available);
    let rotation = able.is_some_and(|c| c.rotation == Available);
    let can_fold = able.is_some_and(|c| c.fold == Available);
    let shots = able.is_some_and(|c| c.screenshots == Available);
    let item = |label: &'static str, pick, enabled| MenuItem {
        enabled,
        ..MenuItem::action(label, pick)
    };
    let mut items = vec![
        item("Inspect", Pick::Inspect, able.is_some()),
        item("Look back", Pick::LookBack, past),
        MenuItem::separator(),
        item("Add screenshot to chat", Pick::AddScreenshot, shots),
        item("Copy screenshot", Pick::CopyScreenshot, shots),
        MenuItem::separator(),
        MenuItem::heading("Press"),
    ];
    if is_android {
        items.extend([
            item(
                "Back",
                Pick::Press(Button::Back),
                buttons && android_buttons,
            ),
            item("Home", Pick::Press(Button::Home), buttons),
            item(
                "Recents",
                Pick::Press(Button::Recents),
                buttons && android_buttons,
            ),
            item("Power button", Pick::Press(Button::Lock), buttons),
            item("Volume up", Pick::Press(Button::VolumeUp), buttons),
            item("Volume down", Pick::Press(Button::VolumeDown), buttons),
        ]);
    } else {
        items.extend(
            [
                ("Home", Button::Home),
                ("Side button", Button::Lock),
                ("Volume up", Button::VolumeUp),
                ("Volume down", Button::VolumeDown),
            ]
            .map(|(label, button)| item(label, Pick::Press(button), buttons)),
        );
    }
    if !is_android {
        // One key, which the device takes as either.
        items.push(MenuItem::separator());
        items.push(item(
            "Show or hide keyboard",
            Pick::Press(Button::Keyboard),
            buttons,
        ));
    }
    items.push(MenuItem::separator());
    items.push(MenuItem::heading("Rotate"));
    items.extend(
        [
            ("Portrait", Orientation::Portrait),
            ("Landscape left", Orientation::LandscapeLeft),
            ("Landscape right", Orientation::LandscapeRight),
            ("Upside down", Orientation::PortraitUpsideDown),
        ]
        .map(|(label, to)| MenuItem {
            checked: able.is_some() && to == turned,
            ..item(label, Pick::Turn(to), rotation)
        }),
    );
    if can_fold {
        items.push(MenuItem::separator());
        let (label, to) = match fold {
            Some(Fold::Open) => ("Fold", Fold::Closed),
            _ => ("Unfold", Fold::Open),
        };
        items.push(item(label, Pick::Fold(to), true));
    }
    if !off.is_empty() {
        items.push(MenuItem::separator());
        items.push(
            MenuItem::action("Features turned off", Pick::Menu(Menu::Off))
                .detail(off.len().to_string())
                .leads(Leads::In),
        );
    }
    items
}

/// Who has the device, as the pane tells it.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Control {
    Nobody,
    User,
    Agent { name: SharedString },
}

impl Control {
    fn color(&self) -> Option<Rgba> {
        match self {
            Control::Nobody => None,
            Control::User => Some(style::run()),
            Control::Agent { .. } => Some(style::accent()),
        }
    }
}

impl DevicePane {
    pub(super) fn who(&self) -> Control {
        match self.control() {
            None => Control::Nobody,
            Some(Actor::User) => Control::User,
            Some(Actor::Agent { .. }) => Control::Agent {
                name: self.agent.clone().unwrap_or_else(|| "An agent".into()),
            },
        }
    }

    /// Where a press in the window is on the device, if it is on it.
    fn pressed_at(&self, at: gpui::Point<Pixels>) -> Option<(DevicePoint, Placed)> {
        let placed = self.placed.get().filter(|_| self.phase().is_live())?;
        (placed.body().contains(&at)).then(|| (placed.to_device(at), placed))
    }

    fn touch_works(&mut self, cx: &mut Context<Self>) -> bool {
        match self.capability(|c| &c.touch) {
            Ok(()) => true,
            Err(why) => {
                self.complain(why, cx);
                false
            }
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.inspecting() {
            // The click that brings the window forward chooses nothing.
            if !event.first_mouse {
                self.inspect_press(event.position, window, cx);
            }
            return;
        }
        window.focus(&self.focus, cx);
        // The click that brings the window forward isn't one on the device,
        // which would take it from an agent.
        if event.first_mouse {
            return;
        }
        let pressed = self.pressed_at(event.position);
        if pressed.is_some() && self.is_locked() {
            return self.press_button(Button::Home, cx);
        }
        if let Some((at, placed)) = pressed
            && self.touch_works(cx)
        {
            self.gestures.press(at, event.modifiers.alt, placed.shape);
            self.send_gestures();
        }
    }

    fn mouse_moved(&mut self, at: gpui::Point<Pixels>) {
        if let Some(placed) = self.placed.get() {
            self.gestures.drag(placed.to_device(at), placed.shape);
            self.send_gestures();
        }
    }

    fn mouse_up(&mut self) {
        self.gestures.release();
        self.send_gestures();
    }

    fn scrolled(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let phase = gesture::Phase::from(event.touch_phase);
        let placed = self.placed.get().filter(|_| self.phase().is_live());
        let Some(placed) = placed else { return };
        // The end of a scroll counts wherever the pointer is by then.
        if phase != gesture::Phase::Ended && !placed.body().contains(&event.position) {
            return;
        }
        cx.stop_propagation();
        let (delta, notched) = match event.delta {
            ScrollDelta::Pixels(d) => (
                DevicePoint::new(f32::from(d.x) / placed.scale, f32::from(d.y) / placed.scale),
                false,
            ),
            ScrollDelta::Lines(d) | ScrollDelta::Pages(d) => {
                (DevicePoint::new(d.x * NOTCH, d.y * NOTCH), true)
            }
        };
        if delta != DevicePoint::default() && !self.touch_works(cx) {
            return;
        }
        let at = placed.to_device(event.position);
        self.gestures
            .scroll(at, delta, phase, notched, Instant::now(), placed.shape);
        self.send_gestures();
        self.drive_wheel(cx);
    }

    fn pinched(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        let phase = event.phase.into();
        let placed = self.placed.get().filter(|_| self.phase().is_live());
        let Some(placed) = placed else { return };
        cx.stop_propagation();
        if event.delta != 0. && !self.touch_works(cx) {
            return;
        }
        let at = placed.to_device(event.position);
        self.gestures.pinch(at, event.delta, phase, placed.shape);
        self.send_gestures();
    }

    fn pick(&mut self, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        match pick {
            Pick::Press(button) => self.press_button(button, cx),
            Pick::Turn(to) => self.rotate(to, cx),
            Pick::Fold(to) => self.fold(to, cx),
            Pick::Inspect => self.toggle_inspecting(window, cx),
            Pick::LookBack => self.toggle_looking_back(cx),
            Pick::AddScreenshot => self.screenshot(Shot::Attach(self.chat_id()), cx),
            Pick::CopyScreenshot => self.screenshot(Shot::Copy, cx),
            Pick::Menu(menu) => self.menu = Some(menu),
        }
    }

    fn toolbar(&self, live: bool, cx: &Context<Self>) -> Div {
        let (model, system) = self.shown_kind();
        // All of it is there from the start of a device to its end, as it is
        // laid out for one that can be used.
        let there = self.lease.card().is_none_or(Card::moves);
        let tone = self.lease.card().map(|card| card.tone);
        let runs = there || tone == Some(Tone::Runs);
        // What was done on a device is there after it too, and its button
        // then joins those that are left.
        let past = !there && self.has_past();
        let button = |id, glyph, label: &'static str| {
            ui::icon_button(id, glyph, live)
                .tooltip_beside(move |_, cx| crate::tooltip::text(label, cx))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(style::space::S6)
            .h(style::r(crate::tabs::HEIGHT))
            .pl(style::space::S10)
            .pr(style::space::S8)
            .pt(px(1.))
            .border_b_1()
            .border_color(style::border())
            .bg(style::panel())
            .ty(style::ty::LABEL)
            .child(icon(Icon::Device, style::icon::I14).text_color(style::muted()))
            .child(
                div()
                    .flex_1()
                    .min_w(style::r(MODEL))
                    // What doesn't fit whole beside the model wraps out of
                    // sight.
                    .h(style::ty::LABEL.line)
                    .flex()
                    .flex_wrap()
                    .gap_x(style::space::S6)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .max_w_full()
                            .truncate()
                            .text_color(style::text())
                            .child(model),
                    )
                    .child(div().text_color(style::faint()).child(system)),
            )
            .children(there.then(|| {
                // Where the pane is narrow the last of these wrap out of
                // sight; the menu has them too.
                div()
                    .min_w_0()
                    .h(style::height::H24)
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap_x(style::space::S2)
                    .overflow_hidden()
                    .child(self.inspect_button(cx))
                    .child(
                        button("device-shot", Icon::Camera, "Add a screenshot to the chat").when(
                            live,
                            |b| {
                                b.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.screenshot(Shot::Attach(this.chat_id()), cx)
                                }))
                            },
                        ),
                    )
                    .child(self.look_back_button(cx))
                    .children(self.has_android_buttons().then(|| {
                        let enabled = live && self.features.contains(Features::ANDROID_BUTTONS);
                        ui::icon_button("device-back", Icon::ChevronLeft, enabled)
                            .tooltip_beside(|_, cx| crate::tooltip::text("Go back", cx))
                            .when(enabled, |b| {
                                b.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.press_button(Button::Back, cx)
                                }))
                            })
                    }))
                    .child(
                        button("device-home", Icon::Home, "Go to the home screen").when(
                            live,
                            |b| {
                                b.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.press_button(Button::Home, cx)
                                }))
                            },
                        ),
                    )
                    .children(self.has_android_buttons().then(|| {
                        let enabled = live && self.features.contains(Features::ANDROID_BUTTONS);
                        ui::icon_button("device-recents", Icon::Square, enabled)
                            .tooltip_beside(|_, cx| crate::tooltip::text("Recent apps", cx))
                            .when(enabled, |b| {
                                b.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.press_button(Button::Recents, cx)
                                }))
                            })
                    }))
            }))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(style::space::S2)
                    .children(there.then(|| self.more(live, cx).mr(style::space::S6)))
                    .children(past.then(|| self.look_back_button(cx)))
                    .children(runs.then(|| {
                        ui::icon_button(
                            "device-shut-down",
                            Icon::Power,
                            tone != Some(Tone::Closing),
                        )
                        .tooltip_beside(|_, cx| {
                            crate::tooltip::command(
                                "Close the device to free its memory. Its apps stay",
                                Cmd::CloseDevice,
                                cx,
                            )
                        })
                        .on_click(cx.listener(
                            |_, _: &ClickEvent, _, cx| cx.emit(DeviceEvent::Take(Offer::Close)),
                        ))
                    }))
                    .child(self.maximise(cx))
                    .child(
                        ui::icon_button("device-hide", Icon::X, true)
                            .tooltip_beside(move |_, cx| {
                                let label = match runs {
                                    true => format!(
                                        "Hide. The device closes after {}",
                                        super::lease::unused_for()
                                    ),
                                    false => "Hide".to_owned(),
                                };
                                crate::tooltip::command(label, Cmd::ToggleDevice, cx)
                            })
                            .on_click(
                                cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(DeviceEvent::Hide)),
                            ),
                    ),
            )
    }

    fn maximise(&self, cx: &Context<Self>) -> Stateful<Div> {
        let max = self.maximised;
        // An id each, so neither shows the other's tooltip.
        let (id, glyph, label) = match max {
            true => ("device-restore", Icon::Restore, "Back beside the chat"),
            false => ("device-maximise", Icon::Maximise, "Maximise over the chat"),
        };
        ui::icon_button(id, glyph, true)
            .tooltip_beside(move |_, cx| {
                crate::tooltip::any_command(label, &[Cmd::MaximiseBrowser, Cmd::ToggleZoom], cx)
            })
            .on_click(
                cx.listener(move |_, _: &ClickEvent, _, cx| cx.emit(DeviceEvent::Maximise(!max))),
            )
    }

    /// The menu of the button `owner`. It is closed, and the pane has the
    /// keys again, by the time a choice is picked, which can open another.
    pub(super) fn menu<A: Clone + 'static>(
        owner: &'static str,
        items: &[MenuItem<A>],
        close: fn(&mut Self),
        pick: fn(&mut Self, A, &mut Window, &mut Context<Self>),
        cx: &Context<Self>,
    ) -> MenuPanel<A> {
        let (picks, dismisses) = (cx.weak_entity(), cx.weak_entity());
        menu_panel(
            items,
            move |choice, window, cx| {
                let _ = picks.update(cx, |this, cx| {
                    close(this);
                    window.focus(&this.focus, cx);
                    pick(this, choice, window, cx);
                    cx.notify();
                });
            },
            move |_, cx| {
                let _ = dismisses.update(cx, |this, cx| {
                    close(this);
                    cx.notify();
                });
            },
        )
        .owner(owner)
    }

    fn more(&self, live: bool, cx: &Context<Self>) -> Div {
        const OWNER: &str = "device-more";
        let menu = self.menu.filter(|_| live).map(|menu| {
            let able = self.state.as_ref().map(|s| &s.capabilities);
            let off = &self.told.off;
            let items = match menu {
                Menu::More => menu_items(
                    able,
                    self.is_android(),
                    self.features.contains(Features::ANDROID_BUTTONS),
                    self.has_past(),
                    self.orientation(),
                    self.fold_state(),
                    off,
                ),
                Menu::Off => off_items(off),
            };
            anchored_menu(Self::menu(OWNER, &items, |p| p.menu = None, Self::pick, cx))
                .anchor(Anchor::TopRight)
                .offset_y(style::r(4.))
        });
        div()
            .relative()
            .flex_none()
            .child(
                ui::icon_button(OWNER, Icon::More, live)
                    .tooltip_beside(|_, cx| crate::tooltip::text("More", cx))
                    .when(live, |b| {
                        b.on_menu_click(
                            OWNER,
                            cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.menu = match this.menu {
                                    Some(_) => None,
                                    None => Some(Menu::More),
                                };
                                cx.notify();
                            }),
                        )
                    }),
            )
            .children(menu.map(|menu| div().absolute().bottom_0().right_0().child(menu)))
    }

    /// Who has control, what that means for the other, and how to give it
    /// up. It is there in every state, so nothing moves as control does.
    fn strip(&self, phase: &Phase, focused: bool, cx: &Context<Self>) -> Div {
        let calm = self.is_calm(phase);
        if !calm && let Some(says) = self.way_says(phase) {
            return self.way_strip(says, cx);
        }
        if let Some(ask) = self.ask_strip(phase, focused, cx) {
            return ask;
        }
        let live = phase.is_live() || calm;
        let had = self.way.had.clone().filter(|_| calm);
        let who = had.unwrap_or_else(|| self.who());
        let (name, does, aside) = match &who {
            _ if !live => (SharedString::default(), "", ""),
            Control::Nobody => (SharedString::default(), "Click the screen to use it", ""),
            Control::User => ("You have control".into(), "", "Agents wait"),
            Control::Agent { name } => (name.clone(), "has control", "Click to take over"),
        };
        let color = who.color().unwrap_or_else(style::faint);
        let (user, nobody) = (who == Control::User, who == Control::Nobody);
        let agent = live && matches!(who, Control::Agent { .. });
        let line = style::ty::LABEL.line;
        let said = self.following.says().filter(|_| agent);
        // In a narrow pane it is cut short.
        let full = match who {
            Control::Nobody => "Nobody is using the device. Click the screen to use it".to_owned(),
            Control::User => format!("{name}. {aside}"),
            Control::Agent { .. } => match said {
                Some(said) => format!("{name}: {}. {aside}", said.whole()),
                None => format!("{name} {does}. {aside}"),
            },
        };
        let room = self.timeline.room.get();
        let tight = room == Room::Tight;
        // Told in place of who has control, which the dot and the ring round
        // the device show too.
        let who_says = full.clone();
        let crash = (self.timeline.fresh_crash())
            .filter(|_| live)
            .and_then(|m| Some((m.crashed()?.clone(), m.crash()?)));
        let crashed = crash.is_some();
        let hands_back = self.leaving_hands_back();
        let (way_out, leaves) = match hands_back {
            true => (
                " ⇧Esc hands it back and goes to the chat.",
                "Hand back and go to the chat",
            ),
            false => (" ⇧Esc goes back to the chat.", "Back to the chat"),
        };
        let way_out = if focused { way_out } else { "" };
        // How to take over goes before how to leave.
        let leave = (focused && live && !agent).then(|| {
            div()
                .id("device-leave")
                .flex_none()
                .cursor_pointer()
                .child(ui::kbd("⇧esc", ui::Cap::Outline))
                .tooltip_beside(move |_, cx| crate::tooltip::text(leaves, cx))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.leave(cx)))
        });
        let control = div()
            .id("device-control")
            .flex_1()
            .min_w_0()
            .h(line)
            .tooltip_beside(move |_, cx| crate::tooltip::text(format!("{full}.{way_out}"), cx))
            .flex()
            .gap_x(style::space::S8)
            .overflow_hidden()
            .whitespace_nowrap();
        // Its word gives way too: the dot is plain by itself. What an agent
        // does needs more room than who has control.
        let brief = crashed
            || match agent {
                true => room < Room::Wider && !self.tells_of_a_halt(),
                false => tight || user && room == Room::Narrow,
            };
        strip_row()
            .debug_selector(|| "device-strip".into())
            .when(tight, tight_row)
            .when_some(who.color().filter(|_| live), |strip, color| {
                strip.bg(style::mix(color, 0.08, style::panel()))
            })
            // It keeps its place while it has nothing to say, unseen.
            .when(!live, |strip| {
                strip.bg(style::bg()).border_color(style::bg())
            })
            .ty(style::ty::LABEL)
            .when(live, |strip| {
                strip
                    .children((!nobody).then(|| ui::halo_dot(color)))
                    .child(if let Some((app, full)) = crash {
                        let full = match nobody {
                            true => full,
                            false => format!("{full}. {who_says}").into(),
                        };
                        div()
                            .id("device-crashed")
                            .debug_selector(|| "device-crashed".into())
                            .flex_1()
                            .min_w_0()
                            .h(line)
                            .tooltip_beside(move |_, cx| crate::tooltip::text(full.clone(), cx))
                            // Beside "Hand back" the narrowest pane has room
                            // only for the button, which says it too.
                            .when(!(tight && user), |words| {
                                let says = vec![
                                    format!("{app} crashed"),
                                    "App crashed".to_owned(),
                                    "Crashed".to_owned(),
                                ];
                                words.child(first_that_fits(says, style::fail(), String::new()))
                            })
                    } else if agent {
                        // What it does counts for more than who it is, which
                        // the ring tells too, and than how to take over. The
                        // pane's width decides, not what is said just now, so
                        // that nothing moves from one action to the next.
                        let named = said.is_none() || room >= Room::Whole;
                        let aside = (said.is_none() || room >= Room::Ample).then_some(aside);
                        control
                            // With nothing to say of the agent, how to take
                            // over wraps out of sight where it doesn't fit.
                            .when(said.is_none(), |control| control.flex_wrap())
                            .child(
                                div()
                                    .debug_selector(|| "device-says".into())
                                    .map(|says| match said {
                                        Some(_) => says.flex_1().min_w_0(),
                                        None => says.flex_grow(1.).max_w_full(),
                                    })
                                    .flex()
                                    .gap(style::space::S8)
                                    .children(named.then(|| {
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .gap(style::space::S4)
                                            .text_color(style::text())
                                            .when(said.is_some(), |name| {
                                                name.flex_none().max_w(gpui::relative(0.25))
                                            })
                                            .child(div().min_w_0().truncate().child(name))
                                            .children(
                                                (said.is_none())
                                                    .then(|| div().flex_none().child(does)),
                                            )
                                    }))
                                    .children(said.map(say)),
                            )
                            .children(aside.map(|aside| {
                                div()
                                    .debug_selector(|| "device-take-over".into())
                                    .flex_none()
                                    .text_color(style::muted())
                                    .child(aside)
                            }))
                    } else {
                        // One line of a wrapping row: where the pane is narrow,
                        // all but who has control wraps out of sight.
                        control
                            .flex_wrap()
                            .child(
                                div()
                                    .max_w_full()
                                    .flex()
                                    .gap(style::space::S4)
                                    .text_color(if nobody {
                                        style::text2()
                                    } else {
                                        style::text()
                                    })
                                    .child(match nobody {
                                        true => div().flex_none().child(does),
                                        false => div().min_w_0().truncate().child(name),
                                    }),
                            )
                            .child(
                                div()
                                    .flex_grow(1.)
                                    .flex_basis(style::r(LEAVE))
                                    .min_w_0()
                                    .h(line)
                                    .flex()
                                    .items_center()
                                    .gap(style::space::S8)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .h(line)
                                            .flex()
                                            .flex_wrap()
                                            .overflow_hidden()
                                            // Holds the line, so that what
                                            // doesn't fit leaves it whole.
                                            .child(div().w(px(1.)).h(line))
                                            .child(div().text_color(style::muted()).child(aside)),
                                    )
                                    .children(leave),
                            )
                    })
            })
            .when(!live, |strip| strip.child(div().flex_1()))
            .when(crashed, |strip| {
                // "Hand back" stands beside it.
                let label = match room {
                    Room::Narrow if !user => "See what happened",
                    Room::Tight if user => "See crash",
                    Room::Tight | Room::Narrow => "See why",
                    _ => "See what happened",
                };
                strip.child(
                    ui::small_button("device-see-crash", label, ui::Tone::Secondary, true)
                        .tooltip_beside(|_, cx| {
                            crate::tooltip::text("Look back at the crash and what led to it", cx)
                        })
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            this.look_at_crash(cx)
                        })),
                )
            })
            .when(user && live, |strip| {
                strip.child(
                    ui::small_button("device-hand-back", "Hand back", ui::Tone::Secondary, true)
                        .tooltip_beside(|_, cx| {
                            crate::tooltip::text("Let agents use the device again", cx)
                        })
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.hand_back(cx))),
                )
            })
            .child(self.recording_place(brief, cx))
    }

    /// The same line of a device on its way to being used, or to being off.
    fn way_strip(&self, Says { says, time, cancel }: Says, cx: &Context<Self>) -> Div {
        let full = says.clone();
        strip_row()
            .debug_selector(|| "device-strip".into())
            .child(
                div()
                    .id("device-way")
                    .debug_selector(|| "device-way".into())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(style::text2())
                    .when(!full.is_empty(), |line| {
                        line.tooltip_beside(move |_, cx| crate::tooltip::text(full.clone(), cx))
                    })
                    .child(says),
            )
            .children(time.map(|time| {
                div()
                    .debug_selector(|| "device-clock".into())
                    .flex_none()
                    .text_color(style::muted())
                    .child(time)
            }))
            .children(cancel.map(|offer| {
                ui::small_button(offer.id(), offer.label(), ui::Tone::Secondary, true).on_click(
                    cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(DeviceEvent::Take(offer.clone()))
                    }),
                )
            }))
    }

    /// What the device's screen shows on the way, until its own first picture
    /// covers it: a spinner in the middle, where iOS has its own as it
    /// starts, and under it what there is to know of a wait that is long.
    fn underway(&self, phase: &Phase, cx: &Context<Self>) -> Option<Div> {
        /// About as large as iOS's own.
        const MARK: f32 = 16.;
        let Phase::Coming(card) = phase else {
            return None;
        };
        let left = 1. - self.faded_in(cx);
        if left <= 0. {
            return None;
        }
        let across = style::r(MARK);
        let mark = match card.tone {
            Tone::Waiting => icon(Icon::Clock, across)
                .text_color(style::wait())
                .into_any_element(),
            _ => ui::spinner(across, on_black(0.75)),
        };
        let clock = (card.clock.filter(|clock| matches!(clock, Clock::Until(_))))
            .and_then(|clock| clock.says(crate::sidebar::now_ms()));
        let offers: Vec<_> = (card.offers.iter())
            .filter(|offer| **offer != Offer::Cancel)
            .map(|offer| self.offer(offer, ui::Tone::Secondary, cx))
            .collect();
        let room = self.card_room();
        let more = (card.hint.is_some() || clock.is_some()).then(|| {
            div()
                .absolute()
                .top(style::r(MARK + 12.))
                .left(px(-f32::from(room) / 2.))
                .ml(style::r(MARK / 2.))
                .w(room)
                .flex()
                .flex_col()
                .items_center()
                .gap(style::space::S6)
                .text_center()
                .ty(style::ty::LABEL)
                .children(clock.map(|clock| div().text_color(on_black(0.85)).child(clock)))
                .children(
                    (card.hint.clone()).map(|hint| div().text_color(on_black(0.65)).child(hint)),
                )
                .children((!offers.is_empty()).then(|| {
                    div()
                        .pt(style::space::S6)
                        .max_w_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(style::space::S6)
                        .children(offers)
                }))
        });
        Some(
            div()
                .debug_selector(|| "device-underway".into())
                .relative()
                .size(across)
                .opacity(left)
                .child(mark)
                .children(more),
        )
    }

    /// How wide what is said over the device's screen may be: inside its
    /// frame, unless that leaves too little to read.
    fn card_room(&self) -> Pixels {
        self.placed.get().map_or(CARD.1, |placed| {
            let inside = placed.screen.size.width - px(16.);
            inside.clamp(CARD.0, CARD.1)
        })
    }

    /// The button of an offer over the device's screen.
    fn offer(&self, offer: &Offer, tone: ui::Tone, cx: &Context<Self>) -> Stateful<Div> {
        let (id, take) = (offer.id(), offer.clone());
        let shown = id.clone();
        ui::button(id.clone(), "", tone, true)
            .relative()
            .flex_shrink(1.)
            .max_w_full()
            // A worktree's name can be longer than the screen is wide.
            .child(div().min_w_0().truncate().child(offer.label()))
            .debug_selector(move || shown.to_string())
            .children(maybe_target(|| id))
            // The screen under it would take the keyboard.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                cx.emit(DeviceEvent::Take(take.clone()))
            }))
    }

    /// The line under the device while an agent asks for the control the user
    /// has: who asks and why, and the answers. It takes the place of the line
    /// that says who has control, so that the device neither moves nor is
    /// covered while the user is at work on it.
    fn ask_strip(&self, phase: &Phase, focused: bool, cx: &Context<Self>) -> Option<Div> {
        let ask = self.told.ask.as_ref()?;
        if !phase.is_live() || self.who() != Control::User {
            return None;
        }
        let name = self.asks.clone().unwrap_or_else(|| "An agent".into());
        let why = sentence(&ask.why);
        let mut full = format!("{name} asks for control. {why}");
        if focused && self.leaving_hands_back() {
            if !full.ends_with(['.', '!', '?', '…']) {
                full.push('.');
            }
            full.push_str(" ⇧Esc hands it over and goes to the chat.");
        }
        let says = vec![
            format!("{name} asks for control"),
            "Agent asks for control".to_owned(),
            "Asks for control".to_owned(),
            "Asks".to_owned(),
        ];
        let tight = self.timeline.room.get() == Room::Tight;
        // Its words give way to those that say who asks.
        let keep = match self.timeline.room.get() {
            Room::Tight | Room::Narrow => ui::icon_button("device-keep", Icon::X, true),
            _ => ui::small_button("device-keep", "Not now", ui::Tone::Secondary, true),
        };
        Some(
            strip_row()
                .debug_selector(|| "device-strip".into())
                .when(tight, tight_row)
                .bg(style::mix(style::wait(), 0.12, style::panel()))
                .child(ui::halo_dot(style::wait()))
                .child(
                    div()
                        .id("device-ask")
                        .debug_selector(|| "device-ask".into())
                        .flex_1()
                        .min_w_0()
                        .h(style::ty::LABEL.line)
                        .tooltip_beside(move |_, cx| crate::tooltip::text(full.clone(), cx))
                        .child(first_that_fits(says, style::text(), why)),
                )
                .child(
                    keep.tooltip_beside(|_, cx| {
                        crate::tooltip::text("Not now. You keep control", cx)
                    })
                    .on_click(
                        cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(DeviceEvent::Decline)),
                    ),
                )
                .child(
                    ui::small_button("device-hand-over", "Hand over", ui::Tone::Primary, true)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.hand_back(cx))),
                )
                .child(self.recording_place(true, cx)),
        )
    }

    /// What isn't as the user left it on a device that runs, until they have
    /// read it. The screen makes room for it, so it doesn't come while a
    /// finger is on that, and doesn't go because of one.
    fn news(&self, phase: &Phase, cx: &Context<Self>) -> Option<Div> {
        let news = self.told.news.as_ref()?;
        let still = self.newsy || !self.gestures.pressed();
        let unread = self.read.as_ref() != Some(&news.run);
        if !phase.is_live() || !unread || !still {
            return None;
        }
        // What is beside the words is in the middle of their first line.
        let beside = || {
            div()
                .flex_none()
                .h(style::ty::LABEL.line)
                .flex()
                .items_center()
        };
        let run = news.run.clone();
        let close = crate::toast::close("device-news-read")
            .debug_selector(|| "device-news-read".into())
            .relative()
            .children(maybe_target(|| "device-news-read"))
            .tooltip_beside(|_, cx| crate::tooltip::text("Dismiss", cx))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.read = Some(run.clone());
                cx.notify()
            }));
        let words = div()
            .id("device-news-words")
            .flex_1()
            .min_w_0()
            .when_some(news.next.clone(), |words, next| {
                words.tooltip_beside(move |_, cx| crate::tooltip::text(next.clone(), cx))
            })
            .child(
                div()
                    .text_color(style::text())
                    .child(together(&news.message)),
            )
            .child(div().text_color(style::muted()).child(together(&news.why)));
        Some(
            div()
                .debug_selector(|| "device-news".into())
                .flex_none()
                .px(style::space::S10)
                .py(style::space::S8)
                .flex()
                .gap(style::space::S8)
                .border_t_1()
                .border_color(style::border())
                .bg(style::panel())
                .ty(style::ty::LABEL)
                .child(beside().child(icon(Icon::Info, style::icon::I14).text_color(style::wait())))
                .child(words)
                // Its cross ends where the line under it does.
                .child(beside().mr(style::r(-5.5)).child(close)),
        )
    }

    /// What is said on the screen of a device that sleeps.
    fn locked_card(&self) -> Option<Div> {
        // An always-on screen shows a clock, over which it needs a box.
        let boxed = !self.frames.is_black();
        let (ink, mark) = match boxed {
            true => (style::text(), style::faint()),
            false => (on_black(0.6), on_black(0.45)),
        };
        self.is_locked().then(|| {
            div()
                .debug_selector(|| "device-locked".into())
                .flex()
                .items_center()
                .gap(style::space::S6)
                .ty(style::ty::LABEL)
                .text_color(ink)
                .when(boxed, |card| {
                    card.px(style::space::S12)
                        .py(style::space::S8)
                        .rounded(style::radius::R8)
                        .border_1()
                        .border_color(style::edge())
                        .bg(style::panel2())
                })
                .child(icon(Icon::Lock, style::icon::I14).text_color(mark))
                .child("Locked. Click to wake")
        })
    }

    /// What is said over the device's screen while it isn't live.
    fn card(&self, phase: &Phase, cx: &Context<Self>) -> Option<Div> {
        let card = match phase {
            Phase::Live | Phase::Coming(_) | Phase::Stale => return None,
            _ if self.is_calm(phase) => return None,
            Phase::Held(card) => card.clone(),
            Phase::Unavailable { message, detail } => Card::trouble(message.clone())
                .hint("Its apps and their data stay.")
                .detail(detail.clone().unwrap_or_default())
                .offers([Offer::Reopen]),
            Phase::Ended { message } => Card {
                message: message.clone(),
                ..Card::default()
            },
        };
        // Over a picture it is a box of its own. On a screen with nothing on
        // it, it is what the screen shows.
        let boxed = self.way_shows();
        let ink = |boxed_ink: Rgba, strength: f32| match boxed {
            true => boxed_ink,
            false => on_black(strength),
        };
        let across = if boxed {
            style::icon::I14
        } else {
            style::icon::I22
        };
        let glyph = |glyph, color| icon(glyph, across).text_color(color).into_any_element();
        let mark = match card.tone {
            Tone::Idle => glyph(Icon::Device, ink(style::faint(), 0.45)),
            Tone::Waiting | Tone::Busy | Tone::Closing => return None,
            Tone::Runs => glyph(Icon::Device, style::run()),
            Tone::Trouble => glyph(Icon::Warn, style::wait()),
        };
        // The first is what most want.
        let offers = card.offers.iter().enumerate().map(|(at, offer)| {
            let tone = match (at, offer) {
                (
                    0,
                    Offer::Open
                    | Offer::Retry
                    | Offer::Reopen
                    | Offer::Choose
                    | Offer::StartOver { .. },
                ) => ui::Tone::Primary,
                _ => ui::Tone::Secondary,
            };
            self.offer(offer, tone, cx)
        });
        let offers = (!card.offers.is_empty()).then(|| {
            div()
                .pt(style::space::S6)
                .flex()
                .flex_wrap()
                .justify_center()
                .gap(style::space::S6)
                .children(offers)
        });
        let detail = card.detail.clone();
        Some(
            div()
                .debug_selector(|| "device-card".into())
                .max_w(self.card_room())
                .flex()
                .flex_col()
                .items_center()
                .gap(style::space::S6)
                .text_center()
                .when(boxed, |card| {
                    card.px(style::space::S14)
                        .py(style::space::S12)
                        .rounded(style::radius::R8)
                        .border_1()
                        .border_color(style::edge())
                        .bg(style::panel2())
                })
                .child(mark)
                .child(
                    div()
                        .id("device-card-message")
                        .when_some(detail, |message, detail| {
                            message.tooltip(move |_, cx| crate::tooltip::text(detail.clone(), cx))
                        })
                        .ty(if boxed {
                            style::ty::UI
                        } else {
                            style::ty::BODY
                        })
                        .when(!boxed, |title| title.font_weight(FontWeight::SEMIBOLD))
                        .text_color(ink(style::text(), 0.92))
                        .child(card.message),
                )
                .children(card.hint.map(|hint| {
                    div()
                        .ty(style::ty::LABEL)
                        .text_color(ink(style::muted(), 0.65))
                        .child(hint)
                }))
                .children(offers),
        )
    }

    /// The text an input method is composing, over the device's lower end.
    fn composing(&self) -> Option<Div> {
        let preedit = self.preedit.as_ref()?;
        let at = |units| byte_offset(&preedit.text, units);
        let (start, end) = (at(preedit.selected.start), at(preedit.selected.end));
        let part = |text: &str| div().child(SharedString::from(text.to_owned()));
        Some(
            div()
                .debug_selector(|| "device-composing".into())
                .flex()
                .max_w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .px(style::space::S8)
                .py(style::space::S4)
                .rounded(style::radius::R6)
                .border_1()
                .border_color(style::edge())
                .bg(style::panel2())
                .ty(style::ty::BODY)
                .text_color(style::text())
                .child(part(&preedit.text[..start]))
                .child(
                    part(&preedit.text[start..end])
                        .border_b_2()
                        .border_color(style::accent()),
                )
                .child(part(&preedit.text[end..])),
        )
    }

    /// Whether its pictures are of now. One that starts is only not to be
    /// used yet.
    fn is_current(&self, phase: &Phase) -> bool {
        phase.is_live() || self.is_calm(phase) || matches!(phase, Phase::Coming(_))
    }

    /// Whether the pictures are all there is to see on the screen, for a
    /// layer of their own to show them.
    #[cfg(target_os = "macos")]
    fn is_bare(&self, phase: &Phase, cx: &gpui::App) -> bool {
        self.is_current(phase)
            && !self.held_still()
            && self.locked.is_none()
            && self.kept.is_none()
            && self.faded_in(cx) == 1.
            && self.preedit.is_none()
            && !self.covered
            && !cx.has_active_drag()
    }

    /// The device: its frame, the picture, and the marks of what agents do.
    fn screen(&self, phase: &Phase, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let back = self.looking_back();
        let shape = self.shown_shape();
        let backing = window.scale_factor();
        let inspecting = self.inspecting();
        let held = self.inspector.still();
        let outlined = self.outlined();
        let kept = self.kept.as_ref().map(|kept| kept.picture.clone());
        let (past, now) = match back {
            true => (Some(self.past_painter()), None),
            false => (None, Some(self.frames.painter())),
        };
        let paint =
            move |bounds, fitting: &Fitting, window: &mut Window| match (kept, held, past, now) {
                (Some(kept), ..) => kept.paint(bounds, fitting, window),
                (_, Some(held), ..) => held.paint(bounds, fitting, window),
                (_, _, Some(past), _) => past(bounds, fitting, window),
                (_, _, _, Some(now)) => now(bounds, fitting, window),
                _ => {}
            };
        let outline = self.seen().outline(shape);
        #[cfg(target_os = "macos")]
        let picture = self.frames.size();
        let live = phase.is_live() && !self.held_still();
        let dim = !self.held_still() && !self.is_current(phase);
        let faded_in = match back || inspecting || self.kept.is_some() {
            true => 1.,
            false => self.faded_in(cx),
        };
        let ring = self.who().color().filter(|_| live);
        let (shapes, moves) = match live {
            true => self.following.shapes(cx.reduce_motion()),
            false if back => (self.past_shapes(cx), false),
            false => Default::default(),
        };
        if moves {
            window.request_animation_frame();
        }
        // The pictures go to a layer of their own while they are all there is
        // to see on the screen.
        #[cfg(target_os = "macos")]
        let (hang, plain) = (self.frames.hanger(), self.is_bare(phase, cx));
        let (laid_out, known) = (self.placed.clone(), self.timeline.room.clone());
        let (pane, resized) = (cx.weak_entity(), cx.weak_entity());
        let focus = self.focus.clone();
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut fitting = self.fitting.clone();
        canvas(
            move |room, window, _| {
                let rem = window.rem_size();
                let margins = style::r(MARGIN * 2.).to_pixels(rem);
                let across = Room::of(room.size.width + margins, rem);
                if known.replace(across) != across {
                    window.on_next_frame(move |_, cx| {
                        let _ = resized.update(cx, |_, cx| cx.notify());
                    });
                }
                let placed = Placed::new(shape, room, backing);
                laid_out.set(placed);
                placed
            },
            move |_, placed, window, cx| {
                let Some(placed) = placed else { return };
                follow_press(&pane, window);
                let at = Bounds::new(
                    placed.screen.bottom_left() - point(px(0.), px(24.)),
                    size(px(1.), px(20.)),
                );
                let input = DeviceInput {
                    pane: pane.clone(),
                    at,
                };
                if !back && !inspecting {
                    window.handle_input(&focus, input, cx);
                }

                let screen = placed.screen;
                let rim = Rim::new(&placed, &outline);
                // As dark as one that is off, and as iOS's own while it starts.
                window.paint_quad(fill(screen, gpui::black()));
                #[cfg(target_os = "macos")]
                {
                    let bare = plain
                        && window.is_visible()
                        && window.content_mask().bounds.intersect(&screen) == screen
                        && chasm_ui::float::holes(screen, window).is_empty();
                    let place = bare.then(|| {
                        let place = super::glass::Place {
                            screen,
                            rim: rim.clone(),
                            picture,
                            scale: backing,
                        };
                        (place, marks::drawn(&shapes, placed))
                    });
                    // Under a layer nobody sees what the window draws.
                    fitting.idle = hang(place, window, cx);
                }
                if faded_in > 0. {
                    paint(screen, &fitting, window);
                    if faded_in < 1. {
                        window.paint_quad(fill(screen, gpui::black().opacity(1. - faded_in)));
                    }
                }
                if dim && faded_in > 0. {
                    window.paint_quad(fill(screen, style::alpha(style::bg(), 0.6)));
                }
                if let Some(outlined) = outlined {
                    outlined.paint(placed, window);
                }
                marks::paint(&marks::drawn(&shapes, placed), window);
                rim.paint(
                    rim::Colors {
                        behind: style::bg(),
                        frame: style::mix(style::text(), 0.14, style::panel2()),
                        inner: style::edge(),
                        outer: match ring {
                            Some(color) => (RING, color),
                            None => (px(1.), style::edge()),
                        },
                    },
                    window,
                );
            },
        )
        .size_full()
    }
}

/// Moves and the release of a press on the device go to it wherever the
/// pointer goes, as a swipe off its screen needs.
fn follow_press(pane: &gpui::WeakEntity<DevicePane>, window: &mut Window) {
    let moved = pane.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
        if phase == gpui::DispatchPhase::Capture {
            let _ = moved.update(cx, |this, _| {
                if this.gestures.pressed() {
                    this.mouse_moved(event.position)
                }
            });
        }
    });
    let released = pane.clone();
    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
        if phase == gpui::DispatchPhase::Capture && event.button == MouseButton::Left {
            let _ = released.update(cx, |this, cx| {
                if this.gestures.pressed() {
                    // Something may have waited for the finger to lift.
                    cx.notify();
                }
                this.mouse_up()
            });
        }
    });
}

/// What the agent does, in one line of which the name is cut short first.
fn say(say: &Say) -> Div {
    let (color, name) = match say.tone {
        follow::Tone::Plain => (style::text2(), style::text()),
        follow::Tone::Good => (style::done(), style::done()),
        follow::Tone::Bad => (style::fail(), style::fail()),
    };
    let part = |text: &SharedString| {
        let text = SharedString::from(text.trim().to_owned());
        (!text.is_empty()).then(|| div().child(text))
    };
    let alone = say.name.is_empty();
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .gap(style::space::S4)
        .overflow_hidden()
        .text_color(color)
        .children(part(&say.before).map(|before| match alone {
            true => before.min_w_0().truncate(),
            false => before.flex_none(),
        }))
        .children(part(&say.name).map(|part| part.min_w_0().truncate().text_color(name)))
        .children(part(&say.after).map(|after| after.flex_none()))
}

/// The colour of what is on the device's screen while that is black, which
/// it is in a light theme too.
fn on_black(strength: f32) -> Rgba {
    gpui::white().opacity(strength).into()
}

/// chasmd's or an agent's words as a sentence of their own.
fn sentence(text: &str) -> String {
    let text = crate::fmt::capitalised(&super::lease::plain(text));
    match text.ends_with(['.', '?', '!']) || text.is_empty() {
        true => text,
        false => format!("{text}."),
    }
}

/// `text`, which leaves no word alone on its last line where it wraps.
pub(super) fn together(text: &str) -> SharedString {
    match text.trim_end().rsplit_once(' ') {
        Some((before, last)) => format!("{before}\u{a0}{last}").into(),
        None => text.to_owned().into(),
    }
}

/// The first of `says`, the longest first, that fits whole, or the last, and
/// `why` after it where there is room for some of that.
fn first_that_fits(says: Vec<String>, color: Rgba, why: String) -> impl IntoElement {
    /// The least room worth beginning to say why in, in design pixels.
    const WHY: f32 = 80.;
    /// Between the two, in design pixels.
    const GAP: f32 = 8.;
    canvas(
        move |room, window, cx| {
            let rem = window.rem_size();
            let width = |text: &str| {
                let normal = FontWeight::NORMAL;
                crate::sidebar::text_width(window, text, style::ty::LABEL, normal).ceil()
            };
            let across = |design: f32| style::r(design).to_pixels(rem);
            let fits = |says: &&String| across(width(says)) <= room.size.width;
            let says = says.iter().find(fits).or(says.last());
            let says = says.cloned().unwrap_or_default();
            let least = width(&says) + GAP + WHY.min(width(&why));
            let why = (!why.is_empty() && across(least) <= room.size.width).then_some(why);
            let shown = says.clone();
            let mut line = div()
                .w(room.size.width)
                .h(room.size.height)
                .flex()
                .gap(style::r(GAP))
                .whitespace_nowrap()
                .ty(style::ty::LABEL)
                .child(
                    div()
                        .debug_selector(move || shown)
                        .flex_none()
                        .text_color(color)
                        .child(says),
                )
                .children(why.map(|why| {
                    div()
                        .debug_selector(|| "device-ask-why".into())
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(style::muted())
                        .child(why)
                }))
                .into_any_element();
            line.prepaint_as_root(room.origin, room.size.into(), window, cx);
            line
        },
        |_, mut line, window, cx| line.paint(window, cx),
    )
    .size_full()
}

impl DevicePane {
    /// Has the device do the edit action `A` while the pane itself has the
    /// keyboard. A field in the pane is no part of the device: what it
    /// leaves alone goes past the pane.
    fn edit<A: gpui::Action>(
        cx: &Context<Self>,
        run: fn(&mut Self, &mut Context<Self>),
    ) -> impl Fn(&A, &mut Window, &mut gpui::App) + 'static {
        cx.listener(
            move |this, _: &A, window, cx| match this.focus.is_focused(window) {
                true => run(this, cx),
                false => cx.propagate(),
            },
        )
    }
}

impl Render for DevicePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let back = self.looking_back();
        match back {
            // The next live picture is made once this one is taken.
            true => self.take_past(),
            false => self.frames.take(),
        }
        self.inspect_soon(cx);
        self.settle_kept();
        self.follow_lock();
        let phase = self.phase();
        let inspecting = self.inspecting();
        self.keep_keys(window, cx);
        self.follow_way(&phase, cx);
        let faded_in = self.faded_in(cx);
        if self.way_shows() && faded_in < 1. {
            window.request_animation_frame();
        }
        let live = (phase.is_live() || self.is_calm(&phase)) && !self.held_still();
        self.follow_line(&phase, cx);
        let focused = self.focus.is_focused(window);
        let news = match back || inspecting {
            true => None,
            false => self.news(&phase, cx),
        };
        self.newsy = news.is_some();
        let body = div()
            .id("device-screen")
            .debug_selector(|| "device-screen".into())
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .p(style::r(MARGIN))
            .child(self.screen(&phase, window, cx))
            .children(
                match back {
                    true => self.gap_card(),
                    false if inspecting => None,
                    false => (self.underway(&phase, cx))
                        .or_else(|| self.card(&phase, cx))
                        .or_else(|| self.locked_card()),
                }
                .map(|card| {
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .px(style::space::S16)
                        .child(card)
                }),
            )
            .children(self.composing().map(|text| {
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(style::r(MARGIN + 24.))
                    .px(style::space::S16)
                    .flex()
                    .justify_center()
                    .child(text)
            }))
            .children(self.inspection(window, cx))
            .children(maybe_target(|| "device-screen"))
            .when(inspecting, |body| {
                body.cursor(gpui::CursorStyle::Crosshair)
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                        this.inspect_hover(Some(event.position), cx)
                    }))
                    .on_hover(cx.listener(|this, over: &bool, _, cx| {
                        if !over {
                            this.inspect_hover(None, cx)
                        }
                    }))
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_scroll(cx.listener(Self::scrolled))
            .on_pinch(cx.listener(Self::pinched));
        let pane = div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(style::bg())
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Leave, _, cx| this.leave(cx)))
            // Bound outside every context, for what the window undoes; the
            // device has its own.
            .on_action(Self::edit::<chasm_editor::Undo>(cx, |p, _| {
                p.edit_chord("cmd-z", "ctrl-z")
            }))
            .on_action(Self::edit::<chasm_editor::Redo>(cx, |p, _| {
                p.edit_chord("cmd-shift-z", "ctrl-shift-z")
            }))
            .on_action(Self::edit::<chasm_editor::Copy>(cx, |p, _| {
                p.edit_chord("cmd-c", "ctrl-c")
            }))
            .on_action(Self::edit::<chasm_editor::Cut>(cx, |p, _| {
                p.edit_chord("cmd-x", "ctrl-x")
            }))
            .on_action(Self::edit::<chasm_editor::Paste>(cx, |p, cx| p.paste(cx)))
            .on_action(Self::edit::<chasm_editor::SelectAll>(cx, |p, _| {
                p.edit_chord("cmd-a", "ctrl-a")
            }))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_modifiers_changed(cx.listener(Self::modifiers_changed))
            .child(crate::titlebar::fit_corners(self.toolbar(live, cx)))
            .child(body)
            .children(self.log_panel(cx))
            .children(self.band(cx))
            .children(news)
            .child(match back {
                true => self.past_strip(cx),
                false if inspecting => self.inspect_strip(cx),
                false => self.strip(&phase, focused, cx),
            });
        crate::titlebar::fit_corners(pane)
    }
}
