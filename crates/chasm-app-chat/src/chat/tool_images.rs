//! The images tool calls showed the agent: inline thumbnails on a closed
//! group's or live call's line, and full previews under tool calls the user
//! opened. chasmd says each image's size with its call, so a preview's box
//! has its place before anything is read, and hands out a file holding the
//! image once a row that shows it is drawn. A server's is copied here. The
//! file is read as the images of replies are; hovering an inline thumbnail
//! previews it large, and a click opens it in the image viewer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use chasm_model::{ItemId, ScopeId, TaskId};
use chasm_protocol::{FetchBody, FetchError, FetchReq, TimelineRow};
use chasm_ui::float::Floats as _;
use chasm_ui::tip::Beside as _;
use gpui::{
    AnyElement, App, Context, Div, ElementId, MouseButton, Pixels, Render, RenderImage, Stateful,
    Task, WeakEntity, Window, div, prelude::*,
};

use super::ChatView;
use super::attachments::{MediaRead, MediaReadQueue, cropped, images::local, thumbnail_size};
use super::model::{Row, RowKey, images};
use super::viewer::Shot;
use crate::hosts::HostId;
use crate::icons::{Icon, icon};
use crate::server_files::{For, ServerFiles, Want};
use crate::style;
use crate::style::Typed as _;

/// How often chasmd is asked for a file that isn't there when it is read:
/// it drops the files it can make again.
const TRIES: u8 = 3;

/// Height of an inline thumbnail on a group or card line, in design pixels.
const INLINE_HEIGHT: f32 = 18.;
/// Width bounds of an inline thumbnail, in design pixels.
const INLINE_MIN_WIDTH: f32 = 16.;
const INLINE_MAX_WIDTH: f32 = 28.;
/// Most inline thumbnails shown before a `+N` overflow badge.
const MAX_INLINE: usize = 4;
/// Fade-in of a newly arriving inline thumbnail (`motion::FADE`).
const INLINE_FADE: Duration = style::motion::FADE;

fn ease_out(t: f32) -> f32 {
    let rest = 1. - t.clamp(0., 1.);
    1. - rest * rest * rest
}

fn inline_size(width: u32, height: u32) -> (f32, f32) {
    let (w, h) = (width.max(1) as f32, height.max(1) as f32);
    let scaled = (w / h) * INLINE_HEIGHT;
    (
        scaled.clamp(INLINE_MIN_WIDTH, INLINE_MAX_WIDTH).round(),
        INLINE_HEIGHT,
    )
}

thread_local! {
    /// Weak cache of already-decoded preview bitmaps, keyed by file path, so
    /// hover previews render on frame 0 without extending `MediaReadQueue`'s
    /// budget.
    static DECODED: RefCell<HashMap<PathBuf, Weak<RenderImage>>> = RefCell::new(HashMap::new());
}

