//! One file in place of the changes: its bar, its lines, and the places
//! the panel showed.
//!
//! The panel is on a [`Place`]: the changes, or a file. Opening a file
//! goes to a new place after the one shown, dropping those ahead of it;
//! back and forward step through them, a file coming back where it was
//! scrolled to. Closing the panel forgets them.
//!
//! A file shows whole and read-only, at the line it was opened at, which
//! is marked. It is read again when it changes on disk, staying where it
//! is scrolled. Only its first [`VIEW_BYTES`] are read, and binary or
//! non-UTF-8 files aren't shown.
//!
//! A server's file shows alike, from a copy of it here
//! ([`crate::server_files`]). Neither its path nor the copy is offered to
//! this machine's apps.
//!
//! The bar says what the branch did to a file of the worktree. One it
//! changed shows bars beside the lines added and changed and a notch
//! where lines were removed, and has a switch to its diff on the branch:
//! the panel's own, with its comments, alone under the same bar.

use crate::style::Pressable;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chasm_ui::menu::{MenuItem, MenuTrigger as _, anchored_menu, menu_panel};

use super::*;
use crate::hosts::HostId;
use crate::icons::{Icon, icon};
use crate::prefix::Cmd;
use crate::server_files::{For, ServerFiles, Want};

/// How often the file shown is checked for a change on disk.
pub(super) const REREAD: std::time::Duration = std::time::Duration::from_secs(1);

/// How often a server's is, which takes a question to it.
const SERVER_REREAD: std::time::Duration = std::time::Duration::from_secs(3);

/// The width under which a bar with a switch or a diff drops the file's
/// folder, its buttons' labels and the diff's split and wrap buttons.
const TIGHT: f32 = 620.;

/// The text role of the file's name in the bar, which the text beside it
/// shares a baseline with.
const NAME: style::ty::Type = style::ty::LABEL.code();

/// The places kept for back and forward.
const PLACES: usize = 50;

/// The longest extension, dot included, the bar keeps whole while the
/// rest of a file's name gives way to an ellipsis.
const EXTENSION_MAX: usize = 10;

/// A file's name split for the bar: the stem, which an ellipsis can
/// shorten, and the extension, kept whole after it. A name without an
/// extension, a dotfile's, or one whose extension is long is all stem.
fn name_parts(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 && at + 1 < name.len() && name.len() - at <= EXTENSION_MAX => {
            name.split_at(at)
        }
        _ => (name, ""),
    }
}

/// One of the ways a file can show, as its bar's switch names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Rendered,
    Source,
    File,
    Diff,
}

impl View {
    fn label(self) -> &'static str {
        match self {
            View::Rendered => "Rendered",
            View::Source => "Source",
            View::File => "File",
            View::Diff => "Diff",
        }
    }

    fn tip(self) -> &'static str {
        match self {
            View::Rendered => "The file rendered",
            View::Source => "The file's source",
            View::File => "The whole file",
            View::Diff => "What the branch changed in it",
        }
    }

    fn id(self) -> &'static str {
        match self {
            View::Rendered => "changes-rendered-tab",
            View::Source => "changes-source-tab",
            View::File => "changes-file-tab",
            View::Diff => "changes-diff-tab",
        }
    }
}

/// The views a file's switch offers: a Markdown file's rendered and
/// source, or a changed file's whole; then a changed file's diff. None
/// for an unchanged file that is not Markdown.
fn views(markdown: bool, changed: bool) -> Vec<View> {
    let mut views = match (markdown, changed) {
        (true, _) => vec![View::Rendered, View::Source],
        (false, true) => vec![View::File],
        (false, false) => return Vec::new(),
    };
    if changed {
        views.push(View::Diff);
    }
    views
}

/// What the file bar has room for beside its fixed buttons, in a panel
/// `width` wide (zero before it is known) whose switch offers `views`,
/// showing a diff or not. A state chip, such as "Unchanged", takes about
/// a view's room, so it counts as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BarFit {
    /// The file's folder after its name, and the Edit button's label.
    labels: bool,
    /// The diff's added and removed counts in its switch.
    counts: bool,
    /// The diff's split and wrap buttons. Side by side needs a wider
    /// panel than they leave out, and wrapping is also in the menu.
    diff_controls: bool,
    /// The Find and Edit buttons; otherwise they are in the menu.
    tools: bool,
    /// Every view side by side in the switch; otherwise one button that
    /// names the view showing and steps to the next.
    full_switch: bool,
}

fn bar_fit(width: Pixels, views: usize, diff: bool) -> BarFit {
    let known = width > px(0.);
    let under = |limit: f32| known && width < px(limit);
    let narrow = under(NARROW);
    BarFit {
        labels: !(narrow || ((views > 0 || diff) && under(TIGHT))),
        counts: !under(COUNTS),
        diff_controls: !under(TIGHT),
        tools: !narrow,
        full_switch: !(narrow || (views > 2 && under(SWITCH))),
    }
}

/// The width under which a file bar's switch drops the diff's counts.
const COUNTS: f32 = 560.;

/// The width under which a switch of three views collapses to one
/// button; one of two collapses in a narrow panel.
const SWITCH: f32 = 480.;

/// Which of a file's two views shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tab {
    /// Its lines, whole.
    File,
    /// Its diff on the branch.
    Diff,
}

/// What the branch did to the file shown.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Git {
    /// Not known: not asked yet, not in a worktree, or the list of
    /// changes was cut short of it.
    Unknown,
    Unchanged,
    Changed(ChangedFile),
}

/// What the branch did at a line of the file shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mark {
    Added,
    Changed,
    /// Lines before it were removed.
    RemovedAbove,
}

/// A file the panel shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FileRef {
    /// Relative to the worktree.
    Worktree(String),
    /// Wherever it is on the panel's host.
    Local(PathBuf),
}

/// Something the panel showed.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Place {
    Changes,
    File {
        file: FileRef,
        /// The line marked.
        line: Option<u32>,
        /// The row at the top when it was left.
        top: Option<usize>,
    },
}

/// What the file bar's menu does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuPick {
    CopyPath,
    CopyAbsolute,
    GoToLine,
    Wrap,
    OpenExternally,
    Reveal,
    Find,
    Edit,
}

/// A file's modification time and size: it changed when they did.
pub(super) type Stamp = Option<(std::time::SystemTime, u64)>;

