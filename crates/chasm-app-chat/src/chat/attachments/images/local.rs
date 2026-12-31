//! Bounded still previews for local Markdown images, and the same files at
//! their own size for the viewer a click on one opens.

use std::{
    fs::File,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use chasm_markup_view::{ImagePreview, Preview as Shown};
use chasm_ui::fade::Hover;
use chasm_ui::inline_text::{Link, LinkAction};
use gpui::{App, ObjectFit, RenderImage, SharedString, Task, Window, div, img, prelude::*};
use image::{ImageDecoder, ImageFormat, ImageReader};

use super::super::{MediaRead, MediaReadQueue};
use super::{PngRows, Size, animation, fit, png_preview};
use crate::chat::ChatView;
use crate::hosts::HostId;
use crate::icons::{Icon, icon};
use crate::server_files::{self, ServerFiles};
use crate::style;

const BOUNDS: (u32, u32) = (1280, 840);
pub const MAX_FILE: u64 = 32 * 1024 * 1024;
const MAX_DECODED: u64 = 96 * 1024 * 1024;
const BUDGET: usize = 48 * 1024 * 1024;

pub(in crate::chat) fn resolve(src: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if src.len() > 4096 || src.contains(['?', '#']) {
        return None;
    }
    let src = src
        .strip_prefix("file://")
        .map_or(Some(src), |path| path.starts_with('/').then_some(path))?;
    let path = markup::file_links::percent_decode(src).unwrap_or_else(|| src.to_owned());
    #[cfg(windows)]
    {
        if let Some(drive) = markup::file_links::local_drive_path(&path) {
            return Some(drive.into());
        }
        if path.starts_with('/') || path.contains(':') {
            return None;
        }
    }
    if path.is_empty()
        || path.starts_with("//")
        || path.starts_with('~')
        || path.contains('\\')
        || path.contains(char::is_control)
        || path.split('/').next()?.contains(':')
    {
        return None;
    }
    let path = PathBuf::from(path);
    if path.is_absolute() {
        return Some(path);
    }
    Some(cwd.filter(|p| p.is_absolute())?.join(path))
}

/// Previews of the images that Markdown names from `cwd` on `host`.
pub(in crate::chat) fn previews(
    host: HostId,
    cwd: Option<PathBuf>,
    chat: gpui::WeakEntity<ChatView>,
) -> ImagePreview {
    Rc::new(move |src, body, _| {
        let path = resolve(src, cwd.as_deref())?;
        let preview = Preview {
            host: host.clone(),
            path: path.clone(),
            chat: chat.clone(),
            ix: body? / 2,
        };
        let target = gpui::SharedString::from(src.to_owned());
        if !host.is_local() {
            let link = crate::chat::file_links::server_link(target, vec![path], None, chat.clone());
            return Some((Box::new(move |window, cx| preview.render(window, cx)), link));
        }
        // Revealing an unsupported file must never launch it.
        let link = Link::Action(Rc::new(LinkAction {
            shift: false,
            target: target.clone(),
            open: Box::new(move |_, cx| crate::desktop::reveal(&path, cx)),
            tooltip: Box::new(move |_, cx| crate::tooltip::text(target.clone(), cx)),
            menu: None,
        }));
        Some((Box::new(move |window, cx| preview.render(window, cx)), link))
    })
}

struct Preview {
    host: HostId,
    path: PathBuf,
    chat: gpui::WeakEntity<ChatView>,
    ix: usize,
}

impl Preview {
    fn render(mut self, window: &mut Window, cx: &mut App) -> Option<Shown> {
        if !self.host.is_local() {
            let there = self.path.to_string_lossy().into_owned();
            let files = ServerFiles::global(cx);
            let shown = files.update(cx, |files, cx| files.preview(&self.host, &there, cx));
            let server_files::Shown::Ready(copy) = shown else {
                return None;
            };
            self.path = copy;
        }
        let (path, chat) = (self.path.clone(), self.chat.clone());
        let owner = chat.clone();
        let (asked, named) = (chat.clone(), path.clone());
        let read = MediaReadQueue::<Decoded>::load(self.path, self.chat, self.ix, window, cx);
        let id = read.id;
        let Some(decoded) = read.read else {
            // The box the image will fill, so that the row keeps its height
            // when the read lands and a reader scrolled over it stays put.
            let natural = read.size.filter(|_| !read.failed)?;
            return Some(Shown {
                element: frame(natural),
                zoom: None,
            });
        };
        let (image, natural) = (decoded.image.clone(), decoded.natural);
        let translucent = decoded.translucent;
        let zoom: chasm_markup_view::Zoom = Rc::new(move |window, cx| {
            let _ = chat.update(cx, |chat, cx| {
                let agent = chat.clicked_subagent();
                chat.open_local_image_in(agent, path.clone(), decoded.clone(), window, cx);
            });
        });
        // The hover group's name is its identity among those on screen.
        let group = SharedString::from(format!("markdown-image-{id}"));
        // Says that the image opens larger, and does so for one whose click
        // goes to a link around it instead.
        let badge = div()
            .id("zoom")
            .debug_selector(|| "markdown-image-zoom".to_owned())
            .role(gpui::Role::Button)
            .aria_label("Zoom image")
            .absolute()
            .top(style::space::S6)
            .right(style::space::S6)
            .size(style::height::H24)
            .flex()
            .items_center()
            .justify_center()
            .rounded(style::radius::R5)
            .border_1()
            .border_color(style::border())
            .bg(style::panel())
            .cursor_pointer()
            .hover(|s| s.bg(style::panel2()))
            .child(icon(Icon::Maximise, style::icon::I12).text_color(style::text()))
            .tooltip(|_, cx| crate::tooltip::text("Zoom image", cx))
            .on_click({
                let (zoom, chat) = (zoom.clone(), owner);
                move |_, window, cx| {
                    // Not also the click on the image around it.
                    cx.stop_propagation();
                    let dragged = chat.read_with(cx, |chat, cx| chat.dragged(cx));
                    if !dragged.unwrap_or(true) {
                        zoom(window, cx);
                    }
                }
            });
        Some(Shown {
            element: frame(natural)
                .group(group.clone())
                .on_mouse_down(gpui::MouseButton::Right, move |event, _, cx| {
                    // Not also the transcript's menu for selected text.
                    cx.stop_propagation();
                    let _ = asked.update(cx, |chat, cx| {
                        chat.ask_named_image_menu(named.clone(), event.position, cx)
                    });
                })
                // Light behind a transparent diagram. Never behind an opaque
                // image, whose edges it would line where the box and the
                // image land on different pixels.
                .when(translucent, |d| d.bg(style::image_canvas()))
                .child(img(image).size_full().object_fit(ObjectFit::Contain))
                .child(Hover::probe(group.clone()))
                .child(Hover::revealed(badge, &group)),
            zoom: Some(zoom),
        })
    }
}

/// The box a preview of an image `natural` pixels in size fills, read or
/// not.
fn frame(natural: Size) -> gpui::Div {
    // Its own size, as an SVG's bitmap is drawn denser than that.
    let (w, h) = fit(natural, (640, 420));
    div()
        .relative()
        .mt(style::space::S4)
        // Full width up to its own, so that a narrower column, such as a
        // table cell's, shrinks the height with it.
        .w_full()
        .max_w(style::r(w as f32))
        // Taffy takes the height from the width before capping the width,
        // so a column wider than the image would give it the column's
        // width's height. Capping the height too leaves both at the image's
        // shape, as min(column, w) × h / w = min(column × h / w, h).
        .max_h(style::r(h as f32))
        // The image's own shape, which `Contain` then fills exactly.
        .aspect_ratio(natural.0.max(1) as f32 / natural.1.max(1) as f32)
        .debug_selector(|| "markdown-image".to_owned())
}

/// Whether images in `format` show in a preview.
fn previewed(format: ImageFormat) -> bool {
    matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
            | ImageFormat::Tiff
    )
}

