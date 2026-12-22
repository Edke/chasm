//! The changes panel: a worktree's changed files as a tree beside the
//! tabs, one file's diff, and comments on its lines sent to an agent as
//! one prompt.
//!
//! It shows one of three scopes ([`ChangeScope`]): the branch's changes
//! since its base (uncommitted ones included, as the sidebar's dimmed
//! stat counts them), the uncommitted ones, or one turn of the agent it
//! sends to, stepped through with ‹ and ›. chasmd lists the files; the
//! diff shows one of them, or all of them in one scroll under their
//! headers, the one at the top held above the rows. Rows are drawn as the
//! chat draws an edit ([`crate::chat::diff`]), in a list that lays out
//! and styles only the rows in view. A file's patch is read when its rows
//! first come into view, a few files at a time, and read again when they
//! show after the files changed.
//!
//! The panel shows the changes or one file ([`file_mode`]). A file a chat
//! cites or links to opens here whole and read-only at its line
//! ([`ChangesView::open_file`], [`ChangesView::view_local`]), wherever it
//! is, under a bar of its own in place of the scopes and the tree. A file
//! the branch changed can be switched to its diff there. Back and forward
//! step through the files opened and the changes. `find` searches the
//! file or the diff shown ([`find`]).
//!
//! A click on a line opens a comment on it under the diff; Enter adds it,
//! Esc drops it. Comments are kept per worktree until sent: "Send N
//! comments" sends them as one prompt ([`comments::prompt`]) to the agent,
//! queued while it works, without touching its composer.

mod comment_cards;
mod commenting;
pub mod comments;
mod diff_view;
mod file_list;
mod file_mode;
pub mod find;
mod kept;
mod picture;
mod prefs;
mod rendered;
pub mod review;
mod toolbar;
mod tray;
pub mod tree;
mod tree_split;

pub use self::kept::KeptComments;
pub use self::prefs::ChangesPrefs;
pub use self::tree_split::TreeShare;

use crate::style::Pressable;
use chasm_ui::tip::Beside as _;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use chasm_editor::{Editor, EditorStyle};
use chasm_model::{ActionId, SessionId};
use chasm_protocol::{
    ActResult, ChangeScope, ChangedFile, Changes, FetchBody, FetchId, FetchReq, FilePatch,
    TurnSummary, WorktreeRef,
};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    KeyBinding, ListAlignment, ListOffset, ListState, MouseButton, MouseDownEvent, Pixels,
    ScrollEvent, SharedString, StyledText, Task, Window, actions, div, list, prelude::*, px,
    relative, uniform_list,
};

use self::comments::Comment;
use self::file_mode::{Git, Mark, Place, Tab};
pub use self::find::{Find, FindNext, FindPrevious};
use self::review::{Anchor, Placed, Side};
use self::tree::TreeRow;
use chasm_ui::inline_text::InlineText;
use chasm_ui::selectable::{self, Scroller, Select, TextSelection};

use crate::actions::Actions;
use crate::chat::diff::{self, Prepared};
use crate::file_actions::{COPIED_SHOWN, FileMenuRequested, FileTarget, copy_path_button};
use crate::fmt::plural;
use crate::paths::basename;
use crate::sheet::fetch_error;
use crate::style;
use crate::style::Typed as _;
use crate::sync::{Acked, Fetched, SyncHub};
use chasm_ui::fade::Hover;

/// The key context of the panel, and of its comment's editor.
pub const KEY_CONTEXT: &str = "Changes";
const COMMENT_CONTEXT: &str = "ChangesComment";

/// Patches the panel asks for at once; chasmd reads a few for every
/// client together.
const FETCHES: usize = 3;

/// Files either side of the selected one in the tree whose patches are
/// asked for ahead of a pick, so a pick shows at once.
const PREFETCH: usize = 3;

/// Characters of code a side of side by side needs room for, past its
/// gutter of [`GUTTER`].
const SPLIT_COLUMNS: f32 = 56.;
const GUTTER: f32 = 8.;

/// Narrower than this, long lines wrap unless told not to.
const WRAP_UNDER: f32 = 600.;

/// Narrower than this, the panel drops its title and the totals.
const NARROW: f32 = 400.;

/// How long the panel waits to ask again for the files to change after
/// asking failed.
const WATCH_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

actions!(
    changes,
    [
        Close,
        AddComment,
        /// Sends the comment being written by itself.
        SendComment,
        CancelComment,
        ToggleScope,
        PageUp,
        PageDown,
        /// Opens the find bar to take a line's number.
        GoToLine,
    ]
);

pub fn init(cx: &mut App) {
    let comment = format!("{COMMENT_CONTEXT} > Editor");
    let panel = Some("Changes && !Editor");
    cx.bind_keys([
        KeyBinding::new("escape", Close, Some(KEY_CONTEXT)),
        KeyBinding::new("tab", ToggleScope, panel),
        KeyBinding::new("pageup", PageUp, panel),
        KeyBinding::new("pagedown", PageDown, panel),
        KeyBinding::new("ctrl-g", GoToLine, panel),
        KeyBinding::new("enter", AddComment, Some(comment.as_str())),
        KeyBinding::new(
            chasm_editor::secondary!("enter"),
            SendComment,
            Some(comment.as_str()),
        ),
        KeyBinding::new("escape", CancelComment, Some(comment.as_str())),
    ]);
    find::init(cx);
}

/// What the panel asks of the shell.
pub enum ChangesEvent {
    /// Append the rendered selection to this chat's draft.
    Quote(SessionId, String),
    Close,
    /// Cover the tabs, or go back beside them.
    Maximise(bool),
    /// Set git up in the folder project's folder.
    SetUpGit(chasm_protocol::ProjectId),
    /// Open a changed file's menu.
    FileMenu(crate::file_actions::FileMenuRequested),
    /// Open the file in view in the editor.
    Edit,
}

/// The agent comments go to, whose turns the panel offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipient {
    pub id: SessionId,
    pub title: String,
    /// Its agent is in a turn.
    pub working: bool,
}

/// A file in view: its path, the line to open it at, and the worktree
/// the panel shows.
pub type InView = (std::path::PathBuf, Option<u32>, Option<WorktreeRef>);

/// The list of changed files.
enum Listing {
    Loading,
    Ready(Changes),
    Failed(String),
}

/// A file's patch, as far as the panel has it.
enum Patch {
    Ready {
        prepared: Box<Prepared>,
        /// Its longest line, in characters.
        widest: usize,
        /// The files changed since it was read: it is read again when it
        /// next shows, and shown as it was meanwhile.
        stale: bool,
    },
    /// Why there is no diff to show.
    Note(String),
}

/// What the panel last showed of a worktree's scope, shown again at once
/// when the panel comes back to it, while it is read again.
struct Kept {
    worktree: WorktreeRef,
    scope: ChangeScope,
    /// The scope is where the worktree's default scope landed.
    default: bool,
    /// The agent whose turns `changes` lists.
    turns_of: Option<SessionId>,
    changes: Changes,
    patches: HashMap<String, Patch>,
    compares: HashMap<String, picture::Compare>,
    /// The selected file, by path.
    selected: Option<String>,
    top: ListOffset,
}

/// Scopes [`Kept`] at most, the last shown kept.
const KEPT: usize = 4;

/// A patch asked for and not answered yet.
struct Asked {
    id: FetchId,
    what: FetchReq,
    /// [`ChangesView::generation`] when asked.
    generation: u64,
}

/// One item of the diff's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    /// The file at this index of the listing: its header.
    Header(usize),
    /// Its patch is being read, or why it can't be shown.
    Note(usize),
    /// A row of its patch.
    Row(usize, usize),
    /// Its lines past what is shown.
    More(usize),
    /// Only its whitespace changed, and whitespace changes are hidden.
    Whitespace(usize),
    /// A row of side by side, by its index in the file's pairs.
    Pair(usize, usize),
    /// A saved comment, by its id, under its last line.
    Card(usize, u64),
    /// The comment being written, under its last line.
    Draft(usize),
}

impl Item {
    fn file(self) -> usize {
        match self {
            Item::Header(f)
            | Item::Note(f)
            | Item::Row(f, _)
            | Item::More(f)
            | Item::Whitespace(f)
            | Item::Pair(f, _)
            | Item::Card(f, _)
            | Item::Draft(f) => f,
        }
    }
}

/// A comment being written. Its text is in the panel's editor.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Drafting {
    path: String,
    anchor: Anchor,
    /// The line the pick started on, which a shift-press extends from.
    press: (Option<u32>, Option<u32>),
    /// The saved comment it edits, by id.
    edit: Option<u64>,
    /// The scope it was written in, as its prompt names it.
    scope: String,
}

/// A file's items in the diff's list, as [`ChangesView::file_items`]
/// makes them.
struct FileItems {
    items: Vec<Item>,
    /// Where its comments are, once its rows are read.
    marks: Option<Vec<(Placed, Option<Side>, bool)>>,
    /// Its rows side by side, once read, while split.
    pairs: Option<Vec<review::Pair>>,
}

/// Where in a file [`ChangesView::arrive`] brings the diff.
#[derive(Clone, Debug)]
enum Goal {
    /// Select a file in this turn only, once its listing arrives.
    TurnFile,
    /// A comment's lines.
    Comment(Anchor),
    /// A line by its number in the file now, or the file's top.
    Line(Option<u32>),
}

/// The file the panel shows in place of the changes: whole and
/// read-only, or as its diff on the branch.
struct Viewing {
    /// As shown: relative to the worktree, or for a local file, its path
    /// from the home directory.
    path: String,
    /// A local file's path, which may be outside the worktree.
    local: Option<std::path::PathBuf>,
    /// The line it was opened at or sent to, marked.
    line: Option<u32>,
    /// Which of its two views shows.
    tab: Tab,
    /// Its lines, once read.
    patch: Option<Patch>,
    /// The file's size, when larger than the [`VIEW_BYTES`] shown.
    cut: Option<u64>,
    /// What may open it outside chasm, as the menu names it.
    external: Option<&'static str>,
    /// Its whole path.
    absolute: std::path::PathBuf,
    /// A Markdown file's rendered view.
    rendered: Option<rendered::Rendered>,
    /// A Markdown file shows its source rather than rendered.
    source: bool,
    /// An image's, a video's or a document's picture, in place of lines.
    picture: Option<picture::Picture>,
    list: ListState,
    /// Over its code, a line's at the line's key.
    selection: Entity<TextSelection>,
    /// The row to bring a third of the way down the view, once the view
    /// knows its height.
    land: Option<usize>,
    /// The row to show at the top once its lines are read, coming back to
    /// it.
    top: Option<usize>,
    /// What the branch did to it.
    git: Git,
    /// The lines the branch added or changed, and those after lines it
    /// removed, by their number.
    marks: HashMap<u32, Mark>,
    /// The branch's changes asked for, to tell `git`.
    git_req: Option<(FetchId, FetchReq)>,
    /// Its patch on the branch asked for, to tell `marks`.
    marks_req: Option<(FetchId, FetchReq)>,
    /// Reading its lines, and again as the file changes: dropped with the
    /// view.
    _read: Task<()>,
}

/// Bytes of a file shown at most: the rest isn't read.
const VIEW_BYTES: u64 = 2 << 20;

/// Lines being picked with the pointer, by row of a file's diff.
struct Pick {
    path: String,
    /// The column it started in, in side by side.
    column: Option<Side>,
    from: usize,
    to: usize,
}

/// Comments sent and not yet acknowledged.
struct Sending {
    id: ActionId,
    worktree: WorktreeRef,
    to: String,
    comments: Vec<Comment>,
    /// Where among the saved comments they go back if refused.
    at: usize,
}

/// A folder project's folder, which has no changes to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoGit {
    pub project: chasm_protocol::ProjectId,
    pub name: String,
    pub path: String,
    /// It is Home, which never gets git.
    pub home: bool,
}

pub struct ChangesView {
    hub: Entity<SyncHub>,
    actions: Entity<Actions>,
    worktree: Option<WorktreeRef>,
    /// Shown instead of changes: the selection is a folder project's
    /// folder.
    folder: Option<NoGit>,
    recipient: Option<Recipient>,
    /// Only the selected chat, never the fallback recipient for comments.
    quote_target: Option<SessionId>,
    quote: crate::chat::quote::QuoteUi,
    scope: ChangeScope,
    /// The scope is the default for the worktree, not one picked: it
    /// falls back to the branch's changes when nothing is uncommitted.
    scope_default: bool,
    /// The scope shown is where the worktree's default scope landed: the
    /// uncommitted changes, or the branch's when there were none.
    scope_landed: bool,
    /// The scopes shown before, the latest last.
    kept: Vec<Kept>,
    listing: Listing,
    /// The list asked for and not answered yet: one at a time.
    listing_req: Option<(FetchId, FetchReq)>,
    /// The list changed after `listing_req` was asked: asks again.
    listing_dirty: bool,
    /// The recipient's turns in the worktree, the latest first.
    turns: Vec<TurnSummary>,
    rows: Vec<TreeRow>,
    /// The rows of `rows` the tree shows, by index: those not under a
    /// collapsed directory.
    tree_shown: Vec<usize>,
    /// The tree's directories collapsed, by path. Kept across listings
    /// and scopes of the worktree, forgotten for another worktree.
    collapsed: HashSet<String>,
    /// The selected file, by its index in the listing.
    selected: Option<usize>,
    /// Every file in one scroll, rather than the selected one.
    all_files: bool,
    /// Files folded to their header in the one scroll, by path.
    folded: HashSet<String>,
    /// The file a click in the tree went to, marked in the tree until the
    /// diff scrolls: a short file at the end can't reach the top.
    went_to: Option<usize>,
    /// The listing's files' patches read, by path.
    patches: HashMap<String, Patch>,
    /// Patches asked for, at most [`FETCHES`].
    asked: Vec<Asked>,
    /// Files whose rows showed without their patch while [`FETCHES`]
    /// were out, by index, the first drawn first.
    wanted: Vec<usize>,
    /// Counts the listings read, so a patch asked before the last one is
    /// read again.
    generation: u64,
    /// Changed images before and after, by path.
    compares: HashMap<String, picture::Compare>,
    /// Bitmaps no longer drawn, dropped from the GPU at the next frame.
    graveyard: picture::Graveyard,
    /// The file tree shows.
    tree_open: bool,
    /// Where the file tree is scrolled to.
    tree_scroll: gpui::UniformListScrollHandle,
    /// The line between the file tree and the diff.
    tree_split: tree_split::TreeSplit,
    /// Where the comments and the comment being written are in each
    /// file's diff, by path: their rows, the column each was picked in,
    /// and whether it is the one being written.
    marks: HashMap<String, Vec<(Placed, Option<Side>, bool)>>,
    /// Each shown file's rows side by side, by path, while split.
    pairs: HashMap<String, Vec<review::Pair>>,
    /// The diff is drawn side by side: asked for, with room for it.
    split_on: bool,
    /// Long lines wrap as drawn last.
    wrap_on: bool,
    /// The width of a character of code, at the last frame.
    ch: Pixels,
    /// Device pixels to a point, at the last frame.
    scale: f32,
    /// The colours of highlighted code; they don't follow the zoom.
    syntax: Option<chasm_markup_view::SyntaxColors>,
    /// The theme colour revision `syntax`, diffs, and rendered Markdown use.
    color_revision: style::ColorRevision,
    /// The panel covers the tabs.
    maximised: bool,
    /// Changes to whitespace aren't shown, nor counted.
    ignore_whitespace: bool,
    /// Test files aren't shown.
    hide_tests: bool,
    /// The diff shows side by side when there is room.
    split: bool,
    /// Long lines wrap, or scroll; none wraps them in a narrow panel.
    wrap: Option<bool>,
    /// The diff's width at the last frame, or the panel's while nothing
    /// shows a list to measure, such as with no changes.
    width: Pixels,
    /// The panel's width at the last frame.
    panel_width: std::rc::Rc<std::cell::Cell<Pixels>>,
    /// The diff's items, as `list` has them.
    items: Vec<Item>,
    list: ListState,
    /// Applied during layout so Page Up can measure rows above the viewport.
    pending_pages: i32,
    /// Over the diff's code, a line's at the line's key.
    selection: Entity<TextSelection>,
    /// How far long lines are scrolled to the left.
    scroll_x: Pixels,
    /// The panel shows, so it reads the changes again as the files change.
    watching: bool,
    /// chasmd's count of the worktree's changes as last answered.
    moved: Option<u64>,
    /// The wait for the worktree's files to change, while watching.
    watch_req: Option<(FetchId, FetchReq)>,
    /// The changes moved while a comment was being written: read again
    /// once it is added or dropped, so its line can't go from under it.
    held: bool,
    /// Comments not sent yet, by worktree.
    comments: HashMap<WorktreeRef, Vec<Comment>>,
    drafting: Option<Drafting>,
    /// The comments being written in the worktrees not shown, and their
    /// text: each comes back when its worktree shows again.
    parked: HashMap<WorktreeRef, (Drafting, String)>,
    pick: Option<Pick>,
    /// Counts the nudges of the comment being written, each shaking it.
    nudged: usize,
    /// Where to bring into view once its file's rows are read.
    going: Option<(String, Goal)>,
    /// The file shown in place of the changes.
    viewing: Option<Viewing>,
    /// What the panel showed, in order, for back and forward; it always
    /// has the place shown, at `place`.
    places: Vec<Place>,
    place: usize,
    /// The find bar, while open.
    find: Option<find::Bar>,
    /// The file bar's menu is open.
    file_menu: bool,
    /// The Markdown files switched to their source, by whole path, which
    /// show so again while the app runs.
    sources: HashSet<std::path::PathBuf>,
    /// Ids the next comment takes.
    next_id: u64,
    /// The comments are listed above the tray's bar.
    tray_open: bool,
    editor: Entity<Editor>,
    /// The editor's, which the list keeps drawn while it has the keys.
    editor_focus: FocusHandle,
    sending: Option<Sending>,
    /// What the last send came to.
    outcome: Option<(String, bool)>,
    /// The panel takes the keys back at the next render, the comment's
    /// editor having gone.
    refocus: bool,
    /// The file whose path was copied last, by path, while its button
    /// says so, and the wait until it stops.
    copied: Option<(String, Task<()>)>,
    /// A changed image at full size, over the window.
    viewer: Option<crate::chat::viewer::Viewer>,
    focus: FocusHandle,
}

impl EventEmitter<ChangesEvent> for ChangesView {}

impl crate::chat::viewer::ImageHost for ChangesView {
    fn image_viewer(&self) -> &Option<crate::chat::viewer::Viewer> {
        &self.viewer
    }

    fn image_viewer_mut(&mut self) -> &mut Option<crate::chat::viewer::Viewer> {
        &mut self.viewer
    }

    fn gallery(&mut self, _: &App) -> Vec<crate::chat::viewer::Shot> {
        (self.diff_images().into_iter())
            .map(|image| image.shot)
            .collect()
    }

    fn shot_tag(&self, shot: &crate::chat::viewer::Shot) -> Option<&'static str> {
        (self.diff_images().into_iter())
            .find(|image| image.shot.same(shot))
            .map(|image| image.side)
    }
}

