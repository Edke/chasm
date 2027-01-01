use super::*;
use crate::chat::ui;
use crate::dev_control::maybe_target;
use crate::style::Pressable;
use chasm_ui::menu::{MenuItem, MenuTrigger as _, anchored_menu, menu_panel};
use gpui::{FontWeight, MouseMoveEvent, MouseUpEvent, img};

/// The note's card at its widest, in design pixels.
const NOTE_WIDTH: f32 = 320.;
/// The room the card needs under or over the area, with its three rows
/// of text and a line of trouble.
const NOTE_HEIGHT: f32 = 190.;
/// What two lines of quoted text add to that.
const QUOTE_HEIGHT: f32 = 42.;
/// The space kept between the card and the page's edges and the area.
const NOTE_GAP: f32 = 8.;
/// The pane's width below which the toolbar drops what it can spare.
const NARROW: f32 = 424.;
/// The pane's width below which the toolbar folds Open into the page menu.
const VERY_NARROW: f32 = 340.;
/// The note card's field sends (or steers) with ↵.
pub(in crate::shell) const SEND_KEY: &str = "↵";
/// The key that queues a note while the agent works, matching the composer.
pub(in crate::shell) const QUEUE_KEY: &str = chasm_editor::by_platform!("⌥↵", "Alt+↵");
/// What the pane is for, as it says before a page opens.
const INTRO: &str = "Preview your web app beside the chat.";

#[derive(Clone, Copy)]
enum PageAction {
    OpenExternal,
    Find,
    Appearance(PageAppearance),
    ClearData,
}

/// Dims the frozen page around the marked area, enough that the area
/// reads as the lit part on a light page and a dark one.
pub(in crate::shell) fn veil(strength: f32) -> gpui::Rgba {
    style::alpha(style::annotate_veil(), strength)
}

/// The ring and drop shadow under the annotation note popover.
pub(in crate::shell) fn note_shadows() -> Vec<gpui::BoxShadow> {
    vec![
        chasm_ui::shadow(style::shadow().into(), 0., 0., 1.),
        chasm_ui::shadow(style::shadows::float_shadow().into(), 12., 32., 0.),
    ]
}

/// The field of a note's card, its text in `editor`.
pub(in crate::shell) fn comment_field(
    editor: &Entity<Editor>,
    id: &'static str,
    window: &Window,
    cx: &App,
) -> Div {
    let focused = editor.focus_handle(cx).is_focused(window);
    let empty = editor.read(cx).text().is_empty();
    div()
        .relative()
        .px(style::space::S8)
        .py(style::space::S6)
        .rounded(style::radius::R6)
        .border_1()
        .bg(style::bg())
        .map(|field| match focused {
            true => field
                .border_color(style::accent())
                .child(chasm_ui::focus_ring(
                    style::radius::R6,
                    px(1.),
                    px(3.),
                    style::ring().into(),
                )),
            false => field.border_color(style::border()),
        })
        .child(editor.clone())
        .when(empty, |field| {
            field.child(
                div()
                    .absolute()
                    .top(style::space::S6)
                    .left(style::space::S8)
                    .ty(style::ty::UI)
                    .text_color(style::faint())
                    .child("What should change here?"),
            )
        })
        .children(maybe_target(|| id))
}

/// A button of the toolbar that goes back or forward in the page's
/// history, dimmed and inert with nowhere to go.
fn history_button(
    id: &'static str,
    glyph: Icon,
    enabled: bool,
    forward: bool,
    cx: &Context<Browser>,
) -> gpui::Stateful<Div> {
    let button = ui::icon_button(id, glyph, true);
    match enabled {
        true => button.on_click(cx.listener(move |b, _: &ClickEvent, _, cx| b.go(forward, cx))),
        false => button.opacity(0.4).cursor_default(),
    }
}

/// A quiet button of the toolbar that is words, with the key that does
/// the same.
fn text_button(id: &'static str, label: &'static str, key: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .relative()
        .flex_none()
        .h(style::height::H24)
        .pl(style::space::S8)
        .pr(style::space::S6)
        .flex()
        .items_center()
        .gap(style::space::S6)
        .rounded(style::radius::R5)
        .ty(style::ty::LABEL)
        .text_color(style::text2())
        .cursor_pointer()
        .tinted_to(style::strong())
        .child(label)
        .child(ui::kbd(key, ui::Cap::Outline))
        .children(maybe_target(|| id))
}

/// A line of trouble: what went wrong with the page, the address or the
/// note.
pub(in crate::shell) fn trouble(message: &str) -> Div {
    line(Icon::Warn, style::wait(), message)
}

/// A line under the toolbar: `glyph` in `tint`, then `message`.
fn line(glyph: Icon, tint: gpui::Rgba, message: &str) -> Div {
    div()
        .flex()
        .gap(style::space::S6)
        .ty(style::ty::LABEL)
        .text_color(style::text2())
        .child(
            div()
                .flex_none()
                .h(style::ty::LABEL.line)
                .flex()
                .items_center()
                .child(icon(glyph, style::icon::I12).text_color(tint)),
        )
        .child(
            div()
                .min_w_0()
                .child(SharedString::from(message.to_owned())),
        )
}

/// How much smaller than captured the frozen page draws, to fit `room`
/// whole: never larger, so its pixels stay sharp.
fn fit(page: Size<Pixels>, room: Size<Pixels>) -> f32 {
    if page.width <= px(0.)
        || page.height <= px(0.)
        || room.width <= px(0.)
        || room.height <= px(0.)
    {
        return 1.;
    }
    (room.width / page.width)
        .min(room.height / page.height)
        .min(1.)
}

/// Where `at` in the window is on a frozen page drawn at `pane`'s top
/// left, `scale` as large as captured.
fn on_page(at: Point<Pixels>, pane: Rect, scale: f32) -> Point<Pixels> {
    (at - pane.origin).map(|c| c / scale)
}

/// The page's address as the unfocused field shows it, over the field's
/// own text and letting presses through to it: the path gives way
/// before the host and its port do.
fn shown_page(page: &str, narrow: bool) -> Div {
    let (host, path) = page.split_at(page.find('/').unwrap_or(page.len()));
    let host = match host.strip_prefix("localhost") {
        Some(port) if narrow && port.starts_with(':') => port,
        _ => host,
    };
    let mut path = div()
        .min_w_0()
        .truncate()
        .text_color(style::muted())
        .child(SharedString::from(path.to_owned()));
    path.style().flex_shrink = Some(1000.);
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .overflow_hidden()
        .ty(style::ty::LABEL)
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(style::text())
                .child(SharedString::from(host.to_owned())),
        )
        .child(path)
}

