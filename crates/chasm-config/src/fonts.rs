//! `terminal.font_family` checked against the installed fonts: each family
//! that isn't installed is a warning naming it and the family used
//! instead, and the config keeps only the installed ones. A family in use
//! that isn't monospaced is a warning too.

use std::path::Path;

use crate::yaml::{Kind, Node};
use crate::{Merge, Source, TerminalFont, scalar};

/// What the fonts named in the file are checked against.
pub trait Fonts {
    /// The font families installed, as they are named; `None` where they
    /// can't be listed. In that case explicit families are trusted and
    /// external families are skipped.
    fn installed(&self) -> Option<Vec<String>>;
    /// `family`'s installed name, matched ignoring ASCII case:
    /// `Some(Some(name))` when installed, `Some(None)` when absent, and
    /// `None` when installed fonts can't be queried.
    fn find_family(&self, family: &str) -> Option<Option<String>> {
        self.installed()
            .map(|installed| find(&installed, family).cloned())
    }
    /// Whether the installed `family` draws every character the same
    /// width.
    fn monospaced(&self, family: &str) -> bool;
}

/// The fonts of the system chasm runs on.
pub struct SystemFonts;

impl Fonts for SystemFonts {
    fn installed(&self) -> Option<Vec<String>> {
        #[cfg(target_os = "macos")]
        {
            let names = core_text::font_manager::copy_available_font_family_names();
            Some(names.iter().map(|name| name.to_string()).collect())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn find_family(&self, family: &str) -> Option<Option<String>> {
        #[cfg(target_os = "macos")]
        {
            Some(mac::find_family(family))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = family;
            None
        }
    }

    fn monospaced(&self, family: &str) -> bool {
        #[cfg(target_os = "macos")]
        {
            mac::monospaced(family)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = family;
            true
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use core_foundation::base::TCFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::set::CFSet;
    use core_foundation::string::CFString;
    use core_text::font_descriptor::{
        CTFontDescriptor, CTFontDescriptorCreateMatchingFontDescriptor, SymbolicTraitAccessors,
        kCTFontFamilyNameAttribute,
    };

    /// Looks up one installed family without enumerating every system font.
    pub(super) fn find_family(family: &str) -> Option<String> {
        // SAFETY: a constant CoreText string, retained by the wrapper.
        let attribute = unsafe { CFString::wrap_under_get_rule(kCTFontFamilyNameAttribute) };
        let name = CFString::new(family);
        let attributes = CFDictionary::from_CFType_pairs(&[(attribute.clone(), name.as_CFType())]);
        let descriptor = core_text::font_descriptor::new_from_attributes(&attributes);
        let mandatory = CFSet::from_slice(&[attribute]);
        // SAFETY: `descriptor` and `mandatory` are valid CoreFoundation objects;
        // null means no installed face matches the mandatory family attribute.
        let matched = unsafe {
            CTFontDescriptorCreateMatchingFontDescriptor(
                descriptor.as_concrete_TypeRef(),
                mandatory.as_concrete_TypeRef(),
            )
        };
        if matched.is_null() {
            return None;
        }
        // SAFETY: create-rule pointer checked non-null above.
        let matched = unsafe { CTFontDescriptor::wrap_under_create_rule(matched) };
        let found = matched.family_name();
        found.eq_ignore_ascii_case(family).then_some(found)
    }

    /// The family's regular face says it is fixed pitch, or draws `i`,
    /// `M`, `W` and `.` the same width, as fonts that don't say so do.
    pub(super) fn monospaced(family: &str) -> bool {
        // SAFETY: a constant CoreText string, retained by the wrapper.
        let attribute = unsafe { CFString::wrap_under_get_rule(kCTFontFamilyNameAttribute) };
        let name = CFString::new(family);
        let attributes = CFDictionary::from_CFType_pairs(&[(attribute, name.as_CFType())]);
        let descriptor = core_text::font_descriptor::new_from_attributes(&attributes);
        let font = core_text::font::new_from_descriptor(&descriptor, 12.);
        if font.symbolic_traits().is_monospace() {
            return true;
        }
        let advances: Vec<f64> = ['i', 'M', 'W', '.']
            .iter()
            .map(|&c| {
                let character = c as u16;
                let mut glyph = 0u16;
                // SAFETY: one character in, one glyph out; a null
                // advances array asks only for the total.
                unsafe {
                    font.get_glyphs_for_characters(&character, &mut glyph, 1);
                    font.get_advances_for_glyphs(0, &glyph, std::ptr::null_mut(), 1)
                }
            })
            .collect();
        advances.windows(2).all(|w| (w[0] - w[1]).abs() < 0.01)
    }
}

/// `family`'s name as installed, matched ignoring ASCII case.
fn find<'a>(installed: &'a [String], family: &str) -> Option<&'a String> {
    installed
        .iter()
        .find(|name| name.eq_ignore_ascii_case(family))
}

/// A family name or a list of them.
pub(crate) fn families(node: &Node) -> Result<Vec<String>, String> {
    const EXPECTED: &str = "a font family or a list of them";
    let items = match &node.kind {
        Kind::Seq(items) if items.is_empty() => {
            return Err(format!("expected {EXPECTED}, not an empty list"));
        }
        Kind::Seq(items) => items.iter().collect(),
        _ => vec![node],
    };
    items
        .into_iter()
        .map(|item| {
            let name = scalar(item, EXPECTED)?.trim().to_owned();
            if name.is_empty() {
                return Err(format!("expected {EXPECTED}, not an empty string"));
            }
            Ok(name)
        })
        .collect()
}

fn alacritty(home: &Path, xdg: &Path) -> Option<String> {
    let path = [
        xdg.join("alacritty/alacritty.toml"),
        xdg.join("alacritty.toml"),
        home.join(".config/alacritty/alacritty.toml"),
        home.join(".alacritty.toml"),
    ]
    .into_iter()
    .find(|p| p.exists())?;
    let config: toml::Table = toml::from_str(&crate::ghostty::read_file(&path)?).ok()?;
    Some(
        config
            .get("font")?
            .get("normal")?
            .get("family")?
            .as_str()?
            .to_owned(),
    )
}

/// The installed monospaced families another terminal's config names:
/// Ghostty's, all of them while terminals follow it, else its first usable
/// one, else Alacritty's.
fn inherited(
    env: &crate::ghostty::Env,
    ghostty: Option<&crate::ghostty::Config>,
    follow: bool,
    usable: impl Fn(&str) -> Option<String>,
) -> Option<(Source, Vec<String>)> {
    let families = ghostty.map_or(&[][..], |g| &g.font_family[..]);
    let mut found: Vec<String> = Vec::new();
    for name in families.iter().filter_map(|family| usable(family)) {
        if !found.contains(&name) {
            found.push(name);
        }
        if !follow {
            break;
        }
    }
    if !found.is_empty() {
        return Some((Source::Ghostty, found));
    }
    if follow {
        return None;
    }
    usable(&alacritty(&env.home, &env.xdg)?).map(|name| (Source::Alacritty, vec![name]))
}

impl Merge<'_> {
    /// Keeps the installed families of the `terminal.font_family` in
    /// force, warning about each of the others. Only file loads pass an
    /// environment to look for an inherited default; `follow` takes every
    /// usable family of Ghostty's.
    pub(crate) fn check_fonts(
        &mut self,
        env: Option<&crate::ghostty::Env>,
        ghostty: Option<&crate::ghostty::Config>,
        follow: bool,
    ) {
        let fonts = self.fonts;
        let (label, lines) = self.font_lines.take().unwrap_or_default();
        let font = &mut self.config.terminal.font;
        let mut found: Vec<String> = Vec::new();
        let mut first_line = None;
        let mut missing = Vec::new();
        for (family, line) in font.family.iter().zip(lines) {
            let Some(matched) = fonts.find_family(family) else {
                return;
            };
            match matched {
                Some(name) if !found.contains(&name) => {
                    first_line.get_or_insert(line);
                    found.push(name);
                }
                Some(_) => {}
                None => missing.push((family.clone(), line)),
            }
        }
        let proportional = (found.first())
            .filter(|first| !fonts.monospaced(first))
            .cloned();
        if found.is_empty() {
            self.sources.remove(TerminalFont::FAMILY_KEY);
            let usable = |family: &str| {
                let name = fonts.find_family(family)??;
                fonts.monospaced(&name).then_some(name)
            };
            if let Some((source, names)) =
                env.and_then(|env| inherited(env, ghostty, follow, usable))
            {
                self.sources.insert(TerminalFont::FAMILY_KEY, source);
                found = names;
            }
        }
        let used = match found.first() {
            Some(first) => format!("{first:?}"),
            None => "the built-in font".to_owned(),
        };
        font.family = found;
        for (family, line) in missing {
            self.warning(
                line,
                &label,
                format!("font family {family:?} is not installed; using {used}"),
            );
        }
        if let (Some(family), Some(line)) = (proportional, first_line) {
            self.warning(
                line,
                &label,
                format!(
                    "font family {family:?} is not monospaced, so terminal columns won't line up"
                ),
            );
        }
    }

    /// Remembers where the `terminal.font_family` in force was written.
    pub(crate) fn note_font_family(&mut self, node: &Node, label: &str) {
        let lines = match &node.kind {
            Kind::Seq(items) => items.iter().map(|item| item.line).collect(),
            _ => vec![node.line],
        };
        self.font_lines = Some((label.to_owned(), lines));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn single_family_lookup_matches_installed_list() {
        assert_eq!(
            SystemFonts.find_family("menlo"),
            Some(Some("Menlo".to_owned()))
        );
        assert_eq!(
            SystemFonts.find_family("ChasmNonexistentFontFamily"),
            Some(None)
        );
    }
}