fn open_image(path: &Path) -> Option<File> {
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.read(true).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    Some(file)
}

/// The size the file at `path` reads as, from its header, under the limits
/// [`read`] reads it under. SVGs have no cheap header and give none.
pub(crate) fn probe(path: &Path) -> Option<Size> {
    let file = open_image(path)?;
    let reader = ImageReader::new(std::io::BufReader::new(file.take(MAX_FILE)))
        .with_guessed_format()
        .ok()?;
    let format = reader.format()?;
    if !previewed(format) {
        return None;
    }
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || w.max(h) > 16384 || u64::from(w) * u64::from(h) * 4 > MAX_DECODED {
        return None;
    }
    use image::metadata::Orientation::{Rotate90, Rotate90FlipH, Rotate270, Rotate270FlipH};
    let turned = matches!(
        decoder.orientation(),
        Ok(Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH)
    );
    Some(if turned { (h, w) } else { (w, h) })
}

/// The file at `path` at its own size, within the limits its preview was
/// read under.
pub(crate) fn original(path: PathBuf, cx: &App) -> Task<Option<Decoded>> {
    let svg = cx.svg_renderer();
    cx.background_spawn(async move { read(&path, None, &svg) })
}

/// The first of `paths` that is a file, read as [`original`] reads it.
pub(in crate::chat) fn first_original(
    paths: Vec<PathBuf>,
    cx: &App,
) -> Task<Option<(PathBuf, Decoded)>> {
    let svg = cx.svg_renderer();
    cx.background_spawn(async move {
        let path = paths.into_iter().find(|p| p.is_file())?;
        read(&path, None, &svg).map(|image| (path, image))
    })
}