impl Browser {
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if self.editor.read(cx).is_composing()
            || self.address.read(cx).is_composing()
            || self.row_editor.read(cx).is_composing()
            || self
                .find
                .as_ref()
                .is_some_and(|f| f.editor.read(cx).is_composing())
            // The dialog's keys are its actions.
            || self.dialog_focus.contains_focused(window, cx)
        {
            return;
        }
        // A kept note's text being edited: ↵ saves it, Esc gives it up.
        if self.notes.editing.is_some() && self.row_editor.focus_handle(cx).is_focused(window) {
            match key.key.as_str() {
                "escape" => {
                    cx.stop_propagation();
                    return self.end_edit(false, window, cx);
                }
                _ => return,
            }
        }
        if key.key == "enter"
            && key.modifiers.secondary(cx)
            && !key.modifiers.shift
            && !key.modifiers.alt
        {
            if matches!(self.mode, Mode::Frozen { crop: Some(_), .. }) {
                cx.stop_propagation();
                if !event.is_held {
                    self.keep_note(window, cx)
                }
                return;
            }
            if self.tray_sends_from_here(window, cx) {
                cx.stop_propagation();
                if !event.is_held {
                    self.send(SendMode::Steer, cx)
                }
                return;
            }
        }
        if key.key == "enter"
            && key.modifiers.alt
            && !key.modifiers.secondary(cx)
            && !key.modifiers.shift
            && (matches!(self.mode, Mode::Frozen { crop: Some(_), .. })
                || self.tray_sends_from_here(window, cx))
        {
            cx.stop_propagation();
            if !event.is_held {
                self.send(SendMode::Queue, cx)
            }
            return;
        }
        match (&self.mode, key.key.as_str()) {
            // Esc puts back the page's address and leaves the field, as
            // a browser's does.
            (Mode::Live, "escape") if self.address.focus_handle(cx).is_focused(window) => {
                cx.stop_propagation();
                self.revert_address(cx);
                self.focus(window, cx);
            }
            (Mode::Capturing | Mode::Frozen { .. }, "escape") => {
                cx.stop_propagation();
                if !event.is_held && self.delivery == Delivery::Idle {
                    self.stop_annotating(window, cx)
                }
            }
            _ => {}
        }
    }

    /// The bar over the page, as tall as the tab strip beside it so their
    /// rules meet: the address and what can be done with the page, or
    /// what marking an area waits for.
    ///
    /// Its rule lies inside its height, and at the window's top the
    /// window's own edge covers its first point, so a top inset as thick
    /// as the rule centres what it holds between the two lines.
    fn toolbar(&self, window: &Window, cx: &Context<Self>) -> Div {
        let marking = matches!(self.mode, Mode::Capturing | Mode::Frozen { .. });
        let narrow = self.narrow(window);
        let bar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(if narrow {
                style::space::S4
            } else {
                style::space::S6
            })
            .h(style::r(crate::tabs::HEIGHT))
            .px(style::space::S8)
            .pt(px(1.))
            .border_b_1()
            .ty(style::ty::LABEL)
            .text_color(style::text2())
            .map(|bar| match marking {
                true => bar
                    .bg(style::mix(style::accent(), 0.08, style::panel()))
                    .border_color(style::mix(style::accent(), 0.4, style::border())),
                false => bar.bg(style::panel()).border_color(style::border()),
            });
        let close = || {
            ui::icon_button("browser-close", Icon::X, true)
                .on_click(cx.listener(|b, _: &ClickEvent, _, cx| b.close(cx)))
        };
        // As the changes panel's own pair.
        let ends = || {
            let max = self.maximised;
            // An id each, so neither shows the other's tooltip.
            let maximise = match max {
                true => ui::icon_button("browser-restore", Icon::Restore, true),
                false => ui::icon_button("browser-maximise", Icon::Maximise, true),
            }
            .tooltip_beside(move |_, cx| {
                let label = if max {
                    "Back beside the chat"
                } else {
                    "Maximise over the chat"
                };
                crate::tooltip::any_command(
                    label,
                    &[
                        crate::prefix::Cmd::MaximiseBrowser,
                        crate::prefix::Cmd::ToggleZoom,
                    ],
                    cx,
                )
            })
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| cx.emit(Maximise(!max))));
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(style::space::S2)
                .child(maximise)
                .child(close())
        };
        // With notes kept, leaving keeps them: it is done, not cancelled.
        let done = !self.notes.notes.is_empty();
        let cancel = || {
            text_button(
                "browser-cancel",
                if done { "Done" } else { "Cancel" },
                "esc",
            )
            .on_click(cx.listener(|b, _: &ClickEvent, w, cx| b.stop_annotating(w, cx)))
        };
        let label = |text: &'static str| div().flex_1().min_w_0().truncate().child(text);
        match &self.mode {
            Mode::Address => bar.child(self.address_field(window, cx)).child(ends()),
            Mode::Live => bar
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(style::space::S2)
                        .child(history_button(
                            "browser-back",
                            Icon::ChevronLeft,
                            self.back,
                            false,
                            cx,
                        ))
                        .child(history_button(
                            "browser-forward",
                            Icon::ChevronRight,
                            self.forward,
                            true,
                            cx,
                        ))
                        .child(
                            ui::icon_button("browser-reload", Icon::Refresh, true)
                                .on_click(cx.listener(|b, _: &ClickEvent, _, cx| b.reload(cx))),
                        ),
                )
                .child(self.address_field(window, cx))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(style::space::S2)
                        .when(!self.very_narrow(window), |g| {
                            g.child(self.open_external_button(cx))
                        })
                        .child(self.page_menu_button(window, cx)),
                )
                .child(self.annotate_button(window, cx))
                .child(ends()),
            Mode::Capturing => bar
                .child(ui::spinner(style::icon::I12, style::accent()))
                .child(label("Capturing the page…"))
                .child(cancel()),
            Mode::Frozen { crop, .. } => bar
                .relative()
                .child(icon(Icon::Region, style::icon::I14).text_color(style::accent()))
                .child(label(
                    if crop.is_some() || self.notes.notes.iter().any(|n| n.frame == self.epoch) {
                        "Drag to mark another area"
                    } else {
                        "Drag to mark an area"
                    },
                ))
                .children(maybe_target(|| "browser-frozen"))
                .map(|bar| match self.delivery {
                    Delivery::Idle => bar.child(cancel()),
                    _ => bar,
                }),
        }
    }

    fn show_page_menu(&mut self, open: bool, cx: &mut Context<Self>) {
        self.page_menu = open;
        cx.notify();
    }

    /// Opens the current page in the system's default browser.
    fn open_external_button(&self, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let enabled = self.external_url().is_some();
        let button = ui::icon_button("browser-open-external", Icon::ExternalLink, enabled);
        match enabled {
            true => button
                .tooltip_beside(|_, cx| {
                    #[cfg(target_os = "macos")]
                    let browser = crate::macos::default_browser_name();
                    #[cfg(not(target_os = "macos"))]
                    let browser: Option<String> = None;
                    crate::tooltip::text(open_external_tooltip(browser.as_deref()), cx)
                })
                .on_click(cx.listener(|b, _: &ClickEvent, _, cx| b.open_external(cx))),
            false => {
                let reason = if self.server.is_some() {
                    "The server's port isn't forwarded"
                } else {
                    "Only web pages can open in the browser"
                };
                button.tooltip_beside(move |_, cx| crate::tooltip::text(reason, cx))
            }
        }
    }

    /// Freezes the page to mark an area of it, once the page has loaded,
    /// with its name and the key that does the same while the pane has
    /// room for them, and in a tooltip while it hasn't.
    fn annotate_button(&self, window: &Window, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let ready = self.annotate_blocked().is_none();
        let narrow = self.narrow(window);
        let key = crate::keymap::shortcut(crate::prefix::Cmd::AnnotatePage, cx).filter(|_| !narrow);
        div()
            .id("browser-annotate")
            .relative()
            .flex_none()
            .h(style::height::H24)
            .px(style::space::S8)
            .flex()
            .items_center()
            .gap(style::space::S6)
            .rounded(style::radius::R6)
            .border_1()
            .border_color(style::mix(style::accent(), 0.45, style::edge()))
            .bg(style::alpha(style::accent(), 0.1))
            .ty(style::ty::LABEL)
            .font_weight(FontWeight::MEDIUM)
            .text_color(style::accent())
            .child(icon(Icon::Region, style::icon::I13).text_color(style::accent()))
            .when(!narrow, |button| button.child("Annotate"))
            .when(narrow, |button| {
                button.px(style::r(4.5)).tooltip_beside(|_, cx| {
                    crate::tooltip::command("Annotate", crate::prefix::Cmd::AnnotatePage, cx)
                })
            })
            .children(key.map(|key| ui::kbd(key, ui::Cap::Outline)))
            .children(maybe_target(|| "browser-annotate"))
            .map(|button| match ready {
                true => button
                    .cursor_pointer()
                    .hover(|s| {
                        s.bg(style::alpha(style::accent(), 0.18))
                            .border_color(style::accent())
                    })
                    .active(|s| {
                        s.bg(style::alpha(style::accent(), 0.28))
                            .border_color(style::accent())
                    })
                    .on_click(cx.listener(|b, _: &ClickEvent, window, cx| b.annotate(window, cx))),
                false => button.opacity(0.45),
            })
    }

    fn open_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.address.read(cx).is_composing() {
            let url = self.address.read(cx).text().to_owned();
            self.load(&url, window, cx);
        }
    }

    /// The address as a field, as a browser's: Return opens what it
    /// holds. Unfocused over a page, it reads as the page's address, its
    /// host bright and its path dim, over the field's own text; the field
    /// stays laid out beneath, so focusing it moves nothing. A ring turns
    /// in the globe's place while the page loads.
    fn address_field(&self, window: &Window, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let handle = self.address.focus_handle(cx);
        let focused = handle.is_focused(window);
        let empty = self.address.read(cx).text().is_empty();
        let page = self.page.as_deref().filter(|_| !focused);
        let loading = self.status.as_deref() == Some(LOADING) && page.is_some();
        // A narrow pane gives the globe's room to the address, and names
        // localhost by its port alone.
        let narrow = self.narrow(window);
        let glyph = if loading {
            Some(ui::spinner(style::icon::I12, style::muted()))
        } else if narrow && page.is_some() {
            None
        } else {
            Some(
                icon(Icon::Globe, style::icon::I12)
                    .text_color(style::faint())
                    .into_any_element(),
            )
        };
        div()
            .id("browser-address-field")
            .debug_selector(|| "browser-address-field".into())
            .key_context("BrowserAddress")
            .on_action(cx.listener(|b, _: &OpenAddress, w, cx| b.open_address(w, cx)))
            .relative()
            .flex_1()
            .min_w_0()
            .h(style::height::H24)
            .pl(style::space::S8)
            .pr(style::r(3.))
            .flex()
            .items_center()
            .gap(style::space::S6)
            .rounded(style::radius::R6)
            .border_1()
            .bg(style::bg())
            .cursor_text()
            // The field's text takes its own presses first; one around it
            // focuses the field as a press on the text would.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|b, _: &MouseDownEvent, window, cx| {
                    if !b.address.focus_handle(cx).is_focused(window) {
                        b.address
                            .update(cx, |e, cx| e.focus_and_select_all(window, cx))
                    }
                }),
            )
            .map(|field| match focused {
                true => field
                    .border_color(style::accent())
                    .child(chasm_ui::focus_ring(
                        style::radius::R6,
                        px(1.),
                        px(3.),
                        style::ring().into(),
                    )),
                false => field
                    .border_color(style::border())
                    .hover(|s| s.border_color(style::edge())),
            })
            .children(glyph)
            .child(
                div()
                    .relative()
                    .flex_1()
                    // A port and its colon, before a server's name.
                    .min_w(style::r(if self.server.is_some() { 48. } else { 0. }))
                    .child(
                        div()
                            .when(page.is_some(), |text| text.opacity(0.))
                            .child(self.address.clone()),
                    )
                    .when(empty && page.is_none(), |field| {
                        field.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .ty(style::ty::LABEL)
                                .text_color(style::faint())
                                .child("localhost:3000"),
                        )
                    })
                    .children(page.map(|page| shown_page(page, narrow)))
                    .children(maybe_target(|| "browser-url")),
            )
            .children(self.server_tag(focused))
            .when(focused || self.page.is_none(), |field| {
                field.child(
                    div()
                        .id("browser-go")
                        .relative()
                        .flex_none()
                        .rounded(style::radius::R4)
                        .cursor_pointer()
                        .tinted()
                        .on_click(cx.listener(|b, _: &ClickEvent, w, cx| b.open_address(w, cx)))
                        .child(ui::kbd("↵", ui::Cap::Outline))
                        .children(maybe_target(|| "browser-go")),
                )
            })
            .children(maybe_target(|| "browser-address"))
    }

    /// Page actions menu: Find on page, Appearance, Clear browser data, plus
    /// Open in `<Browser>` when the pane is too narrow for its own button.
    fn page_menu_button(&self, window: &Window, cx: &Context<Self>) -> Div {
        let chosen = PageAppearance::get(cx);
        let owner = (cx.entity_id(), "browser-page-menu");
        let this = cx.entity().downgrade();
        let include_open = self.very_narrow(window);
        let menu = self.page_menu.then(|| {
            let mut items: Vec<MenuItem<PageAction>> = Vec::new();
            if include_open {
                #[cfg(target_os = "macos")]
                let browser = crate::macos::default_browser_name();
                #[cfg(not(target_os = "macos"))]
                let browser: Option<String> = None;
                items.push(
                    MenuItem::action(
                        open_external_tooltip(browser.as_deref()),
                        PageAction::OpenExternal,
                    )
                    .enabled(self.external_url().is_some()),
                );
                items.push(MenuItem::separator());
            }
            let mut find = MenuItem::action("Find on page", PageAction::Find);
            if let Some(key) = crate::keymap::shortcut(crate::prefix::Cmd::Find, cx) {
                find = find.detail(key);
            }
            items.push(find);
            items.push(MenuItem::separator());
            items.push(MenuItem::heading("Appearance"));
            for choice in PageAppearance::ALL {
                items.push(
                    MenuItem::action(choice.label(), PageAction::Appearance(choice))
                        .checked(choice == chosen),
                );
            }
            items.push(MenuItem::separator());
            let clear_label = match self.project_name.as_deref() {
                Some(name) => format!("Clear browser data for {name}"),
                None => "Clear browser data".to_owned(),
            };
            items.push(
                MenuItem::action(clear_label, PageAction::ClearData)
                    .enabled(self.project.is_some()),
            );

            let (picked, dismissed) = (this.clone(), this.clone());
            let panel = menu_panel(
                &items,
                move |action: PageAction, window, cx| {
                    picked
                        .update(cx, |b, cx| {
                            b.show_page_menu(false, cx);
                            match action {
                                PageAction::OpenExternal => b.open_external(cx),
                                PageAction::Find => b.open_find(window, cx),
                                PageAction::Appearance(choice) => {
                                    if choice != PageAppearance::get(cx) {
                                        cx.set_global(choice);
                                    }
                                }
                                PageAction::ClearData => {
                                    if let Some(project) = b.project.clone() {
                                        cx.emit(ClearData(project));
                                    }
                                }
                            }
                        })
                        .ok();
                },
                move |_, cx| {
                    dismissed
                        .update(cx, |b, cx| b.show_page_menu(false, cx))
                        .ok();
                },
            )
            .owner(owner);
            anchored_menu(panel)
                .id("browser-page-menu")
                .anchor(gpui::Anchor::TopLeft)
                .offset_y(style::r(4.))
        });
        let forced = chosen != PageAppearance::Auto;
        div()
            .relative()
            .flex_none()
            .child(
                ui::icon_button("browser-page-menu", Icon::More, true)
                    .when(self.page_menu, |button| button.bg(style::hover()))
                    .when(forced, |button| {
                        button.child(
                            div()
                                .absolute()
                                .top(style::r(4.))
                                .right(style::r(4.))
                                .size(style::r(4.))
                                .rounded_full()
                                .bg(style::accent()),
                        )
                    })
                    .tooltip_beside(move |_, cx| {
                        let label = if forced {
                            format!("Page actions · {} appearance", chosen.label())
                        } else {
                            "Page actions".to_owned()
                        };
                        crate::tooltip::text(label, cx)
                    })
                    .on_menu_click(owner, move |_, _, cx| {
                        this.update(cx, |b, cx| b.show_page_menu(true, cx)).ok();
                    }),
            )
            .children(menu)
    }

    /// Whether the toolbar is short of room, which a server's name takes
    /// some of.
    pub(super) fn narrow(&self, window: &Window) -> bool {
        let room = NARROW + if self.server.is_some() { 160. } else { 0. };
        self.bounds.get().size.width < style::r(room).to_pixels(window.rem_size())
    }

    /// Whether the toolbar is at minimum width and folds Open into `⋯`.
    fn very_narrow(&self, window: &Window) -> bool {
        let room = VERY_NARROW + if self.server.is_some() { 160. } else { 0. };
        self.bounds.get().size.width < style::r(room).to_pixels(window.rem_size())
    }

    /// The server the address is on, and the port here that stands for its
    /// own if the numbers differ.
    fn server_tag(&self, focused: bool) -> Option<gpui::Stateful<Div>> {
        let server = self.server.as_ref()?;
        let page = server.page().filter(|_| !focused);
        let said = page.map_or_else(
            || format!("On {}", server.name()),
            |f| crate::remote_ports::arrow(server.name(), f),
        );
        let stands = page.filter(|f| f.local != f.remote);
        Some(
            div()
                .id("browser-server")
                .debug_selector(|| "browser-server".into())
                .relative()
                .min_w_0()
                .max_w(style::r(180.))
                .truncate()
                .ty(style::ty::LABEL)
                .text_color(style::muted())
                .child(match stands {
                    Some(f) => format!("{} · via :{}", server.name(), f.local),
                    None => server.name().to_owned(),
                })
                .tooltip(move |_, cx| crate::tooltip::text(said.clone(), cx))
                .children(maybe_target(|| "browser-server")),
        )
    }

    /// The servers listening in the chat's worktree or started by its
    /// agent, each with the command that runs it.
    fn servers(&self, cx: &Context<Self>) -> Vec<gpui::Stateful<Div>> {
        let Some(jobs) = crate::resources::Latest::get_for(self.owner_host.id(), cx) else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for (p, job, url) in self.own_servers(&jobs) {
            let id = SharedString::from(format!(
                "browser-port-{}-{}-{}",
                p.listener.port, job.pid, job.start_us
            ));
            let command = match &job.worktree {
                Some(tree) => format!(
                    "{} · {}",
                    tree.path.rsplit('/').next().unwrap_or_default(),
                    job.command
                ),
                None => job.command.clone(),
            };
            rows.push(
                div()
                    .id(id.clone())
                    .debug_selector(|| id.to_string())
                    .group(id.clone())
                    .relative()
                    .h(style::height::H32)
                    .px(style::space::S10)
                    .flex()
                    .items_center()
                    .gap(style::space::S8)
                    .when(!rows.is_empty(), |row| {
                        row.border_t_1().border_color(style::border())
                    })
                    .cursor_pointer()
                    .tinted()
                    .child(
                        div()
                            .flex_none()
                            .size(style::r(6.))
                            .rounded_full()
                            .bg(style::run()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .ty(style::ty::CODE)
                            .text_color(style::text())
                            .child(p.raw_host()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(style::faint())
                            .child(SharedString::from(command))
                            .beside(style::ty::CAPTION.mono(), style::ty::CODE),
                    )
                    .child(
                        icon(Icon::ChevronRight, style::icon::I12)
                            .text_color(style::faint())
                            .group_hover(id.clone(), |s| s.text_color(style::text())),
                    )
                    .children(maybe_target(|| id))
                    .on_click(cx.listener(move |b, _: &ClickEvent, w, cx| {
                        if crate::resources::Latest::get_for(b.owner_host.id(), cx)
                            .is_some_and(|s| p.is_current(&s))
                        {
                            b.load(&url, w, cx);
                        } else {
                            cx.notify();
                        }
                    })),
            );
        }
        rows
    }

    /// What shows under the address field before a page does: what the
    /// pane is for, and the servers a click opens.
    fn start(&self, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let servers = self.servers(cx);
        let there = self.server.as_ref().map(server::Server::name);
        let heading = |text: &'static str| {
            div()
                .ty(style::ty::CAPTION)
                .font_weight(FontWeight::MEDIUM)
                .text_color(style::faint())
                .child(text)
        };
        let column = div()
            .w_full()
            .max_w(style::r(420.))
            .px(style::space::S20)
            .pt(style::r(36.))
            .pb(style::space::S20)
            .flex()
            .flex_col()
            .gap(style::space::S16)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(style::space::S8)
                    .child(
                        div()
                            .flex_none()
                            .size(style::r(34.))
                            .mb(style::space::S4)
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(style::radius::R9)
                            .border_1()
                            .border_color(style::border())
                            .bg(style::panel())
                            .child(icon(Icon::Globe, style::r(18.)).text_color(style::muted())),
                    )
                    .child(
                        div()
                            .ty(style::ty::TITLE)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(style::strong())
                            .child(match there {
                                Some(name) => format!("Open a page from {name}"),
                                None => "Open a local page".to_owned(),
                            }),
                    )
                    .child(
                        div()
                            .ty(style::ty::UI)
                            .text_color(style::muted())
                            .child(INTRO),
                    ),
            )
            .child(if servers.is_empty() {
                div()
                    .flex()
                    .flex_col()
                    .gap(style::space::S6)
                    .child(heading("No servers available for preview"))
                    .child(
                        div()
                            .ty(style::ty::LABEL)
                            .text_color(style::muted())
                            .child(match there {
                                Some(_) => "Start one in this worktree, or type its address. Worktrees that share a port need different ones.",
                                None => "If worktrees share a port, use Open port… for a named URL or choose different ports.",
                            }),
                    )
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap(style::space::S8)
                    .child(heading("Running in this worktree"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .rounded(style::radius::R8)
                            .border_1()
                            .border_color(style::border())
                            .bg(style::panel())
                            .overflow_hidden()
                            .children(servers),
                    )
            });
        div()
            .id("browser-start")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .child(column)
    }

    /// Starts a new area at the press. An area already marked gives way
    /// to it, and the note's text stays.
    fn start_drag(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.delivery != Delivery::Idle {
            return;
        }
        let at = self.on_page(event.position);
        let Mode::Frozen {
            drag, crop, size, ..
        } = &mut self.mode
        else {
            return;
        };
        // Beside a page drawn smaller than its pane there is nothing to
        // mark, and what is marked stays.
        if at.x > size.width || at.y > size.height {
            return;
        }
        if let Some(crop) = crop.take() {
            // A window being updated rejoins the app's window list after dispatch.
            cx.defer(move |cx| cx.drop_image(crop.image, None));
        }
        *drag = Some((at, at));
        self.error = None;
        self.focus(window, cx);
        cx.notify();
    }

    fn finish_drag(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Mode::Frozen {
            frame,
            size,
            drag,
            crop,
        } = &mut self.mode
        else {
            return;
        };
        if crop.is_some() {
            return;
        }
        let Some((a, b)) = drag else { return };
        let scale = self.scale.get();
        *b = on_page(event.position, self.bounds.get(), scale);
        let rect = capture::selection(*a, *b, *size);
        // A click that slipped a little, as it shows.
        let least = px(4.) / scale;
        if rect.size.width < least || rect.size.height < least {
            *drag = None;
        } else {
            *crop = frame.crop(*size, rect);
            if crop.is_some() {
                window.focus(&self.editor.focus_handle(cx), cx);
            } else {
                *drag = None;
                self.error = Some("Could not crop the image. Select again.".into());
            }
        }
        cx.notify();
    }

    /// Where the pane's point `at` is on the frozen page as drawn.
    fn on_page(&self, at: Point<Pixels>) -> Point<Pixels> {
        on_page(at, self.bounds.get(), self.scale.get())
    }

    /// The frozen page dimmed around `selection`, the area's outline and
    /// if `measured` its size, which tells a gap or a control's measure
    /// while dragging. Both are in the page's pixels, drawn `scale` as
    /// large.
    fn marked(
        &self,
        selection: Rect,
        size: Size<Pixels>,
        scale: f32,
        measured: bool,
        window: &Window,
    ) -> Vec<Div> {
        // GPUI rounds absolute positions and lengths independently. Snap
        // both corners first so adjacent shades meet on the same pixel
        // even when the pointer is between pixels.
        let shown = |at: Point<Pixels>| window.pixel_snap_point(at.map(|c| c * scale));
        let rect = Rect::from_corners(shown(selection.origin), shown(selection.bottom_right()));
        let far = shown(gpui::point(size.width, size.height));
        let size = gpui::size(far.x, far.y);
        let shade = |left: Pixels, top: Pixels, width: Pixels, height: Pixels| {
            div()
                .absolute()
                .left(left)
                .top(top)
                .w(width)
                .h(height)
                .bg(veil(0.42))
        };
        let badge_height = px(18.);
        // Over the area's corner, or inside it at the page's top.
        let badge_top = match rect.origin.y >= badge_height + px(4.) {
            true => rect.origin.y - badge_height - px(4.),
            false => rect.origin.y + px(4.),
        };
        let mut marked = vec![
            shade(px(0.), px(0.), size.width, rect.origin.y),
            shade(
                px(0.),
                rect.bottom(),
                size.width,
                size.height - rect.bottom(),
            ),
            shade(px(0.), rect.origin.y, rect.origin.x, rect.size.height),
            shade(
                rect.right(),
                rect.origin.y,
                size.width - rect.right(),
                rect.size.height,
            ),
            // A dark hairline around the accent keeps it on a page of any
            // colour.
            div()
                .absolute()
                .left(rect.origin.x - px(1.))
                .top(rect.origin.y - px(1.))
                .w(rect.size.width + px(2.))
                .h(rect.size.height + px(2.))
                .border_1()
                .border_color(veil(0.5)),
            div()
                .absolute()
                .left(rect.origin.x)
                .top(rect.origin.y)
                .w(rect.size.width)
                .h(rect.size.height)
                .border_1()
                .border_color(style::accent()),
        ];
        let badge = measured.then(|| {
            div()
                .absolute()
                .left(rect.origin.x.min(size.width - px(72.)).max(px(0.)))
                .top(badge_top)
                .h(badge_height)
                .px(style::space::S5)
                .flex()
                .items_center()
                .rounded(style::radius::R4)
                .bg(style::accent())
                .ty(style::ty::MICRO)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(style::on_accent())
                .whitespace_nowrap()
                .child(format!(
                    "{} × {}",
                    f32::from(selection.size.width).round(),
                    f32::from(selection.size.height).round()
                ))
        });
        marked.extend(badge);
        marked
    }

    /// The note for the marked area, a card beside it: under it where
    /// there is room, else over it, else over its lower part.
    fn note(&self, crop: &Crop, rect: Rect, window: &Window, cx: &Context<Self>) -> Div {
        let rem = window.rem_size();
        let bounds = self.bounds.get().size;
        let gap = style::r(NOTE_GAP).to_pixels(rem);
        let width = style::r(NOTE_WIDTH)
            .to_pixels(rem)
            .min(bounds.width - gap * 2.)
            .max(px(0.));
        let quote = if crop.quotes { QUOTE_HEIGHT } else { 0. };
        let working = self.working;
        let extra = if working { 26. } else { 0. };
        let height = style::r(NOTE_HEIGHT + quote + extra).to_pixels(rem);
        let left = rect.origin.x.min(bounds.width - width - gap).max(gap);
        let below = rect.bottom() + gap;
        let sending = self.delivery != Delivery::Idle;
        let kept = self.notes.notes.len();
        let send = ui::button(
            "browser-send",
            match (sending, working, kept) {
                (true, _, _) => "Sending…".to_owned(),
                (false, true, 0) => "Steer".to_owned(),
                (false, true, kept) => format!("Steer {}", kept + 1),
                (false, false, 0) => "Send".to_owned(),
                (false, false, kept) => format!("Send {}", kept + 1),
            },
            ui::Tone::Primary,
            !sending,
        )
        .when(working, |b| b.px(style::space::S9).gap(style::space::S5))
        .relative()
        .children(maybe_target(|| "browser-send"))
        .when(!sending, |button| {
            button
                .child(ui::kbd(SEND_KEY, ui::Cap::OnAccent))
                .on_click(cx.listener(|b, _: &ClickEvent, _, cx| b.send(SendMode::Steer, cx)))
        });
        let queue = working.then(|| {
            ui::button(
                "browser-queue",
                match kept {
                    0 => "Queue".to_owned(),
                    kept => format!("Queue {}", kept + 1),
                },
                ui::Tone::Secondary,
                !sending,
            )
            .px(style::space::S9)
            .gap(style::space::S5)
            .relative()
            .children(maybe_target(|| "browser-queue"))
            .when(!sending, |button| {
                button
                    .child(ui::kbd(QUEUE_KEY, ui::Cap::Fill))
                    .on_click(cx.listener(|b, _: &ClickEvent, _, cx| b.send(SendMode::Queue, cx)))
            })
        });
        let thumb_and_summary = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(style::space::S6)
            .ty(style::ty::CAPTION)
            .text_color(style::faint())
            .child(
                div()
                    .flex_none()
                    .w(style::r(24.))
                    .h(style::r(18.))
                    .rounded(style::radius::R3)
                    .border_1()
                    .border_color(style::edge())
                    .overflow_hidden()
                    .child(
                        img(crop.image.clone())
                            .size_full()
                            .object_fit(gpui::ObjectFit::Cover),
                    ),
            )
            .when(!crop.quotes, |line| {
                line.child(div().min_w_0().truncate().child(crop.summary.clone()))
            });
        let keep = self
            .keep_button(sending, cx)
            .when(working, |b| b.px(style::space::S9).gap(style::space::S5));
        let footer = if working {
            div()
                .flex()
                .flex_col()
                .gap(style::space::S6)
                .child(div().flex().items_center().child(thumb_and_summary))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap(style::space::S6)
                        .child(keep)
                        .children(queue)
                        .child(send),
                )
        } else {
            div()
                .flex()
                .items_center()
                .gap(style::space::S8)
                .child(thumb_and_summary)
                .child(keep)
                .child(send)
        };
        div()
            .absolute()
            .left(left)
            .map(|card| {
                if below + height <= bounds.height {
                    card.top(below)
                } else if rect.origin.y >= height + gap {
                    card.bottom(bounds.height - rect.origin.y + gap)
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
            // A press on the card is not one on the page under it.
            .occlude()
            .cursor_default()
            .key_context("BrowserNoteCard")
            .on_action(cx.listener(|b, _: &SendNote, _, cx| b.send(SendMode::Steer, cx)))
            .children(maybe_target(|| "browser-note"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(style::space::S6)
                    .ty(style::ty::CAPTION)
                    .text_color(style::muted())
                    .child(icon(Icon::Messages, style::icon::I12).text_color(style::faint()))
                    .child(div().flex_none().child(match kept {
                        0 => "Note to".to_owned(),
                        kept => format!("Note {} to", kept + 1),
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(style::text())
                            .child(SharedString::from(self.title.clone())),
                    ),
            )
            // The picture can't always tell which of its words are meant.
            .when(crop.quotes, |card| {
                card.child(
                    div()
                        .pl(style::space::S8)
                        .border_l_2()
                        .border_color(style::edge())
                        .ty(style::ty::CAPTION)
                        .text_color(style::muted())
                        .line_clamp(2)
                        .text_ellipsis()
                        .child(crop.summary.clone()),
                )
            })
            .child(comment_field(&self.editor, "browser-comment", window, cx))
            .children(self.error.as_deref().map(trouble))
            .child(footer)
    }
}

impl Browser {
    /// The card's Add note: keeps its note for later and marks another.
    /// At the most notes a prompt takes, it says so instead.
    fn keep_button(&self, sending: bool, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let room = self.notes.has_room();
        let enabled = room && !sending;
        ui::button("browser-keep", "Add note", ui::Tone::Secondary, enabled)
            .relative()
            .children(maybe_target(|| "browser-keep"))
            .child(ui::kbd(notes::KEEP_KEY, ui::Cap::Fill))
            .map(|button| match enabled {
                true => button
                    .on_click(cx.listener(|b, _: &ClickEvent, window, cx| b.keep_note(window, cx))),
                false if !room => button.tooltip(|_, cx| {
                    crate::tooltip::text(
                        format!("One prompt takes at most {} notes.", notes::MAX_NOTES),
                        cx,
                    )
                }),
                false => button,
            })
    }

    /// Names the ports the page couldn't reach on its server, and forwards
    /// them.
    fn forward_offer(&self, server: &server::Server, cx: &Context<Self>) -> Option<Div> {
        let ports: Vec<_> = server.offered().iter().map(u16::to_string).collect();
        let (last, rest) = ports.split_last()?;
        let (noun, ports) = match rest {
            [] => ("port", last.clone()),
            _ => ("ports", format!("{} and {last}", rest.join(", "))),
        };
        let bar = div()
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .px(style::space::S10)
            .py(style::space::S6)
            .bg(style::panel_low())
            .border_b_1()
            .border_color(style::border())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .ty(style::ty::LABEL)
                    .text_color(style::text())
                    .child(format!(
                        "The page couldn't reach {noun} {ports} on {}.",
                        server.name()
                    )),
            )
            .child(
                ui::button(
                    "browser-forward-ports",
                    format!("Forward {ports}"),
                    ui::Tone::Secondary,
                    !server.forwarding(),
                )
                .relative()
                .debug_selector(|| "browser-forward-ports".into())
                .children(maybe_target(|| "browser-forward-ports"))
                .on_click(cx.listener(|b, _: &ClickEvent, _, cx| b.forward_offered(cx))),
            );
        Some(bar)
    }

    /// Asks whether to close the pane and discard the notes kept.
    fn confirm_close_banner(&self, cx: &Context<Self>) -> Div {
        let count = self.notes.notes.len();
        div()
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .px(style::space::S10)
            .py(style::space::S6)
            .bg(style::panel_low())
            .border_b_1()
            .border_color(style::border())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .ty(style::ty::LABEL)
                    .text_color(style::text())
                    .child(match count {
                        1 => "Discard 1 note?".to_owned(),
                        n => format!("Discard {n} notes?"),
                    }),
            )
            .child(
                ui::button("browser-keep-notes", "Keep", ui::Tone::Secondary, true).on_click(
                    cx.listener(|b, _: &ClickEvent, _, cx| {
                        b.confirm_close = false;
                        cx.notify()
                    }),
                ),
            )
            .child(
                ui::button("browser-discard-notes", "Discard", ui::Tone::Primary, true)
                    .relative()
                    .children(maybe_target(|| "browser-discard-notes"))
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(Close))),
            )
            .children(maybe_target(|| "browser-confirm-close"))
    }
}

impl Browser {
    /// The page's alert, confirm or prompt, under the toolbar: who asks,
    /// what, a prompt's field, and its buttons. ↵ answers OK and Esc
    /// Cancel. The page waits until then.
    fn dialog_banner(
        &self,
        dialog: &Dialog,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let asker = match self.page.as_deref() {
            Some(page) => format!("{} says", page.split('/').next().unwrap_or(page)),
            None => "The page says".to_owned(),
        };
        let field = (dialog.ask == Ask::Prompt).then(|| {
            let focused = self.dialog_field.focus_handle(cx).is_focused(window);
            div()
                .relative()
                .px(style::space::S8)
                .py(style::space::S6)
                .rounded(style::radius::R6)
                .border_1()
                .bg(style::bg())
                .map(|field| match focused {
                    true => field
                        .border_color(style::accent())
                        .child(chasm_ui::focus_ring(
                            style::radius::R6,
                            px(1.),
                            px(3.),
                            style::ring().into(),
                        )),
                    false => field.border_color(style::border()),
                })
                .child(self.dialog_field.clone())
                .children(maybe_target(|| "browser-dialog-field"))
        });
        let cancel = (dialog.ask != Ask::Alert).then(|| {
            ui::button("browser-dialog-cancel", "Cancel", ui::Tone::Secondary, true)
                .relative()
                .children(maybe_target(|| "browser-dialog-cancel"))
                .on_click(cx.listener(|b, _: &ClickEvent, w, cx| b.answer_dialog(false, w, cx)))
        });
        div()
            .id("browser-dialog")
            .key_context("BrowserDialog")
            .track_focus(&self.dialog_focus)
            .on_action(cx.listener(|b, _: &AcceptDialog, w, cx| b.answer_dialog(true, w, cx)))
            .on_action(cx.listener(|b, _: &CancelDialog, w, cx| b.answer_dialog(false, w, cx)))
            .relative()
            .flex_none()
            .flex()
            .flex_col()
            .gap(style::space::S6)
            .px(style::space::S10)
            .py(style::space::S8)
            .bg(style::panel_low())
            .border_b_1()
            .border_color(style::border())
            .child(
                div()
                    .ty(style::ty::CAPTION)
                    .text_color(style::muted())
                    .truncate()
                    .child(asker),
            )
            .when(!dialog.message.is_empty(), |banner| {
                banner.child(
                    div()
                        .ty(style::ty::UI)
                        .text_color(style::text())
                        .line_clamp(8)
                        .child(SharedString::from(dialog.message.clone())),
                )
            })
            .children(field)
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(style::space::S8)
                    .children(cancel)
                    .child(
                        ui::button("browser-dialog-ok", "OK", ui::Tone::Primary, true)
                            .relative()
                            .children(maybe_target(|| "browser-dialog-ok"))
                            .on_click(
                                cx.listener(|b, _: &ClickEvent, w, cx| {
                                    b.answer_dialog(true, w, cx)
                                }),
                            ),
                    ),
            )
            .children(maybe_target(|| "browser-dialog"))
    }
}

