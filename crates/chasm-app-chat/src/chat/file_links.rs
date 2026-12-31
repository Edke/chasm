//! Transcript citations open in the changes panel, except those without a
//! line number of HTML documents, which open in the system's browser, and
//! of images, which open in the chat's image viewer.
//!
//! Source citations resolve against the session worktree's file index:
//! tracked files and untracked files that aren't ignored. The index is
//! read off the main thread and kept, so checking a citation is a lookup.
//! In Home and folder projects the probe checks just the paths cited,
//! leaving recursive listings to the composer's file search.
//! Explicit HTML and Markdown links can also open unindexed documents,
//! written as relative or absolute paths or `file://` URLs: HTML in the
//! browser at its fragment, Markdown rendered in the file viewer. A `#L42`
//! fragment or `:42` suffix cites the source instead.
//! Links and citations naming an image file, as a path or a `file://` URL,
//! open it in the chat's image viewer.
//! An explicit link or image naming a local video, as a path or a
//! `file://` URL, shows the video's card under its paragraph; it, a
//! citation and a mention of a video play it in the system's default app.
//! An explicit link to any other existing local file, optionally with a
//! line, opens it in the changes panel's file viewer, wherever it is
//! ([`ViewFile`]), a script too, as viewing only reads it; directories and
//! app bundles are revealed.
//! A right-click on a link to a local file opens the file's menu
//! ([`FileMenuRequested`]), which copies its path or opens it.
//! A sent prompt's mention of a file or folder opens as a link to it
//! does ([`mention_actions`]).
//! Inline code naming an existing regular file outside the index, such as
//! an ignored file, `~/Desktop/shot.png` or `/tmp/out/report.md`, links it
//! as an explicit link to it does: an absolute path, one under the home
//! directory, or a relative one under the session directory, then the
//! worktree root, optionally with a `:line`. The shared
//! [`PathProbe`](super::path_probe::PathProbe) checks such paths off the
//! main thread, so one shows plain until its check finds a file, and the
//! chat draws again then. Citations in the index take precedence.
//! What cites no file may be a commit's hash ([`super::commit_links`]).
//!
//! In a chat on a server all of these name the server's files, which
//! chasmd there tells of and gives ([`crate::server_files`]). They open in
//! the image viewer or the file viewer, HTML as its source, and never the
//! file of this machine at the same path.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use chasm_markup_view::{ExplicitLink, FileLinks, LinkCard, MarkupStyle};
use chasm_protocol::{FileFact, WorktreeRef};
use chasm_ui::inline_text::{Link, LinkAction, LinkMenu};
use gpui::{Context, SharedString, WeakEntity, Window};
use markup::file_links;

use super::ChatView;
use super::attachments::video;
use super::commit_links::CommitProbe;
use super::facts::Place;
use super::path_probe::{PathProbe, Probe};
use crate::file_actions::{FileMenuRequested, FileTarget};
use crate::files::FileIndex;
use crate::hosts::HostId;
use crate::server_files::{For, ServerFiles, Want};
use crate::style;

/// The chat asks its host to show the file at `path` in `worktree`, at
/// `line`.
pub struct OpenFile {
    pub worktree: WorktreeRef,
    /// Relative to the worktree, `/`-separated.
    pub path: String,
    /// Counted from 1.
    pub line: Option<u32>,
}

impl gpui::EventEmitter<OpenFile> for ChatView {}

/// The chat asks its host to show the file at `path` on the machine the
/// chat runs on, which may be outside the worktree, read-only at `line`.
pub struct ViewFile {
    /// The chat's worktree, which a file inside opens in as cited.
    pub worktree: Option<WorktreeRef>,
    pub path: PathBuf,
    /// Counted from 1.
    pub line: Option<u32>,
}

impl gpui::EventEmitter<ViewFile> for ChatView {}

/// The chat asks its host to open the local file at `path` in the editor
/// at `line`: a link to it was clicked with [`EDIT_CLICK`].
pub struct EditFile {
    /// The chat's worktree, which a terminal editor opens in.
    pub worktree: Option<WorktreeRef>,
    pub path: PathBuf,
    /// Counted from 1.
    pub line: Option<u32>,
}

impl gpui::EventEmitter<EditFile> for ChatView {}

/// The chat asks its host to open this address, which names its server
/// itself.
pub struct OpenServerPage(pub String);

impl gpui::EventEmitter<OpenServerPage> for ChatView {}

/// A link to a web page on the server `chat` runs on.
fn server_page(url: &str, chat: WeakEntity<ChatView>) -> Link {
    let tip = SharedString::from(url.to_owned());
    let page = url.to_owned();
    Link::Action(Rc::new(LinkAction {
        shift: false,
        target: tip.clone(),
        open: Box::new(move |_, cx| {
            chat.update(cx, |_, cx| cx.emit(OpenServerPage(page.clone())))
                .ok();
        }),
        tooltip: Box::new(move |_, cx| {
            crate::tooltip::text(format!("Open {tip} on the server"), cx)
        }),
        menu: None,
    }))
}

/// The click on a file link that opens it in the editor.
pub const EDIT_CLICK: &str = chasm_editor::by_platform!("⌘-click", "Ctrl-click");

/// A file link's tooltip: where it goes, and how to edit it.
fn edit_tip(shown: &SharedString) -> SharedString {
    format!("{shown}\n{EDIT_CLICK} to open in the editor").into()
}

/// How a chat's mention of the local file or folder at `path` opens on a
/// click, as an explicit link to it does, and its menu on a right-click.
pub(super) fn mention_actions(
    path: PathBuf,
    chat: WeakEntity<ChatView>,
) -> (chasm_ui::inline_text::OpenLink, LinkMenu) {
    let target: SharedString = path.display().to_string().into();
    let link = if video::is_video_path(&path) {
        video_link(target, path.clone(), None)
    } else if is_image(&path) {
        image_link(target, path.clone(), None, chat.clone())
    } else if is_document(&path) {
        document_link(target, path.clone(), None, None, Some(chat.clone()))
    } else {
        file_link(target, path.clone(), None, Some(chat.clone()))
    };
    let open: chasm_ui::inline_text::OpenLink = match link {
        Link::Action(action) => Box::new(move |window, cx| (action.open)(window, cx)),
        Link::Url(_) => Box::new(|_, _| {}),
    };
    (open, file_menu(chat, vec![path], None))
}

/// [`mention_actions`], of a path on the chat's server.
pub(super) fn server_mention_actions(
    path: PathBuf,
    chat: WeakEntity<ChatView>,
) -> (chasm_ui::inline_text::OpenLink, LinkMenu) {
    let target: SharedString = path.display().to_string().into();
    let open: chasm_ui::inline_text::OpenLink =
        match server_link(target, vec![path.clone()], None, chat.clone()) {
            Link::Action(action) => Box::new(move |window, cx| (action.open)(window, cx)),
            Link::Url(_) => Box::new(|_, _| {}),
        };
    (open, file_menu(chat, vec![path], None))
}

/// A link to the first of `paths` that is a file on `chat`'s server, at
/// `line`.
pub(super) fn server_link(
    target: SharedString,
    paths: Vec<PathBuf>,
    line: Option<u32>,
    chat: WeakEntity<ChatView>,
) -> Link {
    let shown = paths
        .first()
        .map_or(String::new(), |p| p.display().to_string());
    let shown = match line {
        Some(line) => format!("{shown}:{line}"),
        None => shown,
    };
    let tip = edit_tip(&shown.into());
    let menu = file_menu(chat.clone(), paths.clone(), line);
    Link::Action(Rc::new(LinkAction {
        shift: false,
        target,
        open: Box::new(move |window, cx| {
            let edit = edit_click(window, cx);
            let paths = paths.clone();
            chat.update(cx, |chat, cx| {
                chat.open_server_file(paths, line, edit, window, cx)
            })
            .ok();
        }),
        tooltip: Box::new(move |_, cx| crate::tooltip::text(tip.clone(), cx)),
        menu: Some(menu),
    }))
}

