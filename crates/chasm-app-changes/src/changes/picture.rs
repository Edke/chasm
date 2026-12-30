//! Files the viewer shows as a picture rather than as lines.
//!
//! An image shows fitted to the pane, on a checkerboard where it is
//! translucent, enlarged up to twice its actual size where it is smaller.
//! A click shows it at its actual size, or twice it for one that fits at
//! it, and back; magnified, a drag or a scroll moves it.
//! The bar gives its size in pixels and bytes. A video shows a still of
//! its start, and on macOS a PDF and an image only Quick Look reads show
//! a still Quick Look makes. Both are read off the main thread, and again
//! when the file changes. A click on a video's still
//! plays it in the system's default app.
//!
//! A changed image's diff shows it before and after, side by side.

use crate::style::Pressable;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    Bounds, ContentMask, Corners, CursorStyle, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Point, RenderImage, ScrollEvent, SvgRenderer, canvas, fill, point, size,
};

use super::*;
use crate::chat::attachments::images::{Held, local};
use crate::chat::attachments::video;
use crate::chat::viewer::{ImageHost as _, Revision, Shot};
use crate::hosts::HostId;
use crate::image_stage::{MAX_FIT, PanZoomGesture, Stage, Zoom};
use crate::server_files::{For, ServerFiles, Want};

/// How a file shows as a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// An image Chasm decodes.
    Image,
    /// A file shown by a still made of it.
    Still,
}

/// Extensions of the images Chasm decodes.
const IMAGES: [&str; 9] = [
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "svg",
];

/// Extensions of images only Quick Look reads.
const QUICK_LOOK_IMAGES: [&str; 3] = ["heic", "heif", "avif"];

/// The longest side of a still, in pixels.
const STILL_SIDE: u32 = 1600;

/// The longest side of each image a diff compares, in pixels.
const COMPARED_SIDE: u32 = 2048;

/// The squares of the checkerboard behind a translucent image.
const CHECKER: Pixels = px(8.);

/// The room a fitted image leaves at the pane's edges.
const MARGIN: Pixels = px(16.);

/// How the file at `path` shows as a picture, if it does.
pub(super) fn kind(path: &Path) -> Option<Kind> {
    kind_with(path, cfg!(target_os = "macos"))
}

/// [`kind`], with or without Quick Look to make stills of documents and
/// the images only it reads.
fn kind_with(path: &Path, quick_look: bool) -> Option<Kind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if IMAGES.contains(&ext.as_str()) {
        return Some(Kind::Image);
    }
    let quick_looked = ext == "pdf" || QUICK_LOOK_IMAGES.contains(&ext.as_str());
    (video::is_video_path(path) || quick_looked && quick_look).then_some(Kind::Still)
}

/// What the file bar says of a picture: its size in pixels if known, its
/// size in bytes, and the zoom while it isn't fitted.
pub(super) fn header(natural: Option<(u32, u32)>, bytes: u64, level: Option<f32>) -> String {
    let mut parts = Vec::new();
    if let Some((w, h)) = natural {
        parts.push(format!("{w}×{h}"));
    }
    parts.push(crate::fmt::bytes(bytes));
    if let Some(level) = level {
        parts.push(format!("{}%", (level * 100.).round()));
    }
    parts.join(" · ")
}

/// Which sides of a diff of a file git gives `status` have the file: none
/// before one added, none after one deleted.
pub(super) fn sides(status: char) -> (bool, bool) {
    match status {
        'A' => (false, true),
        'D' => (true, false),
        _ => (true, true),
    }
}

/// A picture as read, off the main thread.
pub(super) struct Loaded {
    image: Arc<RenderImage>,
    /// The image's own size in pixels; a still has none.
    natural: Option<(u32, u32)>,
    /// The image's pixels per point at its actual size.
    density: f32,
    translucent: bool,
    bytes: u64,
}

/// Bitmaps no longer drawn, to drop from the GPU's atlas at the next
/// frame.
pub(super) type Graveyard = Rc<RefCell<Vec<Arc<RenderImage>>>>;

/// A picture as kept to draw: counted among the decoded bytes, and
/// dropped from the GPU's atlas once dropped.
pub(super) struct Bitmap {
    image: Arc<RenderImage>,
    natural: Option<(u32, u32)>,
    density: f32,
    translucent: bool,
    bytes: u64,
    _held: Held,
    graveyard: Graveyard,
}