impl Focusable for ChangesView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ChangesView {
    pub fn new(actions: Entity<Actions>, cx: &mut Context<Self>) -> Self {
        let hub = SyncHub::global(cx);
        cx.subscribe(&hub, |this: &mut Self, _, acked: &Acked, cx| {
            this.acked(acked, cx)
        })
        .detach();
        let list = ListState::new(0, ListAlignment::Top, px(200.));
        let view = cx.entity().downgrade();
        // The reader scrolled: the file a tree click went to is no
        // longer held marked.
        list.set_scroll_handler(move |_, _, cx| {
            let _ = view.update(cx, |this, cx| {
                if this.went_to.take().is_some() {
                    cx.notify();
                }
            });
        });
        let editor = cx.new(|cx| chasm_ui::theme::editor("", |_| comment_style(), cx));
        // Another panel's choice, or the stored one read, shows here too.
        cx.observe_global::<ChangesPrefs>(|this: &mut Self, cx| {
            this.apply_prefs(*cx.global::<ChangesPrefs>(), cx)
        })
        .detach();
        style::observe_theme_colors(cx).detach();
        let prefs = cx.try_global::<ChangesPrefs>().copied().unwrap_or_default();
        Self {
            hub,
            actions,
            worktree: None,
            folder: None,
            recipient: None,
            quote_target: None,
            quote: Default::default(),
            scope: ChangeScope::Uncommitted {},
            scope_default: true,
            scope_landed: true,
            kept: Vec::new(),
            listing: Listing::Loading,
            listing_req: None,
            listing_dirty: false,
            turns: Vec::new(),
            rows: Vec::new(),
            tree_shown: Vec::new(),
            collapsed: HashSet::new(),
            selected: None,
            all_files: prefs.all_files,
            folded: HashSet::new(),
            went_to: None,
            patches: HashMap::new(),
            asked: Vec::new(),
            wanted: Vec::new(),
            generation: 0,
            compares: HashMap::new(),
            graveyard: Default::default(),
            tree_open: true,
            tree_scroll: gpui::UniformListScrollHandle::new(),
            tree_split: tree_split::TreeSplit::default(),
            marks: HashMap::new(),
            pairs: HashMap::new(),
            split_on: false,
            wrap_on: false,
            ch: px(7.),
            scale: 2.,
            syntax: style::chat_markup(true, 1.).syntax,
            color_revision: style::ColorRevision::current(cx),
            maximised: false,
            ignore_whitespace: prefs.ignore_whitespace,
            hide_tests: prefs.hide_tests,
            split: prefs.split,
            wrap: prefs.wrap,
            width: px(0.),
            panel_width: Default::default(),
            items: Vec::new(),
            selection: code_selection(&list, cx),
            list,
            pending_pages: 0,
            scroll_x: px(0.),
            watching: false,
            moved: None,
            watch_req: None,
            held: false,
            comments: HashMap::new(),
            drafting: None,
            parked: HashMap::new(),
            pick: None,
            nudged: 0,
            going: None,
            viewing: None,
            places: vec![Place::Changes],
            place: 0,
            find: None,
            file_menu: false,
            sources: HashSet::new(),
            next_id: 0,
            tray_open: false,
            editor_focus: editor.read(cx).focus_handle(cx),
            editor,
            sending: None,
            outcome: None,
            refocus: false,
            copied: None,
            viewer: None,
            focus: cx.focus_handle(),
        }
    }

    /// Says `folder` has no changes to show, or with `None` shows those
    /// of the target set.
    pub fn set_folder(&mut self, folder: Option<NoGit>, cx: &mut Context<Self>) {
        if folder != self.folder {
            self.folder = folder;
            self.reset_places(cx);
            cx.notify();
        }
    }