pub(super) fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The lines of the new file the branch touched, from its patch.
pub(super) fn marks(prepared: &Prepared) -> HashMap<u32, Mark> {
    let mut out = HashMap::new();
    let line = |row: usize| review::line(prepared, row);
    let n = prepared.rows.len();
    let mut row = 0;
    while row < n {
        let Some(l) = line(row) else {
            row += 1;
            continue;
        };
        if l.sign == diff::Sign::Same {
            row += 1;
            continue;
        }
        // A block: the lines removed, then the lines put in their place.
        let mut removed = 0;
        while line(row).is_some_and(|l| l.sign == diff::Sign::Removed) {
            removed += 1;
            row += 1;
        }
        let mut added = 0;
        while let Some(l) = line(row).filter(|l| l.sign == diff::Sign::Added) {
            if let Some(new) = l.new {
                let mark = match added < removed {
                    true => Mark::Changed,
                    false => Mark::Added,
                };
                out.insert(new, mark);
            }
            added += 1;
            row += 1;
        }
        if added == 0
            && let Some(new) = line(row).and_then(|l| l.new)
        {
            out.entry(new).or_insert(Mark::RemovedAbove);
        }
    }
    out
}

/// A file to show.
struct Shown {
    /// What it is called.
    path: String,
    /// Where it is, if it was opened by its own path and not a worktree's.
    local: Option<PathBuf>,
    absolute: PathBuf,
    /// The line to mark.
    line: Option<u32>,
    /// The row it was left at.
    top: Option<usize>,
}

impl ChangesView {
    /// The file shown whole, if one is.
    pub(super) fn whole(&self) -> Option<&Viewing> {
        self.viewing.as_ref().filter(|v| v.tab == Tab::File)
    }

    /// The server the panel's files are on; `None` for this machine.
    pub(super) fn server(&self, cx: &App) -> Option<HostId> {
        let host = self.hub.read(cx).host();
        (!host.is_local()).then(|| host.clone())
    }

    /// Shows the file at `path`, relative to the worktree, whole at
    /// `line`.
    pub fn open_file(&mut self, path: String, line: Option<u32>, cx: &mut Context<Self>) {
        if let Some(folder) = &self.folder {
            let path = Path::new(&folder.path).join(path);
            return self.visit(FileRef::Local(path), line, cx);
        }
        self.visit(FileRef::Worktree(path), line, cx);
    }

    /// Shows the file at `path` on the panel's host, which may be outside
    /// the worktree, whole at `line`. A file in the worktree shows as a
    /// citation of it does.
    pub fn view_local(&mut self, path: PathBuf, line: Option<u32>, cx: &mut Context<Self>) {
        if self.server(cx).is_some() {
            // Where links lead is the server's to say.
            let path = rendered::normal(&path);
            let inside = (self.worktree.as_ref().filter(|_| self.folder.is_none()))
                .and_then(|w| path.strip_prefix(&w.path).ok()?.to_str())
                .filter(|inside| !inside.is_empty())
                .map(str::to_owned);
            return match inside {
                Some(inside) => self.open_file(inside, line, cx),
                None => self.visit(FileRef::Local(path), line, cx),
            };
        }
        if self.folder.is_none()
            && let Some(worktree) = &self.worktree
            && let (Ok(root), Ok(file)) = (
                chasm_core::os::canonicalize(Path::new(&worktree.path)),
                chasm_core::os::canonicalize(&path),
            )
            && let Ok(inside) = file.strip_prefix(&root)
            && let Some(inside) = inside.to_str()
            && !inside.is_empty()
        {
            return self.open_file(inside.to_owned(), line, cx);
        }
        self.visit(FileRef::Local(path), line, cx);
    }

    /// Notes where the place shown is scrolled to, before leaving it.
    fn leave(&mut self) {
        if self.viewing.is_none() {
            return self.note_behind();
        }
        // The row of the source a rendered file's top block starts on.
        let top = match self.rendered() {
            Some(rendered) => rendered.top_line().map(|line| line as usize - 1),
            None => (self.whole()).map(|v| v.list.logical_scroll_top().item_ix),
        };
        let marked = self.viewing.as_ref().and_then(|v| v.line);
        if let Some(Place::File { top: at, line, .. }) = self.places.get_mut(self.place) {
            *at = top;
            *line = marked;
        }
    }

    /// Goes to `file` at `line` as a new place after the one shown; the
    /// file shown already only moves to the line.
    fn visit(&mut self, file: FileRef, line: Option<u32>, cx: &mut Context<Self>) {
        self.leave();
        let viewed = match (&file, &self.worktree) {
            (FileRef::Local(path), _) => Some(path.clone()),
            (FileRef::Worktree(path), Some(at)) => Some(Path::new(&at.path).join(path)),
            (FileRef::Worktree(_), None) => None,
        };
        if let Some(path) = viewed {
            cx.emit(ChangesEvent::Viewed(path));
        }
        let place = Place::File {
            file: file.clone(),
            line,
            top: None,
        };
        let same = matches!(&self.places[self.place], Place::File { file: f, .. } if *f == file);
        if same {
            self.places[self.place] = place;
        } else {
            self.push(place);
        }
        self.show_place(cx);
    }

    fn push(&mut self, place: Place) {
        self.places.truncate(self.place + 1);
        self.places.push(place);
        if self.places.len() > PLACES {
            self.places.remove(0);
        }
        self.place = self.places.len() - 1;
    }

    /// Goes to the changes, as a new place if a file shows.
    pub(super) fn show_changes(&mut self, cx: &mut Context<Self>) {
        if self.viewing.is_none() {
            return;
        }
        self.leave();
        self.push(Place::Changes);
        self.show_place(cx);
    }

    /// Whether there is a place to step back to, or forward.
    pub fn can_step(&self, forward: bool) -> bool {
        match forward {
            true => self.place + 1 < self.places.len(),
            false => self.place > 0,
        }
    }

    /// Steps to the place before the one shown, or after it; false if
    /// there is none.
    pub fn step(&mut self, forward: bool, cx: &mut Context<Self>) -> bool {
        if !self.can_step(forward) {
            return false;
        }
        let from_diff = self.viewing.is_none();
        self.leave();
        if let Some(behind) = self.behind.as_mut().filter(|_| from_diff) {
            behind.from_diff = true;
        }
        self.place = match forward {
            true => self.place + 1,
            false => self.place - 1,
        };
        self.show_place(cx);
        true
    }

    /// Forgets the places and the file shown: the panel closed, or shows
    /// another worktree.
    pub fn reset_places(&mut self, cx: &mut Context<Self>) {
        let was = self.viewing.take().is_some();
        self.places = vec![Place::Changes];
        self.place = 0;
        self.file_menu = false;
        self.drop_find(cx);
        if was && !self.uncover() {
            self.relist();
        }
        self.behind = None;
        cx.notify();
    }