impl Bitmap {
    fn new(loaded: Loaded, graveyard: &Graveyard) -> Self {
        Self {
            _held: Held::new(&loaded.image),
            image: loaded.image,
            natural: loaded.natural,
            density: loaded.density,
            translucent: loaded.translucent,
            bytes: loaded.bytes,
            graveyard: graveyard.clone(),
        }
    }

    /// Its size for the stage: its own; a still's bitmap's; and an SVG's,
    /// drawn larger than its own, so that it fits the pane as large.
    fn size(&self) -> (u32, u32) {
        let drawn = self.image.size(0);
        let drawn = (drawn.width.0 as u32, drawn.height.0 as u32);
        match self.natural {
            Some(natural) if natural.0 >= drawn.0 => natural,
            _ => drawn,
        }
    }

    /// [`Bitmap::size`]'s pixels per point at the image's actual size,
    /// counting those an SVG is drawn larger with.
    fn density(&self) -> f32 {
        let own = self
            .natural
            .map_or(1., |(w, _)| self.size().0 as f32 / w.max(1) as f32);
        self.density * own
    }

    /// Its header, at `level` of its actual size.
    fn header(&self, level: Option<f32>) -> String {
        header(self.natural, self.bytes, level)
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        self.graveyard.borrow_mut().push(self.image.clone());
    }
}

/// Reads the picture of a file, off the main thread.
pub(super) type Reader = Arc<dyn Fn(&SvgRenderer) -> Result<Loaded, &'static str> + Send + Sync>;

/// The picture of the file at `path` that `kind` says, its image within
/// `bounds` if given.
pub(super) fn load(
    kind: Kind,
    path: &Path,
    bounds: Option<(u32, u32)>,
    svg: &SvgRenderer,
) -> Result<Loaded, &'static str> {
    let meta = std::fs::metadata(path).map_err(|_| UNREADABLE)?;
    if !meta.is_file() {
        return Err("It isn't a file.");
    }
    let bytes = meta.len();
    match kind {
        Kind::Image => {
            if bytes > local::MAX_FILE {
                return Err("The image is too large to show.");
            }
            let decoded = local::read(path, bounds, svg).ok_or(UNDECODED)?;
            Ok(Loaded {
                natural: Some(decoded.natural),
                density: decoded.density,
                translucent: decoded.translucent,
                image: decoded.image,
                bytes,
            })
        }
        Kind::Still => {
            let none = "It has no preview to show.";
            let png = video::still(path, STILL_SIDE).ok_or(none)?;
            let decoded = local::read_bytes(png, None, svg).ok_or(none)?;
            Ok(Loaded {
                natural: None,
                density: 1.,
                translucent: decoded.translucent,
                image: decoded.image,
                bytes,
            })
        }
    }
}

const UNDECODED: &str =
    "The image can't be shown: it is too large, or not in a format Chasm reads.";

/// The image at `path` in `rev` of the repository at `root`, within
/// `bounds`. It reads git's object and never checks anything out.
fn load_revision(
    root: &Path,
    rev: &str,
    path: &str,
    bounds: (u32, u32),
    svg: &SvgRenderer,
) -> Result<Loaded, &'static str> {
    let blob = Revision {
        host: HostId::Local,
        root: root.to_owned(),
        rev: rev.to_owned(),
        path: path.to_owned(),
    }
    .read()?;
    let bytes = blob.len() as u64;
    let decoded = local::read_bytes(blob, Some(bounds), svg).ok_or(UNDECODED)?;
    Ok(Loaded {
        natural: Some(decoded.natural),
        density: decoded.density,
        translucent: decoded.translucent,
        image: decoded.image,
        bytes,
    })
}

/// The file the viewer shows as a picture.
pub(super) struct Picture {
    pub kind: Kind,
    /// `None` until first read.
    pub read: Option<Result<Bitmap, SharedString>>,
    zoom: Zoom,
    /// Where the picture was drawn at the last frame.
    area: Rc<Cell<Option<Bounds<Pixels>>>>,
    press: Option<PanZoomGesture>,
}

impl Picture {
    pub(super) fn new(kind: Kind) -> Self {
        Self {
            kind,
            read: None,
            zoom: Zoom::default(),
            area: Rc::new(Cell::new(None)),
            press: None,
        }
    }