    /// Why a folder project's folder has no changes, in place of them.
    fn folder_note(&self, folder: &NoGit, cx: &Context<Self>) -> AnyElement {
        let line = |text: String| {
            div()
                .max_w(style::r(380.))
                .text_center()
                .ty(style::ty::LABEL)
                .text_color(style::muted())
                .child(SharedString::from(text))
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(style::space::S8)
            .px(style::space::S20)
            .child(
                crate::icons::icon(crate::icons::Icon::Folder, style::icon::I22)
                    .text_color(style::faint()),
            )
            .child(
                div()
                    .ty(style::ty::UI)
                    .text_color(style::strong())
                    .child("No changes to show"),
            )
            .child(line(format!(
                "{} isn't a git repository, so there is no branch or uncommitted work to \
                 compare. Turns' file changes, worktrees and pull requests need git too.",
                crate::paths::tilde(&folder.path)
            )))
            .map(|d| match folder.home {
                true => d.child(line(
                    "Home stays a plain folder: Chasm never sets up git there.".into(),
                )),
                false => {
                    let project = folder.project.clone();
                    d.child(
                        crate::chat::ui::button(
                            "changes-set-up-git",
                            "",
                            crate::chat::ui::Tone::Secondary,
                            true,
                        )
                        .child(
                            crate::icons::icon(crate::icons::Icon::Plus, style::icon::I12)
                                .text_color(style::muted()),
                        )
                        .child(SharedString::from(format!("Set up git in {}", folder.name)))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(ChangesEvent::SetUpGit(project.clone()))
                        })),
                    )
                    .child(
                        div()
                            .ty(style::ty::CAPTION)
                            .text_color(style::faint())
                            .child("Runs git init and makes an empty first commit. Its files stay untracked."),
                    )
                }
            })
            .into_any_element()
    }

    /// Shows `worktree`'s changes, commenting to `recipient`, and asks
    /// for them if they aren't what it shows; true if it asked. A new
    /// worktree starts on its branch's changes; a turn of an agent no
    /// longer the recipient goes back to them too.
    pub fn set_target(
        &mut self,
        worktree: Option<WorktreeRef>,
        recipient: Option<Recipient>,
        cx: &mut Context<Self>,
    ) -> bool {
        if worktree == self.worktree && recipient == self.recipient {
            return false;
        }
        let moved = worktree != self.worktree;
        let turn_gone = match &self.scope {
            ChangeScope::Turn { session, .. } => {
                recipient.as_ref().is_none_or(|r| r.id != *session)
            }
            _ => false,
        };
        let other_agent = recipient.as_ref().map(|r| r.id) != self.recipient.as_ref().map(|r| r.id);
        // A turn starting or ending changes the turns, and the files of one
        // that ended may have settled since chasmd last said they changed.
        let turn_moved = !other_agent
            && recipient.as_ref().map(|r| r.working) != self.recipient.as_ref().map(|r| r.working);
        if moved {
            // Before the changes are put away, so they are kept as they
            // show with no file over them.
            self.reset_places(cx);
        }
        if moved || turn_gone {
            self.put_away();
        }
        let left = std::mem::replace(&mut self.worktree, worktree);
        self.recipient = recipient;
        if other_agent {
            self.turns.clear();
        }
        if moved {
            self.collapsed.clear();
            self.outcome = None;
            self.moved = None;
            self.unwatch(cx);
            self.watch(cx);
            self.park(left, cx);
            self.going = None;
        }
        if moved || turn_gone {
            self.scope = ChangeScope::Uncommitted {};
            self.scope_default = true;
            self.scope_landed = true;
            self.restore();
        }
        cx.notify();
        if moved || turn_gone || other_agent {
            self.refresh(cx);
            return true;
        }
        if turn_moved {
            self.moved_on(cx);
            return true;
        }
        false
    }

    /// The changes moved: reads them again, or once the comment being
    /// written is added or dropped.
    fn moved_on(&mut self, cx: &mut Context<Self>) {
        if self.drafting.is_some() {
            self.held = true;
        } else {
            self.refresh(cx);
        }
    }

    /// Starts or stops reading the changes again as the worktree's files
    /// change, as the panel shows or hides.
    pub fn set_watching(&mut self, watching: bool, cx: &mut Context<Self>) {
        self.watching = watching;
        if !watching {
            self.unwatch(cx);
            self.moved = None;
            let whole_file = self.viewing.as_mut().and_then(|v| v.patch.as_mut());
            for patch in self.patches.values_mut().chain(whole_file) {
                if let Patch::Ready { prepared, .. } = patch {
                    prepared.drop_styled_rows();
                }
            }
        }
        self.watch(cx);
    }

    /// Ends the wait for the files to change, if one is out. Its answer
    /// is ignored.
    fn unwatch(&mut self, cx: &mut Context<Self>) {
        if let Some((req, _)) = self.watch_req.take() {
            self.hub
                .update(cx, |hub, _| hub.fetch(FetchReq::FilesMovedEnd { req }));
        }
    }

    /// Asks chasmd to answer once the worktree's files change, unless it
    /// was asked already.
    fn watch(&mut self, cx: &mut Context<Self>) {
        if !self.watching || self.watch_req.is_some() {
            return;
        }
        let Some(worktree) = self.worktree.clone() else {
            return;
        };
        let what = FetchReq::FilesMoved {
            worktree,
            seen: self.moved.unwrap_or(0),
        };
        let me = cx.weak_entity();
        let id = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(what.clone(), me, Self::fetched));
        self.watch_req = Some((id, what));
    }

    /// The worktree's files changed, or didn't, as `body` says: reads the
    /// changes again if they did, and waits for the next change.
    fn files_moved(
        &mut self,
        body: &Result<FetchBody, chasm_protocol::FetchError>,
        cx: &mut Context<Self>,
    ) {
        match body {
            Ok(FetchBody::FilesMoved { moved }) => {
                // The first answer may follow a change the list read before
                // it missed.
                if self.moved.replace(*moved) != Some(*moved) {
                    self.moved_on(cx);
                    self.ask_git(cx);
                }
                self.watch(cx);
            }
            // Not connected, or the worktree is gone for now: asks again
            // in a while rather than at once.
            _ => {
                let asked = self.worktree.clone();
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(WATCH_RETRY).await;
                    this.update(cx, |this, cx| {
                        if this.worktree == asked {
                            this.watch(cx);
                        }
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    /// Forgets the listing with everything that refers to its files by
    /// index, so none of it outlives the files.
    fn clear(&mut self) {
        if matches!(self.going, Some((_, Goal::TurnFile))) {
            self.going = None;
        }
        self.listing = Listing::Loading;
        self.rows.clear();
        self.tree_shown.clear();
        self.selected = None;
        self.patches.clear();
        self.compares.clear();
        self.wanted.clear();
        self.went_to = None;
        self.scroll_x = px(0.);
        self.pick = None;
        self.relist();
    }

    /// Clears the panel for another target or scope, keeping what it
    /// shows of this one, if listed, to show at once when it comes back.
    fn put_away(&mut self) {
        let selected = self.selected_file().map(|f| f.path.clone());
        let top = self.list.logical_scroll_top();
        let listing = std::mem::replace(&mut self.listing, Listing::Loading);
        let patches = std::mem::take(&mut self.patches);
        let compares = std::mem::take(&mut self.compares);
        self.clear();
        let (Some(worktree), Listing::Ready(changes)) = (self.worktree.clone(), listing) else {
            return;
        };
        let scope = self.scope.clone();
        self.kept
            .retain(|k| !(k.worktree == worktree && k.scope == scope));
        self.kept.push(Kept {
            worktree,
            scope,
            default: self.scope_landed,
            turns_of: self.recipient.as_ref().map(|r| r.id),
            changes,
            patches,
            compares,
            selected,
            top,
        });
        if self.kept.len() > KEPT {
            self.kept.remove(0);
        }
    }

    /// Shows what was kept of the worktree's scope, as it was, until it
    /// is read again: a worktree shown at its default scope comes back
    /// to where that landed. True if something was kept.
    fn restore(&mut self) -> bool {
        let Some(worktree) = &self.worktree else {
            return false;
        };
        let at = (self.kept.iter())
            .rposition(|k| &k.worktree == worktree && self.scope_default && k.default)
            .or_else(|| {
                (self.kept.iter()).rposition(|k| &k.worktree == worktree && k.scope == self.scope)
            });
        let Some(at) = at else {
            return false;
        };
        let kept = self.kept.remove(at);
        if kept.scope != self.scope {
            // The default landed on the branch's changes: the uncommitted
            // ones were none.
            self.scope = kept.scope;
            self.scope_default = false;
        }
        if self.turns.is_empty() && kept.turns_of == self.recipient.as_ref().map(|r| r.id) {
            self.turns = kept.changes.turns.clone();
        }
        // Read again before they show as current.
        self.generation += 1;
        self.patches = kept.patches;
        for patch in self.patches.values_mut() {
            if let Patch::Ready { stale, .. } = patch {
                *stale = true;
            }
        }
        self.compares = kept.compares;
        self.listing = Listing::Ready(kept.changes);
        self.selected = (kept.selected).and_then(|p| self.files().iter().position(|f| f.path == p));
        self.retree();
        self.relist();
        self.list.scroll_to(kept.top);
        true
    }

    /// The list couldn't be read: nothing of the last one is drawn.
    fn failed(&mut self, why: String) {
        self.clear();
        self.going = None;
        self.listing = Listing::Failed(why);
    }

    /// Puts the comment being written away under `left`, the worktree the
    /// panel left, with its text, and brings back the one put away under
    /// the worktree it shows now.
    fn park(&mut self, left: Option<WorktreeRef>, cx: &mut Context<Self>) {
        let gone = self.drafting.take();
        let had = gone.is_some();
        // One with no text isn't kept.
        let text = self.editor.read(cx).text().to_owned();
        if let (Some(drafting), Some(left)) = (gone, left)
            && !text.trim().is_empty()
        {
            self.parked.insert(left, (drafting, text));
        }
        let back = (self.worktree.as_ref()).and_then(|w| self.parked.remove(w));
        if had || back.is_some() {
            self.refocus = true;
            let text = back.as_ref().map_or("", |(_, text)| text.as_str());
            self.editor.update(cx, |e, cx| e.set_text(text, cx));
        }
        self.drafting = back.map(|(drafting, _)| drafting);
    }

    /// Reads the changes held back while a comment was written.
    fn release(&mut self, cx: &mut Context<Self>) {
        if self.drafting.is_none() && std::mem::take(&mut self.held) {
            self.refresh(cx);
        }
    }

    /// The list the panel shows.
    fn listing_want(&self) -> Option<FetchReq> {
        Some(FetchReq::Changes {
            worktree: self.worktree.clone()?,
            scope: self.scope.clone(),
            turns_of: self.recipient.as_ref().map(|r| r.id),
            ignore_whitespace: self.ignore_whitespace,
        })
    }

    /// Asks for the scope's files again, once the list asked for before
    /// is answered.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.held = false;
        let Some(what) = self.listing_want() else {
            self.failed("No worktree is selected.".into());
            self.turns.clear();
            return cx.notify();
        };
        if self.listing_req.is_some() {
            // Its answer, if no longer wanted or older than a change,
            // asks again.
            self.listing_dirty = true;
            return;
        }
        if matches!(self.listing, Listing::Failed(_)) {
            self.listing = Listing::Loading;
        }
        let me = cx.weak_entity();
        let id = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(what.clone(), me, Self::fetched));
        self.listing_req = Some((id, what));
        cx.notify();
    }

    /// Shows `scope`, as picked: the sidebar's stats open the scope they
    /// count.
    pub fn show_scope(&mut self, scope: ChangeScope, cx: &mut Context<Self>) {
        self.show_changes(cx);
        self.set_scope(scope, cx);
    }

    /// A chat citation targets the turn just opened, even if its file
    /// list is still loading. Unlike a line jump it never changes scope.
    pub fn show_turn_file(&mut self, path: String, cx: &mut Context<Self>) {
        if self.hide_tests && review::is_test(&path) {
            self.set_tests(false, cx);
        }
        self.going = Some((path, Goal::TurnFile));
        self.arrive(cx);
    }

    /// The worktree shown and the scope of its changes.
    #[cfg(test)]
    pub(crate) fn shown(&self) -> (Option<&WorktreeRef>, &ChangeScope) {
        (self.worktree.as_ref(), &self.scope)
    }

    /// Switches between the uncommitted changes and the branch's.
    fn toggle_scope(&mut self, cx: &mut Context<Self>) {
        if self.viewing.is_some() {
            return;
        }
        self.set_scope(self.next_scope(), cx);
    }

    fn next_scope(&self) -> ChangeScope {
        match self.scope {
            ChangeScope::Uncommitted {} => ChangeScope::Branch {},
            _ => ChangeScope::Uncommitted {},
        }
    }

    /// Shows `scope`. A file shown stays over it.
    fn set_scope(&mut self, scope: ChangeScope, cx: &mut Context<Self>) {
        self.scope_default = false;
        if scope == self.scope {
            return self.refresh(cx);
        }
        self.put_away();
        self.scope = scope;
        self.scope_landed = false;
        self.restore();
        self.refresh(cx);
    }

    /// The turn the scope shows, by its index in `turns`.
    fn turn_index(&self) -> Option<usize> {
        let ChangeScope::Turn { prompt, .. } = &self.scope else {
            return None;
        };
        self.turns.iter().position(|t| t.prompt == *prompt)
    }

    fn show_turn(&mut self, index: usize, cx: &mut Context<Self>) {
        let (Some(turn), Some(recipient)) = (self.turns.get(index), &self.recipient) else {
            return;
        };
        let scope = ChangeScope::Turn {
            session: recipient.id,
            prompt: turn.prompt,
        };
        self.set_scope(scope, cx);
    }

    fn fetched(&mut self, fetched: &Fetched, cx: &mut Context<Self>) {
        if self.git_fetched(fetched, cx) {
            return;
        }
        if self
            .listing_req
            .as_ref()
            .is_some_and(|(id, _)| *id == fetched.req)
        {
            let (_, asked) = self.listing_req.take().expect("checked");
            let dirty = std::mem::take(&mut self.listing_dirty);
            if Some(&asked) != self.listing_want().as_ref() {
                return self.refresh(cx);
            }
            match &fetched.body {
                Ok(FetchBody::Changes { changes }) => self.listed(changes.clone(), cx),
                Ok(other) => self.failed(format!("chasmd answered {other:?}")),
                Err(e) => self.failed(fetch_error(e)),
            }
            if dirty {
                self.refresh(cx);
            }
            cx.notify();
        } else if let Some(at) = self.asked.iter().position(|a| a.id == fetched.req) {
            let asked = self.asked.remove(at);
            self.patched(asked, &fetched.body);
            self.arrive(cx);
            self.refind(cx);
            self.pump(cx);
            self.prefetch(cx);
            cx.notify();
        } else if self
            .watch_req
            .as_ref()
            .is_some_and(|(id, _)| *id == fetched.req)
        {
            self.watch_req = None;
            self.files_moved(&fetched.body, cx);
        }
    }

    fn listed(&mut self, changes: Changes, cx: &mut Context<Self>) {
        self.turns = changes.turns.clone();
        if std::mem::take(&mut self.scope_default)
            && self.scope == (ChangeScope::Uncommitted {})
            && changes.files.is_empty()
            && changes.omitted == 0
            && changes.unavailable.is_none()
        {
            // Nothing of the uncommitted changes shown, if kept, is kept
            // again: they are gone.
            self.clear();
            self.set_scope(ChangeScope::Branch {}, cx);
            self.scope_landed = true;
            return;
        }
        if changes.turn_gone {
            // A rewind discarded the turn shown: the latest left, else the
            // branch's changes.
            let latest = self.turns.first().zip(self.recipient.as_ref());
            let scope = latest.map_or(ChangeScope::Branch {}, |(turn, to)| ChangeScope::Turn {
                session: to.id,
                prompt: turn.prompt,
            });
            return self.set_scope(scope, cx);
        }
        // The file shown stays shown while it is still listed.
        let path = self.selected_file().map(|f| f.path.clone());
        // The files may have changed since their patches were read: they
        // show as read until read again.
        self.generation += 1;
        let listed: HashSet<&str> = changes.files.iter().map(|f| f.path.as_str()).collect();
        self.patches.retain(|path, patch| {
            if let Patch::Ready { stale, .. } = patch {
                *stale = true;
            }
            matches!(patch, Patch::Ready { .. }) && listed.contains(path.as_str())
        });
        self.compares
            .retain(|path, _| listed.contains(path.as_str()));
        self.wanted.clear();
        self.went_to = None;
        self.listing = Listing::Ready(changes);
        self.selected = path.and_then(|p| self.files().iter().position(|f| f.path == p));
        self.retree();
        self.relist();
        self.arrive(cx);
        self.settle_tab(cx);
        self.refind(cx);
        cx.notify();
    }

    /// Builds the file tree from the files shown, and selects the first
    /// if the selected one isn't.
    fn retree(&mut self) {
        let shown: Vec<(usize, &str)> = (self.files().iter().enumerate())
            .filter(|(_, f)| !(self.hide_tests && review::is_test(&f.path)))
            .map(|(i, f)| (i, f.path.as_str()))
            .collect();
        let paths: Vec<&str> = shown.iter().map(|(_, p)| *p).collect();
        let mut rows = tree::rows(&paths);
        for row in &mut rows {
            if let TreeRow::File { index, .. } = row {
                *index = shown[*index].0;
            }
        }
        let first = rows.iter().find_map(|r| match r {
            TreeRow::File { index, .. } => Some(*index),
            TreeRow::Dir { .. } => None,
        });
        let kept = |index: &usize| {
            (rows.iter()).any(|r| matches!(r, TreeRow::File { index: i, .. } if i == index))
        };
        self.selected = self.selected.filter(kept).or(first);
        self.rows = rows;
        self.tree_shown = tree::visible(&self.rows, &self.collapsed);
    }

    /// Collapses the tree's directory at `path`, hiding what is under it
    /// in the tree, or expands it. The diff still shows its files.
    fn toggle_dir(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(path) {
            self.collapsed.insert(path.to_owned());
        }
        self.tree_shown = tree::visible(&self.rows, &self.collapsed);
        cx.notify();
    }

    /// The test files listed, by index.
    fn tests(&self) -> usize {
        self.files()
            .iter()
            .filter(|f| review::is_test(&f.path))
            .count()
    }

    /// Hides whitespace changes, or shows them again: every patch and the
    /// counts are read again.
    fn set_whitespace(&mut self, ignore: bool, cx: &mut Context<Self>) {
        if ignore == self.ignore_whitespace {
            return;
        }
        self.ignore_whitespace = ignore;
        self.kept.clear();
        self.patches.clear();
        self.wanted.clear();
        self.relist();
        self.refresh(cx);
        self.store_prefs(cx);
        cx.notify();
    }

    /// Hides test files, or shows them again.
    fn set_tests(&mut self, hide: bool, cx: &mut Context<Self>) {
        if hide == self.hide_tests {
            return;
        }
        self.hide_tests = hide;
        self.retree();
        self.relist();
        self.store_prefs(cx);
        cx.notify();
    }

    /// Shows the diff side by side when there is room, or stacked.
    fn set_split(&mut self, split: bool, cx: &mut Context<Self>) {
        self.split = split;
        self.store_prefs(cx);
        cx.notify();
    }

    /// Wraps long lines, or scrolls them.
    fn set_wrap(&mut self, wrap: bool, cx: &mut Context<Self>) {
        self.wrap = Some(wrap);
        self.store_prefs(cx);
        cx.notify();
    }

    /// The toolbar's choices as they are.
    fn prefs(&self) -> ChangesPrefs {
        ChangesPrefs {
            all_files: self.all_files,
            split: self.split,
            wrap: self.wrap,
            ignore_whitespace: self.ignore_whitespace,
            hide_tests: self.hide_tests,
        }
    }

    /// Makes the toolbar's choices every panel's, which the shell stores.
    fn store_prefs(&self, cx: &mut Context<Self>) {
        let prefs = self.prefs();
        if cx.try_global::<ChangesPrefs>() != Some(&prefs) {
            cx.set_global(prefs);
        }
    }

    /// Takes the choices made in another panel, or read from the store.
    fn apply_prefs(&mut self, prefs: ChangesPrefs, cx: &mut Context<Self>) {
        if prefs == self.prefs() {
            return;
        }
        self.split = prefs.split;
        self.wrap = prefs.wrap;
        self.set_all_files(prefs.all_files, cx);
        self.set_whitespace(prefs.ignore_whitespace, cx);
        self.set_tests(prefs.hide_tests, cx);
        cx.notify();
    }

    /// The width side by side needs: two gutters and two columns of code.
    fn split_fits(&self, ch: Pixels) -> bool {
        self.width >= ch * (2. * (GUTTER + SPLIT_COLUMNS))
    }

    /// Long lines wrap: always side by side; in a narrow panel unless
    /// turned off.
    fn wrapping(&self, split: bool) -> bool {
        split
            || self
                .wrap
                .unwrap_or(self.width > px(0.) && self.width < px(WRAP_UNDER))
    }

    /// The panel is too narrow for its title and the totals.
    fn narrow(&self) -> bool {
        self.width > px(0.) && self.width < px(NARROW)
    }

    /// The panel covers the tabs, or sits beside them.
    pub fn set_maximised(&mut self, max: bool, cx: &mut Context<Self>) {
        self.maximised = max;
        cx.notify();
    }

    fn files(&self) -> &[ChangedFile] {
        match &self.listing {
            Listing::Ready(changes) => &changes.files,
            _ => &[],
        }
    }

    /// The file the tree marks: in the one scroll, the one a click went
    /// to until the diff scrolls, else the one at the top.
    fn current(&self) -> Option<usize> {
        if !self.one_scroll() {
            return self.selected;
        }
        (self.went_to)
            .or_else(|| (self.items.get(self.list.logical_scroll_top().item_ix)).map(|i| i.file()))
    }

    fn selected_file(&self) -> Option<&ChangedFile> {
        self.files().get(self.selected?)
    }

    /// Shows the file at `index` of the list: alone, from its top, or in
    /// the one scroll, unfolded at the top. A comment being written stays
    /// if the file does.
    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(path) = self.files().get(index).map(|f| f.path.clone()) else {
            return;
        };
        if !self.all_files && self.selected != Some(index) {
            self.scroll_x = px(0.);
        }
        self.selected = Some(index);
        self.folded.remove(&path);
        self.relist();
        if self.all_files {
            self.went_to = Some(index);
            if let Some(at) = self.items.iter().position(|i| *i == Item::Header(index)) {
                self.list.scroll_to(ListOffset {
                    item_ix: at,
                    offset_in_item: px(0.),
                });
            }
        } else {
            self.list.scroll_to(ListOffset::default());
        }
        self.prefetch(cx);
        cx.notify();
    }

    /// Shows every file in one scroll, or the selected one alone.
    fn set_all_files(&mut self, all: bool, cx: &mut Context<Self>) {
        if all == self.all_files {
            return;
        }
        self.all_files = all;
        self.relist();
        match self.selected {
            Some(index) if all => self.select(index, cx),
            _ => self.list.scroll_to(ListOffset::default()),
        }
        self.store_prefs(cx);
        cx.notify();
    }

    /// Folds or unfolds the file at `index` in the one scroll.
    fn fold(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(path) = self.files().get(index).map(|f| f.path.clone()) else {
            return;
        };
        if !self.folded.remove(&path) {
            self.folded.insert(path);
        }
        self.relist_file(index);
        cx.notify();
    }

    /// The files the diff shows, in the tree's order.
    fn shown_files(&self) -> Vec<usize> {
        let files = self.files().len();
        if !self.one_scroll() {
            return self
                .selected
                .filter(|index| *index < files)
                .into_iter()
                .collect();
        }
        (self.rows.iter())
            .filter_map(|row| match row {
                TreeRow::File { index, .. } if *index < files => Some(*index),
                _ => None,
            })
            .collect()
    }

    /// Brings the list's items up to date with the files shown and their
    /// patches, keeping the row at the top where it is.
    fn relist(&mut self) {
        let files = self.files().len();
        self.selected = self.selected.filter(|index| *index < files);
        if files == 0 {
            self.rows.clear();
            self.tree_shown.clear();
        }
        let mut items = Vec::new();
        let mut marks = HashMap::new();
        let mut pairs = HashMap::new();
        for index in self.shown_files() {
            let Some(file) = self.files().get(index) else {
                continue;
            };
            let listed = self.file_items(index);
            items.extend(listed.items);
            let path = &file.path;
            if let Some(m) = listed.marks {
                marks.insert(path.clone(), m);
            }
            if let Some(p) = listed.pairs {
                pairs.insert(path.clone(), p);
            }
        }
        self.marks = marks;
        self.replace(0..self.items.len(), items, |all| *all = pairs);
    }

    /// Brings the items of the file at `index` up to date, if it is
    /// shown, leaving the other files' as they are; where its items are
    /// after.
    fn relist_file(&mut self, index: usize) -> Option<Range<usize>> {
        let path = self.files().get(index)?.path.clone();
        let start = self.items.iter().position(|i| *i == Item::Header(index))?;
        let end = (self.items[start + 1..].iter())
            .position(|i| matches!(i, Item::Header(_)))
            .map_or(self.items.len(), |n| start + 1 + n);
        let listed = self.file_items(index);
        let len = listed.items.len();
        match listed.marks {
            Some(m) => self.marks.insert(path.clone(), m),
            None => self.marks.remove(&path),
        };
        self.replace(start..end, listed.items, |all| match listed.pairs {
            Some(p) => {
                all.insert(path, p);
            }
            None => {
                all.remove(&path);
            }
        });
        Some(start..start + len)
    }

    /// Brings the items of the file at `path` up to date, if it is shown.
    fn relist_path(&mut self, path: &str) {
        if let Some(index) = self.files().iter().position(|f| f.path == path) {
            self.relist_file(index);
        }
    }

    /// The items of the file at `index`, and, once its rows are read,
    /// where its comments are and, side by side, its pairs.
    fn file_items(&self, index: usize) -> FileItems {
        let none = |items| FileItems {
            items,
            marks: None,
            pairs: None,
        };
        let Some(file) = self.files().get(index) else {
            return none(Vec::new());
        };
        let mut items = vec![Item::Header(index)];
        let path = &file.path;
        if self.one_scroll() && self.folded.contains(path) {
            return none(items);
        }
        if self.ignore_whitespace && file.whitespace_only {
            items.push(Item::Whitespace(index));
            return none(items);
        }
        let Some(Patch::Ready { prepared, .. }) = self.patches.get(path) else {
            items.push(Item::Note(index));
            return none(items);
        };
        let (under, marks) = under(
            path,
            self.comments_on(path),
            self.drafting.as_ref(),
            prepared,
        );
        let cards = |items: &mut Vec<Item>, rows: [Option<usize>; 2]| {
            let on = (under.iter()).filter(|(at, _)| rows[0] == Some(*at) || rows[1] == Some(*at));
            items.extend(on.map(|(_, what)| match what {
                Some(id) => Item::Card(index, *id),
                None => Item::Draft(index),
            }));
        };
        let mut pairs = None;
        if self.split_on {
            let split = review::pairs(prepared);
            for (k, pair) in split.iter().enumerate() {
                items.push(Item::Pair(index, k));
                // A comment opens under the pair its last line is in.
                let rows = if pair.old == pair.new {
                    [pair.old, None]
                } else {
                    [pair.old, pair.new]
                };
                cards(&mut items, rows);
            }
            pairs = Some(split);
        } else {
            for row in 0..prepared.rows.len() {
                items.push(Item::Row(index, row));
                cards(&mut items, [Some(row), None]);
            }
        }
        if prepared.hidden > 0 {
            items.push(Item::More(index));
        }
        FileItems {
            items,
            marks: Some(marks),
            pairs,
        }
    }

    /// Puts `items` in place of the list's items in `range`, keeping the
    /// row at the top where it is; `pairs` brings the pairs up to date
    /// with them.
    fn replace(
        &mut self,
        range: Range<usize>,
        items: Vec<Item>,
        pairs: impl FnOnce(&mut HashMap<String, Vec<review::Pair>>),
    ) {
        // Only the items between the ends they share change.
        let old = &self.items[range.clone()];
        let head = old.iter().zip(&items).take_while(|(a, b)| a == b).count();
        let tail = (old[head..].iter().rev())
            .zip(items[head..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let gone = range.start + head..range.end - tail;
        let changed = &items[head..items.len() - tail];
        // The row at the top stays there, as its own item or its pair's
        // when side by side turned on or off. A pair is found by its row:
        // its index may now be another pair's, in the ends shared.
        let top = self.list.logical_scroll_top();
        let row_of = |item: Item, pairs: &HashMap<String, Vec<review::Pair>>| match item {
            Item::Row(f, r) => Some((f, r)),
            Item::Pair(f, k) => {
                let pair = pairs.get(&self.files().get(f)?.path)?.get(k)?;
                Some((f, pair.new.or(pair.old)?))
            }
            _ => None,
        };
        let was = (self.items.get(top.item_ix)).filter(|_| gone.contains(&top.item_ix));
        let was_row = was.and_then(|item| row_of(*item, &self.pairs));
        let was = was.copied();
        pairs(&mut self.pairs);
        let kept = was.and_then(|item| {
            let row = || {
                let (f, r) = was_row?;
                let path = &self.files().get(f)?.path;
                let k = (self.pairs.get(path))
                    .and_then(|p| p.iter().position(|p| p.old == Some(r) || p.new == Some(r)));
                (items.iter())
                    .position(|i| *i == Item::Row(f, r) || Some(*i) == k.map(|k| Item::Pair(f, k)))
            };
            row().or_else(|| items.iter().position(|i| *i == item))
        });
        if gone.is_empty() && changed.is_empty() {
            return;
        }
        if self.items.is_empty() {
            // A list filling from empty starts at its top: the list would
            // keep a scroll at its start after the items put there.
            self.list.reset(0);
        }
        let focus = self.editor_focus.clone();
        self.list.splice_focusable(
            gone.clone(),
            (changed.iter()).map(|item| matches!(item, Item::Draft(_)).then(|| focus.clone())),
        );
        if let Some(at) = kept {
            self.list.scroll_to(ListOffset {
                item_ix: range.start + at,
                offset_in_item: top.offset_in_item,
            });
        }
        self.items.splice(gone, changed.iter().copied());
    }

    /// The patch of the file at `index` of the listing as the panel asks
    /// for it.
    fn patch_want(&self, index: usize) -> Option<FetchReq> {
        let file = self.files().get(index)?;
        Some(FetchReq::ChangedFile {
            worktree: self.worktree.clone()?,
            scope: self.scope.clone(),
            path: file.path.clone(),
            old_path: file.old_path.clone(),
            ignore_whitespace: self.ignore_whitespace,
        })
    }

    /// The file at `index` showed: asks for its patch unless it has one
    /// read since the files last changed, or it is asked for already.
    /// Past [`FETCHES`], it waits its turn.
    fn want(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(file) = self.files().get(index) else {
            return;
        };
        if self.ignore_whitespace && file.whitespace_only {
            return;
        }
        if file.lines.is_none() {
            let note = Patch::Note("A binary file: its changes aren't shown.".into());
            self.patches.insert(file.path.clone(), note);
            return;
        }
        if matches!(
            self.patches.get(&file.path),
            Some(Patch::Note(_) | Patch::Ready { stale: false, .. })
        ) || (self.asked.iter()).any(|a| Some(&a.what) == self.patch_want(index).as_ref())
        {
            return;
        }
        if self.asked.len() >= FETCHES {
            if !self.wanted.contains(&index) {
                self.wanted.push(index);
            }
            return;
        }
        let Some(what) = self.patch_want(index) else {
            return;
        };
        let me = cx.weak_entity();
        let id = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(what.clone(), me, Self::fetched));
        self.asked.push(Asked {
            id,
            what,
            generation: self.generation,
        });
    }

    /// Asks for the patches of the files next to the selected one, the
    /// nearest first, once the selected one's is in, so picking one shows
    /// it with no wait. Only files with no patch at all are asked for: one
    /// read before is shown as it was while it is read again. A fetch is
    /// always left free for the file picked next.
    fn prefetch(&mut self, cx: &mut Context<Self>) {
        if self.one_scroll() || self.viewing.is_some() {
            return;
        }
        let Some(selected) = self.selected else {
            return;
        };
        let Some(file) = self.files().get(selected) else {
            return;
        };
        if !self.patches.contains_key(&file.path) {
            return;
        }
        let order: Vec<usize> = (self.rows.iter())
            .filter_map(|row| match row {
                TreeRow::File { index, .. } => Some(*index),
                TreeRow::Dir { .. } => None,
            })
            .collect();
        let Some(at) = order.iter().position(|i| *i == selected) else {
            return;
        };
        for step in 1..=PREFETCH {
            let around = [at.checked_add(step), at.checked_sub(step)];
            for index in around.into_iter().flatten().filter_map(|i| order.get(i)) {
                if self.asked.len() + 1 >= FETCHES {
                    return;
                }
                let has =
                    (self.files().get(*index)).is_none_or(|f| self.patches.contains_key(&f.path));
                if !has {
                    self.want(*index, cx);
                }
            }
        }
    }

    /// Asks for the patches waiting their turn, as fetches come back.
    fn pump(&mut self, cx: &mut Context<Self>) {
        while self.asked.len() < FETCHES && !self.wanted.is_empty() {
            let index = self.wanted.remove(0);
            self.want(index, cx);
        }
    }

    /// A patch came back: kept if it is still the one the panel would ask
    /// for, as read before a change if the files changed since it was asked.
    fn patched(&mut self, asked: Asked, body: &Result<FetchBody, chasm_protocol::FetchError>) {
        let FetchReq::ChangedFile { path, .. } = &asked.what else {
            return;
        };
        let Some(index) = self.files().iter().position(|f| f.path == *path) else {
            return;
        };
        if self.patch_want(index).as_ref() != Some(&asked.what) {
            return;
        }
        let patch = match body {
            Ok(FetchBody::ChangedFile { patch }) => prepare(path, patch),
            Ok(other) => Patch::Note(format!("chasmd answered {other:?}")),
            Err(e) => Patch::Note(format!("It can't be shown: {}", fetch_error(e))),
        };
        let patch = match patch {
            Patch::Ready {
                prepared, widest, ..
            } => Patch::Ready {
                prepared,
                widest,
                stale: asked.generation != self.generation,
            },
            note => note,
        };
        self.patches.insert(path.clone(), patch);
        // Its rows may have changed in place.
        if let Some(items) = self.relist_file(index) {
            self.list.remeasure_items(items);
        }
    }

    /// Every file shows in one scroll: asked for, and no file is shown
    /// in place of the changes, whose diff shows alone.
    fn one_scroll(&self) -> bool {
        self.all_files && self.viewing.is_none()
    }

    /// Brings the lines of `anchor` in the file at `path` into view: on
    /// the branch's changes if this scope hasn't the file, unfolded, once
    /// its rows are read.
    fn go(&mut self, path: String, anchor: Anchor, cx: &mut Context<Self>) {
        self.go_to(path, Goal::Comment(anchor), cx);
    }

    /// Goes to `goal` in the file at `path`: a line on the branch's
    /// changes, a comment in this scope if it has the file.
    fn go_to(&mut self, path: String, goal: Goal, cx: &mut Context<Self>) {
        // The diff of the file shown is where its own comments are.
        let here = (self.viewing.as_ref()).is_some_and(|v| v.tab == Tab::Diff && v.path == path);
        if !here {
            self.show_changes(cx);
        }
        if self.hide_tests && review::is_test(&path) {
            self.set_tests(false, cx);
        }
        let branch = matches!(goal, Goal::Line(_)) || !self.files().iter().any(|f| f.path == path);
        self.going = Some((path, goal));
        if branch && self.scope != (ChangeScope::Branch {}) {
            return self.set_scope(ChangeScope::Branch {}, cx);
        }
        self.arrive(cx);
    }

    /// Where `goal` is in the rows read of the file at `path`.
    fn goal_rows(&self, path: &str, goal: &Goal) -> Option<Placed> {
        let Some(Patch::Ready { prepared, .. }) = self.patches.get(path) else {
            return None;
        };
        match goal {
            Goal::TurnFile => None,
            Goal::Comment(anchor) => review::place(prepared, anchor),
            Goal::Line(line) => {
                let row = match line {
                    Some(line) => review::nearest_row(prepared, *line)?,
                    None => 0,
                };
                Some(Placed {
                    a: row,
                    b: row,
                    stale: false,
                })
            }
        }
    }

    /// Goes where [`Self::go_to`] was asked to, if its file is listed;
    /// when its rows are read, scrolls them into view.
    fn arrive(&mut self, cx: &mut Context<Self>) {
        let Some((path, goal)) = &self.going else {
            return;
        };
        let Some(index) = self.files().iter().position(|f| f.path == *path) else {
            // A list being read again may have it.
            if matches!(self.listing, Listing::Ready(_)) && self.listing_req.is_none() {
                self.going = None;
            }
            return;
        };
        if matches!(goal, Goal::TurnFile) {
            self.going = None;
            return self.select(index, cx);
        }
        let path = path.clone();
        if self.one_scroll() {
            if self.folded.remove(&path) {
                self.relist_file(index);
            }
        } else if self.selected != Some(index) {
            self.selected = Some(index);
            self.scroll_x = px(0.);
            self.relist();
        }
        self.went_to = self.one_scroll().then_some(index);
        let Some((_, goal)) = &self.going else {
            return;
        };
        let Some(placed) = self.goal_rows(&path, goal) else {
            // Its rows aren't read yet: drawing its note reads them.
            if let Some(at) = self.items.iter().position(|i| *i == Item::Header(index)) {
                self.list.scroll_to(ListOffset {
                    item_ix: at,
                    offset_in_item: px(0.),
                });
            }
            let whitespace_only = self.files()[index].whitespace_only;
            let read = matches!(
                self.patches.get(&path),
                Some(Patch::Ready { .. } | Patch::Note(_))
            );
            if self.ignore_whitespace && (read || whitespace_only) {
                // Its lines may be whitespace changes: shown, they come
                // back in the patch read again.
                return self.set_whitespace(false, cx);
            }
            if read {
                self.going = None;
            }
            return cx.notify();
        };
        self.going = None;
        if let Some(at) = self.item_of(index, &path, placed.a) {
            // A few rows above it show what leads to it, in its file.
            let header = (self.items.iter()).position(|i| *i == Item::Header(index));
            self.list.scroll_to(ListOffset {
                item_ix: at.saturating_sub(3).max(header.unwrap_or(0)),
                offset_in_item: px(0.),
            });
        }
        cx.notify();
    }

    /// The file in view and the line to open it at, with the worktree it
    /// is in: the file viewed, at its marked line until it scrolls away,
    /// else its first line in view; or the diff's file at the top, at the
    /// first line of the file now in view. A deleted file has no line.
    pub fn file_in_view(&self) -> Option<InView> {
        let first_new = |prepared: &Prepared, from: usize| {
            (from..prepared.rows.len()).find_map(|row| review::line(prepared, row)?.new)
        };
        if let Some(viewing) = self.whole() {
            // A local file is in whichever worktree holds it, if any.
            let (path, worktree) = match &viewing.local {
                Some(local) => (local.clone(), None),
                None => {
                    let worktree = self.worktree.clone()?;
                    let path = std::path::Path::new(&worktree.path).join(&viewing.path);
                    (path, Some(worktree))
                }
            };
            if let Some(rendered) = self.rendered() {
                return Some((path, rendered.top_line().or(viewing.line), worktree));
            }
            let Some(Patch::Ready { prepared, .. }) = &viewing.patch else {
                return Some((path, viewing.line, worktree));
            };
            // The line it was opened at while that is in view, else the
            // first line in view.
            let list = &viewing.list;
            let top = list.logical_scroll_top().item_ix;
            let marked = viewing.line.and_then(|l| review::nearest_row(prepared, l));
            let marked_in_view = marked.is_some_and(|row| {
                row >= top
                    && (list.bounds_for_item(row))
                        .is_some_and(|b| b.top() < list.viewport_bounds().bottom())
            });
            let line = match marked {
                // The line the mark is on: the last one, past the file's end.
                Some(row) if marked_in_view => first_new(prepared, row).or(viewing.line),
                _ => first_new(prepared, top),
            };
            return Some((path, line, worktree));
        }
        let worktree = self.worktree.as_ref()?;
        let index = self.current()?;
        let file = self.files().get(index)?;
        let path = std::path::Path::new(&worktree.path).join(&file.path);
        let Some(Patch::Ready { prepared, .. }) = self.patches.get(&file.path) else {
            return Some((path, None, Some(worktree.clone())));
        };
        // The first new line from the top of the view, past comments and
        // lines only the old side has.
        let pairs = self.pairs.get(&file.path);
        let top = self.list.logical_scroll_top().item_ix;
        let rows = (self.items.iter().skip(top))
            .take_while(|item| item.file() == index)
            .filter_map(|item| match *item {
                Item::Row(_, row) => Some(row),
                Item::Pair(_, k) => pairs.and_then(|p| p.get(k)).and_then(|p| p.new),
                _ => None,
            });
        let line = (rows.clone())
            .find_map(|row| review::line(prepared, row)?.new)
            .or_else(|| first_new(prepared, rows.last().unwrap_or(0)));
        Some((path, line, Some(worktree.clone())))
    }

    /// The item drawing row `row` of the file at `index`, `path`: its own,
    /// or side by side, its pair's.
    fn item_of(&self, index: usize, path: &str, row: usize) -> Option<usize> {
        let pair = (self.pairs.get(path)).and_then(|pairs| {
            pairs
                .iter()
                .position(|p| p.old == Some(row) || p.new == Some(row))
        });
        (self.items.iter()).position(|i| match *i {
            Item::Row(f, r) => f == index && r == row,
            Item::Pair(f, k) => f == index && Some(k) == pair,
            _ => false,
        })
    }

    /// The scope as a comment's prompt names it.
    fn scope_label(&self) -> String {
        match &self.scope {
            ChangeScope::Branch {} => "the branch's changes".into(),
            ChangeScope::Uncommitted {} => "the uncommitted changes".into(),
            ChangeScope::Turn { .. } => match self.turn_index().map(|i| &self.turns[i]) {
                Some(turn) => format!("the changes of the turn “{}”", turn.title),
                None => "the changes of one turn".into(),
            },
        }
    }
}

/// The saved comments (by id) and the comment being written (none) on a
/// file's diff, by the row they go under; and where they are.
#[allow(clippy::type_complexity)]
fn under<'a>(
    path: &str,
    comments: impl Iterator<Item = &'a Comment>,
    drafting: Option<&Drafting>,
    prepared: &Prepared,
) -> (Vec<(usize, Option<u64>)>, Vec<(Placed, Option<Side>, bool)>) {
    let editing = drafting.and_then(|d| d.edit);
    let mut under = Vec::new();
    let mut marks = Vec::new();
    for c in comments.filter(|c| Some(c.id) != editing) {
        if let Some(placed) = review::place(prepared, &c.anchor).filter(|p| !p.stale) {
            under.push((placed.b, Some(c.id)));
            marks.push((placed, c.anchor.side, false));
        }
    }
    if let Some(drafting) = drafting.filter(|d| d.path == path)
        && let Some(placed) = review::place(prepared, &drafting.anchor).filter(|p| !p.stale)
    {
        under.push((placed.b, None));
        marks.push((placed, drafting.anchor.side, true));
    }
    // Stable: comments in the order written, the draft after them.
    under.sort_by_key(|(row, _)| *row);
    (under, marks)
}

/// `patch` of the file at `path`, ready to draw.
fn prepare(path: &str, patch: &FilePatch) -> Patch {
    match patch {
        FilePatch::Hunks { hunks, truncated } => {
            let mut prepared = Prepared::capped(path, &diff::patch_hunks(hunks), usize::MAX);
            if *truncated {
                // The cut-off lines aren't counted, only said to be.
                prepared.hidden = prepared.hidden.max(1);
            }
            ready(prepared)
        }
        FilePatch::Binary {} => Patch::Note("A binary file: its changes aren't shown.".into()),
        FilePatch::TooLarge {} => Patch::Note("Its changes are too large to show.".into()),
        FilePatch::Unchanged {} => {
            Patch::Note("Its content is the same; only its mode or path changed.".into())
        }
    }
}

/// `prepared`, ready to draw.
fn ready(prepared: Prepared) -> Patch {
    let widest = (0..prepared.rows.len())
        .filter_map(|row| prepared.text(row))
        .map(|text| text.chars().count())
        .max()
        .unwrap_or(0);
    Patch::Ready {
        prepared: Box::new(prepared),
        widest,
        stale: false,
    }
}

/// The lines of the file at `path` in the worktree at `root`; why not
/// for one that can't be shown, or leads out of the worktree through a
/// link.
fn read_whole(root: &std::path::Path, path: &str) -> Result<Text, &'static str> {
    read_text(&within(root, path)?)
}

