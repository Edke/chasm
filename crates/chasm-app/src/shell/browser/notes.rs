//! Notes kept for later: areas marked on the page, each with what should
//! change there, collected in a tray at the bottom of the pane and sent
//! together as one prompt. The tray shows only while notes are kept.

use super::*;
use crate::chat::ui;
use crate::dev_control::maybe_target;
use crate::style::Pressable;
use chasm_ui::fade::Hover;
use gpui::{FontWeight, ScrollHandle, img};

/// The most notes one prompt takes: one crop each, within the prompt's
/// attachments.
pub(super) const MAX_NOTES: usize = chasm_model::MAX_ATTACHMENTS;
/// How much of the pane's height the open tray takes at most before its
/// rows scroll.
const MOST_OF_PANE: f32 = 0.42;
/// The key that keeps the card's note in the tray and marks another.
pub(super) const KEEP_KEY: &str = chasm_editor::by_platform!("⌘↵", "⌃↵");
/// The key that sends (or steers) kept notes from the tray, where ↵ edits a note.
const TRAY_SEND_KEY: &str = chasm_editor::by_platform!("⌘↵", "⌃↵");

/// An area marked on the page and what should change there.
pub(super) struct Note {
    pub id: u64,
    pub crop: Crop,
    /// The area on the page it was marked on, in the page's pixels.
    pub rect: Rect,
    /// The freeze it was marked in ([`Browser::epoch`]): only a note of
    /// the frame now frozen has a pin, since the page may have changed
    /// since another.
    pub frame: u64,
    /// The page's address as the toolbar showed it.
    pub address: Option<String>,
    pub text: String,
}

/// The kept notes and how the tray shows them.
#[derive(Default)]
pub(super) struct Tray {
    pub notes: Vec<Note>,
    /// The rows show, not only the header.
    pub open: bool,
    /// What the last removal took, each at its place, for Undo.
    removed: Vec<(usize, Note)>,
    next: u64,
    /// The note whose text is a field.
    pub editing: Option<u64>,
    /// The row the keyboard is on while the tray has it.
    pub selected: usize,
    /// The note whose row or pin the pointer is on.
    pub hovered: Option<u64>,
    pub scroll: ScrollHandle,
}

impl Tray {
    pub fn push(&mut self, mut note: Note) {
        self.next += 1;
        note.id = self.next;
        self.notes.push(note);
        self.open = true;
    }

    /// Whether one more note can be marked beside the kept ones and the
    /// card's, with all of them going in one prompt.
    pub fn has_room(&self) -> bool {
        self.notes.len() + 1 < MAX_NOTES
    }

    fn index(&self, id: u64) -> Option<usize> {
        self.notes.iter().position(|n| n.id == id)
    }

    /// Takes the notes at `indices` out, for Undo, letting go of what an
    /// earlier removal held. Returns how many went.
    fn remove(&mut self, indices: &[usize], cx: &mut App) -> usize {
        let held = std::mem::take(&mut self.removed);
        drop_notes(held.into_iter().map(|(_, n)| n), cx);
        for &i in indices.iter().rev() {
            if i < self.notes.len() {
                let note = self.notes.remove(i);
                if self.editing == Some(note.id) {
                    self.editing = None;
                }
                self.removed.push((i, note));
            }
        }
        self.removed.reverse();
        self.selected = self.selected.min(self.notes.len().saturating_sub(1));
        self.removed.len()
    }

    /// Puts back what the last removal took, each at its place.
    pub fn restore(&mut self) -> bool {
        let removed = std::mem::take(&mut self.removed);
        let any = !removed.is_empty();
        for (i, note) in removed {
            self.notes.insert(i.min(self.notes.len()), note);
        }
        any
    }

    /// Lets go of every note, kept or removed.
    pub fn clear(&mut self, cx: &mut App) {
        let removed = std::mem::take(&mut self.removed);
        let notes = std::mem::take(&mut self.notes);
        drop_notes(
            notes.into_iter().chain(removed.into_iter().map(|(_, n)| n)),
            cx,
        );
        self.editing = None;
        self.hovered = None;
        self.selected = 0;
        self.open = false;
    }
}