    /// What the file bar says of it, once read.
    pub(super) fn header(&self) -> Option<String> {
        let Some(Ok(bitmap)) = &self.read else {
            return None;
        };
        Some(bitmap.header(self.zoom.level))
    }

    /// Its stage at the last frame.
    fn stage(&self, window: &Window) -> Option<Stage> {
        let Some(Ok(bitmap)) = &self.read else {
            return None;
        };
        Some(stage(
            (bitmap.size(), bitmap.density()),
            self.area.get()?,
            window.scale_factor(),
        ))
    }
}

/// A picture of `size` pixels, `density` of them a point at its actual
/// size, in `area`, kept [`MARGIN`] from its edges.
fn stage((size, density): ((u32, u32), f32), area: Bounds<Pixels>, scale: f32) -> Stage {
    let inset = |side: Pixels| (side - MARGIN * 2.).max(px(1.));
    Stage {
        image: gpui::size(size.0.max(1) as f32, size.1.max(1) as f32),
        area: Bounds::new(
            area.origin + point(MARGIN, MARGIN),
            gpui::size(inset(area.size.width), inset(area.size.height)),
        ),
        scale,
        density,
    }
}

/// Draws `image`, `size` pixels at `density` a point, in `clip` at
/// `zoom`, a translucent one on a checkerboard.
fn paint(
    window: &mut Window,
    clip: Bounds<Pixels>,
    (image, size, translucent): (&Arc<RenderImage>, ((u32, u32), f32), bool),
    mut zoom: Zoom,
) {
    let stage = stage(size, clip, window.scale_factor());
    stage.settle(&mut zoom);
    let at = stage.bounds(&zoom);
    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
        if translucent {
            checker(window, at.intersect(&clip), at.origin);
        }
        let _ = window.paint_image(clip, at, Corners::default(), image.clone(), 0, false);
    });
}

/// A checkerboard over `visible`, its squares from `origin`.
fn checker(window: &mut Window, visible: Bounds<Pixels>, origin: Point<Pixels>) {
    if visible.size.width <= px(0.) || visible.size.height <= px(0.) {
        return;
    }
    window.paint_quad(fill(visible, style::panel2()));
    let dark = style::alpha(style::text(), 0.08);
    let index = |at: Pixels, from: Pixels| ((at - from) / CHECKER).floor() as i64;
    let (left, top) = (
        index(visible.left(), origin.x),
        index(visible.top(), origin.y),
    );
    let (right, bottom) = (
        index(visible.right(), origin.x),
        index(visible.bottom(), origin.y),
    );
    for row in top..=bottom {
        for col in left..=right {
            if (row + col).rem_euclid(2) == 0 {
                continue;
            }
            let square = Bounds::new(
                origin + point(CHECKER * col as f32, CHECKER * row as f32),
                size(CHECKER, CHECKER),
            )
            .intersect(&visible);
            if square.size.width > px(0.) && square.size.height > px(0.) {
                window.paint_quad(fill(square, dark));
            }
        }
    }
}

/// `bitmap` fitted in an element of its own, which `area` learns the
/// bounds of as it is drawn.
fn stage_element(
    bitmap: &Bitmap,
    zoom: Zoom,
    area: Option<Rc<Cell<Option<Bounds<Pixels>>>>>,
) -> impl IntoElement {
    let (image, translucent) = (bitmap.image.clone(), bitmap.translucent);
    let size = (bitmap.size(), bitmap.density());
    canvas(
        move |bounds, _, _| {
            if let Some(area) = &area {
                area.set(Some(bounds));
            }
        },
        move |bounds, _, window, _| paint(window, bounds, (&image, size, translucent), zoom),
    )
    .size_full()
}

/// A button of a file's note: what can be done with a file Chasm doesn't
/// show.
fn action(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px(style::space::S8)
        .py(style::space::S4)
        .rounded(style::radius::R4)
        .border_1()
        .border_color(style::border())
        .ty(style::ty::LABEL)
        .text_color(style::text())
        .cursor_pointer()
        .tinted()
        .child(label)
}

/// Opening the file at `path` in the system's default app, if it may
/// open there, and revealing it.
fn actions(path: &Path, reveal: bool) -> gpui::Div {
    let open = crate::chat::opens_externally(path).map(|label| {
        let path = path.to_owned();
        action("changes-view-open-note", label)
            .on_click(move |_, _, cx| crate::chat::open_externally(&path, cx))
    });
    let revealed = path.to_owned();
    div()
        .flex()
        .gap(style::space::S8)
        .children(open)
        .when(reveal, |d| {
            d.child(
                action("changes-view-reveal-note", crate::open_in::REVEAL)
                    .on_click(move |_, _, cx| crate::desktop::reveal(&revealed, cx)),
            )
        })
}