impl Render for Browser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let visible = matches!(self.mode, Mode::Live | Mode::Capturing) && !self.hidden();
        let input = self.takes_input();
        let host = Rc::downgrade(&self.host);
        let bounds = self.bounds.clone();
        self.return_dialog_keys(window, cx);
        if self.annotate_when_shown.get() && self.takes_input() {
            self.annotate_when_shown.set(false);
            // Once the page is as the frame after this paints it.
            cx.on_next_frame(window, |b, window, cx| b.annotate(window, cx));
        }
        let mut body = div().flex_1().min_h_0().relative().overflow_hidden().child(
            gpui::canvas(
                move |r, w, _| {
                    // What renders from the pane's size, the frozen page
                    // and the note, renders again once it changes.
                    if bounds.get().size != r.size {
                        w.request_animation_frame();
                    }
                    bounds.set(r);
                    r.intersect(&w.content_mask().bounds)
                },
                move |_, r, w, cx| {
                    let Some(host) = host.upgrade() else { return };
                    if visible && r.size.width > px(0.) && r.size.height > px(0.) {
                        host.show(r, input, w)
                    } else {
                        host.hide(cx)
                    }
                },
            )
            .absolute()
            .inset_0(),
        );
        #[cfg(target_os = "linux")]
        if visible {
            body = body.child(self.page(cx));
        }
        // The note says what is wrong with it; the rest shows under the bar.
        let mut noted = false;
        match &self.mode {
            Mode::Address => body = body.child(self.start(cx)),
            Mode::Frozen {
                frame,
                size,
                drag,
                crop,
            } => {
                let scale = fit(*size, self.bounds.get().size);
                self.scale.set(scale);
                let marking = self.delivery == Delivery::Idle;
                let page = div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(size.width * scale)
                    .h(size.height * scale)
                    .when(marking, |page| page.cursor(gpui::CursorStyle::Crosshair))
                    .child(
                        img(frame.image.clone())
                            .object_fit(gpui::ObjectFit::Fill)
                            .size_full(),
                    );
                body = body
                    .child(page)
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::start_drag))
                    .on_mouse_move(cx.listener(|b, e: &MouseMoveEvent, _, cx| {
                        #[cfg(target_os = "macos")]
                        if b.delivery == Delivery::Idle
                            && let Mode::Frozen { size, .. } = &b.mode
                        {
                            let at = on_page(e.position, b.bounds.get(), b.scale.get());
                            if at.x >= px(0.)
                                && at.y >= px(0.)
                                && at.x <= size.width
                                && at.y <= size.height
                            {
                                b.host.sync_cursor();
                            }
                        }
                        if e.pressed_button == Some(MouseButton::Left)
                            && let Mode::Frozen {
                                drag: Some((_, end)),
                                crop: None,
                                ..
                            } = &mut b.mode
                        {
                            *end = on_page(e.position, b.bounds.get(), b.scale.get());
                            cx.notify();
                        }
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::finish_drag))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::finish_drag));
                let pins = self.pins(scale, window, cx);
                match drag {
                    Some((start, end)) => {
                        let rect = capture::selection(*start, *end, *size);
                        let measured = !crop.as_ref().is_some_and(|crop| crop.quotes);
                        body = body
                            .children(self.marked(rect, *size, scale, measured, window))
                            .children(pins);
                        if let Some(crop) = crop {
                            noted = true;
                            let shown = Rect::from_corners(
                                rect.origin.map(|c| c * scale),
                                rect.bottom_right().map(|c| c * scale),
                            );
                            body = body.child(self.note(crop, shown, window, cx))
                        }
                    }
                    // A light veil says the page is held still, under the
                    // pins of the notes kept.
                    None => {
                        body = body
                            .child(div().absolute().inset_0().bg(veil(0.2)))
                            .children(pins)
                    }
                }
            }
            Mode::Live => {
                if self.annotate_blocked().is_none() {
                    body = body
                        .children(maybe_target(|| "browser-ready"))
                        .children(self.comment_button(window, cx));
                }
                body = body.children(self.find_bar(window, cx));
            }
            _ => {}
        }
        let live = matches!(self.mode, Mode::Live | Mode::Capturing);
        // A send that failed without a card says so in the tray, beside
        // the notes it was for.
        let error = self.error.as_deref().filter(|_| !noted);
        let (error, tray_error) = match error {
            Some(e) if e.starts_with("Not sent.") && !self.notes.notes.is_empty() => {
                (None, Some(e))
            }
            e => (e, None),
        };
        let tray = self.tray(tray_error, window, cx);
        // While marking it lies over the bottom of the frozen picture,
        // which keeps its size so areas and pins stay put; over the live
        // page it is docked, and the page is shorter for it.
        let (docked, tray) = match matches!(self.mode, Mode::Frozen { .. }) {
            true => (None, tray),
            false => (tray, None),
        };
        if let Some(tray) = tray {
            body = body.child(div().absolute().left_0().right_0().bottom_0().child(tray));
        }
        let pane_height = self.pane_height.clone();
        let away = self.away(cx).filter(|_| live);
        let refused = self.server.as_ref().map(server::Server::only);
        let status = error.or(self
            .status
            .as_deref()
            .filter(|status| live && away.is_none() && *status != LOADING));
        let unavailable = self.server.as_ref().and_then(server::Server::unavailable);
        let quiet = status.is_none() && away.is_none() && live;
        let notice = (self.notice.as_deref())
            .into_iter()
            .chain(unavailable.as_deref())
            .filter(move |_| quiet);
        let offer = (self.server.as_ref())
            .filter(|_| self.status.is_none() && away.is_none() && live)
            .and_then(|server| self.forward_offer(server, cx));
        let pane = div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(style::bg())
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key))
            // As the toolbar's button, which only a live page has: a
            // frozen one waits for its note.
            .on_action(cx.listener(|b, _: &Reload, _, cx| {
                if matches!(b.mode, Mode::Live) {
                    b.reload(cx)
                }
            }))
            .on_action(cx.listener(|b, _: &FocusAddress, w, cx| b.focus_address(w, cx)))
            .on_action(cx.listener(|b, _: &GoBack, _, cx| b.go(false, cx)))
            .on_action(cx.listener(|b, _: &GoForward, _, cx| b.go(true, cx)))
            .on_action(cx.listener(|b, _: &find::Find, w, cx| b.open_find(w, cx)))
            .on_action(cx.listener(|b, _: &find::FindNext, _, cx| b.step_find(true, cx)))
            .on_action(cx.listener(|b, _: &find::FindPrevious, _, cx| b.step_find(false, cx)))
            .on_action(cx.listener(|b, _: &find::CloseFind, w, cx| b.close_find(w, cx)))
            .map(|pane| {
                #[cfg(target_os = "macos")]
                {
                    fn on_edit<A: gpui::Action>(
                        op: host::Edit,
                        cx: &Context<Browser>,
                    ) -> impl Fn(&A, &mut Window, &mut gpui::App) + 'static {
                        cx.listener(move |b, _: &A, _, cx| {
                            if !b.host.edit(op) {
                                cx.propagate();
                            }
                        })
                    }
                    pane.on_action(on_edit::<chasm_editor::Undo>(host::Edit::Undo, cx))
                        .on_action(on_edit::<chasm_editor::Redo>(host::Edit::Redo, cx))
                        .on_action(on_edit::<chasm_editor::Cut>(host::Edit::Cut, cx))
                        .on_action(on_edit::<chasm_editor::Copy>(host::Edit::Copy, cx))
                        .on_action(on_edit::<chasm_editor::Paste>(host::Edit::Paste, cx))
                        .on_action(on_edit::<chasm_editor::PasteAsText>(
                            host::Edit::PasteAsPlainText,
                            cx,
                        ))
                        .on_action(on_edit::<chasm_editor::Delete>(host::Edit::Delete, cx))
                        .on_action(on_edit::<chasm_editor::SelectAll>(
                            host::Edit::SelectAll,
                            cx,
                        ))
                }
                #[cfg(not(target_os = "macos"))]
                pane
            })
            .relative()
            .child(
                gpui::canvas(
                    move |r, _, _| pane_height.set(r.size.height),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(crate::titlebar::fit_corners(self.toolbar(window, cx)))
            .when(self.confirm_close && !self.notes.notes.is_empty(), |pane| {
                pane.child(self.confirm_close_banner(cx))
            })
            .children((self.dialog.as_ref()).map(|dialog| self.dialog_banner(dialog, window, cx)))
            .children(away.map(|message| {
                trouble(&message)
                    .relative()
                    .flex_none()
                    .px(style::space::S10)
                    .py(style::space::S6)
                    .bg(style::panel_low())
                    .border_b_1()
                    .border_color(style::border())
                    .children(maybe_target(|| "browser-away"))
            }))
            .children(status.map(|message| {
                trouble(match &refused {
                    Some(refused) if message == NOT_LOCAL => refused,
                    _ => message,
                })
                .relative()
                .flex_none()
                .px(style::space::S10)
                .py(style::space::S6)
                .bg(style::panel_low())
                .border_b_1()
                .border_color(style::border())
                .when(message == NOT_LOCAL, |line| {
                    line.children(maybe_target(|| "browser-blocked"))
                })
            }))
            .children(notice.map(|message| {
                line(Icon::ArrowUpRight, style::muted(), message)
                    .relative()
                    .flex_none()
                    .px(style::space::S10)
                    .py(style::space::S6)
                    .bg(style::panel_low())
                    .border_b_1()
                    .border_color(style::border())
                    .children(maybe_target(|| "browser-notice"))
            }))
            .children(offer)
            .child(body)
            .children(docked);
        crate::titlebar::fit_corners(pane)
    }
}
