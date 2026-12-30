//! Applies Chasm's menu bar shortcuts directly to AppKit's `NSMenuItem`s and
//! preserves them across GPUI's `validateMenuItem:` calls.

use std::borrow::Cow;

/// A parsed menu key equivalent and its modifiers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Shortcut {
    pub(crate) key: String,
    pub(crate) command: bool,
    pub(crate) control: bool,
    pub(crate) option: bool,
    pub(crate) shift: bool,
}

impl Shortcut {
    pub(crate) fn parse(key: &str, os: gpui::OperatingSystem) -> Option<Self> {
        let stroke = gpui::Keystroke::parse_with_os(key, os).ok()?;
        Some(Self {
            key: key_to_menu_equivalent(&stroke.key).into_owned(),
            command: stroke.modifiers.platform,
            control: stroke.modifiers.control,
            option: stroke.modifiers.alt,
            shift: stroke.modifiers.shift,
        })
    }
}

/// An action or submenu item built from the menu table, in order, with the
/// shortcut it should carry on macOS.
pub(crate) enum Entry {
    Action {
        title: &'static str,
        shortcut: Shortcut,
    },
    Submenu {
        #[cfg(target_os = "macos")]
        title: &'static str,
        items: Vec<Entry>,
    },
}

/// Maps a GPUI key name to the character AppKit expects in
/// `NSMenuItem.keyEquivalent`, matching `gpui_platform_macos::events`.
pub(crate) fn key_to_menu_equivalent(key: &str) -> Cow<'_, str> {
    let code: u16 = match key {
        "space" => b' ' as u16,
        "enter" => 0x000d,
        "tab" => 0x0009,
        "backspace" => 0x0008,
        "escape" => 0x001b,
        "up" => 0xf700,
        "down" => 0xf701,
        "left" => 0xf702,
        "right" => 0xf703,
        "f1" => 0xf704,
        "f2" => 0xf705,
        "f3" => 0xf706,
        "f4" => 0xf707,
        "f5" => 0xf708,
        "f6" => 0xf709,
        "f7" => 0xf70a,
        "f8" => 0xf70b,
        "f9" => 0xf70c,
        "f10" => 0xf70d,
        "f11" => 0xf70e,
        "f12" => 0xf70f,
        "f13" => 0xf710,
        "f14" => 0xf711,
        "f15" => 0xf712,
        "f16" => 0xf713,
        "f17" => 0xf714,
        "f18" => 0xf715,
        "f19" => 0xf716,
        "f20" => 0xf717,
        "f21" => 0xf718,
        "f22" => 0xf719,
        "f23" => 0xf71a,
        "f24" => 0xf71b,
        "f25" => 0xf71c,
        "f26" => 0xf71d,
        "f27" => 0xf71e,
        "f28" => 0xf71f,
        "f29" => 0xf720,
        "f30" => 0xf721,
        "f31" => 0xf722,
        "f32" => 0xf723,
        "f33" => 0xf724,
        "f34" => 0xf725,
        "f35" => 0xf726,
        "delete" => 0x007f,
        "home" => 0xf729,
        "end" => 0xf72b,
        "pageup" => 0xf72c,
        "pagedown" => 0xf72d,
        "insert" => 0xf746,
        _ => return Cow::Borrowed(key),
    };
    Cow::Owned(String::from_utf16(&[code]).expect("valid UTF-16 code unit"))
}

#[cfg(target_os = "macos")]
mod appkit {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::OnceLock;

    use objc2::runtime::{AnyObject, Bool, Imp, Sel};
    use objc2::{MainThreadMarker, msg_send, sel};
    use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
    use objc2_foundation::NSString;

    use super::{Entry, Shortcut};

    type ValidateMenuItem = extern "C-unwind" fn(&AnyObject, Sel, *mut NSMenuItem) -> Bool;

    static ORIGINAL_VALIDATE: OnceLock<ValidateMenuItem> = OnceLock::new();

    thread_local! {
        /// Key equivalents for the current main menu's items, keyed by GPUI's
        /// `NSMenuItem.tag`. Main-thread only, as AppKit menus are.
        static SHORTCUTS: RefCell<HashMap<isize, Shortcut>> = RefCell::new(HashMap::new());
    }