/// Why the file at `path` isn't shown and, if it is `here` on this
/// machine, what can be done with it.
pub(super) fn note(note: &str, path: &Path, here: bool) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(style::space::S8)
        .child(message(note))
        .when(here, |d| d.child(actions(path, true)))
        .into_any_element()
}

impl ChangesView {
    /// Reads the picture `read` reads of the file at `absolute`, and again
    /// whenever it changes.
    pub(super) fn read_picture(
        &self,
        read: Reader,
        absolute: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let svg = cx.svg_renderer();
        cx.spawn(async move |this, cx| {
            let mut seen = None;
            let mut first = true;
            loop {
                let (now, loaded) = cx
                    .background_spawn({
                        let (absolute, read, svg) = (absolute.clone(), read.clone(), svg.clone());
                        async move {
                            let now = file_mode::stamp(&absolute);
                            let loaded = (first || now != seen).then(|| read(&svg));
                            (now, loaded)
                        }
                    })
                    .await;
                if let Some(loaded) = loaded {
                    let loaded = loaded.map_err(SharedString::from);
                    let shown = this.update(cx, |this, cx| this.pictured(loaded, first, cx));
                    if shown.is_err() {
                        return;
                    }
                }
                seen = now;
                first = false;
                cx.background_executor().timer(file_mode::REREAD).await;
            }
        })
    }

    /// The picture shown was read as `loaded`; read again, it stays at its
    /// zoom while its size is the same.
    pub(super) fn pictured(
        &mut self,
        loaded: Result<Loaded, SharedString>,
        first: bool,
        cx: &mut Context<Self>,
    ) {
        let graveyard = self.graveyard.clone();
        let Some(picture) = self.viewing.as_mut().and_then(|v| v.picture.as_mut()) else {
            return;
        };
        let read = loaded.map(|loaded| Bitmap::new(loaded, &graveyard));
        let size = |read: &Option<Result<Bitmap, _>>| match read {
            Some(Ok(bitmap)) => Some(bitmap.size()),
            _ => None,
        };
        let new_size = read.as_ref().ok().map(Bitmap::size);
        if size(&picture.read) != new_size {
            picture.zoom = Zoom::default();
            picture.press = None;
        }
        picture.read = Some(read);
        self.drain_graveyard(None, cx);
        if !first {
            self.ask_git(cx);
        }
        cx.notify();
    }