/// An image file as read.
#[derive(Clone)]
pub struct Decoded {
    pub image: Arc<RenderImage>,
    /// The file's own size in pixels.
    pub natural: Size,
    /// Whether any of its pixels lets what is behind it show.
    pub translucent: bool,
    /// Its pixels per point at its actual size.
    pub density: f32,
}

/// Whether any pixel of `image`'s first frame is less than opaque.
pub(crate) fn translucent(image: &RenderImage) -> bool {
    // BGRA, alpha last.
    image.as_bytes(0).is_some_and(|bytes| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] < u8::MAX)
    })
}

impl MediaRead for Decoded {
    const KEY: &'static str = "markdown-image";
    const BUDGET: Option<usize> = Some(BUDGET);

    fn spawn(path: PathBuf, cx: &App) -> Task<Option<Self>> {
        let svg = cx.svg_renderer();
        cx.background_spawn(async move { read(&path, Some(BOUNDS), &svg) })
    }

    fn probe(path: &Path) -> Option<Size> {
        probe(path)
    }

    fn decoded_bytes(&self) -> usize {
        self.image.as_bytes(0).unwrap().len()
    }

    fn drop_images(self, cx: &mut App) {
        cx.drop_image(self.image, None);
    }
}

/// The decoded bytes of the Markdown images rows on screen keep.
pub(in crate::chat) fn decoded_bytes(cx: &App) -> usize {
    MediaReadQueue::<Decoded>::decoded_bytes(cx)
}

/// The image at `path`, scaled down to `bounds` if given.
pub fn read(path: &Path, bounds: Option<Size>, svg: &gpui::SvgRenderer) -> Option<Decoded> {
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    let file = open_image(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes).ok()?;
    read_bytes(bytes, bounds, svg)
}

/// The image `bytes` hold, scaled down to `bounds` if given, under the
/// limits a file is read under. An animated image shows its first frame.
pub fn read_bytes(
    bytes: Vec<u8>,
    bounds: Option<Size>,
    svg: &gpui::SvgRenderer,
) -> Option<Decoded> {
    let density = crate::image_stage::density(Cursor::new(&bytes));
    let (image, natural) = decode(bytes, bounds, svg)?;
    let translucent = translucent(&image);
    Some(Decoded {
        image,
        natural,
        translucent,
        density,
    })
}

/// Whether `bytes` look like an SVG document: XML whose first element is
/// `<svg`, after any declaration, comments and doctype.
pub fn is_svg(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(4096)];
    let Ok(text) =
        std::str::from_utf8(head).or_else(|e| std::str::from_utf8(&head[..e.valid_up_to()]))
    else {
        return false;
    };
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();
    loop {
        if rest.starts_with("<svg") {
            return true;
        }
        let skip = ["<?", "<!--", "<!"]
            .into_iter()
            .find(|p| rest.starts_with(p));
        let Some(open) = skip else {
            return false;
        };
        let close = if open == "<!--" { "-->" } else { ">" };
        let Some(end) = rest.find(close) else {
            return false;
        };
        rest = rest[end + close.len()..].trim_start();
    }
}

