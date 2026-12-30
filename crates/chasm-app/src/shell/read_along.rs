//! Turns that end while the user reads the chat. The chat marks such a turn
//! seen as it draws it, but chasmd's Index says finished and unread until
//! that has gone there and back. The model leaves the mark out meanwhile, so
//! that it doesn't flash, and push the sidebar down, on every turn's end.

use std::time::Duration;

use super::*;
use chasm_protocol::AttentionReason;
use gpui::Task;

/// How long the mark is left out: past this the chat's word didn't get
/// through, and the turn shows unread as chasmd has it.
const WAIT: Duration = Duration::from_secs(2);

/// A turn whose mark is left out, by its cause, and what ends that.
pub(super) struct ReadAlong {
    cause: String,
    _ends: Task<()>,
}

/// The cause that marks a session finished and unread, if one does.
fn finished(row: &Row) -> Option<(SessionId, &str)> {
    let Row::Session(s) = row else {
        return None;
    };
    let cause = s.effective_attention.as_ref()?;
    matches!(cause.reason, AttentionReason::TurnCompleted {})
        .then_some((s.id, cause.cause_id.as_str()))
}

impl Shell {
    /// The turns among `rows` whose marks are left out: those left out
    /// already, and those that ended just now in a chat the user reads. A
    /// session marked unread had completed its turn before, so it shows.
    pub(super) fn read_along<'a>(
        &self,
        rows: impl Iterator<Item = &'a Row>,
        cx: &App,
    ) -> Vec<(SessionId, String)> {
        rows.filter_map(finished)
            .filter(|(id, cause)| match self.reading_along.get(id) {
                Some(held) => held.cause == *cause,
                None => {
                    self.all.agent(*id).is_some_and(|before| !before.completed)
                        && self.reads(*id, cx)
                }
            })
            .map(|(id, cause)| (id, cause.to_owned()))
            .collect()
    }

    /// Whether the user has `session`'s chat before them, which then marks
    /// what ends there seen.
    fn reads(&self, session: SessionId, cx: &App) -> bool {
        self.window_active
            && self.host_visible()
            && (self.slots.values().filter_map(|slot| slot.chat.as_ref()))
                .chain(self.loose_chat.as_ref())
                .map(|chat| chat.read(cx))
                .any(|chat| chat.session() == session && chat.marks_seen(cx))
    }

    /// Leaves out the marks of `turns`, and no others from here on.
    pub(super) fn set_reading_along(
        &mut self,
        turns: Vec<(SessionId, String)>,
        cx: &mut Context<Self>,
    ) {
        (self.reading_along).retain(|id, _| turns.iter().any(|(held, _)| held == id));
        for (id, cause) in turns {
            self.reading_along.entry(id).or_insert_with(|| ReadAlong {
                cause,
                _ends: cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(WAIT).await;
                    this.update(cx, |this, cx| {
                        this.reading_along.remove(&id);
                        this.index_model_dirty = true;
                        this.index_changed(cx);
                    })
                    .ok();
                }),
            });
        }
    }
}

/// `row` without the mark of a turn that ended, if it is one of `turns`.
pub(super) fn without_mark(row: &Row, turns: &[(SessionId, String)]) -> Option<Row> {
    let (id, _) = finished(row)?;
    turns.iter().find(|(held, _)| *held == id)?;
    let mut row = row.clone();
    if let Row::Session(s) = &mut row {
        s.effective_attention = None;
        s.unseen = false;
    }
    Some(row)
}

#[cfg(test)]
mod tests {
    use chasm_protocol::{AttentionReason, EffectiveAttention, Row, SessionStatus, Topic};
    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::*;
    use crate::fixtures::{id, session};
    use crate::shell::sidebar_view::tests::{index_events, mount};
    use crate::sync::SyncHub;

    /// Agent 1, at work or with its turn over, unread or not.
    fn agent(completed: bool, unread: bool) -> Row {
        let status = match completed {
            true => SessionStatus::Idle {},
            false => SessionStatus::Working {},
        };
        let Row::Session(mut s) = session(1, "/w", None, status) else {
            unreachable!()
        };
        s.completed = completed;
        s.unseen = unread;
        let reason = AttentionReason::TurnCompleted {};
        s.effective_attention = unread.then(|| EffectiveAttention {
            rank: reason.rank(),
            reason,
            cause_id: "turn:1:1:1".into(),
            cause_ms: 1,
        });
        Row::Session(s)
    }

    fn send(seq: u64, row: Row, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            SyncHub::global(cx).update(cx, |hub, cx| {
                let handle = hub.handle(&Topic::Index {}).unwrap();
                hub.apply_events(index_events(handle, seq == 0, seq, vec![row]), cx);
            })
        });
        cx.run_until_parked_with_frame();
    }

    fn unread(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> bool {
        shell.read_with(cx, |s, _| s.model.agent(id(1)).unwrap().effective.is_some())
    }

    /// Agent 1 at work, its chat shown in the key window if `looking`.
    fn working(looking: bool, cx: &mut TestAppContext) -> (Entity<Shell>, VisualTestContext) {
        let (shell, mut window_cx) = mount(cx);
        let cx = &mut window_cx;
        send(0, agent(false, false), cx);
        shell.update(cx, |shell, cx| {
            shell.window_visible = true;
            shell.loose = Some(Selection::Agent(id(1)));
            cx.notify();
        });
        if looking {
            cx.update(|window, _| window.activate_window());
        }
        cx.run_until_parked_with_frame();
        (shell, window_cx)
    }

    #[gpui::test]
    fn a_turn_that_ends_in_view_never_shows_unread(cx: &mut TestAppContext) {
        let (shell, mut cx) = working(true, cx);
        let cx = &mut cx;
        send(1, agent(true, true), cx);
        assert!(!unread(&shell, cx));
        // chasmd took it as seen; marked unread since, it shows.
        send(2, agent(true, false), cx);
        send(3, agent(true, true), cx);
        assert!(unread(&shell, cx));
    }

    #[gpui::test]
    fn a_turn_that_stays_unread_shows_after_a_while(cx: &mut TestAppContext) {
        let (shell, mut cx) = working(true, cx);
        let cx = &mut cx;
        send(1, agent(true, true), cx);
        assert!(!unread(&shell, cx));
        cx.advance_clock(WAIT);
        cx.run_until_parked_with_frame();
        assert!(unread(&shell, cx));
    }

    #[gpui::test]
    fn a_turn_that_ends_unwatched_shows_unread_at_once(cx: &mut TestAppContext) {
        let (shell, mut cx) = working(false, cx);
        let cx = &mut cx;
        send(1, agent(true, true), cx);
        assert!(unread(&shell, cx));
    }
}