/// Links explicit Markdown link targets to files of `chat`'s server. What
/// is there is asked when one is clicked.
fn server_document_links(
    workspace: Option<(PathBuf, String)>,
    chat: WeakEntity<ChatView>,
) -> ExplicitLink {
    Rc::new(move |target| {
        // `mailto:` and such, but not `main.rs:42`.
        let scheme = target.split_once(':').is_some_and(|(scheme, rest)| {
            !scheme.contains('/')
                && !scheme.eq_ignore_ascii_case("file")
                && !rest.starts_with(|c: char| c.is_ascii_digit())
        });
        if scheme || target.starts_with('#') {
            return None;
        }
        let home = |path: &str| {
            let path = file_links::percent_decode(path).unwrap_or_else(|| path.to_owned());
            crate::paths::is_tilded(&path).then(|| (PathBuf::from(path), None))
        };
        let document = document_target(target)
            .and_then(|(path, _)| home(&path).or_else(|| locate(&path, workspace.as_ref())))
            .filter(|(path, _)| is_document(path) || is_image(path))
            .map(|(path, fallback)| (path, fallback, None));
        let below_home = || {
            let cite = file_links::parse(target.strip_prefix("~/")?, false)?;
            let path = Path::new(crate::paths::SERVER_HOME).join(cite.path);
            Some((path, None, cite.line))
        };
        let (path, fallback, line) =
            (document.or_else(below_home)).or_else(|| linked_file(target, workspace.as_ref()))?;
        let paths = std::iter::once(path).chain(fallback).collect();
        Some(server_link(
            target.to_owned().into(),
            paths,
            line,
            chat.clone(),
        ))
    })
}

/// Whether `path` names a document a link opens as one: HTML in the
/// browser, Markdown rendered.
pub(crate) fn is_document(path: &Path) -> bool {
    is_html(path)
        || path.extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
        })
}

/// Whether the click opening a link asks for the editor.
fn edit_click(window: &gpui::Window, cx: &gpui::App) -> bool {
    window.modifiers().secondary(cx)
}

/// Asks the host of `chat` for the menu of the file a link names at the
/// right-click: the first of `paths` that is there, else the first, to
/// open at `line`.
fn file_menu(chat: WeakEntity<ChatView>, paths: Vec<PathBuf>, line: Option<u32>) -> LinkMenu {
    Box::new(move |at, _, cx| {
        let is_remote = chat
            .read_with(cx, |chat, cx| chat.is_remote(cx))
            .unwrap_or(false);
        let path = if is_remote {
            paths.first()
        } else {
            paths.iter().find(|p| p.exists()).or(paths.first())
        };
        let Some(path) = path.cloned() else {
            return;
        };
        chat.update(cx, |chat, cx| {
            let root = chat.worktree().map(|w| w.path);
            let host = chat.host_id(cx);
            let file = FileTarget::linked_on(host, root.as_deref(), &path, line);
            cx.emit(FileMenuRequested { file, at });
        })
        .ok();
    })
}

#[derive(PartialEq)]
pub(super) struct LinkContext {
    workspace: (PathBuf, String),
    cwd: PathBuf,
    /// A folder can become a checkout at the same path.
    folder: bool,
    /// Address of the file listing held by the citation resolver.
    listing: Option<usize>,
    /// Whether its commands offer to run.
    runs: bool,
}

/// Links explicit Markdown link targets to local documents and, given the
/// `chat` whose viewer shows them, to local images.
pub(crate) fn local_document_links(
    workspace: Option<(PathBuf, String)>,
    chat: Option<WeakEntity<ChatView>>,
) -> ExplicitLink {
    Rc::new(move |target| local_document_link(target, workspace.as_ref(), chat.as_ref()))
}

fn local_document_link(
    target: &str,
    workspace: Option<&(PathBuf, String)>,
    chat: Option<&WeakEntity<ChatView>>,
) -> Option<Link> {
    if let Some(path) = local_video(target, workspace) {
        return Some(video_link(target.to_owned().into(), path, chat.cloned()));
    }
    if let Some((path, fallback)) = image_target(target, workspace) {
        return Some(image_link(
            target.to_owned().into(),
            path,
            fallback,
            chat?.clone(),
        ));
    }
    if let Some((path, fragment)) = document_target(target)
        && let Some((path, fallback)) = locate(&path, workspace)
        && is_document(&path)
    {
        return Some(document_link(
            target.to_owned().into(),
            path,
            fallback,
            fragment.map(str::to_owned),
            chat.cloned(),
        ));
    }
    let (path, fallback, line) = linked_file(target, workspace)?;
    let path = std::iter::once(path).chain(fallback).find(|p| p.exists())?;
    Some(file_link(
        target.to_owned().into(),
        path,
        line,
        chat.cloned(),
    ))
}

/// Where the local file a link's `target` names would be, as [`locate`]
/// finds it, and the line it cites: a path or a `file://` URL, optionally
/// with a line, or a path with spaces written in angle brackets.
fn linked_file(
    target: &str,
    workspace: Option<&(PathBuf, String)>,
) -> Option<(PathBuf, Option<PathBuf>, Option<u32>)> {
    let (path, line) = match file_links::parse(target, false) {
        Some(cite) => (cite.path, cite.line),
        None => (document_target(target)?.0, None),
    };
    let (path, fallback) = locate(&path, workspace)?;
    Some((path, fallback, line))
}

/// Extensions of the image files the chat's viewer reads.
const IMAGE_EXTENSIONS: [&str; 9] = [
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "svg",
];

pub fn is_image(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| IMAGE_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

/// Whether `text` may name an image file: somewhere it has an image
/// file's extension after a dot.
pub(super) fn may_name_image(text: &str) -> bool {
    text.match_indices('.').any(|(at, _)| {
        let rest = text.as_bytes()[at + 1..].iter();
        let ext: Vec<u8> = rest
            .take_while(|b| b.is_ascii_alphanumeric())
            .copied()
            .collect();
        IMAGE_EXTENSIONS
            .iter()
            .any(|e| e.as_bytes().eq_ignore_ascii_case(&ext))
    })
}

/// Where the image file a link's `target` names would be, written as a
/// path or a `file://` URL, which the chat's image viewer opens.
fn image_target(
    target: &str,
    workspace: Option<&(PathBuf, String)>,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let (path, _) = document_target(target)?;
    let (path, fallback) = locate(&path, workspace)?;
    is_image(&path).then_some((path, fallback))
}

/// Cards for the local videos explicit links and images name in `chat`,
/// whose links play them.
pub(crate) fn local_video_cards(
    workspace: Option<(PathBuf, String)>,
    chat: WeakEntity<ChatView>,
) -> LinkCard {
    Rc::new(move |target, text, body| {
        let path = local_video(target, workspace.as_ref())?;
        let card = video::local::card(path.clone(), text, chat.clone(), body? / 2);
        let link = video_link(target.to_owned().into(), path, Some(chat.clone()));
        Some((card, link))
    })
}

/// The video a link's `target` names, if it is a regular file Chasm can
/// read and that isn't marked executable.
fn local_video(target: &str, workspace: Option<&(PathBuf, String)>) -> Option<PathBuf> {
    let (path, fallback, _) = linked_file(target, workspace)?;
    if !video::is_video_path(&path) {
        return None;
    }
    std::iter::once(path)
        .chain(fallback)
        .find(|p| video::is_plain_file(p) && readable(p))
}

/// Whether this process may read the file at `path`.
#[cfg(windows)]
fn readable(path: &Path) -> bool {
    std::fs::File::open(path).is_ok()
}

#[cfg(unix)]
fn readable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    unsafe { libc::access(path.as_ptr(), libc::R_OK) == 0 }
}

/// Plays the video at `path` in the system's default app, with the file's
/// menu on a right-click given the `chat` whose host shows it.
fn video_link(target: SharedString, path: PathBuf, chat: Option<WeakEntity<ChatView>>) -> Link {
    let tip: SharedString = path.display().to_string().into();
    let menu = chat.map(|chat| file_menu(chat, vec![path.clone()], None));
    Link::Action(Rc::new(LinkAction {
        shift: false,
        target,
        open: Box::new(move |_, cx| video::open(&path, cx)),
        tooltip: Box::new(move |_, cx| crate::tooltip::text(tip.clone(), cx)),
        menu,
    }))
}

#[cfg(windows)]
use markup::file_links::local_drive_path;