    /// The picture shown, over the whole pane.
    pub(super) fn picture_view(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let viewing = self.viewing.as_ref()?;
        let picture = viewing.picture.as_ref()?;
        let bitmap = match &picture.read {
            None => return Some(loading("file-loading", "Reading the file…")),
            Some(Err(why)) => {
                let here = self.server(cx).is_none();
                return Some(note(why, &viewing.absolute, here));
            }
            Some(Ok(bitmap)) => bitmap,
        };
        let stage = stage_element(bitmap, picture.zoom, Some(picture.area.clone()));
        if picture.kind == Kind::Still {
            let still = div().id("changes-picture").flex_1().min_h_0().child(stage);
            let path = viewing.absolute.clone();
            let still = if video::is_video_path(&path) {
                still
                    .debug_selector(|| "changes-video-still".to_owned())
                    .cursor_pointer()
                    .on_click(move |_, _, cx| video::open(&path, cx))
            } else {
                still
            };
            return Some(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(still)
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .justify_center()
                            .pb(style::space::S12)
                            .child(actions(&viewing.absolute, false)),
                    )
                    .into_any_element(),
            );
        }
        let cursor = match (picture.zoom.level, picture.press) {
            (Some(_), Some(press)) if press.dragged => CursorStyle::ClosedHand,
            (Some(_), _) => CursorStyle::OpenHand,
            (None, _) => CursorStyle::PointingHand,
        };
        Some(
            div()
                .id("changes-picture")
                .debug_selector(|| "changes-picture".to_owned())
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .cursor(cursor)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, e: &MouseDownEvent, window, cx| {
                        this.press_picture(e.position, window, cx)
                    }),
                )
                .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, window, cx| {
                    this.drag_picture(e, window, cx)
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, e: &MouseUpEvent, window, cx| {
                        this.release_picture(e.position, window, cx)
                    }),
                )
                .on_scroll(cx.listener(|this, e: &ScrollEvent, window, cx| {
                    this.scroll_picture(e, window, cx)
                }))
                .child(stage)
                .into_any_element(),
        )
    }

    /// The picture shown, if it is an image, and its stage.
    fn image_stage(&mut self, window: &Window) -> Option<(&mut Picture, Stage)> {
        let picture = self.viewing.as_mut()?.picture.as_mut()?;
        if picture.kind != Kind::Image {
            return None;
        }
        let stage = picture.stage(window)?;
        stage.settle(&mut picture.zoom);
        Some((picture, stage))
    }

    fn press_picture(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((picture, stage)) = self.image_stage(window) else {
            return;
        };
        picture.press = Some(PanZoomGesture::press(at, &stage, &mut picture.zoom));
        cx.notify();
    }

    fn drag_picture(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((picture, stage)) = self.image_stage(window) else {
            return;
        };
        let Some(press) = &mut picture.press else {
            return;
        };
        match press.drag(event, &stage, &mut picture.zoom, true) {
            None => {
                picture.press = None;
                cx.notify();
            }
            Some(true) => cx.notify(),
            Some(false) => {}
        }
    }

    /// A click goes between the fit and the image's actual size, around
    /// the point clicked. The end of a drag does neither.
    fn release_picture(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((picture, stage)) = self.image_stage(window) else {
            return;
        };
        let Some(press) = picture.press.take() else {
            return;
        };
        press.release(at, &stage, &mut picture.zoom, false);
        cx.notify();
    }

    /// A scroll moves a magnified image, as it would a page.
    fn scroll_picture(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let line = window.line_height();
        let Some((picture, stage)) = self.image_stage(window) else {
            return;
        };
        if picture.zoom.level.is_none() {
            return;
        }
        picture.zoom.pan += event.delta.pixel_delta(line, stage.area.size);
        stage.settle(&mut picture.zoom);
        cx.stop_propagation();
        cx.notify();
    }
}

const BEFORE: &str = "Before";
const AFTER: &str = "After";

/// The height of a changed image's boxes before it is read.
const PENDING_HEIGHT: Pixels = px(200.);

/// One side of a changed image, as the image viewer goes through them.
pub(super) struct DiffImage {
    /// The changed file's path.
    pub file: String,
    /// [`BEFORE`] or [`AFTER`].
    pub side: &'static str,
    pub shot: Shot,
}

/// One side of a changed image's diff.
pub(super) enum Side {
    /// The file isn't on this side: added, or deleted.
    Absent,
    Failed(SharedString),
    Shown(Bitmap),
}

/// What a changed image's diff compares: it is read again when this
/// changes.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CompareKey {
    from: String,
    /// `None` for the files now.
    to: Option<String>,
    old_path: Option<String>,
    status: char,
    generation: u64,
}

/// Maximum decoded image comparisons retained in the active scope.
pub(super) const MAX_COMPARES: usize = 6;

/// A changed image before and after.
pub(super) struct Compare {
    key: CompareKey,
    /// Each side once read; the last read stays while it is read again.
    sides: Option<(Side, Side)>,
    used: u64,
    _read: Task<()>,
}

impl ChangesView {
    /// Evicts least-recently-used unpinned image comparisons past `max` and
    /// immediately releases their GPU atlas textures.
    pub(super) fn evict_compares_to(&mut self, max: usize, cx: &mut App) {
        if self.compares.len() <= max {
            return;
        }
        let pinned = self.pinned_paths();
        let mut candidates: Vec<(u64, String)> = self
            .compares
            .iter()
            .filter(|(path, _)| !pinned.contains(*path))
            .map(|(path, compare)| (compare.used, path.clone()))
            .collect();
        candidates.sort_unstable_by_key(|(used, _)| *used);
        let mut evicted = false;
        for (_, path) in candidates {
            if self.compares.len() <= max {
                break;
            }
            if self.compares.remove(&path).is_some() {
                evicted = true;
            }
        }
        if evicted {
            self.drain_graveyard(None, cx);
        }
    }

