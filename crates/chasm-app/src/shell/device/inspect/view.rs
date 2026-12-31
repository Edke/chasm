//! Drawing what is pointed at: its outline on the screen, the line under
//! the device that says where it comes from, and the note's card.

use chasm_protocol::{DeviceInspection, DevicePart, DevicePlace, DeviceSource, SendMode};
use chasm_ui::tip::Beside as _;
use gpui::{
    BorderStyle, Bounds, ClickEvent, Context, Div, FontWeight, Pixels, Rgba, SharedString,
    Stateful, Window, canvas, div, fill, img, point, prelude::*, px, quad, transparent_black,
};

use super::super::geometry::Placed;
use super::super::view::strip_row;
use super::super::{DevicePane, SendNote};
use super::{Chosen, Inspection, Inspector, Screen, Still, note};
use crate::chat::ui;
use crate::dev_control::maybe_target;
use crate::icons::{Icon, icon};
use crate::prefix::Cmd;
use crate::shell::browser::{QUEUE_KEY, SEND_KEY, comment_field, note_shadows, trouble, veil};
use crate::style::{self, Pressable as _, Typed as _};

/// The card at its widest, and the room it needs under or over the part, in
/// design pixels.
const CARD: (f32, f32) = (320., 320.);
/// The space kept around the card.
const GAP: f32 = 8.;
/// What the part is in, and the other places its code may be at, that the
/// card lists.
const LISTED: usize = 4;

/// What is outlined on the screen.
pub(in crate::shell::device) struct Outlined {
    hovered: Option<[f32; 4]>,
    chosen: Option<[f32; 4]>,
}

/// Where `frame`, in points, is drawn, on whole pixels.
fn drawn([left, top, width, height]: [f32; 4], placed: Placed, window: &Window) -> Bounds<Pixels> {
    let at = |x: f32, y: f32| {
        let on = placed.to_window(chasm_device_protocol::Point::new(x, y));
        window.pixel_snap_point(on)
    };
    let all = Bounds::from_corners(at(left, top), at(left + width, top + height));
    all.intersect(&placed.screen)
}

fn line(bounds: Bounds<Pixels>, color: Rgba, window: &mut Window) {
    window.paint_quad(quad(
        bounds,
        px(0.),
        transparent_black(),
        px(1.),
        color,
        BorderStyle::Solid,
    ));
}

impl Outlined {
    pub fn paint(&self, placed: Placed, window: &mut Window) {
        if let Some(chosen) = self.chosen {
            let (part, screen) = (drawn(chosen, placed, window), placed.screen);
            let between = |from, to| Bounds::from_corners(from, to);
            for shade in [
                between(screen.origin, point(screen.right(), part.top())),
                between(point(screen.left(), part.bottom()), screen.bottom_right()),
                between(point(screen.left(), part.top()), part.bottom_left()),
                between(part.top_right(), point(screen.right(), part.bottom())),
            ] {
                window.paint_quad(fill(shade, veil(0.42)));
            }
            // A dark hairline around the accent keeps it on a screen of any
            // colour.
            line(part.dilate(px(1.)), veil(0.5), window);
            line(part, style::accent(), window);
        }
        if let Some(hovered) = self.hovered.filter(|h| Some(*h) != self.chosen) {
            let part = drawn(hovered, placed, window);
            window.paint_quad(fill(part, style::alpha(style::accent(), 0.16)));
            line(part.dilate(px(1.)), veil(0.5), window);
            line(part, style::accent(), window);
        }
    }
}

impl Inspector {
    pub(in crate::shell::device) fn still(&self) -> Option<Still> {
        self.on.as_ref().map(|on| on.still.clone())
    }

    /// The shape of the frozen screen, kept even if the live device folds
    /// or turns underneath it.
    pub(in crate::shell::device) fn shape(&self) -> Option<super::super::geometry::Shape> {
        self.on.as_ref().map(|on| on.shape)
    }

    /// The size of the picture held, in the device's pixels.
    #[cfg(all(test, unix, not(target_os = "macos")))]
    pub(in crate::shell::device) fn size(&self) -> Option<(u32, u32)> {
        self.on.as_ref().map(|on| (on.still.width, on.still.height))
    }
}

/// A file's name, which is cut short where there is little room.
fn file(place: &DevicePlace) -> Div {
    let name = crate::paths::basename(&place.file);
    div()
        .min_w_0()
        .truncate()
        .child(SharedString::from(name.to_owned()))
}