    /// Shows the place the panel is on.
    fn show_place(&mut self, cx: &mut Context<Self>) {
        self.file_menu = false;
        self.scroll_x = px(0.);
        match self.places[self.place].clone() {
            Place::Changes => {
                self.viewing = None;
                self.drain_graveyard(None, cx);
                self.going = None;
                // Every file again, where only the file's diff showed.
                let back = self.uncover();
                if !back {
                    self.relist();
                }
                if !back
                    && self.all_files
                    && let Some(index) = self.selected
                    && let Some(at) = self.items.iter().position(|i| *i == Item::Header(index))
                {
                    self.jump(ListOffset {
                        item_ix: at,
                        offset_in_item: px(0.),
                    });
                }
            }
            Place::File { file, line, top } => {
                if let Some(server) = self.server(cx) {
                    let (shown, local, path) = match file {
                        FileRef::Worktree(path) => {
                            let Some(worktree) = &self.worktree else {
                                return;
                            };
                            let absolute = Path::new(&worktree.path).join(&path);
                            (path, None, absolute)
                        }
                        FileRef::Local(path) => (
                            path.to_string_lossy().into_owned(),
                            Some(path.clone()),
                            path,
                        ),
                    };
                    self.going = None;
                    let file = Shown {
                        path: shown,
                        local,
                        absolute: path,
                        line,
                        top,
                    };
                    self.show_server_file(server, file, cx);
                    self.relist();
                    self.ask_git(cx);
                    self.refind(cx);
                    cx.notify();
                    return;
                }
                let (shown, local, path, read): (_, _, _, Reader) = match file {
                    FileRef::Worktree(path) => {
                        let Some(worktree) = self.worktree.clone() else {
                            return;
                        };
                        let root = PathBuf::from(&worktree.path);
                        let absolute = root.join(&path);
                        let inside = path.clone();
                        let read: Reader = match picture::kind(&absolute) {
                            Some(kind) => Reader::Picture(
                                kind,
                                Arc::new(move |svg| {
                                    picture::load(kind, &within(&root, &inside)?, None, svg)
                                }),
                            ),
                            None => Reader::Text(Arc::new(move || read_whole(&root, &inside))),
                        };
                        (path, None, absolute, read)
                    }
                    FileRef::Local(path) => {
                        let shown = crate::paths::tilde(&path.to_string_lossy());
                        let file = path.clone();
                        let read: Reader = match picture::kind(&path) {
                            Some(kind) => Reader::Picture(
                                kind,
                                Arc::new(move |svg| picture::load(kind, &file, None, svg)),
                            ),
                            None => Reader::Text(Arc::new(move || read_text(&file))),
                        };
                        (shown, Some(path.clone()), path, read)
                    }
                };
                self.going = None;
                let file = Shown {
                    path: shown,
                    local,
                    absolute: path,
                    line,
                    top,
                };
                self.show_read(file, read, cx);
                // The changes behind it show one file's diff at most.
                self.relist();
                self.ask_git(cx);
            }
        }
        self.refind(cx);
        cx.notify();
    }

    /// Shows the file `read` reads, at `absolute`, as `path`, and reads it
    /// again whenever it changes.
    fn show_read(&mut self, file: Shown, read: Reader, cx: &mut Context<Self>) {
        let (shown, absolute) = (file.path.clone(), file.absolute.clone());
        let (read, picture) = match read {
            Reader::Text(read) => (read, None),
            Reader::Picture(kind, read) => {
                let task = self.read_picture(read, absolute.clone(), cx);
                let picture = picture::Picture::new(kind);
                return self.show_viewing(file, task, Some(picture), cx);
            }
        };
        let markdown = rendered::is_markdown(&absolute);
        let task_absolute = absolute.clone();
        let task = cx.spawn(async move |this, cx| {
            let absolute = task_absolute;
            let mut seen: Stamp = None;
            let mut first = true;
            loop {
                let (now, text) = cx
                    .background_spawn({
                        let (absolute, read) = (absolute.clone(), read.clone());
                        async move {
                            let now = stamp(&absolute);
                            let text = (first || now != seen).then(|| read());
                            let blocks = (text.as_ref())
                                .and_then(|t| t.as_ref().ok())
                                .filter(|_| markdown)
                                .map(|t| rendered::parse(&t.lines));
                            (now, text.map(|text| (text, blocks)))
                        }
                    })
                    .await;
                if let Some((text, blocks)) = text {
                    let (patch, cut) = shown_whole(&shown, text);
                    let shown =
                        this.update(cx, |this, cx| this.viewed(patch, cut, blocks, first, cx));
                    if shown.is_err() {
                        return;
                    }
                }
                seen = now;
                first = false;
                cx.background_executor().timer(REREAD).await;
            }
        });
        self.show_viewing(file, task, picture, cx);
        if markdown {
            self.render_markdown(None, cx);
        }
    }

    /// Has the Markdown file shown, on `server` if on one, show rendered.
    fn render_markdown(&mut self, server: Option<HostId>, cx: &mut Context<Self>) {
        if let Some(viewing) = &mut self.viewing {
            viewing.rendered = Some(rendered::Rendered::new(
                server,
                &viewing.absolute,
                self.web_links.clone(),
                cx,
            ));
        }
    }

