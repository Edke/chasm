//! How each kind of row draws, after the HTML prototype's chat column.

use crate::style::Pressable;
use chasm_model::{
    InterruptReason, Item, ItemBody, ItemStatus, Notice, PermissionRule, Request, ResetCause,
    Resolution, RunOutcome, ScopeId, TodoStatus, ToolKind, ToolOutcome, ToolResult,
};
use chasm_protocol::TimelineRow;
use chasm_ui::fade::Hover;
use chasm_ui::tip::Beside as _;
use gpui::{
    AnimationExt, AnyElement, App, ClickEvent, Context, Div, ElementId, FontWeight, HighlightStyle,
    Rgba, ScrollEvent, ScrollHandle, SharedString, Stateful, StyledText, WeakEntity, Window, div,
    prelude::*, px, relative,
};

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::Duration;

use super::ChatView;
use super::asked::{self, Detail};
use super::diff::Edit;
use super::model::{Gap, Outcome, Row, RowKey, Status};
use super::output::{CopyOf, Copying};
use super::patch::Patch;
use super::ui;
use crate::icons::{Icon, icon};
use crate::style;
use crate::style::Typed as _;
use crate::times::AsOf;
use chasm_markup_view::{MarkupStyle, SelectBody};
use chasm_ui::inline_text::{Fade, InlineText, Segment};
use chasm_ui::selectable::Select;

mod finding;
mod frame;
mod notice;
mod prompt;
pub(crate) use prompt::remote_attachment_summary;
mod reply;
mod request;
mod run;
mod thought;
mod tool;
mod well;

use frame::*;
use notice::*;
use reply::*;
use request::*;
use thought::*;
use tool::*;
use tool::{card::*, input::*, title::*};

pub(super) use frame::{
    DOT, WAS_RUNNING, centered, column, plain, row_gap, running_for, toggle, whole_secs,
};
pub use frame::{ellipsis, fold_header};
pub use notice::{context_row, context_text};
use prompt::Sender;
pub(super) use prompt::fold_after;
pub use prompt::{Bubble, folded_prompt, prompt_bubble};
pub(super) use prompt::{bubble_room, bubble_text};
pub(super) use request::always_option_label;
pub use run::calls_sentence;
pub(super) use run::run_sentence;
pub(super) use tool::details::OutputText;
pub(super) use tool::input::{field_value, fields_list, fields_with, input_fields, input_json};
pub(super) use tool::title::{
    mcp_title, shown_command, summary_of, tool_call_title, tool_name_box, tool_title,
};
pub use tool::title::{selectable_tool_summary, tool_arg, tool_name};
pub(super) use tool::{ToolState, tool_state};
pub(super) use well::{Disclosure, Well, text_control};

/// The height of a reply's actions.
const REPLY_ACTIONS_H: f32 = 20.;

/// Lines of a user message shown before it folds.
const USER_LINES: usize = 12;

/// Where a browser note's layout sits among its row's second body's
/// paragraphs, counted from the prompt's attachments: past every paragraph
/// a skill line under the same prompt takes.
const LAYOUT_PARAGRAPH: usize = 64;

