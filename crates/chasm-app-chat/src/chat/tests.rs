use std::time::Instant;

use gpui::{EntityInputHandler, FocusHandle, TestAppContext, VisualTestContext};

pub(crate) use super::fixtures::*;
use super::*;
use crate::actions::draft::SAVE_DELAY;
pub(crate) use crate::fixtures::live;

/// Two chats side by side under a host holding focus, as a split
/// would mount them.
pub(super) struct Host {
    pub(super) focus: FocusHandle,
    pub(super) left: Entity<ChatView>,
    right: Entity<ChatView>,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .child(self.left.clone())
            .child(self.right.clone())
    }
}

pub(super) fn mount(cx: &mut TestAppContext) -> (Entity<Host>, VisualTestContext) {
    cx.update(|cx| {
        chasm_editor::init(cx);
        composer::init(cx);
        find::init(cx);
        viewer::init(cx);
        markup::init(cx);
        output_view::init(cx);
        rewind::init(cx);
        minimap::init(cx);
        SyncHub::init_offline(cx);
        Actions::init(cx);
    });
    cx.add_window_view(|window, cx| {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let left = cx.new(|cx| ChatView::new(session(1), Mode::Active, window, cx));
        let right = cx.new(|cx| ChatView::new(session(2), Mode::ReadOnly, window, cx));
        assert!(focus.is_focused(window), "a new chat took focus");
        Host { focus, left, right }
    })
}

/// Scrolls the transcript to its top and asks for the frame that shows it,
/// as scrolling a list alone doesn't.
fn scroll_to_top(chat: &Entity<ChatView>, cx: &mut VisualTestContext) {
    chat.update(cx, |chat, cx| {
        chat.list.scroll_by(px(-10000.));
        cx.notify();
    });
}

/// Each chat's renders so far.
fn all_renders(chats: &[Entity<ChatView>]) -> Vec<usize> {
    chats.iter().map(renders).collect()
}

pub(super) fn reply(
    pos: u64,
    text: &str,
    status: chasm_model::ItemStatus,
) -> chasm_protocol::TimelineRow {
    use chasm_model::{Item, ItemBody};
    use chasm_protocol::ItemRev;
    chasm_protocol::TimelineRow {
        pos: chasm_protocol::TimelinePos(pos),
        rev: ItemRev { epoch: 1, n: 1 },
        item: Item {
            id: ItemId::user(&format!("i{pos}")),
            scope: ScopeId::Main {},
            parent: None,
            turn: None,
            status,
            at_ms: 0,
            body: ItemBody::AssistantText {
                text: text.into(),
                resume_at: None,
            },
        },
        text_total: None,
    }
}

