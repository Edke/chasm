//! A session's conversation: its `Timeline` in a bottom-aligned virtual
//! list, and beside it what its `Live` topic says is waiting or running.
//!
//! Topic changes only mark the view dirty. The next render projects the
//! rows ([`model`]), diffs them against the shown ones and applies the
//! splices to the list before it lays out, so the list's items never
//! change between a frame's paint and the scroll events that frame
//! handles. The list follows the tail while it is scrolled to the bottom;
//! once the user scrolls up it stays on the row it shows; a pill then
//! goes back to the end ([`follow`]).
//!
//! The host sets each chat's [`Mode`]: only the active one has a composer
//! and request controls, takes focus when asked and marks its session seen.
//! Constructing a chat never moves focus.

mod activation;
mod agent_report;
mod agent_setup;
#[cfg(test)]
mod anchoring;
mod approval;
mod approval_keys;
mod away;
pub use away::Departure;
mod asked;
mod async_questions;
pub mod attachments;
pub mod banner_offer;
mod blank;
pub mod browser_note;
mod commands;
pub mod commit_links;
pub(crate) mod completion;
pub mod composer;
pub mod device_call;
pub mod diff;
pub mod dock;
mod facts;
pub mod file_links;
pub mod file_mention;
pub mod find;
mod findings;
mod follow;
mod follow_up;
mod foot;
mod found_message;
mod git_mention;
mod github_mention;
mod glide;
mod goal;
mod interaction;
mod kept;
mod last_command;
mod latch;
pub mod launch;
mod markdown;
pub mod markup;
mod mcp;
pub mod wakeups;
pub(crate) use crate::mentions;
mod message_link;
mod meta;
mod run_command;
pub use meta::{cost_amount, cost_in_words, ktok, usage_rows};
pub mod minimap;
pub mod model;
pub mod new_chat;
mod output;
mod patch;
mod path_probe;
pub mod prose;
mod queued_edit;
pub mod quote;
mod recall;
mod references;
mod reveal;
pub mod rewind;
mod rewind_keys;
mod rewinding;
mod rows;
mod secret;
pub mod sender;
pub use rows::{context_row, context_text, tool_arg};
pub mod automations;
pub mod output_view;
mod pasted_view;
mod session_mention;
mod settings;
mod side_chat;
mod sign_in;
mod skill;
mod started;
mod stash;
mod status_items;
mod steps;
mod subagent_cards;
mod subagent_dock;
mod subagent_pane;
#[cfg(test)]
mod subagent_tests;
mod subagent_type;
mod tasks;
mod to_composer;
mod tool_images;
mod turn_changes;
mod turn_fold;
pub use chasm_app_base::ui;
pub mod viewer;
pub(crate) mod watches;
mod workers;
mod worktree_mention;

use crate::chat::viewer::ImageHost as _;
use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::Instant;

use chasm_client::{TimelineView, View};
use chasm_editor::Editor;
use chasm_markup_view::MarkupStyle;
use chasm_model::{ItemBody, ItemId, ItemStatus, Request, RequestId, RunState, ScopeId, SessionId};
use chasm_protocol::{FetchBody, FetchReq, FindingId, ItemRev, LiveSnapshot, Topic};
use chasm_ui::bounce::{Bounce, ListBounce};
use chasm_ui::selectable::{self, Scroller, TextSelection};
use gpui::{
    App, Context, Div, Entity, EventEmitter, ExternalPaths, Focusable, FollowMode, ListAlignment,
    ListOffset, ListState, MouseButton, MouseDownEvent, Render, ScrollHandle, Subscription, Window,
    div, prelude::*, px,
};

use crate::actions::prompts::{Echo, Gate, Pending};
use crate::actions::{Actions, ChatShown};
use crate::hosts::HostHandle;
use crate::icons::{forget_spin_scope, spin_scope};
use crate::style;
use crate::sync::{Lease, SyncHub};
use facts::Facts;
use markdown::MarkdownCache;
pub use markdown::{PromptDocs, reword};
use model::{ChatModel, Row, RowKey, Tail, diff};
pub use wakeups::palette_state as wakeup_palette_state;
pub use watches::palette_state as watch_palette_state;

pub use activation::Mode;
#[cfg(any(test, feature = "test-support"))]
pub use approval_keys::SETTLE;
pub use approval_keys::{ApprovalChanged, ApprovalReply, ReplyKeys};
pub use commands::ComposerMenu;
pub use last_command::CommandSought;
pub use markdown::parse_prompt;
pub use rows::{
    Bubble, calls_sentence, ellipsis, fold_header, folded_prompt, prompt_bubble,
    selectable_tool_summary, tool_name,
};
pub use run_command::RunInTerminal;

/// Items of a scope subscribed at first; older ones load as the list
/// scrolls up to them.
const TAIL: u32 = 150;

/// How recently a prompt went out for this view to land it with motion
/// rather than draw it at rest.
const LANDING_FRESH_MS: i64 = 1000;

pub struct ChatView {
    session: SessionId,
    mode: Mode,
    /// An archived session's transcript, to read: no composer, dock or
    /// drops, and nothing that acts on the session.
    archived: bool,
    checkout_missing: bool,
    /// Its host runs commands from it in a terminal.
    offers_to_run: bool,
    /// The branch it was opened on, as it was picked.
    about: Option<crate::branches::About>,
    /// Files chosen in the file picker while the chat wasn't active, taken
    /// into the composer once it is.
    picked: Vec<std::path::PathBuf>,
    hub: Entity<SyncHub>,
    actions: Entity<Actions>,
    /// Connection generation last observed for remote read-ack suppression.
    seen_connection: u64,
    /// When a remote host reconnects while this chat is already open, hold
    /// automatic `MarkSeen` until the user intentionally interacts with it.
    suppress_auto_seen: bool,
    /// What the chat last showed of its session's actions; other changes
    /// to them leave it as it is.
    actions_shown: ChatShown,
    /// `Live` as the chat last showed it, without the draft, which reaches
    /// the chat through [`Actions`].
    live_shown: Option<LiveSnapshot>,
    /// Redraw at the next retry countdown tick or quota reset.
    provider_wait_timer: Option<(i64, gpui::Task<()>)>,
    /// The model's name as [`ModelChanged`] last told it.
    model_told: Option<String>,
    /// The composer's text.
    editor: Entity<Editor>,
    /// Cached child view rendering the transcript body, so composer typing
    /// and focus/menu updates replay the transcript without rebuilding rows.
    transcript: Entity<TranscriptView>,
    /// When set, the next `cx.observe(&chat)` notification on [`TranscriptView`]
    /// is skipped because only composer-local UI state changed.
    composer_only_notify: bool,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) transcript_renders: usize,
    /// Options picked on open questions, until answered.
    picks: HashMap<RequestId, dock::Picks>,
    /// Optional feedback for each open Claude approval, separate from the composer.
    denial_feedback: HashMap<RequestId, Entity<Editor>>,
    /// What was sent to open requests, to give its text back if chasmd
    /// refuses it.
    replied: HashMap<RequestId, dock::Reply>,
    /// Approvals whose answer was sent, until their requests close.
    answered: HashMap<RequestId, (chasm_model::OpenRequest, dock::Outcome)>,
    /// The approval card that has just closed and is on its way out.
    leaving: Option<dock::Leaving>,
    /// The request a follow-up would answer, and since when it was in view.
    request_shown: follow_up::Shown,
    /// What answering an approval from the keyboard goes by.
    approval_keys: approval_keys::ApprovalKeys,
    interactions: HashMap<RequestId, interaction::Card>,
    secret: Option<secret::Card>,
    /// Inline answers leave the follow-up composer available while a turn runs.
    async_answers: HashMap<String, Entity<Editor>>,
    /// By question, the inline answers of an earlier process, until the
    /// transcript shows their questions.
    kept_inline: HashMap<String, String>,
    /// The new-worktree form of an earlier process, until the session's
    /// facts allow one.
    kept_form: Option<launch::KeptForm>,
    /// Where each inline question stands, as the rows last showed it.
    async_states: HashMap<String, async_questions::AsyncState>,
    /// The inline question the digit keys answer, as the rows last showed it.
    async_keyed: Option<chasm_model::AsyncQuestion>,
    /// What the keys' hint and the focused answer field looked like when
    /// the rows were last drawn: the text field that has the keys, and the
    /// inline question whose field has focus.
    async_shown: (Option<&'static str>, Option<String>),
    /// Forms' open questions and own answers, until answered.
    forms: HashMap<RequestId, dock::Form>,
    /// The form question the composer answers, while it answers one: the
    /// editor shows its own answer, and the follow-up draft waits in
    /// [`Actions`] until the form closes.
    answering: Option<(RequestId, usize)>,
    /// The edit of a queued prompt the composer shows in place of the
    /// draft, which waits in [`Actions`] with its caret here.
    editing: Option<chasm_model::ActionId>,
    draft_caret: Option<std::ops::Range<usize>>,
    /// The prompts taken off the queue, by the `RemoveQueued` on its way.
    removing: HashMap<chasm_model::ActionId, (chasm_model::ActionId, String)>,
    /// Whether files dragged in from outside are over the chat, or over
    /// what its host shows with it (`over_host`), either of which then
    /// takes them into the composer as a drop on it does.
    drop_over: bool,
    drop_over_host: bool,
    /// The directory of the attachment store of the chat's server, once an
    /// answer needed it.
    server_store: Option<std::path::PathBuf>,
    /// The prompts' files here that were kept for another while
    /// ([`Self::keep_file`]).
    files_kept: HashSet<chasm_model::BlobId>,
    /// Where the follow-up's caret was as the composer took up answering.
    follow_up_caret: Option<std::ops::Range<usize>>,
    /// Counts the follow-ups put back as forms closed, each flashing as
    /// it returns.
    restored: usize,
    /// The model menu is open.
    model_menu: bool,
    /// The menu of the agents a blank session can start is open.
    agent_menu: bool,
    /// The popover of the header's wake-up mark is open.
    wakeup_menu: bool,
    /// The wake-up it opens for once the chat lists it.
    wakeup_menu_wanted: Option<String>,
    /// How removing status bar items from their cards went, by file.
    status_removals: HashMap<String, status_items::Removal>,
    /// The watches' setup cards and the header's watch popover.
    watches: watches::Watches,
    /// The agents started here, oldest first.
    started: Vec<started::Started>,
    /// The cards of the automations made here.
    automations: automations::Cards,
    mcp: mcp::Panel,
    /// The room a popover has in the window, as of the last frame.
    room: gpui::Pixels,
    /// When what the chat shows of its agent is from, as of this draw.
    as_of: crate::times::AsOf,
    /// Whether the pointer is on a header mark, which toggles the popover.
    wakeup_mark_hovered: bool,
    /// The wake-ups whose prompts the popover shows in full.
    wakeup_prompts_open: std::collections::HashSet<String>,
    /// The composer foot's room for its pills.
    foot_room: foot::Room,
    /// The mode or effort menu that is open.
    setting_menu: Option<settings::Setting>,
    confirm_speed: Option<String>,
    /// The composer's walk through earlier prompts.
    recall: recall::Recall,
    /// The request a prompt recalled now answers: the one the draft the
    /// walk started from would.
    recalled_for: Option<RequestId>,
    /// The composer's menu of commands or files.
    completing: composer::Completing,
    /// The drawer of stashed drafts is open.
    stash_open: bool,
    /// The pointer is over the Stash tab, which toggles the drawer.
    stash_tab_hovered: bool,
    /// The main conversation's latest reply, whose actions show under it
    /// if it ends its turn; an earlier reply's show in the same room while
    /// the pointer is on the reply (`reply_hovered`) or while the session
    /// forks from it (`forking`).
    latest_reply: Option<chasm_model::ItemId>,
    /// The row to scroll to once the rows are projected again.
    revealing: Option<RowKey>,
    /// The running command whose call a click on its row opened, until the
    /// pointer leaves the row: it shows no tooltip meanwhile.
    opened_task: Option<chasm_model::TaskId>,
    forking: Option<chasm_model::ItemId>,
    reply_hovered: Option<chasm_model::ItemId>,
    /// Tool outputs read in full where their previews were cut short.
    outputs: output::Outputs,
    /// Running calls that have printed something. The timer is gone once
    /// the collapsed card may show its tail.
    live_tails: HashMap<ItemId, Option<gpui::Task<()>>>,
    tool_images: tool_images::ToolImages,
    turn_changes: turn_changes::TurnChanges,
    /// The last copy a tool card's button made, while it says how it went.
    copy: Option<(output::CopyOf, output::Copying)>,
    copy_timer: Option<gpui::Task<()>>,
    /// When the button of a copy last began or stopped saying it copied.
    copy_edge: Option<(output::CopyOf, std::time::Instant)>,
    /// Answers a question once its key-picked option has shown.
    pick_timer: Option<gpui::Task<()>>,
    /// The task dock above the composer.
    tasks: tasks::TaskDock,
    /// Where the composer, or its preview, starts, as last painted: its
    /// top edge, across the chat's width.
    composer_edge: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// The first Esc of an Esc Esc, while the next one would open the
    /// rewind dock.
    esc: rewind_keys::EscPair,
    /// The rewind dock, while it is open in the composer's place.
    rewinding: Option<rewinding::Rewinding>,
    live: Held,
    /// The `Index`, for what [`Facts`] says of the session.
    index: Held,
    /// The `Workspace`, for the modes new sessions start in.
    workspace: Held,
    /// The mode menu's ask to make a mode the default, until answered.
    default_asked: Option<chasm_model::ActionId>,
    /// Harness, effort and mode choices chasmd hasn't answered, in the
    /// order made: shown over what the `Index` says until it answers.
    unanswered: Vec<(chasm_model::ActionId, settings::Choice)>,
    /// What each harness the never-run session can be set to starts with,
    /// as the `Index` last said, for a choice of it to show at once.
    start_defaults: HashMap<chasm_model::Harness, chasm_protocol::StartDefaults>,
    /// What a draft that goes to another machine starts with there.
    there: settings::There,
    /// The effort and mode the `Index` stopped naming once chasmd gave
    /// them to the agent, shown until the agent reports another.
    handed: settings::Handed,
    /// What the agent last reported of its effort and mode.
    reported: settings::Reported,
    /// The run that starts for the prompts in [`Self::sent`], from their
    /// send on.
    restart: Option<model::Restart>,
    /// chasmd is looking again at which harnesses can run, for the blank
    /// chat's Recheck.
    rechecking: bool,
    /// No agent could run here since the chat opened, and the session
    /// hasn't been given the first that can.
    awaits_agent: bool,
    /// The agent whose setup command was copied last.
    setup_copied: Option<chasm_model::Harness>,
    /// Whether the window was active when last told.
    window_was_active: bool,
    /// For a chat on a server, this computer's `Index`, for the agents
    /// used here.
    local_index: Option<(Entity<SyncHub>, Lease)>,
    /// `None` until the `Index` lists the session.
    facts: Option<Facts>,
    /// The lease on the main transcript.
    main: Held,
    model: ChatModel,
    /// What the list shows, row for row.
    rows: Vec<Row>,
    /// The prompts on their way that `rows` shows as user messages.
    sent: Vec<Pending>,
    /// Only steers awaiting pickup. A timer hides the clock until it fires.
    steer_clocks: HashMap<ItemId, Option<gpui::Task<()>>>,
    /// The watches' finding cards shown in the transcript.
    findings: findings::FindingLog,
    /// When the transcript's first loaded item was, while older ones
    /// remain to load: the cards shown begin there.
    findings_floor: Option<i64>,
    /// What `rows`' status row shows.
    status: Option<model::Status>,
    /// What `rows` holds prompts back for, besides `Live`.
    gate_shown: Gate,
    list: ListState,
    /// A topic or the user changed what the rows should be.
    dirty: bool,
    /// `Live`, the timeline, the pending prompts or the gate changed since
    /// the pending prompts were last reconciled with them.
    unreconciled: bool,
    markdown: MarkdownCache,
    /// How much of each streaming reply is let out.
    reveals: reveal::Reveals,
    #[cfg(any(test, feature = "test-support"))]
    reply_projections: usize,
    #[cfg(any(test, feature = "test-support"))]
    full_projections: usize,
    #[cfg(any(test, feature = "test-support"))]
    last_fade: Option<(f32, bool)>,
    /// When this frame is drawn, for the reveals.
    frame_at: Instant,
    #[cfg(any(test, feature = "test-support"))]
    reveal_clock: Option<Instant>,
    prompt_docs: markdown::PromptDocs,
    /// Edits drawn as diffs.
    diffs: diff::DiffCache,
    /// Per item whose status glyph this view saw while the item ran:
    /// whether it still runs, and when that last changed.
    glyphs: HashMap<chasm_model::ItemId, (bool, std::time::Instant)>,
    /// Per prompt this view saw go out, when it did. Prompts the view
    /// loads or opens on are never in it, so they draw at rest.
    landing: HashMap<chasm_model::ItemId, std::time::Instant>,
    /// When this view was made.
    opened: std::time::Instant,
    /// When the banner offer card first appeared in this view, for its
    /// rise-in animation.
    banner_offer_landed: Cell<Option<Instant>>,
    /// Whether the composer's button slot showed Stop when last drawn, and
    /// since when.
    swapped: std::cell::Cell<Option<(bool, std::time::Instant)>>,
    markup: Rc<MarkupStyle>,
    /// For the block of a message that is still streaming.
    markup_plain: Rc<MarkupStyle>,
    /// For a plan awaiting approval, whose web links open with the system.
    markup_plan: Rc<MarkupStyle>,
    /// The room the replies' tables have, which each list says before it
    /// draws a row, and how the user chose to see each.
    tables: chasm_markup_view::Tables,
    /// The same for the tables in prompts' bubbles.
    prompt_tables: chasm_markup_view::Tables,
    /// For prompts' bubbles.
    markup_prompt: Rc<MarkupStyle>,
    /// For thoughts, and for their block still streaming.
    markup_thought: Rc<MarkupStyle>,
    markup_thought_plain: Rc<MarkupStyle>,
    /// The workspace and optional source listing used by the markup styles.
    links_for: Option<file_links::LinkContext>,
    /// Asks for and reads the file of a server's that a click opens. A
    /// later click takes its place.
    opening: Option<gpui::Task<()>>,
    /// Opens the web links the chat draws; without it the system does.
    web_links: Option<chasm_markup_view::ExplicitLink>,
    /// The image files inline code and words of replies cite, as the
    /// markup styles link them.
    cited_images: Option<file_links::CitedImages>,
    /// The text zoom the markup styles and row heights are for.
    zoom: f32,
    /// Content's mono family the markup styles are for.
    mono: gpui::SharedString,
    /// The theme colour revision the markup styles and decorations are for.
    color_revision: style::ColorRevision,
    devices: device_call::Devices,
    /// Where each open tool card's wells are scrolled to.
    wells: HashMap<(RowKey, rows::Well), ScrollHandle>,
    /// The pasted texts of sent prompts shown under their chips, by the
    /// prompt's row and the attachment's index.
    pasted: HashMap<(RowKey, usize), Option<attachments::TextPreview>>,
    /// The parts of rows that open on their own shown open, by their rows.
    disclosed: HashSet<(RowKey, rows::Disclosure)>,
    /// The native subagent whose transcript the pane beside the lead's
    /// shows, while one is open.
    agent_open: Option<OpenAgent>,
    /// The agents dock shows only its header.
    agents_folded: bool,
    /// The subagent report items shown whole.
    reports_expanded: HashSet<ItemId>,
    /// What the agent pane keeps of its own between frames.
    agent_pane: subagent_pane::State,
    /// The composer's pasted texts as read for their tiles, by blob.
    draft_texts: HashMap<chasm_model::BlobId, attachments::TextPreview>,
    /// The composer's pasted text shown whole over the window, while one is.
    pasted_view: Option<pasted_view::PastedView>,
    /// The chips the draft lost or had replaced by a step of the
    /// composer's undo history, by that step's mark: undoing the step
    /// brings the chip back. Marks count up from 0.
    converted: HashMap<u64, composer::Converted>,
    /// The index of the composer's chip Backspace at the start of the
    /// text selected, which the next Backspace removes.
    picked_chip: Option<usize>,
    /// The prompt the user sent while the chat loaded, and how: it goes
    /// once chasmd takes actions.
    waiting_send: Option<(chasm_protocol::SendMode, String)>,
    /// Which well the current scroll gesture belongs to.
    latch: latch::Latch,
    /// The transcript's stretch past its ends.
    bounce: Rc<RefCell<Bounce>>,
    /// Growth at the end gliding into view.
    glide: Rc<RefCell<glide::Glide<RowKey>>>,
    /// Active turn-end fold animations.
    turn_fold: turn_fold::TurnFoldState,
    steps: steps::Steps,
    /// Its parts are still to come in for the first time.
    arriving: bool,
    /// A search's message on its way into view.
    sought: Option<found_message::Sought>,
    /// The row a jump just went to.
    landed: Option<found_message::Landed>,
    /// The transcript's selected text. Its paragraphs are keyed by row,
    /// so rows moving forget it.
    selection: Entity<TextSelection>,
    unsent_text: dock::UnsentText,
    /// The find bar, while open.
    find: Option<find::Find>,
    /// The search for the last command to copy, while it goes on.
    seek: Option<last_command::Seek>,
    /// The sent or replied image shown at full size, while one is.
    viewer: Option<viewer::Viewer>,
    /// The subagent whose gallery the open image viewer browses, or `None`
    /// for the lead's transcript.
    viewer_agent: Option<chasm_model::TaskId>,
    /// The draft image being marked up, and the marks of those that were.
    marking: markup::State,
    /// The tool call's output shown in a view of its own, while one is.
    output_view: Option<output_view::OutputView>,
    /// The minimap's prompts, and its preview or list of them.
    minimap: minimap::Minimap,
    /// The pill back to the transcript's end.
    follow: follow::Follow,
    away: away::Away,
    /// The scroll to the current match last done, by its request's
    /// serial, and how many frames the one after it has waited for its
    /// row to be laid out.
    reveal: Rc<Cell<(u64, u8)>>,
    /// The well the current match is in, to scroll it into the well's
    /// view before the transcript scrolls to it.
    reveal_well: Rc<RefCell<Option<ScrollHandle>>>,
    /// The rows in view as last painted.
    shown: Rc<Shown>,
    /// The button and menu that quote the selection into the draft.
    quote: quote::QuoteUi,
    link_menu: Option<message_link::LinkMenu>,
    /// Where the blank session starts, if not where it is.
    launch: launch::Launch,
    /// What the agents this one started wait on the user for.
    workers: Entity<workers::Workers>,
    /// Their strip was drawn with the last frame.
    workers_shown: bool,
    /// The goal sent from the draft and its text, until chasmd answers.
    goal_sent: Option<goal::Sent>,
}

