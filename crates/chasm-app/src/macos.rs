use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use gpui::{App, Task, Window};
use objc2_app_kit::{NSView, NSWindowOcclusionState};
use objc2_quartz_core::{CALayer, CAMetalLayer};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// GPUI's AppKit view, borrowed from the window on the main thread.
/// Whether the app is the frontmost one.
pub(crate) fn is_frontmost() -> bool {
    objc2::MainThreadMarker::new()
        .is_some_and(|main| objc2_app_kit::NSApplication::sharedApplication(main).isActive())
}

/// The display name of the system's default web browser, if LaunchServices
/// knows it.
pub(crate) fn default_browser_name() -> Option<String> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSString, NSURL};

    let probe = NSURL::URLWithString(&NSString::from_str("http://localhost"))?;
    let app = NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(&probe)?;
    let path = app.path()?.to_string();
    let stem = std::path::Path::new(&path).file_stem()?.to_str()?.trim();
    (!stem.is_empty()).then(|| stem.to_owned())
}

pub(crate) fn ns_view(window: &Window) -> Result<&NSView> {
    let handle = HasWindowHandle::window_handle(window).map_err(|e| anyhow!("{e}"))?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        bail!("not an AppKit window");
    };
    // SAFETY: GPUI supplies its live NSView as the AppKit window handle.
    Ok(unsafe { handle.ns_view.cast::<NSView>().as_ref() })
}

const TRIM_DELAY: Duration = Duration::from_millis(500);

pub(crate) fn trim_occluded_drawables(window: &Window, cx: &App) {
    let mut pending = schedule_trim(window, cx);
    window
        .observe_window_visibility(move |_, window, cx| {
            // Dropping the previous task cancels its timer across rapid
            // hide/show/hide cycles, even if the window ends up hidden.
            drop(pending.take());
            pending = schedule_trim(window, cx);
        })
        .detach();
}

fn schedule_trim(window: &Window, cx: &App) -> Option<Task<()>> {
    if window.is_visible() {
        return None;
    }
    Some(window.spawn(cx, async |cx| {
        cx.background_executor().timer(TRIM_DELAY).await;
        let _ = cx.update(|window, _| trim_if_occluded(window));
    }))
}

fn trim_if_occluded(window: &Window) {
    #[cfg(test)]
    tests::ATTEMPTS.with(|n| n.set(n.get() + 1));
    let Ok(view) = ns_view(window) else { return };
    let Some(native) = view.window() else { return };
    // AppKit can expose the window before GPUI delivers its visibility change.
    if !native
        .occlusionState()
        .contains(NSWindowOcclusionState::Visible)
        && let Some(layer) = view.layer()
    {
        trim_layer(&layer);
    }
}

fn trim_layer(layer: &CALayer) {
    if let Some(metal) = layer.downcast_ref::<CAMetalLayer>() {
        // Changing the texture usage lets QuartzCore retire unused drawables.
        // Pool reclamation is an OS implementation detail. Restore the original
        // usage before GPUI asks for its next drawable.
        let original = metal.framebufferOnly();
        metal.setFramebufferOnly(!original);
        metal.setFramebufferOnly(original);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use gpui::WindowVisibility::{Hidden, Visible};

    use super::*;

    thread_local! {
        pub(super) static ATTEMPTS: Cell<usize> = const { Cell::new(0) };
    }

    #[gpui::test]
    fn trim_once_per_sustained_occlusion(cx: &mut gpui::TestAppContext) {
        let mut cx = cx.add_empty_window();
        let cx = &mut cx;
        cx.update(|window, cx| trim_occluded_drawables(window, cx));
        let attempts = || ATTEMPTS.with(Cell::get);
        let before = attempts();
        cx.deactivate_window();
        cx.advance_clock(TRIM_DELAY * 2);
        assert_eq!(attempts(), before);

        cx.simulate_visibility_change(Hidden);
        cx.advance_clock(TRIM_DELAY / 2);
        cx.simulate_visibility_change(Visible);
        cx.advance_clock(TRIM_DELAY * 2);
        assert_eq!(attempts(), before);

        // A second hide gets a full delay of its own.
        cx.simulate_visibility_change(Hidden);
        cx.advance_clock(TRIM_DELAY / 2);
        cx.simulate_visibility_change(Visible);
        cx.simulate_visibility_change(Hidden);
        cx.advance_clock(TRIM_DELAY / 2);
        assert_eq!(attempts(), before);
        cx.advance_clock(TRIM_DELAY / 2);
        assert_eq!(attempts(), before + 1);
        cx.advance_clock(TRIM_DELAY * 2);
        assert_eq!(attempts(), before + 1);

        cx.simulate_visibility_change(Visible);
        cx.simulate_visibility_change(Hidden);
        cx.advance_clock(TRIM_DELAY);
        assert_eq!(attempts(), before + 2);
    }
}