fn remember_decoded(path: &Path, image: &Arc<RenderImage>) {
    DECODED.with_borrow_mut(|map| {
        if map.len() > 128 {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        map.insert(path.to_path_buf(), Arc::downgrade(image));
    });
}

fn cached_decoded(path: &Path) -> Option<Arc<RenderImage>> {
    DECODED.with_borrow(|map| map.get(path).and_then(Weak::upgrade))
}

/// The files of the images drawn, by call and index in its result, plus
/// fade-in state for newly arriving inline thumbnails.
#[derive(Default)]
pub(super) struct ToolImages {
    files: HashMap<(ItemId, usize), ImageFile>,
    /// `true` once the initial loaded timeline has been seeded at rest, so
    /// opening an old chat never animates existing images.
    seeded: bool,
    /// When an inline thumbnail was first drawn after seeding (`None` = at rest).
    inline_seen: HashMap<(ItemId, usize), Option<Instant>>,
}

struct ImageFile {
    state: FileState,
    tries: u8,
}

#[derive(Clone)]
enum FileState {
    Asked,
    At(PathBuf),
    Gone,
}

impl ToolImages {
    pub fn retain(&mut self, keep: impl Fn(&ItemId) -> bool) {
        self.files.retain(|(id, _), _| keep(id));
        self.inline_seen.retain(|(id, _), _| keep(id));
    }

    /// The file of image `index` of call `id`, once chasmd gave it.
    pub fn file(&self, id: &ItemId, index: usize) -> Option<&Path> {
        match &self.files.get(&(id.clone(), index))?.state {
            FileState::At(path) => Some(path),
            FileState::Asked | FileState::Gone => None,
        }
    }

    /// Whether any inline thumbnail is still mid-fade at `now` (for tests).
    #[cfg(test)]
    pub(super) fn has_fading_inline(&self, now: Instant) -> bool {
        self.inline_seen
            .values()
            .any(|since| since.is_some_and(|at| now.saturating_duration_since(at) < INLINE_FADE))
    }
}

/// An image file decoded to the size of a preview.
#[derive(Clone)]
struct Thumb(Arc<RenderImage>);

impl MediaRead for Thumb {
    const KEY: &'static str = "tool-image";
    const BUDGET: Option<usize> = Some(48 * 1024 * 1024);

    fn spawn(path: PathBuf, cx: &App) -> Task<Option<Self>> {
        let svg = cx.svg_renderer();
        // The largest preview on a display of two pixels per point.
        cx.background_spawn(async move {
            local::read(&path, Some((480, 320)), &svg).map(|read| Thumb(read.image))
        })
    }

    fn decoded_bytes(&self) -> usize {
        self.0.as_bytes(0).map_or(0, <[u8]>::len)
    }

    fn drop_images(self, cx: &mut App) {
        cx.drop_image(self.0, None);
    }
}

/// The picture of the file at `path` in a box of `w`×`h` design pixels. It
/// asks the chat about its row, so it draws once the chat has made the row.
#[derive(IntoElement)]
struct Preview {
    path: PathBuf,
    chat: WeakEntity<ChatView>,
    ix: usize,
    w: f32,
    h: f32,
    radius: Pixels,
}

impl RenderOnce for Preview {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let media =
            MediaReadQueue::<Thumb>::load(self.path.clone(), self.chat, self.ix, window, cx);
        match media.read {
            Some(Thumb(image)) => {
                remember_decoded(&self.path, &image);
                cropped(image, self.w, self.h, self.radius)
            }
            None => empty_box(self.w, self.h, self.radius, media.failed),
        }
    }
}

/// Floating large preview shown when hovering an inline thumbnail.
struct ImageHoverPreview {
    path: PathBuf,
    w: f32,
    h: f32,
    opened: Instant,
}

impl Render for ImageHoverPreview {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let pic = match cached_decoded(&self.path) {
            Some(image) => cropped(image, self.w, self.h, style::radius::R6),
            None => cropped(self.path.clone(), self.w, self.h, style::radius::R6),
        };
        div()
            .debug_selector(|| "tool-image-hover-preview".to_owned())
            .opacity(chasm_ui::fade::fade_in(self.opened, window))
            .p(style::space::S4)
            .rounded(style::radius::R8)
            .border_1()
            .border_color(style::edge())
            .bg(style::panel2())
            .floats()
            .child(pic)
    }
}

/// The room of an image not read yet, or, `gone`, one that can't be.
fn empty_box(w: f32, h: f32, radius: Pixels, gone: bool) -> Div {
    div()
        .w(style::r(w))
        .h(style::r(h))
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius)
        .bg(style::panel2())
        .when(gone, |d| {
            let side = style::r((w.min(h) * 0.6).min(16.));
            d.child(icon(Icon::Image, side).text_color(style::faint()))
        })
}

fn scope_agent(scope: &ScopeId) -> Option<TaskId> {
    match scope {
        ScopeId::Agent { task } => Some(task.clone()),
        ScopeId::Main {} => None,
    }
}

/// The decoded bytes the previews on screen keep.
pub(super) fn decoded_bytes(cx: &App) -> usize {
    MediaReadQueue::<Thumb>::decoded_bytes(cx)
}

impl ChatView {
    /// Seeds existing inline images at rest when a chat loads, pre-fetches new
    /// inline image files, and drives any active inline fade-in.
    pub(super) fn sync_tool_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if super::timeline_view(self.hub.read(cx), &self.main).is_none() {
            return;
        }
        let inline_calls: Vec<(ScopeId, Vec<ItemId>)> = self
            .rows
            .iter()
            .chain(self.agent_pane.rows())
            .filter(|r| !r.inline_images.is_empty())
            .filter_map(|r| match &r.key {
                RowKey::Run(scope, _) | RowKey::Live(scope, _) => {
                    Some((scope.clone(), r.inline_images.clone()))
                }
                _ => None,
            })
            .collect();