/// A read-only chat was clicked: its host may make it the active one.
pub struct FocusRequested;

impl EventEmitter<FocusRequested> for ChatView {}

pub use commit_links::{CommitMenuRequested, OpenCommit};
pub use device_call::ShowOnDevice;
pub(crate) use file_links::local_document_links;
pub use file_links::{EditFile, OpenFile, OpenServerPage, ViewFile};
pub use file_links::{open_externally, opens_externally};
pub use file_mention::{MentionMenu, OpenMentioned};
pub use found_message::{FoundMessage, Goal};
pub use git_mention::{NoComposer, ReferInChat, Referred, ShowGitReference};
pub use kept::{AnswerStore, KeptAnswers};
pub use launch::{
    LocalDraftSwitched, OpenLeftWorktree, UseCurrentFilesRequested, WorktreeChosen, WorktreeStarted,
};
pub use message_link::TurnAt;
pub use message_link::{MessageLinkCopied, QuoteCopied};
pub use path_probe::PathProbe;
pub use queued_edit::QueuedRemoved;
pub use session_mention::ShowMentionedSession;
pub use side_chat::SideChatRequested;
pub use steps::DetailedSteps;
pub use subagent_pane::PaneWidth;
pub use turn_changes::OpenTurnChanges;
pub use worktree_mention::ShowMentionedWorktree;

/// The chat asks its host to open a terminal in `worktree` running
/// `command` in `cwd`, or a shell without one.
pub struct OpenCommand {
    pub worktree: chasm_protocol::WorktreeRef,
    pub cwd: String,
    pub command: Option<String>,
}

impl EventEmitter<OpenCommand> for ChatView {}

/// The chat asks its host to sign in to `harness`: `command`, its own
/// interactive sign-in, run in `cwd` in a popup over `worktree`, after
/// which chasmd checks again which harnesses can run.
pub struct SignIn {
    pub worktree: chasm_protocol::WorktreeRef,
    pub cwd: String,
    pub harness: chasm_model::Harness,
    pub command: String,
}

impl EventEmitter<SignIn> for ChatView {}

/// The chat asks its host to put `command`, which installs `harness`, in a
/// popup over `worktree` for the user to run, after which chasmd checks
/// again which harnesses can run.
pub struct InstallAgent {
    pub worktree: chasm_protocol::WorktreeRef,
    pub cwd: String,
    pub harness: chasm_model::Harness,
    pub command: String,
}

impl EventEmitter<InstallAgent> for ChatView {}

/// The chat asks its host to show another agent's session: the sender of
/// a prompt that came from that agent.
pub struct ShowSession(pub SessionId);

impl EventEmitter<ShowSession> for ChatView {}

/// The chat asks its host to show `session` at the place `prompt`, one of
/// this chat, came from: the command that sent it, or what it reports on.
pub struct ShowSending {
    pub session: SessionId,
    pub prompt: chasm_model::ActionId,
}

impl EventEmitter<ShowSending> for ChatView {}

/// The user tries the prompt of an automation's run again, which `text` is
/// without what Chasm told the agent around it. In a run that ended that
/// starts another ([`ChatView::retry`] goes on in this one).
pub struct TryRunAgain {
    pub text: String,
}

impl EventEmitter<TryRunAgain> for ChatView {}

/// The session's model as [`ChatView::model_name`] names it changed, for
/// a host that shows it outside the chat.
pub struct ModelChanged;

impl EventEmitter<ModelChanged> for ChatView {}

/// The turn [`ChatView::go_to_turn`] asked for isn't in the session; the
/// transcript stays where it was. 0 for one asked for by its prompt.
pub struct TurnMissing(pub u32);

impl EventEmitter<TurnMissing> for ChatView {}

/// The user asked to fork the session from its reply `at`.
pub struct ForkRequested {
    pub at: chasm_model::ItemId,
}

impl EventEmitter<ForkRequested> for ChatView {}

impl EventEmitter<crate::file_actions::FileMenuRequested> for ChatView {}
impl EventEmitter<crate::file_actions::ImageMenuRequested> for ChatView {}

/// How tall the transcript's fade above the composer is.
const FADE: gpui::Pixels = px(20.);

/// The subagent open in the pane, and the lease on its transcript's
/// scope, held while it is open.
struct OpenAgent {
    task: chasm_model::TaskId,
    scope: Held,
    /// What was last known of it: it stays named once its task and its
    /// items are no longer in view, as after the next run starts.
    last: Option<crate::subagents::Subagent>,
}

/// A held topic, and the view's observation of it.
struct Held {
    lease: Lease,
    _observe: Subscription,
}

struct Reply<'a> {
    id: &'a ItemId,
    text: &'a str,
    rev: ItemRev,
    status: ItemStatus,
}

impl<'a> Reply<'a> {
    fn new(row: &'a chasm_protocol::TimelineRow, outputs: &'a output::Outputs) -> Option<Self> {
        let ItemBody::AssistantText { text, .. } = &row.item.body else {
            return None;
        };
        let id = &row.item.id;
        let (text, preview) = outputs.reply_text(id, text, row.text_total);
        let mut rev = row.rev;
        if row.text_total.is_some() && preview.is_none() {
            // The whole text and its preview share a wire revision.
            rev.n |= 1 << 63;
        }
        Some(Self {
            id,
            text,
            rev,
            status: row.item.status,
        })
    }

    fn versions(
        &self,
        markdown: &mut MarkdownCache,
        reveals: Option<&mut reveal::Reveals>,
        shown: &reveal::Shown<'_>,
    ) -> Vec<u64> {
        let Self {
            id,
            text,
            rev,
            status,
        } = *self;
        // A reply being revealed changes without a new revision.
        let parsed = if shown.text.len() == text.len() && shown.status == status {
            markdown.get_rev(id, rev, text, status == ItemStatus::Streaming)
        } else {
            markdown.get(id, shown.text, shown.status == ItemStatus::Streaming)
        };
        if let Some(reveals) = reveals {
            reveals.parsed(id, shown.text, &parsed);
        }
        let status = shown.status;
        let streaming = status == ItemStatus::Streaming;
        let mut vers = parsed.vers.to_vec();
        if vers.is_empty() {
            vers.push(0);
        }
        // The caret or the note on a reply cut off goes under the last.
        if let Some(last) = vers.last_mut() {
            let mut h = DefaultHasher::new();
            (*last, streaming, status == ItemStatus::Interrupted).hash(&mut h);
            *last = h.finish();
        }
        vers
    }
}

impl ChatView {
    /// The room a reply's tables have in a transcript `pane` wide: the
    /// column's width, and the pane's between its gutters.
    fn table_room(pane: gpui::Pixels, window: &Window) -> Option<chasm_markup_view::TableRoom> {
        let rem = window.rem_size();
        let inside = pane - style::column::GUTTER.to_pixels(rem) * 2.;
        let column = inside.min(style::column::MAX_WIDTH.to_pixels(rem));
        (column > px(0.)).then_some(chasm_markup_view::TableRoom {
            column,
            pane: inside,
        })
    }

    /// Says that the rows drawn from now on have `room` for tables: a
    /// reply's all of it, a prompt's what its bubble leaves.
    fn set_table_room(&self, room: Option<chasm_markup_view::TableRoom>, window: &Window) {
        self.tables.set_room(room);
        self.prompt_tables.set_room(room.map(|room| {
            let column = rows::bubble_room(room.column, window.rem_size());
            chasm_markup_view::TableRoom {
                column,
                pane: column,
            }
        }));
    }

