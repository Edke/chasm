//! A chat image at full size. A click on a sent image's thumbnail or on an
//! image in a reply opens it over the whole window. A click on the
//! image, the keys, a pinch or the wheel magnify it around the pointer, up
//! to several screen pixels per image pixel, and a drag or a scroll moves
//! it. Esc, the close button or a click beside the image shuts it and
//! gives focus back to where it was, the transcript where it was left.
//!
//! ← and → go to the transcript's previous and next image, stopping at
//! its first and last, at the same zoom and the same offset from the
//! middle, so that same-sized shots compare region for region.

use std::{path::PathBuf, sync::Arc};

use chasm_core::revision::{self, Unread};
use chasm_model::{Attachment, ItemBody};
use chasm_ui::{fade::Hover, tip::Beside as _};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, FocusHandle, KeyBinding,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, PinchEvent, Pixels,
    Point, RenderImage, ScrollDelta, ScrollEvent, SharedString, Subscription, Task, Window,
    actions, anchored, deferred, div, img, point, prelude::*, px, size,
};

use super::ChatView;
use super::attachments::images::local::Decoded;
use super::model::RowKey;
use crate::file_actions::ImageSource;
use crate::hosts::HostId;
use crate::icons::{Icon, icon};
use crate::server_files::{For, ServerFiles, Want};
use crate::style;
use crate::style::Typed as _;

actions!(
    chat,
    [
        /// Closes the image viewer.
        CloseImage,
        /// Magnifies the viewed image to its next step.
        ZoomImageIn,
        /// Shrinks the viewed image to its previous step.
        ZoomImageOut,
        /// Fits the viewed image to the window.
        FitImage,
        /// Shows the viewed image at one screen pixel per image pixel.
        ActualImageSize,
        /// Moves the view of a magnified image left.
        PanImageLeft,
        /// Moves the view of a magnified image right.
        PanImageRight,
        /// Moves the view of a magnified image up.
        PanImageUp,
        /// Moves the view of a magnified image down.
        PanImageDown,
        /// Shows the transcript's image before the viewed one.
        PreviousImage,
        /// Shows the transcript's image after the viewed one.
        NextImage,
        /// Puts the viewed image on the clipboard.
        CopyImage,
    ]
);

/// The viewer's key context.
const CONTEXT: &str = "ChatImage";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", CloseImage, Some(CONTEXT)),
        KeyBinding::new("=", ZoomImageIn, Some(CONTEXT)),
        KeyBinding::new("+", ZoomImageIn, Some(CONTEXT)),
        KeyBinding::new(chasm_editor::secondary!("="), ZoomImageIn, Some(CONTEXT)),
        KeyBinding::new(chasm_editor::secondary!("+"), ZoomImageIn, Some(CONTEXT)),
        KeyBinding::new("-", ZoomImageOut, Some(CONTEXT)),
        KeyBinding::new(chasm_editor::secondary!("-"), ZoomImageOut, Some(CONTEXT)),
        KeyBinding::new("0", FitImage, Some(CONTEXT)),
        KeyBinding::new(chasm_editor::secondary!("0"), FitImage, Some(CONTEXT)),
        KeyBinding::new("1", ActualImageSize, Some(CONTEXT)),
        KeyBinding::new(
            chasm_editor::secondary!("1"),
            ActualImageSize,
            Some(CONTEXT),
        ),
        KeyBinding::new("left", PreviousImage, Some(CONTEXT)),
        KeyBinding::new("right", NextImage, Some(CONTEXT)),
        KeyBinding::new(chasm_editor::secondary!("c"), CopyImage, Some(CONTEXT)),
        KeyBinding::new("up", PanImageUp, Some(CONTEXT)),
        KeyBinding::new("down", PanImageDown, Some(CONTEXT)),
        KeyBinding::new("shift-left", PanImageLeft, Some(CONTEXT)),
        KeyBinding::new("shift-right", PanImageRight, Some(CONTEXT)),
        KeyBinding::new("shift-up", PanImageUp, Some(CONTEXT)),
        KeyBinding::new("shift-down", PanImageDown, Some(CONTEXT)),
    ]);
}

pub(crate) use crate::image_stage::{PanZoomGesture, ReleaseOutcome, Stage, Zoom};

/// How far an arrow key moves a magnified image.
const PAN_STEP: Pixels = px(96.);

/// The image the viewer shows.
pub enum Picture {
    /// One the user sent, from the attachment store, and its pixels per
    /// point at its actual size.
    Sent(Attachment, f32),
    /// One a reply's Markdown names, from the file at `path`.
    Local {
        path: PathBuf,
        /// The transcript's bitmap of it.
        preview: Arc<RenderImage>,
        /// The file's own size in pixels.
        natural: (u32, u32),
        /// Whether any of its pixels lets what is behind it show.
        translucent: bool,
        /// Its pixels per point at its actual size.
        density: f32,
    },
    /// One as a revision of a repository has it, which may be in no file.
    Revision {
        revision: Revision,
        image: Arc<RenderImage>,
        natural: (u32, u32),
        translucent: bool,
        density: f32,
        /// The image's file as git keeps it, to copy.
        bytes: Arc<[u8]>,
    },
}

impl Picture {
    fn shot(&self) -> Shot {
        match self {
            Picture::Sent(image, _) => Shot::Sent(image.clone()),
            Picture::Local { path, .. } => Shot::File(vec![path.clone()]),
            Picture::Revision { revision, .. } => Shot::Revision(revision.clone()),
        }
    }
}

/// An image the viewer can show.
#[derive(Clone, Debug, PartialEq)]
pub enum Shot {
    /// One the user sent.
    Sent(Attachment),
    /// A file a reply or a prompt shows or links to: the paths to try in
    /// turn.
    File(Vec<PathBuf>),
    /// A file on a server that has no copy here yet.
    There(HostId, PathBuf),
    /// One a revision of a repository has.
    Revision(Revision),
}

/// The file at `path` in `rev` of the repository at `root` on `host`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    pub host: HostId,
    pub root: PathBuf,
    pub rev: String,
    /// Relative to `root`, `/`-separated.
    pub path: String,
}

impl Revision {
    /// The bytes of a file of this machine's, if it is there and no larger
    /// than an image file read.
    pub fn read(&self) -> Result<Vec<u8>, &'static str> {
        let max = super::attachments::images::local::MAX_FILE;
        revision::read(&self.root, &self.rev, &self.path, max).map_err(|e| match e {
            Unread::Gone => "It can't be read from git.",
            Unread::TooLarge => "The image is too large to show.",
        })
    }

    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// An image read for the viewer, off the main thread.
enum Read {
    File(PathBuf, Decoded),
    Revision(Revision, Decoded, Vec<u8>),
}

/// Reads the image `shot` names, at its own size: a file the first of
/// its paths that is one.
fn read_shot(shot: Shot, cx: &mut App) -> Task<Option<Read>> {
    use super::attachments::images::local::{original, read_bytes};
    match shot {
        Shot::Sent(_) => Task::ready(None),
        Shot::There(host, path) => {
            let path = path.to_string_lossy();
            let copy = ServerFiles::global(cx).update(cx, |files, cx| {
                files.fetch(&host, &path, Want::Whole, For::Opening, cx)
            });
            cx.spawn(async move |cx| {
                let copy = copy.await.ok()?.path;
                let read = cx.update(|cx| original(copy.clone(), cx));
                Some(Read::File(copy, read.await?))
            })
        }
        Shot::Revision(revision) if !revision.host.is_local() => {
            let Revision {
                host,
                root,
                rev,
                path,
            } = &revision;
            let copy = ServerFiles::global(cx).update(cx, |files, cx| {
                files.revision(host, root, rev, path, For::Opening, cx)
            });
            let svg = cx.svg_renderer();
            cx.spawn(async move |cx| {
                let copy = copy.await.ok()?.path;
                cx.background_spawn(async move {
                    let bytes = std::fs::read(copy).ok()?;
                    let decoded = read_bytes(bytes.clone(), None, &svg)?;
                    Some(Read::Revision(revision, decoded, bytes))
                })
                .await
            })
        }
        Shot::File(paths) => {
            let read = super::attachments::images::local::first_original(paths, cx);
            cx.background_spawn(async move { read.await.map(|(path, d)| Read::File(path, d)) })
        }
        Shot::Revision(revision) => {
            let svg = cx.svg_renderer();
            cx.background_spawn(async move {
                let bytes = revision.read().ok()?;
                let decoded = read_bytes(bytes.clone(), None, &svg)?;
                Some(Read::Revision(revision, decoded, bytes))
            })
        }
    }
}

/// The viewer's picture of what was read, and the read of its own pixels
/// where it has fewer.
fn picture_of(read: Read, cx: &App) -> (Picture, Option<Task<Option<Arc<RenderImage>>>>) {
    match read {
        Read::File(path, decoded) => local_picture(path, decoded, cx),
        Read::Revision(revision, decoded, bytes) => (
            Picture::Revision {
                revision,
                image: decoded.image,
                natural: decoded.natural,
                translucent: decoded.translucent,
                density: decoded.density,
                bytes: bytes.into(),
            },
            None,
        ),
    }
}

impl Shot {
    /// Whether the two are the same image.
    pub fn same(&self, other: &Shot) -> bool {
        match (self, other) {
            (Shot::Sent(a), Shot::Sent(b)) => a.blob() == b.blob(),
            (Shot::File(a), Shot::File(b)) => a.iter().any(|path| b.contains(path)),
            (Shot::Revision(a), Shot::Revision(b)) => a == b,
            (Shot::There(a, p), Shot::There(b, q)) => a == b && p == q,
            _ => false,
        }
    }
}

/// The paragraphs, headings and table cells of `blocks`, in order.
fn spans<'a>(blocks: &'a [markup::Block], out: &mut Vec<&'a markup::Span>) {
    use markup::Block;
    for block in blocks {
        match block {
            Block::Paragraph(spans) | Block::Heading { spans, .. } => out.extend(spans),
            Block::List(list) => {
                (list.items.iter()).for_each(|item| self::spans(&item.blocks, out))
            }
            Block::Quote { blocks, .. } | Block::Alert { blocks, .. } => self::spans(blocks, out),
            Block::Table(table) => out.extend(
                (table.header.iter())
                    .chain(table.rows.iter().flatten())
                    .flatten(),
            ),
            Block::Aligned { block, .. } => self::spans(std::slice::from_ref(block), out),
            Block::Details {
                summary, blocks, ..
            } => {
                out.extend(summary);
                self::spans(blocks, out);
            }
            Block::Grid(grid) => {
                (grid.rows.iter().flatten()).for_each(|cell| self::spans(&cell.blocks, out))
            }
            Block::Code { .. } | Block::Suggestion(_) | Block::Rule | Block::Html(_) => {}
        }
    }
}

