//! The line of each agent the chat's own agent started with
//! `chasm agent new`, where it started it. A click opens that agent's chat.
//!
//! chasmd records who started a session and when, and the `Index` tells
//! it: nothing here reads the command or what it printed, so it is the same
//! for every harness and after a restart.

use std::collections::HashMap;

use chasm_model::{SessionId, SessionMention};
use chasm_protocol::{Disposition, Key, Row, SessionStatus, SessionSummary};
use chasm_ui::fade::Hover;
use gpui::{AnyElement, Context, ElementId, FontWeight, SharedString, div, prelude::*, relative};

use super::ChatView;
use super::session_mention::ShowMentionedSession;
use crate::icons::{Icon, icon, status_icon};
use crate::sidebar::glyph::{agent_glyph_tone, glyph_as_of};
use crate::sidebar::model::{AgentRow, UNTITLED};
use crate::style::{self, GlyphTone, Typed as _};
use chasm_client::View;

/// A started agent as its line shows it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Started {
    pub id: SessionId,
    pub at_ms: i64,
    /// Its title, or until it has one, its branch.
    name: String,
    /// The branch of a worktree it doesn't share with the chat's agent,
    /// where `name` isn't that.
    branch: Option<String>,
    /// How it is, as the sidebar says; `None` once archived.
    glyph: Option<(Icon, GlyphTone)>,
}

/// The agents `lead` started, oldest first.
pub(super) fn of(rows: &HashMap<Key, Row>, lead: SessionId) -> Vec<Started> {
    let mut started: Vec<_> = (rows.values())
        .filter_map(|row| match row {
            Row::Session(s) if s.parent == Some(lead) && !s.role.is_side_chat() && ran(s) => {
                Some(Started::new(rows, s, lead))
            }
            _ => None,
        })
        .collect();
    started.sort_by_key(|s| (s.at_ms, s.id));
    started
}

/// Whether the start of `s` came to anything. One whose worktree's setup
/// failed has no run, and one whose harness didn't start has a run that
/// ended before any turn.
fn ran(s: &SessionSummary) -> bool {
    match s.status {
        SessionStatus::New {} => false,
        SessionStatus::Failed { .. } | SessionStatus::Ended { .. } => {
            s.clock.is_some() || s.completed
        }
        SessionStatus::Idle {} | SessionStatus::Working {} | SessionStatus::Blocked {} => true,
    }
}

impl Started {
    fn new(rows: &HashMap<Key, Row>, s: &SessionSummary, lead: SessionId) -> Self {
        let shared = matches!(rows.get(&Key::Session { id: lead }),
            Some(Row::Session(lead)) if lead.worktree == s.worktree);
        let branch = (s.worktree.as_ref().filter(|_| !shared)).and_then(|at| {
            let key = Key::Worktree {
                project: at.project.clone(),
                path: at.path.clone(),
            };
            match rows.get(&key)? {
                Row::Worktree(w) => w.branch.clone(),
                _ => None,
            }
        });
        let title = (s.title.as_deref().map(str::trim)).filter(|t| !t.is_empty());
        let (name, branch) = match title {
            Some(title) => (title.to_owned(), branch),
            None => (branch.unwrap_or_else(|| UNTITLED.to_owned()), None),
        };
        let archived = matches!(s.disposition, Some(Disposition::Archived { .. }));
        Self {
            id: s.id,
            at_ms: s.created_ms,
            name,
            branch,
            glyph: (!archived).then(|| glyph(s)),
        }
    }
}

/// The sidebar's glyph for `s`, but one that finished keeps its mark once
/// the user has seen it, or its process has gone.
fn glyph(s: &SessionSummary) -> (Icon, GlyphTone) {
    match agent_glyph_tone(Some(&AgentRow::new(s))) {
        (Icon::StatusIdle, _) | (Icon::StatusStopped, GlyphTone::Faint) if s.completed => {
            (Icon::StatusDone, GlyphTone::Muted)
        }
        glyph => glyph,
    }
}

impl ChatView {
    /// Takes the agents the `Index` now says this one started.
    pub(super) fn started_changed(&mut self, cx: &mut Context<Self>) {
        let started = match self.hub.read(cx).view(&self.index.lease) {
            Some((View::Index(rows), _)) => of(rows, self.session),
            // Those shown stay until it is in again.
            _ => return,
        };
        if started != self.started {
            self.started = started;
            self.invalidate(cx);
        }
    }