    /// [`Self::show_read`], of a file on `server`, whose copies here are
    /// read. Once it shows, it stays while the server can't be asked.
    fn show_server_file(&mut self, server: HostId, file: Shown, cx: &mut Context<Self>) {
        let kind = picture::kind(&file.absolute);
        let markdown = rendered::is_markdown(&file.absolute);
        let shown = file.path.clone();
        let from = file.absolute.to_string_lossy().into_owned();
        let svg = cx.svg_renderer();
        let host = server.clone();
        let task = cx.spawn(async move |this, cx| {
            if kind == Some(picture::Kind::Still) {
                let note =
                    Patch::Note("Chasm can't show a file of this kind from a server.".into());
                let _ = this.update(cx, |this, cx| this.viewed(note, None, None, true, cx));
                return;
            }
            let want = match kind {
                Some(_) => Want::Whole,
                None => Want::Start(VIEW_BYTES + 1),
            };
            let mut seen = None;
            let mut told: Option<String> = None;
            let mut first = true;
            loop {
                let copy = this.update(cx, |_, cx| {
                    ServerFiles::global(cx).update(cx, |files, cx| {
                        files.fetch(&server, &from, want, For::Opening, cx)
                    })
                });
                let Ok(copy) = copy else {
                    return;
                };
                let shown = match copy.await {
                    Ok(copy) if seen == Some(copy.facts) => Ok(()),
                    Ok(copy) => {
                        seen = Some(copy.facts);
                        told = None;
                        let was_first = std::mem::take(&mut first);
                        if let Some(kind) = kind {
                            let svg = svg.clone();
                            let loaded = cx
                                .background_spawn(async move {
                                    picture::load(kind, &copy.path, None, &svg)
                                })
                                .await
                                .map_err(SharedString::from);
                            this.update(cx, |this, cx| this.pictured(loaded, was_first, cx))
                        } else {
                            let (text, blocks) = cx
                                .background_spawn(async move {
                                    let mut text = read_text(&copy.path);
                                    if let Ok(Text {
                                        cut: Some(size), ..
                                    }) = &mut text
                                    {
                                        *size = copy.facts.size;
                                    }
                                    let blocks = (text.as_ref().ok())
                                        .filter(|_| markdown)
                                        .map(|t| rendered::parse(&t.lines));
                                    (text, blocks)
                                })
                                .await;
                            let (patch, cut) = shown_whole(&shown, text);
                            this.update(cx, |this, cx| {
                                this.viewed(patch, cut, blocks, was_first, cx)
                            })
                        }
                    }
                    Err(e) if (e.sure || seen.is_none()) && told.as_ref() != Some(&e.why) => {
                        seen = None;
                        told = Some(e.why.clone());
                        this.update(cx, |this, cx| match kind {
                            Some(_) => this.pictured(Err(e.why.into()), first, cx),
                            None => this.viewed(Patch::Note(e.why), None, None, first, cx),
                        })
                    }
                    Err(_) => Ok(()),
                };
                if shown.is_err() {
                    return;
                }
                cx.background_executor().timer(SERVER_REREAD).await;
            }
        });
        let picture = (kind == Some(picture::Kind::Image))
            .then(|| picture::Picture::new(picture::Kind::Image));
        self.show_viewing(file, task, picture, cx);
        if markdown {
            self.render_markdown(Some(host), cx);
        }
    }

    /// Shows the file at `absolute` as `path`, which `task` reads.
    fn show_viewing(
        &mut self,
        file: Shown,
        task: Task<()>,
        picture: Option<picture::Picture>,
        cx: &mut Context<Self>,
    ) {
        let Shown {
            path,
            local,
            absolute,
            line,
            top,
        } = file;
        // Nothing here opens what is on a server.
        let external = match self.server(cx) {
            Some(_) => None,
            None => crate::chat::opens_externally(&absolute),
        };
        let list = ListState::new(0, ListAlignment::Top, px(200.));
        let selection = code_selection(&list, cx);
        let source = self.sources.contains(&absolute);
        self.viewing = Some(Viewing {
            path,
            local,
            line,
            tab: Tab::File,
            patch: None,
            cut: None,
            external,
            absolute,
            rendered: None,
            source,
            picture,
            selection,
            list,
            land: None,
            top,
            git: Git::Unknown,
            marks: HashMap::new(),
            git_req: None,
            marks_req: None,
            _read: task,
        });
        self.drain_graveyard(None, cx);
    }

    /// The file shown was read as `patch`, cut short of `cut` bytes, and
    /// a Markdown file as `blocks`. Read `first`, it shows where it was
    /// left, else its marked line a third of the way down, or rendered,
    /// its block at the top; read again, it stays where it is scrolled.
    fn viewed(
        &mut self,
        patch: Patch,
        cut: Option<u64>,
        blocks: Option<rendered::Parsed>,
        first: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(viewing) = self.viewing.as_mut() else {
            return;
        };
        if let Some(rendered) = &mut viewing.rendered {
            rendered.set_blocks(blocks.unwrap_or_default(), !first);
            if first {
                let line = match viewing.top {
                    Some(row) => Some(row as u32 + 1),
                    None => viewing.line,
                };
                if let Some(line) = line {
                    rendered.scroll_to_line(line);
                }
            }
            if !first {
                rendered.selection.update(cx, |s, cx| s.clear(cx));
            }
        }
        if let Patch::Ready { prepared, .. } = &patch {
            let rows = prepared.rows.len();
            let last = rows.saturating_sub(1);
            let marked = viewing.line.and_then(|l| review::nearest_row(prepared, l));
            let top = match (first, viewing.top.take()) {
                (true, Some(top)) => ListOffset {
                    item_ix: top.min(last),
                    offset_in_item: px(0.),
                },
                (true, None) => {
                    viewing.land = marked;
                    ListOffset {
                        item_ix: marked.unwrap_or(0).saturating_sub(3),
                        offset_in_item: px(0.),
                    }
                }
                (false, _) => {
                    let top = viewing.list.logical_scroll_top();
                    ListOffset {
                        item_ix: top.item_ix.min(last),
                        ..top
                    }
                }
            };
            viewing.list.reset(rows);
            viewing.list.scroll_to(top);
        }
        viewing.patch = Some(patch);
        viewing.cut = cut;
        if !first {
            // Its rows have other text under the keys they had.
            viewing.selection.update(cx, |s, cx| s.clear(cx));
            self.ask_git(cx);
        }
        self.refind(cx);
        cx.notify();
    }

    /// Brings the row the file landed on a third of the way down its
    /// view, once the view has a height.
    pub(super) fn land(&mut self, window: &Window) {
        // A rendered file lands as it is read; its source, once shown.
        if self.rendered().is_some() {
            return;
        }
        let Some(viewing) = self.viewing.as_mut() else {
            return;
        };
        let Some(row) = viewing.land else {
            return;
        };
        let height = viewing.list.viewport_bounds().size.height;
        if height <= px(0.) {
            // The list learns its height as it is drawn: the next frame
            // lands by it.
            if viewing.tab == Tab::File && matches!(viewing.patch, Some(Patch::Ready { .. })) {
                window.request_animation_frame();
            }
            return;
        }
        viewing.land = None;
        let line = style::ty::CAPTION.code().line.to_pixels(window.rem_size());
        let above = (height / line / 3.) as usize;
        viewing.list.scroll_to(ListOffset {
            item_ix: row.saturating_sub(above),
            offset_in_item: px(0.),
        });
    }