/// The file at `path` in the worktree at `root`, unless a link leads out
/// of the worktree.
fn within(root: &std::path::Path, path: &str) -> Result<std::path::PathBuf, &'static str> {
    let (Ok(root), Ok(file)) = (
        chasm_core::os::canonicalize(root),
        chasm_core::os::canonicalize(root.join(path)),
    ) else {
        return Err(UNREADABLE);
    };
    if !file.starts_with(&root) {
        return Err("The file is outside the worktree.");
    }
    Ok(file)
}

const UNREADABLE: &str = "The file can't be read.";

/// A text file's lines, as far as they are shown.
#[derive(Debug)]
struct Text {
    lines: Vec<String>,
    /// The file's size, when larger than the [`VIEW_BYTES`] read.
    cut: Option<u64>,
}

/// The lines of the text file at `path`, its first [`VIEW_BYTES`] if
/// larger; why not for one that isn't a regular file of UTF-8 text. It
/// only ever reads the file.
fn read_text(path: &std::path::Path) -> Result<Text, &'static str> {
    use std::io::Read as _;

    if !std::fs::metadata(path).map_err(|_| UNREADABLE)?.is_file() {
        return Err("It isn't a file.");
    }
    // Not blocking on a pipe put in the file's place since.
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.read(true).open(path).map_err(|_| UNREADABLE)?;
    let meta = file.metadata().map_err(|_| UNREADABLE)?;
    if !meta.is_file() {
        return Err("It isn't a file.");
    }
    let mut bytes = Vec::new();
    file.take(VIEW_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNREADABLE)?;
    let cut = (bytes.len() as u64 > VIEW_BYTES).then(|| meta.len().max(VIEW_BYTES + 1));
    bytes.truncate(VIEW_BYTES as usize);
    let binary = "A binary file: it isn't shown.";
    if bytes.contains(&0) {
        return Err(binary);
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        // The cut may split a character.
        Err(e) if cut.is_some() && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).expect("valid")
        }
        Err(_) => {
            return Err("The file isn't UTF-8 text: it isn't shown.");
        }
    };
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if lines.is_empty() {
        return Err("The file is empty.");
    }
    Ok(Text { lines, cut })
}

/// The file at `path` as `read`, ready to show, and its size if cut.
fn shown_whole(path: &str, read: Result<Text, &'static str>) -> (Patch, Option<u64>) {
    match read {
        Ok(text) => (whole(path, text.lines), text.cut),
        Err(why) => (Patch::Note(why.to_owned()), None),
    }
}

/// `lines` of the file at `path` as a diff that changed none of them.
fn whole(path: &str, lines: Vec<String>) -> Patch {
    let hunk = diff::Hunk {
        start: Some((1, 1)),
        lines: (lines.into_iter())
            .map(|line| (diff::Sign::Same, line))
            .collect(),
    };
    ready(Prepared::capped(path, &[hunk], usize::MAX))
}

/// A selection over the code of the lines in `list`, which the pane draws
/// again as it changes.
fn code_selection(list: &ListState, cx: &mut Context<ChangesView>) -> Entity<TextSelection> {
    let selection = cx.new(|cx| {
        let mut selection = TextSelection::new(cx);
        selection.set_scroller(Some(Scroller::List(list.clone())));
        let (found, current) = chasm_ui::find_bar::found_colors();
        selection.set_found_colors(found, current);
        selection
    });
    cx.observe(&selection, |_, _, cx| cx.notify()).detach();
    selection
}

/// A comment's card where it opens: `right`, under the right column of
/// side by side. A press on it, as into its field, selects no code.
fn beside(right: bool, card: impl IntoElement) -> AnyElement {
    div()
        .w_full()
        .when(right, |d| d.pl(relative(0.5)))
        .child(
            div()
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(card),
        )
        .into_any_element()
}

/// A 26px icon button of the controls row, lit while `on`.
fn control(
    id: &'static str,
    glyph: crate::icons::Icon,
    on: bool,
    enabled: bool,
    tip: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let tip: SharedString = tip.into();
    let color = match (on, enabled) {
        (_, false) => style::alpha(style::muted(), 0.35),
        (true, true) => style::accent(),
        (false, true) => style::muted(),
    };
    div()
        .id(id)
        .flex_none()
        .size(style::height::H26)
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::radius::R6)
        .text_color(color)
        .when(on && enabled, |d| d.bg(style::alpha(style::accent(), 0.14)))
        .when(enabled, |d| d.cursor_pointer().tinted())
        .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
        .child(crate::icons::icon(glyph, style::icon::I14).text_color(color))
}

/// A comment's card under its lines.
fn bubble() -> gpui::Div {
    div()
        .mt(style::space::S4)
        .mb(style::space::S8)
        .mr(style::space::S12)
        .ml(style::space::S10)
        .max_w(style::r(560.))
        .px(style::space::S10)
        .py(style::space::S8)
        .relative()
        .rounded(style::radius::R6)
        .border_1()
        .border_color(style::edge())
        .bg(style::panel2())
        .ty(style::ty::UI)
        .whitespace_normal()
        // The accent edge of a comment, inside its border.
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px(2.))
                .rounded_l(style::radius::R6)
                .bg(style::accent()),
        )
}

/// `text` cut to `max` characters, an ellipsis ending it if cut.
fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// The comment editor's text: two rows, growing to eight.
fn comment_style() -> EditorStyle {
    EditorStyle {
        line_height: px(18.),
        padding_x: px(9.),
        padding_top: px(6.),
        padding_bottom: px(6.),
        grow_rows: Some((2, 8)),
        ..chasm_ui::theme::Palette::current().inline_editor_style(style::ty::UI)
    }
}

/// The gutter's sign for a line.
fn sign_glyph(sign: diff::Sign) -> &'static str {
    match sign {
        diff::Sign::Added => "+",
        diff::Sign::Removed => "−",
        diff::Sign::Same => " ",
    }
}

/// A status letter's colour.
fn status_color(status: char) -> gpui::Rgba {
    match status {
        'A' => style::diff_added(),
        'D' => style::diff_removed(),
        'R' | 'C' => style::accent(),
        _ => style::wait(),
    }
}

/// `+added −deleted`.
fn counts((added, deleted): (u64, u64)) -> gpui::Div {
    div()
        .flex()
        .gap(style::space::S4)
        .ty(style::ty::CAPTION.mono())
        .child(
            div()
                .text_color(style::diff_added())
                .child(format!("+{added}")),
        )
        .child(
            div()
                .text_color(style::diff_removed())
                .child(format!("−{deleted}")),
        )
}

/// The width of a character of the diff's code.
fn ch_width(window: &mut Window) -> Pixels {
    let ty = style::ty::CAPTION.code();
    let font = gpui::Font {
        family: ty.family(),
        features: ty.features(),
        ..gpui::font(ty.family())
    };
    let size = ty.size.to_pixels(window.rem_size());
    let id = window.text_system().resolve_font(&font);
    (window.text_system().ch_width(id, size)).unwrap_or(size * 0.6)
}

/// A line saying something is being read, which shimmers once the read has
/// taken longer than a moment, so a quick one shows nothing. `id` tells
/// the reads on screen apart.
fn loading(id: &'static str, text: &'static str) -> AnyElement {
    chasm_ui::fade::after_loading_delay(
        id,
        div()
            .px(style::space::S12)
            .py(style::space::S12)
            .ty(style::ty::LABEL)
            .child(crate::chat::ui::shimmer(text)),
    )
    .into_any_element()
}

fn message(text: &str) -> AnyElement {
    div()
        .px(style::space::S12)
        .py(style::space::S12)
        .ty(style::ty::LABEL)
        .text_color(style::muted())
        .child(SharedString::from(text.to_owned()))
        .into_any_element()
}

impl ChangesView {
    fn sync_theme(&mut self, cx: &mut Context<Self>) {
        if !self.color_revision.changed(cx) {
            return;
        }
        self.syntax = style::chat_markup(true, 1.).syntax;
        style::refresh_found_colors(&self.selection, cx);
        if let Some(viewing) = self.viewing.as_mut() {
            style::refresh_found_colors(&viewing.selection, cx);
            if let Some(rendered) = viewing.rendered.as_mut() {
                rendered.restyle(&viewing.absolute, cx);
            }
        }
    }
}