    pub(super) fn started_line(&self, id: SessionId) -> AnyElement {
        let Some(agent) = self.started.iter().find(|s| s.id == id) else {
            return div().into_any_element();
        };
        let name = SharedString::from(format!("started-agent-{id}"));
        let status = match agent.glyph {
            Some(glyph) => {
                let (glyph, tone) = glyph_as_of(glyph, self.as_of);
                status_icon(glyph, style::icon::I13, tone.color())
            }
            None => div()
                .ty(style::ty::CAPTION)
                .text_color(style::faint())
                .child("Archived")
                .into_any_element(),
        };
        // "Open" takes the status's place in a box wide enough for either,
        // so nothing before it moves on hover.
        let tail = div()
            .flex_none()
            .relative()
            .h_full()
            .flex()
            .items_center()
            .justify_end()
            .min_w(style::r(44.))
            .child(
                div()
                    .flex()
                    .group_hover(name.clone(), |s| s.invisible())
                    .child(status),
            )
            .child(
                Hover::revealed(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .flex()
                        .items_center()
                        .gap(style::space::S2)
                        .ty(style::ty::CAPTION)
                        .text_color(style::accent()),
                    &name,
                )
                .child("Open")
                .child(icon(Icon::ChevronRight, style::icon::I11).text_color(style::accent())),
            );
        let mention = SessionMention {
            session: id,
            turn: None,
        };
        div()
            .id(ElementId::Name(name.clone()))
            .debug_selector(|| "started-agent".to_owned())
            .group(name.clone())
            .child(Hover::probe(name.clone()))
            .relative()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .h(style::height::H32)
            .px(style::space::S10)
            .border_1()
            .border_color(style::border())
            .rounded(style::radius::R8)
            .overflow_hidden()
            .whitespace_nowrap()
            .ty(style::ty::LABEL)
            .text_color(style::muted())
            .cursor_pointer()
            .hover(|s| s.bg(style::panel()).border_color(style::edge()))
            .child(icon(Icon::Agent, style::icon::I13).text_color(style::faint()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .gap(style::space::S4)
                    .child(div().flex_none().child("Started"))
                    .child(
                        super::rows::ellipsis(agent.name.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(match agent.glyph {
                                Some(_) => style::strong(),
                                None => style::muted(),
                            }),
                    ),
            )
            // A long branch leaves most of the line to the title.
            .children(agent.branch.clone().map(|branch| {
                super::rows::ellipsis(branch)
                    .flex_none()
                    .max_w(relative(0.4))
                    .text_color(style::faint())
                    .beside(style::ty::CAPTION.mono(), style::ty::LABEL)
            }))
            .child(tail)
            .children(crate::control::maybe_target(|| name.to_string()))
            .on_click({
                let dragged = self.pressed_selection().clone();
                move |_, window, cx| {
                    // A drag selects text.
                    if !dragged.read(cx).moved() {
                        window.dispatch_action(Box::new(ShowMentionedSession(mention)), cx);
                    }
                }
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use chasm_protocol::{SessionRole, TurnClock};

    use super::*;
    use crate::fixtures::{id, session};

    const LEAD: u8 = 1;

    fn started(n: u8, status: SessionStatus, edit: impl FnOnce(&mut SessionSummary)) -> Vec<u8> {
        let Row::Session(mut worker) = session(n, "/a", None, status) else {
            unreachable!()
        };
        worker.parent = Some(id(LEAD));
        edit(&mut worker);
        let rows = [
            session(LEAD, "/a", None, SessionStatus::Idle {}),
            session(9, "/a", None, SessionStatus::Idle {}),
            Row::Session(worker),
        ];
        let rows = rows.into_iter().map(|r| (r.key(), r)).collect();
        (of(&rows, id(LEAD)).iter())
            .map(|s| (1..=9).find(|n| id(*n) == s.id).unwrap())
            .collect()
    }

    /// A start that came to nothing shows no agent, and one that worked
    /// still shows once it crashes or is archived.
    #[test]
    fn only_an_agent_that_got_going_shows() {
        let failed = || SessionStatus::Failed {
            message: "no such file".into(),
        };
        let worked = |s: &mut SessionSummary| s.clock = Some(TurnClock::Ended { worked_ms: 5 });
        assert_eq!(started(2, SessionStatus::Working {}, |_| {}), [2]);
        assert!(started(2, SessionStatus::New {}, |_| {}).is_empty());
        assert!(started(2, failed(), |_| {}).is_empty());
        assert_eq!(started(2, failed(), worked), [2]);
        let archived = started(2, SessionStatus::Idle {}, |s| {
            s.disposition = Some(Disposition::Archived { since_ms: 1 });
        });
        assert_eq!(archived, [2]);
        let side_chat = started(2, SessionStatus::Idle {}, |s| {
            s.role = SessionRole::SideChat { of: id(LEAD) };
        });
        assert!(side_chat.is_empty());
    }
}