/// Where the file a link's `target` names would be: an absolute path,
/// decoded, then as written; or a relative one under the session directory
/// of `workspace`, then under its root.
fn locate(
    target: &str,
    workspace: Option<&(PathBuf, String)>,
) -> Option<(PathBuf, Option<PathBuf>)> {
    if target.starts_with("//") {
        return None;
    }
    if Path::new(target).is_absolute() {
        #[cfg(windows)]
        local_drive_path(target)?;
        return Some(match file_links::percent_decode(target) {
            Some(decoded) if decoded != target => {
                #[cfg(windows)]
                local_drive_path(&decoded)?;
                (decoded.into(), Some(target.into()))
            }
            _ => (target.into(), None),
        });
    }
    let (root, inside) = workspace?;
    if !root.is_absolute() {
        return None;
    }
    let path = file_links::relative_link_path(target)?;
    // As for citations, try the session directory before the worktree root.
    Some((
        root.join(inside).join(&path),
        (!inside.is_empty()).then(|| root.join(path)),
    ))
}

/// The document a link's `target` names, as [`locate`] takes it, and the
/// fragment to open it at: a `file://` URL's decoded path, or the target
/// without its fragment. None for a fragment or suffix naming a line,
/// which cites the document's source.
fn document_target(target: &str) -> Option<(String, Option<&str>)> {
    if file_links::parse(target, false).is_some_and(|cite| cite.line.is_some()) {
        return None;
    }
    let (path, fragment) = match target.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment).filter(|f| !f.is_empty())),
        None => (target, None),
    };
    let path = match path.strip_prefix("file://") {
        Some(rest) => {
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            if !rest.starts_with('/') {
                return None;
            }
            let decoded = file_links::percent_decode(rest)?;
            #[cfg(windows)]
            let decoded = local_drive_path(&decoded)?.to_owned();
            decoded
        }
        None => path.to_owned(),
    };
    Some((path, fragment))
}

pub fn is_html(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

/// Opens a document: Markdown in the viewer of `chat`'s host, HTML or
/// without a chat in the system's default app at `fragment`, which for
/// HTML is the browser; or with [`EDIT_CLICK`] in the editor of `chat`'s
/// host. The default app never gets an executable: it shows in the viewer,
/// or without a chat is revealed.
fn document_link(
    target: SharedString,
    path: PathBuf,
    fallback: Option<PathBuf>,
    fragment: Option<String>,
    chat: Option<WeakEntity<ChatView>>,
) -> Link {
    let tip = match chat {
        Some(_) => edit_tip(&target),
        None => target.clone(),
    };
    let menu = chat.clone().map(|chat| {
        let paths = std::iter::once(path.clone()).chain(fallback.clone());
        file_menu(chat, paths.collect(), None)
    });
    Link::Action(Rc::new(LinkAction {
        shift: false,
        target,
        open: Box::new(move |window, cx| {
            let Some(path) = std::iter::once(&path)
                .chain(&fallback)
                .find(|p| p.is_file())
            else {
                return;
            };
            match &chat {
                Some(chat) if edit_click(window, cx) => {
                    let path = path.clone();
                    chat.update(cx, |chat, cx| {
                        cx.emit(EditFile {
                            worktree: chat.worktree(),
                            path,
                            line: None,
                        })
                    })
                    .ok();
                }
                // Markdown shows rendered in the viewer, and HTML marked
                // executable as its source.
                Some(chat) if !is_html(path) || !video::is_plain_file(path) => {
                    let path = path.clone();
                    chat.update(cx, |chat, cx| {
                        cx.emit(ViewFile {
                            worktree: chat.worktree(),
                            path,
                            line: None,
                        })
                    })
                    .ok();
                }
                _ if !video::is_plain_file(path) => crate::desktop::reveal(path, cx),
                _ => {
                    if let Ok(mut url) = url::Url::from_file_path(path) {
                        url.set_fragment(fragment.as_deref());
                        crate::desktop::open_url(url.as_str(), cx);
                    }
                }
            }
        }),
        tooltip: Box::new(move |_, cx| crate::tooltip::text(tip.clone(), cx)),
        menu,
    }))
}

/// Opens the image in `chat`'s viewer. A file the viewer can't read, such
/// as one that isn't really an image or is too large, opens in the file
/// viewer of `chat`'s host as other files do. It never launches it.
fn image_link(
    target: SharedString,
    path: PathBuf,
    fallback: Option<PathBuf>,
    chat: WeakEntity<ChatView>,
) -> Link {
    let paths = std::iter::once(path.clone()).chain(fallback.clone());
    let menu = file_menu(chat.clone(), paths.collect(), None);
    Link::Action(Rc::new(LinkAction {
        shift: false,
        target: target.clone(),
        open: Box::new(move |window, cx| {
            let Some(path) = std::iter::once(&path)
                .chain(&fallback)
                .find(|p| p.is_file())
                .cloned()
            else {
                return;
            };
            let agent = chat
                .read_with(cx, |chat, _| chat.clicked_subagent())
                .ok()
                .flatten();
            let read = super::attachments::images::local::original(path.clone(), cx);
            let chat = chat.clone();
            window
                .spawn(cx, async move |cx| {
                    let image = read.await;
                    cx.update(|window, cx| match image {
                        Some(image) => {
                            let _ = chat.update(cx, |chat, cx| {
                                chat.open_local_image_in(agent, path, image, window, cx);
                            });
                        }
                        None if viewable(&path) == Some(true) => {
                            let _ = chat.update(cx, |chat, cx| {
                                cx.emit(ViewFile {
                                    worktree: chat.worktree(),
                                    path,
                                    line: None,
                                });
                            });
                        }
                        None => crate::desktop::reveal(&path, cx),
                    })
                    .ok();
                })
                .detach();
        }),
        tooltip: Box::new(move |_, cx| crate::tooltip::text(target.clone(), cx)),
        menu: Some(menu),
    }))
}

/// Extensions of plain text files the system's default app may open: data
/// and logs, never source a default app might run.
const TEXT_EXTENSIONS: [&str; 22] = [
    "txt", "text", "log", "out", "err", "json", "jsonl", "ndjson", "csv", "tsv", "xml", "yaml",
    "yml", "toml", "ini", "cfg", "conf", "diff", "patch", "rst", "md", "markdown",
];

/// Extensions of documents and media the system's default app may open to
/// show: nothing that runs, installs, mounts or unpacks itself.
const DOCUMENT_EXTENSIONS: [&str; 41] = [
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "ico", "svg", "heic", "heif",
    "avif", "pdf", "mp4", "mov", "m4v", "webm", "mkv", "avi", "mpg", "mpeg", "mp3", "m4a", "wav",
    "flac", "aac", "ogg", "opus", "rtf", "epub", "docx", "xlsx", "pptx", "odt", "ods", "odp",
    "key", "pages", "numbers", "psd",
];

/// Opens any other local file at `path`: a regular file, executable or
/// not, in `chat`'s host's viewer at `line`, anything else revealed.
/// Without a chat, plain text that isn't executable opens in the system's
/// default app, which can't be asked to go to the line. It never launches
/// an executable or an app bundle.
fn file_link(
    target: SharedString,
    path: PathBuf,
    line: Option<u32>,
    chat: Option<WeakEntity<ChatView>>,
) -> Link {
    let shown: SharedString = match line {
        Some(line) => format!("{}:{line}", path.display()).into(),
        None => path.display().to_string().into(),
    };
    let tip = match chat {
        Some(_) => edit_tip(&shown),
        None => shown,
    };
    let menu = (chat.clone()).map(|chat| file_menu(chat, vec![path.clone()], line));
    Link::Action(Rc::new(LinkAction {
        shift: false,
        target,
        open: Box::new(move |window, cx| {
            let Some(viewable) = viewable(&path) else {
                return;
            };
            let edit = edit_click(window, cx);
            match &chat {
                _ if !viewable => crate::desktop::reveal(&path, cx),
                Some(chat) if edit => {
                    let path = path.clone();
                    chat.update(cx, |chat, cx| {
                        cx.emit(EditFile {
                            worktree: chat.worktree(),
                            path,
                            line,
                        })
                    })
                    .ok();
                }
                Some(chat) => {
                    let path = path.clone();
                    chat.update(cx, |chat, cx| {
                        let worktree = chat.worktree();
                        cx.emit(ViewFile {
                            worktree,
                            path,
                            line,
                        })
                    })
                    .ok();
                }
                None if opens_externally(&path).is_some() => open_externally(&path, cx),
                None => crate::desktop::reveal(&path, cx),
            }
        }),
        tooltip: Box::new(move |_, cx| crate::tooltip::text(tip.clone(), cx)),
        menu,
    }))
}

/// Whether the file at `path` may be read for the viewer, if it exists.
fn viewable(path: &Path) -> Option<bool> {
    let meta = std::fs::metadata(path).ok()?;
    Some(crate::open_in::viewable_file(path, &meta))
}

/// What opens the file at `path` outside chasm, as a menu names it, if
/// anything may: the browser for an HTML document, the system's default
/// app for plain text, a document or media. An executable never opens.
pub fn opens_externally(path: &Path) -> Option<&'static str> {
    let has = |exts: &[&str]| {
        path.extension()
            .is_some_and(|ext| exts.iter().any(|e| ext.eq_ignore_ascii_case(e)))
    };
    let label = if has(&["html", "htm"]) {
        "Open in browser"
    } else if has(&TEXT_EXTENSIONS) || has(&DOCUMENT_EXTENSIONS) {
        "Open in the default app"
    } else {
        return None;
    };
    video::is_plain_file(path).then_some(label)
}

