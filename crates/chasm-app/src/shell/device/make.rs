//! What a model of device looks like, known before any of it runs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use chasm_device_capture::Outline;

use super::geometry::Shape;

/// By model and screen. `None` where nothing says what it is.
type Outlines = Mutex<HashMap<(String, u32), Option<Arc<Outline>>>>;

/// The outline of a built-in screen of `model`, with the device upright; 0 is
/// the main one. It is read once, in some milliseconds, and [`learn`] has
/// that done before it is drawn.
pub(super) fn outline(model: &str, screen: u32) -> Option<Arc<Outline>> {
    static KNOWN: OnceLock<Outlines> = OnceLock::new();
    let known = KNOWN.get_or_init(Mutex::default);
    let of = (model.to_owned(), screen);
    let lock = || known.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(outline) = lock().get(&of) {
        return outline.clone();
    }
    let outline = read::outline(model, screen).map(Arc::new);
    lock().insert(of, outline.clone());
    outline
}

/// The main screen of `model` with the device upright.
pub(super) fn shape(model: &str) -> Option<Shape> {
    let (width, height, density) = read::screen(model)?;
    Some(Shape {
        width,
        height,
        density,
    })
}

/// Reads what is drawn of `models` first, away from the main thread.
pub(super) fn learn(models: Vec<String>) {
    for model in models {
        // The main screen before a device names it, by its usual number,
        // and the inner screen of a folding device (screenID 3).
        for screen in [0, 1, 3] {
            outline(&model, screen);
        }
    }
}

#[cfg(all(target_os = "macos", not(test)))]
use chasm_device_capture as read;

/// Models that look the same wherever the tests run.
#[cfg(any(not(target_os = "macos"), test))]
mod read {
    use super::Outline;

    pub fn outline(model: &str, _: u32) -> Option<Outline> {
        let (width, height, _) = screen(model)?;
        Some(Outline::rounded(width, height, 60.))
    }

    pub fn screen(model: &str) -> Option<(f32, f32, f32)> {
        match model {
            _ if !cfg!(test) => None,
            "iPhone 18" => Some((410., 890., 3.)),
            "iPad Air" => Some((820., 1180., 2.)),
            _ => None,
        }
    }
}