/// A chat says that the disk is full while it is.
#[gpui::test]
fn a_full_disk_shows_over_the_chat(cx: &mut TestAppContext) {
    let (host, mut cx) = mount(cx);
    let cx = &mut cx;
    let chat = host.read_with(cx, |host, _| host.left.clone());
    serve_live(cx, vec![(1, live(1, "")), (2, live(1, ""))], 0);
    for full in [true, false] {
        chat.update(cx, |chat, cx| {
            let mut facts = facts(chasm_model::Harness::Claude, String::new());
            facts.disk_full = full;
            chat.facts = Some(facts);
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(cx.debug_bounds("disk-full").is_some(), full);
    }
}

/// A prompt that didn't reach the agent shows with the line that offers to
/// send it again in view, until chasmd drops it.
#[gpui::test]
fn an_unsent_prompt_shows_with_its_resend(cx: &mut TestAppContext) {
    let (host, mut cx) = mount(cx);
    let cx = &mut cx;
    let chat = host.read_with(cx, |host, _| host.left.clone());
    let mut failed = live(1, "");
    failed.outbox.push(chasm_protocol::OutboxRow {
        intent_id: "dispatch".into(),
        kind: "user".into(),
        status: chasm_protocol::OutboxStatus::Failed,
        created_ms: 0,
        text: Some("Look at **this**\n\n".repeat(60)),
        attachments: Vec::new(),
        action: None,
    });
    serve_live(cx, vec![(1, failed), (2, live(1, ""))], 0);
    serve_timeline(cx, 1, vec![]);
    let line = cx.debug_bounds("unsent").unwrap();
    let edge = chat.read_with(cx, |chat, _| chat.list.viewport_bounds().bottom());
    assert!(
        line.top() >= edge,
        "{line:?} starts above the dock, at {edge}"
    );

    serve_live(cx, vec![(1, live(2, ""))], 1);
    assert!(cx.debug_bounds("unsent").is_none());
}

pub(super) fn upsert(row: chasm_protocol::TimelineRow) -> chasm_protocol::Op {
    chasm_protocol::Op::Upsert(Box::new(chasm_protocol::Row::Item(row)))
}

pub(super) fn timeline_delta(cx: &mut VisualTestContext, seq: u64, op: chasm_protocol::Op) {
    scope_delta(cx, 1, ScopeId::Main {}, 201, seq, op)
}

pub(super) fn scope_delta(
    cx: &mut VisualTestContext,
    n: u8,
    scope: ScopeId,
    sub: u32,
    seq: u64,
    op: chasm_protocol::Op,
) {
    let hub = cx.update(|_, cx| SyncHub::global(cx));
    let handle = hub.read_with(cx, |hub, _| {
        hub.handle(&timeline(session(n), scope)).unwrap()
    });
    let delta = chasm_client::Event::Topic {
        handle,
        msg: chasm_protocol::ServerMsg::Delta {
            sub: chasm_protocol::SubId(sub),
            seq,
            ops: vec![op],
        },
    };
    hub.update(cx, |hub, cx| hub.apply_events(vec![delta], cx));
    cx.run_until_parked_with_frame();
}

fn answering(cx: &mut VisualTestContext) -> bool {
    cx.update(|_, cx| {
        Actions::global(cx)
            .read(cx)
            .request_busy(session(1), &ask_id())
    })
}

pub(super) fn picks(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> dock::Picks {
    chat.read_with(cx, |chat, _| {
        chat.picks.get(&ask_id()).cloned().unwrap_or_default()
    })
}

/// `session(1)`'s `Live` with commands `compact` and `commit`, and
/// the agent `Explore`.
fn commanding() -> chasm_protocol::LiveSnapshot {
    use chasm_model::{AgentCommand, CommandKind};
    let command = |kind, name: &str| AgentCommand {
        kind,
        name: name.into(),
        description: Some(format!("{name}'s description")),
        argument_hint: None,
        source: None,
    };
    let state = chasm_model::LiveState {
        commands: vec![
            command(CommandKind::Command, "compact"),
            command(CommandKind::Command, "commit"),
            command(CommandKind::Agent, "Explore"),
        ],
        ..chasm_model::LiveState::default()
    };
    chasm_protocol::LiveSnapshot {
        state,
        ..live(1, "")
    }
}

pub(super) fn text(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> String {
    chat.read_with(cx, |chat, cx| chat.editor.read(cx).text().to_owned())
}

fn menu(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> Vec<String> {
    chat.read_with(cx, |chat, _| {
        let menu = &chat.completing;
        if !menu.showing() {
            return Vec::new();
        }
        menu.entries
            .iter()
            .enumerate()
            .map(|(ix, e)| {
                let name = match &e.choice {
                    completion::Choice::Command(c) if c.kind == chasm_model::CommandKind::Agent => {
                        c.name.clone()
                    }
                    completion::Choice::Command(c) => format!("/{}", c.name),
                    completion::Choice::File(p) => p.clone(),
                    completion::Choice::Reference(l) => l.reference.name.clone(),
                };
                if menu.chosen() == Some(ix) {
                    format!("[{name}]")
                } else {
                    name
                }
            })
            .collect()
    })
}

pub(super) fn sent(cx: &mut VisualTestContext) -> usize {
    cx.update(|_, cx| Actions::global(cx).read(cx).prompts.all(session(1)).count())
}

/// Whether the menu's Enter sends rather than chooses.
fn enter_sends(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> bool {
    chat.read_with(cx, |chat, cx| chat.typed_in_full(cx))
}

/// An attachment store in a temporary home, for pasted texts.
pub(super) fn store(
    cx: &mut VisualTestContext,
) -> (tempfile::TempDir, chasm_core::channel::ChannelPaths) {
    let home = tempfile::tempdir().unwrap();
    let channel = chasm_core::channel::Channel::parse("dev-attach").unwrap();
    let paths = chasm_core::channel::ChannelPaths::new(channel, home.path(), 501);
    cx.update(|_, cx| attachments::init(paths.clone(), cx));
    (home, paths)
}

pub(super) fn chips(
    chat: &Entity<ChatView>,
    cx: &mut VisualTestContext,
) -> Vec<chasm_model::Attachment> {
    chat.read_with(cx, |chat, cx| chat.draft_attachments(cx))
}

fn picked(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> Option<usize> {
    chat.read_with(cx, |chat, cx| chat.picked(cx))
}

/// Two pasted texts attached to the draft, `one` then `two`.
fn two_chips(
    chat: &Entity<ChatView>,
    cx: &mut VisualTestContext,
) -> (tempfile::TempDir, [chasm_model::Attachment; 2]) {
    let (home, paths) = store(cx);
    let made = ["one", "two"]
        .map(|t| attachments::import(&paths, attachments::Pending::Text(t.into())).unwrap());
    chat.update(cx, |chat, cx| {
        let session = chat.session;
        chat.actions
            .update(cx, |a, cx| a.set_attachments(session, made.to_vec(), cx));
    });
    (home, made)
}

/// An idle session whose last turn ended as `outcome`, and its
/// transcript: the turn's prompt, then an error notice of `notice_turn`.
fn errored(
    outcome: chasm_model::TurnOutcome,
    notice_turn: Option<chasm_model::TurnId>,
) -> (
    chasm_protocol::LiveSnapshot,
    Vec<chasm_protocol::TimelineRow>,
) {
    let turn = chasm_model::TurnId {
        run: chasm_model::RunSeq(1),
        n: 1,
    };
    let mut l = live(1, "");
    l.state.last_turn = Some(turn);
    l.state.last_turn_end = Some(chasm_model::TurnEnd {
        turn,
        outcome,
        since_ms: 0,
        at_ms: 1000,
    });
    let mut prompt = reply(0, "", ItemStatus::Complete);
    prompt.item.turn = Some(turn);
    prompt.item.body = ItemBody::UserMessage {
        text: "fix the lexer".into(),
        attachments: Vec::new(),
        action: None,
        source: None,
        steers: None,
    };
    let mut error = reply(1, "", ItemStatus::Complete);
    error.item.turn = notice_turn;
    error.item.body = ItemBody::Notice {
        notice: chasm_model::Notice::Error {
            message: "API Error: 529 overloaded".into(),
        },
    };
    (l, vec![prompt, error])
}

/// `session(1)`'s chat, focused, with `live` and `rows`.
fn transcript(
    cx: &mut TestAppContext,
    live: chasm_protocol::LiveSnapshot,
    rows: Vec<chasm_protocol::TimelineRow>,
) -> (Entity<ChatView>, VisualTestContext) {
    let (chats, mut window_cx) = mount_split(cx);
    let cx = &mut window_cx;
    serve_live(
        cx,
        vec![(1, live), (2, self::live(1, "")), (3, self::live(1, ""))],
        0,
    );
    serve_timeline(cx, 1, rows);
    for n in 2..=3 {
        serve_timeline(cx, n, Vec::new());
    }
    let chat = chats[0].clone();
    cx.update(|window, cx| {
        let focus = chat.read(cx).editor.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    });
    find::tests::frames(cx);
    (chat, window_cx)
}

fn sends(cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| {
        (SyncHub::global(cx).read(cx).acted().iter())
            .filter_map(|(_, a)| match a {
                chasm_protocol::Action::Send { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    })
}

/// Answers the composer's ask for earlier prompts with `prompts`.
fn list_prompts(chat: &Entity<ChatView>, prompts: &[&str], cx: &mut VisualTestContext) {
    chat.update(cx, |chat, cx| {
        let (req, ..) = chat.recall.asked.clone().expect("prompts asked for");
        let body = Ok(chasm_protocol::FetchBody::PromptHistory {
            prompts: prompts.iter().map(|p| (*p).to_owned()).collect(),
        });
        chat.recall_listed(&crate::sync::Fetched { req, body }, cx);
    });
    cx.run_until_parked_with_frame();
}

fn asked_prompts(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> bool {
    chat.read_with(cx, |chat, _| chat.recall.asked.is_some())
}

fn caret(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> usize {
    chat.read_with(cx, |chat, cx| chat.editor.read(cx).selected_range().start)
}

fn interrupting(cx: &mut VisualTestContext) -> bool {
    cx.update(|_, cx| {
        Actions::global(cx)
            .read(cx)
            .is_busy(&crate::actions::Busy::Interrupt(session(1)))
    })
}

/// `chat` working in a new directory holding `files`, kept while the
/// returned guard lives.
fn in_files(
    chat: &Entity<ChatView>,
    files: &[&str],
    cx: &mut VisualTestContext,
) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for f in files {
        let path = dir.path().join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }
    let cwd = dir.path().to_str().unwrap().to_owned();
    chat.update(cx, |chat, _| {
        chat.facts = Some(facts(chasm_model::Harness::Claude, cwd));
    });
    dir
}

fn editor_chips(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> Vec<chasm_editor::Chip> {
    chat.read_with(cx, |chat, cx| chat.editor.read(cx).chips().to_vec())
}

fn caret_range(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> std::ops::Range<usize> {
    chat.read_with(cx, |chat, cx| chat.editor.read(cx).selected_range())
}

/// `chat` as a session of `harness`, working in `cwd`.
pub(super) fn facts(harness: chasm_model::Harness, cwd: String) -> Facts {
    Facts {
        harness,
        approvals: chasm_model::ApprovalMode::default(),
        run_approvals: None,
        model: None,
        mode: None,
        effort: None,
        defaults: Default::default(),
        blank: false,
        unprompted: false,
        limit: None,
        role: Default::default(),
        harnesses: Vec::new(),
        other_account: None,
        last_harness: None,
        project: None,
        project_name: None,
        worktree: None,
        place: None,
        cwd,
        worktrees: Vec::new(),
        env_hint_hidden: false,
        setup: None,
        starting: false,
        disk_full: false,
    }
}

/// The follow-up draft as `Actions` holds it.
fn follow_up(cx: &mut VisualTestContext) -> String {
    cx.update(|_, cx| {
        (Actions::global(cx).read(cx).draft(session(1)))
            .map(|d| d.text().to_owned())
            .unwrap_or_default()
    })
}

/// `session(1)` asking a form, its follow-up draft `draft`.
fn asking_form(draft: &str) -> chasm_protocol::LiveSnapshot {
    let mut live = asking(&[(2, false), (2, true)]);
    live.draft.text = draft.into();
    live
}

/// A Codex session with `draft` as its follow-up, the caret after its
/// fourth byte, then asking a form, whose first question the user has the
/// composer answer.
fn form_over(cx: &mut TestAppContext, draft: &str) -> (Entity<ChatView>, VisualTestContext) {
    let (chat, mut window_cx) = asked(cx, live(1, draft));
    let cx = &mut window_cx;
    chat.update(cx, |chat, cx| {
        chat.facts = Some(facts(chasm_model::Harness::Codex, String::new()));
        chat.editor.update(cx, |e, cx| e.select_range(4..4, cx));
    });
    serve_live(cx, vec![(1, asking_form(draft))], 1);
    chat.update_in(cx, |chat, window, cx| {
        chat.write_own(&ask_id(), 0, window, cx)
    });
    cx.run_until_parked_with_frame();
    (chat, window_cx)
}

fn own(chat: &Entity<ChatView>, qi: usize, cx: &mut VisualTestContext) -> String {
    chat.read_with(cx, |chat, _| {
        (chat.forms.get(&ask_id()))
            .and_then(|f| f.own.get(qi))
            .map(|o| o.text.clone())
            .unwrap_or_default()
    })
}

/// Time enough to read a request on screen, and for chasmd to save what was
/// typed before.
fn read_request(cx: &mut VisualTestContext) {
    find::tests::frames(cx);
    cx.advance_clock(SETTLE);
    find::tests::frames(cx);
    save_draft(cx);
}

/// Has chasmd save `session(1)`'s draft. The app sends it when the delay
/// after the last key is over on the real clock, and what is sent while a
/// save is on its way waits for chasmd's answer.
fn save_draft(cx: &mut VisualTestContext) {
    let unsaved = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let actions = Actions::global(cx).read(cx);
            actions.draft(session(1)).is_some_and(|d| !d.settled())
        })
    };
    while unsaved(cx) {
        cx.update(|_, cx| Actions::global(cx).update(cx, |a, cx| a.flush(session(1), cx)));
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        hub.update(cx, |hub, cx| {
            let (action_id, action) = hub.acted().last().cloned().expect("a save");
            let chasm_protocol::Action::SetDraft { base_rev, .. } = action else {
                panic!("not a save: {action:?}");
            };
            let result = chasm_protocol::ActResult::Done {
                created: None,
                draft_rev: Some(chasm_protocol::DraftRev(base_rev.0 + 1)),
            };
            hub.apply_events(vec![chasm_client::Event::Ack { action_id, result }], cx);
        });
        find::tests::frames(cx);
    }
}

/// `session(1)` showing `live`, run by `harness`, and once the user had
/// time to read what it asks, `draft` written.
fn asked_of(
    cx: &mut TestAppContext,
    harness: chasm_model::Harness,
    mut live: chasm_protocol::LiveSnapshot,
    draft: &str,
) -> (Entity<ChatView>, VisualTestContext) {
    live.draft.text.clear();
    let (chat, mut window_cx) = asked(cx, live);
    let cx = &mut window_cx;
    chat.update(cx, |chat, cx| {
        chat.facts = Some(facts(harness, String::new()));
        cx.notify();
    });
    read_request(cx);
    write_draft(draft, cx);
    (chat, window_cx)
}

/// Writes `draft` as `session(1)`'s follow-up, in one go as a paste does.
fn write_draft(draft: &str, cx: &mut VisualTestContext) {
    cx.update(|_, cx| Actions::global(cx).update(cx, |a, cx| a.edited(session(1), draft, cx)));
    cx.run_until_parked_with_frame();
}

fn acted(cx: &mut VisualTestContext) -> Vec<chasm_protocol::Action> {
    cx.update(|_, cx| {
        let hub = SyncHub::global(cx);
        (hub.read(cx).acted().iter())
            .map(|(_, action)| action.clone())
            .collect()
    })
}

/// The follow-up sent while a card question is open answers it in the
/// user's own words, as its "Something else" row would, instead of
/// going to an agent that waits on the answer.
fn follow_up_answers(cx: &mut TestAppContext, harness: chasm_model::Harness) {
    let live = if harness == chasm_model::Harness::Pi {
        // Pi's text dialog has no options.
        asking(&[(0, false)])
    } else {
        asking(&[(2, false)])
    };
    let (chat, mut cx) = asked_of(cx, harness, live, "Yes, add it");
    let cx = &mut cx;
    cx.simulate_keystrokes("enter");
    let answers: Vec<_> = (acted(cx).into_iter())
        .filter_map(|action| match action {
            chasm_protocol::Action::Answer { answers, .. } => Some(answers),
            _ => None,
        })
        .collect();
    assert_eq!(answers.len(), 1);
    assert!(answers[0][0].labels.is_empty());
    assert_eq!(answers[0][0].text.as_deref(), Some("Yes, add it"));
    assert_eq!(sent(cx), 0);
    assert_eq!(follow_up(cx), "");
    assert_eq!(text(&chat, cx), "");
}

/// Longer than a key's pick shows before it answers.
pub(super) const KEY_PICK_TIME: std::time::Duration = std::time::Duration::from_millis(250);

mod attaching;
mod dock_keys;
mod drafting;
mod findings;
mod forms;
mod hashing;
mod history;
mod lifecycle;
mod media_menus;
mod mentioning;
mod on_send;
mod projection;
mod queued_edit;
mod read_images;
mod redraws;
mod referring;
mod remote_files;
mod replies;
mod sending;
mod server_files;
mod slash;
mod stopping;
mod tool_cards;
mod turn_changes;
mod watches;