    /// A chat in `mode`. It leaves focus where it is.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        session: SessionId,
        mode: Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let host = crate::hosts::HostRegistry::global(cx).read(cx).local();
        Self::new_for_host(host, session, mode, window, cx)
    }

    /// A chat bound to `host` in `mode`. It retains `host`'s hub and actions
    /// even if focus later switches to another host.
    pub fn new_for_host(
        host: HostHandle,
        session: SessionId,
        mode: Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hub = host.hub().clone();
        let actions = host.actions().clone();
        if mode != Mode::ReadOnly {
            actions.update(cx, |a, _| a.rearm_seen(session));
        }
        cx.observe(&actions, |this, actions, cx| {
            let shown = actions.read(cx).chat_shown(this.session);
            if shown == this.actions_shown {
                return;
            }
            let ui_changed = shown.ui_differs(&this.actions_shown);
            let transcript_changed = shown.prompts != this.actions_shown.prompts
                || shown.busy != this.actions_shown.busy;
            // Prompts on their way show in the transcript, and are
            // reconciled with it.
            if shown.prompts != this.actions_shown.prompts {
                this.dirty = true;
                this.unreconciled = true;
            }
            // A reply's result settles the text typed for its request.
            if shown.busy != this.actions_shown.busy {
                this.unreconciled = true;
            }
            this.actions_shown = shown;
            this.recheck_attachments(cx);
            if !ui_changed
                && this.mode == Mode::Active
                && this.answering.is_none()
                && !this.handing_over()
                && this.editor.read(cx).text()
                    == actions
                        .read(cx)
                        .composing(this.session)
                        .map_or("", |d| d.text())
            {
                return;
            }
            this.unlock_if_let_go(cx);
            this.sync_editor(cx);
            if transcript_changed || this.rows.is_empty() {
                cx.notify();
            } else {
                this.notify_composer(cx);
            }
        })
        .detach();
        // Its spinners, shimmers and carets turn in the shell's layer.
        let scope = cx.entity_id();
        cx.on_release(move |_, cx| forget_spin_scope(scope, cx))
            .detach();
        // A chat closed while typed into saves its draft now, and drops any
        // open full-resolution lightbox bitmap from the GPU atlas.
        cx.on_release(|this, cx| {
            this.release_viewer(cx);
            this.release_markup(cx);
            if this.launching() {
                let session = this.session;
                (this.actions).update(cx, |a, cx| a.let_go_used(session, cx));
            }
            if this.mode == Mode::Active {
                let session = this.session;
                this.actions.update(cx, |a, cx| {
                    a.set_answerable(session, None);
                    a.flush(session, cx);
                });
            }
        })
        .detach();
        // Repainted when it can act again.
        cx.observe(&hub, |this, hub, cx| {
            if !hub.read(cx).state().connected() {
                this.interactions.clear();
                this.clear_secret(cx);
            } else {
                this.sync_secret(cx);
            }
            this.send_waiting(cx);
            this.seek_command(cx);
            cx.notify();
        })
        .detach();
        cx.subscribe(&hub, |this, _, acked: &crate::sync::Acked, cx| {
            this.default_acked(acked, cx);
            this.choice_acked(acked, cx);
            this.goal_acked(acked, cx);
            this.removal_acked(acked, cx);
        })
        .detach();
        if let Some(hosts) = crate::hosts::HostRegistry::try_global(cx) {
            cx.observe(&hosts, |this, _, cx| {
                if this.host_changed(cx) {
                    cx.notify();
                }
            })
            .detach();
        }
        if let Some(coord) = crate::remote_launch::RemoteLaunchCoordinator::try_global(cx) {
            cx.observe(&coord, |this, _, cx| {
                // Unlock the draft editor if a remote launch returned NeedsSetup or Canceled.
                let locked = this.composer_locked(cx);
                this.editor
                    .update(cx, |editor, cx| editor.set_read_only(locked, cx));
                this.revalidate_destination(cx);
                this.restore_worktree_form(cx);
                this.follow_destination(cx);
                cx.notify();
            })
            .detach();
        }
        cx.subscribe(&actions, |this, _, finished, cx| {
            this.launch_finished(finished, cx)
        })
        .detach();
        // Mentioned paths' chips show what the paths are once known.
        cx.observe_global::<file_mention::Kinds>(|_, cx| cx.notify())
            .detach();
        // The agent pane's width is every chat's.
        cx.observe_global::<PaneWidth>(|_, cx| cx.notify()).detach();
        cx.observe_global::<DetailedSteps>(Self::steps_setting_changed)
            .detach();
        cx.observe_global::<banner_offer::BannerOffer>(|_, cx| cx.notify())
            .detach();
        style::observe_theme_colors(cx).detach();
        let files = crate::files::FileIndex::global(cx);
        cx.observe(&files, |this, _, cx| {
            this.choices_changed(completion::Kind::Mention, cx)
        })
        .detach();
        // A path named in the transcript turned out a file, or one is gone.
        let probe = path_probe::PathProbe::global(cx);
        cx.observe(&probe, |this, _, cx| {
            this.list.remeasure();
            cx.notify();
        })
        .detach();
        // A hash in the transcript turned out a commit's, or one is gone.
        // Its text only changes colour, so the rows keep their heights.
        let commits = commit_links::CommitProbe::global(cx);
        cx.observe(&commits, |_, _, cx| cx.notify()).detach();
        if !hub.read(cx).host().is_local() {
            // An image of the server's that the transcript shows arrived.
            let files = crate::server_files::ServerFiles::global(cx);
            cx.observe(&files, |this, _, cx| {
                this.list.remeasure();
                cx.notify();
            })
            .detach();
        }
        // The start of a mentioned turn's prompt came, for its tooltip.
        let excerpts = session_mention::Excerpts::global(cx);
        cx.observe(&excerpts, |this, _, cx| {
            if chasm_model::may_mention_session(this.editor.read(cx).text()) {
                this.paint_mentions(cx);
            }
            cx.notify();
        })
        .detach();
        // Marked seen when the window becomes active, or shows, again.
        cx.observe_window_activation(window, |this, window, cx| this.window_changed(window, cx))
            .detach();
        cx.observe_window_visibility(window, |this, _, window, cx| {
            this.window_changed(window, cx)
        })
        .detach();
        cx.observe_keystrokes(Self::keystroke_seen).detach();
        let lease = hub.update(cx, |hub, cx| hub.acquire(Topic::Live { session }, cx));
        let live = Held {
            _observe: cx.observe(lease.cell(), |this, _, cx| this.live_changed(cx)),
            lease,
        };
        let lease = hub.update(cx, |hub, cx| hub.acquire(Topic::Index {}, cx));
        let index = Held {
            _observe: cx.observe(lease.cell(), |this, _, cx| this.index_changed(cx)),
            lease,
        };
        let lease = hub.update(cx, |hub, cx| hub.acquire(Topic::Workspace {}, cx));
        let workspace = Held {
            _observe: cx.observe(lease.cell(), |_, _, cx| cx.notify()),
            lease,
        };
        let local_index = (!hub.read(cx).host().is_local())
            .then(|| crate::hosts::HostRegistry::try_global(cx))
            .flatten()
            .map(|r| r.read(cx).local().hub().clone())
            .map(|local| {
                let lease = local.update(cx, |hub, cx| hub.acquire(Topic::Index {}, cx));
                (local, lease)
            });
        let editor = Self::new_editor(session, mode, &actions, window, cx);
        let typed_len = editor.read(cx).text().len();
        let main = Self::hold(&hub, timeline(session, ScopeId::Main {}), cx);
        let zoom = chasm_ui::theme::zoom(cx);
        let list = ListState::new(0, ListAlignment::Bottom, px(600.));
        list.set_follow_mode(FollowMode::Tail);
        let selection = cx.new(|cx| {
            let mut selection = TextSelection::new(cx);
            selection.set_scroller(Some(Scroller::List(list.clone())));
            selection
        });
        // Its highlight is painted from the selection, which changes
        // without the chat otherwise drawing again.
        cx.observe(&selection, |_, _, cx| cx.notify()).detach();
        quote::QuoteUi::watch(&selection, |chat| &mut chat.quote, cx);
        // What find found (`mark.fm`), and the match it is at (`.cur`).
        selection.update(cx, |s, _| {
            let (found, current) = chasm_ui::find_bar::found_colors();
            s.set_found_colors(found, current)
        });
        let approval_keys = approval_keys::ApprovalKeys::default();
        let seen_connection = hub.read(cx).state().connection();
        let workers = {
            let (hub, actions) = (hub.clone(), actions.clone());
            cx.new(|cx| workers::Workers::new(session, hub, actions, cx))
        };
        cx.subscribe(&workers, |_, _, _: &workers::Changed, cx| cx.notify())
            .detach();
        cx.subscribe(&workers, |_, _, show: &ShowSession, cx| {
            cx.emit(ShowSession(show.0));
        })
        .detach();
        cx.subscribe(&workers, |_, _, show: &ShowSending, cx| {
            cx.emit(ShowSending { ..*show });
        })
        .detach();
        let devices = device_call::Devices::follow(&hub, cx);
        let chat_entity = cx.entity();
        let transcript = cx.new(|cx| {
            let scope = cx.entity_id();
            cx.on_release(move |_, cx| forget_spin_scope(scope, cx))
                .detach();
            cx.observe(&chat_entity, |_, chat, cx| {
                let notify = chat.update(cx, |c, _| !std::mem::take(&mut c.composer_only_notify));
                if notify {
                    cx.notify();
                }
            })
            .detach();
            TranscriptView {
                chat: chat_entity.downgrade(),
            }
        });
        let mut view = Self {
            session,
            mode,
            archived: false,
            checkout_missing: false,
            offers_to_run: false,
            about: None,
            picked: Vec::new(),
            hub,
            actions_shown: actions.read(cx).chat_shown(session),
            actions,
            seen_connection,
            suppress_auto_seen: false,
            live_shown: None,
            provider_wait_timer: None,
            model_told: None,
            editor,
            transcript,
            composer_only_notify: false,
            #[cfg(any(test, feature = "test-support"))]
            transcript_renders: 0,
            picks: HashMap::new(),
            kept_inline: HashMap::new(),
            kept_form: None,
            denial_feedback: HashMap::new(),
            replied: HashMap::new(),
            answered: HashMap::new(),
            leaving: None,
            unsent_text: dock::UnsentText::new(&approval_keys.scroll, cx),
            approval_keys,
            request_shown: Default::default(),
            interactions: HashMap::new(),
            secret: None,
            async_answers: HashMap::new(),
            async_states: HashMap::new(),
            async_keyed: None,
            async_shown: (None, None),
            forms: HashMap::new(),
            answering: None,
            editing: None,
            draft_caret: None,
            removing: HashMap::new(),
            drop_over: false,
            drop_over_host: false,
            server_store: None,
            files_kept: HashSet::new(),
            follow_up_caret: None,
            restored: 0,
            model_menu: false,
            agent_menu: false,
            wakeup_menu: false,
            wakeup_menu_wanted: None,
            status_removals: HashMap::new(),
            watches: watches::Watches::default(),
            started: Vec::new(),
            automations: automations::Cards::default(),
            mcp: Default::default(),
            room: gpui::Pixels::MAX,
            as_of: Default::default(),
            wakeup_mark_hovered: false,
            wakeup_prompts_open: Default::default(),
            foot_room: foot::Room::default(),
            setting_menu: None,
            confirm_speed: None,
            recall: recall::Recall::default(),
            recalled_for: None,
            completing: composer::Completing::over(typed_len),
            stash_open: false,
            stash_tab_hovered: false,
            composer_edge: Rc::default(),
            esc: rewind_keys::EscPair::default(),
            rewinding: None,
            latest_reply: None,
            revealing: None,
            opened_task: None,
            forking: None,
            reply_hovered: None,
            outputs: output::Outputs::default(),
            live_tails: HashMap::new(),
            tool_images: tool_images::ToolImages::default(),
            turn_changes: turn_changes::TurnChanges::default(),
            copy: None,
            copy_timer: None,
            copy_edge: None,
            pick_timer: None,
            tasks: tasks::TaskDock::default(),
            live,
            index,
            workspace,
            default_asked: None,
            unanswered: Vec::new(),
            start_defaults: HashMap::new(),
            there: settings::There::default(),
            handed: settings::Handed::default(),
            reported: settings::Reported::default(),
            restart: None,
            rechecking: false,
            awaits_agent: false,
            setup_copied: None,
            window_was_active: window.is_window_active(),
            local_index,
            facts: None,
            main,
            model: ChatModel::default(),
            rows: Vec::new(),
            sent: Vec::new(),
            steer_clocks: HashMap::new(),
            findings: findings::FindingLog::default(),
            findings_floor: None,
            status: None,
            gate_shown: Gate::default(),
            list,
            dirty: true,
            unreconciled: true,
            markdown: MarkdownCache::default(),
            prompt_docs: markdown::PromptDocs::default(),
            diffs: diff::DiffCache::default(),
            glyphs: HashMap::new(),
            landing: HashMap::new(),
            opened: cx.background_executor().now(),
            banner_offer_landed: Cell::new(None),
            swapped: std::cell::Cell::new(None),
            markup: Rc::new(style::chat_markup(true, zoom)),
            markup_plain: Rc::new(style::chat_markup(false, zoom)),
            markup_plan: Rc::new(style::chat_markup(true, zoom)),
            tables: chasm_markup_view::Tables::default(),
            prompt_tables: chasm_markup_view::Tables::default(),
            reveals: reveal::Reveals::new(reveal::mode(cx)),
            #[cfg(any(test, feature = "test-support"))]
            reply_projections: 0,
            #[cfg(any(test, feature = "test-support"))]
            full_projections: 0,
            #[cfg(any(test, feature = "test-support"))]
            last_fade: None,
            frame_at: Instant::now(),
            #[cfg(any(test, feature = "test-support"))]
            reveal_clock: None,
            markup_prompt: Rc::new(style::prompt_markup(zoom)),
            markup_thought: Rc::new(style::thought_markup(true, zoom)),
            markup_thought_plain: Rc::new(style::thought_markup(false, zoom)),
            links_for: None,
            opening: None,
            web_links: None,
            cited_images: None,
            zoom,
            mono: style::code_mono(),
            color_revision: style::ColorRevision::current(cx),
            devices,
            wells: HashMap::new(),
            pasted: HashMap::new(),
            disclosed: HashSet::new(),
            agent_open: None,
            agents_folded: false,
            reports_expanded: HashSet::new(),
            agent_pane: subagent_pane::State::new(cx),
            draft_texts: HashMap::new(),
            pasted_view: None,
            converted: HashMap::new(),
            picked_chip: None,
            waiting_send: None,
            latch: latch::Latch::default(),
            bounce: Rc::default(),
            glide: Rc::new(RefCell::new(glide::Glide::new(!cx.is_test()))),
            turn_fold: turn_fold::TurnFoldState::new(cx),
            steps: steps::Steps::default(),
            arriving: true,
            sought: None,
            landed: None,
            selection,
            find: None,
            seek: None,
            viewer: None,
            viewer_agent: None,
            marking: markup::State::default(),
            output_view: None,
            minimap: minimap::Minimap::default(),
            follow: follow::Follow::default(),
            away: Default::default(),
            reveal: Rc::default(),
            reveal_well: Rc::default(),
            shown: Rc::default(),
            quote: quote::QuoteUi::default(),
            link_menu: None,
            launch: launch::Launch::default(),
            workers,
            workers_shown: false,
            goal_sent: None,
        };
        if let Some(kept) = kept::take_answers(session, cx) {
            view.restore_answers(kept, cx);
        }
        // A topic another view holds or that lingers already has its view.
        view.live_changed(cx);
        view.index_changed(cx);
        if view.composer_locked(cx) {
            view.editor
                .update(cx, |editor, cx| editor.set_read_only(true, cx));
        }
        view
    }

    /// Takes what the `Index` now says of the session; the chat draws
    /// again only if that changed.
    fn index_changed(&mut self, cx: &mut Context<Self>) {
        let facts = match self.hub.read(cx).view(&self.index.lease) {
            Some((View::Index(rows), _)) => Facts::of(rows, self.session),
            _ => None,
        };
        let facts = facts.map(|mut f| {
            if f.blank {
                for (harness, defaults) in std::mem::take(&mut f.defaults.others) {
                    self.start_defaults.insert(harness, defaults);
                }
                self.start_defaults.insert(f.harness, f.defaults.clone());
            }
            self.unanswered_over(&mut f);
            self.there.over(&mut f);
            f
        });
        if facts != self.facts {
            let harness = |f: &Option<Facts>| f.as_ref().map(|f| f.harness);
            let new_harness = harness(&facts) != harness(&self.facts);
            self.hand_over(facts.as_ref(), cx);
            let waited = self.waits_out_limit(cx);
            self.facts = facts;
            self.dirty |= waited != self.waits_out_limit(cx);
            self.sync_mcp(cx);
            self.choices_changed(completion::Kind::Mention, cx);
            if new_harness {
                self.commands_changed(cx);
            }
            cx.notify();
        }
        self.started_changed(cx);
        self.follow_setup(cx);
        // A session the draft mentions may have a new title or place.
        if chasm_model::may_mention_session(self.editor.read(cx).text()) {
            self.paint_mentions(cx);
        }
        self.tell_model(cx);
        self.restore_worktree_form(cx);
        self.follow_destination(cx);
        self.recheck_missing_env(cx);
    }

    /// The agent waits for its usage limit to reset and goes on by itself,
    /// which the line over the composer says.
    fn waits_out_limit(&self, cx: &App) -> bool {
        let limit = self.facts.as_ref().and_then(|f| f.limit);
        limit.is_some_and(|limit| limit.continues)
            && self.live_ref(cx).is_some_and(|l| {
                l.state.rate_limit_rejection.is_some() && l.state.provider_retry.is_none()
            })
    }

    /// Emits [`ModelChanged`] if the model's name changed since it last
    /// did.
    fn tell_model(&mut self, cx: &mut Context<Self>) {
        let now = self.model_name(cx);
        if now != self.model_told {
            self.model_told = now;
            cx.emit(ModelChanged);
        }
    }

    /// The session's `Live` view, if it arrived.
    fn live_snapshot(&self, cx: &App) -> Option<Box<LiveSnapshot>> {
        self.live_ref(cx).cloned().map(Box::new)
    }

    /// The prompt that goes out next of those waiting in the queue.
    pub fn next_queued(&self, cx: &App) -> Option<chasm_model::ActionId> {
        Some(self.live_ref(cx)?.queued.first()?.action)
    }

    /// The session's `Live` view, borrowed for rendering.
    fn live_ref<'a>(&self, cx: &'a App) -> Option<&'a LiveSnapshot> {
        match self.hub.read(cx).view(&self.live.lease)? {
            (View::Live(live), _) => live.as_deref(),
            _ => None,
        }
    }

    /// Follows a change in what a prompt can name.
    fn commands_changed(&mut self, cx: &mut Context<Self>) {
        self.choices_changed(completion::Kind::Command, cx);
        // A prompt that starts a skill says so under it.
        self.dirty = true;
    }

    fn prompt_commands<'a>(
        &self,
        cx: &'a App,
    ) -> impl Iterator<Item = &'a chasm_model::AgentCommand> + use<'a> {
        // Another harness's, while a change of harness is on its way.
        let reported = (self.live_ref(cx))
            .filter(|_| !self.harness_pending())
            .map_or(&[][..], LiveSnapshot::commands);
        // A skill named $compact remains a separate choice. Put the
        // native commands first so they win an exact tie.
        let native: &[_] = match self.harness() {
            chasm_model::Harness::Codex => &*completion::CODEX_COMMANDS,
            chasm_model::Harness::Agy => &*completion::AGY_COMMANDS,
            _ => &[],
        };
        native.iter().chain(completion::prompt_commands(reported))
    }

    /// Where the composer starts, as last painted: its top edge, across
    /// the chat's width.
    pub fn composer_edge(&self) -> Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>> {
        self.composer_edge.clone()
    }

    /// The composer's focus, while the chat is active; the rewind dock's
    /// while that is in the composer's place.
    pub fn composer_focus(&self, cx: &App) -> Option<gpui::FocusHandle> {
        (self.mode == Mode::Active).then(|| {
            self.rewind_focus(cx)
                .unwrap_or_else(|| self.editor.read(cx).focus_handle(cx))
        })
    }

    /// The composer's editor, for tests of what it draws.
    #[cfg(any(test, feature = "test-support"))]
    pub fn composer_editor(&self) -> &Entity<chasm_editor::Editor> {
        &self.editor
    }

    /// Inserts `text` at the composer's cursor, over its selection, as a
    /// paste would, and gives the composer focus. Nothing is sent; the
    /// draft is kept as any edit's is.
    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.clone();
        editor.update(cx, |editor, cx| editor.paste_text(text, window, cx));
        let focus = editor.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    /// Inserts a mention at the composer's cursor, as
    /// [`ChatView::insert_text`] inserts, a space on either side where
    /// the text would otherwise run into it.
    pub fn insert_mention(&mut self, mention: String, window: &mut Window, cx: &mut Context<Self>) {
        let mention = self.set_apart(mention, cx);
        self.insert_text(&mention, window, cx);
    }

    /// `mention` with the spaces it needs in place of the composer's
    /// selection.
    fn set_apart(&self, mut mention: String, cx: &App) -> String {
        let editor = self.editor.read(cx);
        let at = editor.selected_range();
        let text = editor.text();
        if (text[..at.start].chars().next_back()).is_some_and(|c| !c.is_whitespace()) {
            mention.insert(0, ' ');
        }
        // Typing goes on after a space, as after a chosen completion.
        if !text[at.end..].starts_with(char::is_whitespace) {
            mention.push(' ');
        }
        mention
    }

    /// The transcript, an inline answer, its find bar, its image viewer or
    /// its output view has focus, or the markup is open, which takes it.
    /// What takes the keys in the transcript, to scroll, find and copy.
    pub fn transcript_focus(&self, cx: &App) -> gpui::FocusHandle {
        self.selection.focus_handle(cx)
    }

    /// The text selected in the transcript, the agent pane or a prompt that
    /// wasn't sent, if it has focus.
    pub fn focused_text(&self, window: &Window, cx: &App) -> Option<String> {
        let selection = self.pressed_selection();
        (selection.focus_handle(cx).contains_focused(window, cx))
            .then(|| selection.read(cx).selected_text())
    }

    pub fn transcript_focused(&self, window: &Window, cx: &App) -> bool {
        self.selection.focus_handle(cx).contains_focused(window, cx)
            || self.agent_pane_focused(window, cx)
            || (self.unsent_text.selection.focus_handle(cx)).contains_focused(window, cx)
            || self.find_focused(window, cx)
            || self.viewer_focused(window)
            || self.output_focused(window, cx)
            || self.pasted_focused(window, cx)
            || self.marking.open.is_some()
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether files dropped on the chat go into its composer: only while
    /// it is typed into and shows one.
    fn takes_drops(&self) -> bool {
        self.mode == Mode::Active
            && !self.archived
            && (!self.checkout_missing || self.answering.is_some())
    }

    /// Whether this chat belongs to a remote server host.
    pub(super) fn is_remote(&self, cx: &App) -> bool {
        !self.hub.read(cx).host().is_local()
    }

    /// The owning host of this chat.
    pub(super) fn host_id(&self, cx: &App) -> crate::hosts::HostId {
        self.hub.read(cx).host().clone()
    }

    /// Whether prompt attachment `a` can be shown
    /// ([`attachments::is_here`]).
    fn has_file(&self, a: &chasm_model::Attachment, cx: &App) -> bool {
        attachments::is_here(self.hub.read(cx).host(), a, cx)
    }

    /// Opens the video `a` in its app, or shows another file in its folder.
    /// Of one copied to a server that is the file it was copied from, and
    /// says so if this machine doesn't have that as it was.
    pub(super) fn open_file(&mut self, a: &chasm_model::Attachment, cx: &mut Context<Self>) {
        let Some(path) = a.origin().or(a.path()).map(std::path::Path::new) else {
            return;
        };
        if self.is_remote(cx) && !attachments::origin_is_here(a) {
            let text = format!("{} isn't on this machine any more.", a.label());
            let session = self.session;
            self.actions
                .update(cx, |a, cx| a.set_notice(session, text, cx));
            return;
        }
        attachments::video::open(path, cx);
    }

    /// Marks this machine's copy of `a`, of a prompt on a server, used now,
    /// once per chat view. The chasmd here knows of no prompt that names
    /// it, and deletes one long unused.
    fn keep_file(&mut self, a: &chasm_model::Attachment, cx: &App) {
        if !self.is_remote(cx) || !self.has_file(a, cx) {
            return;
        }
        if let (Some(blob), Some(paths)) = (a.blob(), attachments::paths(cx))
            && self.files_kept.insert(blob.clone())
        {
            let blob = blob.clone();
            cx.background_spawn(async move {
                chasm_core::attachments::refresh(&paths, blob.as_str());
            })
            .detach();
        }
    }

    /// Takes files dropped on the chat or beside it into the composer, as
    /// a drop on the composer would; a chat that takes no drops ignores
    /// them.
    pub fn drop_files(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        (self.drop_over, self.drop_over_host) = (false, false);
        cx.notify();
        if self.takes_drops() {
            let intakes = attachments::dropped(paths.paths(), self.is_remote(cx));
            self.take_in(intakes, window, cx);
        }
    }

    /// The host says whether files dragged in are over what it shows with
    /// the chat, such as its header.
    pub fn drag_over_host(&mut self, over: bool, cx: &mut Context<Self>) {
        if over != self.drop_over_host {
            self.drop_over_host = over;
            cx.notify();
        }
    }

    /// How opaque the conversation is drawn: in a pane other than the
    /// selected one it recedes, as other panes' terminals do.
    fn opacity(&self, cx: &App) -> f32 {
        if self.message_hidden() {
            return 0.;
        }
        crate::style::InactivePaneOpacity::of(self.mode == Mode::ReadOnly, cx)
    }

    /// Changes what the chat lets the user do. The transcript stays as it
    /// is; a composer that stops being typed into has its draft saved now.
    pub fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.esc.reset();
        if self.mode.flushes_to(mode) {
            let session = self.session;
            self.actions.update(cx, |a, cx| a.flush(session, cx));
        }
        // Only the chat that takes input chooses where to rewind to.
        if mode == Mode::ReadOnly {
            self.leave_transcript(cx);
            self.fold_held_on_leave();
            self.dismiss_new();
            self.end_rewind(false, cx);
            let session = self.session;
            (self.actions).update(cx, |a, _| a.set_answerable(session, None));
        }
        if self.mode == Mode::ReadOnly {
            self.sync_editor(cx);
            let session = self.session;
            self.actions.update(cx, |a, _| a.rearm_seen(session));
        }
        self.mode = mode;
        self.sync_mcp(cx);
        self.dirty |= !self.async_answers.is_empty();
        // A key's pick answers only in the chat it was made in.
        self.pick_timer = None;
        self.quote.close();
        // The hover listeners are drawn only while the chat is active, so
        // a pointer that left meanwhile would never clear these.
        self.reply_hovered = None;
        let locked = self.composer_locked(cx);
        self.editor
            .update(cx, |editor, cx| editor.set_read_only(locked, cx));
        self.complete(true, cx);
        self.restore_worktree_form(cx);
        self.recheck_missing_env(cx);
        self.follow_setup(cx);
        cx.notify();
    }

    fn live_changed(&mut self, cx: &mut Context<Self>) {
        self.sync_mcp(cx);
        self.unreconciled = true;
        self.remember_open_agent(cx);
        let live = self.live_snapshot(cx).map(|mut live| {
            let session = self.session;
            self.actions.update(cx, |a, cx| {
                a.live_draft(session, &live.draft, cx);
                a.live_edit(session, live.edit.as_ref(), &live.queued, cx);
            });
            // The composer follows what is written in `Actions`.
            let blank = chasm_protocol::Draft {
                attachments: Vec::new(),
                rev: chasm_protocol::DraftRev(0),
                text: String::new(),
            };
            if let Some(edit) = &mut live.edit {
                edit.draft = blank.clone();
            }
            live.draft = blank;
            *live
        });
        // Emptied, by this client or another, the drawer is shut for good.
        if live.as_ref().is_none_or(|l| l.stash.is_empty()) {
            self.stash_open = false;
        }
        match &live {
            Some(live) => self.wakeups_changed(&live.wakeups),
            None => self.wakeup_menu = false,
        }
        match &live {
            Some(live) => self.reported.note(&live.state),
            None => self.reported = settings::Reported::default(),
        }
        // The dock and composer follow the rest of `Live`.
        if self.live_shown != live {
            fn commands(l: &LiveSnapshot) -> (&[chasm_model::AgentCommand], bool) {
                (l.commands(), l.commands_pending())
            }
            let new_commands =
                self.live_shown.as_ref().map(commands) != live.as_ref().map(commands);
            // A turn's end lists the files it edited, and the transcript
            // ends in the prompts on their way and what the turn does.
            let tail = |l: &LiveSnapshot| {
                (
                    l.state.turn.clone(),
                    l.state.last_turn,
                    l.state.last_turn_end.clone(),
                    l.state.open_requests.is_empty(),
                    (l.state.open_requests.iter())
                        .any(|r| matches!(r.req, Request::Unsupported { .. })),
                    l.state.run.clone(),
                    l.queued.clone(),
                    l.edit.as_ref().map(|e| (e.prompt, e.holds)),
                    l.outbox.clone(),
                    l.resume_blocked.clone(),
                    l.ci_notices.clone(),
                )
            };
            // Finding cards show in the transcript, with Stop watch while
            // their watch runs.
            fn cards(l: &LiveSnapshot) -> (&[chasm_protocol::WatchFinding], bool) {
                (&l.findings, l.findings_older)
            }
            // A running watch has a card, and its finding cards offer Stop:
            // what a check changes, its times and counts, changes no row.
            fn watch_states(
                l: &LiveSnapshot,
            ) -> Vec<(&chasm_protocol::WatchId, &chasm_protocol::WatchState)> {
                l.watches.iter().map(|w| (&w.id, &w.state)).collect()
            }
            let new_cards = self.live_shown.as_ref().map(cards) != live.as_ref().map(cards);
            let new_watches =
                self.live_shown.as_ref().map(watch_states) != live.as_ref().map(watch_states);
            let new_automations = self.live_shown.as_ref().map(|l| &l.automations)
                != live.as_ref().map(|l| &l.automations);
            let new_turn = new_cards
                || new_watches
                || new_automations
                || self.live_shown.as_ref().map(tail) != live.as_ref().map(tail);
            if self.live_shown.as_ref().map(|l| &l.state.pending_steers)
                != live.as_ref().map(|l| &l.state.pending_steers)
            {
                self.sync_steer_clocks(live.as_ref().map_or(&[], |l| &l.state.pending_steers), cx);
            }
            if new_cards && let Some(l) = &live {
                self.findings.apply_live(&l.findings, l.findings_older);
            }
            self.live_shown = live;
            if new_commands {
                self.commands_changed(cx);
            }
            if new_watches {
                self.watches_changed(cx);
            }
            if new_automations {
                cx.emit(automations::FromCard::Listed);
            }
            if new_turn {
                self.dirty = true;
            }
            cx.notify();
        }
        self.tell_model(cx);
    }

    fn sync_steer_clocks(&mut self, pending: &[chasm_model::PendingSteer], cx: &mut Context<Self>) {
        let mut previous = std::mem::take(&mut self.steer_clocks);
        for steer in pending {
            let id = ItemId::for_action(steer.action);
            let timer = previous.remove(&id).unwrap_or_else(|| {
                let elapsed = crate::times::now_ms().saturating_sub(steer.since_ms).max(0);
                let delay = 250 - elapsed;
                if delay <= 0 {
                    return None;
                }
                let wait = cx
                    .background_executor()
                    .timer(std::time::Duration::from_millis(delay as u64));
                let id = id.clone();
                Some(cx.spawn(async move |this, cx| {
                    wait.await;
                    this.update(cx, |chat, cx| {
                        if let Some(timer) = chat.steer_clocks.get_mut(&id) {
                            *timer = None;
                            cx.notify();
                        }
                    })
                    .ok();
                }))
            });
            self.steer_clocks.insert(id, timer);
        }
    }

    /// Drops the pending prompts `Live` and the transcript have taken over,
    /// once something they depend on changed.
    fn reconcile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.unreconciled) {
            return;
        }
        let Some(live) = self.live_snapshot(cx) else {
            return;
        };
        self.prune_requests(&live.state.open_requests, window, cx);
        let session = self.session;
        let gate = self.gate();
        let hub = self.hub.clone();
        let actions = self.actions.clone();
        let followed = self
            .actions
            .read(cx)
            .prompts
            .all(session)
            .last()
            .map(|p| p.id);
        actions.update(cx, |a, cx| {
            let view = self.view(hub.read(cx), &ScopeId::Main {});
            a.prompts.reconcile(session, &live, gate, |id, sent_ms| {
                let Some(view) = view else {
                    return Echo::Missing;
                };
                if let Some(row) = view.get(&ItemId::for_action(id)) {
                    return Echo::Shown(row.item.turn);
                }
                let first = view.rows.values().next();
                match view.older.is_some() && first.is_some_and(|r| r.item.at_ms > sent_ms) {
                    true => Echo::Unloaded,
                    false => Echo::Missing,
                }
            });
            // One taken up from the queue has the agent at work.
            let last = a.prompts.all(session).last().map(|p| p.id);
            if last.is_some() && last != followed {
                cx.notify();
            }
        });
        // Shown as it now is, not drawn again for what this changed, but
        // projected again if the prompts changed.
        let shown = self.actions.read(cx).chat_shown(session);
        if shown.prompts != self.actions_shown.prompts {
            self.dirty = true;
        }
        self.actions_shown = shown;
    }

    /// Clears remote reconnect read-ack suppression after explicit user
    /// navigation or interaction.
    pub fn allow_mark_seen(&mut self) {
        self.suppress_auto_seen = false;
    }

    /// Whether a turn that ends now is marked seen, with the window key.
    pub fn marks_seen(&self, cx: &App) -> bool {
        let hub = self.hub.read(cx);
        self.mode == Mode::Active
            && (hub.host().is_local()
                || !self.suppress_auto_seen && hub.state().connection() == self.seen_connection)
    }

    /// Marks the session seen once its latest turn is over while the chat
    /// is active in the key window.
    fn mark_seen(&mut self, window: &Window, cx: &mut Context<Self>) {
        let (is_remote, conn) = {
            let hub = self.hub.read(cx);
            (!hub.host().is_local(), hub.state().connection())
        };
        if conn != self.seen_connection {
            if is_remote && conn > self.seen_connection {
                self.suppress_auto_seen = true;
            }
            self.seen_connection = conn;
        }
        if is_remote && self.suppress_auto_seen {
            return;
        }
        let key = window.is_window_active() && window.is_visible();
        let seen = (self.live_ref(cx))
            .and_then(|l| self.mode.seen_turn(key, &l.state.turn, l.state.last_turn));
        let session = self.session;
        if let Some(turn) = seen {
            self.actions
                .update(cx, |a, cx| a.mark_seen(session, turn, cx));
        }
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    fn hold(hub: &Entity<SyncHub>, topic: Topic, cx: &mut Context<Self>) -> Held {
        let lease = hub.update(cx, |hub, cx| hub.acquire(topic, cx));
        // A prompt the transcript now echoes is reconciled away.
        let observe = cx.subscribe(lease.cell(), |this, _, change, cx| {
            this.remember_open_agent(cx);
            this.seek_command(cx);
            if change
                .appended
                .as_ref()
                .is_some_and(|id| this.reveals.appended(id))
            {
                cx.notify();
            } else {
                this.unreconciled = true;
                this.invalidate(cx);
            }
        });
        Held {
            lease,
            _observe: observe,
        }
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        cx.notify();
    }

    /// Opens the main transcript's tool call `item`, and the run it is
    /// in, and scrolls to it.
    pub(super) fn reveal_item(&mut self, item: &chasm_model::ItemId, cx: &mut Context<Self>) {
        let own = RowKey::Item(ScopeId::Main {}, item.clone());
        if self.model.detailed() && self.rows.iter().any(|r| r.key == own) {
            if !self.model.is_open(&own) {
                self.toggle(own.clone(), cx);
            }
            self.revealing = Some(own);
            self.invalidate(cx);
            return;
        }
        let Some(run) = (self.rows.iter()).find(|r| {
            matches!(
                r.key,
                RowKey::Run(ScopeId::Main {}, _) | RowKey::Live(ScopeId::Main {}, _)
            ) && r.members.contains(item)
        }) else {
            return;
        };
        // A live row's call opens in place, on the live row.
        let live = matches!(run.key, RowKey::Live(..));
        let alone = run.members.len() == 1 && !run.held && run.fold.is_none();
        let run_key = run.key.clone();
        let item_key = RowKey::Item(ScopeId::Main {}, item.clone());
        if !live && !self.model.is_open(&run_key) {
            self.toggle(run_key.clone(), cx);
        }
        // So does the row of reads and searches it is among, if any.
        self.model.reveal(item.clone());
        if !alone && !self.model.is_open(&item_key) {
            self.toggle(item_key.clone(), cx);
        }
        self.revealing = Some(if alone || live { run_key } else { item_key });
        self.invalidate(cx);
    }

    /// Whether [`Self::reveal_item`] finds the main transcript's call `item`.
    pub(super) fn shows_call(&self, item: &chasm_model::ItemId) -> bool {
        self.rows.iter().any(|r| match &r.key {
            RowKey::Run(ScopeId::Main {}, _) | RowKey::Live(ScopeId::Main {}, _) => {
                r.members.contains(item)
            }
            RowKey::Item(ScopeId::Main {}, id) => self.model.detailed() && id == item,
            _ => false,
        })
    }

    /// Opens or closes a row's details.
    fn toggle(&mut self, key: RowKey, cx: &mut Context<Self>) {
        self.turn_fold.clear_key(&key);
        // A card opened again starts where a new one does.
        self.wells.retain(|(k, _), _| *k != key);
        // A row drawn shorter leaves no paragraphs behind to select.
        if let Some(ix) = self.rows.iter().position(|row| row.key == key) {
            self.selection
                .update(cx, |s, _| s.forget_body(ix * 2..ix * 2 + 2));
        }
        self.model.toggle(key);
        self.invalidate(cx);
    }

    /// Opens or closes pasted text `i` of the prompt on row `key`.
    pub(super) fn toggle_pasted(&mut self, key: RowKey, i: usize, cx: &mut Context<Self>) {
        let which = (key.clone(), i);
        self.wells
            .retain(|(k, w), _| !(*k == key && *w == rows::Well::Pasted(i)));
        if self.pasted.remove(&which).is_none() {
            self.pasted.insert(which, None);
        }
        if let Some(ix) = self.rows.iter().position(|row| row.key == key) {
            self.selection
                .update(cx, |s, _| s.forget_body(ix * 2..ix * 2 + 2));
            self.list.remeasure_items(ix..ix + 1);
        }
        // Find searches the pasted texts that are open.
        self.refresh_find(cx);
        cx.notify();
    }

    /// Opens or closes part `part` of row `key`.
    fn toggle_disclosure(&mut self, key: RowKey, part: rows::Disclosure, cx: &mut Context<Self>) {
        let which = (key.clone(), part);
        self.wells
            .retain(|(k, w), _| !(*k == key && Some(*w) == part.well()));
        if !self.disclosed.remove(&which) {
            self.disclosed.insert(which);
        }
        if let Some(ix) = self.rows.iter().position(|row| row.key == key) {
            self.selection
                .update(cx, |s, _| s.forget_body(ix * 2..ix * 2 + 2));
            self.list.remeasure_items(ix..ix + 1);
        }
        cx.notify();
    }

    /// Opens subagent `task`'s transcript in the pane beside the lead's,
    /// holding its scope while it shows; the one open before closes and
    /// lets go of its scope. Opening the one open changes nothing. An
    /// agent whose tab was closed gets it back.
    pub fn open_subagent(&mut self, task: chasm_model::TaskId, cx: &mut Context<Self>) {
        self.agent_pane.reopened(&task);
        if self
            .agent_open
            .as_ref()
            .is_some_and(|open| open.task == task)
        {
            return;
        }
        let topic = timeline(self.session, ScopeId::Agent { task: task.clone() });
        let scope = Self::hold_quietly(&self.hub, topic, cx);
        self.agent_pane.opened();
        let last = self.find_subagent(&task, cx);
        self.agent_open = Some(OpenAgent {
            task: task.clone(),
            scope,
            last,
        });
        cx.notify();
    }

    /// Closes the agent pane, letting go of its subagent's scope, and
    /// gives the composer of an active chat focus back.
    pub fn close_subagent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_open.take().is_none() {
            return;
        }
        self.agent_pane.invalidate();
        if self.mode == Mode::Active {
            self.focus_composer(window, cx);
        }
        cx.notify();
    }

    /// The subagent open in the pane.
    pub fn subagent_open(&self) -> Option<&chasm_model::TaskId> {
        self.agent_open.as_ref().map(|open| &open.task)
    }

    /// Holds `topic` for the pane: a change to it projects the pane's
    /// rows anew, not the lead's.
    fn hold_quietly(hub: &Entity<SyncHub>, topic: Topic, cx: &mut Context<Self>) -> Held {
        let lease = hub.update(cx, |hub, cx| hub.acquire(topic, cx));
        let observe = cx.subscribe(lease.cell(), |this, _, _, cx| {
            this.agent_pane.invalidate();
            cx.notify();
        });
        Held {
            lease,
            _observe: observe,
        }
    }

    /// The lease on `scope`: the transcript's, or the agent pane's.
    fn held(&self, scope: &ScopeId) -> Option<&Held> {
        match scope {
            ScopeId::Main {} => Some(&self.main),
            ScopeId::Agent { task } => (self.agent_open.as_ref())
                .filter(|open| open.task == *task)
                .map(|open| &open.scope),
        }
    }

    /// The open subagent's own transcript, as far as it is loaded.
    pub(super) fn agent_scope<'a>(&self, cx: &'a App) -> Option<&'a TimelineView> {
        timeline_view(self.hub.read(cx), &self.agent_open.as_ref()?.scope)
    }

    /// The open subagent as what is in view says now, else as it was last
    /// known.
    pub(super) fn open_agent(&self, cx: &App) -> Option<crate::subagents::Subagent> {
        let open = self.agent_open.as_ref()?;
        self.find_subagent(&open.task, cx)
            .or_else(|| open.last.clone())
    }

    /// Notes what is known of the open subagent now, for when its task
    /// and items are gone from view; called as the live state and the
    /// held timelines change, whether or not the chat draws.
    fn remember_open_agent(&mut self, cx: &App) {
        let Some(task) = self.subagent_open().cloned() else {
            return;
        };
        if let Some(now) = self.find_subagent(&task, cx)
            && let Some(open) = &mut self.agent_open
        {
            // The pane draws an ended agent's open calls as cut off.
            if open.last.as_ref().map(crate::subagents::Subagent::is_live) != Some(now.is_live()) {
                self.agent_pane.invalidate();
            }
            open.last = Some(now);
        }
    }

    /// The main timeline's loaded rows.
    pub(super) fn main_rows<'a>(
        &self,
        cx: &'a App,
    ) -> impl Iterator<Item = &'a chasm_protocol::TimelineRow> {
        (self.view(self.hub.read(cx), &ScopeId::Main {}))
            .into_iter()
            .flat_map(|v| v.rows.values())
    }

    /// The session's subagents, as far as its live state and the loaded
    /// rows tell ([`crate::subagents::subagents`]).
    pub(super) fn session_subagents(&self, cx: &App) -> Vec<crate::subagents::Subagent> {
        let live = self.live_ref(cx).map(|l| &l.state);
        let mut all = crate::subagents::subagents(live, self.main_rows(cx));
        all.iter_mut().for_each(|a| self.own_harness(a, cx));
        all
    }

    /// `agent` as this session's harness tells it: its model named as the
    /// harness names models, with no transcript to open where the harness
    /// keeps none of a subagent's, and starting up until its first step
    /// where the harness reports steps (only once the session's harness is
    /// known).
    fn own_harness(&self, agent: &mut crate::subagents::Subagent, cx: &App) {
        agent.name_model(self.harness(), self.display_models(cx));
        agent.openable &= self.harness().caps().subagent_items;
        let tells_steps = (self.facts.as_ref()).is_some_and(|f| f.harness.tells_steps());
        agent.settle_starting(tells_steps);
    }

    /// Subagent `task` of the session, if anything in view tells of it.
    pub(super) fn find_subagent(
        &self,
        task: &chasm_model::TaskId,
        cx: &App,
    ) -> Option<crate::subagents::Subagent> {
        let live = self.live_ref(cx).map(|l| &l.state);
        let mut agent = crate::subagents::find(live, self.main_rows(cx), task)?;
        self.own_harness(&mut agent, cx);
        Some(agent)
    }

    /// The subagent launch item `item` started, for its card.
    pub(super) fn launched_subagent(
        &self,
        item: &chasm_model::Item,
        cx: &App,
    ) -> Option<crate::subagents::Subagent> {
        let live = self.live_ref(cx).map(|l| &l.state);
        let mut agent = crate::subagents::of_launch(item, live, self.main_rows(cx))?;
        self.own_harness(&mut agent, cx);
        Some(agent)
    }

    /// What the session is doing counting its subagents, for the pane's
    /// header; `None` while no subagent works, when it reads as before.
    pub fn subagent_status(&self, cx: &App) -> Option<crate::subagents::Status> {
        let live = self.live_ref(cx)?;
        let lead = self.lead_name(cx);
        crate::subagents::Crew::of_live(&live.state, &lead, self.harness())
            .named_in(self.harness(), self.display_models(cx))
            .status()
    }

    /// Whether subagent `task` can be stopped from here now: the chat
    /// takes input, chasmd takes actions and no request it can't answer
    /// holds the session, the agent is shown at work, and no stop of it
    /// is on its way.
    pub(super) fn can_stop_subagent(&self, task: &chasm_model::TaskId, cx: &App) -> bool {
        self.stop_subagent_action(task, cx).is_some()
    }

    /// The action that stops subagent `task`, where [`Self::can_stop_subagent`]
    /// holds.
    fn stop_subagent_action(
        &self,
        task: &chasm_model::TaskId,
        cx: &App,
    ) -> Option<chasm_protocol::Action> {
        let live = self.live_ref(cx)?;
        let unsupported =
            (live.state.open_requests.iter()).any(|r| matches!(r.req, Request::Unsupported { .. }));
        let allowed = self.mode == Mode::Active
            && !unsupported
            && self.hub.read(cx).state().can_act()
            && !crate::subagents::stopping(self.actions.read(cx), self.session, task)
            && self.find_subagent(task, cx).is_some_and(|a| a.is_live());
        allowed
            .then(|| crate::subagents::stop_action(self.session, self.harness(), &live.state, task))
            .flatten()
    }

    /// Stops subagent `task`, as its run and task stand when asked, where
    /// [`Self::can_stop_subagent`] allows it.
    pub(super) fn stop_subagent(&mut self, task: &chasm_model::TaskId, cx: &mut Context<Self>) {
        let Some(action) = self.stop_subagent_action(task, cx) else {
            return;
        };
        let actions = self.actions.clone();
        if crate::subagents::dispatch_stop(&actions, self.session, task, action, cx) {
            cx.notify();
        }
    }

    /// The agents dock shows only its header.
    pub(super) fn agents_folded(&self) -> bool {
        self.agents_folded
    }

    pub(super) fn toggle_agents_folded(&mut self, cx: &mut Context<Self>) {
        self.agents_folded = !self.agents_folded;
        cx.notify();
    }

    /// Report item `report` is shown whole.
    pub(super) fn report_expanded(&self, report: &ItemId) -> bool {
        self.reports_expanded.contains(report)
    }

    /// Shows report item `report` whole, or no longer.
    pub(super) fn toggle_report(&mut self, report: &ItemId, cx: &mut Context<Self>) {
        if !self.reports_expanded.remove(report) {
            self.reports_expanded.insert(report.clone());
        }
        let shows = |row: &Row| match &row.key {
            RowKey::Item(_, id) => id == report || row.members.contains(report),
            _ => row.members.contains(report),
        };
        if let Some(ix) = self.rows.iter().position(shows) {
            self.selection
                .update(cx, |s, _| s.forget_body(ix * 2..ix * 2 + 2));
            self.list.remeasure_items(ix..ix + 1);
        }
        cx.notify();
    }

    /// Shows the session forking from reply `at`, or no longer forking.
    pub fn set_forking(&mut self, at: Option<chasm_model::ItemId>, cx: &mut Context<Self>) {
        if self.forking != at {
            self.forking = at;
            cx.notify();
        }
    }

    /// The main conversation's latest reply.
    fn find_latest_reply(&self, cx: &App) -> Option<chasm_model::ItemId> {
        let view = self.view(self.hub.read(cx), &ScopeId::Main {})?;
        (view.rows.values().rev())
            .find(|r| matches!(r.item.body, ItemBody::AssistantText { .. }) && !model::is_blank(r))
            .map(|r| r.item.id.clone())
    }

    fn view<'a>(&self, hub: &'a SyncHub, scope: &ScopeId) -> Option<&'a TimelineView> {
        timeline_view(hub, self.held(scope)?)
    }

    fn apply_patch(
        &mut self,
        patch: model::Patch,
        new_rows: Option<&[Row]>,
        cx: &mut Context<Self>,
    ) {
        let old_len = self.rows.len();
        // Selection keys follow row indexes: rows that move keep their
        // selection via `move_keys`; rows that disappear clear it.
        let text_len = match self.rows.last() {
            Some(Row {
                key: RowKey::Status,
                ..
            }) => old_len - 1,
            _ => old_len,
        };
        let structural = patch
            .splices
            .iter()
            .any(|s| s.count < s.old.len() || (s.count != s.old.len() && s.old.end < text_len));
        if structural {
            if let Some(new_rows) = new_rows
                && self.selection.read(cx).range().is_some()
            {
                let new_index: HashMap<&RowKey, usize> = new_rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| (&r.key, i))
                    .collect();
                let map: HashMap<usize, usize> = self
                    .rows
                    .iter()
                    .enumerate()
                    .filter_map(|(oi, r)| Some((oi, *new_index.get(&r.key)?)))
                    .collect();
                self.selection.update(cx, |s, cx| {
                    s.move_keys(
                        |(body, para)| {
                            let new_ix = *map.get(&(body / 2))?;
                            Some((new_ix * 2 + (body % 2), para))
                        },
                        cx,
                    );
                });
            } else {
                self.selection.update(cx, |s, cx| s.reset(cx));
            }
        }
        for splice in &patch.splices {
            self.list.splice(splice.old.clone(), splice.count);
        }
        for range in &patch.remeasure {
            // A row drawn again, such as a tool card that turned into a run
            // or a diff that shrank, registers its paragraphs anew.
            self.selection
                .update(cx, |s, _| s.forget_body(range.start * 2..range.end * 2));
            self.list.remeasure_items(range.clone());
        }
    }

    /// Between topic changes only the visible text and final status can
    /// change. Splitting overwrites the first row's version and preserves
    /// all its structural metadata, including the enclosing scope's depth.
    fn advance_replies(&mut self, candidates: Vec<usize>, cx: &mut Context<Self>) {
        let mut earliest = None;
        for start in candidates {
            let Some(
                first @ Row {
                    key: RowKey::Item(scope, id),
                    ..
                },
            ) = self.rows.get(start)
            else {
                self.dirty = true;
                return;
            };
            let row = self
                .view(self.hub.read(cx), scope)
                .and_then(|view| view.get(id));
            let Some(reply) = row.and_then(|row| Reply::new(row, &self.outputs)) else {
                self.dirty = true;
                return;
            };
            let before = self.reveals.shown(id, reply.text, reply.status);
            let shown = self
                .reveals
                .observe(id, reply.text, reply.status, self.frame_at);
            if before.text.len() == shown.text.len() && before.status == shown.status {
                continue;
            }
            earliest = Some(start);
            #[cfg(any(test, feature = "test-support"))]
            {
                self.reply_projections += 1;
            }
            let parts = model::split([first.clone()], |_, _, _| {
                reply.versions(&mut self.markdown, Some(&mut self.reveals), &shown)
            });
            let mut end = start + 1;
            while matches!(self.rows.get(end).map(|r| &r.key), Some(RowKey::Part(..))) {
                end += 1;
            }
            self.apply_patch(
                model::Patch::reply(start, &self.rows[start..end], &parts),
                None,
                cx,
            );
            let delta = parts.len() as isize - (end - start) as isize;
            self.rows.splice(start..end, parts);
            if delta != 0 {
                self.reveals.shift_after(start, delta);
                for ix in self
                    .minimap
                    .prompts
                    .iter_mut()
                    .rev()
                    .take_while(|ix| **ix > start)
                {
                    *ix = ix.checked_add_signed(delta).unwrap();
                }
            }
        }
        if let Some(start) = earliest {
            self.refresh_find_from(start, cx);
        }
    }

    /// Brings the rows and the list up to date with the topics.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.devices.items_changed();
        let running = match self.live_ref(cx).map(|l| &l.state.turn) {
            Some(chasm_model::TurnState::Running { turn, .. }) => Some(*turn),
            _ => None,
        };
        let detailed = self.detailed_steps(cx);
        let switched = self.model.set_detailed(detailed);
        if switched {
            self.turn_fold.clear_anims();
            self.glide.borrow_mut().skip();
        }
        let pending_closes = match detailed || switched {
            true => Vec::new(),
            false => self.prepare_turn_fold(running, cx),
        };
        let mut rows = self.project_rows(cx);
        self.turn_fold.last_running = running;
        self.attach_closing_anims(pending_closes, &rows);
        // The pane syncs before the live tails, which serve its rows too.
        self.sync_subagent_pane(cx);
        self.model.carried();
        self.sync_async_questions(&mut rows, cx);
        self.sync_live_tails(cx);

        // A reader at the main scope's "earlier messages" row keeps the
        // content below it where it is once the page arrives above it.
        let top = self.list.logical_scroll_top();
        // A jump to an earlier prompt places the list itself.
        let below_older = match self.rows.get(top.item_ix) {
            _ if self.jumping() => None,
            Some(Row {
                key: RowKey::Older(_),
                ..
            }) if !self.list.is_following_tail() => self.rows.get(top.item_ix + 1).map(|r| {
                let shown = self
                    .list
                    .bounds_for_item(top.item_ix)
                    .map_or(px(0.), |b| b.size.height - top.offset_in_item);
                (r.key.clone(), shown)
            }),
            _ => None,
        };
        let goes_elsewhere = self.jumping() || self.sought.is_some() || self.revealing.is_some();
        let hold = (switched && !goes_elsewhere)
            .then(|| steps::hold(&self.list, 0, &self.rows, &rows, detailed))
            .flatten();
        let patch = diff(&self.rows, &rows);
        self.apply_patch(patch, Some(&rows), cx);
        if let Some((key, shown)) = below_older
            && let Some(ix) = rows.iter().position(|r| r.key == key)
            && ix > 0
            && !matches!(rows[ix - 1].key, RowKey::Older(_))
        {
            self.list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
            // The rows above are measured by this frame's layout; the
            // next frame moves back down by the part of the "earlier
            // messages" row that was in view.
            if shown > px(0.) {
                cx.on_next_frame(window, move |this, _, cx| {
                    this.list.scroll_by(-shown);
                    cx.notify();
                });
            }
        }
        self.rows = rows;
        steps::keep(hold, &self.list, 0, &self.steps.place);
        // A reply that stops or starts being the latest gains or loses
        // the height of its actions.
        let latest = self.find_latest_reply(cx);
        if latest != self.latest_reply {
            let was = std::mem::replace(&mut self.latest_reply, latest);
            let changed: Vec<usize> = (self.rows.iter().enumerate())
                .filter(|(_, r)| match &r.key {
                    RowKey::Item(ScopeId::Main {}, id) | RowKey::Part(ScopeId::Main {}, id, _) => {
                        Some(id) == was.as_ref() || Some(id) == self.latest_reply.as_ref()
                    }
                    _ => false,
                })
                .map(|(ix, _)| ix)
                .collect();
            for ix in changed {
                self.selection
                    .update(cx, |s, _| s.forget_body(ix * 2..ix * 2 + 2));
                self.list.remeasure_items(ix..ix + 1);
            }
        }
        // Wells go with their cards: a collapsed run or subagent takes its
        // calls' cards, and their scroll positions, with it.
        // A live row's card is its call's.
        let all_rows = || self.rows.iter().chain(self.agent_pane.rows());
        let cards: Vec<RowKey> = all_rows()
            .filter_map(|r| match &r.key {
                RowKey::Live(scope, _) => {
                    (r.members.first()).map(|id| RowKey::Item(scope.clone(), id.clone()))
                }
                _ => None,
            })
            .collect();
        let open: HashSet<&RowKey> = (all_rows().map(|r| &r.key))
            .chain(&cards)
            .filter(|k| self.model.is_open(k) || matches!(k, RowKey::Files(_)))
            .collect();
        // A skill's instructions open on their own, in a row that may not.
        let shown: HashSet<&RowKey> = all_rows().map(|r| &r.key).collect();
        // A prompt that comes back keeps its chip open and can read it again.
        for ((key, _), preview) in &mut self.pasted {
            if !shown.contains(key) {
                *preview = None;
            }
        }
        self.wells.retain(|(k, w), _| match w {
            rows::Well::Pasted(i) => self.pasted.contains_key(&(k.clone(), *i)),
            rows::Well::Instructions => shown.contains(k),
            rows::Well::Layout(image) => self
                .disclosed
                .contains(&(k.clone(), rows::Disclosure::Layout(*image))),
            rows::Well::Callouts(image) => self
                .disclosed
                .contains(&(k.clone(), rows::Disclosure::Callouts(*image))),
            _ => open.contains(k),
        });
        // Outputs go with their calls, drawn on their own rows or as a run's
        // members: a lone call is a run of one.
        let items: HashSet<&chasm_model::ItemId> = all_rows()
            .flat_map(|r| match &r.key {
                RowKey::Item(_, id) => std::slice::from_ref(id),
                RowKey::Run(..) | RowKey::Explored(..) | RowKey::Live(..) => r.members.as_slice(),
                _ => &[],
            })
            .collect();
        self.outputs.retain(|id| items.contains(id));
        let images: HashSet<&chasm_model::ItemId> = all_rows()
            .flat_map(|r| r.images.iter().chain(&r.inline_images))
            .collect();
        self.tool_images.retain(|id| images.contains(id));
        if let Some(key) = self.revealing.take()
            && let Some(ix) = self.rows.iter().position(|r| r.key == key)
        {
            self.scroll_to_prompt(ix);
        }
        let prompts = self.prompt_rows(cx);
        self.list_earlier(cx);
        self.minimap.set_prompts(prompts);
        self.refresh_rewind(cx);
        self.resume_jump(window, cx);
        self.resume_turn(cx);
        self.refresh_find(cx);
        self.resume_message(window, cx);
        // A first match in a new page or live edit can open a run
        // during render. Its calls need another projection to appear.
        if self.dirty {
            window.request_animation_frame();
        }
    }

    /// The rows of the lead's transcript to show. An open subagent's own
    /// transcript is held by [`Self::open_subagent`] for the pane.
    fn project_rows(&mut self, cx: &mut Context<Self>) -> Vec<Row> {
        let running = match self.live_ref(cx).map(|l| &l.state.turn) {
            Some(chasm_model::TurnState::Running { turn, .. }) => Some(*turn),
            _ => None,
        };
        self.model.set_running(running);
        self.model.set_waits_out_limit(self.waits_out_limit(cx));
        let harness = self.harness();
        let skills = self
            .prompt_commands(cx)
            .filter(|c| {
                c.kind == chasm_model::CommandKind::Skill || completion::CHASM_SKILLS.contains(c)
            })
            .map(|c| c.invocation(harness))
            .collect();
        self.model.set_skills(skills);
        let git_files = self.sync_turn_changes(running, cx);
        self.model.set_git_files(git_files);
        let tail = self.tail(cx);
        let opens = self.opening(cx).is_some();
        let hub = self.hub.clone();
        let hub_ref = hub.read(cx);
        let main = timeline_view(hub_ref, &self.main);
        let mut rows = self.model.project(main, &tail);
        if opens {
            rows.retain(|r| r.key != RowKey::Pending(ScopeId::Main {}));
        }
        let live = self.live_ref(cx);
        // Notices, cards and drafts go by time among the items of the main
        // transcript, after those of their time. An ended turn's footer
        // goes at the turn's end: what came later goes after it. A running
        // turn's latest call stays with its run.
        let footer_at = match tail.status {
            Some(model::Status::Ended { .. }) => (live
                .and_then(|l| l.state.last_turn_end.as_ref()))
            .map_or(i64::MIN, |end| end.at_ms),
            _ => i64::MAX,
        };
        let main_at = |key: &RowKey| match key {
            RowKey::Item(ScopeId::Main {}, item)
            | RowKey::Run(ScopeId::Main {}, item)
            | RowKey::Explored(ScopeId::Main {}, item) => {
                main.and_then(|m| m.get(item)).map(|r| r.item.at_ms)
            }
            _ => None,
        };
        // Cards from before the first item loaded show once it is, and
        // none before the transcript arrives.
        let floor = match rows.first().map(|r| &r.key) {
            _ if main.is_none() => Some(i64::MAX),
            Some(RowKey::Older(ScopeId::Main {})) => rows.iter().find_map(|r| main_at(&r.key)),
            _ => None,
        };
        let notices = live.map_or(&[][..], |l| &l.ci_notices[..]);
        let notices =
            (notices.iter()).map(|(id, at, text)| (*at, model::ci_notice(*id, text.clone())));
        let watches = live.map_or(&[][..], |l| &l.watches[..]);
        let cards = self.findings.shown(floor).into_iter().map(|card| {
            let offers = findings::offers(card, watches);
            let expanded = self.findings.is_expanded(card.id);
            (card.at_ms, model::finding_card(card, offers, expanded))
        });
        // A watch's card stays where it was added while it runs.
        let running = watches::running(watches).into_iter().map(|w| {
            let paused = match &w.state {
                chasm_protocol::WatchState::Paused { reason, .. } => Some(reason.text()),
                _ => None,
            };
            let loaded = self.watches.loaded(&w.id);
            (w.created_ms, model::watch_card(w, loaded, paused))
        });
        let automations = (self.automation_cards(cx).into_iter())
            .map(|(made_ms, id, drawn)| (made_ms, model::automation_card(id, drawn)));
        let started = (self.started.iter())
            .filter(|s| floor.is_none_or(|f| s.at_ms >= f))
            .map(|s| (s.at_ms, model::started_agent(s.id)));
        let extra = (notices.chain(cards).chain(running))
            .chain(automations)
            .chain(started);
        findings::place(&mut rows, extra, main_at, footer_at);
        model::tighten_started(&mut rows);
        self.findings_floor = floor;
        let rows = self.with_subagents(rows, cx);
        self.split_text(rows, cx)
    }

    /// `rows` with each native subagent's card versioned by what it shows
    /// from beyond its item too: where its agent is, and whether it opens.
    fn with_subagents(&self, mut rows: Vec<Row>, cx: &App) -> Vec<Row> {
        let hub = self.hub.read(cx);
        // Joined once for every card, and only if there is one.
        let mut agents: Option<Vec<crate::subagents::Subagent>> = None;
        for row in &mut rows {
            let RowKey::Item(scope, id) = &row.key else {
                continue;
            };
            let Some(item) = self.view(hub, scope).and_then(|v| v.get(id)) else {
                continue;
            };
            let is_card: Box<dyn Fn(&crate::subagents::Subagent) -> bool> = match &item.item.body {
                ItemBody::Subagent { .. } => Box::new(|a| a.launch.as_ref() == Some(&item.item.id)),
                ItemBody::SubagentReport { task, .. } => {
                    row.ver = model::rehash(row.ver, self.report_shape(item));
                    Box::new(|a| a.task.as_ref() == Some(task))
                }
                _ => continue,
            };
            let agents = agents.get_or_insert_with(|| self.session_subagents(cx));
            let agent = agents.iter().find(|a| is_card(a));
            if let Some(agent) = agent {
                row.ver = model::rehash(
                    row.ver,
                    (
                        agent.phase,
                        agent.openable,
                        agent.step_count(),
                        &agent.title,
                    ),
                );
            }
        }
        rows
    }

    /// What decides, besides `Live`, whether a prompt goes out now.
    fn gate(&self) -> Gate {
        Gate {
            held: self.setup_row().is_some(),
            asking_holds: !self.harness().prompts_while_asking(),
            starting: self.facts.as_ref().is_some_and(|f| f.starting),
        }
    }

    /// The prompt the session was made with, until its `Live` is in. There
    /// is nothing before it to load.
    fn opening<'a>(&self, cx: &'a App) -> Option<&'a Pending> {
        if self.live_ref(cx).is_some() {
            return None;
        }
        self.actions.read(cx).prompts.opening(self.session)
    }

    /// What ends the main transcript: the prompts on their way that it
    /// doesn't have yet, which it keeps in [`Self::sent`] to draw, and
    /// what the latest turn does or did. Until `Live` is in, that is the
    /// prompt the session was made with, if it goes out now.
    fn tail(&mut self, cx: &Context<Self>) -> Tail {
        let prompts = &self.actions.read(cx).prompts;
        let none = chasm_model::LiveState::default();
        let (state, sent) = match self.live_ref(cx) {
            Some(live) => (
                &live.state,
                prompts.transcript(self.session, live, self.gate()),
            ),
            None => {
                let main = timeline_view(self.hub.read(cx), &self.main);
                let echoed =
                    |p: &Pending| main.is_some_and(|m| m.get(&ItemId::for_action(p.id)).is_some());
                let opening =
                    (prompts.opening(self.session)).filter(|p| !self.gate().held && !echoed(p));
                (&none, Vec::from_iter(opening))
            }
        };
        let sent: Vec<Pending> = sent.into_iter().cloned().collect();
        let mut status = model::status(state, sent.first().map(|p| p.sent_ms));
        let restart = match (&state.run, sent.first()) {
            (RunState::Ended { outcome, at_ms, .. }, Some(prompt))
                if *at_ms < prompt.sent_ms
                    && !matches!(outcome, chasm_model::RunOutcome::SpawnFailed { .. }) =>
            {
                Some(model::Restart {
                    ended_ms: *at_ms,
                    rules: state.allow_rules.clone(),
                })
            }
            // `Live` can tell of the run before the transcript does.
            (RunState::Running { .. }, Some(_)) => self.restart.take(),
            _ => None,
        };
        // Context commands and queued goals have notices of their own.
        let harness = self.harness();
        let sent: Vec<Pending> = (sent.into_iter())
            .filter(|p| {
                !sender::goes_on(p.source.as_ref())
                    && harness.context_command(&p.text).is_none()
                    && !(harness.caps().goals && goal::send_label(&p.text).is_some())
            })
            .collect();
        let quiet = (state.last_turn)
            .zip(self.view(self.hub.read(cx), &ScopeId::Main {}))
            .is_some_and(|(turn, view)| model::context_only(view, turn));
        if quiet && sent.is_empty() {
            status = None;
        }
        let prompts = sent
            .iter()
            .map(|p| {
                let mut h = DefaultHasher::new();
                p.text.hash(&mut h);
                for a in &p.attachments {
                    a.label().hash(&mut h);
                }
                (ItemId::for_action(p.id), h.finish())
            })
            .collect();
        // A prompt that went out a moment ago, not one already on its way
        // when the view opened.
        let now_ms = crate::times::now_ms();
        for p in &sent {
            if now_ms.saturating_sub(p.sent_ms) < LANDING_FRESH_MS {
                self.landing
                    .entry(ItemId::for_action(p.id))
                    .or_insert_with(std::time::Instant::now);
            }
        }
        // Entries outlive the freshness window, or a prompt still on its
        // way would land again.
        self.landing
            .retain(|_, at| at.elapsed().as_millis() < 2 * LANDING_FRESH_MS as u128);
        self.sent = sent;
        self.status = status;
        self.restart.clone_from(&restart);
        Tail {
            prompts,
            restart,
            status,
        }
    }

    /// `rows` with each reply's text cut into a row per part, so a delta
    /// to a streaming reply lays out only its last part.
    fn split_text(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) -> Vec<Row> {
        let hub = self.hub.read(cx);
        let (main, markdown, reveals, outputs) = (
            &self.main,
            &mut self.markdown,
            &mut self.reveals,
            &self.outputs,
        );
        let now = self.frame_at;
        #[cfg(any(test, feature = "test-support"))]
        {
            self.full_projections += 1;
        }
        markdown.begin_projection();
        // Replies read whole that have changed since, as one streaming does
        // when it completes.
        let mut stale = Vec::new();
        let rows = model::split(rows, |ix, scope, id| {
            let row = match scope {
                ScopeId::Main {} => timeline_view(hub, main).and_then(|view| view.get(id)),
                ScopeId::Agent { .. } => None,
            };
            let Some(row) = row else { return Vec::new() };
            let Some(reply) = Reply::new(row, outputs) else {
                return Vec::new();
            };
            if let Some(total) = row.text_total
                && outputs.stale_text(id, &output::whole_text(total))
            {
                stale.push((id.clone(), output::whole_text(total)));
            }
            let shown = reveals.observe(id, reply.text, reply.status, now);
            reveals.record_row(id, ix);
            #[cfg(any(test, feature = "test-support"))]
            {
                self.reply_projections += 1;
            }
            reply.versions(markdown, Some(&mut *reveals), &shown)
        });
        markdown.end_projection();
        reveals.end_projection();
        for (id, whole) in stale {
            self.load_output(id, whole, cx);
        }
        rows
    }

    /// Asks for the page above a scope's shown rows.
    fn load_older(&mut self, scope: &ScopeId, cx: &mut Context<Self>) {
        self.load_older_to(scope, None, cx);
    }

    /// [`Self::load_older`], of a page that reaches back to `until`.
    fn load_older_to(
        &mut self,
        scope: &ScopeId,
        until: Option<chasm_protocol::TimelinePos>,
        cx: &mut Context<Self>,
    ) {
        if let Some(held) = self.held(scope) {
            self.hub
                .update(cx, |hub, _| hub.load_older(&held.lease, until));
        }
    }

    /// Asks for the page of finding cards older than those held while the
    /// oldest shown is in view and the transcript loaded reaches back past
    /// it.
    fn load_older_findings_in_view(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = (self.rows.iter()).position(|r| matches!(r.key, RowKey::Finding(_))) else {
            return;
        };
        let fits = self.list.max_offset_for_scrollbar().y <= px(0.);
        let in_view = self.list.item_is_above_viewport(ix) == Some(false)
            && self.list.item_is_below_viewport(ix) == Some(false);
        if !(fits || in_view) {
            return;
        }
        let Some(before) = self.findings.want_older(self.findings_floor) else {
            return;
        };
        let what = FetchReq::WatchFindings {
            session: self.session,
            watch: None,
            before: Some(before),
            limit: findings::PAGE,
        };
        let me = cx.entity().downgrade();
        self.hub.update(cx, |hub, _| {
            hub.fetch_then(what, me, move |chat, _, body, cx| {
                let paged = match body {
                    Ok(FetchBody::WatchFindings { findings, more }) => {
                        chat.findings.apply_page(before, findings, more)
                    }
                    _ => {
                        chat.findings.page_failed(before);
                        false
                    }
                };
                if paged {
                    chat.invalidate(cx);
                }
            })
        });
    }

    /// Opens the card `id` to list every item, fetching them unless held.
    pub(super) fn expand_finding(&mut self, id: FindingId, cx: &mut Context<Self>) {
        let fetch = self.findings.expand(id);
        self.invalidate(cx);
        let Some(card) = fetch.then(|| self.findings.get(id)).flatten() else {
            return;
        };
        // The newest card older than the one after it is the card itself.
        let what = FetchReq::WatchFindings {
            session: self.session,
            watch: Some(card.watch.clone()),
            before: Some(FindingId(id.0 + 1)),
            limit: 1,
        };
        let me = cx.entity().downgrade();
        self.hub.update(cx, |hub, _| {
            hub.fetch_then(what, me, move |chat, _, body, cx| {
                let full = match body {
                    Ok(FetchBody::WatchFindings { findings, .. }) => findings.into_iter().next(),
                    _ => None,
                };
                chat.findings.apply_full(id, full);
                chat.invalidate(cx);
            })
        });
    }

    /// Asks for the main scope's page above its shown rows if the row
    /// standing for it is in view.
    fn load_older_in_view(&mut self, cx: &mut Context<Self>) {
        let Some(Row {
            key: RowKey::Older(ScopeId::Main {}),
            ..
        }) = self.rows.first()
        else {
            return;
        };
        // All rows fit, so the first is in view, wherever the list's
        // scroll top says it is.
        let fits = self.list.max_offset_for_scrollbar().y <= px(0.);
        let in_view = self.list.item_is_above_viewport(0) == Some(false)
            && self.list.item_is_below_viewport(0) == Some(false);
        if fits || in_view {
            self.load_older(&ScopeId::Main {}, cx);
        }
    }
}