        if !self.tool_images.seeded {
            let hub = self.hub.read(cx);
            for (scope, ids) in &inline_calls {
                let Some(view) = self.view(hub, scope) else {
                    continue;
                };
                for id in ids {
                    let count = view.get(id).map_or(0, |call| images(call).len());
                    for index in 0..count {
                        self.tool_images
                            .inline_seen
                            .insert((id.clone(), index), None);
                    }
                }
            }
            self.tool_images.seeded = true;
            return;
        }

        for (scope, ids) in &inline_calls {
            let counts: Vec<(ItemId, usize)> = {
                let hub = self.hub.read(cx);
                let Some(view) = self.view(hub, scope) else {
                    continue;
                };
                ids.iter()
                    .filter_map(|id| Some((id.clone(), images(view.get(id)?).len())))
                    .collect()
            };
            for (id, count) in counts {
                for index in 0..count {
                    let _ = self.image_file(&id, index, cx);
                }
            }
        }

        let now = cx.background_executor().now();
        if !cx.reduce_motion()
            && self
                .tool_images
                .inline_seen
                .values()
                .any(|at| at.is_some_and(|t| now.saturating_duration_since(t) < INLINE_FADE))
        {
            // `ChatView` is drawn through a cached view; notifying on the next
            // frame ensures the cached paint invalidates each tick of the fade.
            let me = cx.entity_id();
            window.on_next_frame(move |_, cx| cx.notify(me));
        }
    }

    /// Small inline thumbnails shown on a closed `RowKey::Run` header line.
    pub(super) fn run_inline_images(
        &mut self,
        row: &Row,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if row.inline_images.is_empty() || self.model.is_open(&row.key) {
            return None;
        }
        let RowKey::Run(scope, _) = &row.key else {
            return None;
        };
        let shown = self.collect_shown_images(scope, &row.inline_images, cx);
        if shown.is_empty() {
            return None;
        }
        Some(self.render_inline_strip(scope_agent(scope), shown, ix, cx))
    }

    /// Small inline thumbnails shown on a closed `RowKey::Live` card header
    /// when the latest finished call itself returned images.
    pub(super) fn live_inline_images(
        &mut self,
        scope: &ScopeId,
        call: &TimelineRow,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let call_key = RowKey::Item(scope.clone(), call.item.id.clone());
        if self.model.is_open(&call_key) {
            return None;
        }
        let shown: Vec<(ItemId, usize, (u32, u32))> = images(call)
            .iter()
            .enumerate()
            .filter_map(|(index, image)| Some((call.item.id.clone(), index, image.size?)))
            .collect();
        if shown.is_empty() {
            return None;
        }
        Some(self.render_inline_strip(scope_agent(scope), shown, ix, cx))
    }

    fn collect_shown_images(
        &self,
        scope: &ScopeId,
        ids: &[ItemId],
        cx: &App,
    ) -> Vec<(ItemId, usize, (u32, u32))> {
        let hub = self.hub.read(cx);
        let Some(view) = self.view(hub, scope) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| view.get(id))
            .flat_map(|call| {
                images(call)
                    .iter()
                    .enumerate()
                    .map(|(index, image)| (call.item.id.clone(), index, image.size))
            })
            .filter_map(|(id, index, size)| Some((id, index, size?)))
            .collect()
    }

    fn render_inline_strip(
        &mut self,
        agent: Option<TaskId>,
        shown: Vec<(ItemId, usize, (u32, u32))>,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = cx.background_executor().now();
        let reduce = cx.reduce_motion();
        let total = shown.len();
        let overflow = total.saturating_sub(MAX_INLINE);
        let overflow_first = shown.get(MAX_INLINE).cloned();
        let mut children: Vec<AnyElement> = shown
            .into_iter()
            .take(MAX_INLINE)
            .enumerate()
            .map(|(nth, (id, index, size))| {
                let key = (id.clone(), index);
                let opacity = if reduce {
                    1.0
                } else {
                    let seen = *self.tool_images.inline_seen.entry(key).or_insert(Some(now));
                    match seen {
                        None => 1.0,
                        Some(at) => ease_out(
                            now.saturating_duration_since(at).as_secs_f32()
                                / INLINE_FADE.as_secs_f32(),
                        ),
                    }
                };
                self.inline_thumb(agent.clone(), id, index, size, ix, nth, opacity, cx)
                    .into_any_element()
            })
            .collect();

        if overflow > 0 {
            let open_path =
                overflow_first.and_then(|(id, index, _)| match self.image_file(&id, index, cx) {
                    FileState::At(path) => Some(path),
                    _ => None,
                });
            let badge = div()
                .id(ElementId::Name(format!("tool-inline-more-{ix}").into()))
                .debug_selector(|| "tool-inline-more".to_owned())
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .h(style::r(INLINE_HEIGHT))
                .px(style::space::S4)
                .rounded(style::radius::R4)
                .border_1()
                .border_color(style::border())
                .bg(style::panel2())
                .ty(style::ty::MICRO)
                .text_color(style::muted())
                .when_some(open_path, |d, path| {
                    let agent = agent.clone();
                    d.role(gpui::Role::Button)
                        .aria_label(format!("Open {overflow} more images"))
                        .cursor_pointer()
                        .hover(|s| s.border_color(style::edge()).text_color(style::text()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            if !this.dragged(cx) {
                                this.open_shot_in(
                                    agent.clone(),
                                    Shot::File(vec![path.clone()]),
                                    window,
                                    cx,
                                );
                            }
                        }))
                })
                .child(format!("+{overflow}"));
            children.push(badge.into_any_element());
        }

        div()
            .debug_selector(|| "tool-images-inline".to_owned())
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S4)
            .ml(style::space::S6)
            .children(children)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn inline_thumb(
        &mut self,
        agent: Option<TaskId>,
        id: ItemId,
        index: usize,
        size: (u32, u32),
        ix: usize,
        nth: usize,
        opacity: f32,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (w, h) = inline_size(size.0, size.1);
        let (large_w, large_h) = thumbnail_size(size.0, size.1);
        let state = self.image_file(&id, index, cx);
        let content = match &state {
            FileState::At(path) => Preview {
                path: path.clone(),
                chat: cx.entity().downgrade(),
                ix,
                w,
                h,
                radius: style::radius::R3,
            }
            .into_any_element(),
            FileState::Asked => empty_box(w, h, style::radius::R3, false).into_any_element(),
            FileState::Gone => empty_box(w, h, style::radius::R3, true).into_any_element(),
        };
        let file = match state {
            FileState::At(path) => Some(path),
            FileState::Asked | FileState::Gone => None,
        };
        let overlaid = self.overlaid();
        div()
            .id(ElementId::Name(format!("tool-inline-{id}-{index}").into()))
            .debug_selector(move || format!("tool-inline-image-{nth}"))
            .flex_none()
            .rounded(style::radius::R4)
            .border_1()
            .border_color(style::border())
            .opacity(opacity)
            .when_some(file, |d, path| {
                let named = path.clone();
                let hover_path = path.clone();
                d.role(gpui::Role::Button)
                    .aria_label("Open image")
                    .cursor_pointer()
                    .hover(|s| s.border_color(style::edge()))
                    .when(!overlaid, |d| {
                        d.tooltip_beside(move |_, cx| {
                            let preview = ImageHoverPreview {
                                path: hover_path.clone(),
                                w: large_w,
                                h: large_h,
                                opened: Instant::now(),
                            };
                            cx.new(|_| preview).into()
                        })
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if !this.dragged(cx) {
                            this.open_shot_in(
                                agent.clone(),
                                Shot::File(vec![path.clone()]),
                                window,
                                cx,
                            );
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            let source = crate::file_actions::ImageSource::Tool;
                            this.ask_image_menu(named.clone(), source, event.position, cx);
                        }),
                    )
            })
            .child(content)
    }

    /// Large previews under `row` when the user explicitly opened it (listed
    /// calls in an opened run, an opened lone call, or an opened live card).
    pub(super) fn image_strip(
        &mut self,
        row: &Row,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if row.images.is_empty() || !self.shows_user_opened_images(row) {
            return None;
        }
        let (RowKey::Item(scope, _) | RowKey::Run(scope, _) | RowKey::Live(scope, _)) = &row.key
        else {
            return None;
        };
        let shown = self.collect_shown_images(scope, &row.images, cx);
        if shown.is_empty() {
            return None;
        }
        let agent = scope_agent(scope);
        let previews: Vec<AnyElement> = (shown.into_iter().enumerate())
            .map(|(nth, (id, index, size))| {
                let preview = self.image_preview(agent.clone(), id, index, size, ix, cx);
                (preview.debug_selector(move || format!("tool-image-{nth}"))).into_any_element()
            })
            .collect();
        Some(
            div()
                .debug_selector(|| "tool-images".to_owned())
                .flex()
                .flex_wrap()
                .items_start()
                .gap(style::space::S6)
                .mt(style::space::S6)
                .children(previews)
                .into_any_element(),
        )
    }

    fn shows_user_opened_images(&self, row: &Row) -> bool {
        match &row.key {
            RowKey::Item(..) => true,
            RowKey::Run(..) => row.inline_card() && self.model.is_open(&row.key),
            RowKey::Live(scope, _) => row.members.first().is_some_and(|call_id| {
                self.model
                    .is_open(&RowKey::Item(scope.clone(), call_id.clone()))
            }),
            _ => false,
        }
    }

    fn image_preview(
        &mut self,
        agent: Option<TaskId>,
        id: ItemId,
        index: usize,
        size: (u32, u32),
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (w, h) = thumbnail_size(size.0, size.1);
        let state = self.image_file(&id, index, cx);
        let content = match &state {
            FileState::At(path) => Preview {
                path: path.clone(),
                chat: cx.entity().downgrade(),
                ix,
                w,
                h,
                radius: style::radius::R7,
            }
            .into_any_element(),
            FileState::Asked => empty_box(w, h, style::radius::R7, false).into_any_element(),
            FileState::Gone => empty_box(w, h, style::radius::R7, true).into_any_element(),
        };
        let file = match state {
            FileState::At(path) => Some(path),
            FileState::Asked | FileState::Gone => None,
        };
        div()
            .id(ElementId::Name(format!("tool-image-{id}-{index}").into()))
            .flex_none()
            .rounded(style::radius::R8)
            .border_1()
            .border_color(style::border())
            .when_some(file, |d, path| {
                let named = path.clone();
                d.role(gpui::Role::Button)
                    .aria_label("Open image")
                    .cursor_pointer()
                    .hover(|s| s.border_color(style::edge()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.dragged(cx) {
                            this.open_shot_in(
                                agent.clone(),
                                Shot::File(vec![path.clone()]),
                                window,
                                cx,
                            );
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            // Not also the transcript's menu for selected text.
                            cx.stop_propagation();
                            let source = crate::file_actions::ImageSource::Tool;
                            this.ask_image_menu(named.clone(), source, event.position, cx);
                        }),
                    )
            })
            .child(content)
    }

    /// Where image `index` of call `id` is, asking chasmd for it the first
    /// time and once its file is gone.
    fn image_file(&mut self, id: &ItemId, index: usize, cx: &mut Context<Self>) -> FileState {
        let key = (id.clone(), index);
        let tries = match self.tool_images.files.get(&key) {
            None => 0,
            Some(file) => match &file.state {
                FileState::At(path) if !path.is_file() && file.tries < TRIES => file.tries,
                state => return state.clone(),
            },
        };
        let asked = ImageFile {
            state: FileState::Asked,
            tries: tries + 1,
        };
        self.tool_images.files.insert(key.clone(), asked);
        let what = FetchReq::ToolImage {
            session: self.session,
            item: id.clone(),
            index: index as u32,
        };
        let me = cx.weak_entity();
        self.hub.update(cx, |hub, _| {
            hub.fetch_then(what, me, move |chat: &mut Self, _, body, cx| {
                let host = chat.host_id(cx);
                if let Ok(FetchBody::ToolImage { path }) = &body
                    && !host.is_local()
                {
                    return chat.copy_image(key, &host, &path.to_string_lossy(), cx);
                }
                let Some(file) = chat.tool_images.files.get_mut(&key) else {
                    return;
                };
                file.state = match body {
                    Ok(FetchBody::ToolImage { path }) => FileState::At(path),
                    Ok(_) | Err(FetchError::NotFound {}) => FileState::Gone,
                    // Not connected, say: the next draw asks again.
                    Err(_) => {
                        chat.tool_images.files.remove(&key);
                        return;
                    }
                };
                cx.notify();
            })
        });
        FileState::Asked
    }

    /// Reads the image `key`, which is at `path` on the server `host`.
    fn copy_image(
        &mut self,
        key: (ItemId, usize),
        host: &HostId,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        let files = ServerFiles::global(cx);
        let copy = files.update(cx, |files, cx| {
            files.fetch(host, path, Want::Whole, For::Preview, cx)
        });
        cx.spawn(async move |chat, cx| {
            let copy = copy.await;
            let _ = chat.update(cx, |chat, cx| {
                let Some(file) = chat.tool_images.files.get_mut(&key) else {
                    return;
                };
                file.state = match copy {
                    Ok(copy) => FileState::At(copy.path),
                    Err(e) if e.sure => FileState::Gone,
                    // The next draw asks again.
                    Err(_) => {
                        chat.tool_images.files.remove(&key);
                        return;
                    }
                };
                cx.notify();
            });
        })
        .detach();
    }
}