    /// Asks what the branch did to the file shown, if it is the
    /// worktree's.
    pub(super) fn ask_git(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) = self.worktree.clone() else {
            return;
        };
        if self.folder.is_some() || self.viewing.as_ref().is_none_or(|v| v.local.is_some()) {
            return;
        }
        let what = FetchReq::Changes {
            worktree,
            scope: ChangeScope::Branch {},
            turns_of: None,
            ignore_whitespace: false,
        };
        let me = cx.weak_entity();
        let id = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(what.clone(), me, Self::fetched));
        if let Some(viewing) = &mut self.viewing {
            viewing.git_req = Some((id, what));
        }
    }

    /// Takes the answer `fetched` if it is one the file shown asked for.
    pub(super) fn git_fetched(&mut self, fetched: &Fetched, cx: &mut Context<Self>) -> bool {
        let Some(viewing) = self.viewing.as_mut() else {
            return false;
        };
        let is = |req: &Option<(FetchId, FetchReq)>| {
            req.as_ref().is_some_and(|(id, _)| *id == fetched.req)
        };
        if is(&viewing.git_req) {
            viewing.git_req = None;
            let git = match &fetched.body {
                Ok(FetchBody::Changes { changes }) => {
                    match changes.files.iter().find(|f| f.path == viewing.path) {
                        Some(file) => Git::Changed(file.clone()),
                        None if changes.omitted == 0 && changes.unavailable.is_none() => {
                            Git::Unchanged
                        }
                        None => Git::Unknown,
                    }
                }
                _ => Git::Unknown,
            };
            viewing.git = git;
            let want = match (&viewing.git, &self.worktree) {
                (Git::Changed(file), Some(worktree)) if file.lines.is_some() => {
                    Some(FetchReq::ChangedFile {
                        worktree: worktree.clone(),
                        scope: ChangeScope::Branch {},
                        path: file.path.clone(),
                        old_path: file.old_path.clone(),
                        ignore_whitespace: false,
                    })
                }
                _ => None,
            };
            match want {
                Some(what) => {
                    let me = cx.weak_entity();
                    let id = self
                        .hub
                        .update(cx, |hub, _| hub.fetch_to(what.clone(), me, Self::fetched));
                    if let Some(viewing) = &mut self.viewing {
                        viewing.marks_req = Some((id, what));
                    }
                }
                None => {
                    viewing.marks.clear();
                    viewing.marks_req = None;
                }
            }
            self.settle_tab(cx);
            cx.notify();
            return true;
        }
        if is(&viewing.marks_req) {
            viewing.marks_req = None;
            viewing.marks = match &fetched.body {
                Ok(FetchBody::ChangedFile {
                    patch: FilePatch::Hunks { hunks, .. },
                }) => marks(&Prepared::capped(
                    &viewing.path,
                    &diff::patch_hunks(hunks),
                    usize::MAX,
                )),
                _ => HashMap::new(),
            };
            cx.notify();
            return true;
        }
        false
    }

    /// Goes back to the file's lines if its diff shows and the branch no
    /// longer changes it.
    pub(super) fn settle_tab(&mut self, cx: &mut Context<Self>) {
        let Some(viewing) = &self.viewing else {
            return;
        };
        if viewing.tab != Tab::Diff {
            return;
        }
        let listed = matches!(self.listing, Listing::Ready(_))
            && self.listing_req.is_none()
            && self.scope == (ChangeScope::Branch {});
        let gone = listed && !self.files().iter().any(|f| f.path == viewing.path);
        if gone || viewing.git == Git::Unchanged {
            self.show_tab(Tab::File, cx);
        }
    }

    /// Shows the file's lines, or its diff on the branch, at the line the
    /// other had at the top.
    pub(super) fn show_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        let line = (self.line_left()).or_else(|| self.file_in_view().and_then(|(_, line, _)| line));
        let Some(viewing) = self.viewing.as_mut() else {
            return;
        };
        if viewing.tab == tab {
            return;
        }
        self.scroll_x = px(0.);
        match tab {
            Tab::Diff => {
                if !matches!(viewing.git, Git::Changed(_)) {
                    return;
                }
                viewing.tab = Tab::Diff;
                let path = viewing.path.clone();
                if self.hide_tests && review::is_test(&path) {
                    self.set_tests(false, cx);
                }
                self.going = Some((path, Goal::Line(line)));
                if *self.scope_picked() != (ChangeScope::Branch {}) {
                    self.set_scope(ChangeScope::Branch {}, cx);
                } else {
                    self.relist();
                    self.arrive(cx);
                }
            }
            Tab::File => {
                viewing.tab = Tab::File;
                self.going = None;
                if let (Some(line), Some(rendered)) = (line, &viewing.rendered)
                    && !viewing.source
                {
                    rendered.scroll_to_line(line);
                }
                if let (Some(line), Some(Patch::Ready { prepared, .. })) = (line, &viewing.patch)
                    && let Some(row) = review::nearest_row(prepared, line)
                {
                    viewing.list.scroll_to(ListOffset {
                        item_ix: row,
                        offset_in_item: px(0.),
                    });
                }
            }
        }
        self.refind(cx);
        cx.notify();
    }

    /// Sends the file shown to `line`, marked, a third of the way down;
    /// in a diff, to the nearest line it has. The line it went to and,
    /// of a whole file, how many it has.
    pub(super) fn go_to_line(
        &mut self,
        line: u32,
        cx: &mut Context<Self>,
    ) -> Option<(u32, Option<u32>)> {
        let rendered = self.rendered().is_some();
        if let Some(viewing) = self.viewing.as_mut().filter(|v| v.tab == Tab::File) {
            let Some(Patch::Ready { prepared, .. }) = &viewing.patch else {
                return None;
            };
            let lines = prepared.rows.len() as u32;
            let line = line.clamp(1, lines.max(1));
            if rendered && let Some(rendered) = &viewing.rendered {
                rendered.scroll_to_line(line);
                cx.notify();
                return Some((line, Some(lines)));
            }
            viewing.line = Some(line);
            viewing.land = review::nearest_row(prepared, line);
            cx.notify();
            return Some((line, Some(lines)));
        }
        let index = self.current()?;
        let path = self.files().get(index)?.path.clone();
        let Some(Patch::Ready { prepared, .. }) = self.patches.get(&path) else {
            return None;
        };
        let row = review::nearest_row(prepared, line)?;
        let line = review::line(prepared, row)?.new?;
        if let Some(at) = self.item_of(index, &path, row) {
            self.jump(ListOffset {
                item_ix: at.saturating_sub(3),
                offset_in_item: px(0.),
            });
        }
        cx.notify();
        Some((line, None))
    }

    /// The file shown: its path in the worktree if it is the worktree's,
    /// and its whole path.
    fn shown_paths(&self) -> Option<(Option<String>, PathBuf)> {
        let viewing = self.viewing.as_ref()?;
        match &viewing.local {
            Some(local) => Some((None, local.clone())),
            None => {
                let root = Path::new(&self.worktree.as_ref()?.path);
                Some((Some(viewing.path.clone()), root.join(&viewing.path)))
            }
        }
    }

    pub(super) fn picked(&mut self, pick: MenuPick, window: &mut Window, cx: &mut Context<Self>) {
        self.file_menu = false;
        cx.notify();
        let Some((inside, absolute)) = self.shown_paths() else {
            return;
        };
        let copy = |text: String, cx: &mut Context<Self>| {
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string(text),
            );
        };
        match pick {
            MenuPick::CopyPath => {
                let path = inside.unwrap_or_else(|| absolute.to_string_lossy().into_owned());
                copy(path, cx)
            }
            MenuPick::CopyAbsolute => copy(absolute.to_string_lossy().into_owned(), cx),
            MenuPick::GoToLine => self.open_find(Some(":"), window, cx),
            MenuPick::Wrap => self.set_wrap(!self.wrap_on, cx),
            MenuPick::OpenExternally => crate::chat::open_externally(&absolute, cx),
            MenuPick::Reveal => crate::desktop::reveal(&absolute, cx),
            MenuPick::Find => self.open_find(None, window, cx),
            MenuPick::Edit => cx.emit(ChangesEvent::Edit),
        }
    }

    pub(super) fn menu_items(&self, cx: &App) -> Vec<MenuItem<MenuPick>> {
        let Some(viewing) = &self.viewing else {
            return Vec::new();
        };
        let mut items = Vec::new();
        // A narrow bar leaves Find and Edit to the menu.
        if !bar_fit(self.width, 0, false).tools && !lines_less(viewing) {
            let keyed = |label, pick, cmd| {
                MenuItem::action(label, pick)
                    .when_some(crate::keymap::shortcut(cmd, cx), MenuItem::detail)
            };
            items.push(keyed("Find in the file", MenuPick::Find, Cmd::Find));
            items.push(keyed(
                "Open in the editor at this line",
                MenuPick::Edit,
                Cmd::OpenInEditor,
            ));
            items.push(MenuItem::separator());
        }
        if viewing.local.is_none() {
            items.push(MenuItem::action("Copy path", MenuPick::CopyPath));
            items.push(MenuItem::action(
                "Copy absolute path",
                MenuPick::CopyAbsolute,
            ));
        } else {
            items.push(MenuItem::action("Copy path", MenuPick::CopyAbsolute));
        }
        items.push(MenuItem::separator());
        if viewing.picture.is_none() {
            items.push(
                MenuItem::action("Go to line…", MenuPick::GoToLine)
                    .detail(chasm_config::display_key("ctrl-g")),
            );
            items.push(
                MenuItem::action("Wrap long lines", MenuPick::Wrap)
                    .checked(self.wrap_on)
                    .enabled(
                        (!self.split_on || viewing.tab == Tab::File) && self.rendered().is_none(),
                    ),
            );
            items.push(MenuItem::separator());
        }
        if let Some(label) = viewing.external {
            items.push(MenuItem::action(label, MenuPick::OpenExternally));
        }
        if self.server(cx).is_none() {
            items.push(MenuItem::action(crate::open_in::REVEAL, MenuPick::Reveal));
        } else {
            // Its separator parts nothing.
            items.pop();
        }
        items
    }

    /// The bar over a file: back and forward, its name and folder, what
    /// the branch did to it, and what can be done with it; then the
    /// panel's own maximise and close.
    pub(super) fn file_bar(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(viewing) = &self.viewing else {
            return div().into_any_element();
        };
        let outside = viewing.local.is_some() && self.folder.is_none() && self.worktree.is_some();
        let changed = match &viewing.git {
            Git::Changed(file) if !outside => Some(file),
            _ => None,
        };
        let views = views(viewing.rendered.is_some(), changed.is_some());
        let chip_label = match &viewing.git {
            _ if outside => Some("Outside the worktree"),
            Git::Unchanged => Some("Unchanged"),
            Git::Unknown | Git::Changed(_) => None,
        };
        let fit = bar_fit(
            self.width,
            views.len() + usize::from(chip_label.is_some()),
            viewing.tab == Tab::Diff,
        );
        let button = |id: &'static str, glyph: Icon, on: bool, enabled: bool| {
            let color = match (on, enabled) {
                (_, false) => style::alpha(style::muted(), 0.35),
                (true, true) => style::accent(),
                (false, true) => style::muted(),
            };
            div()
                .id(id)
                .flex_none()
                .w(style::height::H26)
                .h(style::height::H22)
                .flex()
                .items_center()
                .justify_center()
                .rounded(style::radius::R6)
                .when(on && enabled, |d| d.bg(style::alpha(style::accent(), 0.14)))
                .when(enabled, |d| d.cursor_pointer().tinted())
                .child(icon(glyph, style::icon::I13).text_color(color))
        };
        let step = |id: &'static str, forward: bool, this: &Self| {
            let can = this.can_step(forward);
            let to = match forward {
                true => this.places.get(this.place + 1),
                false => this.place.checked_sub(1).and_then(|i| this.places.get(i)),
            };
            let tip: SharedString = match to {
                Some(Place::Changes) if forward => "Forward to the changes".into(),
                Some(Place::Changes) => "Back to the changes".into(),
                Some(Place::File { file, .. }) => {
                    let path = match file {
                        FileRef::Worktree(path) => path.clone(),
                        FileRef::Local(path) => path.to_string_lossy().into_owned(),
                    };
                    let way = if forward { "Forward" } else { "Back" };
                    format!("{way} to {}", one_line(basename(&path))).into()
                }
                None if forward => "Forward".into(),
                None => "Back".into(),
            };
            let glyph = if forward {
                Icon::ChevronRight
            } else {
                Icon::ChevronLeft
            };
            button(id, glyph, false, can)
                .tooltip_beside(move |_, cx| {
                    crate::tooltip::command(tip.clone(), Cmd::Navigate { forward }, cx)
                })
                .when(can, |d| {
                    d.on_click(cx.listener(move |this, _, _, cx| {
                        this.step(forward, cx);
                    }))
                })
        };
        let shown = one_line(&viewing.path);
        let base = basename(&shown).to_owned();
        let dir = shown[..shown.len() - base.len()].to_owned();
        let (stem, extension) = name_parts(&base);
        let marked = (viewing.line)
            .filter(|_| viewing.tab == Tab::File)
            .map(|line| format!(":{line}"));
        // The name gives way before anything else in the bar: the folder
        // first, then the stem, to an ellipsis, keeping the extension and
        // the line marked.
        let name = div()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .min_w_0()
            .flex_shrink(100.)
            .ml(style::space::S4)
            .overflow_hidden()
            .whitespace_nowrap()
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .ty(NAME)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(style::strong())
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            // A cut stem's ellipsis against the extension.
                            .text_right()
                            .child(SharedString::from(stem.to_owned())),
                    )
                    .when(!extension.is_empty(), |d| {
                        d.child(
                            div()
                                .flex_none()
                                .child(SharedString::from(extension.to_owned())),
                        )
                    })
                    .children(marked.map(|line| {
                        div()
                            .flex_none()
                            .font_weight(gpui::FontWeight::NORMAL)
                            .text_color(style::accent())
                            .child(line)
                    })),
            )
            .children(
                (viewing.picture.as_ref())
                    .filter(|_| viewing.tab == Tab::File && fit.tools)
                    .and_then(|p| p.header())
                    .map(|header| {
                        div()
                            .min_w_0()
                            // After the folder, before the name.
                            .flex_shrink(100.)
                            .overflow_hidden()
                            .text_ellipsis()
                            .debug_selector(|| "changes-picture-header".to_owned())
                            .ty_beside(style::ty::CAPTION, NAME, cx)
                            .text_color(style::muted())
                            .child(header)
                    }),
            )
            .when(
                fit.labels && !dir.is_empty() && viewing.picture.is_none(),
                |d| {
                    d.child(
                        div()
                            .min_w_0()
                            .flex_shrink(1000.)
                            .overflow_hidden()
                            .text_ellipsis()
                            .ty_beside(style::ty::CAPTION.code(), NAME, cx)
                            .text_color(style::faint())
                            .child(SharedString::from(dir)),
                    )
                },
            );
        // Once the name is gone, the chip gives way to an ellipsis, so the
        // buttons at the end keep their place.
        let chip = chip_label.map(|label| {
            div()
                .min_w_0()
                .ml(style::space::S10)
                .h(style::height::H20)
                .px(style::space::S7)
                .flex()
                .items_center()
                .rounded(style::radius::R5)
                .border_1()
                .border_color(style::border())
                .ty(style::ty::CAPTION)
                .text_color(style::faint())
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(label),
                )
                .into_any_element()
        });
        let showing = match (viewing.tab, viewing.rendered.is_some(), viewing.source) {
            (Tab::Diff, _, _) => View::Diff,
            (Tab::File, true, false) => View::Rendered,
            (Tab::File, true, true) => View::Source,
            (Tab::File, false, _) => View::File,
        };
        let pick = move |view: View, this: &mut Self, cx: &mut Context<Self>| match view {
            View::Rendered => this.show_source(false, cx),
            View::Source => this.show_source(true, cx),
            View::File => this.show_tab(Tab::File, cx),
            View::Diff => this.show_tab(Tab::Diff, cx),
        };
        let lines = changed.and_then(|file| file.lines).filter(|_| fit.counts);
        let seg = |id: &'static str, view: View, on: bool| {
            div()
                .id(id)
                .flex_none()
                .h_full()
                .px(style::space::S8)
                .flex()
                .items_center()
                .gap(style::space::S6)
                .rounded(style::radius::R4)
                .ty(style::ty::CAPTION)
                .whitespace_nowrap()
                .text_color(if on { style::text() } else { style::muted() })
                .when(on, |d| d.bg(style::sel()))
                .child(view.label())
                .when(view == View::Diff, |d| {
                    d.children(lines.map(|lines| counts(lines, style::ty::CAPTION)))
                })
        };
        let segs: Vec<AnyElement> = match fit.full_switch {
            true => (views.iter().copied())
                .map(|view| {
                    let on = view == showing;
                    seg(view.id(), view, on)
                        .when(!on, |d| d.cursor_pointer().hover(|d| d.bg(style::hover())))
                        .tooltip_beside(move |_, cx| crate::tooltip::text(view.tip(), cx))
                        .on_click(cx.listener(move |this, _, _, cx| pick(view, this, cx)))
                        .into_any_element()
                })
                .collect(),
            // Too narrow for every view: the one showing, a click away
            // from the next. A file with no views has no switch.
            false if views.is_empty() => Vec::new(),
            false => {
                let at = views.iter().position(|&v| v == showing).unwrap_or(0);
                let next = views[(at + 1) % views.len()];
                let tip: SharedString = format!("Switch to {}", next.label()).into();
                vec![
                    seg("changes-view-toggle", showing, true)
                        .cursor_pointer()
                        .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
                        .on_click(cx.listener(move |this, _, _, cx| pick(next, this, cx)))
                        .into_any_element(),
                ]
            }
        };
        let lines_less = lines_less(viewing);
        let switch = (!segs.is_empty()).then(|| {
            toolbar::switch()
                .ml(style::space::S10)
                .children(segs)
                .into_any_element()
        });
        let state = chip.into_iter().chain(switch);
        let diff_controls =
            (viewing.tab == Tab::Diff && fit.diff_controls && !lines_less).then(|| {
                let fits = self.split_fits(self.ch);
                let split = control(
                    "changes-file-split",
                    Icon::SideBySide,
                    self.split_on,
                    fits,
                    match (fits, self.split_on) {
                        (true, true) => "Show the diff stacked",
                        (true, false) => "Show the diff side by side",
                        (false, _) => "Side by side needs more room: maximise the panel",
                    },
                )
                .when(fits, |d| {
                    d.on_click(cx.listener(|this, _, _, cx| {
                        this.set_split(!this.split_on, cx);
                    }))
                });
                let wrap_on = self.wrap_on;
                let wrap = control(
                    "changes-file-wrap",
                    Icon::Wrap,
                    wrap_on,
                    !self.split_on,
                    match (self.split_on, wrap_on) {
                        (true, _) => "Side by side always wraps long lines",
                        (false, true) => "Scroll long lines",
                        (false, false) => "Wrap long lines",
                    },
                )
                .when(!self.split_on, |d| {
                    d.on_click(cx.listener(move |this, _, _, cx| {
                        this.set_wrap(!wrap_on, cx);
                    }))
                });
                [split, wrap]
            });
        let find = button("changes-file-find", Icon::Search, self.find.is_some(), true)
            .tooltip_beside(|_, cx| crate::tooltip::command("Find in the file", Cmd::Find, cx))
            .on_click(cx.listener(|this, _, window, cx| this.open_find(None, window, cx)));
        let edit = div()
            .id("changes-view-edit")
            .flex_none()
            .h(style::height::H24)
            .px(style::space::S8)
            .flex()
            .items_center()
            .gap(style::space::S4)
            .rounded(style::radius::R6)
            .ty(style::ty::LABEL)
            .text_color(style::text2())
            .cursor_pointer()
            .tinted_to(style::text())
            .tooltip_beside(|_, cx| {
                crate::tooltip::command("Open in the editor at this line", Cmd::OpenInEditor, cx)
            })
            .on_click(cx.listener(|_, _, _, cx| cx.emit(ChangesEvent::Edit)))
            .child(icon(Icon::Pencil, style::icon::I12).text_color(style::muted()))
            .when(fit.labels, |d| d.child("Edit"));
        let owner = (cx.entity_id(), "changes-file-menu");
        let menu = self.file_menu.then(|| {
            let this = cx.entity().downgrade();
            let dismiss = this.clone();
            anchored_menu(
                menu_panel(
                    &self.menu_items(cx),
                    move |pick: MenuPick, window, cx| {
                        this.update(cx, |this, cx| this.picked(pick, window, cx))
                            .ok();
                    },
                    move |_, cx| {
                        dismiss
                            .update(cx, |this, cx| {
                                this.file_menu = false;
                                cx.notify();
                            })
                            .ok();
                    },
                )
                .owner(owner),
            )
            .id("changes-file-menu")
            .anchor(gpui::Anchor::TopLeft)
            .offset_y(style::r(4.))
        });
        let more = div()
            .relative()
            .flex_none()
            .child(
                button("changes-file-more", Icon::More, self.file_menu, true)
                    .tooltip_beside(|_, cx| crate::tooltip::text("More", cx))
                    .on_menu_click(owner, {
                        let this = cx.entity().downgrade();
                        move |_, _, cx| {
                            this.update(cx, |this, cx| {
                                this.file_menu = true;
                                cx.notify();
                            })
                            .ok();
                        }
                    }),
            )
            .children(menu);
        let max = self.maximised;
        let maximise = button(
            "changes-maximise",
            if max { Icon::Restore } else { Icon::Maximise },
            false,
            true,
        )
        .tooltip_beside(move |_, cx| {
            let label = if max {
                "Back beside the chat"
            } else {
                "Maximise over the chat"
            };
            crate::tooltip::any_command(label, &[Cmd::MaximiseChanges, Cmd::ToggleZoom], cx)
        })
        .on_click(cx.listener(move |_, _, _, cx| cx.emit(ChangesEvent::Maximise(!max))));
        let close = button("changes-close", Icon::X, false, true)
            .tooltip_beside(|_, cx| crate::tooltip::command("Close", Cmd::ToggleChanges, cx))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(ChangesEvent::Close)));
        div()
            .id("changes-file-bar")
            .flex_none()
            .h(style::r(44.))
            .flex()
            .items_center()
            .gap(style::space::S2)
            .px(style::space::S6)
            .border_b_1()
            .border_color(style::border())
            // What `bar_fit` misjudges is cut here, before the buttons at
            // the end are pushed out of the panel.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap(style::space::S2)
                    .child(step("changes-back", false, self))
                    .child(step("changes-forward", true, self))
                    .child(name)
                    .children(state)
                    .children(self.machine_tag(cx).map(|tag| tag.ml(style::space::S10))),
            )
            .children(diff_controls.into_iter().flatten())
            .when(fit.tools && !lines_less, |d| d.child(find).child(edit))
            .child(more)
            .child(
                div()
                    .flex_none()
                    .w(px(1.))
                    .h(style::r(16.))
                    .mx(style::space::S4)
                    .bg(style::border()),
            )
            .child(maximise)
            .child(close)
            .into_any_element()
    }

    /// The file shown whole: its lines, or why it has none to show.
    pub(super) fn file_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(picture) = self.picture_view(cx) {
            return picture;
        }
        let Some(viewing) = &self.viewing else {
            return div().into_any_element();
        };
        let path = viewing.path.clone();
        let cut = viewing.cut.map(|size| {
            div()
                .flex_none()
                .px(style::space::S12)
                .py(style::space::S4)
                .bg(style::panel2())
                .border_b_1()
                .border_color(style::border())
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .child(format!(
                    "The file is {}: only its first {} are read and shown.{}",
                    crate::fmt::bytes(size),
                    crate::fmt::bytes(VIEW_BYTES),
                    match (viewing.line, &viewing.patch) {
                        (Some(line), Some(Patch::Ready { prepared, .. }))
                            if line as usize > prepared.rows.len() =>
                            format!(" Line {line} is past that."),
                        _ => String::new(),
                    },
                ))
        });
        let body = match &viewing.patch {
            None => loading("file-loading", "Reading the file…"),
            // It may open in another app: one picked, never launched.
            Some(Patch::Note(note)) => {
                picture::note(note, &viewing.absolute, self.server(cx).is_none())
            }
            Some(Patch::Ready { widest, .. }) => {
                let max_x = match self.wrap_on {
                    true => px(0.),
                    false => (self.ch * *widest as f32 - px(120.)).max(px(0.)),
                };
                self.scroll_x = self.scroll_x.min(max_x);
                let path = path.clone();
                let viewport = viewing.list.clone();
                div()
                    .id("changes-view")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .bg(style::well())
                    .on_scroll(cx.listener(move |this, event: &ScrollEvent, window, cx| {
                        let viewport = viewport.viewport_bounds().size;
                        let delta = event.delta.pixel_delta(window.line_height(), viewport);
                        if delta.x.abs() > delta.y.abs() {
                            this.scroll_x = (this.scroll_x - delta.x).clamp(px(0.), max_x);
                            cx.notify();
                        }
                    }))
                    .child(
                        selectable::area(&viewing.selection, cx).size_full().child(
                            list(
                                viewing.list.clone(),
                                cx.processor(move |this, ix: usize, _, cx| {
                                    this.code_row(None, &path, ix, None, cx)
                                }),
                            )
                            .size_full()
                            .pt(style::space::S4)
                            .pb(style::space::S8),
                        ),
                    )
                    .child(chasm_ui::scroll_edges::scroll_edges(
                        "changes-file-edges",
                        &viewing.list,
                    ))
                    .into_any_element()
            }
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .children(cut)
            .child(body)
            .into_any_element()
    }
}

/// Reads a file, off the main thread: its lines, or its picture.
enum Reader {
    Text(Arc<dyn Fn() -> Result<Text, &'static str> + Send + Sync>),
    Picture(picture::Kind, picture::Reader),
}

/// Whether the file shows no lines to find or edit: a picture shown
/// whole, or a picture's diff unless it is text, as an SVG's is.
fn lines_less(viewing: &Viewing) -> bool {
    let binary = matches!(&viewing.git, Git::Changed(f) if f.lines.is_none());
    viewing.picture.is_some() && (viewing.tab == Tab::File || binary)
}