/// The transcript's rows in view, from where the list painted them.
#[derive(Default)]
pub(super) struct Shown {
    /// The "New" divider lies above the view, not yet seen.
    new_above: Cell<bool>,
    /// The "New" divider has been in view since it was placed, so what
    /// follows it has been read up to.
    new_seen: Cell<bool>,
    /// The first and last rows in view.
    rows: Cell<Option<(usize, usize)>>,
    /// How much of the first row in view lies above it.
    cut: Cell<gpui::Pixels>,
    /// The rows painted so far this frame, and where.
    painted: std::cell::RefCell<Vec<(usize, gpui::Bounds<gpui::Pixels>)>>,
    /// The visible rows' painted bounds from the last settled frame (works
    /// even while following tail, when `ListState::bounds_for_item` is `None`).
    pub(super) bounds: std::cell::RefCell<HashMap<usize, gpui::Bounds<gpui::Pixels>>>,
}

impl Shown {
    /// Takes this frame's painted rows as those in view of `viewport`.
    /// Whether they changed.
    fn settle(
        &self,
        viewport: gpui::Bounds<gpui::Pixels>,
        new: Option<usize>,
        height: gpui::Pixels,
    ) -> bool {
        let mut painted = self.painted.borrow_mut();
        let at = |pred: &dyn Fn(&gpui::Bounds<gpui::Pixels>) -> bool| {
            new.is_some_and(|ix| painted.iter().any(|(i, b)| *i == ix && pred(b)))
        };
        let above = at(&|b| b.top() + height <= viewport.top());
        if at(&|b| b.top() + height > viewport.top() && b.top() < viewport.bottom()) {
            self.new_seen.set(true);
        }
        painted.retain(|(_, b)| b.bottom() > viewport.top() && b.top() < viewport.bottom());
        {
            let mut last = self.bounds.borrow_mut();
            last.clear();
            for &(ix, b) in painted.iter() {
                last.insert(ix, b);
            }
        }
        if let Some((_, first)) = painted.iter().min_by_key(|(ix, _)| *ix) {
            self.cut
                .set((viewport.top() - first.top()).max(gpui::px(0.)));
        }
        let rows = painted
            .drain(..)
            .fold(None, |acc: Option<(usize, usize)>, (ix, _)| {
                Some(acc.map_or((ix, ix), |(a, b)| (a.min(ix), b.max(ix))))
            });
        let above = !self.new_seen.get()
            && (above || new.zip(rows).is_some_and(|(ix, (first, _))| ix < first));
        (self.rows.replace(rows) != rows) | (self.new_above.replace(above) != above)
    }
}

