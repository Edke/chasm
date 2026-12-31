//! A reading position belongs to the window, independently of MarkSeen.
use chasm_model::{ItemBody, ItemId, ScopeId};
use chasm_protocol::{TimelinePos, TimelineRow};
use gpui::{App, Context, Window};

use super::{ChatView, Mode, RowKey};

#[derive(Default)]
pub(super) struct Away {
    watching: bool,
    departure: Option<Departure>,
    unread_on_open: bool,
    boundary: Option<(ItemId, usize)>,
    pub(super) row: Option<usize>,
}

/// The main timeline can be empty, or end in a still growing reply.
pub enum Departure {
    Empty,
    Tail {
        pos: TimelinePos,
        id: ItemId,
        reply: Option<(u64, usize, Option<u64>)>,
    },
}

fn reply_len(row: &TimelineRow) -> Option<u64> {
    match &row.item.body {
        ItemBody::AssistantText { text, .. } => Some(row.text_total.unwrap_or(text.len() as u64)),
        _ => None,
    }
}

impl ChatView {
    pub fn resume_transcript(&mut self, departure: Option<Departure>, unread: bool) {
        self.away.departure = departure;
        self.away.unread_on_open = unread && self.away.departure.is_none();
    }

    pub fn take_departure(&mut self) -> Option<Departure> {
        self.away.departure.take()
    }

    pub(super) fn window_changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        // A covered window may never render the inactive state.
        if !window.is_window_active() || !window.is_visible() {
            self.leave_transcript(cx);
        }
        self.recheck_on_return(window, cx);
        cx.notify();
    }

    pub(super) fn leave_transcript(&mut self, cx: &App) {
        if !std::mem::take(&mut self.away.watching) {
            return;
        }
        let Some(view) = self.view(self.hub.read(cx), &ScopeId::Main {}) else {
            return;
        };
        self.away.departure = Some(match view.rows.last_key_value() {
            None => Departure::Empty,
            Some((&pos, row)) => {
                let id = row.item.id.clone();
                let reply = reply_len(row).map(|len| {
                    let parsed = self.markdown.peek(&id).unwrap_or_default();
                    let part = parsed.parts.len().saturating_sub(1);
                    (len, part, parsed.content_version(part))
                });
                Departure::Tail { pos, id, reply }
            }
        });
    }

    pub(super) fn dismiss_new(&mut self) {
        self.away.boundary = None;
        self.away.unread_on_open = false;
        if let Some(ix) = self.away.row.take() {
            self.list.remeasure_items(ix..ix + 1);
        }
    }

    fn first_new(&mut self, cx: &App) -> Option<(ItemId, usize)> {
        let view = self.view(self.hub.read(cx), &ScopeId::Main {})?;
        let (after, turn) = match self.away.departure.take() {
            Some(Departure::Empty) => (None, None),
            Some(Departure::Tail { pos, id, reply }) => {
                if let Some((len, part, version)) = reply
                    && let Some(row) = view.get(&id)
                    && reply_len(row).is_some_and(|now| now > len)
                {
                    // A continuation belongs above its changed paragraph.
                    // If that paragraph settled intact, start at the next.
                    let next = self.markdown.peek(&id).is_some_and(|parsed| {
                        version.is_some() && parsed.content_version(part) == version
                    });
                    return Some((id, part + usize::from(next)));
                }
                (Some(view.get(&id).map_or(pos, |r| r.pos)), None)
            }
            None if self.away.unread_on_open => (None, Some(self.live_ref(cx)?.state.last_turn?)),
            None => return None,
        };
        view.rows
            .values()
            .find(|r| {
                after.is_none_or(|pos| r.pos > pos)
                    && turn.is_none_or(|t| r.item.turn == Some(t))
                    && !matches!(
                        r.item.body,
                        ItemBody::UserMessage { .. } | ItemBody::SkillInstructions { .. }
                    )
            })
            .map(|r| (r.item.id.clone(), 0))
    }

    pub(super) fn update_new(&mut self, window: &Window, changed: bool, cx: &App) {
        let returning = !self.away.watching
            && self.mode == Mode::Active
            && window.is_window_active()
            && window.is_visible();
        if returning {
            if self.view(self.hub.read(cx), &ScopeId::Main {}).is_none()
                || (self.away.unread_on_open && self.live_ref(cx).is_none())
            {
                return;
            }
            if let Some(boundary) = self.first_new(cx) {
                self.away.boundary = Some(boundary);
                self.shown.new_seen.set(false);
            }
            self.away.unread_on_open = false;
            self.away.watching = true;
        }
        if !(changed || returning) {
            return;
        }
        let Some((id, part)) = &self.away.boundary else {
            return;
        };
        let row = self
            .rows
            .iter()
            .position(|row| match &row.key {
                RowKey::Item(ScopeId::Main {}, item) => item == id || row.members.contains(id),
                RowKey::Run(ScopeId::Main {}, _) | RowKey::Live(ScopeId::Main {}, _) => {
                    row.members.contains(id)
                }
                _ => false,
            })
            .map(|start| {
                let parts = self.rows[start + 1..]
                    .iter()
                    .take(*part)
                    .take_while(|r| matches!(&r.key, RowKey::Part(_, item, _) if item == id))
                    .count();
                start + parts
            });
        if self.away.row != row {
            for ix in [self.away.row, row]
                .into_iter()
                .flatten()
                .filter(|i| *i < self.rows.len())
            {
                self.list.remeasure_items(ix..ix + 1);
            }
            self.away.row = row;
        }
    }
}