impl ChatView {
    pub(super) fn render_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(mut row) = self.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        if self.away.row != Some(ix) {
            return self.render_row_of(row, ix, window, cx);
        }
        // The divider supplies both gaps, including between parts of a reply.
        row.gap = Gap::None;
        let content = self.render_row_of(row, ix, window, cx);
        let rule = || {
            div()
                .flex_1()
                .h(px(1.))
                .bg(style::alpha(style::accent(), 0.45))
        };
        let divider = column()
            .debug_selector(|| "new-divider".into())
            .flex()
            .items_center()
            .gap(style::space::S8)
            .h(style::height::H24)
            .ty(style::ty::CAPTION)
            .text_color(style::accent())
            .child(rule())
            .child("New")
            .child(rule());
        div()
            .w_full()
            .child(centered(divider).py(style::space::S14))
            .child(content)
            .into_any_element()
    }

    /// What stands in the place of messages that aren't in: at once if they
    /// can't come, as their server is away, else only once they are slow. It
    /// has the line's room from the start, as the list measures a row once.
    fn pending_line(&self, scope: &ScopeId, cx: &App) -> AnyElement {
        let hub = self.hub.read(cx);
        let line = if hub.state().offline() && !hub.host().is_local() {
            let hosts = crate::hosts::HostRegistry::try_global(cx);
            let name = hosts.map_or("the server", |r| r.read(cx).host_display_name(hub.host()));
            faint_line(format!("Messages show once {name} is connected")).into_any_element()
        } else {
            let line =
                faint_line("Loading messages…").debug_selector(|| "loading-messages".to_owned());
            let id = SharedString::from(format!("loading-messages-{scope:?}"));
            chasm_ui::fade::after_loading_delay(id, line).into_any_element()
        };
        div().h(style::r(24.)).child(line).into_any_element()
    }

    /// `row`, drawn as item `ix` of the list it is in: the transcript's,
    /// or the agent pane's while that draws.
    pub(super) fn render_row_of(
        &mut self,
        row: Row,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let me = cx.entity().downgrade();
        // A prompt drawn here sets the text it was typed as.
        if !self.turn_fold.rendering_ghost {
            (self.row_selection()).update(cx, |s, _| s.set_source(ix * 2, None));
        }
        let content = match &row.key {
            RowKey::Older(ScopeId::Main {}) => {
                // Drawn means measured or near the viewport; the page loads
                // once the row is in view.
                cx.defer_in(window, |this, _, cx| this.load_older_in_view(cx));
                faint_line("Loading earlier messages…").into_any_element()
            }
            // The agent pane's scope.
            RowKey::Older(_) => {
                cx.defer_in(window, |this, _, cx| this.load_pane_older_in_view(cx));
                faint_line("Loading earlier messages…").into_any_element()
            }
            RowKey::Pending(scope) => self.pending_line(scope, cx),
            RowKey::Files(turn) => self.files_card(&row.key, *turn, &row.members, ix, cx),
            // Drawn in its prompt's row, or in the dock.
            RowKey::Skill(..) | RowKey::Unsent(_) => div().into_any_element(),
            RowKey::Ci(_, text) => div()
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .child(text.clone())
                .into_any_element(),
            RowKey::Finding(id) => {
                // Drawn means measured or near the viewport; older cards
                // page in once the oldest is in view.
                if self.findings.may_page() {
                    cx.defer_in(window, |this, _, cx| this.load_older_findings_in_view(cx));
                }
                self.finding_card(*id, cx)
            }
            RowKey::Watch(id) => self.watch_card(id, cx),
            RowKey::Automation(id) => self.automation_card(*id, ix, cx),
            RowKey::Started(id) => self.started_line(*id),
            RowKey::Restarting => {
                let rules = self.restart.as_ref().map_or(&[][..], |r| &r.rules);
                restarting_row(rules, self.select_at(ix, 0))
            }
            RowKey::Status => match self.status {
                // The question's card says it waits on the user.
                Some(super::model::Status::Waiting) if !self.asked_rows(cx).is_empty() => {
                    return div().into_any_element();
                }
                Some(status) => div()
                    .debug_selector(|| "status-row".to_owned())
                    .child(self.foot(&row, status, &me, cx))
                    .into_any_element(),
                None => div().into_any_element(),
            },
            RowKey::Part(scope, id, n) => {
                let hub = self.hub.clone();
                let hub = hub.read(cx);
                match self.view(hub, scope).and_then(|v| v.get(id)) {
                    Some(TimelineRow {
                        item:
                            item @ Item {
                                body: ItemBody::AssistantText { text, .. },
                                ..
                            },
                        text_total,
                        ..
                    }) => self.text_part(
                        item,
                        text,
                        *text_total,
                        *n,
                        row.ends_turn,
                        row.worked,
                        ix,
                        &me,
                        cx,
                    ),
                    _ => div().into_any_element(),
                }
            }
            RowKey::Item(scope, id)
            | RowKey::Run(scope, id)
            | RowKey::Explored(scope, id)
            | RowKey::Live(scope, id) => {
                let hub = self.hub.clone();
                let hub = hub.read(cx);
                let view = self.view(hub, scope);
                // A prompt on its way draws as the user message it becomes,
                // with room for what that offers, until it arrives.
                if let RowKey::Item(ScopeId::Main {}, id) = &row.key
                    && view.is_none_or(|v| v.get(id).is_none())
                    && let Some(p) = self
                        .sent
                        .iter()
                        .find(|p| chasm_model::ItemId::for_action(p.id) == *id)
                        .cloned()
                {
                    let open = self.model.is_open(&row.key);
                    let user = self.user(
                        &row.key,
                        &p.text,
                        &p.attachments,
                        p.source.as_ref().map(|s| Sender::of(s, Some(p.id))),
                        None,
                        open,
                        None,
                        ix,
                        window,
                        cx,
                    );
                    return frame(&row, user);
                }
                let Some(view) = view else {
                    return div().into_any_element();
                };
                // A reply draws from its parse, without a copy of its text.
                if let RowKey::Item(..) = &row.key
                    && let Some(TimelineRow {
                        item:
                            item @ Item {
                                body: ItemBody::AssistantText { text, .. },
                                ..
                            },
                        text_total,
                        ..
                    }) = view.get(id)
                {
                    return frame(
                        &row,
                        self.text_part(
                            item,
                            text,
                            *text_total,
                            0,
                            row.ends_turn,
                            row.worked,
                            ix,
                            &me,
                            cx,
                        ),
                    );
                }
                let members = || -> Vec<TimelineRow> {
                    (row.members.iter().filter_map(|m| view.get(m)))
                        .cloned()
                        .collect()
                };
                let items: Vec<TimelineRow> = match &row.key {
                    RowKey::Run(..) | RowKey::Explored(..) | RowKey::Live(..) => members(),
                    // A thought's row in an open run shows the thoughts
                    // after it too.
                    _ => match view.get(id) {
                        Some(
                            one @ TimelineRow {
                                item:
                                    Item {
                                        body: ItemBody::Reasoning { .. },
                                        ..
                                    },
                                ..
                            },
                        ) => std::iter::once(one.clone()).chain(members()).collect(),
                        one => one.cloned().into_iter().collect(),
                    },
                };
                let calls = items.iter().filter(|m| is_call(m)).count();
                match (&row.key, items.as_slice()) {
                    (_, []) => div().into_any_element(),
                    // The question's card asks what the call does.
                    (key, _)
                        if (self.model.detailed()
                            || matches!(key, RowKey::Live(..) | RowKey::Run(..)))
                            && calls > 0
                            && items.iter().all(|m| !is_call(m) || asks(&m.item.body))
                            && !self.asked_rows(cx).is_empty() =>
                    {
                        return div().into_any_element();
                    }
                    (RowKey::Live(scope, _), [call, thought @ ..]) => {
                        self.live(scope, call, thought.first(), ix, cx)
                    }
                    (_, thoughts)
                        if calls == 0 && row.fold.is_none() && is_thought(&thoughts[0]) =>
                    {
                        let refs: Vec<&TimelineRow> = thoughts.iter().collect();
                        self.thoughts(&row.key, &refs, ix, cx)
                    }
                    // A patch card already has the run's summary and status.
                    (RowKey::Run(..), [one])
                        if row.inline_card() && Patch::of(&one.item.body).is_some() =>
                    {
                        self.tool(&row.key, one, ix, Place::Row, None, cx)
                    }
                    // A lone call reads as a run of one; open, its card
                    // follows, open.
                    (RowKey::Run(..), [one]) if row.inline_card() => {
                        let header = self.run(&row, &[one], ix, cx);
                        if self.model.is_open(&row.key) {
                            let card = self.tool(&row.key, one, ix, Place::UnderRun, None, cx);
                            div()
                                .flex()
                                .flex_col()
                                .child(header)
                                .child(card)
                                .into_any_element()
                        } else {
                            header
                        }
                    }
                    (RowKey::Explored(..), members) => {
                        let refs: Vec<&TimelineRow> = members.iter().collect();
                        self.run(&row, &refs, ix, cx)
                    }
                    (RowKey::Run(..), members) => {
                        let refs: Vec<&TimelineRow> = members.iter().collect();
                        self.run(&row, &refs, ix, cx)
                    }
                    (_, [one, ..]) => {
                        let member = row.members.first().and_then(|m| view.get(m)).cloned();
                        self.item(&row.key, one, member.as_ref(), ix, window, cx)
                    }
                }
            }
        };
        let content = match self.image_strip(&row, ix, cx) {
            Some(strip) => div()
                .flex()
                .flex_col()
                .child(content)
                .child(strip)
                .into_any_element(),
            None => content,
        };
        let framed = frame(&row, content);
        if self.turn_fold.rendering_ghost {
            framed
        } else {
            self.animate_fold_row(&row, framed, window, cx)
        }
    }

    /// Item `item` of row `ix`, its text selectable as that row's, with
    /// its skill instructions or the restart a rewind includes, if any.
    fn item(
        &mut self,
        key: &RowKey,
        row: &TimelineRow,
        member: Option<&TimelineRow>,
        ix: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let item = &row.item;
        let open = self.model.is_open(key);
        match &item.body {
            ItemBody::UserMessage {
                text,
                attachments,
                source,
                action,
                ..
            } => self.render_user_message(
                key,
                item,
                *action,
                source.as_ref(),
                text,
                attachments,
                open,
                member,
                ix,
                window,
                cx,
            ),
            ItemBody::AssistantText { text, .. } => {
                let me = cx.entity().downgrade();
                self.text_part(item, text, row.text_total, 0, false, None, ix, &me, cx)
            }
            ItemBody::AsyncQuestions { context, questions } => {
                let mut body = div().flex().flex_col().gap(style::space::S10);
                if !context.is_empty() {
                    body = body.child(self.markdown(item, context, ix));
                }
                // The introduction uses the first selection body. The
                // second holds each title followed by its option labels.
                let mut select = self.select_at(ix, 1);
                select.key.0 += 1;
                for q in questions {
                    body = body.child(self.async_question(q, &select, window, cx));
                    select.key.1 += 1 + q.options.len();
                }
                body.into_any_element()
            }
            ItemBody::Reasoning { .. } => self.thoughts(key, &[row], ix, cx),
            ItemBody::ToolCall {
                tool: ToolKind::Skill,
                ..
            } => match super::skill::Skill::of_call(row, member) {
                Some(mut skill) => {
                    if self.calls_cut() && skill.state == super::skill::State::Loading {
                        skill.state = super::skill::State::Interrupted;
                    }
                    let select = self.select_at(ix, 0);
                    self.skill_line(&skill, key, key, select, cx)
                }
                None => div().into_any_element(),
            },
            ItemBody::ToolCall { .. } if super::subagent_type::defines_subagent(&item.body) => {
                match super::subagent_type::SubagentType::of_call(row) {
                    Some(mut agent) => {
                        if self.calls_cut() && agent.state == super::subagent_type::State::Defining
                        {
                            agent.state = super::subagent_type::State::Interrupted;
                        }
                        let select = self.select_at(ix, 0);
                        self.subagent_type_line(&agent, key, select, cx)
                    }
                    None => div().into_any_element(),
                }
            }
            ItemBody::ToolCall { .. }
                if self.model.is_item_card(&item.id)
                    && let Some(file) = super::status_items::item_checked(&item.body) =>
            {
                self.status_item_card(&item.id, file, cx)
            }
            ItemBody::ToolCall { .. } => {
                match super::wakeups::wake_up_set(&item.body)
                    .and_then(|id| self.wake_up_row(id, cx))
                {
                    Some(row) => row,
                    None => self.tool(key, row, ix, Place::Row, None, cx),
                }
            }
            ItemBody::Subagent { .. } => self.subagent_handoff(key, row, open, ix, cx),
            ItemBody::TodoList { todos } => Self::render_todo_list(todos),
            ItemBody::Plan { markdown } => {
                let answer = member.and_then(|request| match &request.item.body {
                    ItemBody::Request { resolution, .. } => Some(resolution.as_ref()),
                    _ => None,
                });
                let me = cx.entity().downgrade();
                self.render_plan(item, markdown, row.text_total, answer, ix, &me)
            }
            ItemBody::Request {
                req,
                resolution: Some(Resolution::Refused {}),
                ..
            } => refused_row(req, self.harness()).into_any_element(),
            // An open question is answered where it was asked, until
            // `Live` closes it.
            ItemBody::Request {
                id,
                req: Request::Question { .. },
                ..
            } if matches!(key, RowKey::Item(ScopeId::Main {}, _))
                && let Some(card) = self.asked_card(id, window, cx) =>
            {
                card
            }
            ItemBody::Request {
                req, resolution, ..
            } => {
                // A subagent's open request sits in the lead's transcript;
                // it names the subagent that waits.
                let asker =
                    (req.subagent())
                        .filter(|_| resolution.is_none())
                        .map(|task| match self.find_subagent(task, cx) {
                            Some(agent) => agent.name(),
                            None => crate::subagents::FALLBACK_NAME.to_owned(),
                        });
                self.request_row(key, req, resolution.as_ref(), asker, open, ix, cx)
            }
            ItemBody::Notice {
                notice: Notice::SignedOut {},
            } => self.signed_out(&item.id, cx),
            ItemBody::Notice {
                notice: Notice::Error { message },
            } => self.render_error(key, &item.id, message, ix, cx),
            ItemBody::Notice {
                notice: notice @ Notice::Rewound { rewind, .. },
            } => {
                let rules = member
                    .and_then(super::model::restart_rules)
                    .unwrap_or_default();
                self.render_rewound(item, notice, *rewind, rules, ix, cx)
            }
            ItemBody::Notice {
                notice: notice @ Notice::HandedOver { from, .. },
            } => self.render_handed_over(notice, *from, ix, cx),
            ItemBody::Notice {
                notice: Notice::SideChat { from, title, .. },
            } => self.render_side_chat(*from, title.as_deref(), ix, cx),
            ItemBody::Notice {
                notice: notice @ Notice::Published { url, .. },
            } => self.render_published(notice, url, ix),
            ItemBody::Notice {
                notice:
                    notice @ Notice::Note {
                        detail: Some(detail),
                        ..
                    },
            } => self.render_note(key, notice, detail, open, ix, cx),
            ItemBody::Notice { notice } if notice.is_context() => context_row(
                notice,
                item.status,
                item.at_ms,
                self.as_of,
                self.select_at(ix, 0),
            ),
            ItemBody::Notice { notice } => notice_row(notice, None, self.select_at(ix, 0)),
            ItemBody::Raw { preview, .. } => self.render_raw(preview, ix),
            ItemBody::SubagentReport { .. } => self.subagent_report(row, ix, cx),
            // Drawn with the call, prompt or files card it belongs to.
            ItemBody::SkillInstructions { .. } | ItemBody::TurnDiff { .. } => {
                div().into_any_element()
            }
        }
    }

    /// The directories this session runs in, its cwd and its worktree's
    /// root: a `cd` into one of them says nothing a card needs.
    pub(super) fn dirs(&self) -> Vec<String> {
        let Some(facts) = &self.facts else {
            return Vec::new();
        };
        let mut dirs = vec![facts.cwd.clone()];
        dirs.extend(facts.worktree.as_ref().map(|(w, _)| w.path.clone()));
        dirs
    }

    /// Body `part` of row `ix` of the transcript's selection, numbered so
    /// bodies key in reading order.
    pub(super) fn select_body(&self, ix: usize, part: usize) -> SelectBody {
        SelectBody {
            state: self.row_selection().clone(),
            body: ix * 2 + part,
            color: chasm_ui::theme::Palette::current().selection,
            registry: None,
        }
    }

    /// Paragraph `n` of row `ix`'s first body in the transcript's selection.
    pub(super) fn select_at(&self, ix: usize, n: usize) -> Select {
        let body = self.select_body(ix, 0);
        Select {
            state: body.state,
            key: (body.body, n),
            color: body.color,
            registry: None,
        }
    }

    /// Whether the press now ending was a drag, which a click on a header
    /// then doesn't fold.
    pub(super) fn dragged(&self, cx: &App) -> bool {
        self.pressed_selection().read(cx).moved()
    }

    pub(super) fn markdown(&mut self, item: &Item, text: &str, ix: usize) -> AnyElement {
        let streaming = item.status == ItemStatus::Streaming;
        let styles = (self.markup.clone(), self.markup_plain.clone());
        let body = self.markdown_body(&item.id, streaming, text, ix, styles);
        text_end(body, item.status, !self.as_of.lost()).into_any_element()
    }

    /// `text` as Markdown under cache key `id`, styled `(settled, tail)`:
    /// the settled blocks, then, while `streaming`, the last chunk as the
    /// tail, which is still being written.
    pub(super) fn markdown_body(
        &mut self,
        id: &chasm_model::ItemId,
        streaming: bool,
        text: &str,
        ix: usize,
        (settled, plain): (Rc<MarkupStyle>, Rc<MarkupStyle>),
    ) -> Div {
        let parsed = self.markdown.get(id, text, streaming);
        let mut body = div().flex().flex_col().w_full();
        if !parsed.settled.is_empty() {
            body = body.child(chasm_markup_view::render_blocks(
                &parsed.settled,
                &settled,
                body_id("md", id, 0),
                Some(self.select_body(ix, 0)),
            ));
        }
        if let Some(tail) = &parsed.tail {
            // The gap the whole document would have between these blocks.
            let gap = match tail.first() {
                Some(next) => settled.gap_before(
                    next,
                    parsed.settled.last().map(std::rc::Rc::as_ref),
                    settled.block_gap,
                ),
                None => px(0.),
            };
            body = body.child(div().pt(gap).child(chasm_markup_view::render_blocks(
                tail,
                &plain,
                body_id("md-tail", id, 0),
                Some(self.select_body(ix, 1)),
            )));
        }
        body
    }
}
