//! The app's icons, from the HTML prototype, served beside `chasm-ui`'s.
//! Each is drawn in one color: an `svg()` paints it in its text color.
//! Antigravity's mark keeps its own colours, so an `img()` draws it.

use gpui::{AnyElement, AssetSource, Rems, Result, Rgba, SharedString, Svg, prelude::*, svg};
use std::borrow::Cow;

macro_rules! icons {
    ($($(#[$only:meta])? $variant:ident => $file:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Icon {
            $($(#[$only])? $variant,)*
        }

        impl Icon {
            pub fn path(self) -> &'static str {
                match self {
                    $($(#[$only])? Self::$variant => concat!("app/icons/", $file),)*
                }
            }

            /// The icon in the file `name`, without its `.svg`.
            pub fn named(name: &str) -> Option<Self> {
                $($(#[$only])? if $file.strip_suffix(".svg") == Some(name) {
                    return Some(Self::$variant);
                })*
                None
            }
        }

        const ICONS: &[(&str, &[u8])] = &[
            $($(#[$only])? (
                concat!("app/icons/", $file),
                include_bytes!(concat!("../assets/icons/", $file)),
            ),)*
        ];
    };
}

icons! {
    Agent => "agent.svg",
    Agy => "agy.svg",
    OpenCode => "opencode.svg",
    Alarm => "alarm.svg",
    Archive => "archive.svg",
    ArrowDown => "arrow-down.svg",
    ArrowRight => "arrow-right.svg",
    ArrowUpRight => "arrow-up-right.svg",
    Automation => "automation.svg",
    Battery => "battery.svg",
    Bell => "bell.svg",
    BellOff => "bell-off.svg",
    Bolt => "bolt.svg",
    Book => "book.svg",
    Brain => "brain.svg",
    Branch => "branch.svg",
    Calendar => "calendar.svg",
    Camera => "camera.svg",
    Cards => "cards.svg",
    Changes => "changes.svg",
    Check => "check.svg",
    ChecksFailing => "checks-failing.svg",
    ChecksPassing => "checks-passing.svg",
    ChecksPending => "checks-pending.svg",
    ChevronDown => "chevron-down.svg",
    ChevronLeft => "chevron-left.svg",
    ChevronRight => "chevron-right.svg",
    ChevronUp => "chevron-up.svg",
    Circle => "circle.svg",
    Clock => "clock.svg",
    Cloud => "cloud.svg",
    Claude => "claude.svg",
    Codex => "codex.svg",
    Comment => "comment.svg",
    Compact => "compact.svg",
    Contrast => "contrast.svg",
    Copy => "copy.svg",
    Cpu => "cpu.svg",
    Database => "database.svg",
    Device => "device.svg",
    Diamond => "diamond.svg",
    Disk => "disk.svg",
    Doc => "doc.svg",
    Dot => "dot.svg",
    Download => "download.svg",
    ExternalLink => "external-link.svg",
    File => "file.svg",
    FilesAll => "files-all.svg",
    Flask => "flask.svg",
    Folder => "folder.svg",
    FolderPlus => "folder-plus.svg",
    Fork => "fork.svg",
    Gauge => "gauge.svg",
    Globe => "globe.svg",
    Grip => "grip.svg",
    Home => "home.svg",
    Highlighter => "highlighter.svg",
    Image => "image.svg",
    Info => "info.svg",
    Inspect => "inspect.svg",
    Issue => "issue.svg",
    Laptop => "laptop.svg",
    Lock => "lock.svg",
    Loop => "loop.svg",
    Maximise => "maximise.svg",
    Memory => "memory.svg",
    Messages => "messages.svg",
    Minus => "minus.svg",
    Moon => "moon.svg",
    More => "more.svg",
    Music => "music.svg",
    Narrow => "narrow.svg",
    Network => "network.svg",
    Paperclip => "paperclip.svg",
    Paste => "paste.svg",
    Pause => "pause.svg",
    Pencil => "pencil.svg",
    Pi => "pi.svg",
    Play => "play.svg",
    Pilcrow => "pilcrow.svg",
    Plus => "plus.svg",
    Pointer => "pointer.svg",
    Power => "power.svg",
    Process => "process.svg",
    Pr => "pr.svg",
    Quote => "quote.svg",
    Rectangle => "box.svg",
    Redo => "redo.svg",
    Refresh => "refresh.svg",
    Region => "region.svg",
    Repo => "repo.svg",
    ReportBack => "report-back.svg",
    Restore => "restore.svg",
    Rocket => "rocket.svg",
    Search => "search.svg",
    Server => "server.svg",
    Shield => "shield.svg",
    Sidebar => "sidebar.svg",
    ShieldX => "shield-x.svg",
    Sliders => "sliders.svg",
    Sort => "sort.svg",
    SideBySide => "side-by-side.svg",
    Square => "square.svg",
    SplitDown => "split-down.svg",
    SplitRight => "split-right.svg",
    StatusApproval => "status-approval.svg",
    StatusBackground => "status-background.svg",
    StatusAsk => "status-ask.svg",
    StatusDone => "status-done.svg",
    StatusFailed => "status-failed.svg",
    StatusIdle => "status-idle.svg",
    StatusLimited => "status-limited.svg",
    StatusRunning => "status-running.svg",
    StatusStopped => "status-stopped.svg",
    Steer => "steer.svg",
    Sun => "sun.svg",
    Table => "table.svg",
    StepPending => "step-pending.svg",
    StepRunning => "step-running.svg",
    Target => "target.svg",
    Terminal => "terminal.svg",
    TerminalDashed => "terminal-dashed.svg",
    Thermometer => "thermometer.svg",
    Trash => "trash.svg",
    Type => "type.svg",
    Undo => "undo.svg",
    Unzoom => "unzoom.svg",
    Update => "update.svg",
    Upload => "upload.svg",
    Video => "video.svg",
    Warn => "warn.svg",
    Widen => "widen.svg",
    WindowOff => "window-off.svg",
    Wrap => "wrap.svg",
    X => "x.svg",
    Zoom => "zoom.svg",
}

/// `icon` at `size` square.
pub fn icon(icon: Icon, size: Rems) -> Svg {
    svg().path(icon.path()).flex_none().size(size)
}

/// `glyph` beside text of `ty` in a row that centres its children, moved
/// down from the line's middle to the middle of the text's capitals. An
/// icon there overhangs the cap height and the baseline equally, so it
/// looks centred on the words; one centred on the lowercase letters hangs
/// below the baseline.
pub fn beside_text(
    glyph: impl IntoElement,
    ty: chasm_ui::tokens::ty::Type,
    cx: &gpui::App,
) -> gpui::Div {
    gpui::div()
        .flex_none()
        .flex()
        .relative()
        .top(ty.cap_middle(cx))
        .child(glyph)
}

/// An agent's status `glyph` in `color`; the running one animates in the
/// configured `ui.spinner` style, in step with every other, unless the system
/// asks for reduced motion.
pub fn status_icon(glyph: Icon, size: Rems, color: Rgba) -> AnyElement {
    let svg = icon(glyph, size).text_color(color);
    if glyph == Icon::StatusRunning {
        chasm_ui::spin::spinner(glyph.path(), color, svg)
    } else {
        svg.into_any_element()
    }
}

/// Live animated preview of a specific [`chasm_config::SpinnerStyle`].
pub fn spinner_preview(style: chasm_config::SpinnerStyle, size: Rems, color: Rgba) -> AnyElement {
    let svg = icon(Icon::StatusRunning, size).text_color(color);
    chasm_ui::spin::spinner_with_style(Icon::StatusRunning.path(), style, color, svg)
}

pub use chasm_ui::spin::{
    Spinners, caret, covers_ink, forget_spin_scope, ink_frame, paint_caret, pulse, pulse_fill,
    shimmer, spin_scope, visible_spinners,
};

/// The app's icons, then `chasm-ui`'s.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match ICONS.iter().find(|(name, _)| *name == path) {
            Some((_, bytes)) => Ok(Some(Cow::Borrowed(*bytes))),
            None => chasm_ui::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut list = chasm_ui::assets::Assets.list(path)?;
        list.extend(
            ICONS
                .iter()
                .filter(|(name, _)| name.starts_with(path))
                .map(|(name, _)| SharedString::new_static(name)),
        );
        Ok(list)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    use chasm_ui::spin::SPIN_FRAME;
    use gpui::{
        Context, Entity, Render, TestAppContext, VisualTestContext, Window, WindowVisibility, div,
        px, relative, size,
    };

    use super::*;

    #[test]
    fn every_icon_a_status_bar_item_can_name_has_a_file() {
        let missing: Vec<_> = (chasm_model::status_bar::ICONS.iter())
            .filter(|name| Icon::named(name).is_none())
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
    }

    thread_local! {
        /// How many frames a spin layer drew spinners in, on this thread.
        pub static LAYER_PAINTS: Cell<usize> = const { Cell::new(0) };
        static ROW_RENDERS: Cell<usize> = const { Cell::new(0) };
    }

    pub fn layer_paints() -> usize {
        chasm_ui::spin::layer_paints()
    }

    /// A cached view with a turning spinner, as the sidebar is, or with
    /// shimmering text and a caret, as a chat with a turn running is.
    struct Rows {
        running: bool,
        text: bool,
        caret_only: bool,
        /// Something opaque in the view, over its ink.
        covered: bool,
    }

    impl Render for Rows {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            ROW_RENDERS.with(|n| n.set(n.get() + 1));
            let color = gpui::rgb(0x336699);
            let rows = div().size_full();
            if self.caret_only {
                let rows = rows.child(caret(size(px(7.), px(15.)), px(1.), color.into()));
                return spin_scope(cx.entity_id(), rows).into_any_element();
            }
            let rows = match (self.running, self.text) {
                // Dimmed and faded at the bottom, as a chat not in use is.
                (true, true) => rows.child(
                    ink_frame(
                        0.5,
                        div()
                            .size_full()
                            .child(shimmer("Working", color, gpui::rgb(0xffffff)))
                            .child(caret(size(px(7.), px(15.)), px(1.), color.into())),
                    )
                    .fade_bottom(px(20.), gpui::black().into()),
                ),
                (true, false) => rows.child(status_icon(
                    Icon::StatusRunning,
                    chasm_ui::tokens::icon::I14,
                    color,
                )),
                (false, _) => rows.child(status_icon(
                    Icon::StatusIdle,
                    chasm_ui::tokens::icon::I14,
                    color,
                )),
            };
            let rows = rows.relative().children(self.covered.then(cover));
            spin_scope(cx.entity_id(), rows).into_any_element()
        }
    }

    /// An opaque box over the top left, where the ink is.
    fn cover() -> gpui::Div {
        div()
            .absolute()
            .top_0()
            .left_0()
            .size(px(100.))
            .child(chasm_ui::spin::ink_cover())
    }

    struct Root {
        rows: Entity<Rows>,
        /// Something opaque over the view, before the layer.
        covered: bool,
        spinners: Entity<Spinners>,
    }

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let mut style = div().w(px(200.)).h(relative(1.));
            let style = style.style().clone();
            div()
                .size_full()
                .relative()
                .child(self.rows.clone().cached(style))
                .children(self.covered.then(cover))
                .child(self.spinners.clone())
        }
    }

    fn mount(cx: &mut TestAppContext) -> (Entity<Root>, VisualTestContext) {
        mount_with(cx, false, false)
    }

    fn mount_with(
        cx: &mut TestAppContext,
        text: bool,
        caret_only: bool,
    ) -> (Entity<Root>, VisualTestContext) {
        cx.add_window_view(|window, cx| {
            // As the shell draws again once shown.
            cx.observe_window_visibility(window, |_, _, _, cx| cx.notify())
                .detach();
            let rows = cx.new(|_| Rows {
                running: true,
                text,
                caret_only,
                covered: false,
            });
            let spinners = cx.new(|_| Spinners::new(vec![rows.entity_id()]));
            Root {
                rows,
                covered: false,
                spinners,
            }
        })
    }

    fn tick(cx: &mut VisualTestContext, frames: u32) {
        for _ in 0..frames {
            cx.advance_clock(SPIN_FRAME);
            cx.run_until_parked_with_frame();
        }
    }

    fn renders() -> usize {
        ROW_RENDERS.with(Cell::get)
    }

    #[gpui::test]
    fn ticks_turn_spinners_without_drawing_their_view(cx: &mut TestAppContext) {
        let (root, mut cx) = mount(cx);
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        let (rows, painted) = (renders(), layer_paints());
        assert!(painted > 0, "the layer drew no spinner");
        let notified = std::rc::Rc::new(Cell::new(0));
        let _observe = cx.update(|_, cx| {
            let notified = notified.clone();
            cx.observe(&root, move |_, _| notified.set(notified.get() + 1))
        });

        tick(cx, 5);
        assert!(layer_paints() >= painted + 5, "the spinner stopped turning");
        assert_eq!(renders(), rows, "a tick drew the spinner's view");
        assert_eq!(
            notified.get(),
            0,
            "a tick notified the view holding the layer"
        );

        // Notified, the view draws again and its spinner with it; gone,
        // the spinner stops turning.
        let rows = root.read_with(cx, |root, _| root.rows.clone());
        rows.update(cx, |rows, cx| {
            rows.running = false;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        let painted = layer_paints();
        tick(cx, 5);
        assert_eq!(layer_paints(), painted, "a stopped spinner kept turning");
    }

    #[gpui::test]
    fn spinners_stop_while_the_window_is_hidden(cx: &mut TestAppContext) {
        let (_root, mut cx) = mount(cx);
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        cx.simulate_visibility_change(WindowVisibility::Hidden);
        tick(cx, 2);
        let painted = layer_paints();
        tick(cx, 10);
        assert_eq!(
            layer_paints(),
            painted,
            "a hidden window's spinners kept ticking"
        );
        // Shown again, the window draws and its spinners book again.
        cx.simulate_visibility_change(WindowVisibility::Visible);
        cx.run_until_parked_with_frame();
        let shown = layer_paints();
        assert!(shown > painted, "the shown window didn't draw");
        tick(cx, 3);
        assert!(layer_paints() >= shown + 3, "the spinners didn't resume");
    }
}
