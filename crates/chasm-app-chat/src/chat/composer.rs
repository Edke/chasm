//! The composer under the dock: the session's draft in an editor, and what
//! sending it does now. By default Enter sends, or steers a running turn.
//! ⌥Enter queues a follow-up. Esc in an empty composer interrupts it, or
//! while the agent asks a question leaves the composer, so digits pick.
//!
//! A `/` starting the prompt, or an `@` or a `#` starting a word, opens a
//! menu of the agent's commands, of the worktree's files, chats and
//! worktrees, or of pull requests and issues ([`completion`]). A `#` is as
//! often plain text, so in its menu no row is chosen until the user moves
//! to one, and Enter still sends. While a menu shows, ↑ and ↓ move in it, Enter chooses, Tab chooses or opens a
//! directory, and Esc closes it. Enter on a command typed in full sends
//! the draft; Tab still chooses it. A mention of a file that exists, and a
//! command the agent has, are drawn as pills, and Backspace after a
//! mention deletes all of it. Backspace at the start of the text picks
//! the last attachment's chip, and again removes it; ← and → move the
//! pick, Esc or typing ends it.
//!
//! Otherwise ↑ with the caret on the first row recalls earlier prompts
//! ([`recall`]): the session's own, then its project's. ↓ on the last row
//! steps forward again, and past the newest back to the draft.
//!
//! While a form of questions is open the composer answers it instead: it
//! edits an own answer for each question, Enter answers and ⇧↵ starts a
//! new line. The follow-up draft waits meanwhile, and comes back as the
//! form closes.
//!
//! While a queued prompt is edited ([`super::queued_edit`]) the composer
//! shows it in place of the draft: sending saves it, and Esc cancels.
//!
//! The foot shows the model, and for a harness that has them the mode and
//! reasoning effort ([`settings`]). ⇧⇥ cycles a never-run session's agent.

use chasm_ui::tip::Beside as _;
use std::path::{Path, PathBuf};

use chasm_editor::{Editor, EditorEvent, EditorStyle};
use chasm_model::{ApprovalMode, Attachment, Harness};
use chasm_protocol::{
    Action, FetchBody, FetchReq, GithubReference, LiveSnapshot, ProjectId, SendMode,
};
use chasm_ui::menu::{MenuItem, anchored_menu};
use gpui::{
    AnimationExt as _, AnyElement, App, Context, Div, Entity, Focusable, FollowMode, FontWeight,
    HighlightStyle, Hsla, KeyBinding, MouseButton, ScrollHandle, SharedString, StyledText, Task,
    Window, actions, div, font, prelude::*, px,
};

use super::completion::{self, Choice, Entry, Kind, Trigger};
use super::file_mention;
use super::follow_up::{Does, OnSend};
use super::foot;
use super::github_mention::{Items, Lookup};
use super::mentions;
use super::recall;
use super::references::{self, Group, Known, Listed};
use super::side_chat;
use super::ui::{Cap, kbd};
use super::{ChatView, Mode};
use super::{attachments, meta};
use crate::actions::{Actions, Busy};
use crate::files::FileIndex;
use crate::icons::{Icon, icon};
use crate::keymap;
use crate::pickers::{On, model, with_menu};
use crate::style;
use crate::style::Typed as _;

actions!(
    composer,
    [
        Send,
        Steer,
        Stop,
        CycleAgent,
        CycleMode,
        IncreaseEffort,
        DecreaseEffort,
        RecallBack,
        RecallForward,
        /// Pages the transcript up from the composer.
        TranscriptPageUp,
        /// Pages the transcript down from the composer.
        TranscriptPageDown,
        MenuUp,
        MenuDown,
        /// Moves the completion menu's choice a page up.
        MenuPageUp,
        /// Moves the completion menu's choice a page down.
        MenuPageDown,
        MenuChoose,
        MenuOpen,
        MenuClose,
        StashDraft,
        /// Edits the latest queued prompt.
        EditQueued,
        PickChip,
        RemovePickedChip,
        /// Opens the picked image chip to mark it up.
        MarkUpPickedChip,
        PickPreviousChip,
        PickNextChip,
        UnpickChip
    ]
);

pub(super) const CONTEXT: &str = "Composer";
/// The composer's context while its completion menu shows.
const MENU_CONTEXT: &str = "Composer Completion";
/// The composer's context while one of its chips is picked.
const CHIP_CONTEXT: &str = "Composer ChipPicked";
/// The composer's context while its completion menu shows that nothing
/// matches: keys other than Esc do what they would without it.
const EMPTY_MENU_CONTEXT: &str = "Composer NoCompletion";
/// How far left of its `@` or `#` a menu starts.
const FILE_MENU_LEAD: f32 = 30.;
/// Such a menu's width, at most.
const FILE_MENU_WIDTH: f32 = 500.;
/// Below this width a chat's or worktree's row takes two lines.
const REFERENCE_LINE: f32 = 420.;
/// Below this width it takes as many as show where it is in full.
const REFERENCE_WRAP: f32 = 280.;
/// The menu list's height, at most (`.acl`).
const MENU_LIST_MAX: f32 = 296.;
/// Lists of files up to this long are searched on the main thread.
const SEARCH_INLINE: usize = 5_000;

/// The action of a command of `keys.composer`.
pub fn action(name: &str) -> Box<dyn gpui::Action> {
    match name {
        "send" => Box::new(Send),
        "steer" => Box::new(Steer),
        "stash-draft" => Box::new(StashDraft),
        "edit-queued" => Box::new(EditQueued),
        "stop" => Box::new(Stop),
        "increase-effort" => Box::new(IncreaseEffort),
        "decrease-effort" => Box::new(DecreaseEffort),
        "choose-location" => Box::new(super::launch::OpenLocationMenu),
        "choose-base" => Box::new(super::launch::OpenBaseMenu),
        "cycle-agent" => Box::new(CycleAgent),
        _ => Box::new(CycleMode),
    }
}

/// The key contexts in which a command of `keys.composer` applies.
pub fn contexts(name: &str) -> &'static [&'static str] {
    match name {
        "choose-location" => &[
            "Composer && LaunchLocation > Editor",
            "LaunchField > Editor",
        ],
        "choose-base" => &["Composer && LaunchBase > Editor", "LaunchField > Editor"],
        _ => &["Composer > Editor"],
    }
}

/// Binds the composer's keys, the built-in ones for `keys.composer`, over
/// the editor's own: call after [`chasm_editor::init`]. The window binds
/// them from its keymap (`keymap::apply`); a view under test binds these.
#[cfg(any(test, feature = "test-support"))]
pub fn init(cx: &mut App) {
    bind_fixed(cx);
    for (key, name) in chasm_config::DEFAULT_COMPOSER {
        for ctx in contexts(name) {
            if let Ok(binding) = KeyBinding::load(
                key,
                action(name),
                Some(std::rc::Rc::new(
                    gpui::KeyBindingContextPredicate::parse(ctx).expect("a context"),
                )),
                false,
                None,
                cx,
            ) {
                cx.bind_keys([binding]);
            }
        }
    }
    bind_menu(cx);
}

/// Binds the composer's keys that aren't commands: they depend on the
/// caret and the mention under it.
pub fn bind_fixed(cx: &mut App) {
    let ctx = Some("Composer > Editor");
    let chat = format!("{} && !Secret", super::find::CHAT_CONTEXT);
    let chat = Some(chat.as_str());
    cx.bind_keys([
        // Over the editor's, when the caret is on the edge row.
        KeyBinding::new("up", RecallBack, ctx),
        KeyBinding::new("down", RecallForward, ctx),
        // Over the editor's, while the draft fits without scrolling.
        KeyBinding::new("pageup", TranscriptPageUp, ctx),
        KeyBinding::new("pagedown", TranscriptPageDown, ctx),
        // Over the editor's, when the caret is at the start of the text.
        KeyBinding::new("backspace", PickChip, ctx),
        KeyBinding::new("enter", Send, Some("AsyncAnswer > Editor")),
        // The editor's paste keys, anywhere else in the chat: they paste
        // into the composer. An editor in the chat keeps its own, and the
        // secret field reads its keys itself.
        KeyBinding::new(chasm_editor::secondary!("v"), chasm_editor::Paste, chat),
        KeyBinding::new(PASTE_AS_TEXT, chasm_editor::PasteAsText, chat),
    ]);
    super::async_questions::bind(cx);
    super::approval::bind(cx);
}

/// Binds the completion menu's keys, and a picked chip's. After the
/// composer's, so these win while the menu shows or a chip is picked.
pub fn bind_menu(cx: &mut App) {
    let picked = Some("ChipPicked > Editor");
    cx.bind_keys([
        KeyBinding::new("backspace", RemovePickedChip, picked),
        KeyBinding::new("delete", RemovePickedChip, picked),
        KeyBinding::new("enter", MarkUpPickedChip, picked),
        KeyBinding::new("left", PickPreviousChip, picked),
        KeyBinding::new("right", PickNextChip, picked),
        KeyBinding::new("escape", UnpickChip, picked),
    ]);
    let menu = Some("Completion > Editor");
    cx.bind_keys([
        KeyBinding::new("up", MenuUp, menu),
        KeyBinding::new("ctrl-p", MenuUp, menu),
        KeyBinding::new("down", MenuDown, menu),
        KeyBinding::new("ctrl-n", MenuDown, menu),
        KeyBinding::new("pageup", MenuPageUp, menu),
        KeyBinding::new("pagedown", MenuPageDown, menu),
        KeyBinding::new("tab", MenuOpen, menu),
        KeyBinding::new("enter", MenuChoose, menu),
        KeyBinding::new("escape", MenuClose, menu),
        KeyBinding::new("escape", MenuClose, Some("NoCompletion > Editor")),
    ]);
}

/// The composer's completion menu.
#[derive(Default)]
pub(super) struct Completing {
    /// The word being completed, while the menu is open.
    trigger: Option<Trigger>,
    pub(super) entries: Vec<Entry>,
    pub(super) selected: usize,
    /// The user moved to the selected row, which one of [`Kind::Item`]
    /// takes for Enter to choose it.
    moved: bool,
    /// The chats and worktrees as the word being completed found them, and
    /// the pull requests and issues told of since.
    known: Option<Known>,
    /// Waits to ask GitHub for what the word being completed names.
    looking: Option<Task<()>>,
    /// The pointer moved over a reference's row since the word changed.
    pointed: bool,
    /// The height the list keeps as more is found, so that the row the user
    /// is choosing stays where it is.
    height: Option<gpui::Pixels>,
    /// The worktree's files the entries were found in.
    listing: Option<crate::files::Paths>,
    /// The word whose menu Esc closed, by its kind and start: it stays
    /// closed until the caret leaves the word.
    dismissed: Option<(Kind, usize)>,
    /// Where the file menu was last drawn, by its word's start: kept for
    /// a frame whose text the editor hasn't laid out yet.
    left: std::cell::Cell<Option<(usize, gpui::Pixels)>>,
    pub(super) scroll: ScrollHandle,
    /// The kind and query the choices are for. Until they are for the
    /// word's, choosing does nothing.
    answered: Option<(Kind, String)>,
    /// Counts file searches; only the latest one's answer shows.
    search: u64,
    /// The latest file search off the main thread, and its query.
    searching: Option<(String, Task<()>)>,
    /// The start of the mention being edited, kept as text while the
    /// caret or selection stays in it.
    typing: Option<usize>,
    /// The draft's length when `typing` was last followed.
    typed_len: usize,
    /// What mentioned paths were known to be when the chips were made;
    /// see [`file_mention::kinds_epoch`].
    pub(super) kinds_epoch: u64,
}

/// The editor's key that pastes a long text as text, not as a chip.
#[cfg(target_os = "macos")]
pub(super) const PASTE_AS_TEXT: &str = "shift-cmd-v";
#[cfg(not(target_os = "macos"))]
pub(super) const PASTE_AS_TEXT: &str = "ctrl-shift-v";

/// How much of the transcript's height a page key scrolls it, keeping
/// a few lines of the last screen in sight.
const PAGE: f32 = 0.9;

/// How tall the composer's attachments grow before they scroll: two rows
/// of tiles, the row gap and the padding above them.
const ATTACHMENTS_MAX: f32 = 2. * attachments::tiles::HEIGHT + ATTACHMENTS_GAP + ATTACHMENTS_TOP;
/// The least they shrink to in a short pane: a row of tiles.
const ATTACHMENTS_MIN: f32 = attachments::tiles::HEIGHT + ATTACHMENTS_TOP;
const ATTACHMENTS_GAP: f32 = 6.;
const ATTACHMENTS_TOP: f32 = 10.;

impl Completing {
    /// For a draft `typed_len` bytes long.
    pub(super) fn over(typed_len: usize) -> Self {
        Self {
            typed_len,
            ..Self::default()
        }
    }

    /// Whether the menu shows: with choices, or once it is known there
    /// are none, which a `#` doesn't say.
    pub(super) fn showing(&self) -> bool {
        self.trigger.is_some()
            && (!self.entries.is_empty() || (self.current() && self.kind() != Some(Kind::Item)))
    }

    /// Whether a word's first search is still under way, before there is a
    /// list to show. Enter waits for what it finds.
    fn opening(&self) -> bool {
        self.trigger.is_some() && self.searching.is_some() && !self.showing()
    }

    /// The row Enter chooses, if any.
    pub(super) fn chosen(&self) -> Option<usize> {
        (self.moved || self.kind() != Some(Kind::Item)).then_some(self.selected)
    }

    /// How many file searches it started.
    #[cfg(test)]
    pub(super) fn searches(&self) -> u64 {
        self.search
    }

    /// Simulate a result that arrives even after the menu cancels the search.
    #[cfg(test)]
    pub(super) fn detach_search(&mut self) {
        let (_, task) = self.searching.as_mut().expect("a pending file search");
        std::mem::replace(task, Task::ready(())).detach();
    }

    fn kind(&self) -> Option<Kind> {
        self.trigger.as_ref().map(|t| t.kind)
    }

    /// Whether the choices answer the word being completed.
    fn current(&self) -> bool {
        self.trigger.as_ref().is_some_and(|t| {
            self.answered
                .as_ref()
                .is_some_and(|(kind, query)| *kind == t.kind && *query == t.query)
        })
    }
}

/// The composer's text style.
pub(super) fn editor_style() -> EditorStyle {
    let palette = chasm_ui::theme::Palette::current();
    EditorStyle {
        font: font(chasm_editor::platform::ui_font()),
        font_size: style::ty::BODY.design_size(),
        line_height: style::ty::BODY.design_line(),
        padding_x: px(14.),
        padding_top: px(11.),
        padding_bottom: px(4.),
        grow_rows: Some((2, 12)),
        ..palette.editor_style()
    }
}

/// What the session's turn allows the composer to do.
pub(super) struct Turn {
    /// The running turn, which a steer or an interrupt addresses.
    pub running: Option<chasm_model::TurnId>,
    /// A request Chasm doesn't understand is open: only deny and interrupt.
    pub unsupported: bool,
}

impl Turn {
    pub fn of(live: Option<&LiveSnapshot>) -> Self {
        let state = live.map(|l| &l.state);
        Self {
            running: state.and_then(|s| match &s.turn {
                chasm_model::TurnState::Running { turn, .. } => Some(*turn),
                chasm_model::TurnState::Idle {} => None,
            }),
            unsupported: state.is_some_and(|s| {
                s.open_requests
                    .iter()
                    .any(|r| matches!(r.req, chasm_model::Request::Unsupported { .. }))
            }),
        }
    }

    /// How a prompt meant to go as `mode` is sent: a steer needs a turn to
    /// land in; without one it is a prompt.
    fn send_mode(&self, mode: SendMode) -> SendMode {
        match (mode, self.running) {
            (SendMode::Steer, None) => SendMode::Queue,
            (mode, _) => mode,
        }
    }
}

/// What a step of the composer's undo history did to the draft's chips.
#[derive(Clone)]
pub(super) enum Converted {
    /// Took this chip away from this index.
    Removed(Attachment, usize),
    /// Put `new` in `old`'s place.
    Replaced { old: Attachment, new: Attachment },
}