/// Frees the crops of `notes` from the window's atlas.
fn drop_notes(notes: impl Iterator<Item = Note>, cx: &mut App) {
    let images: Vec<_> = notes.map(|n| n.crop.image).collect();
    if images.is_empty() {
        return;
    }
    // A window being updated rejoins the app's window list after dispatch.
    cx.defer(move |cx| {
        for image in images {
            cx.drop_image(image, None);
        }
    });
}

/// What the agent reads of `notes`, each its text and the page it was
/// marked on: one note as its text alone, several numbered under a line
/// naming the first one's page, each on another page saying which. Note
/// N is the prompt's image N.
pub(super) fn prompt(notes: &[(&str, Option<&str>)]) -> String {
    match notes {
        [] => String::new(),
        [(text, _)] => text.trim().to_owned(),
        [(_, base), ..] => {
            let mut out = match base {
                Some(page) => format!("{} notes on {page}\n", notes.len()),
                None => format!("{} notes\n", notes.len()),
            };
            for (i, (text, page)) in notes.iter().enumerate() {
                let number = format!("{}. ", i + 1);
                let elsewhere = other_page(*page, *base)
                    .map(|page| format!("({page}) "))
                    .unwrap_or_default();
                let indent = " ".repeat(number.len());
                let mut lines = text.trim().lines();
                out.push('\n');
                out.push_str(&number);
                out.push_str(&elsewhere);
                out.push_str(lines.next().unwrap_or_default());
                for line in lines {
                    out.push('\n');
                    if !line.is_empty() {
                        out.push_str(&indent);
                        out.push_str(line);
                    }
                }
            }
            out
        }
    }
}

/// How `page` reads beside `base`, if it is another page: its path when
/// the two share a host, or the whole of it.
fn other_page<'a>(page: Option<&'a str>, base: Option<&str>) -> Option<&'a str> {
    let page = page?;
    if Some(page) == base {
        return None;
    }
    let host = |p: &'a str| p.split_at(p.find('/').unwrap_or(p.len()));
    match base.map(|b| b.split_at(b.find('/').unwrap_or(b.len())).0) {
        Some(base_host) if host(page).0 == base_host => {
            Some(host(page).1).filter(|p| !p.is_empty()).or(Some("/"))
        }
        _ => Some(page),
    }
}