    /// The diff of the file at `index` as its image before and after, if
    /// it is a binary image and its comparison's ends are known.
    pub(super) fn image_compare(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let file = self.files().get(index)?.clone();
        if file.lines.is_some() || kind(Path::new(&file.path)) != Some(Kind::Image) {
            return None;
        }
        let Listing::Ready(changes) = &self.listing else {
            return None;
        };
        let key = CompareKey {
            from: changes.from.clone()?,
            to: match changes.live {
                true => None,
                false => Some(changes.to.clone()?),
            },
            old_path: file.old_path.clone(),
            status: file.status,
            generation: self.generation,
        };
        let root = PathBuf::from(&self.worktree.as_ref()?.path);
        self.compare_clock += 1;
        let clock = self.compare_clock;
        if let Some(compare) = self.compares.get_mut(&file.path)
            && compare.key == key
        {
            compare.used = clock;
        } else {
            self.read_compare(root, file.path.clone(), key, clock, cx);
            self.evict_compares_to(MAX_COMPARES, cx);
        }
        Some(self.compare_element(&file.path, cx))
    }

    /// The images of the diff's changed images, in the order the tree
    /// lists their files, each before and then after where it is on that
    /// side.
    pub(super) fn diff_images(&self, cx: &App) -> Vec<DiffImage> {
        let host = self.hub.read(cx).host();
        let Listing::Ready(changes) = &self.listing else {
            return Vec::new();
        };
        let (Some(worktree), Some(from)) = (&self.worktree, &changes.from) else {
            return Vec::new();
        };
        let root = PathBuf::from(&worktree.path);
        let paths: Vec<&str> = changes.files.iter().map(|f| f.path.as_str()).collect();
        let order = super::tree::rows(&paths)
            .into_iter()
            .filter_map(|row| match row {
                super::tree::TreeRow::File { index, .. } => changes.files.get(index),
                super::tree::TreeRow::Dir { .. } => None,
            });
        let mut shots = Vec::new();
        for file in order {
            if file.lines.is_some() || kind(Path::new(&file.path)) != Some(Kind::Image) {
                continue;
            }
            let image = |side, shot| DiffImage {
                file: file.path.clone(),
                side,
                shot,
            };
            let (before, after) = sides(file.status);
            if before {
                let revision = Revision {
                    host: host.clone(),
                    root: root.clone(),
                    rev: from.clone(),
                    path: file.old_path.clone().unwrap_or_else(|| file.path.clone()),
                };
                shots.push(image(BEFORE, Shot::Revision(revision)));
            }
            let after = match (after, changes.live, &changes.to) {
                (false, ..) => None,
                (true, true, _) => {
                    let path = root.join(&file.path);
                    Some(if host.is_local() {
                        Shot::File(vec![path])
                    } else {
                        match ServerFiles::at_hand(host, &path.to_string_lossy(), cx) {
                            Some(copy) => Shot::File(vec![copy]),
                            None => Shot::There(host.clone(), path),
                        }
                    })
                }
                (true, false, Some(to)) => Some(Shot::Revision(Revision {
                    host: host.clone(),
                    root: root.clone(),
                    rev: to.clone(),
                    path: file.path.clone(),
                })),
                (true, false, None) => None,
            };
            shots.extend(after.map(|shot| image(AFTER, shot)));
        }
        shots
    }

    /// Opens the diff's image of the file at `path` on the side `label`
    /// names in the image viewer.
    fn view_compared(
        &mut self,
        path: &str,
        label: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shot = (self.diff_images(cx).into_iter())
            .find(|image| image.file == path && image.side == label)
            .map(|image| image.shot);
        if let Some(shot) = shot {
            self.open_shot(shot, window, cx);
        }
    }

    /// What the two sides of the image at `path` say of themselves.
    #[cfg(test)]
    pub(super) fn compared(&self, path: &str) -> [String; 2] {
        let says = |side: &Side| match side {
            Side::Absent => "absent".to_owned(),
            Side::Failed(why) => why.to_string(),
            Side::Shown(bitmap) => bitmap.header(None),
        };
        match self.compares.get(path).and_then(|c| c.sides.as_ref()) {
            Some((before, after)) => [says(before), says(after)],
            None => ["reading", "reading"].map(str::to_owned),
        }
    }

    #[cfg(test)]
    pub(super) fn open_compared(
        &mut self,
        path: &str,
        before: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let label = if before { BEFORE } else { AFTER };
        self.view_compared(path, label, window, cx);
    }