/// The image shown, and how.
pub struct Viewer {
    picture: Picture,
    /// Full-resolution bitmap loaded on demand for the viewer and dropped from
    /// the GPU atlas on close.
    full: Option<Arc<RenderImage>>,
    /// Counts `full` while the viewer keeps it.
    _held: Option<super::attachments::images::Held>,
    _load: Option<Task<()>>,
    zoom: Zoom,
    /// The image shown, or the one an arrow went to while it is read.
    aim: Shot,
    /// Where the image shown is among the transcript's images, from 0,
    /// and how many there are. It follows `picture`, not `aim`, so the
    /// toolbar's place, name and size change together.
    place: Option<(usize, usize)>,
    /// Whether any of the transcript's images is a file, which the
    /// toolbar keeps a slot for, so its controls stay put between images.
    files: bool,
    /// Reads the image an arrow went to; the one before stays until it
    /// arrives.
    _step: Option<Task<()>>,
    preparing: Option<Task<()>>,
    pub(super) markup_error: Option<String>,
    /// Says "Copied" on the copy button until it ends.
    copied: Option<Task<()>>,
    /// Where its menu is open, in window coordinates.
    menu: Option<Point<Pixels>>,
    press: Option<PanZoomGesture>,
    focus: FocusHandle,
    /// What had focus when it opened.
    restore: Option<FocusHandle>,
    /// Closes the viewer when focus goes to something else in the window.
    _blur: Subscription,
    /// Closes it when the window comes back with focus taken from it.
    _back: Subscription,
}

impl Viewer {
    /// The image's own size in pixels.
    fn natural(&self) -> (u32, u32) {
        match &self.picture {
            Picture::Sent(Attachment::Image { width, height, .. }, _) => (*width, *height),
            Picture::Sent(..) => (1, 1),
            Picture::Local { natural, .. } | Picture::Revision { natural, .. } => *natural,
        }
    }

    /// The image's pixels per point at its actual size.
    fn density(&self) -> f32 {
        match &self.picture {
            Picture::Sent(_, density)
            | Picture::Local { density, .. }
            | Picture::Revision { density, .. } => *density,
        }
    }

    fn stage(&self, window: &Window) -> Stage {
        let (w, h) = self.natural();
        let rem = window.rem_size();
        let content = crate::titlebar::content_bounds(window);
        let (x, y) = (MARGIN_X.to_pixels(rem), MARGIN_Y.to_pixels(rem));
        Stage {
            image: size(w.max(1) as f32, h.max(1) as f32),
            area: Bounds::new(
                content.origin + point(x, y),
                size(
                    (content.size.width - x * 2.).max(px(1.)),
                    (content.size.height - y * 2.).max(px(1.)),
                ),
            ),
            scale: window.scale_factor(),
            density: self.density(),
        }
    }

    /// The bitmap to draw `across` screen pixels wide: the transcript's
    /// smaller one while it has pixels enough, since it was scaled down
    /// with a better filter than the GPU's, and otherwise the original
    /// once read.
    fn bitmap(&self, across: f32, cx: &App) -> Option<Arc<RenderImage>> {
        let preview = match &self.picture {
            Picture::Sent(image, _) => image
                .blob()
                .and_then(|b| super::attachments::images::cached(b, cx)),
            Picture::Local { preview, .. } => Some(preview.clone()),
            Picture::Revision { image, .. } => Some(image.clone()),
        };
        let width = |image: &Arc<RenderImage>| image.size(0).width.0 as f32;
        match (preview, self.full.clone()) {
            (Some(preview), Some(full)) => {
                let enough = width(&preview) >= across && width(&preview) < width(&full);
                Some(if enough { preview } else { full })
            }
            (preview, full) => full.or(preview),
        }
    }

    /// The bitmaps only the viewer still draws, to drop from the GPU atlas.
    fn into_owned_bitmaps(self) -> impl Iterator<Item = Arc<RenderImage>> {
        owned_bitmaps(self.picture, self.full)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Viewer {
    /// The image shown, its size, and its place among the host's.
    pub fn showing(&self) -> (Shot, (u32, u32), Option<(usize, usize)>) {
        (self.picture.shot(), self.natural(), self.place)
    }
}

/// The bitmaps of `picture`, `full` the original read for it, that only
/// the viewer draws.
fn owned_bitmaps(
    picture: Picture,
    full: Option<Arc<RenderImage>>,
) -> impl Iterator<Item = Arc<RenderImage>> {
    let preview = match picture {
        // The transcript drops its bitmap when the row goes; one that
        // outlived the row was uploaded again for the viewer alone.
        Picture::Local { preview, .. } if Arc::strong_count(&preview) == 1 => Some(preview),
        // Read for the viewer alone.
        Picture::Revision { image, .. } => Some(image),
        _ => None,
    };
    full.into_iter().chain(preview)
}

/// The viewer's picture of the image file at `path`, which the transcript
/// draws as `shown`, and the read of its own pixels where `shown` has fewer.
fn local_picture(
    path: PathBuf,
    shown: Decoded,
    cx: &App,
) -> (Picture, Option<Task<Option<Arc<RenderImage>>>>) {
    let Decoded {
        image: preview,
        natural,
        translucent,
        density,
    } = shown;
    let drawn = preview.size(0);
    // A file no larger than its preview is already at its own pixels.
    let read = (natural.0 > drawn.width.0 as u32 || natural.1 > drawn.height.0 as u32).then(|| {
        let read = super::attachments::images::local::original(path.clone(), cx);
        cx.background_spawn(async move { read.await.map(|full| full.image) })
    });
    let picture = Picture::Local {
        path,
        preview,
        natural,
        translucent,
        density,
    };
    (picture, read)
}

/// Hands the viewer the original that `read` gets. The viewer owns the
/// task: replacing its image or closing it cancels the delivery even if
/// the background decoder has already started.
fn deliver<H: ImageHost>(read: Task<Option<Arc<RenderImage>>>, cx: &mut Context<H>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let full = read.await;
        let _ = this.update(cx, |this, cx| {
            if let Some(viewer) = this.image_viewer_mut() {
                viewer._held = full.as_deref().map(super::attachments::images::Held::new);
                viewer.full = full;
                cx.notify();
            }
        });
    })
}

/// The room a fitted image leaves at the window's sides, and above and
/// below it for the controls.
pub(super) const MARGIN_X: gpui::Rems = style::r(24.);
pub(super) const MARGIN_Y: gpui::Rems = style::r(56.);

/// The file that the image file at `path` stands for: on a server, if it is
/// a copy of one there.
fn named_file(path: &std::path::Path, cx: &App) -> PathBuf {
    ServerFiles::origin(path, cx).map_or_else(|| path.to_owned(), |(_, there)| there)
}

/// Whether a view of `host` may show the image file at `path`: one of this
/// machine, or a copy of one of the server's.
fn shown_from(host: &crate::hosts::HostId, path: &std::path::Path, cx: &App) -> bool {
    host.is_local() || ServerFiles::origin(path, cx).is_some_and(|(from, _)| from == *host)
}

/// An image source collected from a transcript or subagent pane before
/// resolving its markdown references.
enum GallerySource {
    Sent(Attachment),
    Prompt(String),
    Reply(chasm_model::ItemId, String),
    Report(String),
    File(PathBuf),
}

impl ChatView {
    /// Asks the host for the menu, at `at`, of an image from `source` whose
    /// pixels are in the file at `image`.
    pub(super) fn ask_image_menu(
        &mut self,
        image: PathBuf,
        source: ImageSource,
        at: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        cx.emit(crate::file_actions::ImageMenuRequested { image, source, at });
    }

    /// Asks the host for the menu, at `at`, of the image file at `image`
    /// that the chat names.
    pub(super) fn ask_named_image_menu(
        &mut self,
        image: PathBuf,
        at: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if let Some(file) = self.image_menu_file(&image, cx) {
            self.ask_image_menu(image, ImageSource::Named(Box::new(file)), at, cx);
        }
    }

    /// Asks the host for the menu, at `at`, of `a`, which the user sent. A
    /// video or other file copied to a server is the one it was copied
    /// from while this machine has that as it was.
    pub(super) fn ask_sent_menu(
        &mut self,
        a: &chasm_model::Attachment,
        at: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if let Some(image) = super::attachments::images::stored(a, cx) {
            let source = ImageSource::sent(&image);
            return self.ask_image_menu(image, source, at, cx);
        }
        let origin = (a.origin()).filter(|_| super::attachments::origin_is_here(a));
        let (host, path) = match (origin, a.path()) {
            (Some(origin), _) => (crate::hosts::HostId::Local, origin),
            (None, Some(path)) => (self.host_id(cx), path),
            (None, None) => return,
        };
        let root = self.worktree().map(|w| w.path);
        let root = root.filter(|_| host == self.host_id(cx));
        let file = crate::file_actions::FileTarget::linked_on(
            host,
            root.as_deref(),
            std::path::Path::new(path),
            None,
        );
        cx.emit(crate::file_actions::FileMenuRequested { file, at });
    }

    /// Opens image attachment `image`, browsing `agent`'s images or the
    /// lead's transcript when `None`.
    pub(super) fn open_image_in(
        &mut self,
        agent: Option<chasm_model::TaskId>,
        image: Attachment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.viewer_agent = agent;
        self.open_image(image, window, cx);
    }

    /// Opens the image file at `path`, browsing `agent`'s images or the
    /// lead's transcript when `None`.
    pub(super) fn open_local_image_in(
        &mut self,
        agent: Option<chasm_model::TaskId>,
        path: PathBuf,
        shown: Decoded,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.viewer_agent = agent;
        self.open_local_image(path, shown, window, cx);
    }