/// The line after the file's name, which never is.
fn line_of(place: &DevicePlace) -> Option<Div> {
    place.line.map(|line| {
        div()
            .flex_none()
            .debug_selector(|| "device-line".into())
            .child(format!(":{line}"))
    })
}

/// What makes a source less sure than it says.
const EDITED: &str = "edited since the build";

/// The sign of [`EDITED`], for where the words may have no room.
fn edited(source: &DeviceSource) -> Option<Div> {
    source.edited.then(|| {
        div()
            .flex_none()
            .debug_selector(|| "device-edited".into())
            .child(icon(Icon::Warn, style::icon::I12).text_color(style::wait()))
    })
}

impl DevicePane {
    pub(in crate::shell::device) fn outlined(&self) -> Option<Outlined> {
        let on = self.inspector.on.as_ref()?;
        let screen = on.screen()?;
        let frame = |part: usize| screen.parts.get(part).map(|p| p.frame);
        Some(Outlined {
            hovered: on.hovered.and_then(frame),
            chosen: on.chosen.as_ref().and_then(|c| frame(c.part)),
        })
    }

    pub(in crate::shell::device) fn inspect_button(&self, cx: &Context<Self>) -> Stateful<Div> {
        let on = self.inspecting();
        let able = self.inspect_blocked().is_none();
        // An id each, so neither shows the other's tooltip.
        let id = if on {
            "device-inspect-stop"
        } else {
            "device-inspect"
        };
        ui::icon_button(id, Icon::Inspect, able)
            .when(on, |button| button.bg(style::sel()))
            .tooltip_beside(move |_, cx| {
                let label = match on {
                    true => "Stop inspecting",
                    false => "Inspect. Point at something to get its code",
                };
                crate::tooltip::command(label, Cmd::InspectDevice, cx)
            })
            .when(able, |button| {
                button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.toggle_inspecting(window, cx)
                }))
            })
    }

    /// A link to a place in the project's code.
    fn place(
        &self,
        id: impl Into<gpui::ElementId>,
        place: &DevicePlace,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (full, to) = (SharedString::from(place.to_string()), place.clone());
        div()
            .id(id)
            .relative()
            .min_w_0()
            .ty(style::ty::CAPTION.mono())
            .text_color(style::accent())
            .cursor_pointer()
            .hover(|s| s.underline())
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .whitespace_nowrap()
                    .child(file(place))
                    .children(line_of(place)),
            )
            .tooltip_beside(move |_, cx| crate::tooltip::text(format!("Open {full}"), cx))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.open_place(&to, cx)
            }))
    }

    /// The line under the device while it is inspected, in the place of the
    /// one that says who has control.
    pub(in crate::shell::device) fn inspect_strip(&self, cx: &Context<Self>) -> Div {
        let says = self.inspector.on.as_ref().map(|on| self.says(on, cx));
        let able = self.phase().is_live();
        let idle = self.inspector.note.is_idle()
            && (self.inspector.on.as_ref()).is_some_and(|on| !on.is_reading());
        let on = self.inspector.on.as_ref();
        let again = on.is_some_and(|on| self.can_launch(on));
        strip_row()
            .debug_selector(|| "device-inspect-strip".into())
            .relative()
            .pr(style::space::S8)
            .border_color(style::mix(style::accent(), 0.4, style::border()))
            .bg(style::mix(style::accent(), 0.08, style::panel()))
            .children(says)
            .children(again.then(|| {
                ui::small_button(
                    "device-launch-again",
                    "Launch it again",
                    ui::Tone::Secondary,
                    true,
                )
                .tooltip_beside(|_, cx| {
                    crate::tooltip::text("The app ends and starts anew, linked to its code", cx)
                })
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.launch_again(cx)))
            }))
            .children(self.recording_mark(true, cx))
            .child(
                ui::icon_button("device-inspect-again", Icon::Refresh, able && idle)
                    .tooltip_beside(|_, cx| {
                        crate::tooltip::text("Look at what the screen shows now", cx)
                    })
                    .when(able && idle, |button| {
                        button.on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| this.inspect_again(cx)),
                        )
                    }),
            )
            .child(
                div()
                    .id("device-inspect-done")
                    .relative()
                    .flex_none()
                    .cursor_pointer()
                    .child(ui::kbd("esc", ui::Cap::Outline))
                    .children(maybe_target(|| "device-inspect-done"))
                    .tooltip_beside(|_, cx| crate::tooltip::text("Back to using the device", cx))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.stop_inspecting(window, cx)
                    })),
            )
    }

    /// What the strip says of the part pointed at, or why nothing is.
    fn says(&self, on: &Inspection, cx: &Context<Self>) -> Div {
        let row = || {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(style::space::S6)
        };
        let glyph = |glyph, color| icon(glyph, style::icon::I14).text_color(color);
        let words = |text: SharedString, color| {
            div()
                .id("device-inspect-says")
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(color)
                .tooltip_beside({
                    let text = text.clone();
                    move |_, cx| crate::tooltip::text(text.clone(), cx)
                })
                .child(text)
        };
        let screen = match &on.screen {
            Screen::Reading { .. } => {
                return row()
                    .child(ui::spinner(style::icon::I14, style::accent()))
                    .child(words("Reading the screen…".into(), style::text2()));
            }
            Screen::Launching => {
                return row()
                    .child(ui::spinner(style::icon::I14, style::accent()))
                    .child(words("Launching the app again…".into(), style::text2()));
            }
            Screen::Failed(why) => {
                return row()
                    .child(glyph(Icon::Warn, style::wait()))
                    .child(words(why.clone(), style::text()));
            }
            Screen::Read(screen) => screen,
        };
        let part = on.hovered.or(on.chosen.as_ref().map(|c| c.part));
        let Some(part) = part.and_then(|p| screen.parts.get(p)) else {
            let trouble = self.shortcomings(on, screen);
            return match trouble {
                // The button beside it leaves no room for why, nor in the
                // narrowest pane for these words.
                Some(why) if self.can_launch(on) => row().child(
                    div()
                        .id("device-inspect-unlinked")
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(style::space::S6)
                        .children(maybe_target(|| "device-inspect-unlinked"))
                        .tooltip_beside(move |_, cx| crate::tooltip::text(why.clone(), cx))
                        .child(glyph(Icon::Info, style::wait()).flex_none())
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(style::text2())
                                .child("Not linked to code"),
                        ),
                ),
                Some(why) => row()
                    .child(glyph(Icon::Info, style::wait()))
                    .child(words(why, style::text2())),
                None => row()
                    .child(glyph(Icon::Inspect, style::accent()))
                    .child(words("Click something for its code".into(), style::text2())),
            };
        };
        let row = row()
            .whitespace_nowrap()
            .child(glyph(Icon::Inspect, style::accent()));
        let name = |color| {
            let name = div().min_w_0().truncate().text_color(color);
            name.child(part.name.clone())
        };
        let Some(source) = &part.source else {
            return row.child(name(style::text())).child(
                div()
                    .flex_none()
                    .text_color(style::muted())
                    .child("no source known"),
            );
        };
        let mono = |text: Div| {
            text.ty_beside(style::ty::CAPTION.mono(), style::ty::LABEL, cx)
                .text_color(style::text())
        };
        // One line of a wrapping row: what comes last goes where there is no
        // room for it.
        row.child(
            div()
                .flex_1()
                .min_w_0()
                .h(style::ty::LABEL.line)
                .flex()
                .flex_wrap()
                .gap_x(style::space::S8)
                .overflow_hidden()
                .child(
                    div()
                        .max_w_full()
                        .flex()
                        .items_center()
                        .child({
                            // The file's name gives way before how exact
                            // it is does.
                            let mut file = mono(file(&source.at));
                            file.style().flex_shrink = Some(1000.);
                            file
                        })
                        .children(line_of(&source.at).map(mono))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .mx(style::space::S6)
                                .debug_selector(|| "device-exactness".into())
                                .text_color(style::muted())
                                .child(source.certainty.words()),
                        )
                        .children(edited(source)),
                )
                .when(source.edited, |row| {
                    row.child(div().text_color(style::muted()).child(EDITED))
                })
                .child(name(style::text2())),
        )
    }

    /// Why sources are missing or places may be off, if so.
    fn shortcomings(&self, on: &Inspection, screen: &DeviceInspection) -> Option<SharedString> {
        let moving = on
            .moving
            .then_some("The screen kept moving, so outlines may be off. Look again once it rests.");
        let notes = screen.notes.iter().map(String::as_str);
        let all: Vec<&str> = moving.into_iter().chain(notes).collect();
        (!all.is_empty()).then(|| all.join(" ").into())
    }

    /// What lies over the screen: the card on the part that was chosen.
    pub(in crate::shell::device) fn inspection(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let on = self.inspector.on.as_ref()?;
        let known = self.inspector.room.clone();
        let pane = cx.weak_entity();
        let room = canvas(
            move |room, _, cx| {
                // The card is placed by where this was last.
                if known.replace(room) != room {
                    cx.defer(move |cx| {
                        let _ = pane.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let card = (on.chosen.as_ref().zip(on.screen()))
            .and_then(|(chosen, screen)| self.note_card(on, chosen, screen, window, cx));
        Some(div().absolute().inset_0().child(room).children(card))
    }

    fn note_card(
        &self,
        on: &Inspection,
        chosen: &Chosen,
        screen: &DeviceInspection,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let room = self.inspector.room.get();
        let part = screen.parts.get(chosen.part)?;
        let on_window = drawn(part.frame, self.placed.get()?, window);
        let rect = Bounds::new(on_window.origin - room.origin, on_window.size);
        let rem = window.rem_size();
        let gap = style::r(GAP).to_pixels(rem);
        let width = (style::r(CARD.0).to_pixels(rem))
            .min(room.size.width - gap * 2.)
            .max(px(0.));
        let sending = !self.inspector.note.is_idle();
        let chat = self.chat.as_ref();
        let working = self.chat_working && chat.is_some();
        let height = style::r(CARD.1 + if working { 26. } else { 0. }).to_pixels(rem);
        let left = (rect.origin.x).min(room.size.width - width - gap).max(gap);
        let below = rect.bottom() + gap;
        let send = ui::button(
            "device-note-send",
            if sending {
                "Sending…"
            } else if working {
                "Steer"
            } else {
                "Send"
            },
            ui::Tone::Primary,
            !sending && chat.is_some(),
        )
        .relative()
        .debug_selector(|| "device-note-send".into())
        .children(maybe_target(|| "device-note-send"))
        .when(!sending && chat.is_some(), |button| {
            button
                .child(ui::kbd(SEND_KEY, ui::Cap::OnAccent))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.send_note(SendMode::Steer, window, cx)
                }))
        });
        let queue = working.then(|| {
            ui::button("device-note-queue", "Queue", ui::Tone::Secondary, !sending)
                .relative()
                .debug_selector(|| "device-note-queue".into())
                .children(maybe_target(|| "device-note-queue"))
                .when(!sending, |button| {
                    button
                        .child(ui::kbd(QUEUE_KEY, ui::Cap::Fill))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.send_note(SendMode::Queue, window, cx)
                        }))
                })
        });
        let to = match chat {
            Some((_, title)) => format!("Note to {title}"),
            None => "No chat is open to send a note to".to_owned(),
        };
        let thumb = chosen.crop.as_ref().map(|image| {
            div()
                .flex_none()
                .w(style::r(24.))
                .h(style::r(18.))
                .rounded(style::radius::R3)
                .border_1()
                .border_color(style::edge())
                .overflow_hidden()
                .child(
                    img(image.clone())
                        .size_full()
                        .object_fit(gpui::ObjectFit::Cover),
                )
        });
        let target_line = div()
            .flex_1()
            .min_w_0()
            .truncate()
            .ty(style::ty::CAPTION)
            .text_color(style::faint())
            .child(SharedString::from(to));
        let footer = if working {
            div()
                .flex()
                .flex_col()
                .gap(style::space::S6)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(style::space::S8)
                        .children(thumb)
                        .child(target_line),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap(style::space::S6)
                        .children(queue)
                        .child(send),
                )
        } else {
            div()
                .flex()
                .items_center()
                .gap(style::space::S8)
                .children(thumb)
                .child(target_line)
                .child(send)
        };
        let card = div()
            .debug_selector(|| "device-note".into())
            .absolute()
            .left(left)
            .map(|card| {
                if below + height <= room.size.height {
                    card.top(below)
                } else if rect.origin.y >= height + gap {
                    card.bottom(room.size.height - rect.origin.y + gap)
                } else {
                    card.bottom(gap)
                }
            })
            .w(width)
            .p(style::space::S10)
            .flex()
            .flex_col()
            .gap(style::space::S8)
            .bg(style::panel2())
            .border_1()
            .border_color(style::edge())
            .rounded(style::radius::R10)
            .shadow(note_shadows())
            // A press on the card is not one on the screen under it.
            .occlude()
            .cursor_default()
            .key_context("DeviceNoteCard")
            .on_action(cx.listener(|this, _: &SendNote, window, cx| {
                this.send_note(SendMode::Steer, window, cx)
            }))
            .children(maybe_target(|| "device-note"))
            .child(self.identity(part))
            .child(self.origin(on, screen, part, cx))
            .children(self.ancestry(screen, chosen.part, cx))
            .child(comment_field(
                &self.inspector.note.editor,
                "device-comment",
                window,
                cx,
            ))
            .children(self.inspector.note.error.as_deref().map(trouble))
            .child(footer);
        Some(card)
    }

    /// The part's type, what it says and its size.
    fn identity(&self, part: &DevicePart) -> Div {
        let [_, _, width, height] = part.frame.map(f32::round);
        let text = (part.text.as_deref()).or(part.identifier.as_deref());
        div()
            .flex()
            .items_center()
            .gap(style::space::S6)
            .ty(style::ty::LABEL)
            .child(
                div()
                    .flex_none()
                    .max_w(gpui::relative(0.6))
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(style::text())
                    .child(part.name.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(style::muted())
                    .children(text.map(|t| SharedString::from(format!("“{t}”")))),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(style::faint())
                    .child(format!("{width} × {height}")),
            )
    }

    /// Where the part's code is and how sure that is, and where else to
    /// look.
    fn origin(
        &self,
        on: &Inspection,
        screen: &DeviceInspection,
        part: &DevicePart,
        cx: &Context<Self>,
    ) -> Div {
        let Some(source) = &part.source else {
            let why = (self.shortcomings(on, screen))
                .unwrap_or_else(|| "Where this comes from isn't known.".into());
            return div()
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .line_clamp(4)
                .text_ellipsis()
                .child(why);
        };
        let muted = |text: String| {
            div()
                .flex_none()
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .child(text)
        };
        let row = || div().flex().items_center().gap_x(style::space::S6);
        let more = |id: &'static str, label: &str, places: &[DevicePlace]| {
            (!places.is_empty()).then(|| {
                let left = places.len().saturating_sub(LISTED);
                row()
                    .when(places.len() > 1, |row| row.flex_wrap())
                    .child(muted(label.to_owned()))
                    .children(
                        (places.iter().take(LISTED).enumerate())
                            .map(|(i, p)| self.place((id, i), p, cx)),
                    )
                    .when(left > 0, |row| row.child(muted(format!("and {left} more"))))
            })
        };
        let declared = source.declared.as_ref().map(|at| {
            let view = source.view.as_deref().unwrap_or("Its view");
            row()
                .child(muted(format!("{view} is at")))
                .child(self.place("device-declared", at, cx))
        });
        div()
            .flex()
            .flex_col()
            .gap(style::space::S2)
            .child(
                row()
                    .child(
                        icon(Icon::File, style::icon::I12)
                            .flex_none()
                            .text_color(style::faint()),
                    )
                    .child(
                        self.place("device-source", &source.at, cx)
                            .debug_selector(|| "device-source".into())
                            .children(maybe_target(|| "device-source")),
                    )
                    .child(muted(source.certainty.words().to_owned())),
            )
            .when(source.edited, |rows| {
                let row = row().children(edited(source));
                rows.child(row.child(muted("The file was edited since the build".to_owned())))
            })
            .children(declared)
            .children(more("device-caller", "Called from", &source.callers))
            .children(more("device-use", "May be used at", &source.uses))
    }

    /// What the part is in, nearest first. A click chooses it instead.
    fn ancestry(&self, screen: &DeviceInspection, part: usize, cx: &Context<Self>) -> Option<Div> {
        let around = note::around(screen, part);
        let shown = around.iter().take(LISTED).enumerate().map(|(at, &i)| {
            div()
                .id(("device-around", i))
                .debug_selector(move || format!("device-around-{at}"))
                .relative()
                .max_w_full()
                .truncate()
                .px(style::space::S5)
                .rounded(style::radius::R4)
                .bg(style::panel())
                .ty(style::ty::CAPTION)
                .text_color(style::text2())
                .cursor_pointer()
                .tinted()
                .child(screen.parts[i].name.clone())
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.choose_part(i, window, cx)
                }))
        });
        (!around.is_empty()).then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(style::space::S4)
                .child(
                    div()
                        .ty(style::ty::CAPTION)
                        .text_color(style::muted())
                        .child("In"),
                )
                .children(shown)
        })
    }
}
