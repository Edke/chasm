//! Sends a note to a chat as a prompt of its own, with a picture. The pane
//! may close while the picture is made. The user has sent the note all the
//! same, so it goes on without the pane, to the chat it was written for.

use chasm_editor::Editor;
use chasm_model::{ActionId, Attachment, SessionId};
use chasm_protocol::{ActResult, SendMode};
use gpui::{App, AppContext as _, Context, Entity, SharedString, Subscription, Window};
use image::ImageFormat;

use super::note;
use crate::actions::draft::describe;
use crate::actions::{Actions, Busy};
use crate::chat::attachments::{self, Pending};
use crate::shell::device::{DeviceEvent, DevicePane};
use crate::sync::{Acked, SyncHub};

const OFFLINE: &str = "Not sent. Try again when connected.";

/// The note as its card shows it.
pub(super) struct Note {
    /// Tells it from the pane's other notes, so that what becomes of one
    /// isn't taken for another's.
    number: u64,
    pub editor: Entity<Editor>,
    delivery: Delivery,
    /// Why it wasn't sent.
    pub error: Option<SharedString>,
}

enum Delivery {
    Idle,
    Encoding,
    /// Sent as a prompt, whose result is heard of.
    Sending(ActionId, #[allow(dead_code)] Subscription),
}

impl Note {
    pub fn new(editor: Entity<Editor>) -> Self {
        Self {
            number: 0,
            editor,
            delivery: Delivery::Idle,
            error: None,
        }
    }

    /// Whether it is still the user's to change.
    pub fn is_idle(&self) -> bool {
        matches!(self.delivery, Delivery::Idle)
    }

    /// Makes way for another in the same editor.
    pub fn renew(&mut self) {
        self.number += 1;
        self.delivery = Delivery::Idle;
        self.error = None;
    }
}

impl DevicePane {
    /// The note, while the pane inspects.
    fn open_note(&mut self) -> Option<&mut Note> {
        let inspector = &mut self.inspector;
        inspector.on.is_some().then_some(&mut inspector.note)
    }

    /// Gives the open note back to the user, who is told `why`.
    fn not_sent(&mut self, why: impl Into<SharedString>, cx: &mut Context<Self>) {
        if let Some(note) = self.open_note() {
            note.delivery = Delivery::Idle;
            note.error = Some(why.into());
            let editor = note.editor.clone();
            editor.update(cx, |e, cx| e.set_read_only(false, cx));
        }
        cx.notify();
    }

    /// Sends the note with its crop and data to the chat. `mode` chooses
    /// steering or queuing while the agent works; when idle, every send goes
    /// as a normal prompt.
    pub(super) fn send_note(
        &mut self,
        mode: SendMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let device = self.kind().0;
        let Some(on) = &self.inspector.on else {
            return;
        };
        let (Some(chosen), Some(screen)) = (&on.chosen, on.screen()) else {
            return;
        };
        if !self.inspector.note.is_idle() || self.inspector.note.editor.read(cx).is_composing() {
            return;
        }
        let words = (self.inspector.note.editor.read(cx).text().trim()).to_owned();
        let Some(chat) = self.chat_id() else {
            return self.not_sent("No chat is open to send it to.", cx);
        };
        if words.is_empty() {
            return self.not_sent("Write a comment first.", cx);
        }
        let data = note::data(&device, screen, chosen.part);
        let (still, area) = (on.still.clone(), chosen.area);
        if !SyncHub::global(cx).read(cx).state().can_act() {
            return self.not_sent(OFFLINE, cx);
        }
        let Some(paths) = attachments::paths(cx) else {
            return self.not_sent("Not sent. Image storage unavailable.", cx);
        };
        let requested = if self.chat_working {
            mode
        } else {
            SendMode::Queue
        };
        let note = &mut self.inspector.note;
        note.error = None;
        note.delivery = Delivery::Encoding;
        let number = note.number;
        (note.editor).update(cx, |e, cx| e.set_read_only(true, cx));
        cx.notify();
        let attached = cx.background_spawn(async move {
            let pixels = (still.crop(area)).ok_or("The picture of it couldn't be read.")?;
            let mut bytes = std::io::Cursor::new(Vec::new());
            (pixels.write_to(&mut bytes, ImageFormat::Png)).map_err(|e| e.to_string())?;
            let pending = Pending::Image {
                bytes: bytes.into_inner(),
                name: Some("device-note.png".into()),
            };
            let mut attachment = attachments::import(&paths, pending)?;
            if let Attachment::Image { layout, .. } = &mut attachment {
                *layout = Some(data);
            }
            Ok(vec![attachment])
        });
        cx.spawn_in(window, async move |this, cx| {
            let attached: Result<_, String> = attached.await;
            // The user may have closed the pane, or be writing another note.
            let open = this.update(cx, |this, _| {
                this.open_note().is_some_and(|note| note.number == number)
            });
            if !open.unwrap_or(false) {
                let _ = cx.update(|_, cx| send_left(chat, words, attached, requested, cx));
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                let attached = match attached {
                    Ok(attached) => attached,
                    Err(why) => {
                        let why = why.trim_end_matches('.');
                        return this.not_sent(format!("Not sent. {why}."), cx);
                    }
                };
                let mode = if this.chat_working {
                    requested
                } else {
                    SendMode::Queue
                };
                let heard = cx.subscribe_in(&SyncHub::global(cx), window, Self::note_acked);
                let id = Actions::global(cx).update(cx, |actions, cx| {
                    actions.send_prompt(Busy::Note(chat), words, attached, mode, cx)
                });
                match (id, this.open_note()) {
                    (Some(id), Some(note)) => note.delivery = Delivery::Sending(id, heard),
                    _ => this.not_sent(OFFLINE, cx),
                }
            });
        })
        .detach();
    }

    fn note_acked(
        &mut self,
        _: &Entity<SyncHub>,
        acked: &Acked,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sending =
            |note: &mut Note| matches!(note.delivery, Delivery::Sending(id, _) if id == acked.id);
        if !self.open_note().is_some_and(sending) {
            return;
        }
        match &acked.result {
            ActResult::Done { .. } => {
                self.stop_inspecting(window, cx);
                cx.emit(DeviceEvent::NoteSent);
            }
            ActResult::Rejected { reason } => {
                self.not_sent(format!("Not sent. {}", describe(reason)), cx)
            }
        }
    }
}

/// Sends a note whose pane has gone. If it can't be sent its chat says so,
/// with the user's words, which are nowhere else by then.
fn send_left(
    chat: SessionId,
    words: String,
    attached: Result<Vec<Attachment>, String>,
    mode: SendMode,
    cx: &mut App,
) {
    Actions::global(cx).update(cx, |actions, cx| {
        let sent = attached.and_then(|attached| {
            let text = words.clone();
            (actions.send_prompt(Busy::Note(chat), text, attached, mode, cx))
                .ok_or_else(|| "Chasm isn't connected".to_owned())
        });
        if let Err(why) = sent {
            let why = why.trim_end_matches('.');
            actions.set_notice(chat, format!("Note not sent: {why}. “{words}”"), cx);
        }
    })
}