/// Opens the file at `path` as [`opens_externally`] says, if it may.
pub fn open_externally(path: &Path, cx: &mut gpui::App) {
    if opens_externally(path).is_some()
        && let Ok(url) = url::Url::from_file_path(path)
    {
        crate::desktop::open_url(url.as_str(), cx);
    }
}

impl ChatView {
    /// Opens the first of `paths` that is a file on the chat's server, or
    /// else the first, for the viewer to say why it can't: an image in the
    /// chat's viewer, any other at `line` in the viewer of the chat's host,
    /// or with `edit` in its editor.
    pub(super) fn open_server_file(
        &mut self,
        mut paths: Vec<PathBuf>,
        line: Option<u32>,
        edit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = self.host_id(cx);
        let agent = self.clicked_subagent();
        let files = ServerFiles::global(cx);
        self.opening = Some(cx.spawn_in(window, async move |this, cx| {
            let mut file = 0;
            if paths.len() > 1 {
                let named = paths.iter().map(|p| p.to_string_lossy().into_owned());
                let named = named.collect();
                let facts = files.update(cx, |files, cx| files.facts(&host, named, cx));
                if let Ok(facts) = facts.await {
                    let is_file = |fact: &FileFact| matches!(fact, FileFact::File { .. });
                    file = facts.iter().position(is_file).unwrap_or(0);
                }
            }
            if file >= paths.len() {
                return;
            }
            let path = paths.swap_remove(file);
            if !edit && line.is_none() && is_image(&path) {
                let there = path.to_string_lossy().into_owned();
                let copy = files.update(cx, |files, cx| {
                    files.fetch(&host, &there, Want::Whole, For::Opening, cx)
                });
                if let Ok(copy) = copy.await {
                    let copy = copy.path;
                    let read = cx.update(|_, cx| {
                        super::attachments::images::local::original(copy.clone(), cx)
                    });
                    if let Ok(read) = read
                        && let Some(image) = read.await
                    {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.open_local_image_in(agent, copy, image, window, cx)
                        });
                        return;
                    }
                }
            }
            let _ = this.update(cx, |this, cx| {
                let worktree = this.worktree();
                match edit {
                    true => cx.emit(EditFile {
                        worktree,
                        path,
                        line,
                    }),
                    false => cx.emit(ViewFile {
                        worktree,
                        path,
                        line,
                    }),
                }
            });
        }));
    }

    /// The image files the viewer opens from `span`, each as the paths to
    /// try in turn: the image it draws, then a PNG or JPEG its link names,
    /// or, in a reply, the images its inline code or words cite.
    pub(super) fn span_images(&self, span: &markup::Span, reply: bool) -> Vec<Vec<PathBuf>> {
        let key = self.links_for.as_ref();
        let drawn = (span.image.as_deref()).and_then(|src| {
            super::attachments::images::local::resolve(src, key.map(|k| k.cwd.as_path()))
        });
        let linked = (span.link.as_deref())
            .filter(|link| span.image.as_deref() != Some(*link))
            .and_then(|link| image_target(link, key.map(|k| &k.workspace)));
        let drawn = drawn.map(|path| vec![path]);
        let linked = linked.map(|(path, fallback)| std::iter::once(path).chain(fallback).collect());
        let cited: Vec<PathBuf> = (self.cited_images.as_ref())
            .filter(|_| reply && span.link.is_none() && span.image.is_none())
            .map(|cited| match span.style.code {
                true => cited(&span.text, false).into_iter().collect(),
                false => (file_links::candidates(&span.text).into_iter())
                    .filter_map(|range| cited(&span.text[range], true))
                    .collect(),
            })
            .unwrap_or_default();
        (drawn.into_iter().chain(linked))
            .chain(cited.into_iter().map(|path| vec![path]))
            .collect()
    }

    /// Has `links` open the web links the chat draws. Set before the chat
    /// first draws.
    pub fn set_web_links(&mut self, links: ExplicitLink) {
        self.web_links = Some(links);
    }

    /// The worktree the chat's session is in.
    pub(super) fn worktree(&self) -> Option<WorktreeRef> {
        (self.facts.as_ref())
            .and_then(|f| f.worktree.as_ref())
            .map(|(w, _)| w.clone())
    }

    /// Makes the markup styles link the files and commits cited, files as the worktree's
    /// files are listed now, if that changed since they last did, or
    /// `restyle` asks for new styles anyway.
    pub(super) fn style_links(&mut self, restyle: bool, cx: &mut Context<Self>) -> bool {
        let server = self.is_remote(cx).then(|| self.host_id(cx));
        let worktree = self.facts.as_ref().and_then(|f| f.worktree.as_ref());
        let folder = matches!(
            self.facts.as_ref().and_then(|f| f.place),
            Some(Place::Home | Place::Folder)
        );
        let paths = worktree
            .filter(|_| !folder && server.is_none())
            .and_then(|(w, _)| {
                FileIndex::global(cx)
                    .update(cx, |index, cx| index.citations(Path::new(&w.path), cx))
            });
        let key = self
            .files_root()
            .zip(self.facts.as_ref())
            .map(|(workspace, facts)| LinkContext {
                cwd: PathBuf::from(&facts.cwd),
                workspace,
                folder,
                listing: paths.as_ref().map(|p| Arc::as_ptr(p) as usize),
                runs: self.can_run(),
            });
        if !restyle && key == self.links_for && self.markup.image.is_some() {
            return false;
        }
        self.links_for = key;
        let workspace = self.links_for.as_ref().map(|key| key.workspace.clone());
        let host = server.clone().unwrap_or(HostId::Local);
        // Paths in the worktree wait for its index, so they link as cited.
        let locator = (self.links_for.as_ref())
            .filter(|_| folder || server.is_some() || worktree.is_none() || paths.is_some())
            .map(|key| Locator {
                root: key.workspace.0.clone(),
                cwd: key.cwd.clone(),
                home: self.home(cx),
                host: host.clone(),
                probe: PathProbe::global(cx).read(cx).probe(),
            });
        let indexed = match (worktree, &workspace, paths) {
            // A server's files are asked about one by one, as cited.
            (Some((w, _)), Some((root, inside)), _) if server.is_some() => {
                let probe = PathProbe::global(cx).read(cx).probe();
                let (root, host) = (root.clone(), host.clone());
                Some(Index {
                    root: w.path.clone(),
                    inside: inside.clone(),
                    contains: Box::new(move |p| {
                        probe.is_file_on(&host, &root.join(p)) == Some(true)
                    }),
                })
            }
            (Some((w, _)), Some((root, inside)), _) if folder => {
                let probe = PathProbe::global(cx).read(cx).probe();
                let root = root.clone();
                Some(Index {
                    root: w.path.clone(),
                    inside: inside.clone(),
                    contains: Box::new(move |p| probe.listed(&root, p)),
                })
            }
            (Some((w, _)), Some((_, inside)), Some(paths)) => Some(Index {
                root: w.path.clone(),
                inside: inside.clone(),
                contains: Box::new(move |p| paths.contains(p)),
            }),
            _ => None,
        };
        let checkout = (worktree.filter(|_| !folder)).map(|(w, _)| (host.clone(), w.clone()));
        let worktree = indexed.as_ref().and(worktree).map(|(w, _)| w.clone());
        let cites = cites(indexed, locator);
        self.cited_images = (cites.clone()).map(|c| cited_images(c, worktree.clone()));
        let files = cites.map(|c| cited_links(c, server.is_some(), worktree, cx.weak_entity()));
        let links = match checkout {
            Some(checkout) => {
                let commits = CommitProbe::global(cx).read(cx).commits();
                let me = cx.weak_entity();
                Some(Rc::new(move |text: &str, plain: bool| {
                    (files.as_ref().and_then(|files| files(text, plain)))
                        .or_else(|| commits.link(text, plain, &checkout, &me))
                }) as FileLinks)
            }
            None => files,
        };
        let images = super::attachments::images::local::previews(
            host,
            self.links_for.as_ref().map(|k| k.cwd.clone()),
            cx.weak_entity(),
        );
        // A server's video doesn't come here to play.
        let cards =
            (server.is_none()).then(|| local_video_cards(workspace.clone(), cx.weak_entity()));
        let documents = match &server {
            Some(_) => server_document_links(workspace, cx.weak_entity()),
            None => local_document_links(workspace, Some(cx.weak_entity())),
        };
        let chat = cx.weak_entity();
        let url_link = server.is_some().then(|| -> chasm_markup_view::UrlLink {
            Rc::new(move |url| {
                if crate::remote_ports::own_port(url).is_some() {
                    return Some(server_page(url, chat.clone()));
                }
                (!crate::link_policy::is_local_only_url(url))
                    .then(|| Link::Url(url.to_owned().into()))
            })
        });
        let styled = |mut markup: MarkupStyle| {
            markup.file_links = links.clone();
            markup.link_card = cards.clone();
            markup.url_link = url_link.clone();
            markup.explicit_link = Some(documents.clone());
            markup.web_link = self.web_links.clone();
            markup.image = Some(images.clone());
            Rc::new(markup)
        };
        let tables = style::table_tools(self.tables.clone(), self.zoom);
        let reply = |mut markup: MarkupStyle| {
            markup.tables = Some(tables.clone());
            styled(markup)
        };
        // Not in `markup_plain`, which draws what may still change.
        self.markup = reply(MarkupStyle {
            code_run: self.code_run(cx),
            ..style::chat_markup(true, self.zoom)
        });
        self.markup_plain = reply(style::chat_markup(false, self.zoom));
        self.markup_plan = Rc::new(MarkupStyle {
            tables: Some(tables.clone()),
            file_links: links.clone(),
            link_card: cards.clone(),
            url_link: url_link.clone(),
            explicit_link: Some(documents.clone()),
            image: Some(images.clone()),
            ..style::chat_markup(true, self.zoom)
        });
        self.markup_thought = styled(style::thought_markup(true, self.zoom));
        self.markup_thought_plain = styled(style::thought_markup(false, self.zoom));
        let mut prompt = style::prompt_markup(self.zoom);
        prompt.tables = Some(style::table_tools(self.prompt_tables.clone(), self.zoom));
        prompt.image = Some(images);
        prompt.web_link = self.web_links.clone();
        prompt.url_link = url_link;
        self.markup_prompt = Rc::new(prompt);
        true
    }
}