impl Render for ChangesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_theme(cx);
        // The comment's editor is gone: if it had the keys, the panel
        // takes them; focus elsewhere stays where it is.
        if std::mem::take(&mut self.refocus)
            && self.editor.read(cx).focus_handle(cx).is_focused(window)
        {
            window.focus(&self.focus, cx);
        }
        self.settle_layout(window);
        self.apply_paging(window, cx);
        let dropped = std::mem::take(&mut *self.graveyard.borrow_mut());
        for image in dropped {
            cx.drop_image(image, Some(window));
        }
        let panel_width = self.panel_width.clone();
        div()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_children_prepainted(move |children, window, _| {
                let width = (children.iter()).fold(px(0.), |w, b| w.max(b.size.width));
                if panel_width.replace(width) != width {
                    window.refresh();
                }
            })
            .on_action(cx.listener(|this, _: &Close, window, cx| {
                // Esc closes the find bar first.
                match this.find.is_some() {
                    true => this.close_find(window, cx),
                    false => cx.emit(ChangesEvent::Close),
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleScope, _, cx| this.toggle_scope(cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| {
                this.pending_pages -= 1;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| {
                this.pending_pages += 1;
                cx.notify();
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(style::bg())
            .on_action(
                cx.listener(|this, _: &GoToLine, window, cx| this.open_find(Some(":"), window, cx)),
            )
            .on_action(cx.listener(|this, _: &Find, window, cx| this.open_find(None, window, cx)))
            .on_action(cx.listener(|this, _: &FindNext, _, cx| this.step_find(true, cx)))
            .on_action(cx.listener(|this, _: &FindPrevious, _, cx| this.step_find(false, cx)))
            .children(crate::chat::viewer::ImageHost::render_viewer(
                self, window, cx,
            ))
            .map(|d| {
                let tab = self.viewing.as_ref().map(|v| v.tab);
                match (tab, self.folder.clone()) {
                    (Some(Tab::File), _) => {
                        let file = match self.rendered().is_some() {
                            true => self.rendered_view(cx),
                            false => self.file_view(cx),
                        };
                        d.child(self.file_bar(window, cx))
                            .child(self.searched(file, window, cx))
                    }
                    (Some(Tab::Diff), _) => {
                        let diff = self.diff_view(cx);
                        d.child(self.file_bar(window, cx))
                            .child(self.searched(diff, window, cx))
                            .children(self.tray(window, cx))
                    }
                    (None, Some(folder)) => d
                        .child(self.header(cx))
                        .child(self.folder_note(&folder, cx)),
                    (None, None) => {
                        let diff = self.diff_view(cx);
                        let tree = self.file_tree(cx);
                        let diff = self.searched(diff, window, cx);
                        d.child(self.header(cx))
                            .children(self.controls(cx))
                            .child(self.tree_and_diff(tree, diff, cx))
                            .children(self.tray(window, cx))
                    }
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use chasm_protocol::{FetchError, ProjectId};
    use gpui::{TestAppContext, VisualTestContext};

    use super::*;
    use crate::sync::{Fetched, SyncHub};

    fn worktree() -> WorktreeRef {
        WorktreeRef {
            project: ProjectId("p".into()),
            path: "/w".into(),
        }
    }

    fn recipient(working: bool) -> Recipient {
        Recipient {
            id: format!("{:026}", 1).parse().unwrap(),
            title: "agent".into(),
            working,
        }
    }

    fn answer(
        view: &Entity<ChangesView>,
        req: FetchId,
        body: Result<FetchBody, FetchError>,
        cx: &mut VisualTestContext,
    ) {
        view.update(cx, |view, cx| view.fetched(&Fetched { req, body }, cx));
        cx.run_until_parked();
    }

    fn listing(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<FetchId> {
        view.read_with(cx, |view, _| view.listing_req.as_ref().map(|(id, _)| *id))
    }

    fn listed(view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
        listed_files(view, &["a.txt"], cx);
    }

    fn listed_files(view: &Entity<ChangesView>, paths: &[&str], cx: &mut VisualTestContext) {
        let req = listing(view, cx).expect("the list asked for");
        let changes = Changes {
            files: paths
                .iter()
                .map(|path| ChangedFile {
                    path: (*path).into(),
                    old_path: None,
                    status: 'M',
                    lines: Some((1, 1)),
                    whitespace_only: false,
                })
                .collect(),
            live: true,
            ..Changes::default()
        };
        answer(view, req, Ok(FetchBody::Changes { changes }), cx);
    }

    fn patched(view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
        cx.run_until_parked();
        let req = view.read_with(cx, |view, _| view.asked.first().map(|a| a.id));
        let hunk = chasm_model::Hunk {
            old_start: 1,
            new_start: 1,
            lines: vec!["-a".into(), "+b".into()],
        };
        let patch = FilePatch::Hunks {
            hunks: vec![hunk],
            truncated: false,
        };
        answer(
            view,
            req.expect("the patch asked for"),
            Ok(FetchBody::ChangedFile { patch }),
            cx,
        );
    }

    #[gpui::test]
    fn a_link_selects_its_turn_file_after_the_listing_arrives(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        let scope = ChangeScope::Turn {
            session: recipient(false).id,
            prompt: format!("{:026}", 2).parse().unwrap(),
        };
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
            view.show_scope(scope.clone(), cx);
            view.show_turn_file("src/b.rs".into(), cx);
        });
        listed(&view, cx);
        listed_files(&view, &["a.txt", "src/b.rs"], cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.scope, scope);
            assert_eq!(view.current(), Some(1));
        });
    }

    /// The seen count the panel waits past, if it waits.
    fn watched(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<(FetchId, u64)> {
        view.read_with(cx, |view, _| match &view.watch_req {
            Some((id, FetchReq::FilesMoved { seen, .. })) => Some((*id, *seen)),
            _ => None,
        })
    }

    fn moved(view: &Entity<ChangesView>, moved: u64, cx: &mut VisualTestContext) {
        let (req, _) = watched(view, cx).expect("waiting");
        answer(view, req, Ok(FetchBody::FilesMoved { moved }), cx);
    }

    /// The panel reads the changes again as the files change and as a
    /// turn ends, keeping the file shown and the comment being written,
    /// and a change while a read is out reads again after it.
    #[gpui::test]
    fn the_panel_reads_the_changes_again_as_they_change(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_watching(true, cx);
            view.set_target(Some(worktree()), Some(recipient(true)), cx);
        });
        assert_eq!(watched(&view, cx).map(|(_, seen)| seen), Some(0));
        // The first answer may follow a change the list missed: read again.
        listed(&view, cx);
        moved(&view, 10, cx);
        assert_eq!(watched(&view, cx).map(|(_, seen)| seen), Some(10));
        listed(&view, cx);
        patched(&view, cx);
        assert_eq!(listing(&view, cx), None);

        // The files changed: read again; changed again meanwhile: read
        // again after.
        moved(&view, 11, cx);
        assert!(listing(&view, cx).is_some());
        moved(&view, 12, cx);
        listed(&view, cx);
        assert!(listing(&view, cx).is_some(), "read again after the change");
        listed(&view, cx);
        assert_eq!(listing(&view, cx), None);
        patched(&view, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.selected_file().map(|f| f.path.as_str()), Some("a.txt"));
        });

        // While a comment is written, a change waits for it.
        view.update_in(cx, |view, window, cx| {
            view.press(0, 1, None, false, window, cx);
            view.open_draft(false, window, cx);
        });
        moved(&view, 13, cx);
        assert_eq!(listing(&view, cx), None);
        view.read_with(cx, |view, _| {
            let drafting = view.drafting.as_ref().expect("a comment being written");
            assert_eq!(drafting.path, "a.txt");
        });
        view.update_in(cx, |view, window, cx| view.cancel_comment(window, cx));
        assert!(listing(&view, cx).is_some(), "read once the comment went");
        listed(&view, cx);

        // The turn ended: read again.
        let asked = view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx)
        });
        assert!(asked);

        // Another worktree: the wait on the last one ends, and one on the
        // new one starts.
        let (req, _) = watched(&view, cx).unwrap();
        let mut other = worktree();
        other.path = "/w2".to_owned();
        view.update(cx, |view, cx| {
            view.set_target(Some(other.clone()), Some(recipient(false)), cx)
        });
        let sent = fetches(&view, cx);
        assert_eq!(
            sent[sent.len() - 2..]
                .iter()
                .map(|(_, a)| a)
                .collect::<Vec<_>>(),
            [
                &FetchReq::FilesMovedEnd { req },
                &FetchReq::FilesMoved {
                    worktree: other,
                    seen: 0
                }
            ]
        );
        listed(&view, cx);

        // Hidden, it stops waiting; an answer still out is ignored.
        let (req, _) = watched(&view, cx).unwrap();
        view.update(cx, |view, cx| view.set_watching(false, cx));
        assert_eq!(
            fetches(&view, cx).last().map(|(_, a)| a.clone()),
            Some(FetchReq::FilesMovedEnd { req })
        );
        listed(&view, cx);
        answer(&view, req, Ok(FetchBody::FilesMoved { moved: 14 }), cx);
        assert_eq!((listing(&view, cx), watched(&view, cx)), (None, None));
    }

    /// The paths of the patches asked for and not answered.
    fn asked_paths(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Vec<String> {
        view.read_with(cx, |view, _| {
            (view.asked.iter())
                .filter_map(|a| match &a.what {
                    FetchReq::ChangedFile { path, .. } => Some(path.clone()),
                    _ => None,
                })
                .collect()
        })
    }

    /// In the one scroll, a file's patch is read once its rows come into
    /// view, a few at a time; a folded file's or one far below isn't.
    #[gpui::test]
    fn the_one_scroll_reads_only_the_patches_in_view(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        let files = (0..60)
            .map(|i| ChangedFile {
                path: format!("f{i:02}.txt"),
                old_path: None,
                status: 'M',
                lines: Some((1, 1)),
                whitespace_only: false,
            })
            .collect();
        let changes = Changes {
            files,
            ..Changes::default()
        };
        let req = listing(&view, cx).unwrap();
        answer(&view, req, Ok(FetchBody::Changes { changes }), cx);
        // One file alone: only it.
        assert_eq!(asked_paths(&view, cx), ["f00.txt"]);
        patched(&view, cx);
        // Then its neighbours, ahead of a pick.
        assert_eq!(asked_paths(&view, cx), ["f01.txt", "f02.txt"]);
        patched(&view, cx);
        patched(&view, cx);
        assert_eq!(asked_paths(&view, cx), ["f03.txt"]);
        patched(&view, cx);
        assert!(asked_paths(&view, cx).is_empty());

        view.update(cx, |view, cx| {
            view.folded.insert("f01.txt".into());
            view.set_all_files(true, cx);
        });
        cx.run_until_parked();
        assert_eq!(asked_paths(&view, cx), ["f04.txt", "f05.txt", "f06.txt"]);
        let waiting = view.read_with(cx, |view, _| view.wanted.clone());
        assert!(!waiting.is_empty() && !waiting.contains(&59) && !waiting.contains(&1));
        // An answer lets the next one in view be asked.
        patched(&view, cx);
        assert_relisted(&view, cx);
        assert_eq!(asked_paths(&view, cx).len(), FETCHES);
        assert_eq!(asked_paths(&view, cx)[..2], ["f05.txt", "f06.txt"]);
        assert!(!asked_paths(&view, cx).contains(&"f59.txt".to_owned()));
    }

    /// With one file alone, the files next to it are read once it is, the
    /// nearest first and at most a few, so a pick of one shows its rows
    /// with no wait.
    #[gpui::test]
    fn the_files_next_to_the_selected_one_are_read_ahead_of_a_pick(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        let files = (0..12)
            .map(|i| ChangedFile {
                path: format!("f{i:02}.txt"),
                old_path: None,
                status: 'M',
                lines: Some((1, 1)),
                whitespace_only: false,
            })
            .collect();
        let req = listing(&view, cx).unwrap();
        let changes = Changes {
            files,
            ..Changes::default()
        };
        answer(&view, req, Ok(FetchBody::Changes { changes }), cx);
        patched(&view, cx);
        while !asked_paths(&view, cx).is_empty() {
            patched(&view, cx);
        }
        view.update(cx, |view, cx| view.select(6, cx));
        cx.run_until_parked();
        // Asked for once it showed, its neighbours only after it came.
        assert_eq!(asked_paths(&view, cx), ["f06.txt"]);
        patched(&view, cx);
        assert_eq!(asked_paths(&view, cx), ["f07.txt", "f05.txt"]);
        while !asked_paths(&view, cx).is_empty() {
            patched(&view, cx);
        }
        let read = view.read_with(cx, |view, _| {
            let mut read: Vec<_> = view.patches.keys().cloned().collect();
            read.sort();
            read
        });
        let want: Vec<String> = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
            .iter()
            .map(|i| format!("f{i:02}.txt"))
            .collect();
        assert_eq!(read, want);
        // A neighbour shows its rows at once, with no note to read.
        view.update(cx, |view, cx| view.select(8, cx));
        view.read_with(cx, |view, _| {
            assert!(view.items.iter().any(|i| matches!(i, Item::Row(8, _))));
            assert!(!view.items.iter().any(|i| matches!(i, Item::Note(_))));
        });
        // Its own neighbours follow, as far as they have none.
        assert_eq!(asked_paths(&view, cx), ["f10.txt", "f11.txt"]);
    }

    /// The items a patch's arrival left are those of a full relist, as
    /// are their marks and pairs.
    fn assert_relisted(view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
        view.update(cx, |view, _| {
            let (items, marks, pairs) =
                (view.items.clone(), view.marks.clone(), view.pairs.clone());
            view.relist();
            assert_eq!(items, view.items);
            assert_eq!(marks, view.marks);
            assert_eq!(pairs, view.pairs);
        });
    }

    /// Answers the first patch asked for with `lines` in one hunk from
    /// line 1.
    fn patched_with(view: &Entity<ChangesView>, lines: &[&str], cx: &mut VisualTestContext) {
        patched_nth(view, lines, false, cx)
    }

    /// Answers the last patch asked for: the first, if the scope changed
    /// since, was for a list that has gone.
    fn patched_latest(view: &Entity<ChangesView>, lines: &[&str], cx: &mut VisualTestContext) {
        patched_nth(view, lines, true, cx)
    }

    fn patched_nth(
        view: &Entity<ChangesView>,
        lines: &[&str],
        latest: bool,
        cx: &mut VisualTestContext,
    ) {
        cx.run_until_parked();
        let req = view.read_with(cx, |view, _| {
            let mut asked = view.asked.iter();
            if latest {
                asked.next_back()
            } else {
                asked.next()
            }
            .map(|a| a.id)
        });
        let hunk = chasm_model::Hunk {
            old_start: 1,
            new_start: 1,
            lines: lines.iter().map(|l| l.to_string()).collect(),
        };
        let patch = FilePatch::Hunks {
            hunks: vec![hunk],
            truncated: false,
        };
        let body = Ok(FetchBody::ChangedFile { patch });
        answer(view, req.expect("the patch asked for"), body, cx);
    }

    fn typed(view: &Entity<ChangesView>, text: &str, cx: &mut VisualTestContext) {
        view.update(cx, |view, cx| {
            view.editor.update(cx, |e, cx| e.set_text(text, cx))
        });
    }

    fn paging_diff(
        cx: &mut TestAppContext,
    ) -> (Entity<ChangesView>, ListState, &mut VisualTestContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            Actions::init(cx);
            chasm_editor::init(cx);
            init(cx);
        });
        let (view, cx) = cx.add_window_view(|_, cx| ChangesView::new(Actions::global(cx), cx));
        view.update_in(cx, |view, window, cx| {
            view.wrap = Some(true);
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
            window.focus(&view.focus, cx);
        });
        listed_files(&view, &["a.txt", "b.txt"], cx);
        patched(&view, cx);
        let long = format!("+{}", "wrapped code ".repeat(30));
        let lines: Vec<_> = ["+short", &long].into_iter().cycle().take(500).collect();
        patched_with(&view, &lines, cx);
        view.update(cx, |view, cx| view.select(1, cx));
        cx.run_until_parked();

        let list = view.read_with(cx, |view, _| view.list.clone());
        (view, list, cx)
    }

    /// Drags the line under the tree by `dy`.
    fn drag_tree_line(cx: &mut VisualTestContext, dy: f32) {
        let from = cx.debug_bounds("changes-tree-line").unwrap().center();
        let to = gpui::point(from.x, from.y + px(dy));
        let (left, none) = (MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_down(from, left, none);
        // GPUI starts the drag in the move past its threshold, then
        // reports the moves after it.
        cx.simulate_mouse_move(gpui::point(from.x, from.y + px(dy / 2.)), left, none);
        cx.simulate_mouse_move(to, left, none);
        cx.simulate_mouse_up(to, left, none);
        cx.run_until_parked();
    }

    fn tree_height(cx: &mut VisualTestContext) -> Pixels {
        cx.debug_bounds("changes-tree").unwrap().size.height
    }

    fn tree_panel<'a>(
        paths: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (Entity<ChangesView>, &'a mut VisualTestContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            Actions::init(cx);
            chasm_editor::init(cx);
            init(cx);
        });
        let (view, cx) = cx.add_window_view(|_, cx| ChangesView::new(Actions::global(cx), cx));
        cx.simulate_resize(gpui::size(px(900.), px(1000.)));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx)
        });
        listed_files(&view, paths, cx);
        cx.run_until_parked();
        (view, cx)
    }

    fn other_worktree() -> WorktreeRef {
        WorktreeRef {
            project: ProjectId("p".into()),
            path: "/other".into(),
        }
    }

    /// Every file of `paths` in one scroll, the first's patch read as
    /// 200 lines.
    fn long_scroll<'a>(
        paths: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (Entity<ChangesView>, &'a mut VisualTestContext) {
        let (view, cx) = tree_panel(paths, cx);
        view.update(cx, |view, cx| view.set_all_files(true, cx));
        cx.run_until_parked();
        let lines: Vec<String> = (0..200).map(|i| format!("+line {i}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        patched_with(&view, &lines, cx);
        (view, cx)
    }

    /// Another worktree's list starts at its top, however far down the
    /// last one was scrolled.
    #[gpui::test]
    fn another_worktree_starts_at_the_top(cx: &mut TestAppContext) {
        let (view, cx) = long_scroll(&["a.txt", "b.txt"], cx);
        view.update(cx, |view, _| {
            view.list.scroll_to(ListOffset {
                item_ix: 120,
                offset_in_item: px(4.),
            })
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.set_target(Some(other_worktree()), Some(recipient(false)), cx);
        });
        // Longer than the view.
        let paths: Vec<String> = (0..80).map(|i| format!("f{i:02}.txt")).collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        listed_files(&view, &paths, cx);
        cx.run_until_parked();
        let top = view.read_with(cx, |view, _| view.list.logical_scroll_top());
        assert_eq!(top, ListOffset::default());
    }

    /// Back at a worktree, its list and patches show at once as they
    /// were, scrolled where they were, while they are read again; the
    /// list read replaces them without moving the view.
    #[gpui::test]
    fn a_worktree_comes_back_as_it_was_while_read_again(cx: &mut TestAppContext) {
        let (view, cx) = long_scroll(&["a.txt", "b.txt"], cx);
        let at = ListOffset {
            item_ix: 120,
            offset_in_item: px(4.),
        };
        view.update(cx, |view, _| view.list.scroll_to(at));
        cx.run_until_parked();
        let items = view.read_with(cx, |view, _| view.items.clone());
        view.update(cx, |view, cx| {
            view.set_target(Some(other_worktree()), Some(recipient(false)), cx);
        });
        listed_files(&view, &["c.txt"], cx);
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(matches!(view.listing, Listing::Ready(_)));
            assert_eq!(view.items, items);
            assert_eq!(view.list.logical_scroll_top(), at);
            assert!(matches!(
                view.patches.get("a.txt"),
                Some(Patch::Ready { stale: true, .. })
            ));
            // It is read again.
            assert!(view.listing_req.is_some());
        });
        listed_files(&view, &["a.txt", "b.txt"], cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.items, items);
            assert_eq!(view.list.logical_scroll_top(), at);
        });
        // The other worktree was kept too, as its default landed.
        view.update(cx, |view, cx| {
            view.set_target(Some(other_worktree()), Some(recipient(false)), cx);
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.files().len(), 1);
            assert_eq!(view.scope, ChangeScope::Uncommitted {});
        });
    }

    /// Both of two files read as 200 lines, in one scroll or the second
    /// alone, scrolled into the second.
    fn reading_the_second(all: bool, view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
        view.update(cx, |view, cx| {
            view.set_all_files(all, cx);
            view.select(1, cx);
        });
        cx.run_until_parked();
        let lines: Vec<String> = (0..200).map(|i| format!("+line {i}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        while view.read_with(cx, |view, _| !view.asked.is_empty()) {
            patched_with(view, &lines, cx);
        }
        view.update(cx, |view, _| {
            let at = view.items.iter().position(|i| *i == Item::Row(1, 120));
            view.list.scroll_to(ListOffset {
                item_ix: at.expect("the second file's rows"),
                offset_in_item: px(4.),
            })
        });
        cx.run_until_parked();
    }

    /// The item at the top of the diff, and how far it is scrolled past.
    fn at_top(view: &ChangesView) -> (Option<Item>, Pixels) {
        let top = view.list.logical_scroll_top();
        (view.items.get(top.item_ix).copied(), top.offset_in_item)
    }

    /// Nothing stored refers to a file of a listing that is gone.
    fn assert_nothing_listed(view: &ChangesView) {
        assert!(view.files().is_empty());
        assert!(view.rows.is_empty() && view.tree_shown.is_empty());
        assert!(view.items.is_empty() && view.wanted.is_empty());
        assert_eq!((view.selected, view.went_to), (None, None));
        assert!(view.shown_files().is_empty());
    }

    /// Another worktree can be shown while a file covers the changes,
    /// whole or as its diff. The file closes, and the first worktree's
    /// changes come back with the file selected and scrolled as they were.
    #[gpui::test]
    fn another_worktree_shows_while_a_file_is_viewed(cx: &mut TestAppContext) {
        let (view, cx) = tree_panel(&["a.txt", "b.txt"], cx);
        for (all, tab) in [
            (false, Tab::File),
            (true, Tab::File),
            (false, Tab::Diff),
            (true, Tab::Diff),
        ] {
            reading_the_second(all, &view, cx);
            let (items, top) = view.read_with(cx, |view, _| (view.items.clone(), at_top(view)));
            assert_eq!(top, (Some(Item::Row(1, 120)), px(4.)));
            view.update(cx, |view, cx| {
                view.open_file("b.txt".into(), None, cx);
                view.viewing.as_mut().expect("viewing").tab = tab;
            });
            cx.run_until_parked();
            view.update(cx, |view, cx| {
                view.set_target(Some(other_worktree()), Some(recipient(false)), cx);
                assert!(view.viewing.is_none());
                assert_nothing_listed(view);
            });
            cx.run_until_parked();
            // Shorter than the list left.
            listed_files(&view, &["c.txt"], cx);
            view.update(cx, |view, cx| {
                view.set_target(Some(worktree()), Some(recipient(false)), cx);
                assert_eq!(view.selected, Some(1));
                assert_eq!(view.items, items);
                assert_eq!(at_top(view), top);
            });
            listed_files(&view, &["a.txt", "b.txt"], cx);
            view.read_with(cx, |view, _| {
                assert_eq!(view.selected, Some(1));
                assert_eq!(at_top(view), top);
            });
            view.update(cx, |view, _| {
                view.kept.clear();
                view.asked.clear();
            });
        }
    }

    /// A listing that goes empty while a file place is open leaves no index
    /// into the old files: the file closes and nothing stale is relisted.
    #[gpui::test]
    fn an_empty_listing_leaves_no_stale_file_place(cx: &mut TestAppContext) {
        let (view, cx) = tree_panel(&["a.txt", "b.txt"], cx);
        view.update(cx, |view, cx| {
            view.select(1, cx);
            view.open_file("b.txt".into(), None, cx);
        });
        cx.run_until_parked();
        // The worktree is read again and comes back clean.
        view.update(cx, |view, cx| view.refresh(cx));
        listed_files(&view, &[], cx);
        view.update(cx, |view, cx| {
            assert!(view.viewing.is_some());
            assert_eq!(view.selected, None);
            assert!(view.shown_files().is_empty());
            view.reset_places(cx);
            assert!(view.viewing.is_none());
            assert_nothing_listed(view);
        });

        // While the list is being read again, before its files arrive, the
        // selection and file place left from the last list are stale too.
        view.update(cx, |view, cx| view.refresh(cx));
        listed_files(&view, &["a.txt", "b.txt"], cx);
        view.update(cx, |view, cx| {
            view.select(1, cx);
            view.open_file("b.txt".into(), None, cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert_eq!(view.selected, Some(1));
            assert!(view.viewing.is_some());
            view.listing = Listing::Loading;
            view.reset_places(cx);
            assert!(view.viewing.is_none());
            assert_nothing_listed(view);
        });
    }

    /// A folder with no git, another scope and a turn whose agent is no
    /// longer the recipient each replace the changes under a file viewed.
    #[gpui::test]
    fn the_changes_under_a_viewed_file_can_go(cx: &mut TestAppContext) {
        let (view, cx) = tree_panel(&["a.txt", "b.txt"], cx);
        for all in [false, true] {
            view.update(cx, |view, cx| {
                view.set_all_files(all, cx);
                view.select(1, cx);
                view.open_file("b.txt".into(), None, cx);
                let turn = ChangeScope::Turn {
                    session: recipient(false).id,
                    prompt: format!("{:026}", 1).parse().unwrap(),
                };
                view.set_scope(turn, cx);
                assert_nothing_listed(view);
                view.reset_places(cx);
            });
            // The first answer is for the scope left.
            for _ in 0..2 {
                if view.read_with(cx, |view, _| view.files().is_empty()) {
                    listed_files(&view, &["a.txt", "b.txt"], cx);
                }
            }
            view.update(cx, |view, cx| {
                view.open_file("b.txt".into(), None, cx);
                view.set_target(Some(worktree()), None, cx);
                assert!(view.viewing.is_some());
                view.reset_places(cx);
                assert_eq!(view.files().len(), 2);

                view.open_file("b.txt".into(), None, cx);
                let folder = NoGit {
                    project: ProjectId("f".into()),
                    name: "f".into(),
                    path: "/f".into(),
                    home: false,
                };
                view.set_folder(Some(folder), cx);
                view.set_target(None, None, cx);
                assert_nothing_listed(view);
                view.set_folder(None, cx);
                view.set_target(Some(worktree()), Some(recipient(false)), cx);
                assert_eq!(view.files().len(), 2);
                view.kept.clear();
            });
        }
    }

    /// Switching scopes keeps each one's list to show again at once.
    #[gpui::test]
    fn a_scope_comes_back_as_it_was(cx: &mut TestAppContext) {
        let (view, cx) = long_scroll(&["a.txt", "b.txt"], cx);
        view.update(cx, |view, cx| view.set_scope(ChangeScope::Branch {}, cx));
        view.read_with(cx, |view, _| {
            assert!(matches!(view.listing, Listing::Loading));
        });
        listed_files(&view, &["z.txt"], cx);
        view.update(cx, |view, cx| {
            view.set_scope(ChangeScope::Uncommitted {}, cx)
        });
        view.read_with(cx, |view, _| {
            let paths: Vec<_> = view.files().iter().map(|f| f.path.as_str()).collect();
            assert_eq!(paths, ["a.txt", "b.txt"]);
        });
    }

    /// A file whose patch isn't read yet is drawn as tall as its rows will
    /// likely be.
    #[gpui::test]
    fn a_file_being_read_keeps_room_for_its_rows(cx: &mut TestAppContext) {
        let (view, cx) = tree_panel(&["a.txt"], cx);
        view.update(cx, |view, cx| {
            let Listing::Ready(changes) = &mut view.listing else {
                unreachable!()
            };
            changes.files[0].lines = Some((30, 10));
            view.set_all_files(true, cx);
        });
        cx.run_until_parked();
        let (list, at) = view.read_with(cx, |view, _| {
            let at = view.items.iter().position(|i| *i == Item::Note(0));
            (view.list.clone(), at.expect("its note"))
        });
        let row =
            cx.update(|window, _| style::ty::CAPTION.code().line.to_pixels(window.rem_size()));
        let rows = review::estimated_rows('M', (30, 10), false) as f32;
        let height = list.bounds_for_item(at).unwrap().size.height;
        assert!((height - row * rows).abs() <= px(1.), "{height:?}");
    }

    /// The line under the tree sizes it for every file shown, within a
    /// few rows and the diff's least, and a double-click puts it back.
    #[gpui::test]
    fn dragging_the_tree_line_sizes_the_tree_and_a_double_click_resets_it(cx: &mut TestAppContext) {
        let paths: Vec<String> = (0..60).map(|i| format!("f{i:02}.txt")).collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let (view, cx) = tree_panel(&paths, cx);
        let kept = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| cx.try_global::<TreeShare>().copied().unwrap_or_default())
        };
        let auto = tree_height(cx);
        assert_eq!(kept(cx), TreeShare(None));
        // The line sits on the tree's bottom border.
        let line = cx.debug_bounds("changes-tree-line").unwrap();
        let tree = cx.debug_bounds("changes-tree").unwrap();
        assert!((line.center().y - (tree.bottom() - px(0.5))).abs() <= px(1.));

        // Dragged down, the tree grows by as much and the share is kept.
        drag_tree_line(cx, 150.);
        assert!((tree_height(cx) - (auto + px(150.))).abs() <= px(1.));
        assert!(kept(cx).0.is_some());
        let dragged = tree_height(cx);

        // Another file shown keeps it, and so does folding the tree.
        view.update(cx, |view, cx| view.select(5, cx));
        cx.run_until_parked();
        assert_eq!(tree_height(cx), dragged);
        view.update(cx, |view, cx| {
            view.tree_open = false;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("changes-tree-line").is_none());
        view.update(cx, |view, cx| {
            view.tree_open = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(tree_height(cx), dragged);

        // Far down, the diff keeps its least; far up, the tree its rows.
        drag_tree_line(cx, 2000.);
        let room = cx.update(|window, _| window.viewport_size().height);
        assert!(tree_height(cx) < room - px(100.));
        drag_tree_line(cx, -2000.);
        let rem = cx.update(|window, _| window.rem_size());
        let least = style::r(tree_split::least_height()).to_pixels(rem);
        assert!((tree_height(cx) - least).abs() <= px(1.));

        // A double-click goes back to the automatic height.
        let at = cx.debug_bounds("changes-tree-line").unwrap().center();
        cx.simulate_click(at, gpui::Modifiers::none());
        let (left, none) = (MouseButton::Left, gpui::Modifiers::none());
        // The second press of a double click.
        cx.simulate_event(gpui::MouseDownEvent {
            position: at,
            button: left,
            modifiers: none,
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_mouse_up(at, left, none);
        cx.run_until_parked();
        assert_eq!(kept(cx), TreeShare(None));
        assert_eq!(tree_height(cx), auto);
    }

    #[gpui::test]
    fn paging_leaves_a_tenth_of_the_wrapped_diff_in_view(cx: &mut TestAppContext) {
        let (view, list, cx) = paging_diff(cx);
        assert!(
            list.bounds_for_item(2).unwrap().size.height
                > list.bounds_for_item(1).unwrap().size.height
        );
        let page = list.viewport_bounds().size.height * 0.9;
        let offset = || -list.scroll_px_offset_for_scrollbar().y;
        for (key, pages) in [("pagedown", 1.), ("pagedown", 2.), ("pageup", 1.)] {
            cx.simulate_keystrokes(key);
            assert!(
                (offset() - page * pages).abs() < px(1.),
                "{key}: {:?}",
                offset()
            );
        }

        // Clicking code gives the selection the keys.
        view.update_in(cx, |view, window, cx| {
            window.focus(&view.selection.focus_handle(cx), cx)
        });
        cx.simulate_keystrokes("pageup pageup");
        assert_eq!(list.logical_scroll_top(), ListOffset::default());

        view.update(cx, |view, cx| {
            view.pending_pages = 2;
            cx.notify();
        });
        cx.run_until_parked();
        assert!((offset() - page * 2.).abs() < px(1.));
    }

    #[gpui::test]
    fn paging_in_a_comment_or_another_pane_leaves_the_diff_still(cx: &mut TestAppContext) {
        let (view, list, cx) = paging_diff(cx);
        cx.simulate_keystrokes("pagedown");
        let top = list.logical_scroll_top();
        view.update_in(cx, |view, window, cx| {
            let Item::Row(1, row) = view.items[top.item_ix + 1] else {
                panic!("expected a line in the second file")
            };
            view.press(1, row, None, false, window, cx);
            view.open_draft(false, window, cx);
        });
        typed(&view, "first\nsecond\nthird", cx);
        cx.run_until_parked();
        for (key, at_start) in [("pagedown", false), ("pageup", true)] {
            cx.simulate_keystrokes(key);
            let caret = view.read_with(cx, |view, cx| view.editor.read(cx).selected_range().start);
            assert_eq!(caret == 0, at_start);
            assert_eq!(list.logical_scroll_top(), top);
        }
        cx.simulate_keystrokes("escape");
        let _other = cx.update(|window, cx| {
            let other = cx.focus_handle();
            window.focus(&other, cx);
            other
        });
        for key in ["pagedown", "pageup"] {
            cx.simulate_keystrokes(key);
            assert_eq!(list.logical_scroll_top(), top);
        }
    }

    #[gpui::test]
    fn paging_across_files_accounts_for_the_pinned_header(cx: &mut TestAppContext) {
        let (view, list, cx) = paging_diff(cx);
        // Paging past the short file moves the tree highlight with the diff.
        view.update(cx, |view, cx| {
            view.set_all_files(true, cx);
            view.select(0, cx);
        });
        cx.run_until_parked();
        let header = list.bounds_for_item(0).unwrap().size.height;
        let page = (list.viewport_bounds().size.height - header) * 0.9;
        cx.simulate_keystrokes("pagedown");
        assert!((-list.scroll_px_offset_for_scrollbar().y - page).abs() < px(1.));
        assert_eq!(view.read_with(cx, |view, _| view.current()), Some(1));
        view.update(cx, |_, cx| {
            list.scroll_to_end();
            cx.notify();
        });
        cx.run_until_parked();
        let end = list.logical_scroll_top();
        assert!(
            list.bounds_for_item(list.item_count() - 1)
                .unwrap()
                .bottom()
                <= list.viewport_bounds().bottom()
        );
        cx.simulate_keystrokes("pagedown");
        assert_eq!(list.logical_scroll_top(), end);

        // The jump to the end left most of the preceding rows unmeasured.
        cx.simulate_keystrokes("pageup");
        let previous = list.bounds_for_item(end.item_ix).unwrap().top() + end.offset_in_item;
        let moved = previous - list.viewport_bounds().top();
        assert!((moved - page).abs() < px(1.));
    }

    /// Comments sit on ranges of lines in their hunk, stay put while one
    /// with text is open, show as outdated once their lines change, and
    /// are listed as out of view in a scope that hasn't their file.
    #[gpui::test]
    fn comments_sit_on_their_lines_wherever_they_show(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        listed(&view, cx);
        let lines = [" keep", "-old", "+new", "+newer", " tail"];
        patched_with(&view, &lines, cx);

        // Press on the first row's number and drag past the end: the
        // range ends at the hunk's last line.
        view.update_in(cx, |view, window, cx| {
            view.press(0, 1, None, false, window, cx);
            view.drag_to("a.txt", 3, None, cx);
            view.open_draft(false, window, cx);
        });
        view.read_with(cx, |view, _| {
            let anchor = &view.drafting.as_ref().unwrap().anchor;
            assert_eq!(anchor.range, "2-3 (+1 removed)");
            assert_eq!(anchor.excerpt, ["-old", "+new", "+newer"]);
            // It opens under its last line.
            let draft = view.items.iter().position(|i| *i == Item::Draft(0));
            let last = view.items.iter().position(|i| *i == Item::Row(0, 3));
            assert_eq!(draft, last.map(|l| l + 1));
        });

        // Hiding the panel keeps the selection, scroll and draft together.
        typed(&view, "Why two lines?", cx);
        view.update(cx, |view, cx| {
            view.set_watching(true, cx);
            let start = selectable::Pos {
                key: (0, 0),
                offset: 0,
            };
            let end = selectable::Pos { offset: 2, ..start };
            view.selection.update(cx, |s, cx| s.select(start, end, cx));
            view.list.scroll_to(ListOffset {
                item_ix: 2,
                offset_in_item: px(3.),
            });
            let top = view.list.logical_scroll_top();
            let items = view.items.clone();
            view.set_watching(false, cx);
            view.set_watching(true, cx);
            assert_eq!(view.items, items);
            assert_eq!(view.list.logical_scroll_top(), top);
            assert_eq!(view.selection.read(cx).range(), Some((start, end)));
            assert_eq!(view.editor.read(cx).text(), "Why two lines?");
            assert!(view.file_target(0).unwrap().diff.is_some());
        });
        // With text in it, another pick doesn't replace it; shift-press
        // extends it.
        view.update_in(cx, |view, window, cx| {
            view.press(0, 0, None, false, window, cx)
        });
        view.read_with(cx, |view, _| {
            assert!(view.pick.is_none());
            assert_eq!(view.nudged, 1);
            assert_eq!(
                view.drafting.as_ref().unwrap().anchor.range,
                "2-3 (+1 removed)"
            );
        });
        view.update_in(cx, |view, window, cx| {
            view.press(0, 4, None, true, window, cx)
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.drafting.as_ref().unwrap().anchor.range,
                "2-4 (+1 removed)"
            );
            assert_eq!(view.editor.read(cx).text(), "Why two lines?");
        });
        view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
        let id = view.read_with(cx, |view, _| {
            assert!(view.drafting.is_none());
            let comment = &view.pending()[0];
            assert!(view.items.contains(&Item::Card(0, comment.id)));
            assert_eq!(view.away(&comment.path, &comment.anchor), None);
            comment.id
        });

        // Edited in place, it takes the lines it was extended to: from
        // the line it was pressed on to the one shift-pressed.
        view.update_in(cx, |view, window, cx| view.edit_comment(id, window, cx));
        view.update_in(cx, |view, window, cx| {
            view.press(0, 0, None, true, window, cx)
        });
        typed(&view, "Why three lines?", cx);
        view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.pending().len(), 1);
            assert_eq!(view.pending()[0].text, "Why three lines?");
            assert_eq!(view.pending()[0].anchor.range, "1 (+1 removed)");
        });
        assert_relisted(&view, cx);

        // Its lines changed: outdated, and not drawn.
        view.update(cx, |view, cx| view.refresh(cx));
        listed(&view, cx);
        patched_with(&view, &[" keep", "-older", "+new", " tail"], cx);
        view.read_with(cx, |view, _| {
            let comment = &view.pending()[0];
            assert_eq!(view.away(&comment.path, &comment.anchor), Some("outdated"));
            assert!(!view.items.contains(&Item::Card(0, id)));
        });

        // A scope without its file: out of view; going to it goes back to
        // the branch's changes.
        view.update(cx, |view, cx| {
            view.set_scope(ChangeScope::Uncommitted {}, cx)
        });
        let req = listing(&view, cx).unwrap();
        let empty = Changes::default();
        answer(&view, req, Ok(FetchBody::Changes { changes: empty }), cx);
        view.update(cx, |view, cx| {
            let comment = view.pending()[0].clone();
            assert_eq!(
                view.away(&comment.path, &comment.anchor),
                Some("not in this view")
            );
            view.go(comment.path, comment.anchor, cx);
            assert_eq!(view.scope, ChangeScope::Branch {});
        });
    }

    /// Send waits while a saved comment is edited, so it can't send the
    /// old text; saved, it is still one comment.
    #[gpui::test]
    fn a_comment_being_edited_holds_the_send(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        listed(&view, cx);
        patched_with(&view, &[" keep", "-old", "+new"], cx);
        view.update_in(cx, |view, window, cx| {
            view.press(0, 2, None, false, window, cx);
            view.open_draft(false, window, cx);
        });
        typed(&view, "first", cx);
        view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
        let id = view.read_with(cx, |view, _| view.pending()[0].id);

        view.update_in(cx, |view, window, cx| view.edit_comment(id, window, cx));
        typed(&view, "second", cx);
        view.update(cx, |view, cx| view.send(cx));
        view.read_with(cx, |view, _| {
            assert!(view.sending.is_none() && view.outcome.is_none());
            assert_eq!(view.pending().len(), 1);
        });
        view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.pending().len(), 1);
            assert_eq!(view.pending()[0].text, "second");
        });

        // Removed while edited, the edit goes too: Send is back, and
        // nothing is saved again.
        view.update_in(cx, |view, window, cx| {
            view.edit_comment(id, window, cx);
            view.remove_comment(id, cx);
        });
        view.read_with(cx, |view, _| {
            assert!(view.drafting.is_none() && !view.editing());
            assert!(view.pending().is_empty());
        });
    }

    /// A diff with a comment, "saved", collected on its first line, the
    /// panel's keys bound, and chasmd taking actions.
    fn commented(cx: &mut TestAppContext) -> (Entity<ChangesView>, &mut VisualTestContext) {
        cx.update(|cx| {
            let hub = SyncHub::init_offline(cx);
            hub.update(cx, |hub, cx| {
                let ready = chasm_client::Event::State(chasm_client::ConnState::Ready);
                hub.apply_events(vec![chasm_client::Event::DaemonReady, ready], cx)
            });
            Actions::init(cx);
            chasm_editor::init(cx);
            init(cx);
        });
        let (view, cx) = cx.add_window_view(|_, cx| ChangesView::new(Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(true)), cx);
        });
        listed(&view, cx);
        patched_with(&view, &[" keep", "-old", "+new"], cx);
        write(&view, 0, "saved", cx);
        cx.simulate_keystrokes("enter");
        assert_eq!(saved(&view, cx), ["saved"]);
        (view, cx)
    }

    /// Opens a comment on `row` of the first file, saying `text`.
    fn write(view: &Entity<ChangesView>, row: usize, text: &str, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.press(0, row, None, false, window, cx);
            view.open_draft(false, window, cx);
        });
        typed(view, text, cx);
        cx.run_until_parked();
    }

    fn saved(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Vec<String> {
        view.read_with(cx, |view, _| {
            view.pending().iter().map(|c| c.text.clone()).collect()
        })
    }

    /// The prompts sent, and to whom.
    fn prompts(cx: &mut VisualTestContext) -> Vec<(ActionId, SessionId, String)> {
        cx.update(|_, cx| {
            (SyncHub::global(cx).read(cx).acted().iter())
                .filter_map(|(id, action)| match action {
                    chasm_protocol::Action::Send {
                        session,
                        text,
                        mode: chasm_protocol::SendMode::Queue,
                        ..
                    } => Some((*id, *session, text.clone())),
                    _ => None,
                })
                .collect()
        })
    }

    fn ack(action_id: ActionId, result: ActResult, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            SyncHub::global(cx).update(cx, |hub, cx| {
                hub.apply_events(vec![chasm_client::Event::Ack { action_id, result }], cx)
            })
        });
        cx.run_until_parked();
    }

    fn outcome(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<(String, bool)> {
        view.read_with(cx, |view, _| view.outcome.clone())
    }

    const SEND_COMMENT: &str = chasm_editor::secondary!("enter");

    #[gpui::test]
    fn a_comment_sends_by_itself_and_the_saved_ones_stay(cx: &mut TestAppContext) {
        let (view, cx) = commented(cx);
        write(&view, 2, "  ", cx);
        cx.simulate_keystrokes(SEND_COMMENT);
        assert!(prompts(cx).is_empty(), "no text, nothing sent");
        assert!(view.read_with(cx, |view, _| view.drafting.is_some()));

        typed(&view, "now", cx);
        cx.simulate_keystrokes(SEND_COMMENT);
        let sent = prompts(cx);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1, recipient(true).id);
        assert_eq!(
            sent[0].2,
            "Review comments on the uncommitted changes:\n\na.txt:2\n> +new\nnow\n"
        );
        assert_eq!(saved(&view, cx), ["saved"]);
        view.update_in(cx, |view, window, _| {
            assert!(view.drafting.is_none());
            assert!(view.focus.is_focused(window));
        });

        // Another waits in its box until this one is acknowledged.
        write(&view, 1, "next", cx);
        cx.simulate_keystrokes(SEND_COMMENT);
        assert_eq!(prompts(cx).len(), 1);
        assert!(view.read_with(cx, |view, cx| view.draft_has_text(cx)));
        assert_eq!(outcome(&view, cx).map(|o| o.1), Some(false));

        ack(
            sent[0].0,
            ActResult::Done {
                created: None,
                draft_rev: None,
            },
            cx,
        );
        assert_eq!(
            outcome(&view, cx),
            Some(("Sent 1 comment to agent.".to_owned(), true))
        );
        let button = cx.debug_bounds("changes-send-one").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        assert!(prompts(cx)[1].2.ends_with("> -old\nnext\n"));
        assert_eq!(saved(&view, cx), ["saved"]);
        assert_relisted(&view, cx);
    }

    #[gpui::test]
    fn a_refused_comment_is_saved(cx: &mut TestAppContext) {
        let (view, cx) = commented(cx);
        write(&view, 2, "now", cx);
        cx.simulate_keystrokes(SEND_COMMENT);
        let id = prompts(cx)[0].0;
        let reason = chasm_protocol::Rejection::RunUnavailable {};
        ack(id, ActResult::Rejected { reason }, cx);
        assert_eq!(saved(&view, cx), ["saved", "now"]);
        let (why, ok) = outcome(&view, cx).unwrap();
        assert!(!ok && why.starts_with("Not sent: "), "{why}");
        let ids = view.read_with(cx, |view, _| {
            view.pending().iter().map(|c| c.id).collect::<Vec<_>>()
        });
        assert_ne!(ids[0], ids[1]);
        assert_relisted(&view, cx);
    }

    #[gpui::test]
    fn a_comment_that_cant_be_sent_stays_in_its_box(cx: &mut TestAppContext) {
        let (view, cx) = commented(cx);
        write(&view, 2, "now", cx);
        let kept = |view: &Entity<ChangesView>, cx: &mut VisualTestContext| {
            view.update_in(cx, |view, window, cx| {
                assert_eq!(view.editor.read(cx).text(), "now");
                assert!(view.drafting.is_some());
                assert!(view.editor_focus.is_focused(window));
            });
            assert!(prompts(cx).is_empty());
            assert_eq!(saved(view, cx), ["saved"]);
        };
        view.update(cx, |view, cx| view.set_target(Some(worktree()), None, cx));
        cx.simulate_keystrokes(SEND_COMMENT);
        kept(&view, cx);
        assert_eq!(
            outcome(&view, cx),
            Some((
                "Not sent: no agent works in this worktree.".to_owned(),
                false
            ))
        );

        // Nor without chasmd.
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx)
        });
        cx.update(|_, cx| {
            let gone = chasm_client::Event::State(chasm_client::ConnState::Disconnected);
            SyncHub::global(cx).update(cx, |hub, cx| hub.apply_events(vec![gone], cx))
        });
        cx.simulate_keystrokes(SEND_COMMENT);
        kept(&view, cx);
        assert_eq!(
            outcome(&view, cx),
            Some(("Not sent: it can't be sent now.".to_owned(), false))
        );
        // Dropped, why it wasn't sent goes too.
        cx.simulate_keystrokes("escape");
        assert_eq!(outcome(&view, cx), None);
    }

    #[gpui::test]
    fn an_edited_comment_sent_leaves_the_saved_ones(cx: &mut TestAppContext) {
        let (view, cx) = commented(cx);
        write(&view, 2, "other", cx);
        cx.simulate_keystrokes("enter");
        let id = view.read_with(cx, |view, _| view.pending()[0].id);
        view.update_in(cx, |view, window, cx| view.edit_comment(id, window, cx));
        typed(&view, "edited", cx);
        cx.simulate_keystrokes(SEND_COMMENT);
        assert_eq!(saved(&view, cx), ["other"]);
        let sent = prompts(cx);
        assert!(sent[0].2.ends_with("\nedited\n") && !sent[0].2.contains("saved"));

        // Refused, it comes back where it was, as edited.
        let reason = chasm_protocol::Rejection::RunUnavailable {};
        ack(sent[0].0, ActResult::Rejected { reason }, cx);
        assert_eq!(saved(&view, cx), ["edited", "other"]);
        assert_eq!(view.read_with(cx, |view, _| view.pending()[0].id), id);
        assert_relisted(&view, cx);
    }

    /// A file's path copies from the worktree's root, its button saying
    /// so for a moment, and its menu has its diff once it is read.
    #[gpui::test]
    fn a_files_path_copies_and_its_menu_has_its_diff(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        listed(&view, cx);
        let menu = view.read_with(cx, |view, _| view.file_target(0).unwrap());
        assert_eq!((menu.path.as_str(), menu.diff.as_deref()), ("a.txt", None));
        assert_eq!(menu.absolute(), "/w/a.txt");
        patched(&view, cx);
        view.update(cx, |view, cx| view.copy_path(0, cx));
        let clipboard = cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()));
        assert_eq!(clipboard.as_deref(), Some("a.txt"));
        view.read_with(cx, |view, _| {
            assert_eq!(view.copied.as_ref().map(|(p, _)| p.as_str()), Some("a.txt"));
            let diff = view.file_target(0).unwrap().diff;
            assert_eq!(
                diff.as_deref(),
                Some("--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-a\n+b\n")
            );
        });
        cx.executor().advance_clock(COPIED_SHOWN);
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.copied.is_none()));
    }

    /// Side by side, the row at the top stays there when the file's
    /// patch is read again and its rows pair up differently.
    #[gpui::test]
    fn the_row_at_the_top_stays_as_a_patch_is_read_again(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        listed(&view, cx);
        view.update(cx, |view, _| {
            let read = |lines: &[&str]| {
                let hunk = chasm_model::Hunk {
                    old_start: 1,
                    new_start: 1,
                    lines: lines.iter().map(|l| l.to_string()).collect(),
                };
                prepare(
                    "a.txt",
                    &FilePatch::Hunks {
                        hunks: vec![hunk],
                        truncated: false,
                    },
                )
            };
            view.split_on = true;
            view.patches
                .insert("a.txt".into(), read(&["-a", "-b", " c", "+d"]));
            view.relist();
            // Pair 2 holds row 2, ` c`.
            view.list.scroll_to(ListOffset {
                item_ix: 3,
                offset_in_item: px(5.),
            });
            view.patches
                .insert("a.txt".into(), read(&["-a", "-b", "+c", "+d"]));
            view.relist_file(0);
            // Row 2 is now beside `-a`, in pair 0.
            assert_eq!(view.items[1], Item::Pair(0, 0));
            let top = view.list.logical_scroll_top();
            assert_eq!((top.item_ix, top.offset_in_item), (1, px(5.)));
        });
    }

    /// A comment being written stays with its worktree: it goes when
    /// another shows and comes back, text and lines, when it shows again.
    #[gpui::test]
    fn an_unfinished_comment_waits_in_its_worktree(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        listed(&view, cx);
        patched_with(&view, &[" keep", "-old", "+new"], cx);
        view.update_in(cx, |view, window, cx| {
            view.press(0, 2, None, false, window, cx);
            view.open_draft(false, window, cx);
        });
        typed(&view, "half a thought", cx);
        let anchor = view.read_with(cx, |view, _| view.drafting.as_ref().unwrap().anchor.clone());

        let mut other = worktree();
        other.path = "/w2".to_owned();
        view.update(cx, |view, cx| {
            view.set_target(Some(other.clone()), Some(recipient(false)), cx)
        });
        view.read_with(cx, |view, cx| {
            assert!(view.drafting.is_none());
            assert_eq!(view.editor.read(cx).text(), "");
        });
        let req = listing(&view, cx).unwrap();
        let empty = Changes::default();
        answer(&view, req, Ok(FetchBody::Changes { changes: empty }), cx);
        // Nothing uncommitted there: it falls back to the branch's changes.
        let req = listing(&view, cx).unwrap();
        let empty = Changes::default();
        answer(&view, req, Ok(FetchBody::Changes { changes: empty }), cx);

        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx)
        });
        listed(&view, cx);
        patched_with(&view, &[" keep", "-old", "+new"], cx);
        view.read_with(cx, |view, cx| {
            let drafting = view.drafting.as_ref().expect("the comment came back");
            assert_eq!(
                (drafting.path.as_str(), &drafting.anchor),
                ("a.txt", &anchor)
            );
            assert_eq!(view.editor.read(cx).text(), "half a thought");
            assert!(view.items.contains(&Item::Draft(0)));
            assert!(view.parked.is_empty());
        });
        assert_relisted(&view, cx);
    }

    /// The comments not sent, and the one being written, pass through the
    /// file a restart keeps them in to the next process's panel.
    #[gpui::test]
    fn comments_come_back_after_a_restart(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        listed(&view, cx);
        patched_with(&view, &[" keep", "-old", "+new"], cx);
        for (row, text) in [(1, "why?"), (2, "half a thought")] {
            view.update_in(cx, |view, window, cx| {
                view.press(0, row, None, false, window, cx);
                view.open_draft(false, window, cx);
            });
            typed(&view, text, cx);
            if row == 1 {
                view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
            }
        }
        let kept = view.read_with(cx, |view, cx| view.kept_comments(true, cx).unwrap());
        let json = serde_json::to_vec(&kept).unwrap();
        let read: KeptComments = serde_json::from_slice(&json).unwrap();
        assert_eq!(read, kept);

        let (next, cx) = cx.cx.add_window_view(|_, cx| {
            let mut view = ChangesView::new(crate::actions::Actions::global(cx), cx);
            view.restore_comments(read);
            view
        });
        next.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        next.read_with(cx, |view, cx| {
            assert_eq!(view.pending()[0].text, "why?");
            assert!(view.drafting.is_some());
            assert_eq!(view.editor.read(cx).text(), "half a thought");
            assert_eq!(view.kept_comments(true, cx).as_ref(), Some(&kept));
        });
    }

    /// A list that can't be read again draws none of the last one.
    #[gpui::test]
    fn a_failed_read_draws_nothing_of_the_last_list(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
        });
        listed(&view, cx);
        patched(&view, cx);
        view.update(cx, |view, cx| view.refresh(cx));
        let req = listing(&view, cx).unwrap();
        let failure = Err(FetchError::Internal {
            message: "gone".into(),
        });
        answer(&view, req, failure, cx);
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(matches!(view.listing, Listing::Failed(_)));
            assert!(view.items.is_empty() && view.rows.is_empty());
        });
    }

    /// A click on a directory in the tree collapses it, hiding what is
    /// under it in the tree but not in the diff, until another click; a
    /// new listing keeps it collapsed, another worktree forgets it.
    #[gpui::test]
    fn a_directory_in_the_tree_collapses(cx: &mut TestAppContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
            view.set_all_files(true, cx);
        });
        let paths = ["src/a.rs", "src/ui/b.rs", "README"];
        listed_files(&view, &paths, cx);
        let shown =
            |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.tree_shown.len());
        let headers = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                (view.items.iter())
                    .filter(|i| matches!(i, Item::Header(_)))
                    .count()
            })
        };
        let click = |row: &'static str, cx: &mut VisualTestContext| {
            let at = cx.debug_bounds(row).expect("the directory's row").center();
            cx.simulate_click(at, gpui::Modifiers::none());
            cx.run_until_parked();
        };
        // README, src/, a.rs, ui/, b.rs.
        assert_eq!(shown(cx), 5);
        click("changes-dir-src/ui", cx);
        assert_eq!(shown(cx), 4);
        click("changes-dir-src", cx);
        assert_eq!(shown(cx), 2);
        assert_eq!(headers(cx), 3, "the diff still shows every file");
        click("changes-dir-src", cx);
        assert_eq!(shown(cx), 4, "ui/ inside stays collapsed");

        view.update(cx, |view, cx| view.refresh(cx));
        listed_files(&view, &paths, cx);
        assert_eq!(shown(cx), 4);

        let other = WorktreeRef {
            project: ProjectId("p".into()),
            path: "/other".into(),
        };
        view.update(cx, |view, cx| {
            view.set_target(Some(other), Some(recipient(false)), cx);
        });
        listed_files(&view, &paths, cx);
        assert_eq!(shown(cx), 5);
    }

    /// A panel on the worktree at `dir`, its uncommitted changes listed
    /// as `changed`.
    fn file_panel<'a>(
        dir: &std::path::Path,
        changed: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (Entity<ChangesView>, &'a mut VisualTestContext) {
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
            chasm_editor::init(cx);
            init(cx);
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
        let worktree = WorktreeRef {
            project: ProjectId("p".into()),
            path: dir.to_str().unwrap().into(),
        };
        view.update_in(cx, |view, window, cx| {
            view.set_target(Some(worktree), Some(recipient(false)), cx);
            window.focus(&view.focus, cx);
        });
        listed_files(&view, changed, cx);
        (view, cx)
    }

    fn numbered(path: &std::path::Path, lines: u32) {
        let text: String = (1..=lines).map(|n| format!("line {n}\n")).collect();
        std::fs::write(path, text).unwrap();
    }

    /// Answers what the file shown asked of the branch: that it changed
    /// `changed`.
    fn branch_changed(view: &Entity<ChangesView>, changed: &[&str], cx: &mut VisualTestContext) {
        cx.run_until_parked();
        let req = view.read_with(cx, |view, _| {
            let viewing = view.viewing.as_ref().expect("viewing");
            viewing.git_req.as_ref().map(|(id, _)| *id)
        });
        let changes = Changes {
            files: changed
                .iter()
                .map(|path| ChangedFile {
                    path: (*path).into(),
                    old_path: None,
                    status: 'M',
                    lines: Some((1, 1)),
                    whitespace_only: false,
                })
                .collect(),
            live: true,
            ..Changes::default()
        };
        let body = Ok(FetchBody::Changes { changes });
        answer(view, req.expect("the branch asked"), body, cx);
    }

    /// The path shown whole and its marked line, or none on the changes.
    fn shown(
        view: &Entity<ChangesView>,
        cx: &mut VisualTestContext,
    ) -> Option<(String, Option<u32>)> {
        view.read_with(cx, |view, _| {
            view.viewing.as_ref().map(|v| (v.path.clone(), v.line))
        })
    }

    fn count(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<String> {
        view.read_with(cx, |view, _| {
            view.find.as_ref().and_then(|f| f.count()).map(|(c, _)| c)
        })
    }

    fn find(view: &Entity<ChangesView>, query: &str, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.open_find(Some(query), window, cx)
        });
        cx.run_until_parked();
    }

    /// A file a chat cites shows whole in place of the changes, read-only,
    /// its line marked and in view, whatever scope the changes are on; one
    /// that leads out of the worktree doesn't show.
    #[cfg(unix)]
    #[gpui::test]
    fn a_cited_file_shows_whole_at_its_line(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        numbered(&dir.path().join("b.txt"), 500);
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out.txt")).unwrap();
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        view.update(cx, |view, cx| view.open_file("b.txt".into(), Some(20), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.scope, ChangeScope::Uncommitted {});
            let viewing = view.whole().expect("the whole file");
            let Some(Patch::Ready { prepared, .. }) = &viewing.patch else {
                panic!("not read");
            };
            assert_eq!(prepared.rows.len(), 500);
            let row = review::nearest_row(prepared, 20).unwrap();
            assert_eq!(prepared.text(row), Some("line 20"));
            let top = viewing.list.logical_scroll_top().item_ix;
            assert!(top <= row && row < top + 40, "line 20 off the top at {top}");
            assert_eq!(viewing.git, Git::Unknown);
        });
        // The branch left it alone: it has no diff to switch to.
        branch_changed(&view, &["a.txt"], cx);
        view.update(cx, |view, cx| view.show_tab(Tab::Diff, cx));
        view.read_with(cx, |view, _| {
            let viewing = view.whole().expect("still the whole file");
            assert_eq!(viewing.git, Git::Unchanged);
            assert!(viewing.marks.is_empty());
        });
        // The keys scroll the file, not the changes under it.
        let (whole, hidden) = view.update_in(cx, |view, window, cx| {
            window.focus(&view.focus, cx);
            (
                view.viewing.as_ref().unwrap().list.clone(),
                view.list.clone(),
            )
        });
        let (was, before) = (whole.logical_scroll_top(), hidden.logical_scroll_top());
        cx.simulate_keystrokes("pagedown");
        assert!(whole.logical_scroll_top().item_ix > was.item_ix);
        assert_eq!(hidden.logical_scroll_top(), before);
        // A line past the end is the last one.
        view.update(cx, |view, cx| view.open_file("b.txt".into(), Some(900), cx));
        cx.run_until_parked();
        let went = view.update(cx, |view, cx| view.go_to_line(900, cx));
        assert_eq!(went, Some((500, Some(500))));
        view.update(cx, |view, cx| view.open_file("out.txt".into(), None, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let viewing = view.viewing.as_ref().expect("viewing");
            assert!(matches!(&viewing.patch, Some(Patch::Note(n)) if n.contains("outside")));
        });
        // Picking a changed file goes back to the changes.
        view.update(cx, |view, cx| {
            view.go_to("a.txt".into(), Goal::Line(None), cx)
        });
        assert_eq!(shown(&view, cx), None);
    }

    /// An unchanged file that is not Markdown has no views to switch
    /// between, so a narrow bar draws it with no switch.
    #[gpui::test]
    fn a_narrow_bar_draws_an_unchanged_plain_file(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        numbered(&dir.path().join("run.log"), 5);
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        view.update(cx, |view, cx| view.open_file("run.log".into(), None, cx));
        branch_changed(&view, &["a.txt"], cx);
        view.update_in(cx, |view, window, cx| {
            assert_eq!(view.whole().expect("the whole file").git, Git::Unchanged);
            view.width = px(320.);
            view.file_bar(window, cx);
        });
    }

    /// A file the branch changed shows whole too, with a mark at each
    /// line the branch touched, and switches to its diff on the branch and
    /// back; the diff goes when the branch no longer changes the file.
    #[gpui::test]
    fn a_changed_file_switches_between_its_lines_and_its_diff(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        numbered(&dir.path().join("a.txt"), 400);
        let (view, cx) = file_panel(dir.path(), &["a.txt", "z.txt"], cx);
        view.update(cx, |view, cx| view.open_file("a.txt".into(), Some(150), cx));
        branch_changed(&view, &["a.txt", "z.txt"], cx);
        // The branch's patch says which lines to mark.
        let req = view.read_with(cx, |view, _| {
            let viewing = view.whole().expect("the whole file");
            assert!(matches!(viewing.git, Git::Changed(_)));
            viewing.marks_req.as_ref().map(|(id, _)| *id)
        });
        let mut lines: Vec<String> = (1..150).map(|n| format!(" line {n}")).collect();
        lines.extend(["-old".into(), "+line 150".into(), "+line 151".into()]);
        lines.extend((152..=200).map(|n| format!(" line {n}")));
        lines.push("-gone".into());
        lines.extend((201..=400).map(|n| format!(" line {n}")));
        let hunk = chasm_model::Hunk {
            old_start: 1,
            new_start: 1,
            lines: lines.clone(),
        };
        let patch = FilePatch::Hunks {
            hunks: vec![hunk],
            truncated: false,
        };
        let body = Ok(FetchBody::ChangedFile { patch });
        answer(&view, req.expect("the patch asked for"), body, cx);
        view.read_with(cx, |view, _| {
            let marks = &view.whole().unwrap().marks;
            assert_eq!(marks.get(&150), Some(&Mark::Changed));
            assert_eq!(marks.get(&151), Some(&Mark::Added));
            assert_eq!(marks.get(&201), Some(&Mark::RemovedAbove));
            assert_eq!(marks.len(), 3);
            // The changes under it are as they were.
            assert_eq!(view.scope, ChangeScope::Uncommitted {});
        });

        view.update(cx, |view, cx| {
            view.all_files = true;
            view.show_tab(Tab::Diff, cx)
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.scope.clone()),
            ChangeScope::Branch {}
        );
        listed_files(&view, &["a.txt", "z.txt"], cx);
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        patched_latest(&view, &lines, cx);
        view.read_with(cx, |view, _| {
            let viewing = view.viewing.as_ref().expect("viewing");
            assert_eq!(viewing.tab, Tab::Diff);
            assert!(view.whole().is_none() && view.going.is_none());
            // Only its diff shows, though every file's would.
            assert!(view.all_files && !view.one_scroll());
            assert_eq!(view.shown_files(), [0]);
            assert!(view.items.iter().all(|item| item.file() == 0));
        });
        view.update(cx, |view, cx| view.show_tab(Tab::File, cx));
        assert!(view.read_with(cx, |view, _| view.whole().is_some()));

        // The branch stops changing it while its diff shows.
        view.update(cx, |view, cx| {
            view.show_tab(Tab::Diff, cx);
            view.refresh(cx);
        });
        listed_files(&view, &["z.txt"], cx);
        assert!(view.read_with(cx, |view, _| view.whole().is_some()));
    }

    /// Back and forward step through the files opened and the changes; a
    /// file opened drops what was ahead, and one comes back where it was
    /// scrolled to. Closing the panel forgets them.
    #[gpui::test]
    fn back_and_forward_step_through_what_the_panel_showed(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let log = outside.path().join("run.log");
        for path in [
            dir.path().join("b.txt"),
            dir.path().join("c.txt"),
            log.clone(),
        ] {
            numbered(&path, 300);
        }
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        let step = |forward: bool, cx: &mut VisualTestContext| {
            let stepped = view.update(cx, |view, cx| view.step(forward, cx));
            cx.run_until_parked();
            stepped
        };
        assert!(!step(false, cx) && !step(true, cx));

        view.update(cx, |view, cx| view.open_file("b.txt".into(), Some(20), cx));
        cx.run_until_parked();
        // Another line of the file shown is the same place.
        view.update(cx, |view, cx| view.open_file("b.txt".into(), Some(30), cx));
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |view, _| view.places.len()), 2);
        let list = view.read_with(cx, |view, _| view.whole().unwrap().list.clone());
        list.scroll_to(ListOffset {
            item_ix: 200,
            offset_in_item: px(0.),
        });
        view.update(cx, |view, cx| view.open_file("c.txt".into(), None, cx));
        // A local file in the worktree is the worktree's; one outside
        // shows by its own path.
        view.update(cx, |view, cx| {
            view.view_local(dir.path().join("c.txt"), Some(7), cx);
            view.view_local(log.clone(), Some(11), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.places.len(), 4);
            let viewing = view.whole().expect("the log");
            assert_eq!(viewing.local.as_deref(), Some(log.as_path()));
            assert_eq!(viewing.git, Git::Unknown);
            assert!(viewing.git_req.is_none());
            assert!(view.can_step(false) && !view.can_step(true));
        });

        assert!(step(false, cx));
        assert_eq!(shown(&view, cx), Some(("c.txt".into(), Some(7))));
        assert!(step(false, cx));
        assert_eq!(shown(&view, cx), Some(("b.txt".into(), Some(30))));
        let top = view.read_with(cx, |view, _| {
            view.whole().unwrap().list.logical_scroll_top().item_ix
        });
        assert_eq!(top, 200);
        assert!(step(false, cx));
        assert_eq!(shown(&view, cx), None);
        assert!(!step(false, cx));
        assert!(step(true, cx) && step(true, cx));
        assert_eq!(shown(&view, cx), Some(("c.txt".into(), Some(7))));

        // Going to the changes from a file is a place too, and drops the
        // log ahead.
        view.update(cx, |view, cx| {
            view.go_to("a.txt".into(), Goal::Line(None), cx)
        });
        assert_eq!(shown(&view, cx), None);
        assert!(view.read_with(cx, |view, _| !view.can_step(true)));
        assert!(step(false, cx));
        assert_eq!(shown(&view, cx), Some(("c.txt".into(), Some(7))));

        view.update(cx, |view, cx| view.reset_places(cx));
        assert_eq!(shown(&view, cx), None);
        assert!(view.read_with(cx, |view, _| !view.can_step(false) && !view.can_step(true)));

        // A folder has no changes: a file cited in it shows itself.
        view.update(cx, |view, cx| {
            view.set_folder(
                Some(NoGit {
                    project: ProjectId("f".into()),
                    name: "f".into(),
                    path: outside.path().to_str().unwrap().into(),
                    home: false,
                }),
                cx,
            );
            view.set_target(None, None, cx);
            view.open_file("run.log".into(), Some(5), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let viewing = view.viewing.as_ref().expect("viewing");
            assert_eq!(viewing.local.as_deref(), Some(log.as_path()));
            assert_eq!(viewing.external, Some("Open in the default app"));
            assert!(matches!(viewing.patch, Some(Patch::Ready { .. })));
        });
    }

    /// An HTML document's source in the viewer offers the browser, which
    /// its menu opens it in.
    #[gpui::test]
    fn the_viewer_opens_html_in_the_browser(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let page = outside.path().join("plan.html");
        std::fs::write(&page, "<h1>Plan</h1>\n").unwrap();
        let (view, cx) = file_panel(dir.path(), &[], cx);
        view.update(cx, |view, cx| view.view_local(page.clone(), None, cx));
        cx.run_until_parked();
        let items = view.read_with(cx, |view, cx| view.menu_items(cx));
        let item = (items.iter())
            .find(|item| item.label.as_ref() == "Open in browser")
            .expect("Open in browser");
        assert_eq!(item.action, Some(file_mode::MenuPick::OpenExternally));
        view.update_in(cx, |view, window, cx| {
            view.picked(file_mode::MenuPick::OpenExternally, window, cx)
        });
        let url = url::Url::from_file_path(&page).unwrap().to_string();
        assert_eq!(cx.opened_url(), Some(url));
    }

    /// Find counts the matches in the file shown and steps through them,
    /// wrapping; a query that is a line's number goes to the line.
    #[gpui::test]
    fn find_steps_through_a_file_and_goes_to_a_line(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let text: String = (1..=44)
            .map(|n| match n % 10 {
                0 => format!("the Needle of line {n}\n"),
                _ => format!("line {n}\n"),
            })
            .collect();
        std::fs::write(dir.path().join("b.txt"), text).unwrap();
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        view.update(cx, |view, cx| view.open_file("b.txt".into(), None, cx));
        cx.run_until_parked();

        find(&view, "needle", cx);
        assert_eq!(count(&view, cx).as_deref(), Some("1/4"));
        view.read_with(cx, |view, _| {
            let find = view.find.as_ref().unwrap();
            let rows: Vec<_> = find.hits.iter().map(|h| (h.file, h.row)).collect();
            assert_eq!(rows, [(None, 9), (None, 19), (None, 29), (None, 39)]);
            assert_eq!(find.hits[0].range, 4..10);
            assert_eq!(find.ticks.len(), 4);
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(count(&view, cx).as_deref(), Some("2/4"));
        cx.simulate_keystrokes("shift-enter shift-enter");
        assert_eq!(count(&view, cx).as_deref(), Some("4/4"));
        cx.simulate_keystrokes("enter");
        assert_eq!(count(&view, cx).as_deref(), Some("1/4"));
        find(&view, "nothing like it", cx);
        assert_eq!(count(&view, cx).as_deref(), Some("No matches"));

        // Esc closes the bar, not the file.
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| {
            assert!(view.find.is_none() && view.whole().is_some());
        });
        assert!(view.update_in(cx, |view, window, _| view.focus.is_focused(window)));

        // ⌃G opens it asking for a line.
        cx.simulate_keystrokes("ctrl-g");
        let query = view.read_with(cx, |view, cx| {
            let find = view.find.as_ref().expect("the bar");
            find.editor.read(cx).text().to_owned()
        });
        assert_eq!(query, ":");
        assert_eq!(count(&view, cx), None);
        find(&view, ":40", cx);
        assert_eq!(count(&view, cx).as_deref(), Some("line 40 of 44"));
        assert_eq!(shown(&view, cx), Some(("b.txt".into(), Some(40))));
        find(&view, ":900", cx);
        assert_eq!(count(&view, cx).as_deref(), Some("line 44 of 44"));
        // Enter on a line is done with the bar.
        cx.simulate_keystrokes("enter");
        assert!(view.read_with(cx, |view, _| view.find.is_none()));
        assert_eq!(shown(&view, cx), Some(("b.txt".into(), Some(44))));
    }

    #[gpui::test]
    fn rendered_quotes_require_a_selected_chat_and_a_fresh_selection(cx: &mut TestAppContext) {
        use selectable::Pos;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("guide.md"), "A paragraph").unwrap();
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
        cx.run_until_parked();
        let selection = view.read_with(cx, |view, _| view.rendered_selection());
        selection.update_in(cx, |s, window, cx| {
            window.focus(&s.focus_handle(cx), cx);
            let at = |offset| Pos {
                key: (0, 1),
                offset,
            };
            s.select(at(2), at(11), cx);
        });
        // The panel has a comment recipient, but no chat is selected.
        cx.simulate_keystrokes(">");
        assert!(selection.read_with(cx, |s, _| s.range().is_some()));
        view.update(cx, |view, cx| {
            view.set_quote_target(Some(recipient(false).id), cx)
        });
        assert!(selection.read_with(cx, |s, _| s.range().is_none()));
    }

    /// A Markdown file shows rendered, others as their lines. Switched to
    /// its source, it stays on the same part and shows so again when
    /// opened again; find and go to line work on either.
    #[gpui::test]
    fn markdown_shows_rendered_until_switched_to_its_source(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::from("# Guide\n\nSee [the other](other.md).\n\n");
        for n in 1..=40 {
            text.push_str(&format!("## Part {n}\n\nThe needle of part {n}.\n\n"));
        }
        std::fs::write(dir.path().join("guide.md"), &text).unwrap();
        std::fs::write(dir.path().join("other.md"), "# Other\n").unwrap();
        numbered(&dir.path().join("b.txt"), 10);
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        let rendered = |view: &Entity<ChangesView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.rendered().is_some())
        };

        view.update(cx, |view, cx| view.open_file("b.txt".into(), None, cx));
        cx.run_until_parked();
        assert!(!rendered(&view, cx));

        view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
        cx.run_until_parked();
        assert!(rendered(&view, cx));
        view.read_with(cx, |view, _| {
            let r = view.rendered().unwrap();
            // The title, the paragraph, then a heading and a paragraph a
            // part.
            assert_eq!(r.list.item_count(), 82);
            assert_eq!(r.line_of_item(2), Some(5));
            assert_eq!(r.item_of_line(6), 2);
        });

        // Find searches the rendered text; a line's number goes to the
        // block it is in.
        find(&view, "needle", cx);
        assert_eq!(count(&view, cx).as_deref(), Some("1/40"));
        view.read_with(cx, |view, _| {
            let hit = &view.find.as_ref().unwrap().hits[1];
            assert_eq!((hit.row, hit.para, hit.range.clone()), (5, 1, 4..10));
        });
        find(&view, ":43", cx);
        assert_eq!(count(&view, cx).as_deref(), Some("line 43 of 164"));
        let top = |view: &Entity<ChangesView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.shown_list().logical_scroll_top().item_ix)
        };
        // Line 43 is part 10's paragraph.
        assert_eq!(top(&view, cx), 21);
        cx.simulate_keystrokes("enter");

        // The source shows the line the block at the top starts on, and
        // the rendered view the block again.
        view.update(cx, |view, cx| view.show_source(true, cx));
        assert!(!rendered(&view, cx));
        assert_eq!(top(&view, cx), 42);
        let edit = view.read_with(cx, |view, _| view.file_in_view().unwrap().1);
        assert_eq!(edit, Some(43));
        view.update(cx, |view, cx| view.show_source(false, cx));
        assert!(rendered(&view, cx));
        assert_eq!(top(&view, cx), 21);
        let edit = view.read_with(cx, |view, _| view.file_in_view().unwrap().1);
        assert_eq!(edit, Some(43));

        // The source holds for the file, opened again, but not another.
        view.update(cx, |view, cx| view.show_source(true, cx));
        view.update(cx, |view, cx| view.open_file("other.md".into(), None, cx));
        cx.run_until_parked();
        assert!(rendered(&view, cx));
        view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
        cx.run_until_parked();
        assert!(!rendered(&view, cx));
        view.update(cx, |view, cx| view.show_source(false, cx));
        view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
        cx.run_until_parked();
        assert!(rendered(&view, cx));
    }

    /// A rendered file read again as it changes stays at the line of the
    /// source its top block starts on.
    #[gpui::test]
    fn rendered_markdown_is_read_again_in_place(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        let parts = |from: u32| -> String {
            (from..=300)
                .map(|n| format!("Paragraph {n}.\n\n"))
                .collect()
        };
        std::fs::write(&file, parts(1)).unwrap();
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        view.update(cx, |view, cx| view.open_file("notes.md".into(), None, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| view.rendered().unwrap().scroll_to_line(61));
        // Paragraph 31, on line 61, is the 31st block.
        let at = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                let r = view.rendered().unwrap();
                (r.list.logical_scroll_top().item_ix, r.top_line())
            })
        };
        assert_eq!(at(cx), (30, Some(61)));
        // A block more before it: line 61 is still at the top.
        std::fs::write(&file, format!("# New\n\n{}", parts(1))).unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(at(cx), (30, Some(61)));
    }

    /// In the changes, find searches the rows of the diffs shown, and
    /// again as they are read.
    #[gpui::test]
    fn find_searches_the_diffs_shown(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        find(&view, "beta", cx);
        assert_eq!(count(&view, cx).as_deref(), Some("No matches"));
        patched_with(&view, &[" alpha", "-beta", "+beta beta", " gamma"], cx);
        assert_eq!(count(&view, cx).as_deref(), Some("1/3"));
        view.read_with(cx, |view, _| {
            let find = view.find.as_ref().unwrap();
            assert!(find.hits.iter().all(|hit| hit.file == Some(0)));
        });
        view.update(cx, |view, cx| view.step_find(false, cx));
        assert_eq!(count(&view, cx).as_deref(), Some("3/3"));
    }

    /// The file shown is read again when it changes on disk, staying
    /// where it is scrolled.
    #[gpui::test]
    fn a_viewed_file_is_read_again_as_it_changes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("b.txt");
        numbered(&file, 300);
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        view.update(cx, |view, cx| view.open_file("b.txt".into(), Some(100), cx));
        branch_changed(&view, &[], cx);
        let list = view.read_with(cx, |view, _| view.whole().unwrap().list.clone());
        list.scroll_to(ListOffset {
            item_ix: 120,
            offset_in_item: px(0.),
        });
        numbered(&file, 280);
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let viewing = view.whole().expect("the whole file");
            let Some(Patch::Ready { prepared, .. }) = &viewing.patch else {
                panic!("not read");
            };
            assert_eq!(prepared.rows.len(), 280);
            assert_eq!(viewing.list.logical_scroll_top().item_ix, 120);
            // What the branch did to it is asked again.
            assert!(viewing.git_req.is_some());
        });
        // Gone, it says so.
        std::fs::remove_file(&file).unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| {
            matches!(view.viewing.as_ref().unwrap().patch, Some(Patch::Note(_)))
        }));
    }

    #[gpui::test]
    fn an_image_shows_as_a_picture_and_is_read_again_as_it_changes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shot.png");
        image::RgbaImage::from_pixel(40, 30, image::Rgba([9, 9, 9, 0]))
            .save(&file)
            .unwrap();
        let (view, cx) = file_panel(dir.path(), &["a.txt"], cx);
        view.update(cx, |view, cx| view.open_file("shot.png".into(), None, cx));
        cx.run_until_parked();
        let header = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| {
                let viewing = view.viewing.as_ref().unwrap();
                assert!(viewing.patch.is_none(), "no lines are read");
                viewing.picture.as_ref().expect("a picture").header()
            })
        };
        let bytes = std::fs::metadata(&file).unwrap().len();
        let size = crate::fmt::bytes(bytes);
        assert_eq!(header(cx), Some(format!("40×30 · {size}")));
        image::RgbaImage::from_pixel(80, 30, image::Rgba([9, 9, 9, 255]))
            .save(&file)
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        assert!(header(cx).unwrap().starts_with("80×30 · "));
        // One that can't be decoded says so.
        std::fs::write(&file, b"not a png").unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let picture = view.viewing.as_ref().unwrap().picture.as_ref().unwrap();
            assert!(matches!(picture.read, Some(Err(_))));
        });
    }

    #[cfg(unix)]
    #[test]
    fn local_files_read_as_text_at_most_the_cap_and_never_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);

        let big = path("big.log");
        let line = "é".repeat(39) + "\n";
        let text = line.repeat((VIEW_BYTES as usize / line.len()) + 100);
        std::fs::write(&big, &text).unwrap();
        let read = read_text(&big).unwrap();
        assert_eq!(read.cut, Some(text.len() as u64));
        let shown: usize = read.lines.iter().map(|l| l.len() + 1).sum();
        assert!(shown <= VIEW_BYTES as usize + 1 && shown > VIEW_BYTES as usize - line.len());

        let exact = path("exact.log");
        std::fs::write(&exact, "a".repeat(VIEW_BYTES as usize)).unwrap();
        assert_eq!(read_text(&exact).unwrap().cut, None);

        std::fs::write(path("nul.bin"), b"text\0more").unwrap();
        assert!(read_text(&path("nul.bin")).unwrap_err().contains("binary"));
        std::fs::write(path("latin1.txt"), b"caf\xe9\n").unwrap();
        assert!(
            read_text(&path("latin1.txt"))
                .unwrap_err()
                .contains("UTF-8")
        );
        std::fs::write(path("empty.txt"), b"").unwrap();
        assert!(read_text(&path("empty.txt")).unwrap_err().contains("empty"));
        assert!(read_text(dir.path()).unwrap_err().contains("isn't a file"));
        assert!(read_text(&path("missing")).is_err());

        // A pipe isn't read, so nothing waits on a writer.
        let fifo = path("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_text(&fifo).unwrap_err().contains("isn't a file"));
    }

    /// Every fetch the panel asked, in order.
    fn fetches(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Vec<(FetchId, FetchReq)> {
        view.read_with(cx, |view, cx| view.hub.read(cx).asked().to_vec())
    }

    #[gpui::test]
    fn theme_switch_updates_syntax_and_rendered_markdown_without_reloading(
        cx: &mut TestAppContext,
    ) {
        use chasm_config::{ThemeId, ThemeSetting};
        use chasm_ui::scheme;

        cx.update(chasm_ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("guide.md"), "# Guide\n\nHello world.\n").unwrap();
        let (view, cx) = file_panel(dir.path(), &["a.rs"], cx);

        view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
        cx.run_until_parked();

        let (initial_syntax, initial_md_text, initial_blocks) = view.read_with(cx, |view, _| {
            let rendered = view.rendered().unwrap();
            (
                view.syntax.as_ref().unwrap().keyword,
                rendered.style().text_color,
                rendered.list.item_count(),
            )
        });
        assert_eq!(initial_md_text, gpui::Hsla::from(scheme::DEFAULT.text));

        let fetches_before = fetches(&view, cx).len();
        // Modify the file on disk after opening: theme restyling must not reload it.
        std::fs::write(
            dir.path().join("guide.md"),
            "# Replaced\n\nOne.\n\nTwo.\n\nThree.\n",
        )
        .unwrap();

        cx.update(|_, cx| {
            chasm_ui::theme::set_theme_config(
                ThemeSetting::Fixed(ThemeId::CatppuccinLatte),
                ThemeId::CatppuccinLatte,
                ThemeId::Default,
                cx,
            );
        });
        cx.run_until_parked();

        let (latte_syntax, latte_md_text, latte_blocks) = view.read_with(cx, |view, _| {
            let rendered = view.rendered().unwrap();
            (
                view.syntax.as_ref().unwrap().keyword,
                rendered.style().text_color,
                rendered.list.item_count(),
            )
        });
        assert_ne!(latte_syntax, initial_syntax);
        assert_eq!(latte_md_text, gpui::Hsla::from(scheme::LATTE.text));
        assert_eq!(latte_blocks, initial_blocks);
        assert_eq!(fetches(&view, cx).len(), fetches_before);

        cx.update(|_, cx| {
            chasm_ui::theme::set_theme_config(
                ThemeSetting::Fixed(ThemeId::CatppuccinMocha),
                ThemeId::CatppuccinLatte,
                ThemeId::Default,
                cx,
            );
        });
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let rendered = view.rendered().unwrap();
            assert_eq!(
                rendered.style().text_color,
                gpui::Hsla::from(scheme::MOCHA.text)
            );
            assert_eq!(rendered.list.item_count(), initial_blocks);
        });
    }
}