    /// Opens `shot` once read, browsing `agent`'s images or the lead's
    /// transcript when `None`.
    pub(super) fn open_shot_in(
        &mut self,
        agent: Option<chasm_model::TaskId>,
        shot: Shot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let read = match shot {
            Shot::Sent(image) => return self.open_image_in(agent, image, window, cx),
            shot => read_shot(shot, cx),
        };
        cx.spawn_in(window, async move |this, cx| {
            let Some(read) = read.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.viewer_agent = agent;
                let (picture, read) = picture_of(read, cx);
                this.show_picture(picture, read, window, cx);
            });
        })
        .detach();
    }

    /// Collects image sources from `rows` in order.
    fn row_image_sources(
        &self,
        rows: &[super::model::Row],
        cx: &App,
        sources: &mut Vec<GallerySource>,
    ) {
        // Only Markdown with an image or a link can name an image file.
        let named = |text: &str| text.contains("](");
        let hub = self.hub.read(cx);
        for row in rows {
            for id in row.images.iter().chain(&row.inline_images) {
                let files = (0..chasm_model::MAX_TOOL_IMAGES)
                    .filter_map(|index| self.tool_images.file(id, index));
                sources.extend(files.map(|path| GallerySource::File(path.to_owned())));
            }
            let RowKey::Item(scope, id) = &row.key else {
                continue;
            };
            let Some(item) = self.view(hub, scope).and_then(|view| view.get(id)) else {
                continue;
            };
            match &item.item.body {
                ItemBody::UserMessage {
                    text,
                    attachments,
                    source,
                    ..
                } => {
                    let host = hub.host();
                    let images = (attachments.iter())
                        .filter(|a| a.is_image() && super::attachments::is_here(host, a, cx));
                    sources.extend(images.cloned().map(GallerySource::Sent));
                    let text = super::rows::bubble_text(text, source.as_ref());
                    if named(text) {
                        sources.push(GallerySource::Prompt(text.to_owned()));
                    }
                }
                ItemBody::AssistantText { text, .. }
                    if named(text) || super::file_links::may_name_image(text) =>
                {
                    sources.push(GallerySource::Reply(id.clone(), text.clone()));
                }
                _ => {}
            }
        }
    }

    /// Resolves collected `sources` into deduplicated shots in order.
    fn resolve_image_sources(&mut self, sources: Vec<GallerySource>, cx: &App) -> Vec<Shot> {
        let host = self.host_id(cx);
        let mut shots: Vec<Shot> = Vec::new();
        let mut add = |shot: Shot| {
            if !shots.iter().any(|seen| seen.same(&shot)) {
                shots.push(shot);
            }
        };
        for source in sources {
            let reply = matches!(source, GallerySource::Reply(..) | GallerySource::Report(..));
            enum Held {
                Doc(std::rc::Rc<markup::Document>),
                Parsed(super::markdown::Parsed),
            }
            let held = match source {
                GallerySource::Sent(image) => {
                    add(Shot::Sent(image));
                    continue;
                }
                GallerySource::File(path) => {
                    add(Shot::File(vec![path]));
                    continue;
                }
                GallerySource::Prompt(text) | GallerySource::Report(text) => {
                    Held::Doc(self.prompt_docs.get(&text))
                }
                // As the transcript last drew it, or else as written.
                GallerySource::Reply(id, text) => match self.markdown.peek(&id) {
                    Some(parsed) => Held::Parsed(parsed),
                    None => Held::Doc(std::rc::Rc::new(markup::github::parse_reply(&text))),
                },
            };
            let mut found = Vec::new();
            match &held {
                Held::Doc(doc) => spans(&doc.blocks, &mut found),
                Held::Parsed(parsed) => {
                    for block in parsed
                        .settled
                        .iter()
                        .chain(parsed.tail.iter().flat_map(|t| t.iter()))
                    {
                        spans(std::slice::from_ref(block.as_ref()), &mut found);
                    }
                }
            }
            // A file that isn't there shows as its alt text.
            for span in found {
                for mut paths in self.span_images(span, reply) {
                    match host.is_local() {
                        true => paths.retain(|path| path.is_file()),
                        // Those of a server's that were read already.
                        false => {
                            paths = (paths.iter())
                                .find_map(|p| ServerFiles::at_hand(&host, &p.to_string_lossy(), cx))
                                .into_iter()
                                .collect();
                        }
                    }
                    if !paths.is_empty() {
                        add(Shot::File(paths));
                    }
                }
            }
        }
        shots
    }

    /// The images in the transcript, in order and each once: a prompt's
    /// attached images, then those its text shows or links to, and those
    /// a reply shows, links to or cites in inline code or a word. A tool
    /// call's are among them once its row was drawn.
    fn transcript_images(&mut self, cx: &App) -> Vec<Shot> {
        let mut sources = Vec::new();
        self.row_image_sources(&self.rows, cx, &mut sources);
        self.resolve_image_sources(sources, cx)
    }

    /// The images in the open subagent's pane, in the order they show: its
    /// brief, its transcript rows, and its report.
    fn subagent_images(&mut self, cx: &App) -> Vec<Shot> {
        let agent = self.open_agent(cx);
        let mut sources = Vec::new();
        if let Some(brief) = agent.as_ref().and_then(|a| self.pane_shown_brief(a))
            && brief.contains("](")
        {
            sources.push(GallerySource::Prompt(brief));
        }
        self.row_image_sources(self.agent_pane.rows(), cx, &mut sources);
        if let Some(agent) = agent.as_ref()
            && let Some(text) = self.pane_shown_report(agent, cx)
            && (text.contains("](") || super::file_links::may_name_image(&text))
        {
            match agent.report.clone().or_else(|| agent.launch.clone()) {
                Some(id) => sources.push(GallerySource::Reply(id, text)),
                None => sources.push(GallerySource::Report(text)),
            }
        }
        self.resolve_image_sources(sources, cx)
    }

    pub(super) fn can_mark_local(&self, cx: &App) -> bool {
        self.takes_drops()
            && self.answering.is_none()
            && !self.rewinding()
            && matches!(self.viewer.as_ref().map(|v| &v.picture),
                Some(Picture::Local { path, .. }) if super::attachments::is_image_path(path))
            && super::attachments::paths(cx).is_some()
            && self
                .actions
                .read(cx)
                .composing(self.session)
                .is_none_or(|d| d.attachments().len() < chasm_model::MAX_ATTACHMENTS)
    }

    fn mark_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_mark_local(cx) {
            return;
        }
        let Some(viewer) = &mut self.viewer else {
            return;
        };
        let Picture::Local { path, .. } = &viewer.picture else {
            return;
        };
        if viewer.preparing.is_some() {
            return;
        }
        // Freeze the displayed file even if an arrow's read is still pending.
        let pending = super::attachments::Pending::ImageFile(path.clone());
        viewer._step = None;
        viewer.aim = viewer.picture.shot();
        viewer.markup_error = None;
        let Some(paths) = super::attachments::paths(cx) else {
            return;
        };
        let read = cx.background_spawn(async move { super::attachments::import(&paths, pending) });
        viewer.preparing = Some(cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let allowed = this.can_mark_local(cx);
                let Some(viewer) = &mut this.viewer else {
                    return;
                };
                viewer.preparing = None;
                cx.notify();
                match result {
                    Ok(image) if allowed => this.show_markup(None, image, Vec::new(), window, cx),
                    Ok(_) => {}
                    Err(error) => {
                        viewer.markup_error = Some(format!("Couldn't mark up image: {error}"))
                    }
                }
            });
        }));
        cx.notify();
    }
}

impl ImageHost for ChatView {
    fn image_viewer(&self) -> &Option<Viewer> {
        &self.viewer
    }

    fn image_viewer_mut(&mut self) -> &mut Option<Viewer> {
        &mut self.viewer
    }

    fn gallery(&mut self, cx: &App) -> Vec<Shot> {
        match self.viewer_agent.as_ref() {
            Some(task) if self.subagent_open() == Some(task) => self.subagent_images(cx),
            Some(_) => Vec::new(),
            None => self.transcript_images(cx),
        }
    }

    /// Markup borrows focus until Cancel returns to this exact gallery
    /// position.
    fn viewer_held(&self) -> bool {
        self.marking.open.is_some()
    }

    fn can_mark_image(&self, cx: &App) -> bool {
        self.can_mark_local(cx)
    }

    fn mark_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mark_local(window, cx)
    }

    fn image_host_id(&self, cx: &App) -> crate::hosts::HostId {
        self.host_id(cx)
    }

    fn image_menu_file(
        &self,
        image: &std::path::Path,
        cx: &App,
    ) -> Option<crate::file_actions::FileTarget> {
        let root = self.worktree().map(|w| w.path);
        Some(crate::file_actions::FileTarget::linked_on(
            self.host_id(cx),
            root.as_deref(),
            &named_file(image, cx),
            None,
        ))
    }

    fn edit_image(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        cx.emit(super::EditFile {
            worktree: self.worktree(),
            path,
            line: None,
        });
    }
}