/// Finds the regular files that inline code names outside the worktree's
/// index, as the probe has found them.
struct Locator {
    /// The worktree's root, or the session directory without one.
    root: PathBuf,
    cwd: PathBuf,
    home: Option<PathBuf>,
    /// Whose paths they are.
    host: HostId,
    probe: Probe,
}

impl Locator {
    /// The file `text` names and the line it cites, once the probe has
    /// found it is a regular file: `~/` for the home directory, an
    /// absolute path, or a relative one under the session directory, then
    /// the worktree root. A path needs a `/` or an extension.
    fn find(&self, text: &str) -> Option<(PathBuf, Option<u32>)> {
        if text.len() > 4096 {
            return None;
        }
        let (cite, base) = match text.strip_prefix("~/") {
            Some(rest) => (file_links::parse(rest, false)?, Some(self.home.as_ref()?)),
            None => (file_links::parse(text, true)?, None),
        };
        let path = Path::new(&cite.path);
        let tried: Vec<PathBuf> = match base {
            Some(home) => vec![home.join(path)],
            None if path.is_absolute() => vec![path.to_owned()],
            None if !self.root.is_absolute() => return None,
            None => {
                let (from_cwd, from_root) = (self.cwd.join(path), self.root.join(path));
                match from_cwd == from_root {
                    true => vec![from_root],
                    false => vec![from_cwd, from_root],
                }
            }
        };
        // Ask about every candidate at once; the first that is a file
        // wins once those before it are known not to be.
        let answers: Vec<_> = (tried.iter())
            .map(|p| self.probe.is_file_on(&self.host, p))
            .collect();
        let at = answers.iter().position(|file| *file != Some(false))?;
        (answers[at] == Some(true)).then(|| (tried[at].clone(), cite.line))
    }
}

/// What inline code or a word of plain text cites.
#[derive(Clone, Debug, PartialEq)]
enum Cite {
    /// A file in the worktree's index, relative to its root and
    /// `/`-separated.
    Indexed { path: String, line: Option<u32> },
    /// A regular file outside the index.
    Found { path: PathBuf, line: Option<u32> },
}

/// Finds what inline code or a word of plain text cites. Called with the
/// text and whether it is a word of plain text.
type Cites = Rc<dyn Fn(&str, bool) -> Option<Cite>>;

/// Resolves the image file that inline code or a word of plain text cites,
/// which the chat's image viewer shows when the citation is clicked.
pub(super) type CitedImages = Rc<dyn Fn(&str, bool) -> Option<PathBuf>>;

/// The worktree's files that citations resolve against.
struct Index {
    /// The worktree's root.
    root: String,
    /// The session directory, relative to the root.
    inside: String,
    /// Whether the index lists a path relative to the root.
    contains: Box<dyn Fn(&str) -> bool>,
}

/// Cites files in the worktree's `indexed` files, then, outside the
/// index, the regular files `locator` finds. Only inline code cites files
/// outside the index.
fn cites(indexed: Option<Index>, locator: Option<Locator>) -> Option<Cites> {
    if indexed.is_none() && locator.is_none() {
        return None;
    }
    Some(Rc::new(move |text: &str, plain: bool| {
        if let Some(index) = &indexed
            && let Some(cite) = file_links::parse(text, plain)
            && let Some(path) =
                file_links::resolve(&cite.path, &index.root, &index.inside, &index.contains)
        {
            let line = cite.line;
            return Some(Cite::Indexed { path, line });
        }
        // A link's target with a fragment or a `file://` URL goes on to the
        // explicit link resolver, which opens a document at its fragment.
        if plain || text.contains('#') || text.starts_with("file://") {
            return None;
        }
        let (path, line) = locator.as_ref()?.find(text)?;
        Some(Cite::Found { path, line })
    }))
}

/// The image file `cites` finds, which opens in the image viewer.
fn cited_images(cites: Cites, worktree: Option<WorktreeRef>) -> CitedImages {
    Rc::new(move |text: &str, plain: bool| {
        let path = match cites(text, plain)? {
            Cite::Indexed { path, line: None } => Path::new(&worktree.as_ref()?.path).join(path),
            Cite::Found { path, line: None } => path,
            _ => return None,
        };
        is_image(&path).then_some(path)
    })
}