impl ChatView {
    /// The composer's editor, holding the session's draft. It isn't
    /// focused: the host focuses an active chat's composer when it means to.
    pub(super) fn new_editor(
        session: chasm_model::SessionId,
        mode: Mode,
        actions: &Entity<Actions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Editor> {
        let text = actions
            .read(cx)
            .composing(session)
            .map(|d| d.text().to_owned())
            .unwrap_or_default();
        let editor = cx.new(|cx| {
            let mut editor = chasm_ui::theme::editor(&text, |_| editor_style(), cx);
            editor.set_read_only(mode != Mode::Active, cx);
            editor.continue_lists();
            editor.set_chip_tooltip(|text, bounds, _, cx| {
                let tip = crate::tooltip::text(text, cx);
                chasm_ui::tip::beside(tip, Some(bounds), cx)
            });
            editor.set_chip_menus(|text| {
                matches!(
                    mentions::tokens(text)[..],
                    [mentions::Found {
                        kind: mentions::Token::Path(_),
                        ..
                    }]
                )
            });
            editor.set_chip_spacing(mentions::gaps, mentions::whole_references);
            let end = text.len();
            editor.select_range(end..end, cx);
            editor
        });
        let chat = cx.entity().downgrade();
        editor.update(cx, |editor, _| {
            editor.set_paste_handler(move |item, window, cx| {
                let is_remote = chat
                    .read_with(cx, |this, cx| this.is_remote(cx))
                    .unwrap_or(false);
                let Some(intakes) = attachments::pasted(item, is_remote) else {
                    return false;
                };
                let chat = chat.clone();
                // The editor is being updated: take it in after.
                window.defer(cx, move |window, cx| {
                    chat.update(cx, |this, cx| this.take_in(intakes, window, cx))
                        .ok();
                });
                true
            });
        });
        cx.subscribe(&editor, |this, editor, event: &EditorEvent, cx| {
            match *event {
                EditorEvent::Undone(mark) => this.unconvert(mark, cx),
                EditorEvent::Redone(mark) => this.reconvert(mark, cx),
                EditorEvent::ChipMenu(ref range, at) => {
                    let mention = editor.read(cx).text()[range.clone()].to_owned();
                    this.mention_menu(&mention, at, cx);
                }
                EditorEvent::ChipClicked(ref range) => {
                    let mention = &editor.read(cx).text()[range.clone()];
                    let caret = range.end - usize::from(mention.starts_with("@\""));
                    this.completing.typing = Some(range.start);
                    this.paint_mentions(cx);
                    editor.update(cx, |e, cx| e.select_range(caret..caret, cx));
                    this.complete(false, cx);
                }
                _ => {}
            }
            if matches!(
                event,
                EditorEvent::Edited | EditorEvent::SelectionChanged(_)
            ) && this.picked_chip.take().is_some()
            {
                this.notify_composer(cx);
            }
            if *event == EditorEvent::Edited {
                this.typed_meanwhile();
                let text = editor.read(cx).text().to_owned();
                if !text.is_empty() {
                    this.leave_unread_form();
                }
                if let Some((request, qi)) = this.answering.clone() {
                    this.own_edited(&request, qi, &text, cx);
                } else if this.recall.showing(&text) {
                    // A recalled prompt previews over the draft, which
                    // stays as typed until the prompt is edited or sent.
                } else {
                    // An edited recalled prompt was begun when it showed.
                    let recalled = this.recall.walking();
                    let answers = this.recalled_for.take();
                    this.recall.end();
                    if this.draft_text(cx) != text {
                        let session = this.session;
                        this.actions.update(cx, |a, cx| {
                            if recalled {
                                a.begin_draft(session, answers);
                            }
                            a.composed(session, &text, cx);
                        });
                    }
                }
            }
            let typing = this.completing.typing;
            if matches!(
                event,
                EditorEvent::Edited | EditorEvent::SelectionChanged(_)
            ) {
                this.follow_typing(*event == EditorEvent::Edited, cx);
            }
            if matches!(
                event,
                EditorEvent::Edited
                    | EditorEvent::SelectionChanged(_)
                    | EditorEvent::ExtraSelectionsChanged
                    | EditorEvent::CompositionChanged
            ) {
                this.complete(false, cx);
            }
            if *event == EditorEvent::Edited || this.completing.typing != typing {
                this.paint_mentions(cx);
            }
        })
        .detach();
        let handle = editor.read(cx).focus_handle(cx);
        cx.on_blur(&handle, window, |this, _, cx| {
            let session = this.session;
            this.actions.update(cx, |a, cx| a.flush(session, cx));
            this.picked_chip = None;
            // The composer's ring follows its focus.
            this.notify_composer(cx);
        })
        .detach();
        cx.on_focus(&handle, window, |this, _, cx| this.notify_composer(cx))
            .detach();
        editor
    }

    /// Takes pasted or dropped `intakes` into the draft: text at the
    /// cursor, and files as attachments once read and stored, off the main
    /// thread.
    pub(crate) fn take_in(
        &mut self,
        mut intakes: Vec<attachments::Intake>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A launch takes the draft as it was sent.
        if self.composer_locked(cx) {
            return;
        }
        self.leave_unread_form();
        let answering = self.answering.clone();
        // Text first: the draft takes the edit before an import changes
        // it, which would otherwise put the draft's older text back.
        intakes.sort_by_key(|i| !matches!(i, attachments::Intake::Mentions { .. }));
        for intake in intakes {
            match intake {
                attachments::Intake::Mentions { text, paths } => {
                    if answering.is_none() {
                        let session = self.session;
                        self.actions
                            .update(cx, |a, _| a.note_dropped(session, paths));
                    }
                    self.editor.update(cx, |e, cx| {
                        // Dropped files' mentions each start a word.
                        let before = &e.text()[..e.selected_range().start];
                        let text = match before.ends_with(|c: char| !c.is_whitespace()) {
                            true => format!(" {text}"),
                            false => text,
                        };
                        e.paste_text(&text, window, cx)
                    });
                }
                // An answer to the open form stays text, however long.
                attachments::Intake::Files(files)
                    if answering.is_some()
                        && files
                            .iter()
                            .all(|f| matches!(f, attachments::Pending::Text(_))) =>
                {
                    for f in files {
                        if let attachments::Pending::Text(text) = f {
                            self.editor
                                .update(cx, |e, cx| e.paste_text(&text, window, cx));
                        }
                    }
                }
                attachments::Intake::Files(files) => match &answering {
                    Some((request, qi)) => self.attach_to_own(request.clone(), *qi, files, cx),
                    None => {
                        let session = self.session;
                        self.actions
                            .update(cx, |a, cx| a.import(session, files, cx));
                    }
                },
            }
        }
    }

    /// Takes `texts` selected in terminals as attachments, to where a file
    /// dropped on the composer goes. `false` while the chat isn't ready for
    /// them: its draft hasn't arrived, or something covers it.
    pub fn take_terminal_texts(
        &mut self,
        texts: &[attachments::SelectedText],
        cx: &mut Context<Self>,
    ) -> Result<bool, super::NoComposer> {
        match self.no_composer() {
            Some(super::NoComposer::Covered) => return Ok(false),
            Some(why) => return Err(why),
            None => {}
        }
        // A draft made before chasmd's own arrives would conflict with it.
        if self.live_ref(cx).is_none() {
            return Ok(false);
        }
        let files = (texts.iter().cloned())
            .map(attachments::Pending::Terminal)
            .collect();
        // The chat may not have been drawn since it came on screen, and what
        // it asks decides what a draft begun now is for.
        self.note_request(cx);
        self.leave_unread_form();
        match self.answering.clone() {
            Some((request, qi)) => self.attach_to_own(request, qi, files, cx),
            None => {
                let session = self.session;
                self.actions
                    .update(cx, |a, cx| a.import(session, files, cx));
            }
        }
        Ok(true)
    }

    /// Why the chat takes no message sent to it from elsewhere, such as a
    /// terminal beside it, in a sentence; `None` if it does.
    pub fn refuses_message(&self, cx: &App) -> Option<String> {
        match self.no_composer() {
            // What covers the chat keeps nothing from it.
            Some(super::NoComposer::Covered) | None => {}
            Some(why) => return Some(why.why().to_owned()),
        }
        // `no_composer` lets an answer through.
        if self.checkout_missing {
            return Some(super::NoComposer::CheckoutMissing.why().to_owned());
        }
        if Turn::of(self.live_ref(cx)).unsupported {
            return Some("Deny the agent’s request or interrupt it first.".to_owned());
        }
        if self.starts_elsewhere(cx)
            || self.should_submit_destination(cx)
            || self.launching()
            || self.remote_launch_in_flight(cx)
            || self.remote_launch_settled(cx)
        {
            return Some("The chat starts in another place with its first message.".to_owned());
        }
        let (why, _) = self.blank_facts(cx)?.unavailable()?;
        Some(format!("{}.", crate::actions::capitalized(&why)))
    }

    /// How the composer's Enter sends a prompt now.
    pub fn enter_mode(&self, cx: &App) -> SendMode {
        Turn::of(self.live_ref(cx)).send_mode(keymap::prompt_keys(cx).mode)
    }

    /// Whether the prompt `id`, just sent, waits in the queue rather than
    /// going to the agent now.
    pub fn queues(&self, id: chasm_model::ActionId, cx: &App) -> bool {
        self.live_ref(cx).is_some_and(|live| {
            let prompts = &self.actions.read(cx).prompts;
            let going = prompts.transcript(self.session, live, self.gate());
            !going.iter().any(|p| p.id == id)
        })
    }

    /// Opens, updates or closes the completion menu for the word at the
    /// caret. Unless `again`, choices already found for it are kept.
    pub(super) fn complete(&mut self, again: bool, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        if editor.is_composing() {
            self.close_menu(cx);
            return;
        }
        // A recalled prompt opens no menu, so ↑ and ↓ go on walking.
        let found = (self.mode == Mode::Active
            && editor.extra_selections().is_empty()
            && !self.recall.showing(editor.text()))
        .then(|| completion::trigger(editor.text(), editor.selected_range()))
        .flatten()
        // An answer is no prompt: `/` starts a path in it, not a command.
        .filter(|f| self.answering.is_none() || f.kind != Kind::Command);
        let menu = &mut self.completing;
        let Some(found) = found else {
            menu.dismissed = None;
            self.close_menu(cx);
            return;
        };
        // A mention that is a chip, the caret at its edge, isn't being
        // completed, nor is a whole session mention, a git reference or a
        // GitHub item, which name no file.
        let text = editor.text();
        let chipped = found.kind != Kind::Command
            && (menu.typing != Some(found.range.start)
                || chasm_model::mentioned_session(&text[found.range.start + 1..found.range.end])
                    .is_some()
                || chasm_model::GitReference::looks_like(&text[found.range.start..])
                || chasm_model::GithubMention::looks_like(&text[found.range.start..]));
        if chipped || menu.dismissed == Some((found.kind, found.range.start)) {
            self.close_menu(cx);
            return;
        }
        menu.dismissed = None;
        // One keystroke edits the text and moves the caret, and each asks
        // again: a search already under way for the word answers both.
        let asked = menu.current()
            || (found.kind == Kind::Mention
                && (menu.searching.as_ref()).is_some_and(|(query, _)| *query == found.query));
        if menu.trigger.as_ref() == Some(&found) && !again && asked {
            return;
        }
        let same = menu
            .trigger
            .as_ref()
            .is_some_and(|t| t.kind == found.kind && t.query == found.query);
        if !same {
            menu.selected = 0;
            menu.moved = false;
            menu.pointed = false;
            menu.height = None;
            menu.scroll.scroll_to_item(0);
        }
        if menu.kind() != Some(found.kind) {
            menu.entries.clear();
            menu.answered = None;
            menu.known = None;
        }
        let query = found.query.clone();
        let kind = found.kind;
        menu.trigger = Some(found);
        match kind {
            Kind::Command => {
                // A file search still under way answers another word.
                menu.searching = None;
                let draft = self.editor.read(cx).text();
                let reported: Vec<_> = self.prompt_commands(cx).cloned().collect();
                // A queued prompt goes to the agent as it is.
                let own = (self.editing.is_none())
                    .then(|| {
                        side_chat::commands(self.harness(), self.is_side_chat(), draft)
                            .into_iter()
                            .chain(super::goal::command(self.harness(), draft))
                            .chain(super::sign_in::commands(self.harness(), &reported, draft))
                    })
                    .into_iter()
                    .flatten();
                let list: Vec<_> = reported.iter().cloned().chain(own).collect();
                let choices = completion::commands(&list, &query);
                self.show_choices((kind, query), choices, cx);
            }
            Kind::Mention => {
                menu.looking = None;
                self.search_files(query, cx);
            }
            Kind::Item => {
                menu.searching = None;
                menu.looking = None;
                if menu.known.is_none() {
                    self.know_items(cx);
                }
                self.look_up(&query, cx);
                let found = (self.completing.known.as_ref())
                    .map(|known| known.items(&query))
                    .unwrap_or_default();
                self.show_choices((kind, query), found, cx);
            }
        }
    }

    /// Collects the pull requests and issues a `#` can refer to, and asks
    /// chasmd for those it last read.
    fn know_items(&mut self, cx: &mut Context<Self>) {
        let rows = self.hub.read(cx).index();
        let mut known = rows.map(|rows| Known::of(rows, self.session));
        let project = known.as_ref().and_then(|k| k.github().cloned());
        if let (Some(known), Some(project)) = (&mut known, project) {
            known.add(&Items::open(&project, cx));
            self.ask_github(project, None, cx);
        }
        self.completing.known = known;
    }

    /// Has GitHub asked for what `query` names once typing rests, unless it
    /// is known.
    fn look_up(&mut self, query: &str, cx: &mut Context<Self>) {
        let Some(known) = &mut self.completing.known else {
            return;
        };
        let (Some(find), Some(project)) = (known.wanted(query), known.github().cloned()) else {
            return;
        };
        match Items::lookup(&project, &find, cx) {
            Lookup::Known(items) => known.answer(&find, &items),
            Lookup::Ask(after) => {
                self.completing.looking = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(after).await;
                    this.update(cx, |this, cx| {
                        Items::asking(&find, cx);
                        this.ask_github(project, Some(find), cx);
                    })
                    .ok();
                }));
            }
            Lookup::No => {}
        }
    }

    fn ask_github(&mut self, project: ProjectId, find: Option<String>, cx: &mut Context<Self>) {
        let what = FetchReq::GithubReferences {
            project: project.clone(),
            find: find.clone(),
        };
        let this = cx.weak_entity();
        self.hub.update(cx, |hub, _| {
            hub.fetch_then(what, this, move |this: &mut Self, _, body, cx| {
                let items = match body {
                    Ok(FetchBody::GithubReferences { items }) => Some(items),
                    // The list goes on with what it has.
                    _ => None,
                };
                this.github_told(&project, find.as_deref(), items, cx);
            })
        });
    }

    /// Takes the pull requests and issues chasmd told of, or that GitHub
    /// found for `find`, into the list if it is still open on that.
    fn github_told(
        &mut self,
        project: &ProjectId,
        find: Option<&str>,
        items: Option<Vec<GithubReference>>,
        cx: &mut Context<Self>,
    ) {
        Items::told(project, find, items.as_deref(), cx);
        let menu = &mut self.completing;
        let (Some(known), Some(items)) = (&mut menu.known, items) else {
            return;
        };
        if known.github() != Some(project) {
            return;
        }
        match find {
            Some(find) => known.answer(find, &items),
            None => known.add(&items),
        }
        let Some(query) = (menu.trigger.as_ref())
            .filter(|t| t.kind == Kind::Item)
            .map(|t| t.query.clone())
        else {
            return;
        };
        // An answer to what was typed before waits for the next key.
        if !menu.current() || find.is_some_and(|find| !Known::wants(&query, find)) {
            return;
        }
        let Some(known) = &menu.known else { return };
        let found = known.items(&query);
        let hold = menu.moved || menu.pointed;
        let entries = references::joined(&menu.entries, found, &query, hold);
        if entries == menu.entries {
            return;
        }
        if hold && menu.height.is_none() {
            let height = menu.scroll.bounds().size.height;
            menu.height = (height > px(0.)).then_some(height);
        }
        self.show_choices((Kind::Item, query), entries, cx);
    }

    /// Searches the worktree's files for `query`, on the main thread for
    /// a short list and off it for a long one. Until a list is read, or a
    /// long search is done, the menu shows what it did.
    fn search_files(&mut self, query: String, cx: &mut Context<Self>) {
        let answers = (Kind::Mention, query.clone());
        self.completing.search += 1;
        self.completing.searching = None;
        let Some((root, inside)) = self.files_root() else {
            self.show_files(answers, Vec::new(), cx);
            return;
        };
        let index = FileIndex::global(cx);
        let host = self.host_id(cx);
        let paths = index.update(cx, |index, cx| match host.is_local() {
            true => index.paths(&root, cx),
            false => index.server_paths(&host, &root.to_string_lossy(), cx),
        });
        let Some(paths) = paths else {
            return;
        };
        let resolved = completion::resolve(&query, &inside);
        // A mention of a file is done, unless another file's name goes on
        // from it; a directory's goes on to what it holds.
        let exact = completion::mentioned(&query, &inside);
        let at_end = self
            .completing
            .trigger
            .as_ref()
            .is_some_and(|t| t.range.end == t.range.start + 1 + query.len());
        if at_end
            && !exact.ends_with('/')
            && paths.contains(&exact)
            && !paths
                .iter()
                .any(|p| p.len() > exact.len() && p.starts_with(exact.as_str()))
        {
            self.close_menu(cx);
            return;
        }
        self.completing.listing = Some(paths.clone());
        if paths.iter().len() <= SEARCH_INLINE {
            self.show_files(answers, completion::files(&paths, &resolved), cx);
            return;
        }
        let search = self.completing.search;
        let task = cx.background_spawn(async move { completion::files(&paths, &resolved) });
        let searching = cx.spawn(async move |this, cx| {
            let choices = task.await;
            this.update(cx, |this, cx| {
                if this.completing.search == search && this.completing.searching.is_some() {
                    this.show_files(answers, choices, cx);
                }
            })
            .ok();
        });
        self.completing.searching = Some((query, searching));
    }

    /// Finds what the word names now, if a search for it is still under way:
    /// a key that chooses can come before its answer.
    fn finish_search(&mut self, cx: &mut Context<Self>) {
        let menu = &mut self.completing;
        if menu.current() {
            return;
        }
        let (Some((query, _)), Some(paths)) = (menu.searching.take(), menu.listing.clone()) else {
            return;
        };
        let inside = self.files_root().map(|(_, d)| d).unwrap_or_default();
        let files = completion::files(&paths, &completion::resolve(&query, &inside));
        self.show_files((Kind::Mention, query), files, cx);
    }

    /// Shows the `files` found, and the chats and worktrees the same words
    /// name.
    fn show_files(&mut self, answers: (Kind, String), files: Vec<Entry>, cx: &mut Context<Self>) {
        if self.completing.known.is_none() {
            let rows = self.hub.read(cx).index();
            self.completing.known = rows.map(|rows| Known::of(rows, self.session));
        }
        let chats = (self.completing.known.as_ref())
            .map(|known| known.chats(&answers.1, crate::times::now_ms()))
            .unwrap_or_default();
        self.show_choices(answers, references::after_files(files, chats), cx);
    }

    fn show_choices(
        &mut self,
        answers: (Kind, String),
        choices: Vec<Entry>,
        cx: &mut Context<Self>,
    ) {
        let menu = &mut self.completing;
        menu.selected = menu.selected.min(choices.len().saturating_sub(1));
        menu.entries = choices;
        menu.answered = Some(answers);
        cx.notify();
    }

    pub(super) fn close_menu(&mut self, cx: &mut Context<Self>) {
        let menu = &mut self.completing;
        menu.searching = None;
        menu.looking = None;
        menu.answered = None;
        menu.known = None;
        if menu.trigger.take().is_some() || !menu.entries.is_empty() {
            menu.entries.clear();
            self.notify_composer(cx);
        }
    }

    /// The menu's choices changed under it: the agent's commands, the
    /// worktree's files, or which worktree it is.
    pub(super) fn choices_changed(&mut self, kind: Kind, cx: &mut Context<Self>) {
        if self.completing.kind() == Some(kind) {
            self.complete(true, cx);
        }
        self.paint_mentions(cx);
        // Sent prompts draw their mentions from the same lists.
        cx.notify();
    }

    /// Follows the mention opened by typing or clicking its chip. A deletion
    /// up to a collapsed mention's end leaves it a chip. A pasted `#` opens
    /// nothing: only a character typed in its word does.
    fn follow_typing(&mut self, edited: bool, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let len = editor.text().len();
        let selection = editor.selected_range();
        let found = completion::trigger(editor.text(), selection.clone())
            .filter(|t| t.kind != Kind::Command);
        let refers = found.as_ref().is_some_and(|t| t.kind == Kind::Item);
        let at = found.map(|t| t.range.start);
        let last = (editor.text()[..selection.end].chars().next_back()).map_or(0, char::len_utf8);
        // Typing after a chip, such as a full stop, doesn't open it.
        let held = at.is_some_and(|at| editor.held_chips().iter().any(|r| r.start == at));
        let menu = &mut self.completing;
        let typed =
            edited && len > menu.typed_len && !held && (!refers || len - menu.typed_len == last);
        menu.typed_len = len;
        menu.typing = match menu.typing {
            Some(start) if at == Some(start) => Some(start),
            // Selecting part of the path (or its quotes) keeps it editable,
            // even though there's no completion query for that selection.
            Some(start)
                if start <= selection.start
                    && mentions::tokens(editor.text()).iter().any(|t| {
                        t.range.start == start
                            && selection.end <= t.range.end
                            && matches!(t.kind, mentions::Token::Path(_))
                    }) =>
            {
                Some(start)
            }
            _ if typed => at,
            _ => None,
        };
    }

    /// The draft's file, folder, worktree, session, git and GitHub mentions as chips, but
    /// for the one being typed, and its command and agents, if the agent
    /// has them, as pills behind them.
    pub(super) fn paint_mentions(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).text().to_owned();
        let harness = self.harness();
        let cwd = self.facts.as_ref().map(|f| PathBuf::from(&f.cwd));
        let home = self.home(cx);
        let commands: Vec<_> = self.prompt_commands(cx).cloned().collect();
        // An answer names no commands.
        let commands = if self.answering.is_some() {
            &[][..]
        } else {
            &commands[..]
        };
        let side_chat = self.is_side_chat();
        let mut pills = Vec::new();
        let mut emphasis = Vec::new();
        let mut chips = Vec::new();
        for token in mentions::tokens_held(&text, self.editor.read(cx).held_chips()) {
            match &token.kind {
                mentions::Token::Path(path) => {
                    if self.completing.typing == Some(token.range.start) {
                        continue;
                    }
                    let Some(cwd) = &cwd else { continue };
                    let Some(m) = file_mention::resolve(path, cwd, home.as_deref()) else {
                        continue;
                    };
                    let kind = (!self.is_remote(cx))
                        .then(|| file_mention::kind(&m.path, cx))
                        .flatten();
                    let mut chip = file_mention::editor_chip(token.range, &m.look(kind));
                    // Text such as `@host`, which names no file, can still
                    // become part of a word.
                    chip.held = kind != Some(file_mention::Kind::Missing);
                    chips.push(chip);
                }
                mentions::Token::Worktree(w) => {
                    chips.push(file_mention::editor_chip(
                        token.range,
                        &super::worktree_mention::look(w),
                    ));
                }
                mentions::Token::Git(r) => {
                    let look = super::git_mention::look(r);
                    chips.push(file_mention::editor_chip(token.range, &look));
                }
                mentions::Token::Github(m) => {
                    let look = super::github_mention::look(m);
                    chips.push(file_mention::editor_chip(token.range, &look));
                }
                mentions::Token::Session(id) => {
                    let look = super::session_mention::look_in_app(*id, cx);
                    chips.push(file_mention::editor_chip(token.range, &look));
                }
                kind if self.answering.is_none()
                    && known_command(kind, harness, commands, side_chat) =>
                {
                    let color = style::alpha(style::accent(), 0.2);
                    if matches!(kind, mentions::Token::Command(_)) {
                        emphasis.push((token.range.clone(), Hsla::from(style::accent())));
                    }
                    pills.push((token.range, Hsla::from(color)));
                }
                _ => {}
            }
        }
        self.completing.kinds_epoch = file_mention::kinds_epoch(cx);
        self.editor.update(cx, |e, cx| {
            e.set_decorations(pills, cx);
            e.set_emphasis(emphasis, cx);
            e.set_chips(chips, cx);
        });
    }

    /// Opens the menu of the file or folder `mention`, a draft's chip,
    /// names at `at`.
    fn mention_menu(
        &mut self,
        mention: &str,
        at: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let [
            mentions::Found {
                kind: mentions::Token::Path(typed),
                ..
            },
        ] = &mentions::tokens(mention)[..]
        else {
            return;
        };
        let Some(facts) = self.facts.as_ref() else {
            return;
        };
        let home = self.home(cx);
        let Some(m) = file_mention::resolve(typed, Path::new(&facts.cwd), home.as_deref()) else {
            return;
        };
        let root = facts.worktree.as_ref().map(|(w, _)| w.path.as_str());
        let host = self.host_id(cx);
        let file = crate::file_actions::FileTarget::linked_on(host, root, &m.path, None);
        cx.emit(crate::file_actions::FileMenuRequested { file, at });
    }

    /// The home directory `~` stands for in the session's paths.
    pub(super) fn home(&self, cx: &App) -> Option<PathBuf> {
        match self.is_remote(cx) {
            true => Some(crate::paths::SERVER_HOME.into()),
            false => crate::paths::home_dir(),
        }
    }

    /// The worktree whose files `@` completes, and the session's directory
    /// relative to it.
    pub(super) fn files_root(&self) -> Option<(PathBuf, String)> {
        let facts = self.facts.as_ref()?;
        let root = facts
            .worktree
            .as_ref()
            .map_or(facts.cwd.as_str(), |(w, _)| w.path.as_str());
        let inside = Path::new(&facts.cwd)
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .unwrap_or_default()
            .to_owned();
        Some((PathBuf::from(root), inside))
    }

    fn move_in_menu(&mut self, down: bool, cx: &mut Context<Self>) {
        let menu = &mut self.completing;
        let len = menu.entries.len();
        if len == 0 {
            return;
        }
        menu.selected = match (menu.chosen(), down) {
            (None, true) => 0,
            (None, false) => len - 1,
            (Some(at), true) => (at + 1) % len,
            (Some(at), false) => (at + len - 1) % len,
        };
        menu.moved = true;
        menu.scroll.scroll_to_item(menu.selected);
        cx.notify();
    }

    /// Moves the choice by as many rows as the menu shows, stopping at its
    /// first and last.
    fn page_in_menu(&mut self, down: bool, cx: &mut Context<Self>) {
        let menu = &mut self.completing;
        let len = menu.entries.len();
        if len == 0 {
            return;
        }
        let shown = menu
            .scroll
            .bottom_item()
            .saturating_sub(menu.scroll.top_item());
        let page = shown.max(1);
        menu.selected = if down {
            (menu.selected + page).min(len - 1)
        } else {
            menu.selected.saturating_sub(page)
        };
        menu.moved = true;
        menu.scroll.scroll_to_item(menu.selected);
        cx.notify();
    }

    /// Whether the selected choice is a command already typed in full, so
    /// choosing it would leave the draft as it is and Enter sends instead.
    pub(super) fn typed_in_full(&self, cx: &App) -> bool {
        let menu = &self.completing;
        let (Some(trigger), Some(entry)) = (&menu.trigger, menu.entries.get(menu.selected)) else {
            return false;
        };
        let Choice::Command(_) = &entry.choice else {
            return false;
        };
        let text = self.editor.read(cx).text();
        menu.current()
            && text.get(trigger.range.clone())
                == Some(entry.choice.insert("", self.harness()).as_str())
    }

    /// Puts the choice at `ix` in the draft in place of the word, or with
    /// `open` goes on to what a directory holds.
    fn choose(&mut self, ix: usize, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(entry) = self.completing.entries.get(ix) {
            let choice = entry.choice.clone();
            let answered = self.completing.answered.clone();
            self.put(choice, answered, open, window, cx);
        }
    }

    /// Puts `choice`, one of the choices `answered`, in the draft in place
    /// of the word, if they still answer it.
    fn put(
        &mut self,
        choice: Choice,
        answered: Option<(Kind, String)>,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu = &self.completing;
        let Some(trigger) = menu.trigger.clone() else {
            return;
        };
        if !menu.current() || menu.answered != answered {
            return;
        }
        let inside = self.files_root().map(|(_, d)| d).unwrap_or_default();
        let harness = self.harness();
        self.editor.update(cx, |editor, cx| {
            let (range, insert, caret) =
                choice.accept(editor.text(), &trigger, &inside, open, harness);
            editor.replace_range(range, &insert, cx);
            editor.select_range(caret..caret, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
    }

    /// How far right in the composer the menu of the word at `start` goes,
    /// once the editor laid out its text.
    fn menu_left(&self, start: usize, rem: gpui::Pixels, cx: &App) -> Option<gpui::Pixels> {
        let editor = self.editor.read(cx);
        let x = editor.offset_bounds(start)?.origin.x - editor.bounds()?.origin.x;
        Some(x - style::r(FILE_MENU_LEAD).to_pixels(rem))
    }

    /// The completion menu above the composer while the composer has focus
    /// (`.acm`): the choices under their headings, or why there are none,
    /// and a footer naming where the selected one is from and the keys.
    /// The command menu spans the composer; the others start by their `@`
    /// or `#`. Choosing with the pointer leaves the focus in the editor.
    fn completion_menu(
        &self,
        focused: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = &self.completing;
        if !focused || !menu.showing() {
            return None;
        }
        let kind = menu.kind()?;
        let editor = self.editor.read(cx);
        let bounds = editor.bounds();
        let full = bounds.map_or(px(560.), |b| b.size.width);
        let scale = f32::from(style::r(1.).to_pixels(window.rem_size()));
        let (width, left) = match kind {
            Kind::Command => (full, px(0.)),
            Kind::Mention | Kind::Item => {
                let rem = window.rem_size();
                let width = full.min(style::r(FILE_MENU_WIDTH).to_pixels(rem));
                let start = menu.trigger.as_ref().map_or(0, |t| t.range.start);
                let x = match self.menu_left(start, rem, cx) {
                    Some(x) => {
                        menu.left.set(Some((start, x)));
                        x
                    }
                    None => {
                        // The editor lays the new text out in this frame.
                        // The next one places the menu under it, if typing
                        // moved the word.
                        let chat = cx.weak_entity();
                        window.on_next_frame(move |window, cx| {
                            let rem = window.rem_size();
                            chat.update(cx, |this, cx| {
                                let menu = &this.completing;
                                let open = menu.trigger.as_ref().map(|t| t.range.start);
                                let x = this.menu_left(start, rem, cx).map(|x| (start, x));
                                if open == Some(start) && (x.is_none() || x != menu.left.get()) {
                                    cx.notify();
                                }
                            })
                            .ok();
                        });
                        menu.left
                            .get()
                            .filter(|(at, _)| *at == start)
                            .map_or(px(0.), |(_, x)| x)
                    }
                };
                (width, x.min(full - width).max(px(0.)))
            }
        };
        let harness = self.harness().display_name();
        let under = |w: f32| width < style::r(w).to_pixels(window.rem_size());
        let fit = match () {
            () if under(REFERENCE_WRAP) => Fit::Wrapped,
            () if under(REFERENCE_LINE) => Fit::TwoLines,
            () => Fit::OneLine,
        };
        let scrolled = -f32::from(menu.scroll.offset().y) / scale;
        let mut in_view = in_view(&menu.entries, fit, scrolled, menu.selected).into_iter();
        let rows = menu.entries.iter().enumerate().map(|(ix, entry)| {
            let heading = (entry.heading.as_ref()).map(|h| menu_heading(&h.text, h.code, ix == 0));
            // A heading belongs to the row under it, so rows scroll into
            // view with theirs.
            let with_heading = div().flex_none().flex().flex_col().children(heading);
            if let Some(Err(height)) = in_view.next() {
                return with_heading.child(div().flex_none().h(style::r(height)));
            }
            let lit = menu.chosen() == Some(ix);
            let row = match &entry.choice {
                Choice::Command(command) => {
                    command_row(command, self.harness(), &entry.hits, lit, cx)
                }
                Choice::File(path) => {
                    let change = menu.listing.as_ref().and_then(|l| l.change(path));
                    file_row(path, &entry.hits, change, lit)
                }
                Choice::Reference(listed) => reference_row(listed, &entry.hits, fit, lit),
            };
            let row = row
                .id(("completion", ix))
                .when(kind == Kind::Item && !lit, |row| {
                    row.hover(|row| row.bg(style::hover()))
                })
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    // The pointer over a row doesn't take Enter from a `#`
                    // that is text.
                    if kind == Kind::Item {
                        this.completing.pointed = true;
                    } else if this.completing.selected != ix {
                        this.completing.selected = ix;
                        cx.notify();
                    }
                }))
                .on_mouse_down(MouseButton::Left, {
                    let choice = entry.choice.clone();
                    let answered = menu.answered.clone();
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        window.prevent_default();
                        this.put(choice.clone(), answered.clone(), false, window, cx);
                    })
                });
            with_heading.child(row)
        });
        let list = div()
            .id("completion-menu")
            .flex()
            .flex_col()
            .max_h(style::r(MENU_LIST_MAX))
            .when_some(menu.height, |list, height| list.max_h(height))
            // Shrinks below its cap when the panel meets the window's.
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&menu.scroll)
            .p(style::space::S4)
            .children(rows)
            .child(chasm_ui::scroll_edges::scroll_edges(
                "chat-composer-edges",
                &menu.scroll,
            ));
        let list = if menu.entries.is_empty() {
            let query = menu.trigger.as_ref().map_or("", |t| t.query.as_str());
            // What the composer's send key does with the command as typed.
            let send = keymap::prompt_keys(cx).primary;
            let refused = side_chat::requested(self.editor.read(cx).text())
                .and_then(|_| self.no_side_chat_here());
            let (title, hint) = match kind {
                Kind::Command if let Some(why) = refused => (
                    div()
                        .debug_selector(|| "side-chat-refused".to_owned())
                        .child(why),
                    format!("/{query} isn't sent to {harness}"),
                ),
                // A list on its way can't rule out what was typed.
                Kind::Command if self.live_ref(cx).is_some_and(|l| l.commands_pending()) => (
                    div()
                        .debug_selector(|| "commands-loading".to_owned())
                        .child(format!("Loading {harness} commands…")),
                    match &send {
                        Some(key) => format!("{key} sends /{query} to {harness} as typed"),
                        None => format!("/{query} is sent to {harness} as typed"),
                    },
                ),
                Kind::Command if self.live_ref(cx).is_some_and(|l| !l.commands().is_empty()) => (
                    empty_title("No command matches ", &format!("/{query}"), "", cx),
                    match &send {
                        Some(key) => format!("{key} sends it to {harness} as typed"),
                        None => format!("It is sent to {harness} as typed"),
                    },
                ),
                Kind::Command => (
                    empty_title(
                        &format!("{harness} has no commands Chasm can list"),
                        "",
                        "",
                        cx,
                    ),
                    match &send {
                        Some(key) => format!("Type one in full; {key} sends it as typed"),
                        None => "Type one in full; it is sent as typed".to_owned(),
                    },
                ),
                Kind::Mention => (
                    empty_title(
                        "No file, chat or worktree matches ",
                        &format!("@{query}"),
                        "",
                        cx,
                    ),
                    "esc keeps it as plain text".to_owned(),
                ),
                Kind::Item => return None,
            };
            list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(style::r(3.))
                    .px(style::space::S6)
                    .pt(style::r(8.))
                    .pb(style::r(9.))
                    .child(title)
                    .child(
                        div()
                            .ty(style::ty::CAPTION)
                            .text_color(style::faint())
                            .child(hint),
                    ),
            )
        } else {
            list
        };
        let pending = kind == Kind::Command
            && !menu.entries.is_empty()
            && self.live_ref(cx).is_some_and(|l| l.commands_pending());
        let source = (menu.chosen())
            .and_then(|ix| menu.entries.get(ix))
            .map(|entry| match &entry.choice {
                // The list shown is the last one read; a fresh one is on
                // its way.
                Choice::Command(_) if pending => div()
                    .debug_selector(|| "commands-refreshing".to_owned())
                    .child(format!("Updating {harness} commands…")),
                Choice::Command(command) => {
                    div().child(SharedString::from(command_source(command, harness)))
                }
                Choice::File(path) if path.ends_with('/') => div()
                    .flex()
                    .child(code_text(path))
                    .child(" · ⇥ opens it, ↵ mentions the folder"),
                Choice::File(_) => div().flex().children(self.files_root().map(|(root, _)| {
                    code_text(&format!(
                        "{}/",
                        crate::paths::tilde(&root.to_string_lossy())
                    ))
                })),
                Choice::Reference(listed) => div().child(listed.reference.about.clone()),
            })
            .or_else(|| {
                let empty = menu.trigger.as_ref().is_some_and(|t| t.query.is_empty());
                empty.then(|| div().child("Type a number or words to search GitHub"))
            });
        let verb = match kind {
            Kind::Command if self.typed_in_full(cx) => {
                if self.editing.is_some() {
                    "save"
                } else if self.manual_compact(self.editor.read(cx).text()) {
                    "compact"
                } else {
                    "send"
                }
            }
            Kind::Command => "insert",
            Kind::Mention | Kind::Item => "mention",
        };
        let keys: Vec<Div> = if menu.entries.is_empty() {
            vec![key_hint(&["esc"], Some("close"))]
        } else if menu.chosen().is_none() {
            vec![
                key_hint(&["↑", "↓"], Some("choose")),
                key_hint(&["⇥"], Some("first")),
                key_hint(&["esc"], None),
            ]
        } else {
            vec![
                key_hint(&["↑", "↓"], None),
                key_hint(&["↵"], Some(verb)),
                key_hint(&["esc"], None),
            ]
        };
        let footer = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S12)
            .h(style::r(29.))
            .px(style::space::S10)
            .border_t_1()
            .border_color(style::border())
            .bg(style::mix(style::bg(), 0.35, style::panel2()))
            .text_color(style::faint())
            .ty(style::ty::CAPTION)
            .whitespace_nowrap()
            .child(div().flex_1().min_w_0().overflow_hidden().children(source))
            .children(keys);
        let panel = chasm_ui::menu::panel()
            .id("completion-panel")
            .p_0()
            .w(width)
            .rounded(style::radius::R9)
            .bg(style::panel2())
            .border_color(style::edge())
            .overflow_hidden()
            .max_h(chasm_ui::menu::room(window))
            // The editor keeps the focus when the pointer misses a row.
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                cx.stop_propagation();
                window.prevent_default();
            })
            .child(list)
            .child(footer);
        Some(
            div()
                .absolute()
                .top_0()
                .left(left)
                .child(
                    anchored_menu(panel)
                        .anchor(gpui::Anchor::BottomLeft)
                        .offset_y(-style::r(6.)),
                )
                .into_any_element(),
        )
    }

    pub(super) fn detach(&mut self, attachment: &Attachment, cx: &mut Context<Self>) {
        if let Some((request, qi)) = self.answering.clone() {
            let own = self.own_mut(&request, qi);
            if let Some(ix) = own.attachments.iter().position(|a| a == attachment) {
                own.attachments.remove(ix);
                cx.notify();
            }
            return;
        }
        let session = self.session;
        let mut list = self.draft_attachments(cx);
        if let Some(ix) = list.iter().position(|a| a == attachment) {
            list.remove(ix);
            self.actions
                .update(cx, |a, cx| a.set_composed_attachments(session, list, cx));
        }
    }

    /// The picked chip's place on screen, while it still shows.
    pub(super) fn picked(&self, cx: &App) -> Option<usize> {
        self.picked_chip
            .filter(|ix| *ix < self.shown_attachments(cx).len())
    }

    /// What the composer has attached, in the order it shows: the tiles,
    /// then the chips.
    pub(super) fn on_screen(&self, cx: &App) -> Vec<Attachment> {
        let list = self.shown_attachments(cx);
        (attachments::tiles::screen_order(&list).into_iter())
            .map(|ix| list[ix].clone())
            .collect()
    }

    /// Picks the last chip on screen if the caret is at the start of the
    /// text, for the next Backspace to remove. Whether it took the key.
    fn pick_chip(&mut self, cx: &mut Context<Self>) -> bool {
        let editor = self.editor.read(cx);
        let at_start = editor.extra_selections().is_empty()
            && editor.selected_range() == (0..0)
            && !self.recall.showing(editor.text());
        let count = self.shown_attachments(cx).len();
        if self.mode != Mode::Active || !at_start || count == 0 {
            return false;
        }
        self.picked_chip = Some(count - 1);
        cx.notify();
        true
    }

    /// Moves the pick to the chip before (`back`) or after it. Past the
    /// last chip the pick ends, and keys go to the text again.
    fn step_pick(&mut self, back: bool, cx: &mut Context<Self>) {
        self.picked_chip = self.picked(cx).and_then(|ix| match back {
            true => Some(ix.saturating_sub(1)),
            false => (ix + 1 < self.shown_attachments(cx).len()).then_some(ix + 1),
        });
        cx.notify();
    }

    /// Removes the picked chip and picks the one before it, or the first
    /// left. Removing one from the draft is an undo step that brings it
    /// back.
    fn remove_picked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.on_screen(cx);
        let Some((ix, attachment)) = self.picked(cx).map(|ix| (ix, list[ix].clone())) else {
            self.picked_chip = None;
            return;
        };
        if self.answering.is_none() {
            // Undoing puts it back where it was in the draft.
            let at = (self.shown_attachments(cx).iter())
                .position(|a| *a == attachment)
                .unwrap_or(ix);
            let mark = self.converted.len() as u64;
            (self.converted).insert(mark, Converted::Removed(attachment.clone(), at));
            self.editor
                .update(cx, |e, cx| e.paste_text_marked("", mark, window, cx));
        }
        self.detach(&attachment, cx);
        self.picked_chip = (list.len() > 1).then(|| ix.saturating_sub(1));
        cx.notify();
    }

    /// Puts pasted text `attachment` of the draft into its text at the
    /// caret, in place of its chip, as one undo step that brings the chip
    /// back.
    pub(super) fn edit_as_text(
        &mut self,
        attachment: &Attachment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode != Mode::Active || self.answering.is_some() {
            return;
        }
        let list = self.draft_attachments(cx);
        let Some(ix) = list.iter().position(|a| a == attachment) else {
            return;
        };
        let Attachment::Text { blob, .. } = attachment else {
            return;
        };
        let Some(text) = attachments::pasted_text(blob, cx) else {
            return;
        };
        let mark = self.converted.len() as u64;
        (self.converted).insert(mark, Converted::Removed(attachment.clone(), ix));
        let handle = self.editor.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.editor
            .update(cx, |e, cx| e.paste_text_marked(&text, mark, window, cx));
        // The draft takes the text before it loses the chip, or it would
        // show its text without either.
        let (session, text) = (self.session, self.editor.read(cx).text().to_owned());
        self.actions
            .update(cx, |a, cx| a.composed(session, &text, cx));
        self.detach(attachment, cx);
    }

    /// Puts `new` in the draft in `old`'s place, as one undo step of the
    /// composer that brings `old` back.
    pub(super) fn replace_attachment(
        &mut self,
        old: &Attachment,
        new: Attachment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode != Mode::Active || self.answering.is_some() {
            return;
        }
        let list = self.draft_attachments(cx);
        if old == &new || !list.contains(old) || list.contains(&new) {
            return;
        }
        let mark = self.converted.len() as u64;
        self.converted.insert(
            mark,
            Converted::Replaced {
                old: old.clone(),
                new: new.clone(),
            },
        );
        self.editor
            .update(cx, |e, cx| e.paste_text_marked("", mark, window, cx));
        self.swap_attachment(old, new, cx);
    }

    /// Puts `new` in the draft where `old` is.
    fn swap_attachment(&mut self, old: &Attachment, new: Attachment, cx: &mut Context<Self>) {
        let mut list = self.draft_attachments(cx);
        if let Some(ix) = list.iter().position(|a| a == old)
            && !list.contains(&new)
        {
            list[ix] = new;
            let session = self.session;
            self.actions
                .update(cx, |a, cx| a.set_composed_attachments(session, list, cx));
        }
    }

    /// Brings back the chip edit `mark`, now undone, took away or
    /// replaced, where it was.
    fn unconvert(&mut self, mark: u64, cx: &mut Context<Self>) {
        if self.answering.is_some() {
            return;
        }
        match self.converted.get(&mark).cloned() {
            Some(Converted::Removed(attachment, ix)) => {
                let mut list = self.draft_attachments(cx);
                if list.contains(&attachment) {
                    return;
                }
                list.insert(ix.min(list.len()), attachment);
                let session = self.session;
                self.actions
                    .update(cx, |a, cx| a.set_composed_attachments(session, list, cx));
            }
            Some(Converted::Replaced { old, new }) => self.swap_attachment(&new, old, cx),
            None => {}
        }
    }

    /// Takes the chip of edit `mark`, now redone, away again, or replaces
    /// it again.
    fn reconvert(&mut self, mark: u64, cx: &mut Context<Self>) {
        if self.answering.is_some() {
            return;
        }
        match self.converted.get(&mark).cloned() {
            Some(Converted::Removed(attachment, _)) => self.detach(&attachment, cx),
            Some(Converted::Replaced { old, new }) => self.swap_attachment(&old, new, cx),
            None => {}
        }
    }

    pub(super) fn draft_attachments(&self, cx: &App) -> Vec<Attachment> {
        self.actions
            .read(cx)
            .composing(self.session)
            .map(|d| d.attachments().to_vec())
            .unwrap_or_default()
    }

    /// What the composer has attached: to the own answer it edits, or to
    /// the follow-up draft.
    pub(super) fn shown_attachments(&self, cx: &App) -> Vec<Attachment> {
        match &self.answering {
            Some((request, qi)) => (self.forms.get(request))
                .and_then(|f| f.own.get(*qi))
                .map(|o| o.attachments.clone())
                .unwrap_or_default(),
            None => self.draft_attachments(cx),
        }
    }

    fn has_shown_attachments(&self, cx: &App) -> bool {
        match &self.answering {
            Some((request, qi)) => (self.forms.get(request))
                .and_then(|f| f.own.get(*qi))
                .is_some_and(|o| !o.attachments.is_empty()),
            None => self
                .actions
                .read(cx)
                .composing(self.session)
                .is_some_and(|d| !d.attachments().is_empty()),
        }
    }

    /// The draft's pasted texts the agent gets as files, being too long to
    /// send in full. None while answering a question.
    pub(super) fn by_file(&self, cx: &App) -> Vec<Attachment> {
        let actions = self.actions.read(cx);
        let Some(draft) = (actions.composing(self.session)).filter(|_| self.answering.is_none())
        else {
            return Vec::new();
        };
        let list = draft.attachments();
        (chasm_model::by_file(draft.text(), list).pasted.iter())
            .map(|i| list[*i].clone())
            .collect()
    }

    /// Only the draft the composer is editing waits for its imports.
    pub(super) fn composer_importing(&self, cx: &App) -> bool {
        match &self.answering {
            Some((request, qi)) => (self.forms.get(request))
                .and_then(|f| f.own.get(*qi))
                .is_some_and(|o| !o.imports.is_empty()),
            None => {
                self.actions.read(cx).composing_import(self.session)
                    || !self.marking.flattening.is_empty()
            }
        }
    }

    /// The files on their way into the composer, whose tiles show.
    pub(super) fn waiting(&self, cx: &App) -> Vec<attachments::importing::Waiting> {
        match &self.answering {
            Some((request, qi)) => (self.forms.get(request))
                .and_then(|f| f.own.get(*qi))
                .map(|o| o.imports.waiting())
                .unwrap_or_default(),
            None => (self.actions.read(cx)).composing_waiting(self.session),
        }
    }

    /// Keeps the composer's pasted texts read for their tiles, and only
    /// those.
    pub(super) fn keep_draft_texts(&mut self, cx: &mut Context<Self>) {
        let mut list = self.shown_attachments(cx);
        list.extend(self.waiting(cx).into_iter().filter_map(|w| w.made));
        let blobs: Vec<_> = (list.iter())
            .filter_map(|a| match a {
                Attachment::Text { blob, .. } => Some(blob),
                _ => None,
            })
            .collect();
        self.draft_texts.retain(|blob, _| blobs.contains(&blob));
        for blob in blobs {
            if !self.draft_texts.contains_key(blob) {
                let preview = attachments::open_text(blob, cx);
                self.draft_texts.insert(blob.clone(), preview);
            }
        }
    }

    /// The tiles and chips of what the composer has attached, removable.
    fn chips(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        attachments::images::note_scale(window, cx);
        let list = self.on_screen(cx);
        let waiting = self.waiting(cx);
        if list.is_empty() && waiting.is_empty() {
            return None;
        }
        let by_file = self.by_file(cx);
        let chat = cx.entity().downgrade();
        let picked = self.picked(cx);
        let editing = self.mode == Mode::Active && self.answering.is_none();
        let tiles = (list.iter())
            .filter(|a| attachments::tiles::tiled(a))
            .count();
        let tiled = tiles + waiting.len() > 0;
        // Those on their way are each in the place they will have: after the
        // tiles, before the chips.
        let mut shown: Vec<_> = (list.into_iter().enumerate())
            .map(|(ix, a)| (Some(a), picked == Some(ix), None))
            .collect();
        let waiting = waiting.into_iter().map(|w| {
            let arriving = w.made.clone().filter(|_| w.arriving);
            (arriving, false, Some(w))
        });
        shown.splice(tiles..tiles, waiting);
        let chips: Vec<_> = (shown.into_iter().enumerate())
            .map(|(ix, (a, picked, waiting))| {
                let way = waiting.as_ref().map(|w| w.key);
                let Some(a) = &a else {
                    let made = waiting.as_ref().and_then(|w| w.made.as_ref());
                    let chat = chat.clone();
                    let remove = move |cx: &mut App| {
                        chat.update(cx, |this, cx| {
                            if let Some(key) = way {
                                this.remove_waiting(key, cx);
                            }
                        })
                        .ok();
                    };
                    return attachments::tiles::waiting(ix, made, remove, window, cx)
                        .into_any_element();
                };
                let arriving = way.is_some();
                // Its marks are being drawn into it, to replace it.
                let flattening =
                    (a.blob()).is_some_and(|b| self.marking.flattening.contains_key(b));
                let busy = (arriving || flattening).then(|| {
                    let percent = waiting.as_ref().and_then(|w| w.percent);
                    attachments::tiles::Busy { percent }
                });
                let remove = {
                    let (chat, attachment) = (chat.clone(), a.clone());
                    move |cx: &mut App| {
                        chat.update(cx, |this, cx| match way {
                            Some(key) => this.remove_waiting(key, cx),
                            None => this.detach(&attachment, cx),
                        })
                        .ok();
                    }
                };
                let open = {
                    let (chat, attachment) = (chat.clone(), a.clone());
                    move |window: &mut Window, cx: &mut App| {
                        chat.update(cx, |this, cx| match &attachment {
                            Attachment::Video { .. } | Attachment::File { .. } => {
                                this.open_file(&attachment, cx)
                            }
                            _ if arriving => {}
                            Attachment::Text { .. } => this.open_pasted(&attachment, window, cx),
                            _ => this.open_markup(&attachment, window, cx),
                        })
                        .ok();
                    }
                };
                let tile = match a {
                    Attachment::Text { blob, .. } => {
                        let pasted = (self.draft_texts.get(blob))
                            .map_or(attachments::Pasted::Loading, |p| p.shown(cx));
                        // In the message, a terminal's output would pass
                        // for the user's words.
                        let on_edit = (editing && !arriving && a.terminal().is_none()).then(|| {
                            let (chat, attachment) = (chat.clone(), a.clone());
                            Box::new(move |window: &mut Window, cx: &mut App| {
                                chat.update(cx, |this, cx| {
                                    this.edit_as_text(&attachment, window, cx)
                                })
                                .ok();
                            }) as attachments::OnEdit
                        });
                        attachments::tiles::text_tile(
                            ix,
                            a,
                            by_file.contains(a),
                            &pasted,
                            picked,
                            open,
                            on_edit,
                            remove,
                            window,
                            cx,
                        )
                    }
                    Attachment::File { bytes, .. } => {
                        attachments::tiles::file_tile(ix, a.label(), *bytes, picked, open, remove)
                    }
                    _ if attachments::tiles::tiled(a) => {
                        let markup = (self.answering.is_none() && a.is_image() && busy.is_none())
                            .then(|| self.marked(a));
                        attachments::tiles::tile(ix, a, picked, markup, open, remove, window, cx)
                    }
                    _ => {
                        return attachments::chip(ix, a, picked, busy, open, remove, window, cx)
                            .into_any_element();
                    }
                };
                match busy {
                    Some(busy) => attachments::tiles::busy(ix, tile, busy).into_any_element(),
                    None => tile.into_any_element(),
                }
            })
            .collect();
        let area = div()
            .id("composer-attachments")
            .flex()
            .flex_wrap()
            // The one-line chips sit on the tiles' foot.
            .items_end()
            .gap(style::r(ATTACHMENTS_GAP))
            .px(style::r(10.))
            .pt(style::r(ATTACHMENTS_TOP))
            // Two rows of tiles show, or one where the pane is short; more
            // scroll.
            .map(|area| match tiled {
                true => area.flex_shrink(1.).min_h(style::r(ATTACHMENTS_MIN)),
                false => area.flex_none(),
            })
            .max_h(style::r(ATTACHMENTS_MAX))
            .overflow_y_scroll()
            .children(chips);
        Some(chasm_ui::scroll_edges::shaded(area).into_any_element())
    }

    /// What the composer writes: the draft's text, or that of the queued
    /// prompt being edited.
    pub(super) fn draft_text(&self, cx: &App) -> String {
        self.actions
            .read(cx)
            .composing(self.session)
            .map(|d| d.text().to_owned())
            .unwrap_or_default()
    }

    /// Scrolls the transcript most of its height down (`down`) or up,
    /// unless the draft scrolls, whose editor keeps the keys. Whether it
    /// took the key. Up leaves the end, so the transcript stops following
    /// it until the reader comes back down.
    pub(super) fn page_transcript(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        if self.editor.read(cx).overflows() {
            return false;
        }
        let height = self.list.viewport_bounds().size.height;
        if height <= px(0.) {
            return false;
        }
        self.cancel_jump();
        // Following, the list's top is past its end; the scroll offset is
        // where it shows.
        let list = &self.list;
        let max = list.max_offset_for_scrollbar().y;
        let top = (-list.scroll_px_offset_for_scrollbar().y).min(max);
        let step = height * PAGE;
        let to = if down { top + step } else { top - step };
        // At the end it follows again; anywhere above, it stays put.
        if to >= max - px(1.) {
            self.jump_to_bottom(cx);
        } else {
            list.set_offset_from_scrollbar(gpui::point(px(0.), -to.max(px(0.))));
            cx.notify();
        }
        true
    }

    /// Steps back (`back`) or forward through earlier prompts, if the caret
    /// is on the edge row that way: back from the first, forward from the
    /// last while a prompt shows. Whether it took the key. A first step
    /// back asks chasmd for the prompts, and is taken once they come.
    pub(super) fn recall_step(&mut self, back: bool, cx: &mut Context<Self>) -> bool {
        // An answer isn't a prompt, and an edit is of one: ↑ and ↓ move in
        // them.
        if self.mode != Mode::Active || self.answering.is_some() || self.editing.is_some() {
            return false;
        }
        let editor = self.editor.read(cx);
        let text = editor.text().to_owned();
        let selection = editor.selected_range();
        let edge = editor.extra_selections().is_empty()
            && selection.is_empty()
            && editor.caret_on_edge_row(!back);
        if !edge || (!back && !self.recall.showing(&text)) {
            return false;
        }
        if !self.recall.listed() {
            if !back {
                return false;
            }
            // One ask at a time; the step waits on it.
            if self.recall.asked.is_some() {
                return true;
            }
            let sessions = match self.hub.read(cx).view(&self.index.lease) {
                Some((chasm_client::View::Index(rows), _)) => {
                    super::facts::recall_sessions(rows, self.session)
                }
                _ => vec![self.session],
            };
            let what = FetchReq::PromptHistory {
                sessions,
                limit: recall::LIMIT,
            };
            let me = cx.weak_entity();
            let req = self
                .hub
                .update(cx, |hub, _| hub.fetch_to(what, me, Self::recall_listed));
            self.recall.asked = Some((req, text, selection));
            return true;
        }
        match self.step_recall(back, &text, cx) {
            Some(shown) => {
                self.show_recalled(&shown, back, cx);
                true
            }
            // The oldest prompt stays, with the caret where it is.
            None => back && self.recall.walking(),
        }
    }

    /// Takes the prompts chasmd listed for a walk, and the step back asked
    /// for while the text and caret are still where it was asked. A failed
    /// or empty list isn't kept, so the next ↑ asks again.
    pub(super) fn recall_listed(&mut self, fetched: &crate::sync::Fetched, cx: &mut Context<Self>) {
        let Some((req, asked_on, selection)) = &self.recall.asked else {
            return;
        };
        if self.answering.is_some() || self.editing.is_some() {
            return;
        }
        if fetched.req != *req {
            return;
        }
        let (asked_on, selection) = (asked_on.clone(), selection.clone());
        self.recall.asked = None;
        let prompts = match &fetched.body {
            Ok(FetchBody::PromptHistory { prompts }) if !prompts.is_empty() => prompts.clone(),
            _ => return,
        };
        self.recall.listed_as(prompts);
        let editor = self.editor.read(cx);
        let unmoved = editor.text() == asked_on
            && editor.selected_range() == selection
            // A menu with choices takes ↑; an empty one lets it through.
            && (!self.completing.showing() || self.completing.entries.is_empty());
        if unmoved && let Some(shown) = self.step_recall(true, &asked_on, cx) {
            self.show_recalled(&shown, true, cx);
        }
    }

    /// A step of the walk, noting as it starts what the draft it starts
    /// from answers: a prompt sent from the walk answers no more.
    fn step_recall(&mut self, back: bool, text: &str, cx: &App) -> Option<String> {
        let answers = (!self.recall.walking()).then(|| self.follow_up_answers(cx).cloned());
        let shown = self.recall.step(back, text);
        if let Some(answers) = answers {
            self.recalled_for = answers;
        }
        shown
    }

    /// Shows a recalled prompt with the caret where the walk goes on from:
    /// its start going back, its end going forward.
    /// Undo goes back a step of the walk.
    fn show_recalled(&mut self, text: &str, back: bool, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.replace_all(text, cx);
            let at = if back { 0 } else { text.len() };
            editor.select_range(at..at, cx);
        });
        self.close_menu(cx);
    }

    /// Shows the draft's text if it changed other than by typing: chasmd's
    /// draft, a send clearing it, or a rejected send restoring it.
    pub(super) fn sync_editor(&mut self, cx: &mut Context<Self>) {
        self.sync_editing(cx);
        // The follow-up shows again once the form closes.
        if self.answering.is_some() {
            return;
        }
        let text = self.draft_text(cx);
        // A recalled prompt stays over the draft it was recalled over.
        if self.recall.draft() == Some(text.as_str()) {
            return;
        }
        self.editor.update(cx, |editor, cx| {
            if editor.text() != text {
                editor.set_text(&text, cx);
                let end = text.len();
                editor.select_range(end..end, cx);
            }
        });
    }

    /// Points the composer at what it edits now: the own answer to the
    /// form question [`Self::answer_target`] names, or the follow-up
    /// draft. The follow-up's text, attachments and caret wait in
    /// [`Actions`] while it answers, and come back with a flash once the
    /// form closes. A prompt recalled over the follow-up gives way to it.
    pub(super) fn sync_answering(&mut self, cx: &mut Context<Self>) {
        let target = self.answer_target(cx);
        // The question the composer answers stays open as its answer is
        // typed, though the answer counts as one.
        if let Some((request, qi)) = &target {
            let form = self.forms.entry(request.clone()).or_default();
            form.open.get_or_insert(*qi);
        }
        if target == self.answering {
            // A pick clears the own answer the editor shows.
            if let Some((request, qi)) = &target {
                let own = (self.forms.get(request))
                    .and_then(|f| f.own.get(*qi))
                    .map_or("", |o| o.text.as_str())
                    .to_owned();
                if self.editor.read(cx).text() != own {
                    self.editor.update(cx, |e, cx| e.set_text(&own, cx));
                }
            }
            return;
        }
        if self.answering.is_none() {
            let caret = self.editor.read(cx).selected_range();
            // A recalled prompt was never the draft: the draft comes back
            // with its caret at the end.
            self.follow_up_caret = self.recall.abandon().is_none().then_some(caret);
        }
        self.answering = target;
        self.picked_chip = None;
        self.close_menu(cx);
        self.stash_open = false;
        let (text, caret) = match &self.answering {
            Some((request, qi)) => (
                (self.forms.get(request))
                    .and_then(|f| f.own.get(*qi))
                    .map(|o| o.text.clone())
                    .unwrap_or_default(),
                None,
            ),
            None => {
                let back = self.actions.read(cx).composing(self.session);
                if back.is_some_and(|d| !d.is_blank()) {
                    self.restored += 1;
                }
                (self.draft_text(cx), self.follow_up_caret.take())
            }
        };
        self.editor.update(cx, |editor, cx| {
            editor.set_text(&text, cx);
            let end = text.len();
            let caret = caret
                .filter(|c| text.is_char_boundary(c.start) && text.is_char_boundary(c.end))
                .unwrap_or(end..end);
            editor.select_range(caret, cx);
        });
        cx.notify();
    }

    fn submit_from_keyboard(&mut self, mode: SendMode, cx: &mut Context<Self>) {
        // Enter can reach a binding while the IME still owns the candidate.
        if self.editor.read(cx).is_composing() {
            return;
        }
        self.send(mode, cx);
    }

    pub(super) fn send(&mut self, mode: SendMode, cx: &mut Context<Self>) {
        if self.mode != Mode::Active
            || self.composer_importing(cx)
            || self.remote_launch_in_flight(cx)
            || self.remote_launch_settled(cx)
        {
            return;
        }
        if self.waits_to_send(mode, cx) {
            return;
        }
        self.release_held();
        if self.answering.is_some() {
            self.answer_own(cx);
            return;
        }
        if self.on_send(cx) == Some(OnSend::SaveEdit) {
            self.save_queued_edit(cx);
            return;
        }
        // Signing in is what lets an agent that can't start run.
        if self.send_login(cx) {
            return;
        }
        let turn = Turn::of(self.live_snapshot(cx).as_deref());
        if self.checkout_missing || turn.unsupported || self.harness_cant_start(cx) {
            return;
        }
        self.adopt_recalled(cx);
        self.leave_out_empty_item(cx);
        if self.manual_compact(self.editor.read(cx).text()) {
            if self.compact_hint(cx).is_none() {
                let session = self.session;
                if self.actions.update(cx, |a, cx| a.compact(session, cx)) {
                    self.follow_sent(cx);
                }
            }
            return;
        }
        if self.should_submit_destination(cx) {
            self.submit_destination(cx);
            return;
        }
        if self.starts_worktree() && self.start_worktree(cx) {
            return;
        }
        // A side chat's question or a goal is neither queued nor steered,
        // and answers no form.
        if self.start_side_chat(cx) || self.send_goal(cx) {
            return;
        }
        if self.follow_up_to_request(cx) {
            self.marking.memory.clear();
            self.follow_sent(cx);
            return;
        }
        let mode = turn.send_mode(mode);
        let session = self.session;
        if self.actions.update(cx, |a, cx| a.send(session, mode, cx)) {
            // Sent images are drawn as they went; their marks are done.
            self.marking.memory.clear();
            self.follow_sent(cx);
        }
    }

    /// Takes an empty list item that came by itself off the end of what is
    /// about to be sent. The editor follows as it syncs.
    pub(super) fn leave_out_empty_item(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let text = editor.text_to_send();
        if text.len() == editor.text().len() {
            return;
        }
        let text = text.to_owned();
        if let Some((request, qi)) = self.answering.clone() {
            self.own_edited(&request, qi, &text, cx);
        } else {
            let session = self.session;
            self.actions
                .update(cx, |a, cx| a.composed(session, &text, cx));
        }
    }

    /// Whether what is sent now waits, as something of the chat still loads:
    /// chasmd takes no action until it has. What goes to another machine
    /// doesn't need it.
    fn waits_to_send(&mut self, mode: SendMode, cx: &mut Context<Self>) -> bool {
        self.waiting_send = None;
        let state = self.hub.read(cx).state();
        if !state.connected() || state.can_act() || self.should_submit_destination(cx) {
            return false;
        }
        let text = self.editor.read(cx).text().to_owned();
        self.waiting_send = Some((mode, text));
        true
    }

    /// Sends what waited for the chat to load, unless the composer shows
    /// something else by now.
    pub(super) fn send_waiting(&mut self, cx: &mut Context<Self>) {
        if self.waiting_send.is_none() {
            return;
        }
        let state = self.hub.read(cx).state();
        let (connected, ready) = (state.connected(), state.can_act());
        if connected && !ready {
            return;
        }
        if let Some((mode, text)) = self.waiting_send.take()
            && ready
            && self.editor.read(cx).text() == text
        {
            self.send(mode, cx);
        }
    }

    /// Whether the chat can take what was typed for it before it was
    /// there: chasmd's draft of it is known.
    pub fn takes_typed(&self, cx: &App) -> bool {
        self.facts.is_some() && self.live_ref(cx).is_some()
    }

    /// Shows the draft [`Actions`] has, the caret at `caret` if it is
    /// there.
    pub fn show_draft(&mut self, caret: Option<usize>, cx: &mut Context<Self>) {
        self.sync_editor(cx);
        if let Some(at) = caret {
            self.editor.update(cx, |editor, cx| {
                if editor.text().is_char_boundary(at) {
                    editor.select_range(at..at, cx);
                }
            });
        }
    }

    /// Sends the draft as the composer's Enter does; whether it went.
    pub fn send_draft(&mut self, mode: SendMode, cx: &mut Context<Self>) -> bool {
        self.show_draft(None, cx);
        self.send(mode, cx);
        self.composer_locked(cx)
            || self
                .actions
                .read(cx)
                .draft(self.session)
                .is_none_or(|d| d.is_blank())
    }

    /// Takes the transcript to its end, however far up it was read, and
    /// follows it from there, so what the user just sent is in view.
    /// Following, the list lands on the sent row once it is laid out, not
    /// on the end as it was before the row went in.
    pub fn follow_sent(&mut self, cx: &mut Context<Self>) {
        if self.model.has_held_open() {
            self.dirty = true;
        }
        self.dismiss_new();
        self.cancel_jump();
        self.list.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    /// Makes a recalled prompt showing the draft, for sending or stashing
    /// it; the draft it was recalled over goes.
    pub(super) fn adopt_recalled(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).text().to_owned();
        if !self.recall.showing(&text) {
            return;
        }
        self.recall.end();
        let session = self.session;
        let answers = self.recalled_for.take();
        self.actions.update(cx, |a, cx| {
            a.begin_draft(session, answers);
            a.edited(session, &text, cx);
        });
    }

    /// Whether the composer has nothing to send: no draft or edit, and no
    /// recalled prompt showing over it.
    pub(super) fn blank_follow_up(&self, cx: &App) -> bool {
        !self.recall.walking()
            && (self.actions.read(cx).composing(self.session)).is_none_or(|d| d.is_blank())
    }

    /// Stops the running turn, or before it starts, the turn the first
    /// prompt on its way is to start.
    pub(super) fn interrupt(&mut self, cx: &mut Context<Self>) {
        if self.mode != Mode::Active {
            return;
        }
        let session = self.session;
        if let Some(turn) = Turn::of(self.live_snapshot(cx).as_deref()).running {
            self.actions.update(cx, |a, cx| {
                a.act(
                    Busy::Interrupt(session),
                    Action::Interrupt { session, turn },
                    cx,
                )
            });
        } else if let Some(prompt) = self.starting_prompt() {
            self.actions
                .update(cx, |a, cx| a.stop_prompt(session, prompt, cx));
        }
    }

    /// The prompt on its way to start a turn while none runs: the turn
    /// shows as running from its send.
    fn starting_prompt(&self) -> Option<chasm_model::ActionId> {
        self.sent.first().map(|p| p.id)
    }

    /// Whether Stop has a turn to stop: one running, or one a prompt on
    /// its way is to start.
    fn stoppable(&self, turn: &Turn) -> bool {
        turn.running.is_some() || self.starting_prompt().is_some()
    }

    // A prompt already in the transcript can precede its turn ID.
    // Show the follow-up composer, but only the turn enables actions.
    fn show_follow_up(&self, turn: &Turn) -> bool {
        turn.running.is_some() || !self.sent.is_empty()
    }

    fn placeholder(&self, follow_up: bool, cx: &App) -> SharedString {
        if let Some(on_send) = self.on_send(cx) {
            on_send.placeholder(self.beside_workers()).into()
        } else if follow_up {
            match self.beside_workers() {
                Some(agent) => format!("Write a follow-up to {agent}").into(),
                None => "Write a follow-up".into(),
            }
        } else {
            self.idle_placeholder(cx).into()
        }
    }

    /// Gives the editor the placeholder for what the composer writes now,
    /// `answering` a form's question or not. Returns it while it shows.
    fn show_placeholder(
        &self,
        answering: bool,
        follow_up: bool,
        cx: &mut Context<Self>,
    ) -> Option<SharedString> {
        let draft = self.actions.read(cx).composing(self.session);
        let bare = if answering {
            self.editor.read(cx).text().is_empty() && !self.has_shown_attachments(cx)
        } else {
            self.blank_follow_up(cx) && draft.is_none_or(|d| d.text().is_empty())
        };
        // An agent that moves has a chat already, and takes a follow-up.
        let opening = self.setup_row().filter(|row| row.moves.is_none());
        let placeholder = if !bare {
            SharedString::default()
        } else if answering {
            match self.beside_workers() {
                Some(agent) => format!("Type your own answer to {agent}").into(),
                None => "Type your own answer".into(),
            }
        } else if self.editing.is_some() {
            self.placeholder(follow_up, cx)
        } else if let Some(row) = opening {
            let waiting = match self.live_ref(cx) {
                Some(l) => !l.queued.is_empty(),
                None => self.opening(cx).is_some(),
            };
            // While it runs, the button says when the prompt goes.
            SharedString::from(if waiting {
                "Add more while you wait"
            } else if row.stopped() {
                "Write the first prompt"
            } else {
                "Write the first prompt while the branch opens"
            })
        } else if self.needs_agent(cx) {
            "Write the first prompt while you set up".into()
        } else {
            self.placeholder(follow_up, cx)
        };
        self.editor
            .update(cx, |e, _| e.sync_placeholder(placeholder.clone()));
        bare.then_some(placeholder)
    }

    pub(super) fn composer(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let chips = self.chips(window, cx);
        let turn = Turn::of(self.live_ref(cx));
        let follow_up = self.show_follow_up(&turn);
        let sync = self.hub.read(cx).state();
        let can_act = sync.can_act();
        let just_dropped = self.hub.read(cx).just_dropped();
        let actions = self.actions.read(cx);
        let draft = actions.composing(self.session);
        let empty = self.blank_follow_up(cx);
        let editing = self.editing.is_some();
        // Held until what is being attached is, which it only says once
        // that is taking long enough to see.
        let sending = draft.is_some_and(|d| d.sending())
            || !actions.composing_waiting(self.session).is_empty();
        let conflict = draft.is_some_and(|d| d.conflict().is_some());
        let stopping = actions.is_busy(&Busy::Interrupt(self.session))
            || (self.starting_prompt()).is_some_and(|p| actions.prompt_stopped(self.session, p));
        // Handing over, it looks as it did: the keys are the next chat's.
        let focused = self.editor.read(cx).focus_handle(cx).is_focused(window)
            || (self.handing_over() && window.is_window_active());
        let harness = self.harness();
        // A harness that cancels at once has no stopping phase to show.
        let lingers = harness.caps().interrupt_turn_scoped;
        // The form question the composer answers, and how many it has.
        let answering = self.answering.as_ref().and_then(|(request, qi)| {
            let (question, n) = self.open_question(request, *qi, cx)?;
            Some((request.clone(), *qi, question, n))
        });

        let keymap::PromptKeys {
            mode,
            primary,
            alternate,
        } = keymap::prompt_keys(cx);
        // A command Chasm carries out is neither queued nor steered. In a
        // queued prompt it is text for the agent.
        let text = draft.filter(|_| !editing).map_or("", |d| d.text());
        let own = self.own_send_label(text);
        let idle_goal = !self.run_alive(cx) && super::goal::needs_run(text, harness);
        let compact_hint = self
            .manual_compact(text)
            .then(|| self.compact_hint(cx))
            .flatten();
        // What a send does to the request the agent waits on.
        let on_send = (self.on_send(cx)).filter(|_| own.is_none() && !self.login_typed(text, cx));
        let foot_action = if let Some((request, qi, ..)) = &answering {
            let enabled = self.can_pick(request, cx).is_some() && self.answered(request, *qi);
            send_button(
                "answer",
                "Answer",
                primary,
                Some(style::ask()),
                Press::when(enabled),
            )
            .when(enabled, |b| {
                b.on_click(cx.listener(move |this, _, _, cx| this.send(mode, cx)))
            })
            .into_any_element()
        } else if self.launching() {
            // The draft went with the create; it is in hand until that
            // hands over to the agent's chat or comes back.
            send_button("send", "Starting…", None, None, Press::Dimmed)
                .debug_selector(|| "Starting…".to_owned())
                .into_any_element()
        } else if follow_up && empty && !editing {
            let enabled = self.stoppable(&turn) && can_act && !stopping;
            if stopping && lingers {
                send_button("stop", "Stopping…", None, None, Press::Dimmed).into_any_element()
            } else {
                // Esc goes to the question's keys while one is asked.
                let key = (!self.asking(cx))
                    .then(|| keymap::composer_shortcut("stop", cx))
                    .flatten();
                let selector = if enabled {
                    "stop-live"
                } else {
                    "stop-disabled"
                };
                let press = match just_dropped && !stopping {
                    true => Press::Idle,
                    false => Press::when(enabled),
                };
                stop_button(key.clone(), self.stoppable(&turn), press)
                    .debug_selector(move || selector.to_owned())
                    .when(enabled, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| this.interrupt(cx)))
                    })
                    .when(enabled && !lingers, |b| {
                        let tip = SharedString::from(format!(
                            "Stop the turn. {} cancels the running command.",
                            harness.as_str()
                        ));
                        b.tooltip_beside(move |_, cx| {
                            crate::tooltip::keyed(tip.clone(), key.clone(), cx)
                        })
                    })
                    .into_any_element()
            }
        } else {
            let login = self.login_typed(text, cx);
            // Saving a queued prompt needs neither the agent nor its turn.
            let blocked = !sync.connected()
                || (self.harness_cant_start(cx) && !login && !editing)
                || sending
                || conflict
                || (turn.unsupported && !editing)
                || idle_goal
                || compact_hint.is_some();
            let opens = empty && !editing && self.starts_without_prompt(cx);
            let enabled = can_act && (!empty || opens) && !blocked;
            let label = (login.then_some("Sign in"))
                .or(opens.then_some("Open"))
                .or(own)
                .or(on_send.as_ref().map(OnSend::label))
                .unwrap_or(match (turn.running, mode) {
                    (None, _) if self.setup_row().is_some() => "Send when ready",
                    (None, _) if follow_up => "Queue",
                    (None, _) => "Send",
                    (Some(_), SendMode::Steer) => "Steer",
                    (Some(_), SendMode::Queue) => "Queue",
                });
            // An empty composer's button is plain rather than dimmed.
            let press = if enabled {
                Press::Live
            } else if empty && !blocked {
                Press::Idle
            } else {
                Press::Dimmed
            };
            // The stop key still stops the turn with a draft.
            let stop = (self.stoppable(&turn) && !self.asking(cx) && !editing)
                .then(|| keymap::composer_shortcut("stop", cx))
                .flatten();
            let fill = match on_send.as_ref().and_then(OnSend::does) {
                Some(Does::Answer { .. }) => style::ask(),
                Some(Does::Deny { .. }) => style::wait(),
                None => style::accent(),
            };
            let tip = self.send_tip(on_send.as_ref(), stop);
            send_button("send", label, primary, enabled.then_some(fill), press)
                .debug_selector(move || label.to_owned())
                .relative()
                .children(
                    enabled
                        .then(|| crate::control::maybe_target(|| "composer-send"))
                        .flatten(),
                )
                .when(enabled, |b| {
                    b.on_click(cx.listener(move |this, _, _, cx| this.send(mode, cx)))
                })
                .when_some(tip, |b, tip| {
                    b.tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
                })
                .into_any_element()
        };
        let foot_action = if answering.is_some() || self.launching() || own.is_some() {
            foot_action
        } else {
            let stops = follow_up && empty && !editing;
            let swap = self.action_swap(stops, cx);
            action_slot(foot_action, stops, swap, cx)
                .debug_selector(|| "composer-action".to_owned())
                .into_any_element()
        };
        let hint: Option<AnyElement> = if turn.unsupported && !editing {
            Some(hint_text(
                "Deny the request or interrupt to go on",
                style::wait(),
            ))
        } else if sync.superseded() {
            Some(hint_text("Restart Chasm to send", style::accent()))
        } else if self.hub.read(cx).shows_offline() {
            let hub = self.hub.read(cx);
            let server = crate::hosts::HostRegistry::try_global(cx);
            let says = match server.filter(|_| !hub.host().is_local()) {
                Some(hosts) => {
                    let name = hosts.read(cx).host_display_name(hub.host());
                    format!("{name} isn’t connected: the draft is saved once it is back")
                }
                None => "Offline: the draft is saved once Chasm reconnects".to_owned(),
            };
            Some(hint_text(says, style::wait()))
        } else if answering.is_some() {
            None
        } else if editing {
            (empty && !sending)
                .then(|| hint_text("A queued prompt can't be saved empty", style::wait()))
        } else if let Some(hint) = compact_hint {
            Some(hint_text(hint, style::wait()))
        } else if idle_goal {
            Some(hint_text(super::goal::idle_hint(harness), style::wait()))
        } else if turn.running.is_some()
            && !empty
            && own.is_none()
            // Both keys do the same to a request.
            && on_send.is_none()
            && let Some(key) = &alternate
        {
            Some(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(style::space::S5)
                    .child(kbd(key.clone(), Cap::Outline))
                    .child(match mode {
                        SendMode::Steer => "queue",
                        SendMode::Queue => "steer",
                    })
                    .into_any_element(),
            )
        } else {
            None
        };
        let placeholder_label = self.show_placeholder(answering.is_some(), follow_up, cx);
        let squeeze = self.foot_squeeze(window, cx);
        // A create on its way took the agent's settings as they were.
        let settable = can_act && !self.launching();
        // In a short pane it gives way, and scrolls, before what is around it.
        let text = div()
            .min_h_0()
            .debug_selector(move || match placeholder_label {
                Some(label) => label.to_string(),
                None => "composer-text".to_owned(),
            })
            .child(self.editor.clone());
        // A follow-up put back as a form closes flashes as it returns.
        let text = match self.restored {
            0 => text.into_any_element(),
            n => text
                .with_animation(
                    gpui::ElementId::NamedInteger("restored".into(), n as u64),
                    gpui::Animation::new(style::motion::RESTORED)
                        .with_easing(gpui::ease_out_quint()),
                    |el, t| el.bg(style::alpha(style::run(), 0.16 * (1. - t))),
                )
                .into_any_element(),
        };
        let editor_box = composer_box(
            div()
                .min_h_0()
                .flex()
                .flex_col()
                .children(
                    answering
                        .as_ref()
                        .map(|(_, qi, q, n)| answer_band(*qi, q, *n)),
                )
                .children(
                    (editing && answering.is_none()).then(|| self.edit_band(can_act, false, cx)),
                )
                .children(self.launch_rows(can_act, cx))
                .children(chips)
                .child(text)
                .into_any_element(),
            foot(
                self.live_ref(cx),
                harness,
                false,
                self.model_pill(settable, false, cx),
                Some(self.attach_button(cx)),
                self.mcp_indicator(window, cx),
                [
                    self.mode_pill(settable, squeeze, cx),
                    self.effort_pill(settable, squeeze, cx),
                    self.speed_pill(settable, squeeze, cx),
                ],
                hint,
                foot_action,
                self.foot_room.track(cx.entity_id()),
            ),
        )
        .when(answering.is_some(), |b| {
            b.border_color(style::mix(style::ask(), 0.55, style::edge()))
                .bg(style::mix(style::ask(), 0.03, style::panel()))
        })
        .when(editing && answering.is_none(), |b| {
            b.border_color(style::mix(style::accent(), 0.55, style::edge()))
        })
        .when(focused, |b| {
            let (edge, ring) = match answering {
                Some(_) => (style::ask(), style::alpha(style::ask(), 0.22)),
                None => (style::accent(), style::ring()),
            };
            b.border_color(edge).child(chasm_ui::focus_ring(
                style::radius::R10,
                px(1.),
                px(3.),
                ring.into(),
            ))
        })
        .relative()
        .children(self.completion_menu(focused, window, cx))
        // The chat around it takes the drop (`ChatView::render`).
        .when(
            self.takes_drops() && (self.drop_over || self.drop_over_host) && cx.has_active_drag(),
            |b| b.border_color(style::accent()),
        );

        let mut context = match self.completing.showing() {
            _ if self.picked(cx).is_some() => CHIP_CONTEXT,
            _ if self.completing.opening() => MENU_CONTEXT,
            true if self.completing.entries.is_empty() => EMPTY_MENU_CONTEXT,
            true => MENU_CONTEXT,
            false => CONTEXT,
        }
        .to_owned();
        if self.can_open_location_menu(cx) {
            context.push(' ');
            context.push_str(super::launch::LOCATION_CONTEXT);
        }
        if self.can_open_base_menu() {
            context.push(' ');
            context.push_str(super::launch::BASE_CONTEXT);
        }
        div()
            .when(self.mode == Mode::Active, |d| {
                d.key_context(context.as_str())
            })
            .on_action(cx.listener(|this, _: &MenuUp, _, cx| this.move_in_menu(false, cx)))
            .on_action(cx.listener(|this, _: &MenuDown, _, cx| this.move_in_menu(true, cx)))
            .on_action(cx.listener(|this, _: &MenuPageUp, _, cx| this.page_in_menu(false, cx)))
            .on_action(cx.listener(|this, _: &MenuPageDown, _, cx| this.page_in_menu(true, cx)))
            .on_action(cx.listener(|this, _: &MenuChoose, window, cx| {
                // On to the composer's Enter, which sends.
                this.finish_search(cx);
                let chosen = (this.completing.chosen())
                    .filter(|_| !this.completing.entries.is_empty() && !this.typed_in_full(cx));
                let Some(ix) = chosen else {
                    cx.propagate();
                    return;
                };
                this.choose(ix, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &MenuOpen, window, cx| {
                this.finish_search(cx);
                let ix = this.completing.selected;
                this.choose(ix, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &MenuClose, _, cx| {
                if this.close_stash(cx) {
                    return;
                }
                if let Some(t) = &this.completing.trigger {
                    this.completing.dismissed = Some((t.kind, t.range.start));
                }
                this.close_menu(cx);
            }))
            .on_action(cx.listener(|this, _: &PickChip, _, cx| {
                if !this.pick_chip(cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &RemovePickedChip, window, cx| {
                this.remove_picked(window, cx);
            }))
            .on_action(cx.listener(|this, _: &MarkUpPickedChip, window, cx| {
                let picked = this.picked(cx).filter(|_| this.answering.is_none());
                match picked.and_then(|ix| this.on_screen(cx).get(ix).cloned()) {
                    Some(a) if a.is_image() => this.open_markup(&a, window, cx),
                    _ => cx.propagate(),
                }
            }))
            .on_action(cx.listener(|this, _: &PickPreviousChip, _, cx| {
                this.step_pick(true, cx);
            }))
            .on_action(cx.listener(|this, _: &PickNextChip, _, cx| {
                this.step_pick(false, cx);
            }))
            .on_action(cx.listener(|this, _: &UnpickChip, _, cx| {
                this.picked_chip = None;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Send, _, cx| {
                this.submit_from_keyboard(SendMode::Queue, cx);
            }))
            .on_action(cx.listener(|this, _: &Steer, _, cx| {
                this.submit_from_keyboard(SendMode::Steer, cx);
            }))
            .on_action(cx.listener(|this, _: &StashDraft, _, cx| {
                if this.answering.is_none() {
                    this.stash(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &EditQueued, window, cx| {
                // The key can be part of a composition.
                if !this.editor.read(cx).is_composing() {
                    this.edit_latest_queued(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CycleAgent, _, cx| {
                if !this.cycle_harness(cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &CycleMode, _, cx| {
                if !this.cycle_mode(cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &IncreaseEffort, window, cx| {
                this.step_effort(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DecreaseEffort, window, cx| {
                this.step_effort(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RecallBack, _, cx| {
                if !this.recall_step(true, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &RecallForward, _, cx| {
                if !this.recall_step(false, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &TranscriptPageUp, _, cx| {
                if !this.page_transcript(false, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &TranscriptPageDown, _, cx| {
                if !this.page_transcript(true, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(Self::focus_question))
            .on_action(cx.listener(|this, _: &Stop, window, cx| {
                if this.close_stash(cx) {
                    return;
                }
                // An edit ends before anything else stops.
                if this.editing.is_some() && this.answering.is_none() {
                    if !this.editor.update(cx, |e, cx| e.dismiss(window, cx)) {
                        this.cancel_queued_edit(cx);
                    }
                    return;
                }
                // Out of the composer, so the keys pick.
                if this.asking(cx) {
                    let transcript = this.selection.focus_handle(cx);
                    window.focus(&transcript, cx);
                    return;
                }
                // The editor's own Escape first, then the turn's; the draft
                // stays as it is.
                if this.editor.update(cx, |e, cx| e.dismiss(window, cx)) {
                    return;
                }
                if this.stoppable(&Turn::of(this.live_ref(cx))) {
                    this.interrupt(cx);
                } else {
                    cx.propagate();
                }
            }))
            // In a short pane it gives up room to its content, and its
            // attachments give way, down to a row.
            .flex_shrink(1.)
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(style::space::S8)
            .px(style::column::GUTTER)
            .pb(style::space::S16)
            .children(self.draft_bar(cx))
            .child(
                div()
                    .w_full()
                    .min_h_0()
                    .max_w(style::column::MAX_WIDTH)
                    .flex()
                    .flex_col()
                    .children(self.set_aside_tab(cx).or_else(|| self.stash_tab(cx)))
                    .child(editor_box.min_h_0()),
            )
            .into_any_element()
    }

    /// A read-only chat's composer, dimmed and inert (`.apv-comp`): what
    /// the active one writes, drawn by the same editor so that it looks the
    /// same and keeps its height, and what the session waits on. A click
    /// anywhere in the pane makes the chat the active one.
    pub(super) fn composer_preview(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chips = self.chips(window, cx);
        let answering = (self.answering.as_ref()).and_then(|(request, qi)| {
            let (question, n) = self.open_question(request, *qi, cx)?;
            Some(answer_band(*qi, &question, n))
        });
        let turn = Turn::of(self.live_ref(cx));
        let follow_up = self.show_follow_up(&turn);
        self.show_placeholder(answering.is_some(), follow_up, cx);
        let squeeze = self.foot_squeeze(window, cx);
        let live = self.live_ref(cx);
        let waiting = live.map_or(0, |l| l.state.open_requests.len());
        let status = (waiting > 0).then(|| {
            hint_text(
                if waiting == 1 {
                    "Waiting for you".to_owned()
                } else {
                    format!("{waiting} requests waiting")
                },
                style::wait(),
            )
        });
        let editing = self.editing.is_some();
        let follow_up_action = follow_up && !editing && self.blank_follow_up(cx);
        let action = if follow_up_action {
            let key = keymap::composer_shortcut("stop", cx);
            stop_button(key, self.stoppable(&turn), Press::Idle)
        } else {
            let keys = keymap::prompt_keys(cx);
            let label = match (turn.running, keys.mode) {
                _ if editing => "Save",
                (Some(_), SendMode::Steer) => "Steer",
                _ if follow_up => "Queue",
                _ => "Send",
            };
            send_button("send", label, keys.primary, None, Press::Idle)
        };
        div()
            .id("composer-preview")
            .flex_shrink(1.)
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .px(style::column::GUTTER)
            .pb(style::space::S16)
            .gap(style::space::S8)
            .opacity(0.55)
            .cursor_pointer()
            .child(
                composer_box(
                    div()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        // A press only selects the pane.
                        .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                            this.allow_mark_seen();
                            cx.stop_propagation();
                        }))
                        .when(editing && answering.is_none(), |b| {
                            b.child(self.edit_band(false, true, cx))
                        })
                        .children(answering)
                        .children(self.launch_rows(false, cx))
                        .children(chips)
                        .child(div().min_h_0().child(self.editor.clone()))
                        .into_any_element(),
                    foot(
                        live,
                        self.harness(),
                        true,
                        self.model_pill(false, true, cx),
                        Some(attach_mark(false).into_any_element()),
                        None,
                        [
                            self.mode_pill(false, squeeze, cx),
                            self.effort_pill(false, squeeze, cx),
                            self.speed_pill(false, squeeze, cx),
                        ],
                        status,
                        action_slot(action.into_any_element(), follow_up_action, None, cx)
                            .into_any_element(),
                        self.foot_room.track(cx.entity_id()),
                    ),
                )
                .min_h_0(),
            )
            .into_any_element()
    }

    fn manual_compact(&self, draft: &str) -> bool {
        self.harness() == Harness::Codex
            && self.harness().context_command(draft) == Some(chasm_model::ContextCommand::Compact)
    }

    fn compact_hint(&self, cx: &App) -> Option<&'static str> {
        if !self.draft_attachments(cx).is_empty() {
            return Some("Remove attachments to compact");
        }
        // Codex not running is started or resumed to compact.
        self.in_turn(cx)
            .then_some("Wait for Codex to finish before compacting")
    }

    /// What Send says of `draft` if it is a command Chasm carries out.
    pub(super) fn own_send_label(&self, draft: &str) -> Option<&'static str> {
        if self.manual_compact(draft) {
            return Some("Compact");
        }
        let harness = self.harness();
        (harness.caps().goals)
            .then(|| super::goal::send_label(draft))
            .flatten()
            .or_else(|| super::side_chat::send_label(draft, harness, self.is_side_chat()))
    }

    /// Whether the session's agent runs now.
    pub(super) fn run_alive(&self, cx: &App) -> bool {
        self.live_ref(cx)
            .is_some_and(|l| matches!(l.state.run, chasm_model::RunState::Running { .. }))
    }

    /// The session's harness; Claude's until the `Index` says.
    pub(super) fn harness(&self) -> Harness {
        self.facts.as_ref().map_or(Harness::Claude, |f| f.harness)
    }

    /// Whether the agent is in a turn.
    pub(super) fn in_turn(&self, cx: &App) -> bool {
        self.live_ref(cx)
            .is_some_and(|l| matches!(l.state.turn, chasm_model::TurnState::Running { .. }))
    }

    /// Before Live lists models, the Index can already name the starting
    /// model and show its effort scale. The picker always uses Live's full
    /// list.
    pub(super) fn display_models<'a>(&'a self, cx: &'a App) -> &'a [chasm_model::ModelOption] {
        match (self.live_ref(cx).filter(|_| !self.harness_pending()))
            .map(LiveSnapshot::models)
            .filter(|m| !m.is_empty())
        {
            Some(models) => models,
            None => self
                .facts
                .as_ref()
                .and_then(|f| f.defaults.listed_model.as_deref())
                .map_or(&[], std::slice::from_ref),
        }
    }

    /// Whether the model the pill shows is one the agent lists but hasn't
    /// yet, so its name is still to come: shown as a blank, never as the
    /// ID it would replace.
    pub(super) fn model_listing(&self, cx: &App) -> bool {
        let Some(facts) = self.facts.as_ref().filter(|f| f.caps().reported_models) else {
            return false;
        };
        let live = self.live_ref(cx).filter(|_| !self.harness_pending());
        // A list being read again may lack a model the new one names.
        let listing = live.is_none_or(|l| {
            l.state.models.is_empty() && l.catalog.as_ref().is_some_and(|c| c.pending)
        });
        let reported = self.live_ref(cx).and_then(|l| l.state.model.as_deref());
        let id = (facts.model.as_deref()).or(reported).or(facts
            .defaults
            .model
            .as_ref()
            .map(chasm_protocol::Preset::value));
        listing
            && id.is_some_and(|id| {
                chasm_model::ModelOption::find(self.display_models(cx), id).is_none()
            })
    }

    /// What the model pill shows, and whether it opens a menu; nothing
    /// while there is no model to show nor a choice to make.
    pub(super) fn model_view(&self, cx: &App) -> Option<(model::ModelView, bool)> {
        let harness = self.harness();
        let choosable = self.facts.is_some();
        let state = self.live_ref(cx).map(|l| &l.state);
        let reported = state.and_then(|s| s.model.clone());
        let chosen = self.facts.as_ref().and_then(|f| f.model.clone());
        let listed = self.display_models(cx);
        let default = self.facts.as_ref().and_then(|f| f.defaults.model.as_ref());
        let mut view =
            model::ModelView::of(listed, reported.as_deref(), chosen.as_deref(), default);
        let listing = self.model_listing(cx);
        if listing {
            view.now = None;
            view.next = None;
        }
        // An agent that lists its own models has no choice until it does.
        let choosable = choosable && (!harness.caps().reported_models || !listed.is_empty());
        // Before its first run it says what it starts with, known or not.
        let blank = self.facts.as_ref().is_some_and(|f| f.blank) || self.opening(cx).is_some();
        (view.now.is_some() || listing || choosable || blank).then_some((view, choosable))
    }

    fn model_choices(
        &self,
        checked: Option<&str>,
        hide_older: bool,
        cx: &App,
    ) -> Vec<MenuItem<String>> {
        let harness = self.harness();
        let checked = if hide_older {
            self.next_model(cx).map(|m| m.id.as_str())
        } else {
            checked
        };
        // Not another harness's, while a change of harness is on its way.
        let listed = (self.live_ref(cx))
            .filter(|_| !self.harness_pending())
            .map_or(&[][..], |l| l.models());
        model::items(harness, listed, hide_older, checked, |id| id)
    }

    /// The session's model, with a menu to choose the one its next turns
    /// use if `enabled` and the harness has a choice; a choice the agent
    /// hasn't taken yet shows in it at once.
    pub(super) fn model_pill(
        &self,
        enabled: bool,
        inert: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.harness_cant_start(cx) {
            return None;
        }
        let harness = self.harness();
        let (view, choosable) = self.model_view(cx)?;
        let state = self.live_ref(cx).map(|l| &l.state);
        let ran = state
            .and_then(|s| s.model_call.as_ref())
            .and_then(|c| c.model.clone());
        // The ID the agent reported, where the pill names it otherwise.
        let id = (state.and_then(|s| s.model.as_deref())).filter(|id| {
            view.next.is_none() && view.now.as_deref() != Some(*id) && ran.as_deref() != Some(*id)
        });
        let enabled = enabled && choosable;
        let name = match self.model_listing(cx) {
            true => meta::PillName::Listing,
            false => meta::PillName::of(view.now),
        };
        let pill = meta::model_pill(harness, name, id, ran.as_deref(), choosable, inert, cx);
        let items = || {
            let hide_older = (self.app_config(cx)).is_some_and(|c| c.hides_older_models(harness));
            let choices = self.model_choices(view.checked.as_deref(), hide_older, cx);
            std::iter::once(model::heading(harness))
                .chain(choices)
                .collect()
        };
        let picker = with_menu(
            pill,
            model::MENU,
            enabled,
            self.model_menu,
            items,
            |this: &mut Self, on, cx| match on {
                On::Toggle => {
                    this.model_menu = !this.model_menu;
                    cx.notify();
                }
                On::Dismiss => {
                    this.model_menu = false;
                    cx.notify();
                }
                On::Choose(model) => this.set_model(&model, true, cx),
            },
            cx,
        );
        Some(
            div()
                .min_w(style::r(foot::model_min(choosable)))
                .flex()
                .items_center()
                .gap(style::space::S6)
                .child(picker.min_w_0())
                .into_any_element(),
        )
    }

    /// The composer's placeholder while the lead is idle: whom a message
    /// reaches, and which of the session's subagents keep working. A
    /// session that has had subagents names its lead by model, as their
    /// cards do, after they have ended too. One nothing was sent in yet
    /// names what the composer completes.
    pub(super) fn idle_placeholder(&self, cx: &App) -> String {
        if self.harness_cant_start(cx) {
            return "Write the first prompt".to_owned();
        }
        let role = self.facts.as_ref().map(|f| f.role);
        if role == Some(chasm_protocol::SessionRole::AutomationRun {}) {
            return "Reply to this run".to_owned();
        }
        let all = self.session_subagents(cx);
        let working: Vec<String> = (all.iter())
            .filter(|a| a.is_live())
            .map(|a| a.name())
            .collect();
        let lead = (!all.is_empty())
            .then(|| self.model_name(cx))
            .flatten()
            .unwrap_or_else(|| crate::harness::short_name(self.harness()).into());
        let new = self.facts.as_ref().is_some_and(|f| f.unprompted);
        idle_placeholder(&lead, &working, new)
    }

    /// The session's model as the pill names it, for the pane's header.
    pub fn model_name(&self, cx: &App) -> Option<String> {
        self.model_view(cx).and_then(|(view, _)| view.now)
    }

    /// Asks chasmd to make the agent use `model` from its next turn on, and
    /// new chats start with it if the user `picked` it.
    pub(super) fn set_model(&mut self, model: &str, picked: bool, cx: &mut Context<Self>) {
        self.model_menu = false;
        let action = Action::SetModel {
            session: self.session,
            model: model.to_owned(),
            picked,
        };
        self.send_choice(super::settings::Choice::Model(model.to_owned()), action, cx);
    }

    /// A conflict with the draft chasmd has, or why something failed.
    fn draft_bar(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let actions = self.actions.read(cx);
        let session = self.session;
        let what = match self.editing {
            Some(_) => "edit",
            None => "draft",
        };
        // A draft set aside shows its conflict once it is back.
        if self.answering.is_none()
            && let Some(theirs) = actions.composing(session).and_then(|d| d.conflict())
        {
            let preview = attachments::with_summary(
                theirs.text.lines().next().unwrap_or(""),
                &theirs.attachments,
            );
            return Some(
                bar(style::wait())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(SharedString::from(format!(
                                "This {what} changed elsewhere: “{preview}”"
                            ))),
                    )
                    .child(link("keep-mine", "Keep mine").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.actions.update(cx, |a, cx| a.keep_mine(session, cx))
                        },
                    )))
                    .child(link("take-theirs", "Use theirs").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.actions.update(cx, |a, cx| a.take_theirs(session, cx))
                        },
                    )))
                    .into_any_element(),
            );
        }
        let message = actions.notice(session).map(str::to_owned).or_else(|| {
            actions
                .composing(session)
                .and_then(|d| d.error())
                .map(|e| format!("The {what} isn't saved: {e}"))
        })?;
        Some(
            bar(style::fail())
                .child(div().flex_1().min_w_0().child(SharedString::from(message)))
                .child(
                    link("dismiss", "Dismiss").on_click(cx.listener(move |this, _, _, cx| {
                        this.actions
                            .update(cx, |a, cx| a.dismiss_notice(session, cx))
                    })),
                )
                .into_any_element(),
        )
    }
}

fn bar(tone: gpui::Rgba) -> Div {
    div()
        .w_full()
        .max_w(style::r(752.))
        .flex()
        .items_center()
        .gap(style::r(12.))
        .px(style::r(10.))
        .py(style::r(6.))
        .rounded(style::radius::R8)
        .border_1()
        .border_color(style::alpha(tone, 0.4))
        .bg(style::alpha(tone, 0.08))
        .ty(style::ty::LABEL)
        .text_color(style::text2())
}

fn link(id: &'static str, label: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .text_color(style::accent())
        .cursor_pointer()
        .hover(|s| s.text_color(style::strong()))
        .child(label)
}

/// The composer's frame (`.cbox`): what it edits or shows, then its foot.
fn composer_box(body: AnyElement, foot: Div) -> Div {
    div()
        .w_full()
        .max_w(style::column::MAX_WIDTH)
        .flex()
        .flex_col()
        .relative()
        .border_1()
        .border_color(style::edge())
        .rounded(style::radius::R10)
        .bg(style::panel())
        .child(body)
        .child(foot.flex_none())
}

/// The composer of a chat that isn't there yet: `text`, and in its foot
/// what `files` it has.
pub(super) fn waiting_box(text: AnyElement, files: Option<String>, focused: bool) -> Div {
    let foot = div()
        .h(style::height::H30)
        .px(style::space::S14)
        .flex()
        .items_center()
        .ty(style::ty::CAPTION)
        .text_color(style::faint())
        .children(files.map(SharedString::from));
    composer_box(text, foot).when(focused, |b| {
        b.border_color(style::accent()).child(chasm_ui::focus_ring(
            style::radius::R10,
            px(1.),
            px(3.),
            style::ring().into(),
        ))
    })
}

/// A focused composer holding a draft of one row, whose end is selected,
/// that takes no input.
pub fn sample(draft: &'static str, selected: &'static str, cx: &App) -> Div {
    let editor = editor_style();
    let text = div()
        .flex()
        .items_center()
        .px(style::r(editor.padding_x.into()))
        .pt(style::r(editor.padding_top.into()))
        .pb(style::r(editor.padding_bottom.into()))
        .ty(style::ty::BODY)
        .whitespace_nowrap()
        .text_color(editor.text)
        .child(draft)
        .child(div().bg(editor.selection).child(selected))
        .child(div().w(px(1.5)).h(style::r(18.)).bg(editor.caret));
    let model = meta::model_pill(
        Harness::Claude,
        meta::PillName::Named("Opus 5.6".to_owned()),
        None,
        None,
        true,
        true,
        cx,
    );
    let send = send_button(
        "sample-send",
        "Send",
        keymap::prompt_keys(cx).primary,
        Some(style::accent()),
        Press::Idle,
    );
    composer_box(
        text.into_any_element(),
        foot(
            None,
            Harness::Claude,
            true,
            Some(model.into_any_element()),
            Some(attach_mark(false).into_any_element()),
            None,
            [None, None, None],
            None,
            send.into_any_element(),
            div(),
        ),
    )
    .border_color(style::accent())
    .child(chasm_ui::focus_ring(
        style::radius::R10,
        px(1.),
        px(3.),
        style::ring().into(),
    ))
}

/// The composer's foot (`.cfoot`): the session's model and its other
/// `settings`, its context, a hint, then its button. An `inert` foot opens
/// no tooltips.
#[allow(clippy::too_many_arguments)]
fn foot(
    live: Option<&chasm_protocol::LiveSnapshot>,
    harness: Harness,
    inert: bool,
    model: Option<AnyElement>,
    attach: Option<AnyElement>,
    mcp: Option<AnyElement>,
    settings: [Option<AnyElement>; 3],
    hint: Option<AnyElement>,
    action: AnyElement,
    room: impl IntoElement,
) -> Div {
    div()
        .h(style::height::H30)
        .pl(style::space::S14)
        .pr(style::space::S12)
        .pb(style::space::S4)
        .flex()
        .items_center()
        .gap(style::space::S14)
        .ty(style::ty::CAPTION)
        .text_color(style::faint())
        .whitespace_nowrap()
        .child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(style::space::S4)
                .overflow_hidden()
                .children(model)
                .children(settings.into_iter().flatten())
                .child(room),
        )
        // Cut short where even they don't fit, so that the button stays in
        // the box.
        .child(
            div()
                .min_w_0()
                .h_full()
                .flex()
                .items_center()
                .gap(style::space::S14)
                .overflow_hidden()
                .children(attach)
                .children(mcp)
                .children(
                    live.and_then(|l| {
                        meta::context_ring(&l.state, l.usage.as_ref(), harness, inert)
                    }),
                )
                .children(hint),
        )
        .child(action)
}

/// The paperclip that opens the system's file picker; unless `live`, as a
/// read-only chat's composer shows it, inert.
fn attach_mark(live: bool) -> gpui::Stateful<Div> {
    div()
        .id("composer-attach")
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(style::height::H22)
        .rounded(style::radius::R4)
        .group("composer-attach")
        .child(
            icon(Icon::Paperclip, style::icon::I14)
                .text_color(style::muted())
                .when(live, |i| {
                    i.group_hover("composer-attach", |s| s.text_color(style::text()))
                }),
        )
}

impl ChatView {
    /// The foot's paperclip: picks files to attach, as dropping them would;
    /// inert while the chat takes no files, as under an overlay.
    fn attach_button(&self, cx: &Context<Self>) -> AnyElement {
        if !self.takes_drops() {
            return attach_mark(false).into_any_element();
        }
        attach_mark(true)
            .cursor_pointer()
            .hover(|s| s.bg(style::hover()))
            .active(|s| s.bg(style::press()))
            .tooltip_beside(move |_, cx| {
                crate::tooltip::command("Attach files", crate::prefix::Cmd::AttachFiles, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| this.attach_files(window, cx)))
            .into_any_element()
    }
}

/// Size one grid cell to the wider of Send and Stop, including the
/// configured shortcuts. Only the visible button receives clicks. While
/// `swap` (how far along the change between them is, from 0 to 1) runs, the
/// one that went fades out under the one that came. The one that came has
/// the same ids during the fade and after it: a click needs its press and
/// its release on the same id, and the fade can end between them.
fn action_slot(action: AnyElement, showing_stop: bool, swap: Option<f32>, cx: &App) -> Div {
    let other = if showing_stop {
        send_button(
            "measure-send",
            "Send",
            keymap::prompt_keys(cx).primary,
            Some(style::accent()),
            Press::Idle,
        )
    } else {
        send_button(
            "measure-stop",
            "Stop",
            keymap::composer_shortcut("stop", cx),
            None,
            Press::Idle,
        )
        .child(stop_square())
    };
    let other = other.col_start(1).row_start(1);
    let other = match swap {
        // The animation only asks for frames; each draws the fade as
        // far along as the clock is.
        Some(t) => other
            .opacity(1. - t)
            .with_animation(
                ("action-swap-frames", usize::from(showing_stop)),
                gpui::Animation::new(style::motion::SWAP),
                |el, _| el,
            )
            .into_any_element(),
        None => other.invisible().into_any_element(),
    };
    let current = div()
        .col_start(1)
        .row_start(1)
        .flex()
        .justify_end()
        .when_some(swap, |d, t| d.opacity(t))
        .child(action);
    div()
        .flex_none()
        .grid()
        .grid_cols_max_content(1)
        .child(other)
        .child(current)
}

/// How long after a chat opens its button slot follows the session's state
/// without animating.
pub(super) const SETTLING: std::time::Duration = std::time::Duration::from_millis(600);

impl ChatView {
    /// How far along the change between Send and Stop in the composer's
    /// button slot is, from 0 to 1 eased out, while it runs. The first draw
    /// and reduced motion show the button at once.
    pub(super) fn action_swap(&self, showing_stop: bool, cx: &App) -> Option<f32> {
        let now = cx.background_executor().now();
        let at = match self.swapped.get() {
            Some((was, at)) if was == showing_stop => at,
            // Settling into what the session already was doing, as it
            // loads, is not a change the user made.
            Some(_) if now.duration_since(self.opened) < SETTLING => {
                self.swapped
                    .set(Some((showing_stop, now - style::motion::SWAP)));
                return None;
            }
            Some(_) => {
                self.swapped.set(Some((showing_stop, now)));
                now
            }
            None => {
                self.swapped
                    .set(Some((showing_stop, now - style::motion::SWAP)));
                return None;
            }
        };
        let t = now.duration_since(at).as_secs_f32() / style::motion::SWAP.as_secs_f32();
        (!cx.reduce_motion() && t < 1.).then(|| super::ui::ease_out(t))
    }
}

fn stop_button(key: Option<String>, stoppable: bool, press: Press) -> gpui::Stateful<Div> {
    let press = if stoppable { press } else { Press::Pending };
    send_button("stop", "Stop", key, None, press).child(stop_square())
}

/// The approvals mode in force, and the one to come while a running
/// agent hasn't taken it.
pub(super) fn approvals_now(
    facts: &super::facts::Facts,
    running: bool,
) -> (ApprovalMode, Option<ApprovalMode>) {
    match facts.run_approvals {
        Some(was) if running => (was, Some(facts.approvals)),
        _ => (facts.approvals, None),
    }
}

/// The idle composer's placeholder: whom a message reaches, `lead`, and
/// that the subagents `working` carry on meanwhile. Several go
/// uncounted: the dock above counts them, and so does one named as the
/// lead is. A `new` chat's also names what the composer completes; its
/// spaces don't break, so that a narrow one keeps each mark by its word.
fn idle_placeholder(lead: &str, working: &[String], new: bool) -> String {
    match working {
        [] if new => {
            format!("Message {lead} · /\u{a0}commands · @\u{a0}files, chats · #\u{a0}issues")
        }
        [] => format!("Message {lead}"),
        [one] if one == lead => format!("Message {lead}. Its agent keeps working."),
        [one] => format!("Message {lead}. {one} keeps working."),
        _ => format!("Message {lead}. Its agents keep working."),
    }
}

fn hint_text(text: impl Into<SharedString>, tone: gpui::Rgba) -> AnyElement {
    div()
        .min_w_0()
        .overflow_hidden()
        .text_ellipsis()
        .text_color(tone)
        .child(text.into())
        .into_any_element()
}

/// Stop's square (`.sendb .sq`).
fn stop_square() -> Div {
    div()
        .size(style::space::S8)
        .rounded(style::radius::R1_5)
        .bg(style::text())
}

/// Whether the composer's button acts on a click, and how it looks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Press {
    /// Takes the pointer; the caller attaches the click.
    Live,
    /// Looks ready, with its key, but takes no click: nothing to send yet,
    /// or a preview.
    Idle,
    /// Dimmed and without its key.
    Dimmed,
    /// Disabled while there is no turn to stop. Reserve the shortcut's
    /// space.
    Pending,
}

impl Press {
    fn when(live: bool) -> Self {
        if live { Press::Live } else { Press::Dimmed }
    }
}

/// The composer's main button (`.sendb`), with its key, filled with `fill`
/// if given.
fn send_button(
    id: &'static str,
    label: &'static str,
    key: Option<String>,
    fill: Option<gpui::Rgba>,
    press: Press,
) -> gpui::Stateful<Div> {
    let live = press == Press::Live;
    let key = key.filter(|_| press != Press::Dimmed);
    div()
        .id(id)
        .flex_none()
        .flex()
        .flex_row_reverse()
        .items_center()
        .gap(style::space::S7)
        .h(style::height::H24)
        .pl(style::space::S10)
        .pr(if key.is_some() {
            style::space::S5
        } else {
            style::space::S10
        })
        .rounded(style::radius::R6)
        .border_1()
        .ty(style::ty::LABEL)
        .map(|b| {
            if let Some(fill) = fill {
                let lit = style::mix(style::strong(), 0.08, fill);
                b.bg(fill)
                    .border_color(fill)
                    .text_color(style::on_accent())
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(live, |b| {
                        let dark = style::press_fill(fill);
                        b.hover(|s| s.bg(lit).border_color(lit))
                            .active(|s| s.bg(dark).border_color(dark))
                    })
            } else {
                b.bg(style::panel2())
                    .border_color(style::edge())
                    .text_color(style::text())
                    .when(live, |b| {
                        b.hover(|s| s.bg(style::hover()))
                            .active(|s| s.bg(style::press()))
                    })
            }
        })
        .when(matches!(press, Press::Dimmed | Press::Pending), |b| {
            b.opacity(0.6)
        })
        .when(live, |b| b.cursor_pointer())
        .children(key.map(|k| {
            kbd(
                k,
                if fill.is_some() {
                    Cap::OnAccent
                } else {
                    Cap::Fill
                },
            )
            .when(press == Press::Pending, |cap| cap.invisible())
        }))
        .child(label)
}

/// The band over a composer answering form question `qi` of `n`
/// (`.cmode`): which question it answers, and its keys.
fn answer_band(qi: usize, question: &chasm_model::Question, n: usize) -> Div {
    let quiet = style::mix(style::ask(), 0.65, style::faint());
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(style::space::S8)
        .h(style::height::H28)
        .pl(style::space::S12)
        .pr(style::space::S10)
        .border_b_1()
        .border_color(style::mix(style::ask(), 0.25, style::border()))
        .rounded_t(style::radius::R9)
        .bg(style::mix(style::ask(), 0.09, style::panel()))
        .ty(style::ty::LABEL)
        .text_color(style::ask())
        .whitespace_nowrap()
        .child(icon(Icon::Pencil, style::icon::I12).text_color(style::ask()))
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .child(SharedString::from(match n {
                    1 => "Answering".to_owned(),
                    n => format!("Answering {} of {n}", qi + 1),
                })),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(style::text2())
                .child(SharedString::from(question.question.clone())),
        )
        .child(div().flex_1())
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(style::space::S5)
                .ty(style::ty::CAPTION)
                .text_color(quiet)
                .child(kbd("⇧↵", Cap::Outline))
                .child("new line ·")
                .child(kbd("esc", Cap::Outline))
                .child("keys"),
        )
}

/// A command's row (`.acr`): its name, the query's letters in it marked,
/// with what its arguments are, its description, and where it is from.
fn command_row(
    command: &chasm_model::AgentCommand,
    harness: Harness,
    hits: &[usize],
    lit: bool,
    cx: &App,
) -> Div {
    let prefix = command.kind.prefix(harness);
    let offset = prefix.chars().count();
    let shown: Vec<usize> = hits.iter().map(|h| h + offset).collect();
    let name = format!("{prefix}{}", command.name);
    let (tag, color) = command_tag(command);
    menu_row(lit)
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .min_w(style::r(150.))
                .ty(style::ty::CODE)
                .text_color(style::text())
                .child(marked(&name, &shown, &[]))
                .children(command.argument_hint.clone().map(|hint| {
                    div()
                        .ml(style::r(7.))
                        .ty_beside(style::ty::CAPTION, style::ty::CODE, cx)
                        .text_color(style::faint())
                        .child(hint)
                })),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(if lit { style::text2() } else { style::muted() })
                .children(command.description.clone()),
        )
        .children(tag.map(|tag| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .h(style::r(17.))
                .px(style::space::S6)
                .border_1()
                .border_color(color.map_or(style::edge(), |c| style::mix(c, 0.35, style::edge())))
                .rounded(style::radius::R9)
                .ty(style::ty::MICRO)
                .text_color(color.unwrap_or(style::faint()))
                .child(tag)
        }))
}

/// A file's or directory's row: its icon, its path with the query's
/// letters marked, how git sees it changed and when, and a chevron into a
/// directory.
fn file_row(path: &str, hits: &[usize], change: Option<&crate::files::Changed>, lit: bool) -> Div {
    let dir = path.ends_with('/');
    let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
    let dir_chars = path[..base].chars().count();
    let dims: Vec<usize> = (0..dir_chars).collect();
    let (letter, color, ago) = match change {
        Some(c) if c.added => ("A", style::run(), c.modified),
        Some(c) => ("M", style::wait(), c.modified),
        None => ("", style::faint(), None),
    };
    menu_row(lit)
        .child(
            icon(
                if dir { Icon::Folder } else { Icon::File },
                style::icon::I13,
            )
            .flex_none()
            .text_color(if dir { style::muted() } else { style::faint() }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .ty(style::ty::CODE)
                .text_color(style::text())
                .child(marked(
                    path,
                    hits,
                    &dims
                        .iter()
                        .map(|&i| (i, if lit { style::text2() } else { style::muted() }))
                        .collect::<Vec<_>>(),
                )),
        )
        .when(change.is_some(), |row| {
            row.child(
                div()
                    .flex_none()
                    .w(style::r(10.))
                    .text_center()
                    .ty(style::ty::CAPTION.mono())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .child(letter),
            )
            .child(
                div()
                    .flex_none()
                    .min_w(style::r(22.))
                    .text_right()
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .children(ago.map(since)),
            )
        })
        .when(dir, |row| {
            row.child(
                icon(Icon::ChevronRight, style::icon::I11)
                    .flex_none()
                    .text_color(style::faint()),
            )
        })
}

/// How a reference's row takes the menu's width.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    OneLine,
    /// Where it is and its age go under its name.
    TwoLines,
    /// Each goes on lines of its own, where it is in full.
    Wrapped,
}

/// The height of a menu row on one line and on two, and about that of a
/// heading.
const ROW: f32 = 28.;
const TWO_LINE_ROW: f32 = 42.;
const HEADING: f32 = 26.;
/// How far out of view, and how many rows from the selected one, a menu's
/// rows are drawn: over what the headings' heights can be off by, and over
/// the rows that show at once.
const NEAR: f32 = 4. * ROW;
const NEAR_ROWS: usize = 14;

/// Which of `entries` a menu scrolled by `scrolled` shows, or would once its
/// `selected` one scrolls into view, and the height of each other's row:
/// drawing them all would take longer than a frame.
fn in_view(entries: &[Entry], fit: Fit, scrolled: f32, selected: usize) -> Vec<Result<(), f32>> {
    let mut top = 0.;
    (entries.iter().enumerate())
        .map(|(ix, entry)| {
            let height = match (&entry.choice, fit) {
                (Choice::Reference(_), Fit::Wrapped) => return Ok(()),
                (Choice::Reference(_), Fit::TwoLines) => TWO_LINE_ROW,
                _ => ROW,
            };
            let from = top;
            top += height + entry.heading.as_ref().map_or(0., |_| HEADING);
            let shows = top > scrolled - NEAR && from < scrolled + MENU_LIST_MAX + NEAR;
            match shows || ix.abs_diff(selected) <= NEAR_ROWS {
                true => Ok(()),
                false => Err(height),
            }
        })
        .collect()
}

/// A reference's row: its name, the query's letters in it marked, where it
/// is and how old or in what state, laid out so that none hides what tells it from
/// another of its name.
fn reference_row(listed: &Listed, hits: &[usize], fit: Fit, lit: bool) -> Div {
    let reference = &listed.reference;
    let quiet = if lit { style::text2() } else { style::muted() };
    let (icon_of, color) = match (reference.group, reference.item) {
        (Group::Chats, _) => (Icon::Agent, style::muted()),
        (Group::Worktrees, _) => (Icon::Branch, style::muted()),
        (Group::Pulls, Some(item)) => {
            let color = crate::sidebar::glyph::pr_state_color(item.state, item.checks);
            (Icon::Pr, color)
        }
        (Group::Pulls | Group::Issues, _) => (Icon::Issue, style::faint()),
    };
    // `#` and the number.
    let number: Vec<_> = (reference.item.iter())
        .flat_map(|item| 0..=item.number.to_string().len())
        .map(|i| (i, quiet))
        .collect();
    let name = div()
        .min_w_0()
        .truncate()
        .text_color(style::text())
        .child(marked(&reference.name, hits, &number));
    let place = div()
        .min_w_0()
        .when(fit != Fit::Wrapped, |d| d.truncate())
        .ty(style::ty::CAPTION)
        .text_color(quiet)
        .child(listed.place.clone());
    let age = div()
        .flex_none()
        .min_w(style::r(22.))
        .text_right()
        .ty(style::ty::CAPTION)
        .text_color(style::faint())
        .child(listed.age.clone());
    let row = menu_row(lit).child(
        icon(icon_of, style::icon::I13)
            .flex_none()
            .text_color(color),
    );
    let body = div().flex_1().min_w_0();
    match fit {
        Fit::OneLine => row
            .child(name.flex_1())
            .child(place.flex_none().max_w(gpui::relative(0.45)))
            .child(age),
        Fit::TwoLines => {
            let under = div()
                .flex()
                .items_center()
                .gap(style::space::S10)
                .child(place.flex_1())
                .child(age);
            row.h(style::r(TWO_LINE_ROW))
                .child(body.child(name).child(under))
        }
        Fit::Wrapped => row.h_auto().py(style::space::S4).child(
            (body.child(name))
                .when(!listed.place.is_empty(), |body| body.child(place))
                .child(age.text_left()),
        ),
    }
}

/// A menu row's box: 28 px, its selection the menu's.
fn menu_row(lit: bool) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(style::space::S10)
        .h(style::r(ROW))
        .px(style::space::S8)
        .rounded(style::radius::R5)
        .cursor_pointer()
        .text_color(style::text2())
        .when(lit, |row| row.bg(style::sel()).text_color(style::text()))
}

/// `text` with the characters at `hits` in the accent, bold, and those
/// at `colored` in their color.
pub fn marked(text: &str, hits: &[usize], colored: &[(usize, gpui::Rgba)]) -> StyledText {
    let mut runs: Vec<(std::ops::Range<usize>, HighlightStyle)> = Vec::new();
    for (n, (at, c)) in text.char_indices().enumerate() {
        let hit = hits.contains(&n);
        let color = colored.iter().find(|(i, _)| *i == n).map(|(_, c)| *c);
        if !hit && color.is_none() {
            continue;
        }
        let style = HighlightStyle {
            color: Some(
                if hit {
                    style::accent()
                } else {
                    color.unwrap_or(style::text())
                }
                .into(),
            ),
            font_weight: hit.then_some(FontWeight::SEMIBOLD),
            ..HighlightStyle::default()
        };
        let range = at..at + c.len_utf8();
        match runs.last_mut() {
            Some((last, s)) if last.end == at && *s == style => last.end = range.end,
            _ => runs.push((range, style)),
        }
    }
    StyledText::new(SharedString::from(text.to_owned())).with_highlights(runs)
}

/// A heading over a section of the menu (`.mh`): a name, or a directory
/// as code.
fn menu_heading(text: &str, code: bool, first: bool) -> Div {
    let heading = div()
        .flex_none()
        .flex()
        .px(style::space::S8)
        .pt(if first { style::r(3.) } else { style::r(7.) })
        .pb(style::space::S4)
        .text_color(style::muted());
    if code {
        heading
            .ty(style::ty::CAPTION.mono())
            .opacity(0.8)
            .child(text.to_owned())
    } else {
        heading
            .ty(style::ty::CAPTION)
            .font_weight(FontWeight::MEDIUM)
            .child(text.to_owned())
    }
}

/// Why the menu has no choices, with what was typed as code.
fn empty_title(before: &str, code: &str, after: &str, cx: &App) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .font_weight(FontWeight::MEDIUM)
        .text_color(style::text2())
        .child(before.to_owned())
        .when(!code.is_empty(), |d| {
            d.child(
                div()
                    // The menu's text is LABEL.
                    .ty_beside(style::ty::CODE, style::ty::LABEL, cx)
                    .text_color(style::text())
                    .child(code.to_owned()),
            )
        })
        .child(after.to_owned())
}

/// A path in the footer, as code.
fn code_text(text: &str) -> Div {
    div()
        .flex_none()
        .ty(style::ty::CAPTION.mono())
        .text_color(style::muted())
        .child(text.to_owned())
}

/// Keys and what they do, in the footer (`.kh`).
fn key_hint(keys: &[&str], label: Option<&str>) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(style::space::S5)
        .children(keys.iter().map(|k| kbd(k.to_string(), Cap::Outline)))
        .children(label.map(str::to_owned))
}

/// A command's tag, where it is from, and its color.
fn command_tag(command: &chasm_model::AgentCommand) -> (Option<String>, Option<gpui::Rgba>) {
    use chasm_model::{CommandKind, CommandSource};
    if command.kind == CommandKind::Agent {
        return (Some("agent".into()), Some(style::wait()));
    }
    let skill = command.kind == CommandKind::Skill;
    let (tag, color) = match &command.source {
        Some(CommandSource::Project) => (Some("project".into()), Some(style::accent())),
        Some(CommandSource::User) => (Some("user".into()), Some(style::merged())),
        Some(CommandSource::Plugin { name }) => (Some(name.clone()), Some(style::run())),
        Some(CommandSource::Synced) => (Some("claude.ai".into()), None),
        Some(CommandSource::BuiltIn) => (Some("built-in".into()), None),
        None => (None, None),
    };
    match tag {
        Some(tag) if skill => (Some(format!("{tag} skill")), color),
        None if skill => (Some("skill".into()), color),
        tag => (tag, color),
    }
}

/// Where the footer says a command is from.
fn command_source(command: &chasm_model::AgentCommand, harness: &str) -> String {
    use chasm_model::{CommandKind, CommandSource};
    if completion::CHASM_SKILLS.contains(command) {
        return "Built into Chasm".into();
    }
    if command.kind == CommandKind::Agent {
        return format!("A subagent {harness} can hand work to");
    }
    if command.kind == CommandKind::Skill {
        return match &command.source {
            Some(CommandSource::Project) => "A skill of this project".into(),
            Some(CommandSource::User) => "A skill of your own configuration".into(),
            Some(CommandSource::Plugin { name }) => format!("A skill of the {name} plugin"),
            Some(CommandSource::Synced) => "A skill synced from claude.ai".into(),
            Some(CommandSource::BuiltIn) => format!("A skill built into {harness}"),
            None => format!("A skill of {harness}"),
        };
    }
    match &command.source {
        Some(CommandSource::Project) => "Defined in this project".into(),
        Some(CommandSource::User) => "Defined in your own configuration".into(),
        Some(CommandSource::Plugin { name }) => format!("From the {name} plugin"),
        Some(CommandSource::Synced) => "Synced from claude.ai".into(),
        Some(CommandSource::BuiltIn) => format!("Built into {harness}"),
        None => format!("From {harness}"),
    }
}

/// How long ago `at` was, briefly: `now`, `5m`, `3h`, `2d`.
fn since(at: std::time::SystemTime) -> String {
    let minutes = at.elapsed().map_or(0, |d| d.as_secs() / 60);
    match minutes {
        0 => "now".into(),
        m if m < 60 => format!("{m}m"),
        m if m < 1440 => format!("{}h", m / 60),
        m => format!("{}d", m / 1440),
    }
}

/// Whether `token` names a command or agent the agent has.
fn known_command(
    token: &mentions::Token,
    harness: Harness,
    commands: &[chasm_model::AgentCommand],
    side_chat: bool,
) -> bool {
    match token {
        mentions::Token::Command(typed) => {
            mentions::has_command(commands, typed, harness)
                || super::goal::is_command(typed, harness)
                || super::side_chat::is_command(typed, harness, side_chat)
                || super::sign_in::is_command(typed, commands)
        }
        mentions::Token::Agent(name) => mentions::has_agent(commands, name),
        mentions::Token::Path(_)
        | mentions::Token::Session(_)
        | mentions::Token::Worktree(_)
        | mentions::Token::Git(_)
        | mentions::Token::Github(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{asked, facts, live};
    use super::*;
    use chasm_model::ModelOption;

    fn model(id: &str) -> ModelOption {
        ModelOption {
            description: None,
            resolved: None,
            id: id.into(),
            name: "Same label".into(),
            provider: None,
            efforts: Vec::new(),
            default: false,
            default_effort: None,
            speeds: Vec::new(),
        }
    }

    #[test]
    fn picker_compares_numeric_versions_only_within_the_same_gpt_family() {
        let listed = [
            "gpt-6.9-iris",
            "gpt-6-iris-mini",
            "gpt-6-iris",
            "gpt-6.10-iris",
            "gpt-6.1-iris-mini",
            "gpt-6-iris-pro",
            "gpt-6.2.1-iris",
            "gpt-6.x-iris",
            "gpt-6.01-iris",
            "gpt-6--iris",
            "gpt-6-iris-2026-01-01",
            "gpt-7-iris-2026-01-01",
            "custom-6-iris",
            "openai/gpt-6-iris",
        ]
        .map(model);
        assert!(model::picker_models(Harness::Codex, &listed, true, None).eq(&listed[3..]));
    }

    /// The model Claude Code lists as `id`, which resolves to `resolved`.
    fn claude(id: &str, resolved: &str) -> ModelOption {
        ModelOption {
            resolved: Some(resolved.into()),
            ..model(id)
        }
    }

    /// Models as Claude Code 2.1.354 lists them.
    fn claude_models() -> Vec<ModelOption> {
        let aliases = [
            ("opus", "claude-opus-5-6"),
            ("fable", "claude-fable-5-2"),
            ("sonnet", "claude-sonnet-5-6"),
            ("haiku", "claude-haiku-5-5"),
        ];
        let older = [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-fable-5-1",
            "claude-haiku-4-5-20251001",
            "claude-sonnet-5",
            "claude-opus-5",
            "claude-fable-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
        ];
        (aliases.map(|(id, to)| claude(id, to)).into_iter())
            .chain(older.map(|id| claude(id, id)))
            .collect()
    }

    fn newest_claude(listed: &[ModelOption]) -> Vec<&str> {
        model::picker_models(Harness::Claude, listed, true, None)
            .map(|m| m.id.as_str())
            .collect()
    }

    #[test]
    fn claude_versions_compare_as_numbers_in_every_form_of_id() {
        assert_eq!(
            newest_claude(&claude_models()),
            ["opus", "fable", "sonnet", "haiku"]
        );
        let older = [
            "claude-opus-5-9",
            "claude-opus-5",
            "claude-opus-4-20250514",
            "claude-3-opus-20240229",
            "claude-3-5-opus-20241022",
            "us.anthropic.claude-opus-4-5-20251101-v1:0",
            "claude-opus-4-5@20251101",
        ];
        for id in older {
            let listed = [model(id), model("claude-opus-5-10")];
            assert_eq!(newest_claude(&listed), ["claude-opus-5-10"], "{id}");
        }
        // The newest version stays in each form it is listed in.
        let same = [
            claude("opus", "claude-opus-5-6"),
            model("claude-opus-5-6"),
            model("claude-opus-5-6-20261101"),
        ];
        assert_eq!(newest_claude(&same).len(), same.len());
    }

    #[test]
    fn a_claude_model_is_hidden_only_by_its_own_kind() {
        let kept = [
            claude("opus", "claude-opus-5-6"),
            // A window is a variant, by the alias, the ID or both.
            claude("opus[1m]", "claude-opus-5-5"),
            claude("sonnet[1m]", "claude-sonnet-5-5[1m]"),
            claude("sonnet", "claude-sonnet-5-6"),
            // An alias for another kind of model.
            claude("opusplan", "claude-opus-5-5"),
            claude("my-gateway-model", "claude-opus-5-5"),
            // Not known to be a version of a family.
            model("haiku"),
            model("claude-opus-4-6-fast"),
            model("claude-opus-latest"),
            model("claude-opus-5-1-2"),
            model("claude-opus-5-05"),
            model("claude-opus-5-202611"),
            model("claude-opus"),
            model("gpt-5-opus"),
        ];
        let mut listed = kept.to_vec();
        listed.push(model("claude-opus-5-4[1m]"));
        listed.push(claude("claude-sonnet-5-4[1m]", "claude-sonnet-5-4[1m]"));
        let kept: Vec<_> = kept.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(newest_claude(&listed), kept);
    }

    #[gpui::test]
    fn the_claude_picker_hides_older_models_and_keeps_the_next_turn_checked(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut snapshot = live(1, "");
        let mut models = claude_models();
        models[0].default = true;
        models[1].name = "Fable 5.2".into();
        models[13].efforts = vec!["low".into(), "high".into()];
        snapshot.state.models = models.clone();
        let (chat, mut cx) = asked(cx, snapshot);
        let cx = &mut cx;
        chat.update(cx, |chat, cx| {
            // The rows' models, and the one checked.
            let shown = |chat: &ChatView, hide| {
                let (view, _) = chat.model_view(cx).unwrap();
                let rows = chat.model_choices(view.checked.as_deref(), hide, cx);
                let checked: Vec<_> = (rows.iter().filter(|m| m.checked))
                    .map(|m| m.action.clone().unwrap())
                    .collect();
                let ids: Vec<_> = rows.iter().map(|m| m.action.clone().unwrap()).collect();
                (ids, checked)
            };
            let newest = ["opus", "fable", "sonnet", "haiku"];
            chat.facts = Some(facts(Harness::Claude, "/".into()));
            assert_eq!(shown(chat, false).0.len(), models.len());
            assert_eq!(shown(chat, true).0, newest);
            let rows = chat.model_choices(None, true, cx);
            assert_eq!(rows[1].label.as_ref(), "Fable 5.2");

            // Claude Code reports the ID its alias resolves to.
            chat.facts.as_mut().unwrap().model = Some("claude-fable-5-2".into());
            let (ids, checked) = shown(chat, true);
            assert_eq!(ids, newest);
            assert_eq!(checked, ["fable"]);

            chat.facts.as_mut().unwrap().model = Some("claude-opus-4-6".into());
            let (ids, checked) = shown(chat, true);
            assert_eq!(ids[..4], newest);
            assert_eq!(ids[4..], ["claude-opus-4-6"]);
            assert_eq!(checked, ["claude-opus-4-6"]);
            assert_eq!(chat.efforts(cx).unwrap(), ["low", "high"]);
            assert_eq!(chat.live_ref(cx).unwrap().models(), models);
        });
    }
}