/// The longest side an SVG is drawn with, in pixels.
const SVG_SIDE: f32 = 4096.;

/// The image `bytes` hold and its own size in pixels, scaled down to
/// `bounds` if given.
fn decode(
    bytes: Vec<u8>,
    bounds: Option<Size>,
    svg: &gpui::SvgRenderer,
) -> Option<(Arc<RenderImage>, Size)> {
    if bytes.len() as u64 > MAX_FILE {
        return None;
    }
    if is_svg(&bytes) {
        return decode_svg(&bytes, bounds, svg);
    }
    let format = image::guess_format(&bytes).ok()?;
    if !previewed(format) {
        return None;
    }
    if format == ImageFormat::Png
        && let Some(rows) = PngRows::open(Cursor::new(&bytes))
    {
        let (w, h) = rows.size();
        if w.max(h) > 16384 || u64::from(w) * u64::from(h) > MAX_DECODED / 4 {
            return None;
        }
        return Some((png_preview(rows, bounds.unwrap_or((w, h)))?, (w, h)));
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(MAX_DECODED);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) * 4 + decoder.total_bytes() > MAX_DECODED {
        return None;
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    let natural = (image.width(), image.height());
    let frame = image::Frame::new(image.into_rgba8());
    Some((animation(std::iter::once(frame), bounds)?, natural))
}

/// An SVG drawn sharp at up to [`SVG_SIDE`] pixels on its longest side,
/// or within `bounds` at up to twice its own size; its own size is the
/// size its document gives.
fn decode_svg(
    bytes: &[u8],
    bounds: Option<Size>,
    svg: &gpui::SvgRenderer,
) -> Option<(Arc<RenderImage>, Size)> {
    let parsed = svg.parse_svg(bytes).ok()?;
    // GPUI draws a scale factor's SVG at twice it.
    let probe = svg.render_parsed(&parsed, 0.5).ok()?;
    let at = probe.size(0);
    let natural = (at.width.0.max(1) as u32, at.height.0.max(1) as u32);
    let longest = natural.0.max(natural.1) as f32;
    // Within bounds, at most twice its own size: sharp on a high density
    // display, and no larger than the document asks to be shown.
    let scale = match bounds {
        Some((w, h)) => (w.max(h) as f32 / longest).min(2.),
        None => SVG_SIDE / longest,
    };
    let image = match scale.min(SVG_SIDE / longest) {
        k if (k - 1.).abs() < 0.01 => probe,
        k => {
            let drawn = svg.render_parsed(&parsed, k / 2.).ok()?;
            match bounds {
                // Within the bounds on both sides, as other images are.
                Some(bounds) => super::downsample(drawn, bounds)?,
                None => drawn,
            }
        }
    };
    Some((image, natural))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::svg_draw::naming_files::renderer as svg;

    #[test]
    fn only_local_paths_resolve() {
        let root = Path::new(if cfg!(windows) {
            "C:/repo/sub"
        } else {
            "/repo/sub"
        });
        let cwd = Some(root);
        assert_eq!(resolve("a%20b.png", cwd).unwrap(), root.join("a b.png"));
        let absolute = if cfg!(windows) {
            r"C:\tmp\a.png"
        } else {
            "/tmp/a.png"
        };
        assert_eq!(resolve(absolute, None).unwrap(), Path::new(absolute));
        assert!(resolve("a.png", None).is_none());
        for src in [
            "https://example.org/a.png",
            "//host/a.png",
            "data:image/png,abc",
            "file://host/a.png",
            "%2F%2Fhost/a",
            r"\\host\share\a.png",
            r"\\?\C:\a.png",
            "C:a.png",
            "C:/a.png:stream",
            "a%00b",
        ] {
            assert!(resolve(src, cwd).is_none(), "{src}");
        }
    }

    /// A probe reads the size the whole file reads as, or none where the
    /// read would give nothing.
    #[test]
    fn probes_read_the_size_from_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        assert_eq!(probe(&path), None);
        image::RgbImage::new(2400, 4).save(&path).unwrap();
        assert_eq!(probe(&path), Some((2400, 4)));
        assert_eq!(
            probe(&path),
            read(&path, Some(BOUNDS), &svg()).map(|d| d.natural)
        );
        image::RgbaImage::new(16385, 1).save(&path).unwrap();
        assert_eq!(probe(&path), None);
        std::fs::write(&path, "broken").unwrap();
        assert_eq!(probe(&path), None);
        assert_eq!(probe(dir.path()), None);
    }

    #[test]
    fn previews_bound_reads_and_decode_to_bgra() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.png");
        assert!(read(dir.path(), Some(BOUNDS), &svg()).is_none());
        assert!(read(&path, Some(BOUNDS), &svg()).is_none());
        std::fs::write(&path, "broken").unwrap();
        assert!(read(&path, Some(BOUNDS), &svg()).is_none());
        image::RgbaImage::new(16385, 1).save(&path).unwrap();
        assert!(read(&path, Some(BOUNDS), &svg()).is_none());
        image::RgbaImage::from_pixel(2560, 20, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .unwrap();
        let Decoded {
            image: bitmap,
            natural,
            ..
        } = read(&path, Some(BOUNDS), &svg()).unwrap();
        assert_eq!(bitmap.size(0), gpui::size(1280.into(), 10.into()));
        assert_eq!(&bitmap.as_bytes(0).unwrap()[..4], &[3, 2, 1, 255]);
        assert_eq!(natural, (2560, 20));
        // The viewer's read keeps every pixel, under the same limits.
        let Decoded {
            image: original,
            natural,
            ..
        } = read(&path, None, &svg()).unwrap();
        assert_eq!(original.size(0), gpui::size(2560.into(), 20.into()));
        assert_eq!(&original.as_bytes(0).unwrap()[..4], &[3, 2, 1, 255]);
        assert_eq!(natural, (2560, 20));
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        assert!(read(&path, Some(BOUNDS), &svg()).is_none());
    }

    #[test]
    fn svgs_and_gifs_read_at_their_own_size() {
        let svg_doc = br#"<?xml version="1.0"?>
<!-- a comment -->
<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60">
<rect width="60" height="60" fill="red"/></svg>"#;
        assert!(is_svg(svg_doc));
        assert!(!is_svg(b"<html><svg/></html>"));
        assert!(!is_svg(b"\x89PNG"));
        let read = read_bytes(svg_doc.to_vec(), None, &svg()).unwrap();
        assert_eq!(read.natural, (120, 60));
        // Drawn sharp, far past its own size.
        assert_eq!(read.image.size(0).width.0, SVG_SIDE as i32);
        assert!(read.translucent);
        let bounded = read_bytes(svg_doc.to_vec(), Some((60, 60)), &svg()).unwrap();
        assert_eq!(bounded.image.size(0), gpui::size(60.into(), 30.into()));

        let mut gif = Vec::new();
        image::codecs::gif::GifEncoder::new(&mut gif)
            .encode_frames([image::Frame::new(image::RgbaImage::from_pixel(
                7,
                5,
                image::Rgba([200, 0, 0, 255]),
            ))])
            .unwrap();
        let read = read_bytes(gif, None, &svg()).unwrap();
        assert_eq!(read.natural, (7, 5));
        assert_eq!(&read.image.as_bytes(0).unwrap()[..4], &[0, 0, 200, 255]);
    }

    #[test]
    fn an_svg_shows_the_pictures_it_holds_and_opens_no_file() {
        use crate::svg_draw::naming_files::{SHOWN, drawing, shown};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drawing.svg");
        std::fs::write(&path, drawing(dir.path())).unwrap();
        for bounds in [Some(BOUNDS), None] {
            let read = read(&path, bounds, &svg()).unwrap();
            assert_eq!(shown(&read.image), SHOWN, "{bounds:?}");
        }
    }
}