/// Links what `cites` finds: a file in `worktree`'s index opens as cited,
/// one outside it as an explicit link to it does. One of a server's opens
/// from there.
fn cited_links(
    cites: Cites,
    on_server: bool,
    worktree: Option<WorktreeRef>,
    chat: WeakEntity<ChatView>,
) -> FileLinks {
    Rc::new(move |text: &str, plain: bool| match cites(text, plain)? {
        cite if on_server => {
            let (path, line) = match cite {
                Cite::Indexed { path, line } => {
                    (Path::new(&worktree.as_ref()?.path).join(path), line)
                }
                Cite::Found { path, line } => (path, line),
            };
            Some(server_link(
                text.to_owned().into(),
                vec![path],
                line,
                chat.clone(),
            ))
        }
        Cite::Indexed { path, line } => indexed_link(path, line, worktree.clone()?, &chat),
        Cite::Found { path, line } => {
            let target: SharedString = text.to_owned().into();
            Some(if video::is_video_path(&path) {
                video_link(target, path, Some(chat.clone()))
            } else if line.is_none() && is_image(&path) {
                image_link(target, path, None, chat.clone())
            } else if line.is_none() && is_document(&path) {
                document_link(target, path, None, None, Some(chat.clone()))
            } else {
                file_link(target, path, line, Some(chat.clone()))
            })
        }
    })
}