impl ChatView {
    /// Row `ix`'s element, noting when it is painted in view.
    fn noting_shown(&self, ix: usize, row: gpui::AnyElement) -> gpui::AnyElement {
        let shown = self.shown.clone();
        div()
            .w_full()
            .relative()
            .child(row)
            .child(
                gpui::canvas(
                    move |bounds, _, _| {
                        // A list that lays out again within the frame has
                        // its rows where they were last.
                        let mut painted = shown.painted.borrow_mut();
                        painted.retain(|(at, _)| *at != ix);
                        painted.push((ix, bounds));
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element()
    }

    /// The first and last rows in view, as last painted.
    pub(super) fn rows_in_view(&self) -> Option<(usize, usize)> {
        self.shown
            .rows
            .get()
            .filter(|&(_, last)| last < self.rows.len())
    }

    /// Laid out after the transcript's rows, so it sees where this frame
    /// placed the match find asked to scroll to: it centers that match,
    /// or scrolls to its row while the row isn't laid out.
    fn reveal_canvas(&self, cx: &Context<Self>) -> impl IntoElement {
        let selection = self.selection.clone();
        let list = self.list.clone();
        let reveal = self.reveal.clone();
        let reveal_well = self.reveal_well.clone();
        let shown = self.shown.clone();
        let view = cx.entity_id();
        let new = self.away.row;
        let hidden = self.message_hidden();
        gpui::canvas(
            move |_, window, cx| {
                // Nothing undrawn was seen.
                if hidden {
                    shown.painted.borrow_mut().clear();
                }
                // The minimap lights the turns in view.
                else if shown.settle(
                    list.viewport_bounds(),
                    new,
                    style::height::H24.to_pixels(window.rem_size()),
                ) {
                    window.on_next_frame(move |_, cx| cx.notify(view));
                }
                let Some((serial, pos, rect)) = selection.read(cx).found_reveal() else {
                    return;
                };
                let (done, tries) = reveal.get();
                if serial == done {
                    return;
                }
                let viewport = list.viewport_bounds();
                match rect {
                    // A match outside the view of the well it is in is
                    // scrolled into it first, and placed anew next frame.
                    Some(rect)
                        if let Some(well) = reveal_well.borrow_mut().take()
                            && let bounds = well.bounds()
                            && !bounds.is_empty()
                            && (rect.top() < bounds.top() || rect.bottom() > bounds.bottom()) =>
                    {
                        let offset = well.offset();
                        let y = (offset.y - (rect.center().y - bounds.center().y))
                            .clamp(-well.max_offset().y, px(0.));
                        well.set_offset(gpui::point(offset.x, y));
                        window.on_next_frame(move |_, cx| cx.notify(view));
                    }
                    Some(rect) => {
                        // Clear of the find bar above and the fade below.
                        // A jump to the match's row centers it too.
                        let shown = tries == 0
                            && rect.top() > viewport.top() + px(56.)
                            && rect.bottom() < viewport.bottom() - px(48.);
                        if !shown {
                            list.scroll_by(rect.center().y - viewport.center().y);
                            window.on_next_frame(move |_, cx| cx.notify(view));
                        }
                        reveal.set((serial, 0));
                    }
                    None if tries < 3 => {
                        list.scroll_to(ListOffset {
                            item_ix: pos.key.0 / 2,
                            offset_in_item: px(0.),
                        });
                        reveal.set((done, tries + 1));
                        window.on_next_frame(move |_, cx| cx.notify(view));
                    }
                    None => reveal.set((serial, 0)),
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_0()
    }
}

/// The timeline `held` has in `hub`, as far as it is loaded.
fn timeline_view<'a>(hub: &'a SyncHub, held: &Held) -> Option<&'a TimelineView> {
    match hub.view(&held.lease)? {
        (View::Timeline(view), _) => Some(view),
        _ => None,
    }
}

pub fn timeline(session: SessionId, scope: ScopeId) -> Topic {
    Topic::Timeline {
        session,
        scope,
        tail: TAIL,
    }
}

impl ChatView {
    pub fn set_checkout_missing(&mut self, missing: bool, cx: &mut Context<Self>) {
        if self.checkout_missing != missing {
            self.checkout_missing = missing;
            cx.notify();
        }
    }

    /// Shows the transcript of an archived session, to read alone.
    pub fn set_archived(&mut self, cx: &mut Context<Self>) {
        self.archived = true;
        cx.notify();
    }

    /// What stands where the composer would: that the session is archived.
    fn archived_foot(&self) -> Div {
        use crate::style::Typed as _;
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .min_h(style::r(34.))
            .px(style::space::S16)
            .py(style::space::S8)
            .border_t_1()
            .border_color(style::border())
            .bg(style::panel())
            .ty(style::ty::LABEL)
            .text_color(style::muted())
            .child(
                crate::icons::icon(crate::icons::Icon::Archive, style::icon::I13)
                    .flex_none()
                    .text_color(style::faint()),
            )
            .child("This session is archived. Its transcript is read-only.")
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(any(test, feature = "test-support"))]
        fixtures::RENDERS.with_borrow_mut(|r| *r.entry(cx.entity_id()).or_default() += 1);
        self.room = chasm_ui::menu::room(window);
        self.as_of = self.hub.read(cx).as_of();
        self.steps.place.set(None);
        self.agent_pane.place.set(None);
        // A toast's Undo asked for the markup back without a window.
        self.reopen_discarded(window, cx);
        self.take_picked(window, cx);
        // A mentioned path found to exist or not since its chip was made.
        if self.completing.kinds_epoch != file_mention::kinds_epoch(cx) {
            self.paint_mentions(cx);
        }
        // Prompts the transcript took over leave before the rows are
        // projected, in the same frame.
        let gate = self.gate();
        if gate != self.gate_shown {
            self.gate_shown = gate;
            self.dirty = true;
            self.unreconciled = true;
        }
        self.reconcile(window, cx);
        self.note_workers(cx);
        self.note_approval(cx);
        self.note_request(cx);
        let settled = attachments::texts_settled(cx);
        if self
            .find
            .as_ref()
            .is_some_and(|f| f.texts_settled != settled)
        {
            if let Some(find) = &mut self.find {
                find.texts_settled = settled;
            }
            self.refresh_find(cx);
        }
        self.mark_seen(window, cx);
        self.sync_answering(cx);
        if !self.async_states.is_empty() {
            let focused = self
                .async_answers
                .iter()
                .find(|(_, e)| e.focus_handle(cx).is_focused(window))
                .map(|(id, _)| id.clone());
            let shown = (dock::typing(window, cx), focused);
            if shown != self.async_shown {
                self.async_shown = shown;
                self.dirty = true;
            }
        }
        let now = Instant::now();
        #[cfg(any(test, feature = "test-support"))]
        let now = self.reveal_clock.unwrap_or(now);
        let candidates = self.reveals.tick(now, now - self.frame_at);
        self.frame_at = now;
        #[cfg(any(test, feature = "test-support"))]
        if self.reveals.force_full && !candidates.is_empty() {
            self.dirty = true;
        }
        let changed = self.dirty || !candidates.is_empty();
        if !self.dirty {
            self.advance_replies(candidates, cx);
        }
        if self.dirty {
            self.dirty = false;
            self.sync(window, cx);
        } else if self.agent_pane.is_dirty() {
            self.sync_subagent_pane(cx);
            self.sync_live_tails(cx);
        }
        self.tick_turn_folds(window, cx);
        if self.dirty {
            self.dirty = false;
            self.sync(window, cx);
        }
        self.settle_message(window, cx);
        self.update_new(window, changed, cx);
        // Sync can wake a stalled reply or remove the last animation.
        if self.reveals.needs_frame(now) {
            window.request_animation_frame();
        }
        let zoom = chasm_ui::theme::zoom(cx);
        let mono = style::code_mono();
        let metrics_changed = zoom != self.zoom || mono != self.mono;
        let colors_changed = self.color_revision.changed(cx);
        self.zoom = zoom;
        self.mono = mono;
        if colors_changed {
            style::refresh_found_colors(&self.selection, cx);
            if let Some(output) = self.output_view.as_ref() {
                output.refresh_found_colors(cx);
            }
            self.paint_mentions(cx);
        }
        if self.style_links(metrics_changed || colors_changed, cx) && metrics_changed {
            self.list.remeasure();
            self.remeasure_pane();
        }
        let pasted_view = self.render_pasted(window, cx);
        self.keep_draft_texts(cx);
        self.sync_rewinding(window, cx);
        // It fills the place its host gives it as a cached view.
        let pane = div()
            .size_full()
            .flex()
            .flex_col()
            .key_context(find::CHAT_CONTEXT)
            // Capture runs from the root in, so a press in the unsent
            // prompts lands after this.
            .capture_any_mouse_down(cx.listener(|this, _, _, _| {
                this.unsent_text.pressed = false;
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.allow_mark_seen()),
            )
            .on_action(cx.listener(Self::open_find))
            .on_action(cx.listener(Self::open_location_menu))
            .on_action(cx.listener(Self::open_base_menu))
            .on_action(cx.listener(Self::paste_into_composer))
            .on_action(cx.listener(Self::paste_as_text_into_composer))
            .children(self.disk_full_banner())
            .children(
                self.unavailable_banner(cx)
                    .or_else(|| self.other_account_banner()),
            )
            .child(
                div().flex_1().min_h_0().child(
                    self.transcript
                        .clone()
                        .cached(gpui::StyleRefinement::default().size_full()),
                ),
            )
            .children(pasted_view)
            .children(self.provider_wait_line(cx));
        // Of no height, right above the composer.
        let edge = crate::window::edge(self.composer_edge.clone());
        let show_composer = !self.checkout_missing || self.answering.is_some();
        let rewind_dock = self.rewind_dock();
        let pane = match (self.mode, rewind_dock) {
            _ if self.archived => pane.child(edge).child(self.archived_foot()),
            // The rewind dock has the keys, and stands where the dock and
            // the composer do.
            (Mode::Active, Some(rewind)) => pane.child(edge).child(rewind),
            (Mode::Active, None) => pane
                // The open image viewer's keys are its own, as the output
                // view's are: none reach the transcript, the dock's
                // questions or the rewind under it.
                .when(!self.overlaid(), |pane| {
                    pane.capture_key_down(cx.listener(Self::pick_key))
                        .capture_key_down(cx.listener(Self::quote_key))
                        .on_key_down(cx.listener(Self::transcript_key))
                        .on_key_down(cx.listener(Self::rewind_key))
                })
                .children(self.dock(window, cx))
                .child(edge)
                .when(show_composer, |pane| pane.child(self.composer(window, cx))),
            // Shown as it was, but nothing under the overlay takes a click.
            (Mode::Suspended, rewind) => {
                let foot = div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .capture_any_mouse_down(|_, _, cx| cx.stop_propagation());
                pane.child(match rewind {
                    Some(rewind) => foot.child(edge).child(rewind),
                    None => foot
                        .children(self.dock(window, cx))
                        .child(edge)
                        .when(show_composer, |pane| pane.child(self.composer(window, cx))),
                })
            }
            // What runs in the session shows whichever pane has focus, so
            // focus moving to another pane moves nothing in this one.
            (Mode::ReadOnly, _) => pane
                .children(self.dock(window, cx))
                .child(edge)
                .when(show_composer, |pane| {
                    pane.child(self.composer_preview(window, cx))
                }),
        };
        // The open subagent's pane beside the lead's conversation.
        let pane = self.with_subagent_pane(pane.into_any_element(), window, cx);
        // Files dropped anywhere on the chat go into the composer.
        if !cx.has_active_drag() {
            (self.drop_over, self.drop_over_host) = (false, false);
        }
        let pane = match self.takes_drops() {
            true => div()
                .size_full()
                .on_drag_move(cx.listener(
                    |this, event: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                        let over = event.bounds.contains(&event.event.position);
                        if over != this.drop_over {
                            this.drop_over = over;
                            cx.notify();
                        }
                    },
                ))
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.drop_files(paths, window, cx)
                }))
                .child(pane)
                .into_any_element(),
            false => pane,
        };
        // Read-only, a click anywhere, the agent pane's too, asks for focus
        // and goes on to what it hit.
        let pane = match self.mode {
            Mode::ReadOnly => div()
                .size_full()
                .capture_any_mouse_down(cx.listener(|_, event: &MouseDownEvent, _, cx| {
                    if event.button == MouseButton::Left {
                        cx.emit(FocusRequested);
                    }
                }))
                .child(pane)
                .into_any_element(),
            _ => pane,
        };
        // A cached chat keeps its ink while its host draws again without
        // it, and its own drawing leaves its host's ink alone.
        spin_scope(cx.entity_id(), pane)
    }
}

