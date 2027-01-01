//! Whether pages see light or dark, by `prefers-color-scheme` and their
//! `color-scheme`: as the operating system is, whatever Chasm's theme, or
//! one of them always. One choice for every pane, kept under the
//! `browser_appearance` key of the `Workspace` topic's `display` blob.

use super::*;
use crate::display_blob;
use chasm_ui::theme;

const KEY: &str = "browser_appearance";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::shell) enum PageAppearance {
    /// As the operating system is.
    #[default]
    Auto,
    Light,
    Dark,
}

impl gpui::Global for PageAppearance {}

impl PageAppearance {
    pub(super) const ALL: [Self; 3] = [Self::Auto, Self::Light, Self::Dark];

    /// The choice in force.
    pub(super) fn get(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }

    /// The choice kept in a `display` blob; [`Self::Auto`] when it has none
    /// or isn't readable.
    pub(in crate::shell) fn parse(blob: Option<&str>) -> Self {
        match display_blob::text(blob, KEY).as_deref() {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ => Self::Auto,
        }
    }

    /// `blob` with this choice in it, no key for [`Self::Auto`], and the
    /// rest kept; `None` if `blob` isn't a JSON object, which it would lose.
    pub(in crate::shell) fn patch(self, blob: Option<&str>) -> Option<String> {
        let kept = match self {
            Self::Auto => None,
            Self::Light => Some("light"),
            Self::Dark => Some("dark"),
        };
        display_blob::with(blob, KEY, kept.map(Into::into))
    }

    /// Whether pages are dark by it now.
    pub(super) fn dark(self, cx: &App) -> bool {
        match self {
            Self::Auto => theme::system_dark(cx),
            Self::Light => false,
            Self::Dark => true,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

impl Browser {
    /// Has the page follow the choice in force and the system's setting
    /// from now on.
    pub(super) fn follow_appearance(&mut self, cx: &mut Context<Self>) {
        cx.observe_global::<PageAppearance>(|b, cx| {
            b.apply_appearance(cx);
            // The toolbar shows the choice.
            cx.notify();
        })
        .detach();
        cx.observe_global::<theme::Theme>(Self::apply_appearance)
            .detach();
        self.apply_appearance(cx);
    }

    fn apply_appearance(&mut self, cx: &mut Context<Self>) {
        self.dark = PageAppearance::get(cx).dark(cx);
        self.host.set_dark(self.dark);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_choice_round_trips_beside_the_rest_of_the_blob() {
        let other = r#"{"text_size_offset":2}"#;
        for choice in PageAppearance::ALL {
            let blob = choice.patch(Some(other)).unwrap();
            assert_eq!(PageAppearance::parse(Some(&blob)), choice);
            assert_eq!(crate::text_size::parse(Some(&blob)), 2);
            // Auto is no key at all.
            let auto = PageAppearance::Auto.patch(Some(&blob)).unwrap();
            assert_eq!(auto, other);
        }
    }
}
