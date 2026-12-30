//! Finds the code that made what is on a simulator's screen.
//!
//! # UIKit and SwiftUI
//!
//! Chasm launches the project's own debug builds ([`vet`]) with a library
//! ([`library`]) that notes the call stack of each view as it is made. When
//! asked ([`read`]), the app forks, and the child reads the views out of its
//! copy. The app itself only waits for the fork, and what goes wrong in the
//! child stays there. [`Resolver`] turns what was read into source places,
//! with the debug info the build left behind.
//!
//! # React Native
//!
//! Needs no library: [`react`] asks the app's JavaScript through Metro's
//! debugger protocol.
//!
//! # Exact lines in SwiftUI
//!
//! A SwiftUI view knows its type but not the line that placed it. A build of
//! `chasm-device-build` can have each view tagged with its line, which is
//! told as `tag` beside `node`, and [`tags`] puts the two together.

pub mod android;
mod code;
mod debug_info;
mod http;
mod library;
mod nib;
pub mod react;
mod read;
mod symbols;
mod tags;
mod views;

use chasm_device_protocol::is_invisible;

pub use debug_info::{Unfit, vet};
pub use library::{HOOKS, launch_env, library};
pub use read::{Raw, Unread, hello, read};
pub use views::{EXACT_LINES, Resolver, Shown};

/// Characters kept of a name or a text of the app's.
const TEXT: usize = 200;

/// `text` of the app's on one line, without what could disguise it.
fn plain(text: &str) -> String {
    let shown: String = (text.chars().filter(|c| !is_invisible(*c)))
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(TEXT * 2)
        .collect();
    let mut out = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = out.char_indices().nth(TEXT) {
        out.truncate(end);
        out.push('…');
    }
    out
}

/// [`plain`] text, if any is left.
fn some(text: Option<&str>) -> Option<String> {
    text.map(plain).filter(|t| !t.is_empty())
}