    /// Reads the image at `path` in the worktree at `root`, as `rev` has it
    /// or as it is now.
    fn read_side(
        &self,
        root: &Path,
        rev: Option<&str>,
        path: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<Loaded, SharedString>> {
        let svg = cx.svg_renderer();
        let bounds = (COMPARED_SIDE, COMPARED_SIDE);
        let host = self.hub.read(cx).host().clone();
        if host.is_local() {
            let (root, rev) = (root.to_owned(), rev.map(str::to_owned));
            let path = path.to_owned();
            return cx.background_spawn(async move {
                let read = match rev {
                    None => load(Kind::Image, &root.join(&path), Some(bounds), &svg),
                    Some(rev) => load_revision(&root, &rev, &path, bounds, &svg),
                };
                read.map_err(SharedString::from)
            });
        }
        let copy = ServerFiles::global(cx).update(cx, |files, cx| match rev {
            None => {
                let path = root.join(path);
                files.fetch(
                    &host,
                    &path.to_string_lossy(),
                    Want::Whole,
                    For::Preview,
                    cx,
                )
            }
            Some(rev) => files.revision(&host, root, rev, path, For::Preview, cx),
        });
        cx.spawn(async move |_, cx| {
            let copy = copy.await.map_err(|e| SharedString::from(e.why))?.path;
            cx.background_spawn(async move { load(Kind::Image, &copy, Some(bounds), &svg) })
                .await
                .map_err(SharedString::from)
        })
    }

    /// Reads both sides of the image at `path` that `key` compares.
    fn read_compare(
        &mut self,
        root: PathBuf,
        path: String,
        key: CompareKey,
        used: u64,
        cx: &mut Context<Self>,
    ) {
        let (before, after) = sides(key.status);
        let old = key.old_path.as_deref().unwrap_or(&path);
        let before = before.then(|| self.read_side(&root, Some(&key.from), old, cx));
        let after = after.then(|| self.read_side(&root, key.to.as_deref(), &path, cx));
        let task = cx.spawn({
            let (key, path) = (key.clone(), path.clone());
            async move |this, cx| {
                let before = match before {
                    Some(read) => Some(read.await),
                    None => None,
                };
                let after = match after {
                    Some(read) => Some(read.await),
                    None => None,
                };
                let _ = this.update(cx, |this, cx| {
                    let graveyard = this.graveyard.clone();
                    let side = |read: Option<Result<Loaded, SharedString>>| match read {
                        None => Side::Absent,
                        Some(Err(why)) => Side::Failed(why),
                        Some(Ok(loaded)) => Side::Shown(Bitmap::new(loaded, &graveyard)),
                    };
                    if let Some(compare) = this.compares.get_mut(&path)
                        && compare.key == key
                    {
                        compare.sides = Some((side(before), side(after)));
                        this.drain_graveyard(None, cx);
                        // Its height follows the images'; the files' other
                        // items keep theirs.
                        let index = this.files().iter().position(|f| f.path == path);
                        let at =
                            (this.items.iter()).position(|i| Some(*i) == index.map(Item::Note));
                        if let Some(at) = at {
                            this.list.remeasure_items(at..at + 1);
                        }
                        cx.notify();
                    }
                });
            }
        });
        match self.compares.get_mut(&path) {
            Some(compare) => {
                compare.key = key;
                compare.used = used;
                compare._read = task;
            }
            None => {
                self.compares.insert(
                    path,
                    Compare {
                        key,
                        sides: None,
                        used,
                        _read: task,
                    },
                );
            }
        }
    }

    /// The image at `path` before and after, side by side, each fitted
    /// to its half.
    fn compare_element(&self, path: &str, cx: &mut Context<Self>) -> AnyElement {
        let sides = self.compares.get(path).and_then(|c| c.sides.as_ref());
        let pad = px(14.);
        let half = ((self.width - pad * 3.) / 2.).max(px(40.));
        let Some((before, after)) = sides else {
            // Laid out as the images will be, so only the boxes' height
            // moves once they are read.
            let column = |label: &'static str| {
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(style::space::S4)
                    .child(
                        div()
                            .flex()
                            .gap(style::space::S8)
                            .ty(style::ty::CAPTION)
                            .child(div().text_color(style::text2()).child(label))
                            .child(chasm_ui::fade::after_loading_delay(
                                SharedString::from(format!("changes-image-loading-{label}-{path}")),
                                crate::chat::ui::shimmer("Reading…"),
                            )),
                    )
                    .child(
                        div()
                            .h(PENDING_HEIGHT)
                            .w_full()
                            .rounded(style::radius::R6)
                            .bg(gpui::pattern_slash(
                                style::alpha(style::text(), 0.03),
                                1.5 * self.scale,
                                7. * self.scale,
                            )),
                    )
            };
            return div()
                .w_full()
                .flex()
                .gap(pad)
                .px(pad)
                .py(style::space::S10)
                .child(column(BEFORE))
                .child(column(AFTER))
                .into_any_element();
        };
        // As tall as the taller fitted image needs, within reason.
        let tall = |side: &Side| match side {
            Side::Shown(bitmap) => {
                let (w, h) = bitmap.size();
                let fitted = half * (h.max(1) as f32 / w.max(1) as f32);
                fitted.min(px(h as f32 / bitmap.density() * MAX_FIT))
            }
            _ => px(120.),
        };
        let height = tall(before).max(tall(after)).clamp(px(120.), px(560.));
        let column = |label: &'static str, side: &Side| {
            let caption = match side {
                Side::Shown(bitmap) => bitmap.header(None),
                Side::Absent if label == BEFORE => "Not there before".to_owned(),
                Side::Absent => "Deleted".to_owned(),
                Side::Failed(why) => why.to_string(),
            };
            let picture = match side {
                Side::Shown(bitmap) => {
                    let path = path.to_owned();
                    let target = format!("changes-image-{}-{path}", label.to_lowercase())
                        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-");
                    div()
                        .id(SharedString::from(target.clone()))
                        .debug_selector({
                            let target = target.clone();
                            move || target
                        })
                        .relative()
                        .h(height)
                        .w_full()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, window, cx| {
                            this.view_compared(&path, label, window, cx)
                        }))
                        .child(stage_element(bitmap, Zoom::default(), None))
                        .children(crate::control::maybe_target(|| target))
                        .into_any_element()
                }
                _ => div()
                    .h(height)
                    .w_full()
                    .rounded(style::radius::R6)
                    .bg(gpui::pattern_slash(
                        style::alpha(style::text(), 0.03),
                        1.5 * self.scale,
                        7. * self.scale,
                    ))
                    .into_any_element(),
            };
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(style::space::S4)
                .child(
                    div()
                        .flex()
                        .gap(style::space::S8)
                        .ty(style::ty::CAPTION)
                        .child(div().text_color(style::text2()).child(label))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_color(style::faint())
                                .child(caption),
                        ),
                )
                .child(picture)
        };
        div()
            .debug_selector(|| "changes-image-compare".to_owned())
            .w_full()
            .flex()
            .gap(pad)
            .px(pad)
            .py(style::space::S10)
            .child(column(BEFORE, before))
            .child(column(AFTER, after))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs git in `root`, asserting it succeeds.
    fn git(root: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "{args:?}");
    }

    #[test]
    fn an_svg_shows_the_pictures_it_holds_and_opens_no_file() {
        use crate::svg_draw::naming_files::{SHOWN, drawing, shown};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("a.svg");
        std::fs::write(&path, drawing(root)).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "a.svg"]);
        git(root, &["commit", "-qm", "a"]);
        let svg = crate::svg_draw::naming_files::renderer();
        let file = load(Kind::Image, &path, None, &svg).unwrap();
        assert_eq!(shown(&file.image), SHOWN);
        let revision = load_revision(root, "HEAD", "a.svg", (900, 900), &svg).unwrap();
        assert_eq!(shown(&revision.image), SHOWN);
    }

    #[test]
    fn a_revision_s_image_is_read_from_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        image::RgbaImage::from_pixel(30, 20, image::Rgba([1, 2, 3, 0]))
            .save(root.join("a.png"))
            .unwrap();
        git(root, &["add", "a.png"]);
        git(root, &["commit", "-qm", "a"]);
        let svg = crate::svg_draw::naming_files::renderer();
        let read = load_revision(root, "HEAD", "a.png", (10, 10), &svg).unwrap();
        assert_eq!(read.natural, Some((30, 20)));
        assert!(read.translucent);
        assert_eq!(read.image.size(0), gpui::size(10.into(), 7.into()));
        assert!(load_revision(root, "HEAD", "b.png", (10, 10), &svg).is_err());
    }
}