    /// Applies `menus`' shortcuts to AppKit's current main menu and ensures
    /// GPUI's `validateMenuItem:` preserves them.
    pub(crate) fn sync(menus: &[(&str, Vec<Entry>)]) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let Some(main_menu) = app.mainMenu() else {
            return;
        };
        // SAFETY: `sharedApplication` is live on the main thread.
        let delegate: *mut AnyObject = unsafe { msg_send![&*app, delegate] };
        if let Some(delegate) = unsafe { delegate.as_ref() } {
            install_validate_hook(delegate);
        }

        let mut tags = HashMap::new();
        let top_items = main_menu.itemArray();
        let mut top_idx = 0usize;
        for (name, entries) in menus {
            while top_idx < top_items.count() {
                let ns_item = top_items.objectAtIndex(top_idx);
                top_idx += 1;
                if let Some(submenu) = ns_item.submenu()
                    && submenu.title().to_string() == *name
                {
                    sync_submenu(&submenu, entries, &mut tags);
                    break;
                }
            }
        }
        SHORTCUTS.with(|map| *map.borrow_mut() = tags);
    }

    fn sync_submenu(menu: &NSMenu, entries: &[Entry], tags: &mut HashMap<isize, Shortcut>) {
        let ns_items = menu.itemArray();
        let mut idx = 0usize;
        for entry in entries {
            match entry {
                Entry::Submenu { title, items } => {
                    while idx < ns_items.count() {
                        let ns_item = ns_items.objectAtIndex(idx);
                        idx += 1;
                        if let Some(submenu) = ns_item.submenu()
                            && ns_item.title().to_string() == *title
                        {
                            sync_submenu(&submenu, items, tags);
                            break;
                        }
                    }
                }
                Entry::Action { title, shortcut } => {
                    while idx < ns_items.count() {
                        let ns_item = ns_items.objectAtIndex(idx);
                        idx += 1;
                        let tag = ns_item.tag();
                        if tag != 0 && ns_item.title().to_string() == *title {
                            apply_shortcut(&ns_item, shortcut);
                            tags.insert(tag, shortcut.clone());
                            break;
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn modifier_mask(shortcut: &Shortcut) -> NSEventModifierFlags {
        let mut mask = NSEventModifierFlags::empty();
        mask.set(NSEventModifierFlags::Command, shortcut.command);
        mask.set(NSEventModifierFlags::Control, shortcut.control);
        mask.set(NSEventModifierFlags::Option, shortcut.option);
        mask.set(NSEventModifierFlags::Shift, shortcut.shift);
        mask
    }

    fn apply_shortcut(item: &NSMenuItem, shortcut: &Shortcut) {
        let key = NSString::from_str(&shortcut.key);
        let mask = modifier_mask(shortcut);
        if item.keyEquivalent() != key || item.keyEquivalentModifierMask() != mask {
            item.setKeyEquivalent(&key);
            item.setKeyEquivalentModifierMask(mask);
        }
    }

    fn install_validate_hook(delegate: &AnyObject) {
        ORIGINAL_VALIDATE.get_or_init(|| {
            let method = delegate
                .class()
                .instance_method(sel!(validateMenuItem:))
                .expect("GPUI application delegate implements validateMenuItem:");
            // SAFETY: `validate_menu_item` matches `-validateMenuItem:`'s
            // Objective-C signature, and `set_implementation` returns the
            // previous `Imp` with the same signature.
            unsafe {
                let prev = method.set_implementation(std::mem::transmute::<ValidateMenuItem, Imp>(
                    validate_menu_item,
                ));
                std::mem::transmute::<Imp, ValidateMenuItem>(prev)
            }
        });
    }

    extern "C-unwind" fn validate_menu_item(
        this: &AnyObject,
        sel: Sel,
        item: *mut NSMenuItem,
    ) -> Bool {
        let orig = *ORIGINAL_VALIDATE.wait();
        let enabled = orig(this, sel, item);
        // SAFETY: AppKit passes a live NSMenuItem or null.
        if let Some(item) = unsafe { item.as_ref() } {
            SHORTCUTS.with(|map| {
                if let Some(shortcut) = map.borrow().get(&item.tag()) {
                    apply_shortcut(item, shortcut);
                }
            });
        }
        enabled
    }
}

#[cfg(target_os = "macos")]
#[allow(unused_imports)]
pub(crate) use appkit::{modifier_mask, sync};