/// The number on a row and a pin: the note's place in the prompt.
fn badge(n: usize, lit: bool) -> Div {
    div()
        .flex_none()
        .size(style::r(18.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(style::accent())
        .border_1()
        .border_color(match lit {
            true => style::on_accent(),
            false => style::alpha(style::on_accent(), 0.6),
        })
        .ty(style::ty::MICRO)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(style::on_accent())
        .child(n.to_string())
}

impl Browser {
    /// Whether a note on the page is kept or being written.
    pub(in crate::shell) fn has_unsent_notes(&self, cx: &App) -> bool {
        !self.notes.notes.is_empty() || !self.editor.read(cx).text().trim().is_empty()
    }

    /// Keeps the card's note in the tray and leaves the page frozen to
    /// mark another area, or after one on selected text live, to select
    /// more.
    pub(super) fn keep_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.delivery != Delivery::Idle || self.editor.read(cx).is_composing() {
            return;
        }
        let Mode::Frozen {
            crop, drag, size, ..
        } = &mut self.mode
        else {
            return;
        };
        let (Some(_), Some((start, end))) = (&crop, *drag) else {
            return;
        };
        if !self.notes.has_room() {
            return;
        }
        let text = self.editor.read(cx).text_to_send().trim().to_owned();
        if text.is_empty() {
            self.error = Some("Write a comment first.".into());
            cx.notify();
            return;
        }
        let rect = capture::selection(start, end, *size);
        let crop = crop.take().expect("checked above");
        *drag = None;
        let quotes = crop.quotes;
        self.notes.push(Note {
            id: 0,
            crop,
            rect,
            frame: self.epoch,
            address: self.page.clone(),
            text,
        });
        self.error = None;
        self.editor.update(cx, |e, cx| e.set_text("", cx));
        if quotes {
            return self.stop_annotating(window, cx);
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Whether the tray's send keys (⌘↵ and ⌥↵) send kept notes from where
    /// the keyboard is: the frozen page without a card, or the tray itself.
    pub(super) fn tray_sends_from_here(&self, window: &Window, cx: &App) -> bool {
        match &self.mode {
            Mode::Frozen { crop: Some(_), .. } => false,
            Mode::Frozen { .. } => !self.notes.notes.is_empty(),
            _ => !self.notes.notes.is_empty() && self.tray_focus.contains_focused(window, cx),
        }
    }

    /// The number of notes Send sends: the kept ones and the card's.
    pub(super) fn sending_count(&self) -> usize {
        let card = matches!(self.mode, Mode::Frozen { crop: Some(_), .. });
        self.notes.notes.len() + usize::from(card)
    }

    pub(super) fn remove_notes(&mut self, indices: &[usize], cx: &mut Context<Self>) {
        if self.delivery != Delivery::Idle {
            return;
        }
        let count = self.notes.remove(indices, cx);
        if count > 0 {
            if self.notes.notes.is_empty() {
                self.notes.open = false;
                self.error = self.error.take().filter(|_| self.has_card());
            }
            cx.emit(NotesRemoved(count));
            cx.notify();
        }
    }

    /// Puts back the notes the last removal took, from its toast's Undo.
    pub(super) fn restore_notes(&mut self, cx: &mut Context<Self>) {
        if self.notes.restore() {
            self.notes.open = true;
            cx.notify();
        }
    }

    fn has_card(&self) -> bool {
        matches!(self.mode, Mode::Frozen { crop: Some(_), .. })
    }

    /// Opens the tray and gives the keyboard to its first row.
    pub(super) fn show_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.notes.notes.is_empty() {
            return;
        }
        self.notes.open = true;
        self.notes.selected = 0;
        window.focus(&self.tray_focus, cx);
        cx.notify();
    }

    fn toggle_tray(&mut self, cx: &mut Context<Self>) {
        self.notes.open = !self.notes.open;
        if !self.notes.open {
            self.notes.editing = None;
        }
        cx.notify();
    }

    /// Turns note `id`'s text into a field, in its row.
    fn edit_note(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.notes.index(id) else {
            return;
        };
        if self.delivery != Delivery::Idle {
            return;
        }
        let text = self.notes.notes[i].text.clone();
        self.notes.editing = Some(id);
        self.notes.selected = i;
        self.notes.open = true;
        self.row_editor.update(cx, |e, cx| {
            e.set_text(&text, cx);
            e.select_range(text.len()..text.len(), cx);
        });
        window.focus(&self.row_editor.focus_handle(cx), cx);
        cx.notify();
    }

    /// Ends the edit under way, keeping what was typed if `save` and it
    /// isn't empty, and gives the keyboard back to the tray.
    pub(super) fn end_edit(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.notes.editing.take() else {
            return;
        };
        let text = self.row_editor.read(cx).text_to_send().trim().to_owned();
        if save
            && !text.is_empty()
            && let Some(i) = self.notes.index(id)
        {
            self.notes.notes[i].text = text;
        }
        window.focus(&self.tray_focus, cx);
        cx.notify();
    }

    /// The tray's keys while it has the keyboard.
    pub(super) fn tray_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        if key.modifiers.modified() || self.notes.notes.is_empty() {
            return;
        }
        let last = self.notes.notes.len() - 1;
        match key.key.as_str() {
            "up" => self.notes.selected = self.notes.selected.saturating_sub(1),
            "down" => self.notes.selected = (self.notes.selected + 1).min(last),
            "enter" => {
                let id = self.notes.notes[self.notes.selected.min(last)].id;
                cx.stop_propagation();
                return self.edit_note(id, window, cx);
            }
            "backspace" | "delete" => {
                cx.stop_propagation();
                let i = self.notes.selected.min(last);
                self.remove_notes(&[i], cx);
                if self.notes.notes.is_empty() {
                    self.refocus(window, cx)
                }
                return;
            }
            _ => return,
        }
        self.notes.open = true;
        self.notes.scroll.scroll_to_item(self.notes.selected);
        cx.stop_propagation();
        cx.notify();
    }

    /// The pins of the notes marked on the frame now frozen, drawn
    /// `scale` as large as the page.
    pub(super) fn pins(&self, scale: f32, window: &Window, cx: &Context<Self>) -> Vec<Div> {
        let shown = |at: Point<Pixels>| window.pixel_snap_point(at.map(|c| c * scale));
        (self.notes.notes.iter().enumerate())
            .filter(|(_, note)| note.frame == self.epoch)
            .map(|(i, note)| {
                let rect =
                    Rect::from_corners(shown(note.rect.origin), shown(note.rect.bottom_right()));
                let lit = self.notes.hovered == Some(note.id);
                let id = note.id;
                div()
                    .absolute()
                    .left(rect.origin.x - px(1.))
                    .top(rect.origin.y - px(1.))
                    .w(rect.size.width + px(2.))
                    .h(rect.size.height + px(2.))
                    // A dark hairline keeps the dashes on a page of any
                    // colour, as around the area being marked.
                    .border_1()
                    .border_color(super::view::veil(0.5))
                    .child(
                        div()
                            .id(("browser-pin", id))
                            .size_full()
                            .border_1()
                            .border_dashed()
                            .border_color(style::accent())
                            .when(lit, |pin| pin.bg(style::alpha(style::accent(), 0.16)))
                            .on_hover(cx.listener(move |b, hovered: &bool, _, cx| {
                                b.hover_note(id, *hovered, cx)
                            })),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(-9.))
                            .top(px(-9.))
                            .child(badge(i + 1, lit)),
                    )
            })
            .collect()
    }

    fn hover_note(&mut self, id: u64, hovered: bool, cx: &mut Context<Self>) {
        let now = match hovered {
            true => Some(id),
            false => self.notes.hovered.filter(|&h| h != id),
        };
        if now != self.notes.hovered {
            self.notes.hovered = now;
            cx.notify();
        }
    }

    /// The tray: a header that opens and closes it, says how many notes
    /// are kept and sends them, over the notes' rows when it is open.
    /// `None` without notes.
    pub(super) fn tray(
        &self,
        error: Option<&str>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let notes = &self.notes.notes;
        let newest = notes.last()?;
        let open = self.notes.open;
        let sending = self.delivery != Delivery::Idle;
        let working = self.working;
        // The card's own Send covers the kept notes too.
        let card = self.has_card();
        let count = self.sending_count();
        let compact = working && !card && self.narrow(window);
        let header = div()
            .id("browser-notes-header")
            .relative()
            .flex_none()
            .h(style::r(crate::tabs::HEIGHT))
            .pl(style::space::S8)
            .pr(style::space::S8)
            .flex()
            .items_center()
            .gap(style::space::S6)
            .cursor_pointer()
            .on_click(cx.listener(|b, _: &ClickEvent, _, cx| b.toggle_tray(cx)))
            .child(ui::chevron(open, style::icon::I12).text_color(style::muted()))
            .when(!(compact && open), |header| {
                header.child(
                    div()
                        .flex_none()
                        .ty(style::ty::LABEL)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(style::text())
                        .child("Notes"),
                )
            })
            .child(
                div()
                    .flex_none()
                    .ty(style::ty::LABEL)
                    .text_color(style::faint())
                    .child(notes.len().to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .ty(style::ty::LABEL)
                    .text_color(style::muted())
                    .when(!open, |line| {
                        line.child(SharedString::from(
                            newest.text.lines().next().unwrap_or_default().to_owned(),
                        ))
                    }),
            )
            .when(open && !sending, |header| {
                header.child(
                    ui::text_button("browser-notes-clear", "Clear", true)
                        .relative()
                        .children(maybe_target(|| "browser-notes-clear"))
                        .on_click(cx.listener(|b, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            let all: Vec<usize> = (0..b.notes.notes.len()).collect();
                            b.remove_notes(&all, cx);
                            if b.tray_focus.contains_focused(window, cx) {
                                b.refocus(window, cx)
                            }
                        })),
                )
            })
            .when(!card && working, |header| {
                header.child(
                    ui::button(
                        "browser-notes-queue",
                        "Queue",
                        ui::Tone::Secondary,
                        !sending,
                    )
                    .px(style::space::S8)
                    .gap(style::space::S5)
                    .relative()
                    .children(maybe_target(|| "browser-notes-queue"))
                    .when(!sending, |button| {
                        button
                            .child(ui::kbd(QUEUE_KEY, ui::Cap::Fill))
                            .on_click(cx.listener(|b, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                b.send(SendMode::Queue, cx)
                            }))
                    }),
                )
            })
            .when(!card, |header| {
                let button = ui::button(
                    "browser-notes-send",
                    if sending {
                        "Sending…".to_owned()
                    } else if working {
                        format!("Steer {count}")
                    } else {
                        format!("Send {count}")
                    },
                    ui::Tone::Primary,
                    !sending,
                )
                .when(working, |b| b.px(style::space::S8).gap(style::space::S5))
                .relative()
                .children(maybe_target(|| "browser-notes-send"))
                .when(!sending, |button| {
                    button
                        .child(ui::kbd(TRAY_SEND_KEY, ui::Cap::OnAccent))
                        .on_click(cx.listener(|b, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            b.send(SendMode::Steer, cx)
                        }))
                });
                header.child(button)
            })
            .children(maybe_target(|| "browser-notes"));
        let trouble = error.map(|message| {
            super::view::trouble(message)
                .flex_none()
                .px(style::space::S10)
                .pb(style::space::S6)
        });
        let rows = open.then(|| {
            let most = self.pane_height.get() * MOST_OF_PANE;
            let focused = self.tray_focus.is_focused(window);
            div()
                .relative()
                .flex_none()
                .border_t_1()
                .border_color(style::border())
                .child(
                    div()
                        .id("browser-notes-rows")
                        .track_scroll(&self.notes.scroll)
                        .max_h(most)
                        .overflow_y_scroll()
                        .py(style::space::S4)
                        .flex()
                        .flex_col()
                        .children(
                            (notes.iter().enumerate())
                                .map(|(i, note)| self.row(i, note, focused, window, cx)),
                        ),
                )
                .child(chasm_ui::scroll_edges::scroll_edges(
                    "shell-browser-notes-edges",
                    &self.notes.scroll,
                ))
        });
        Some(
            div()
                .id("browser-tray")
                .w_full()
                .flex()
                .flex_col()
                .bg(style::panel())
                .border_t_1()
                .border_color(style::border())
                .occlude()
                .cursor_default()
                .track_focus(&self.tray_focus)
                .key_context("BrowserNotes")
                .on_key_down(cx.listener(Self::tray_key))
                .child(header)
                .children(trouble)
                .children(rows),
        )
    }

    /// Note `note`'s row, the `i`th: its number, crop, text and what was
    /// marked, with a pencil and an × under the pointer or the keys.
    fn row(
        &self,
        i: usize,
        note: &Note,
        tray_focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let id = note.id;
        let group = SharedString::from(format!("browser-note-row-{id}"));
        let editing = self.notes.editing == Some(id);
        let selected = tray_focused && self.notes.selected == i;
        let frozen = matches!(self.mode, Mode::Frozen { .. });
        let lit = frozen && self.notes.hovered == Some(id) && note.frame == self.epoch;
        let sending = self.delivery != Delivery::Idle;
        let elsewhere = other_page(note.address.as_deref(), self.page.as_deref());
        let detail = match elsewhere {
            Some(page) => format!("{} · {page}", note.crop.summary),
            None => note.crop.summary.to_string(),
        };
        let action = |name: &'static str, glyph: Icon| {
            div()
                .id((name, id))
                .flex_none()
                .size(style::height::H24)
                .flex()
                .items_center()
                .justify_center()
                .rounded(style::radius::R5)
                .cursor_pointer()
                .tinted()
                .child(icon(glyph, style::icon::I12).text_color(style::muted()))
        };
        let actions = (!editing && !sending).then(|| {
            let row = div()
                .flex_none()
                .flex()
                .items_center()
                .child(
                    action("browser-note-edit", Icon::Pencil).on_click(cx.listener(
                        move |b, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            b.edit_note(id, window, cx)
                        },
                    )),
                )
                .child(action("browser-note-remove", Icon::X).on_click(cx.listener(
                    move |b, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        if let Some(i) = b.notes.index(id) {
                            b.remove_notes(&[i], cx);
                            if b.notes.notes.is_empty() && b.tray_focus.contains_focused(window, cx)
                            {
                                b.refocus(window, cx)
                            }
                        }
                    },
                )));
            match selected {
                true => row,
                false => Hover::revealed(row, &group),
            }
        });
        let text = match editing {
            true => {
                let focused = self.row_editor.focus_handle(cx).is_focused(window);
                div()
                    .flex()
                    .flex_col()
                    .gap(style::space::S4)
                    .child(
                        div()
                            .key_context("BrowserNoteField")
                            .on_action(cx.listener(|b, _: &SaveNote, window, cx| {
                                b.end_edit(true, window, cx)
                            }))
                            .relative()
                            .px(style::space::S8)
                            .py(style::space::S4)
                            .rounded(style::radius::R6)
                            .border_1()
                            .bg(style::bg())
                            .border_color(match focused {
                                true => style::accent(),
                                false => style::border(),
                            })
                            .when(focused, |field| {
                                field.child(chasm_ui::focus_ring(
                                    style::radius::R6,
                                    px(1.),
                                    px(3.),
                                    style::ring().into(),
                                ))
                            })
                            .child(self.row_editor.clone())
                            .children(maybe_target(|| "browser-note-field")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(style::space::S4)
                            .ty(style::ty::CAPTION)
                            .text_color(style::faint())
                            .child(ui::kbd("↵", ui::Cap::Outline))
                            .child("save")
                            .child(div().w(style::space::S6))
                            .child(ui::kbd("esc", ui::Cap::Outline))
                            .child("cancel"),
                    )
            }
            false => div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .ty(style::ty::UI)
                        .text_color(style::text())
                        .line_clamp(2)
                        .child(SharedString::from(note.text.clone())),
                )
                .child(
                    div()
                        .truncate()
                        .ty(style::ty::CAPTION)
                        .text_color(style::faint())
                        .child(SharedString::from(detail)),
                ),
        };
        div()
            .id(group.clone())
            .group(group.clone())
            .relative()
            .mx(style::space::S4)
            .px(style::space::S6)
            .py(style::space::S6)
            .flex()
            .items_start()
            .gap(style::space::S8)
            .rounded(style::radius::R6)
            .when(selected || lit, |row| row.bg(style::hover()))
            .when(!editing, |row| row.hover(|s| s.bg(style::hover())))
            .on_hover(cx.listener(move |b, hovered: &bool, _, cx| b.hover_note(id, *hovered, cx)))
            .when(!editing && !sending, |row| {
                row.on_click(cx.listener(move |b, event: &ClickEvent, window, cx| {
                    if let Some(i) = b.notes.index(id) {
                        b.notes.selected = i;
                    }
                    if event.click_count() >= 2 {
                        b.edit_note(id, window, cx)
                    } else {
                        window.focus(&b.tray_focus, cx);
                        cx.notify()
                    }
                }))
            })
            .child(Hover::probe(group.clone()))
            .child(div().pt(style::r(6.)).child(badge(i + 1, lit)))
            .child(
                div()
                    .flex_none()
                    .w(style::r(44.))
                    .h(style::r(30.))
                    .rounded(style::radius::R3)
                    .border_1()
                    .border_color(style::edge())
                    .bg(style::bg())
                    .overflow_hidden()
                    .child(
                        img(note.crop.image.clone())
                            .size_full()
                            .object_fit(gpui::ObjectFit::Cover),
                    ),
            )
            .child(div().flex_1().min_w_0().child(text))
            .children(actions)
            .children(maybe_target(move || format!("browser-note-row-{}", i + 1)))
    }
}