/// Cached view holding the chat's transcript body and overlays, with its own
/// nested [`spin_scope`] so composer typing and focus changes replay the
/// transcript without rebuilding rows or clearing transcript spinners.
struct TranscriptView {
    chat: gpui::WeakEntity<ChatView>,
}

impl Render for TranscriptView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scope = cx.entity_id();
        let body = self
            .chat
            .update(cx, |chat, cx| {
                chat.render_transcript_body(scope, window, cx)
            })
            .unwrap_or_else(|_| div().size_full().into_any_element());
        spin_scope(scope, body)
    }
}

impl ChatView {
    /// Notifies `ChatView` for a composer-only UI change without invalidating
    /// the cached [`TranscriptView`].
    pub(super) fn notify_composer(&mut self, cx: &mut Context<Self>) {
        if !self.dirty {
            self.composer_only_notify = true;
        }
        cx.notify();
    }

    fn render_transcript_body(
        &mut self,
        transcript_id: gpui::EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.transcript_renders += 1;
        }
        // Before the rows: a call that is gone closes its view, which the
        // wells under it go by.
        let output_view = self.render_output(window, cx);
        let end = style::r(32.);
        self.settle_pill(cx);
        // The transcript's width as last laid out, which the rows' tables
        // fit; where this layout changes it, they are drawn again.
        let pane = self.list.viewport_bounds().size.width;
        let room = Self::table_room(pane, window);
        let resized = {
            let list = self.list.clone();
            gpui::canvas(
                move |_, window, _| {
                    if list.viewport_bounds().size.width != pane {
                        // A `notify` is dropped while the window draws.
                        window.on_next_frame(move |_, cx| cx.notify(transcript_id));
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_0()
        };
        if self.arriving {
            // Also in the frame that has the last of them.
            self.glide.borrow_mut().skip();
            self.arriving = !self.hub.read(cx).state().can_act();
        }
        self.sync_tool_images(window, cx);
        let transcript = ListBounce::new(
            "transcript-bounce",
            self.bounce.clone(),
            self.list.clone(),
            glide::GlideList::new(
                self.glide.clone(),
                self.list.clone(),
                cx.processor(move |this, ix: usize, window, cx| {
                    this.set_table_room(room, window);
                    let key = this.rows.get(ix).map(|row| row.key.clone());
                    let row = this.render_row(ix, window, cx);
                    let row = this.linkable_row(ix, row, cx);
                    let row = this.landed_row(ix, row, cx);
                    let row = this.rewinding_row(ix, row);
                    let row = this.noting_shown(ix, row);
                    (key, steps::placed(&this.steps.place, ix, row))
                }),
            )
            .pinned(RowKey::Status)
            .bottom_padding(end.to_pixels(window.rem_size())),
        );
        // The transcript fades out above the composer instead of being cut
        // by it (`.composer::before`).
        let fade_background = gpui::linear_gradient(
            180.,
            gpui::linear_color_stop(style::alpha(style::bg(), 0.), 0.),
            gpui::linear_color_stop(style::bg(), 1.),
        );
        let fade = div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(FADE)
            .bg(fade_background);
        let (quote_canvas, quote_button) = self.render_quote(cx);
        let quote_menu = self.render_quote_menu(cx);
        let link_menu = self.render_link_menu(cx);
        let opacity = self.opacity(cx);
        // A session that never ran says where it runs instead.
        match self.blank_caption(cx) {
            Some(caption) => div()
                .size_full()
                .child(div().size_full().opacity(opacity).child(caption)),
            None => div()
                .size_full()
                .relative()
                .child(
                    crate::icons::ink_frame(
                        opacity,
                        selectable::area(&self.selection, cx)
                            .size_full()
                            .on_mouse_down(MouseButton::Right, cx.listener(Self::quote_menu_at))
                            .children(self.rewinding_backdrop())
                            .child(transcript)
                            .child(self.reveal_canvas(cx))
                            .child(resized)
                            .child(quote_canvas),
                    )
                    .fade_bottom(FADE, fade_background),
                )
                .child(fade)
                // Mount the shadow with the loaded list so a pending row
                // can't consume its first paint. The composer shades the bottom.
                .children(timeline_view(self.hub.read(cx), &self.main).map(|_| {
                    chasm_ui::scroll_edges::scroll_edges("chat-mod-edges", &self.list)
                        .top_only()
                        .bounced(&self.bounce)
                        .skip_initial_fade()
                }))
                .children(self.jump_pill(cx))
                .children(self.new_pill(cx))
                .children(quote_button)
                .children(quote_menu)
                .children(link_menu)
                // The rewind dock's timeline stands for it meanwhile.
                .children(
                    (!self.rewinding())
                        .then(|| self.render_minimap(window, cx))
                        .flatten(),
                )
                .children(self.render_find(window, cx)),
        }
        .children(self.render_viewer(window, cx))
        .children(self.render_markup(window))
        .children(output_view)
        .into_any_element()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;
#[cfg(test)]
mod tests;