/// Links the file at `path` in `worktree`'s index, at `line`.
fn indexed_link(
    path: String,
    line: Option<u32>,
    worktree: WorktreeRef,
    me: &WeakEntity<ChatView>,
) -> Option<Link> {
    let absolute = Path::new(&worktree.path).join(&path);
    if video::is_video_path(Path::new(&path)) {
        return Some(video_link(path.into(), absolute, Some(me.clone())));
    }
    if line.is_none() && is_image(Path::new(&path)) {
        return Some(image_link(path.into(), absolute, None, me.clone()));
    }
    if line.is_none() && is_html(Path::new(&path)) {
        return Some(document_link(
            path.into(),
            absolute,
            None,
            None,
            Some(me.clone()),
        ));
    }
    let shown: SharedString = match line {
        Some(line) => format!("{path}:{line}").into(),
        None => path.clone().into(),
    };
    let menu = file_menu(me.clone(), vec![absolute], line);
    let me = me.clone();
    let tip = edit_tip(&shown);
    Some(Link::Action(Rc::new(LinkAction {
        shift: false,
        target: shown,
        open: Box::new(move |window, cx| {
            if edit_click(window, cx) {
                let edit = EditFile {
                    path: Path::new(&worktree.path).join(&path),
                    worktree: Some(worktree.clone()),
                    line,
                };
                me.update(cx, |_, cx| cx.emit(edit)).ok();
                return;
            }
            let open = OpenFile {
                worktree: worktree.clone(),
                path: path.clone(),
                line,
            };
            me.update(cx, |_, cx| cx.emit(open)).ok();
        }),
        tooltip: Box::new(move |_, cx| crate::tooltip::text(tip.clone(), cx)),
        menu: Some(menu),
    })))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{facts, mount_split};
    use super::*;
    use crate::chat::viewer::ImageHost as _;
    use chasm_protocol::ProjectId;
    use gpui::{Context, Modifiers, Render, TestAppContext, Window, point, px};

    struct Reply(markup::Document, Rc<MarkupStyle>);

    impl Render for Reply {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            chasm_markup_view::render(&self.0, &self.1, "reply", None)
        }
    }

    fn click_first(markdown: &str, style: Rc<MarkupStyle>, cx: &mut TestAppContext) {
        click_first_with(markdown, style, Modifiers::none(), cx);
    }

    fn click_first_with(
        markdown: &str,
        style: Rc<MarkupStyle>,
        modifiers: Modifiers,
        cx: &mut TestAppContext,
    ) {
        let (_, mut window) =
            cx.add_window_view(|_, _| Reply(markup::github::parse(markdown), style));
        let at = point(px(16.), px(8.));
        window.simulate_mouse_move(at, None, modifiers);
        window.simulate_click(at, modifiers);
    }

    // A native backslash before punctuation (such as the dot in .tmp)
    // is a Markdown escape, so write paths with forward slashes.
    fn markdown_path(path: &Path) -> String {
        path.display().to_string().replace('\\', "/")
    }

    #[gpui::test]
    fn folder_citations_check_only_named_paths_until_file_search(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cwd = root.join("sub");
        std::fs::create_dir_all(&cwd).unwrap();
        for path in [
            "sub/report.md",
            "report.md",
            "notes.txt",
            "sub/justfile",
            ".hidden",
        ] {
            std::fs::write(root.join(path), "").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&cwd, root.join("alias")).unwrap();
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        let chat = &chats[0];
        let links = chat.update(cx, |chat, cx| {
            let mut session = facts(chasm_model::Harness::Codex, cwd.display().to_string());
            session.place = Some(Place::Home);
            session.worktree = Some((
                WorktreeRef {
                    project: ProjectId("home".into()),
                    path: root.display().to_string(),
                },
                None,
            ));
            chat.facts = Some(session);
            chat.style_links(false, cx);
            chat.markup.file_links.clone().unwrap()
        });
        for (text, plain) in [
            ("report.md:4", true),
            ("notes.txt", true),
            ("justfile", false),
            (".hidden", true),
            ("alias/report.md", true),
            ("sub", false),
        ] {
            assert!(links(text, plain).is_none());
        }
        cx.run_until_parked_with_frame();
        let Some(Link::Action(link)) = links("report.md:4", true) else {
            panic!("missing citation");
        };
        assert_eq!(link.target.as_ref(), "sub/report.md:4");
        assert!(links("notes.txt", true).is_some());
        assert!(links("justfile", false).is_some());
        assert!(links(".hidden", true).is_none());
        assert!(links("alias/report.md", true).is_none());
        assert!(links("sub", false).is_none());

        std::fs::remove_file(cwd.join("report.md")).unwrap();
        cx.update(|_, cx| PathProbe::global(cx).read(cx).probe().age());
        assert!(links("report.md:4", true).is_some());
        cx.run_until_parked_with_frame();
        let Some(Link::Action(link)) = links("report.md:4", true) else {
            panic!("missing root citation");
        };
        assert_eq!(link.target.as_ref(), "report.md:4");

        // The composer can still request the full list, including uncited files.
        std::fs::write(root.join("new.txt"), "").unwrap();
        let listing = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| FileIndex::global(cx).update(cx, |index, cx| index.paths(root, cx)))
        };
        assert!(listing(cx).is_none());
        cx.run_until_parked_with_frame();
        assert!(listing(cx).unwrap().contains("new.txt"));
    }

    /// An HTML link opens in the browser, at its fragment, in every form
    /// agents write it, even where the source index can't see the file;
    /// a line fragment, or the edit click, shows its source instead.
    #[gpui::test]
    fn html_links_open_in_the_browser_in_every_form(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("history");
        std::fs::create_dir(&docs).unwrap();
        let page = docs.join("cleanup plan.html");
        std::fs::write(&page, "<h1 id=intro>Plan</h1>\n".repeat(50)).unwrap();
        let (chat, markup) = {
            let (chats, mut cx) = mount_split(cx);
            let cx = &mut cx;
            let chat = chats[0].clone();
            let markup = chat.update(cx, |chat, cx| {
                let cwd = dir.path().display().to_string();
                chat.facts = Some(facts(chasm_model::Harness::Codex, cwd));
                chat.style_links(false, cx);
                chat.markup.clone()
            });
            (chat, markup)
        };
        let viewed = Rc::new(std::cell::RefCell::new(Vec::new()));
        let edited = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|cx| {
            let viewed = viewed.clone();
            cx.subscribe(&chat, move |_, view: &ViewFile, _| {
                viewed.borrow_mut().push((view.path.clone(), view.line));
            })
            .detach();
            let edited = edited.clone();
            cx.subscribe(&chat, move |_, edit: &EditFile, _| {
                edited.borrow_mut().push((edit.path.clone(), edit.line));
            })
            .detach();
        });

        // The URL the browser opens is the last one asked for, so these,
        // opening none, go first, and the fragment alternates below.
        let url = url::Url::from_file_path(&page).unwrap().to_string();
        for target in [
            format!("{url}#L12"),
            "history/cleanup%20plan.html#L12".into(),
        ] {
            click_first(&format!("[Plan]({target})"), markup.clone(), cx);
        }
        cx.run_until_parked_with_frame();
        assert_eq!(
            viewed.take(),
            [(page.clone(), Some(12)), (page.clone(), Some(12))]
        );
        click_first_with(
            &format!("[Plan]({url}#intro)"),
            markup.clone(),
            cx.update(|cx| Modifiers::secondary_key(cx)),
            cx,
        );
        cx.run_until_parked_with_frame();
        assert_eq!(edited.take(), [(page.clone(), None)]);
        assert_eq!(cx.platform().opened_url(), None);

        let absolute = markdown_path(&page);
        let localhost = url.replace("file://", "file://localhost");
        for (target, fragment) in [
            ("history/cleanup%20plan.html".to_owned(), ""),
            ("./history/cleanup%20plan.html#intro".to_owned(), "#intro"),
            (format!("<{absolute}>"), ""),
            (format!("<{absolute}#intro>"), "#intro"),
            (absolute.replace(' ', "%20"), ""),
            (format!("{}#intro", absolute.replace(' ', "%20")), "#intro"),
            (url.clone(), ""),
            (format!("{url}#intro"), "#intro"),
            (format!("{url}#"), ""),
            (format!("{localhost}#intro"), "#intro"),
        ] {
            click_first(&format!("[Plan]({target})"), markup.clone(), cx);
            assert_eq!(
                cx.platform().opened_url(),
                Some(format!("{url}{fragment}")),
                "{target}"
            );
        }
        cx.run_until_parked_with_frame();
        assert!(viewed.take().is_empty());
    }

    /// Inline code naming a regular file outside the index links it once
    /// the probe has found it: under the home directory, absolute, or
    /// relative to the session directory before the worktree root. Missing
    /// paths and folders stay plain, and a missing one is read again later.
    #[gpui::test]
    fn inline_code_links_existing_files_outside_the_index(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let cwd = root.join("sub");
        let home = dir.path().join("home");
        for d in [
            cwd.join("history/frames"),
            root.join("history"),
            home.clone(),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        image::RgbImage::from_pixel(30, 20, image::Rgb([10, 200, 90]))
            .save(home.join("shot.png"))
            .unwrap();
        std::fs::write(cwd.join("history/report.md"), "# Report\n").unwrap();
        std::fs::write(root.join("history/report.md"), "# Other\n").unwrap();
        std::fs::write(root.join("history/run.log"), "ok\n").unwrap();
        let outside = dir.path().join("out.txt");
        std::fs::write(&outside, "out\n").unwrap();

        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        let chat = chats[0].clone();
        let viewed = Rc::new(std::cell::RefCell::new(Vec::new()));
        let redrawn = Rc::new(std::cell::Cell::new(0));
        let probe = cx.update(|_, cx| {
            let viewed = viewed.clone();
            cx.subscribe(&chat, move |_, view: &ViewFile, _| {
                viewed.borrow_mut().push((view.path.clone(), view.line));
            })
            .detach();
            let probe = PathProbe::global(cx);
            let redrawn = redrawn.clone();
            cx.observe(&probe, move |_, _| redrawn.set(redrawn.get() + 1))
                .detach();
            probe.read(cx).probe()
        });
        let locator = Locator {
            host: HostId::Local,
            root: root.clone(),
            cwd: cwd.clone(),
            home: Some(home.clone()),
            probe: probe.clone(),
        };
        let files = cited_links(
            cites(None, Some(locator)).unwrap(),
            false,
            None,
            chat.downgrade(),
        );
        let absolute = markdown_path(&outside);
        let linked = [
            "~/shot.png",
            absolute.as_str(),
            "history/report.md",
            "history/run.log:2",
        ];
        let plain = [
            "history/missing.png",
            "history/frames",
            "history/report.md#intro",
            "~/nowhere/shot.png",
        ];
        // Nothing links until its check lands.
        for code in linked.iter().chain(&plain) {
            assert!(files(code, false).is_none(), "{code}");
        }
        cx.run_until_parked_with_frame();
        assert!(redrawn.get() > 0);
        for code in linked {
            assert!(files(code, false).is_some(), "{code}");
            assert!(files(code, true).is_none(), "{code} as a word");
        }
        for code in plain {
            assert!(files(code, false).is_none(), "{code}");
        }
        let file_url = url::Url::from_file_path(&outside).unwrap().to_string();
        assert!(files(&file_url, false).is_none());

        let open = |code: &str, cx: &mut gpui::VisualTestContext| {
            let Some(Link::Action(link)) = files(code, false) else {
                panic!("{code} isn't linked");
            };
            cx.update(|window, cx| (link.open)(window, cx));
            cx.run_until_parked_with_frame();
        };
        open("~/shot.png", cx);
        assert!(chat.read_with(cx, |chat, _| chat.viewer.is_some()));
        chat.update(cx, |chat, cx| chat.release_viewer(cx));
        open("history/report.md", cx);
        open("history/run.log:2", cx);
        open(&absolute, cx);
        assert_eq!(
            viewed.take(),
            [
                (cwd.join("history/report.md"), None),
                (root.join("history/run.log"), Some(2)),
                (outside.clone(), None),
            ]
        );

        // A missing file written since links once its stale answer is
        // read again.
        std::fs::write(root.join("history/missing.png"), "").unwrap();
        assert!(files("history/missing.png", false).is_none());
        cx.run_until_parked_with_frame();
        assert!(files("history/missing.png", false).is_none());
        probe.age();
        assert!(files("history/missing.png", false).is_none());
        cx.run_until_parked_with_frame();
        assert!(files("history/missing.png", false).is_some());
    }

    #[cfg(unix)]
    #[gpui::test]
    fn explicit_links_open_text_files_and_reveal_the_rest(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("run.log");
        std::fs::write(&log, "build\n".repeat(20)).unwrap();
        let script = dir.path().join("build.log");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let page = dir.path().join("page.html");
        std::fs::write(&page, "<p>page</p>\n").unwrap();
        std::fs::set_permissions(&page, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bundle = dir.path().join("Tool.app");
        std::fs::create_dir(&bundle).unwrap();
        let style = || Rc::new(style::chat_markup(true, 1.));
        let link = local_document_links(None, None);
        assert!(link(&format!("{}/missing.log:11", dir.path().display())).is_none());

        for (path, target) in [
            (&script, format!("{}:3", script.display())),
            (&page, page.display().to_string()),
            (&bundle, bundle.display().to_string()),
        ] {
            click_first(&format!("[Build](<{target}>)"), style(), cx);
            assert_eq!(cx.platform().opened_url(), None, "{target}");
            assert_eq!(
                crate::desktop::REVEALED.take(),
                std::slice::from_ref(path),
                "{target}"
            );
        }

        click_first(&format!("[Build log](<{}:11>)", log.display()), style(), cx);
        assert_eq!(
            cx.platform().opened_url(),
            Some(format!("file://{}", log.display()))
        );
        assert!(crate::desktop::REVEALED.take().is_empty());

        let link = local_document_links(Some((dir.path().into(), String::new())), None);
        assert!(link("run.log:11:4").is_some());
        assert!(link("missing.log").is_none());
        assert!(link("../run.log").is_none());
    }

    /// In a chat, a link to a file outside the worktree asks the chat's
    /// host to view it at its line, an executable too, launching nothing;
    /// bundles and directories are only revealed.
    #[cfg(unix)]
    #[gpui::test]
    fn explicit_links_in_a_chat_view_files_and_run_nothing(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("run.log");
        std::fs::write(&log, "build\n".repeat(20)).unwrap();
        let data = dir.path().join("dump.bin");
        std::fs::write(&data, [0u8, 1, 2]).unwrap();
        let ran = dir.path().join("ran");
        let page = dir.path().join("page.html");
        std::fs::write(&page, "<p>page</p>\n").unwrap();
        let script = dir.path().join("build.log");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", ran.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&page, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bundle = dir.path().join("Tool.app");
        std::fs::create_dir(&bundle).unwrap();

        let (chat, markup) = {
            let (chats, mut cx) = mount_split(cx);
            let cx = &mut cx;
            let chat = chats[0].clone();
            let markup = chat.update(cx, |chat, cx| {
                chat.facts = Some(facts(chasm_model::Harness::Codex, "/".into()));
                chat.style_links(false, cx);
                chat.markup.clone()
            });
            (chat, markup)
        };
        let viewed = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|cx| {
            let viewed = viewed.clone();
            cx.subscribe(&chat, move |_, view: &ViewFile, _| {
                viewed.borrow_mut().push((view.path.clone(), view.line));
            })
            .detach();
        });

        click_first(
            &format!("[Build log](<{}:11>)", log.display()),
            markup.clone(),
            cx,
        );
        click_first(&format!("[Dump]({})", data.display()), markup.clone(), cx);
        click_first(
            &format!("[Script](<{}:3>)", script.display()),
            markup.clone(),
            cx,
        );
        click_first(&format!("[Page]({})", page.display()), markup.clone(), cx);
        assert_eq!(
            viewed.take(),
            [
                (log.clone(), Some(11)),
                (data.clone(), None),
                (script.clone(), Some(3)),
                (page.clone(), None)
            ]
        );
        assert!(crate::desktop::REVEALED.take().is_empty());
        for (path, target) in [
            (&bundle, bundle.display().to_string()),
            (&dir.path().to_path_buf(), dir.path().display().to_string()),
        ] {
            click_first(&format!("[Build](<{target}>)"), markup.clone(), cx);
            assert_eq!(
                crate::desktop::REVEALED.take(),
                std::slice::from_ref(path),
                "{target}"
            );
        }
        cx.run_until_parked_with_frame();
        assert!(viewed.take().is_empty());
        assert_eq!(cx.platform().opened_url(), None);
        assert!(!ran.exists());
    }

    /// An explicit link to a local video plays it in the system's default
    /// app, wherever the link is shown; a missing video stays plain text
    /// and an executable one is only revealed, as other files are.
    #[cfg(unix)]
    #[gpui::test]
    fn explicit_video_links_play_the_video(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("walkthrough.MP4");
        std::fs::write(&video, b"video").unwrap();
        let script = dir.path().join("run.mp4");
        std::fs::write(&script, b"#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let data = dir.path().join("dump.bin");
        std::fs::write(&data, [0u8]).unwrap();
        let root = Some((dir.path().to_path_buf(), String::new()));
        assert_eq!(
            local_video(&video.display().to_string(), None).as_ref(),
            Some(&video)
        );
        assert_eq!(
            local_video("walkthrough.MP4", root.as_ref()),
            Some(video.clone())
        );
        for target in [
            script.display().to_string(),
            data.display().to_string(),
            dir.path().join("gone.mp4").display().to_string(),
            "walkthrough.MP4".to_owned(),
        ] {
            assert!(local_video(&target, None).is_none(), "{target}");
        }
        let link = local_document_links(None, None);
        assert!(link(&format!("{}/gone.mp4", dir.path().display())).is_none());

        let style = || Rc::new(style::chat_markup(true, 1.));
        click_first(&format!("[Run](<{}>)", script.display()), style(), cx);
        assert_eq!(cx.platform().opened_url(), None);
        assert_eq!(crate::desktop::REVEALED.take(), [script]);

        let markdown = format!(
            "[Watch the walkthrough](<{}>) — 33 seconds",
            video.display()
        );
        click_first(&markdown, style(), cx);
        assert_eq!(
            cx.platform().opened_url(),
            Some(format!("file://{}", video.display()))
        );
        assert!(crate::desktop::REVEALED.take().is_empty());
    }

    #[test]
    fn relative_document_links_require_a_workspace_and_safe_targets() {
        let native = |path: &str| {
            if cfg!(windows) && path.starts_with('/') {
                format!("C:{path}")
            } else if cfg!(windows) && path.starts_with("file:///") {
                path.replacen("file:///", "file:///C:/", 1)
            } else {
                path.to_owned()
            }
        };
        assert!(local_document_links(None, None)("notes/a.md").is_none());
        let images = local_document_links(None, Some(WeakEntity::new_invalid()));
        assert!(
            images(&native("/tmp/a.png")).is_some() && images(&native("/tmp/b.JPEG")).is_some()
        );
        assert!(images("a.png").is_none());
        // The viewer's arrows find the same images among the transcript's.
        for target in ["file:///tmp/a.png", "file:///tmp/a%20b.webp", "/tmp/a.svg"] {
            assert!(image_target(&native(target), None).is_some(), "{target}");
        }
        for target in ["/tmp/a.png:3", "file://host/tmp/a.png", "/tmp/a.txt"] {
            assert!(image_target(&native(target), None).is_none(), "{target}");
        }
        // Without a chat to show them, images stay plain text.
        assert!(local_document_links(None, None)(&native("/tmp/a.png")).is_none());
        let link = local_document_links(Some((native("/repo").into(), "sub".into())), None);
        for target in [
            "./a.MARKDOWN",
            "notes/b.htm",
            "report%20one.HTML",
            "file:///tmp/a.md",
            "b.html#intro",
        ] {
            assert!(link(&native(target)).is_some(), "{target}");
        }
        for target in [
            "../escape.md",
            "notes/../../escape.md",
            "%2e%2e/escape.md",
            "%2fetc/x.md",
            "//host/a.md",
            "https://example.org/a.md",
            "file://host/tmp/a.md",
            "file://tmp/a.md",
            "javascript:a.md",
            "a.md?other.md",
            "#a.md",
            "~/a.md",
            r"..\a.md",
            "a.sh",
            "a.gif",
            "a.md:42",
        ] {
            assert!(link(target).is_none(), "{target}");
        }
    }

    /// A sent prompt's mention opens as a link to the file does: a file
    /// in the viewer, HTML in the browser, a folder revealed, and with the
    /// edit click in the editor. A right-click asks for its menu.
    #[gpui::test]
    fn a_mention_opens_as_a_link_to_its_file_does(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("SECURITY-AUDIT.md");
        std::fs::write(&audit, "# Audit\n").unwrap();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, "notes\n").unwrap();
        let page = dir.path().join("page.html");
        std::fs::write(&page, "<p>page</p>\n").unwrap();
        let folder = dir.path().join("docs");
        std::fs::create_dir(&folder).unwrap();
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        let chat = chats[0].clone();
        let viewed = Rc::new(std::cell::RefCell::new(Vec::new()));
        let edited = Rc::new(std::cell::RefCell::new(Vec::new()));
        let asked = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let viewed = viewed.clone();
            cx.subscribe(&chat, move |_, view: &ViewFile, _| {
                viewed.borrow_mut().push(view.path.clone());
            })
            .detach();
            let edited = edited.clone();
            cx.subscribe(&chat, move |_, edit: &EditFile, _| {
                edited.borrow_mut().push(edit.path.clone());
            })
            .detach();
            let asked = asked.clone();
            cx.subscribe(&chat, move |_, menu: &FileMenuRequested, _| {
                asked.borrow_mut().push(menu.file.path.clone());
            })
            .detach();
        });
        chat.update(cx, |chat, _| {
            let cwd = dir.path().display().to_string();
            chat.facts = Some(facts(chasm_model::Harness::Codex, cwd));
        });
        let open = |path: &Path, cx: &mut gpui::VisualTestContext| {
            let (open, _) = mention_actions(path.to_owned(), chat.downgrade());
            cx.update(|window, cx| open(window, cx));
            cx.run_until_parked_with_frame();
        };

        for path in [&audit, &notes] {
            open(path, cx);
            assert_eq!(viewed.take(), std::slice::from_ref(path));
        }
        open(&page, cx);
        assert_eq!(
            cx.platform().opened_url(),
            Some(url::Url::from_file_path(&page).unwrap().to_string())
        );
        open(&folder, cx);
        assert_eq!(
            crate::desktop::REVEALED.take(),
            std::slice::from_ref(&folder)
        );
        assert!(viewed.take().is_empty());

        let secondary = cx.update(|_, cx| Modifiers::secondary_key(cx));
        cx.simulate_modifiers_change(secondary);
        open(&audit, cx);
        assert_eq!(edited.take(), std::slice::from_ref(&audit));
        assert!(viewed.take().is_empty());
        cx.simulate_modifiers_change(Modifiers::none());

        let (_, menu) = mention_actions(audit.clone(), chat.downgrade());
        cx.update(|window, cx| menu(point(px(5.), px(6.)), window, cx));
        cx.run_until_parked_with_frame();
        assert_eq!(asked.take(), [audit.display().to_string()]);
    }
}