/// What shows the image viewer over the window: its slot for it, the
/// images its arrows go through, and what it adds to the viewer.
pub trait ImageHost: Sized + 'static {
    fn image_viewer(&self) -> &Option<Viewer>;
    fn image_viewer_mut(&mut self) -> &mut Option<Viewer>;

    /// The images the arrows go through, in order and each once.
    fn gallery(&mut self, cx: &App) -> Vec<Shot>;

    /// What tells `shot` apart from an image of the same name, after it
    /// in the caption.
    fn shot_tag(&self, _shot: &Shot, _cx: &App) -> Option<&'static str> {
        None
    }

    /// Something else of the host's holds the viewer's place, which
    /// keeps it while hidden.
    fn viewer_held(&self) -> bool {
        false
    }

    fn can_mark_image(&self, _cx: &App) -> bool {
        false
    }

    fn mark_image(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Owning host for the viewed image (defaults to local).
    fn image_host_id(&self, _cx: &App) -> crate::hosts::HostId {
        crate::hosts::HostId::Local
    }

    /// The file target the menu of the image file at `image` acts on.
    fn image_menu_file(
        &self,
        _image: &std::path::Path,
        _cx: &App,
    ) -> Option<crate::file_actions::FileTarget> {
        None
    }

    /// Opens the image file at `path` in the editor.
    fn edit_image(&mut self, _path: PathBuf, _cx: &mut Context<Self>) {}

    /// The file holding the viewed image's pixels, and whether it is one
    /// the chat names rather than one the user sent.
    fn viewed_file(&self, cx: &App) -> Option<(PathBuf, bool)> {
        match &self.image_viewer().as_ref()?.picture {
            Picture::Sent(image, _) => {
                Some((super::attachments::images::stored(image, cx)?, false))
            }
            Picture::Local { path, .. } => {
                shown_from(&self.image_host_id(cx), path, cx).then(|| (path.clone(), true))
            }
            Picture::Revision { .. } => None,
        }
    }

    /// The viewed image can go on the clipboard.
    fn can_copy_viewed(&self, cx: &App) -> bool {
        matches!(
            self.image_viewer().as_ref().map(|v| &v.picture),
            Some(Picture::Revision { .. })
        ) || self.viewed_file(cx).is_some()
    }

    /// Puts the viewed image on the clipboard, and says so on the copy
    /// button, or why it couldn't where Mark up says why it couldn't.
    fn copy_viewed(&mut self, cx: &mut Context<Self>) {
        let copy = match self.image_viewer().as_ref().map(|v| &v.picture) {
            Some(Picture::Revision { bytes, .. }) => {
                crate::image_clipboard::copy_bytes(bytes.to_vec(), cx)
            }
            _ => {
                let Some((path, _)) = self.viewed_file(cx) else {
                    return;
                };
                crate::image_clipboard::copy(path, cx)
            }
        };
        let task = cx.spawn(async move |this, cx| {
            let copied = copy.await;
            let _ = this.update(cx, |this, cx| {
                let Some(viewer) = this.image_viewer_mut() else {
                    return;
                };
                match copied {
                    Ok(()) => viewer.markup_error = None,
                    Err(error) => {
                        viewer.markup_error = Some(error);
                        viewer.copied = None;
                    }
                }
                cx.notify();
            });
            cx.background_executor()
                .timer(crate::file_actions::COPIED_SHOWN)
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(viewer) = this.image_viewer_mut() {
                    viewer.copied = None;
                    cx.notify();
                }
            });
        });
        if let Some(viewer) = self.image_viewer_mut() {
            viewer.copied = Some(task);
        }
        cx.notify();
    }

    /// Opens the viewed image's menu at the pointer.
    fn image_menu_at(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if let Some(viewer) = self.image_viewer_mut() {
            viewer.menu = Some(event.position);
            cx.notify();
        }
    }

    /// The viewed image's menu, while open. It is the viewer's own, over
    /// it, and keeps the keys within it, so the viewer stays open.
    fn render_image_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::file_menu::{FilePick, OpenIn, image_menu};
        let at = self.image_viewer().as_ref()?.menu?;
        let (image, named) = self.viewed_file(cx)?;
        let is_remote = !self.image_host_id(cx).is_local();
        let source = match named.then(|| self.image_menu_file(&image, cx)).flatten() {
            Some(file) => ImageSource::Named(Box::new(file)),
            None if named => ImageSource::Tool,
            None => ImageSource::sent(&image),
        };
        let items = image_menu(&image, &source, None);
        let (pick, dismiss) = (cx.entity().downgrade(), cx.entity().downgrade());
        let close = |this: &mut Self| {
            if let Some(viewer) = this.image_viewer_mut() {
                viewer.menu = None;
            }
        };
        let panel = chasm_ui::menu::menu_panel(
            &items,
            move |picked, _, cx| {
                let _ = pick.update(cx, |this, cx| {
                    close(this);
                    match picked {
                        FilePick::CopyImage(_) => this.copy_viewed(cx),
                        FilePick::Copy(text) => cx.write_clipboard(
                            gpui::ClipboardKind::Standard,
                            gpui::ClipboardItem::new_string(text),
                        ),
                        FilePick::OpenIn(OpenIn::FileManager) if !is_remote || !named => {
                            crate::desktop::reveal(&image, cx)
                        }
                        FilePick::OpenIn(OpenIn::Editor) if !is_remote => {
                            this.edit_image(image.clone(), cx)
                        }
                        _ => {}
                    }
                    cx.notify();
                });
            },
            move |_, cx| {
                let _ = dismiss.update(cx, |this, cx| {
                    close(this);
                    cx.notify();
                });
            },
        );
        Some(
            chasm_ui::menu::anchored_menu(panel)
                .id("image-menu")
                .position(at + point(px(1.), px(1.)))
                .priority(4)
                .into_any_element(),
        )
    }

    fn viewer_open(&self) -> bool {
        self.image_viewer().is_some()
    }

    /// Returns focus to the control below the viewer and frees its atlas entry.
    fn dismiss_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut viewer) = self.image_viewer_mut().take() {
            let restore = viewer.restore.take();
            for image in viewer.into_owned_bitmaps() {
                cx.drop_image(image, Some(window));
            }
            if let Some(restore) = restore {
                window.focus(&restore, cx);
            }
            cx.notify();
        }
    }

    /// Drops any full-resolution lightbox bitmap from every window's GPU sprite
    /// atlas when the chat view itself is released.
    fn release_viewer(&mut self, cx: &mut App) {
        if let Some(viewer) = self.image_viewer_mut().take() {
            let images: Vec<_> = viewer.into_owned_bitmaps().collect();
            // During a window update the current atlas becomes accessible again
            // when the update returns.
            cx.defer(move |cx| {
                for image in images {
                    cx.drop_image(image, None);
                }
            });
        }
    }

    /// Shows image attachment `image` over the window.
    fn open_image(&mut self, image: Attachment, window: &mut Window, cx: &mut Context<Self>) {
        let here = super::attachments::is_here(&self.image_host_id(cx), &image, cx);
        if !here || !image.is_image() {
            return;
        }
        let read = super::attachments::images::load(&image, None, cx);
        let density = super::attachments::images::density(&image, cx);
        self.show_picture(Picture::Sent(image, density), read, window, cx);
    }

    /// Shows the image file at `path`, which the transcript draws as
    /// `shown`, over the window, fitted.
    fn open_local_image(
        &mut self,
        path: PathBuf,
        shown: Decoded,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !shown_from(&self.image_host_id(cx), &path, cx) {
            return;
        }
        let (picture, read) = local_picture(path, shown, cx);
        self.show_picture(picture, read, window, cx);
    }

    /// Shows `shot` over the window, fitted, once it is read.
    fn open_shot(&mut self, shot: Shot, window: &mut Window, cx: &mut Context<Self>) {
        let read = match shot {
            Shot::Sent(image) => return self.open_image(image, window, cx),
            shot => read_shot(shot, cx),
        };
        cx.spawn_in(window, async move |this, cx| {
            let Some(read) = read.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let (picture, read) = picture_of(read, cx);
                this.show_picture(picture, read, window, cx);
            });
        })
        .detach();
    }

    fn show_picture(
        &mut self,
        picture: Picture,
        read: Option<Task<Option<Arc<RenderImage>>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_viewer(window, cx);
        let restore = window.focused(cx);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let load = read.map(|read| deliver(read, cx));
        // Whatever took focus is in front now, and keeps it.
        let blur = cx.on_focus_out(&focus, window, |this, _, window, cx| {
            // Another application coming to the front takes nothing here;
            // what moved focus meanwhile is settled on the way back.
            if !window.is_window_active() {
                return;
            }
            this.yield_viewer(window, cx);
            // Told before the frame is over, when a notification asks for
            // no other.
            cx.defer_in(window, |_, _, cx| cx.notify());
        });
        // Focus taken while the window was in the background would leave the
        // viewer on screen with the keys going to what is under it.
        let back = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && !this.viewer_focused(window) {
                this.yield_viewer(window, cx);
            }
        });
        let aim = picture.shot();
        let mut viewer = Viewer {
            picture,
            full: None,
            _held: None,
            _load: load,
            zoom: Zoom::default(),
            aim,
            place: None,
            files: false,
            _step: None,
            preparing: None,
            markup_error: None,
            copied: None,
            menu: None,
            press: None,
            focus,
            restore,
            _blur: blur,
            _back: back,
        };
        if matches!(viewer.picture, Picture::Sent(..)) {
            viewer.zoom = viewer.stage(window).attachment_zoom();
        }
        *self.image_viewer_mut() = Some(viewer);
        self.place_image(cx);
        cx.notify();
    }

    /// Finds where the shown image is among the transcript's.
    fn place_image(&mut self, cx: &App) {
        let images = self.gallery(cx);
        if let Some(viewer) = self.image_viewer_mut() {
            let shown = viewer.picture.shot();
            viewer.place = (images.iter())
                .position(|shot| shot.same(&shown))
                .map(|at| (at, images.len()));
            viewer.files = images
                .iter()
                .any(|shot| matches!(shot, Shot::File(_) | Shot::There(..)));
        }
    }

    /// Goes to the transcript's image after the viewed one, or before it,
    /// at the same zoom. Returns whether there was one to go to.
    fn go_to_image(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let images = self.gallery(cx);
        let Some(viewer) = self.image_viewer_mut() else {
            return false;
        };
        let Some(at) = images.iter().position(|shot| shot.same(&viewer.aim)) else {
            return false;
        };
        let to = match forward {
            true => at + 1,
            false => at.wrapping_sub(1),
        };
        let Some(shot) = images.get(to).cloned() else {
            self.place_image(cx);
            cx.notify();
            return false;
        };
        // The place moves when the image does, with its name and size.
        viewer.aim = shot.clone();
        viewer._step = None;
        viewer.preparing = None;
        viewer.markup_error = None;
        cx.notify();
        match shot {
            Shot::Sent(image) => {
                let read = super::attachments::images::load(&image, None, cx);
                let density = super::attachments::images::density(&image, cx);
                self.swap_picture(Picture::Sent(image, density), read, window, cx);
            }
            shot => {
                let read = read_shot(shot, cx);
                let step = cx.spawn_in(window, async move |this, cx| {
                    let read = read.await;
                    let _ = this.update_in(cx, |this, window, cx| match read {
                        Some(read) => {
                            let (picture, read) = picture_of(read, cx);
                            this.swap_picture(picture, read, window, cx);
                            // A server's file goes by its copy from now on.
                            if let Some(viewer) = this.image_viewer_mut() {
                                viewer.aim = viewer.picture.shot();
                            }
                        }
                        // Past one that can't be read, or back to the one
                        // shown at the end.
                        None => {
                            if !this.go_to_image(forward, window, cx)
                                && let Some(viewer) = this.image_viewer_mut()
                            {
                                viewer.aim = viewer.picture.shot();
                                this.place_image(cx);
                            }
                        }
                    });
                });
                viewer._step = Some(step);
            }
        }
        true
    }

    /// Shows `picture` in the open viewer in place of its image, keeping
    /// the zoom and the keys.
    fn swap_picture(
        &mut self,
        picture: Picture,
        read: Option<Task<Option<Arc<RenderImage>>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let load = read.map(|read| deliver(read, cx));
        let Some(viewer) = self.image_viewer_mut() else {
            return;
        };
        let old = std::mem::replace(&mut viewer.picture, picture);
        let full = viewer.full.take();
        viewer._held = None;
        viewer._load = load;
        viewer.press = None;
        for image in owned_bitmaps(old, full) {
            cx.drop_image(image, Some(window));
        }
        self.place_image(cx);
        cx.notify();
    }

    /// Closes the viewer, leaving focus where something else put it.
    fn yield_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Markup borrows focus until Cancel returns to this exact gallery position.
        if self.viewer_held() {
            return;
        }
        if let Some(viewer) = self.image_viewer_mut() {
            viewer.restore = None;
        }
        self.dismiss_viewer(window, cx);
    }

    /// The image viewer is open and has the keys.
    fn viewer_focused(&self, window: &Window) -> bool {
        (self.image_viewer().as_ref()).is_some_and(|viewer| viewer.focus.is_focused(window))
    }

    fn close_image(&mut self, _: &CloseImage, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_viewer(window, cx);
    }

    /// Changes the open image's zoom as `change` says, within its limits.
    fn zoom_image(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&Stage, &mut Zoom),
    ) {
        if let Some(viewer) = self.image_viewer_mut() {
            let stage = viewer.stage(window);
            // The window may have been resized since the last change.
            stage.settle(&mut viewer.zoom);
            change(&stage, &mut viewer.zoom);
            stage.settle(&mut viewer.zoom);
            cx.notify();
        }
    }

    /// Steps the zoom around the middle of the window.
    fn step_image(&mut self, closer: bool, window: &Window, cx: &mut Context<Self>) {
        self.zoom_image(window, cx, |stage, zoom| {
            let level = stage.step(zoom, closer);
            stage.zoom_to(zoom, level, stage.area.center());
        });
    }

    fn fit_image(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.zoom_image(window, cx, |_, zoom| *zoom = Zoom::default());
    }

    fn actual_image(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.zoom_image(window, cx, |stage, zoom| {
            stage.zoom_to(zoom, 1., stage.area.center());
        });
    }

    fn pan_image(&mut self, by: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        self.zoom_image(window, cx, |_, zoom| zoom.pan += by);
    }

    fn press_image(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(viewer) = self.image_viewer_mut() else {
            return;
        };
        // Focus back from wherever it went, for the keys.
        window.focus(&viewer.focus, cx);
        let stage = viewer.stage(window);
        viewer.press = Some(PanZoomGesture::press(
            event.position,
            &stage,
            &mut viewer.zoom,
        ));
        cx.notify();
    }

    fn drag_image(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(viewer) = self.image_viewer_mut() else {
            return;
        };
        let stage = viewer.stage(window);
        let Some(press) = &mut viewer.press else {
            return;
        };
        match press.drag(event, &stage, &mut viewer.zoom, false) {
            None => {
                viewer.press = None;
                cx.notify();
            }
            Some(true) => cx.notify(),
            Some(false) => {}
        }
    }

    /// A click on the image goes between the fit and its detail, and one
    /// beside it closes the viewer. The end of a drag does neither.
    fn release_image(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(viewer) = self.image_viewer_mut() else {
            return;
        };
        let Some(press) = viewer.press.take() else {
            return;
        };
        let stage = viewer.stage(window);
        let outcome = press.release(event.position, &stage, &mut viewer.zoom, true);
        cx.notify();
        if outcome == ReleaseOutcome::Outside {
            self.dismiss_viewer(window, cx);
        }
    }

    /// A wheel's notches and a held ⌘ or ⌃ magnify around the pointer; a
    /// trackpad's scroll moves the image, as it would a page.
    fn scroll_image(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let at = event.position;
        let held = event.modifiers.platform || event.modifiers.control;
        match event.delta {
            ScrollDelta::Lines(by) | ScrollDelta::Pages(by) => {
                self.magnify_image((by.y * 0.2).exp(), at, window, cx)
            }
            ScrollDelta::Pixels(by) if held => {
                self.magnify_image((f32::from(by.y) * 0.01).exp(), at, window, cx)
            }
            ScrollDelta::Pixels(by) => self.pan_image(by, window, cx),
        }
    }

    fn magnify_image(
        &mut self,
        by: f32,
        at: Point<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.zoom_image(window, cx, |stage, zoom| {
            stage.zoom_to(zoom, stage.level(zoom) * by.clamp(0.5, 2.), at);
        });
    }

    /// The open image, over the window.
    fn render_viewer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.viewer_held() {
            return None;
        }
        let viewer = self.image_viewer().as_ref()?;
        let stage = viewer.stage(window);
        let mut zoom = viewer.zoom;
        stage.settle(&mut zoom);
        let level = stage.level(&zoom);
        let bounds = stage.bounds(&zoom);
        // Over the window's content, inside the frame it draws itself.
        let content = crate::titlebar::content_bounds(window);
        let viewport = content.size;

        let (name, detail, path) = match &viewer.picture {
            Picture::Sent(Attachment::Image { name, bytes, .. }, _) => (
                name.clone().unwrap_or_else(|| "Image".to_owned()),
                Some(crate::fmt::bytes(*bytes)),
                None,
            ),
            Picture::Sent(..) => return None,
            Picture::Local { path, .. } => (
                path.file_name().map_or_else(
                    || "Image".to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                ),
                None,
                Some(path.clone()),
            ),
            Picture::Revision {
                revision, bytes, ..
            } => (
                revision.name().to_owned(),
                Some(crate::fmt::bytes(bytes.len() as u64)),
                None,
            ),
        };
        let tag = self.shot_tag(&viewer.picture.shot(), cx).map(str::to_owned);
        let (w, h) = viewer.natural();
        let caption = [Some(name.clone()), tag, Some(format!("{w}×{h}")), detail]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");

        let dragging = viewer.press.as_ref().is_some_and(|press| press.dragged);
        let cursor = match zoom.level {
            _ if dragging => CursorStyle::ClosedHand,
            Some(_) => CursorStyle::OpenHand,
            None => CursorStyle::PointingHand,
        };
        // At `bounds` in window coordinates.
        let placed = |bounds: Bounds<Pixels>| {
            div()
                .absolute()
                .left(bounds.origin.x - content.origin.x)
                .top(bounds.origin.y - content.origin.y)
                .w(bounds.size.width)
                .h(bounds.size.height)
        };
        let source = viewer.bitmap(f32::from(bounds.size.width) * stage.scale, cx);
        let canvas = matches!(
            viewer.picture,
            Picture::Local {
                translucent: true,
                ..
            } | Picture::Revision {
                translucent: true,
                ..
            }
        );
        let picture = placed(bounds)
            .id("image-picture")
            .debug_selector(|| "image-picture".to_owned())
            .role(gpui::Role::Image)
            .aria_label(SharedString::from(name.clone()))
            .cursor(cursor)
            .on_mouse_down(MouseButton::Right, cx.listener(Self::image_menu_at))
            .map(|picture| match source {
                Some(source) => picture
                    // Light behind a reply's transparent diagram, as in the
                    // transcript. Only there: the viewer fades in, and gpui
                    // fades each layer apart, so an opaque image would show
                    // the light through it until the fade ends.
                    .when(canvas, |d| d.bg(style::image_canvas()))
                    .child(img(source).size_full().object_fit(ObjectFit::Fill)),
                None => picture
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(style::panel())
                    .child(icon(Icon::Image, style::icon::I22).text_color(style::faint())),
            });
        // A hairline keeps a dark screenshot apart from the dark backdrop.
        let edge = placed(bounds.dilate(px(1.)))
            .border_1()
            .border_color(style::border());

        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .role(gpui::Role::Button)
                .aria_label(label)
                .flex_none()
                .h(style::height::H24)
                .min_w(style::height::H24)
                .px(style::space::S6)
                .flex()
                .items_center()
                .justify_center()
                .rounded(style::radius::R5)
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .cursor_pointer()
                .hover(|s| s.bg(style::hover()).text_color(style::text()))
        };
        let glyph = |glyph| icon(glyph, style::icon::I11).text_color(style::muted());
        let rule = || {
            div()
                .flex_none()
                .w(px(1.))
                .h(style::height::H16)
                .bg(style::border())
        };
        // Its controls float on the backdrop, clear of the title bar's own.
        let surface = || {
            div()
                .flex()
                .items_center()
                .rounded(style::radius::R8)
                .border_1()
                .border_color(style::border())
                .bg(style::panel())
                .shadow(crate::style::modal_shadow())
                // A press on a control is not one on the image or backdrop.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        };
        let at_fit = zoom.level.is_none();
        let reset = match at_fit {
            // An image that fits at its actual size has nothing to go to.
            true => button("image-actual", "Actual size")
                .child("1:1")
                .when(stage.fits_actual(), |d| d.opacity(0.4))
                .tooltip_beside(|_, cx| crate::tooltip::keyed("Actual size", Some("1"), cx))
                .on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.actual_image(window, cx)),
                ),
            false => button("image-fit", "Fit to window")
                .child("Fit")
                .tooltip_beside(|_, cx| crate::tooltip::keyed("Fit to window", Some("0"), cx))
                .on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.fit_image(window, cx)),
                ),
        };
        // Where it is among the transcript's images, where there are more.
        let pager_shown = viewer.place.is_some_and(|(_, count)| count > 1);
        let pager = viewer
            .place
            .filter(|(_, count)| *count > 1)
            .map(|(at, count)| {
                let end = |id, label, key, glyph, forward, edge: bool| {
                    button(id, label)
                        .child(glyph)
                        .when(edge, |d| d.opacity(0.4))
                        .tooltip_beside(move |_, cx| crate::tooltip::keyed(label, Some(key), cx))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.go_to_image(forward, window, cx);
                        }))
                };
                [
                    end(
                        "image-previous",
                        "Previous image",
                        "←",
                        glyph(Icon::ChevronLeft),
                        false,
                        at == 0,
                    )
                    .into_any_element(),
                    // As wide as the last place, in figures of one width,
                    // so the arrows stay under the pointer.
                    div()
                        .flex_none()
                        .relative()
                        .px(style::space::S2)
                        .ty(style::ty::CAPTION)
                        .text_color(style::muted())
                        .debug_selector(|| "image-place".to_owned())
                        .child(
                            div()
                                .invisible()
                                .child(SharedString::from(format!("{count} / {count}"))),
                        )
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .justify_center()
                                .child(SharedString::from(format!("{} / {count}", at + 1))),
                        )
                        .into_any_element(),
                    end(
                        "image-next",
                        "Next image",
                        "→",
                        glyph(Icon::ChevronRight),
                        true,
                        at + 1 == count,
                    )
                    .into_any_element(),
                    rule().into_any_element(),
                ]
            });
        let tools = surface()
            .max_w(viewport.width - MARGIN_X.to_pixels(window.rem_size()))
            .h(style::height::H32)
            .px(style::space::S4)
            .gap(style::space::S2)
            .children(pager.into_iter().flatten())
            // The caption goes first where the window is too narrow for both.
            .when(viewport.width >= CAPTION_FROM, |d| {
                // Of one width whatever the name, so nothing around it
                // moves between images.
                d.child(
                    div()
                        .w(CAPTION_W)
                        .min_w_0()
                        .px(style::space::S6)
                        .text_center()
                        .debug_selector(|| "image-caption".to_owned())
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .ty(style::ty::CAPTION)
                        .text_color(style::muted())
                        .child(SharedString::from(caption)),
                )
                .child(rule())
            })
            .child(
                button("image-zoom-out", "Zoom out")
                    .child(glyph(Icon::Minus))
                    .tooltip_beside(|_, cx| crate::tooltip::keyed("Zoom out", Some("-"), cx))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.step_image(false, window, cx)
                    })),
            )
            .child(
                div()
                    .flex_none()
                    .w(style::r(40.))
                    .flex()
                    .justify_center()
                    .ty(style::ty::CAPTION)
                    .text_color(style::text())
                    .debug_selector(|| "image-level".to_owned())
                    .child(SharedString::from(format!("{:.0}%", level * 100.))),
            )
            .child(
                button("image-zoom-in", "Zoom in")
                    .child(glyph(Icon::Plus))
                    .tooltip_beside(|_, cx| crate::tooltip::keyed("Zoom in", Some("+"), cx))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.step_image(true, window, cx)
                    })),
            )
            .child(reset)
            .when(self.can_copy_viewed(cx), |d| {
                let copied = viewer.copied.is_some();
                let label = if copied { "Copied" } else { "Copy image" };
                d.child(
                    button(if copied { "image-copied" } else { "image-copy" }, label)
                        .child(
                            icon(
                                if copied { Icon::Check } else { Icon::Copy },
                                style::icon::I11,
                            )
                            .text_color(if copied {
                                style::run()
                            } else {
                                style::muted()
                            }),
                        )
                        .tooltip_beside(move |_, cx| {
                            crate::tooltip::keyed(
                                label,
                                (!copied).then_some(chasm_editor::by_platform!("⌘C", "Ctrl+C")),
                                cx,
                            )
                        })
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.copy_viewed(cx))),
                )
            })
            .map(|d| match path {
                // Revealing a file never launches it.
                Some(path) => d.child(
                    button("image-reveal", crate::open_in::REVEAL)
                        .child(glyph(Icon::Folder))
                        .tooltip_beside(|_, cx| crate::tooltip::text(crate::open_in::REVEAL, cx))
                        .on_click(move |_, _, cx| crate::desktop::reveal(&path, cx)),
                ),
                // Its room, where going on to a file would bring it.
                None if viewer.files && pager_shown => {
                    d.child(div().flex_none().w(style::height::H24))
                }
                None => d,
            });
        let close = surface()
            .when_some(viewer.markup_error.clone(), |d, error| {
                d.child(
                    div()
                        .px(style::space::S6)
                        .ty(style::ty::CAPTION)
                        .text_color(style::text())
                        .child(error),
                )
            })
            .when(self.can_mark_image(cx), |d| {
                d.child(
                    button("image-markup", "Mark up")
                        .gap(style::space::S4)
                        .h(style::height::H28)
                        .text_color(style::text())
                        .child(glyph(Icon::Pencil))
                        .child(if viewer.preparing.is_some() {
                            "Preparing…"
                        } else {
                            "Mark up"
                        })
                        .tooltip_beside(|_, cx| {
                            crate::tooltip::text("Mark up a copy for this chat", cx)
                        })
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.mark_image(window, cx)
                        })),
                )
                .child(rule())
            })
            .child(
                button("image-close", "Close")
                    .h(style::height::H28)
                    .min_w(style::height::H28)
                    .child(glyph(Icon::X))
                    .tooltip_beside(|_, cx| crate::tooltip::keyed("Close", Some("esc"), cx))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.close_image(&CloseImage, window, cx)
                    }))
                    .children(crate::control::maybe_target(|| "image-close")),
            );

        let shown: SharedString = "image-viewer".into();
        let overlay =
            div()
                .id("image-viewer")
                .key_context(CONTEXT)
                .track_focus(&viewer.focus)
                .role(gpui::Role::Dialog)
                .aria_label(SharedString::from(name))
                .on_action(cx.listener(Self::close_image))
                .on_action(cx.listener(|this, _: &ZoomImageIn, window, cx| {
                    this.step_image(true, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ZoomImageOut, window, cx| {
                    this.step_image(false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &FitImage, window, cx| this.fit_image(window, cx)))
                .on_action(cx.listener(|this, _: &ActualImageSize, window, cx| {
                    this.actual_image(window, cx)
                }))
                .on_action(cx.listener(|this, _: &PanImageLeft, window, cx| {
                    this.pan_image(point(PAN_STEP, px(0.)), window, cx)
                }))
                .on_action(cx.listener(|this, _: &PanImageRight, window, cx| {
                    this.pan_image(point(-PAN_STEP, px(0.)), window, cx)
                }))
                .on_action(cx.listener(|this, _: &PanImageUp, window, cx| {
                    this.pan_image(point(px(0.), PAN_STEP), window, cx)
                }))
                .on_action(cx.listener(|this, _: &PanImageDown, window, cx| {
                    this.pan_image(point(px(0.), -PAN_STEP), window, cx)
                }))
                .on_action(cx.listener(|this, _: &PreviousImage, window, cx| {
                    this.go_to_image(false, window, cx);
                }))
                .on_action(cx.listener(|this, _: &NextImage, window, cx| {
                    this.go_to_image(true, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CopyImage, _, cx| this.copy_viewed(cx)))
                .on_mouse_down(MouseButton::Left, cx.listener(Self::press_image))
                .on_mouse_move(cx.listener(Self::drag_image))
                .on_mouse_up(MouseButton::Left, cx.listener(Self::release_image))
                .on_scroll(cx.listener(Self::scroll_image))
                .on_pinch(cx.listener(|this, event: &PinchEvent, window, cx| {
                    this.magnify_image(1. + event.delta, event.position, window, cx)
                }))
                .occlude()
                .child(chasm_ui::float::mark())
                .relative()
                .w(viewport.width)
                .h(viewport.height)
                .overflow_hidden()
                .bg(style::lightbox_scrim())
                .map(|d| crate::titlebar::rounded(d, crate::titlebar::content_corners(window)))
                .child(edge)
                .child(picture)
                .child(
                    div()
                        .absolute()
                        .top(style::space::S12)
                        .right(style::space::S12)
                        .child(close),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(style::space::S12)
                        .flex()
                        .justify_center()
                        .child(tools),
                )
                .child(Hover::appearance(shown.clone()))
                .children(self.render_image_menu(cx));
        Some(
            // Over the whole window, whichever pane the chat is in.
            deferred(
                anchored()
                    .position(content.origin)
                    .child(Hover::appearing(overlay, &shown)),
            )
            .with_priority(3)
            .into_any_element(),
        )
    }
}

/// The narrowest window that has room for the caption beside the controls.
const CAPTION_FROM: Pixels = px(520.);

/// The caption's width, where the window has room for it.
const CAPTION_W: gpui::Rems = style::r(260.);

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use chasm_core::channel::{Channel, ChannelPaths};
    use chasm_model::Attachment;
    use gpui::TestAppContext;

    use gpui::{Bounds, Entity, Modifiers, MouseButton, VisualTestContext, point, px, size};

    use super::super::ChatView;
    use super::super::attachments;
    use super::super::find::{
        FindInChat,
        tests::{frames, prompt},
    };
    use super::super::tests::{facts, live, mount_split, reply, serve_live, serve_timeline};
    use super::{ImageHost as _, Stage, Zoom};

    /// A stage of 1000 × 600 points at two screen pixels a point, for an
    /// image of two pixels a point.
    fn stage(w: f32, h: f32) -> Stage {
        Stage {
            image: size(w, h),
            area: Bounds::new(point(px(24.), px(56.)), size(px(1000.), px(600.))),
            scale: 2.,
            density: 2.,
        }
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer() {
        let stage = stage(2720., 1720.);
        let mut zoom = Zoom::default();
        let at = stage.area.center() + point(px(-180.), px(90.));
        let part = |zoom: &Zoom| {
            let bounds = stage.bounds(zoom);
            (
                (at.x - bounds.origin.x) / bounds.size.width,
                (at.y - bounds.origin.y) / bounds.size.height,
            )
        };
        let before = part(&zoom);
        for level in [1., 3., 1.5] {
            stage.zoom_to(&mut zoom, level, at);
            assert_eq!(zoom.level, Some(level));
            let after = part(&zoom);
            assert!((before.0 - after.0).abs() < 1e-3, "{level}");
            assert!((before.1 - after.1).abs() < 1e-3, "{level}");
        }
        // At 100% each pixel of a Retina image is one screen pixel, on the
        // pixel grid.
        stage.zoom_to(&mut zoom, 1., at);
        let bounds = stage.bounds(&zoom);
        assert_eq!(bounds.size, size(px(1360.), px(860.)));
        assert_eq!(f32::from(bounds.origin.x * 2.).fract(), 0.);
        assert_eq!(f32::from(bounds.origin.y * 2.).fract(), 0.);
    }

    /// A chat whose latest reply is `source`, in a directory holding a
    /// 1400 × 875 `shot.png`, with the composer focused.
    fn reply_with_image(
        source: &str,
        cx: &mut gpui::TestAppContext,
    ) -> (tempfile::TempDir, Entity<ChatView>, VisualTestContext) {
        let dir = tempfile::tempdir().unwrap();
        image::RgbImage::from_pixel(1400, 875, image::Rgb([40, 90, 160]))
            .save(dir.path().join("shot.png"))
            .unwrap();
        let (chats, mut window_cx) = mount_split(cx);
        let cx = &mut window_cx;
        cx.simulate_resize(size(px(1100.), px(700.)));
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        let chat = chats[0].clone();
        chat.update(cx, |chat, cx| {
            let cwd = dir.path().display().to_string();
            chat.facts = Some(facts(chasm_model::Harness::Codex, cwd));
            chat.style_links(false, cx);
        });
        let composer = chat.read_with(cx, |c, cx| c.composer_focus(cx).unwrap());
        cx.update(|window, cx| window.focus(&composer, cx));
        let row = reply(1, source, chasm_model::ItemStatus::Complete);
        serve_timeline(cx, 1, vec![row]);
        frames(cx);
        (dir, chat, window_cx)
    }

    fn level(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> Option<f32> {
        chat.read_with(cx, |c, _| {
            c.viewer.as_ref().expect("viewer open").zoom.level
        })
    }

    #[gpui::test]
    fn a_click_on_a_reply_s_image_opens_it_to_zoom_pan_and_close(cx: &mut gpui::TestAppContext) {
        let (_dir, chat, mut cx) = reply_with_image("![Shot](shot.png)\n\nAfter", cx);
        let cx = &mut cx;
        let composer = chat.read_with(cx, |c, cx| c.composer_focus(cx).unwrap());
        let inline = cx.debug_bounds("markdown-image").unwrap();
        let scrolled = |cx: &mut VisualTestContext| {
            let top = chat.read_with(cx, |c, _| c.list.logical_scroll_top());
            (top.item_ix, top.offset_in_item)
        };
        let top = scrolled(cx);

        // A drag across the image selects its alt text and opens nothing.
        let none = Modifiers::none();
        cx.simulate_mouse_down(
            inline.center() - point(px(30.), px(0.)),
            MouseButton::Left,
            none,
        );
        cx.simulate_mouse_move(
            inline.center() + point(px(30.), px(0.)),
            MouseButton::Left,
            none,
        );
        cx.simulate_mouse_up(
            inline.center() + point(px(30.), px(0.)),
            MouseButton::Left,
            none,
        );
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_none()));
        let selection = chat.read_with(cx, |c, _| c.selection.clone());
        selection.update(cx, |s, cx| s.clear(cx));
        frames(cx);

        // A press on the transcript had already taken focus for its selection.
        let focused = |cx: &mut VisualTestContext| cx.update(|window, cx| window.focused(cx));
        let before = focused(cx);
        assert!(before.is_some());
        cx.simulate_click(inline.center(), none);
        frames(cx);
        assert_ne!(focused(cx), before);
        // The original's pixels replace the transcript's smaller bitmap.
        let full = chat
            .read_with(cx, |c, _| c.viewer.as_ref().and_then(|v| v.full.clone()))
            .expect("the file at its own size");
        assert_eq!(full.size(0), gpui::size(1400.into(), 875.into()));

        // Fitted: whole, in shape, inside the window, which it covers.
        let viewport = cx.update(|window, _| window.viewport_size());
        let fitted = cx.debug_bounds("image-picture").unwrap();
        assert_eq!(level(&chat, cx), None);
        assert!((f32::from(fitted.size.width) / f32::from(fitted.size.height) - 1.6).abs() < 0.01);
        let window = Bounds::new(point(px(0.), px(0.)), viewport);
        assert!(window.contains(&fitted.origin) && window.contains(&fitted.bottom_right()));
        assert!(fitted.size.width > inline.size.width);

        // A click on it shows it at its actual size, a pixel a point for a
        // file that gives no density, the clicked point in place.
        let at = fitted.origin + point(fitted.size.width * 0.25, fitted.size.height * 0.75);
        cx.simulate_click(at, none);
        frames(cx);
        assert_eq!(level(&chat, cx), Some(1.));
        let actual = cx.debug_bounds("image-picture").unwrap();
        assert_eq!(actual.size, size(px(1400.), px(875.)));
        let under = actual.origin + point(actual.size.width * 0.25, actual.size.height * 0.75);
        assert!((under.x - at.x).abs() <= px(1.) && (under.y - at.y).abs() <= px(1.));

        // A drag moves it and is not a click.
        let middle = window.center();
        cx.simulate_mouse_down(middle, MouseButton::Left, none);
        cx.simulate_mouse_move(middle + point(px(40.), px(-25.)), MouseButton::Left, none);
        cx.simulate_mouse_up(middle + point(px(40.), px(-25.)), MouseButton::Left, none);
        frames(cx);
        let moved = cx.debug_bounds("image-picture").unwrap();
        assert_eq!(moved.origin, actual.origin + point(px(40.), px(-25.)));
        assert_eq!(level(&chat, cx), Some(1.));

        // The keys step, fit and return to actual size.
        cx.simulate_keystrokes("=");
        assert_eq!(level(&chat, cx), Some(1.5));
        cx.simulate_keystrokes("0");
        assert_eq!(level(&chat, cx), None);
        cx.simulate_keystrokes("1");
        assert_eq!(level(&chat, cx), Some(1.));
        // Down through every step to the fit, where it stops.
        cx.simulate_keystrokes("- - - - - - - -");
        assert_eq!(level(&chat, cx), None);
        frames(cx);
        assert_eq!(cx.debug_bounds("image-picture").unwrap(), fitted);

        // Esc gives back the focus and the transcript as they were.
        cx.simulate_keystrokes("escape");
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_none()));
        assert_eq!(focused(cx), before);
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&full)));
        assert_eq!(scrolled(cx), top);
        assert_eq!(cx.debug_bounds("markdown-image"), Some(inline));

        // So does a click on the backdrop beside the image.
        cx.simulate_click(inline.center(), none);
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_some()));
        cx.simulate_click(point(px(4.), viewport.height / 2.), none);
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_none()));
        assert_eq!(focused(cx), before);

        // Whatever takes focus from it keeps the focus, but another
        // application coming to the front leaves it open.
        cx.update(|window, _| window.activate_window());
        frames(cx);
        cx.simulate_click(inline.center(), none);
        frames(cx);
        cx.deactivate_window();
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_some()));
        cx.update(|window, _| window.activate_window());
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_some()));
        cx.update(|window, cx| window.focus(&composer, cx));
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_none()));
        assert!(cx.update(|window, _| composer.is_focused(window)));
    }

    #[gpui::test]
    fn an_image_inside_a_link_follows_it_and_zooms_from_its_button(cx: &mut gpui::TestAppContext) {
        let source = "Before [![Shot](shot.png)](https://example.org/details)\n\nAfter";
        let (_dir, chat, mut cx) = reply_with_image(source, cx);
        let cx = &mut cx;
        let inline = cx.debug_bounds("markdown-image").unwrap();
        cx.simulate_click(inline.center(), Modifiers::none());
        frames(cx);
        assert_eq!(
            cx.platform().opened_url().as_deref(),
            Some("https://example.org/details")
        );
        assert!(chat.read_with(cx, |c, _| c.viewer.is_none()));

        // The button shows with the pointer on the image.
        cx.simulate_mouse_move(inline.center(), None, Modifiers::none());
        frames(cx);
        let button = cx.debug_bounds("markdown-image-zoom").unwrap();
        assert!(inline.contains(&button.center()));
        cx.simulate_click(button.center(), Modifiers::none());
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_some()));
    }

    fn store_png(paths: &ChannelPaths, w: u32, h: u32, color: [u8; 3]) -> Attachment {
        let mut bytes = Vec::new();
        image::RgbImage::from_pixel(w, h, image::Rgb(color))
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        attachments::import(
            paths,
            attachments::Pending::Image {
                bytes,
                name: Some(format!("{w}x{h}.png")),
            },
        )
        .unwrap()
    }

    fn init_store(cx: &mut gpui::VisualTestContext) -> (tempfile::TempDir, ChannelPaths) {
        let home = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("dev-viewer").unwrap(), home.path(), 501);
        cx.update(|_, cx| attachments::init(paths.clone(), cx));
        (home, paths)
    }

    #[gpui::test]
    fn viewer_drops_full_res_atlas_entry_on_replacement_close_and_find(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, vec![(1, live(1, "hello"))], 0);
        let (_home, paths) = init_store(cx);
        let img_a = store_png(&paths, 900, 700, [200, 30, 40]);
        let img_b = store_png(&paths, 1100, 600, [30, 180, 90]);
        let chat = &chats[0];

        chat.update_in(cx, |c, window, cx| c.open_image(img_a.clone(), window, cx));
        cx.run_until_parked_with_frame();
        let full_a = chat
            .read_with(cx, |c, _| c.viewer.as_ref().and_then(|v| v.full.clone()))
            .expect("full-res A loaded");
        assert_eq!(full_a.size(0), gpui::size(900.into(), 700.into()));
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&full_a)));

        // Replacing with B drops A's full-res entry from the atlas and loads B.
        chat.update_in(cx, |c, window, cx| {
            c.open_image(img_a.clone(), window, cx);
            c.open_image(img_b, window, cx);
        });
        cx.run_until_parked_with_frame();
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&full_a)));
        let full_b = chat
            .read_with(cx, |c, _| c.viewer.as_ref().and_then(|v| v.full.clone()))
            .expect("full-res B loaded");
        assert_eq!(full_b.size(0), gpui::size(1100.into(), 600.into()));
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&full_b)));

        // Closing via Esc drops B's full-res entry from the atlas.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked_with_frame();
        assert!(chat.read_with(cx, |c, _| c.viewer.is_none()));
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&full_b)));

        // Opening find dismisses the viewer and drops its full-res atlas entry.
        chat.update_in(cx, |c, window, cx| c.open_image(img_a, window, cx));
        cx.run_until_parked_with_frame();
        let full_a2 = chat
            .read_with(cx, |c, _| c.viewer.as_ref().and_then(|v| v.full.clone()))
            .expect("full-res A reloaded");
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&full_a2)));
        chat.update_in(cx, |c, window, cx| c.open_find(&FindInChat, window, cx));
        cx.run_until_parked_with_frame();
        assert!(chat.read_with(cx, |c, _| c.viewer.is_none()));
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&full_a2)));
    }

    #[gpui::test]
    fn viewer_drops_full_res_atlas_entry_when_chat_view_is_released(cx: &mut TestAppContext) {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        serve_live(cx, vec![(1, live(1, "hello"))], 0);
        let (_home, paths) = init_store(cx);
        let img_a = store_png(&paths, 900, 700, [10, 90, 210]);
        let chat = &chats[0];
        cx.run_until_parked_with_frame();

        chat.update_in(cx, |c, window, cx| c.open_image(img_a, window, cx));
        cx.run_until_parked_with_frame();
        let full_a = chat
            .read_with(cx, |c, _| c.viewer.as_ref().and_then(|v| v.full.clone()))
            .expect("full-res A loaded");
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&full_a)));

        cx.update(|window, cx| {
            drop(chats);
            window.replace_root(cx, |_, _| gpui::Empty);
        });
        cx.run_until_parked_with_frame();
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&full_a)));
    }

    /// A transcript of several images: a reply showing `a.png`, an
    /// unreadable `broken.png`, a missing file and a link to `b.png`, then
    /// a prompt with an image attached, then a reply listing `c.png` and
    /// `a.png` again. The composer has focus.
    fn several_images(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Entity<ChatView>,
        VisualTestContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        for (name, color) in [
            ("a", [200, 40, 40]),
            ("b", [40, 200, 40]),
            ("c", [40, 40, 200]),
        ] {
            image::RgbImage::from_pixel(1400, 875, image::Rgb(color))
                .save(dir.path().join(format!("{name}.png")))
                .unwrap();
        }
        std::fs::write(dir.path().join("broken.png"), b"not a png").unwrap();
        let (chats, mut window_cx) = mount_split(cx);
        let cx = &mut window_cx;
        cx.simulate_resize(size(px(1100.), px(700.)));
        serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
        let (home, paths) = init_store(cx);
        let sent = store_png(&paths, 900, 700, [90, 90, 90]);
        let chat = chats[0].clone();
        chat.update(cx, |chat, cx| {
            let cwd = dir.path().display().to_string();
            chat.facts = Some(facts(chasm_model::Harness::Codex, cwd));
            chat.style_links(false, cx);
        });
        let composer = chat.read_with(cx, |c, cx| c.composer_focus(cx).unwrap());
        cx.update(|window, cx| window.focus(&composer, cx));
        let complete = chasm_model::ItemStatus::Complete;
        let first = "![A](a.png)\n\n![Broken](broken.png) ![Gone](gone.png)\n\nSee [b](b.png).";
        let mut asked = prompt(2, "And this one?");
        if let chasm_model::ItemBody::UserMessage { attachments, .. } = &mut asked.item.body {
            attachments.push(sent);
        }
        let rows = vec![
            reply(1, first, complete),
            asked,
            reply(3, "- ![C](c.png)\n- ![A](a.png)", complete),
        ];
        serve_timeline(cx, 1, rows);
        frames(cx);
        (dir, home, chat, window_cx)
    }

    /// The viewed image's file name, or `sent` for an attachment.
    fn shown(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> String {
        chat.read_with(cx, |c, _| {
            match &c.viewer.as_ref().expect("viewer open").picture {
                super::Picture::Sent(..) => "sent".to_owned(),
                super::Picture::Local { path, .. } => {
                    path.file_name().unwrap().to_string_lossy().into_owned()
                }
                super::Picture::Revision { revision, .. } => revision.name().to_owned(),
            }
        })
    }

    fn place(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> Option<(usize, usize)> {
        chat.read_with(cx, |c, _| c.viewer.as_ref().expect("viewer open").place)
    }

    fn pan(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> gpui::Point<gpui::Pixels> {
        chat.read_with(cx, |c, _| c.viewer.as_ref().expect("viewer open").zoom.pan)
    }

    #[gpui::test]
    fn markup_appends_a_copy_of_the_selected_link_only_on_done(cx: &mut TestAppContext) {
        use super::super::tests::{chips, text};
        let (dir, _home, chat, mut cx) = several_images(cx);
        let cx = &mut cx;
        let path = dir.path().join("b.png");
        let before = std::fs::read(&path).unwrap();
        let paths = cx.update(|_, cx| attachments::paths(cx)).unwrap();
        let existing = store_png(&paths, 40, 30, [100, 90, 50]);
        cx.simulate_input("Keep this");
        chat.update(cx, |chat, cx| {
            chat.actions.update(cx, |a, cx| {
                a.set_attachments(chat.session, vec![existing.clone()], cx)
            });
        });
        frames(cx);
        let click = |cx: &mut VisualTestContext, id: &'static str| {
            let at = cx.debug_bounds(id).unwrap().center();
            cx.simulate_click(at, Modifiers::none());
            frames(cx);
        };
        click(cx, "markdown-image");
        cx.simulate_keystrokes("right");
        frames(cx);
        assert_eq!(shown(&chat, cx), "b.png");
        click(cx, "image-markup");
        cx.simulate_keystrokes("t");
        click(cx, "markup-picture");
        cx.simulate_input("Move here");
        cx.simulate_keystrokes("enter");
        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
        frames(cx);
        assert!(!chat.read_with(cx, |c, _| c.viewer_open()));
        cx.simulate_input(" draft");
        assert_eq!(text(&chat, cx), "Keep this draft");
        let list = chips(&chat, cx);
        let [first, Attachment::Image { name, callouts, .. }] = list.as_slice() else {
            panic!("{list:?}")
        };
        assert_eq!(first, &existing);
        assert_eq!(name.as_deref(), Some("b.png"));
        assert_eq!(callouts.as_ref().unwrap(), &["Move here"]);
        assert_eq!(chat.read_with(cx, |c, _| c.marked(&list[1])), Some(1));
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[gpui::test]
    fn arrows_go_through_the_transcript_s_images_at_the_same_zoom(cx: &mut TestAppContext) {
        let (_dir, _home, chat, mut cx) = several_images(cx);
        let cx = &mut cx;
        let composer = chat.read_with(cx, |c, cx| c.composer_focus(cx).unwrap());
        let top = |cx: &mut VisualTestContext| {
            let top = chat.read_with(cx, |c, _| c.list.logical_scroll_top());
            (top.item_ix, top.offset_in_item)
        };
        let scrolled = top(cx);
        let inline = cx.debug_bounds("markdown-image").unwrap();
        cx.simulate_click(inline.center(), Modifiers::none());
        frames(cx);
        assert_eq!(shown(&chat, cx), "a.png");
        // The unreadable file counts, as it is there; the missing one
        // doesn't, and `a.png` counts once.
        assert_eq!(place(&chat, cx), Some((0, 5)));
        assert!(cx.debug_bounds("image-place").is_some());

        // At 100%, moved off the middle, → keeps both.
        cx.simulate_keystrokes("1 shift-left shift-up");
        frames(cx);
        assert_eq!(level(&chat, cx), Some(1.));
        let moved = pan(&chat, cx);
        assert!(moved.x > px(0.) && moved.y > px(0.));

        // The unreadable file is passed over.
        cx.simulate_keystrokes("right");
        frames(cx);
        assert_eq!(shown(&chat, cx), "b.png");
        assert_eq!(place(&chat, cx), Some((2, 5)));
        assert_eq!(level(&chat, cx), Some(1.));
        assert_eq!(pan(&chat, cx), moved);
        // Read at its own size, as the image the arrow went to.
        let full = chat
            .read_with(cx, |c, cx| {
                c.viewer.as_ref().and_then(|v| v.bitmap(4800., cx))
            })
            .expect("the file at its own size");
        assert_eq!(full.size(0), gpui::size(1400.into(), 875.into()));
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&full)));
        let b = std::sync::Arc::downgrade(&full);
        drop(full);

        cx.simulate_keystrokes("right");
        frames(cx);
        assert_eq!(shown(&chat, cx), "sent");
        assert!(cx.debug_bounds("image-markup").is_none());
        assert_eq!(place(&chat, cx), Some((3, 5)));
        // Nothing keeps B's bitmap once the viewer goes past it.
        assert!(b.upgrade().is_none());
        cx.simulate_keystrokes("right");
        frames(cx);
        assert_eq!(shown(&chat, cx), "c.png");
        assert_eq!(level(&chat, cx), Some(1.));
        let at_c = cx.debug_bounds("image-picture").unwrap();

        // → stops at the last; the image doesn't move.
        cx.simulate_keystrokes("right");
        frames(cx);
        assert_eq!(shown(&chat, cx), "c.png");
        assert_eq!(place(&chat, cx), Some((4, 5)));
        assert_eq!(cx.debug_bounds("image-picture"), Some(at_c));

        // Fitted stays fitted, back to the first, where ← stops.
        cx.simulate_keystrokes("0 left left left left left");
        frames(cx);
        assert_eq!(shown(&chat, cx), "a.png");
        assert_eq!(place(&chat, cx), Some((0, 5)));
        assert_eq!(level(&chat, cx), None);

        // ↑ and ↓ still move a magnified image.
        cx.simulate_keystrokes("1");
        let before = pan(&chat, cx);
        cx.simulate_keystrokes("down");
        assert!(pan(&chat, cx).y < before.y);

        // None of it reached the transcript or the composer under it.
        assert!(chat.read_with(cx, |c, cx| c.editor.read(cx).text().is_empty()));
        assert!(!cx.update(|window, _| composer.is_focused(window)));
        assert_eq!(top(cx), scrolled);
        cx.simulate_keystrokes("escape");
        frames(cx);
        assert!(chat.read_with(cx, |c, _| c.viewer.is_none()));
    }
}
