//! Verifies on macOS AppKit's real main thread (with no window shown) that
//! menu items keep their key equivalents across GPUI's `validateMenuItem:`
//! calls and update when the keymap changes.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
#[path = "../src/menu_bar/macos.rs"]
mod macos;

#[cfg(target_os = "macos")]
fn main() {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    use gpui::{KeyBinding, Menu, MenuItem, OperatingSystem, OsAction, actions};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{MainThreadMarker, class, msg_send};
    use objc2_app_kit::{
        NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSMenu, NSMenuItem,
    };
    use objc2_core_foundation::CGPoint;
    use objc2_foundation::NSString;

    use macos::{Entry, Shortcut};

    actions!(
        menu_bar_macos_test,
        [
            Hide,
            HideOthers,
            Quit,
            Minimize,
            Copy,
            Undo,
            ToggleSidebar,
            ClosePane,
            CloseProject
        ]
    );

    fn collect_ns_items(
        menu: &NSMenu,
        out: &mut HashMap<String, (String, NSEventModifierFlags, bool)>,
        delegate: &AnyObject,
    ) {
        let items = menu.itemArray();
        for i in 0..items.count() {
            let item = items.objectAtIndex(i);
            if let Some(sub) = item.submenu() {
                collect_ns_items(&sub, out, delegate);
            } else if item.tag() != 0 {
                // Simulate AppKit validating the menu item (as on menu open or
                // key-equivalent dispatch).
                let ptr: *const NSMenuItem = &*item;
                // SAFETY: `delegate` is GPUI's live application delegate and
                // `ptr` is a live `NSMenuItem` on the main thread.
                let enabled: Bool = unsafe { msg_send![delegate, validateMenuItem: ptr] };
                out.insert(
                    item.title().to_string(),
                    (
                        item.keyEquivalent().to_string(),
                        item.keyEquivalentModifierMask(),
                        enabled.as_bool(),
                    ),
                );
            }
        }
    }

    fn key(spec: &str) -> Shortcut {
        Shortcut::parse(spec, OperatingSystem::Mac).expect(spec)
    }

    fn build_menus() -> Vec<Menu> {
        vec![
            Menu::new("Chasm").items([
                MenuItem::action("Hide Chasm", Hide),
                MenuItem::action("Hide Others", HideOthers),
                MenuItem::separator(),
                MenuItem::action("Quit Chasm", Quit),
            ]),
            Menu::new("File").items([
                MenuItem::action("Close Pane", ClosePane),
                MenuItem::action("Close Project", CloseProject),
            ]),
            Menu::new("Edit").items([
                MenuItem::os_action("Undo", Undo, OsAction::Undo),
                MenuItem::os_action("Copy", Copy, OsAction::Copy),
                MenuItem::submenu(
                    Menu::new("Find").items([MenuItem::action("Toggle Sidebar", ToggleSidebar)]),
                ),
            ]),
            Menu::new("Window").items([MenuItem::action("Minimize", Minimize)]),
        ]
    }

    fn perform_key_equivalent(menu: &NSMenu, key: &str, mask: NSEventModifierFlags) -> bool {
        let chars = NSString::from_str(key);
        // SAFETY: constructs a synthetic KeyDown NSEvent on the main thread
        // and dispatches it to `NSMenu.performKeyEquivalent:`.
        unsafe {
            let event: Option<Retained<NSEvent>> = msg_send![
                class!(NSEvent),
                keyEventWithType: NSEventType::KeyDown,
                location: CGPoint::ZERO,
                modifierFlags: mask,
                timestamp: 0.0_f64,
                windowNumber: 0_isize,
                context: std::ptr::null::<AnyObject>(),
                characters: &*chars,
                charactersIgnoringModifiers: &*chars,
                isARepeat: false,
                keyCode: 0_u16
            ];
            let event = event.expect("synthetic key event");
            let handled: Bool = msg_send![menu, performKeyEquivalent: &*event];
            handled.as_bool()
        }
    }

    gpui_platform::application().run(|cx| {
        let fired: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let push = |name: &'static str| {
            let fired = Rc::clone(&fired);
            move || fired.borrow_mut().push(name)
        };
        let on_hide = push("hide");
        let on_hide_others = push("hide-others");
        let on_minimize = push("minimize");
        cx.on_action(move |_: &Hide, _| on_hide());
        cx.on_action(move |_: &HideOthers, _| on_hide_others());
        cx.on_action(|_: &Quit, _| {});
        cx.on_action(move |_: &Minimize, _| on_minimize());
        cx.on_action(|_: &Copy, _| {});
        cx.on_action(|_: &Undo, _| {});
        // Only Quit has a global GPUI binding; the rest have none (or only
        // context-scoped bindings elsewhere), matching Chasm's real setup.
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);

        cx.set_menus(build_menus());
        macos::sync(&[
            (
                "Chasm",
                vec![
                    Entry::Action {
                        title: "Hide Chasm",
                        shortcut: key("cmd-h"),
                    },
                    Entry::Action {
                        title: "Hide Others",
                        shortcut: key("alt-cmd-h"),
                    },
                    Entry::Action {
                        title: "Quit Chasm",
                        shortcut: key("cmd-q"),
                    },
                ],
            ),
            (
                "File",
                vec![
                    Entry::Action {
                        title: "Close Pane",
                        shortcut: key("cmd-w"),
                    },
                    Entry::Action {
                        title: "Close Project",
                        shortcut: Shortcut::default(),
                    },
                ],
            ),
            (
                "Edit",
                vec![
                    Entry::Action {
                        title: "Undo",
                        shortcut: key("cmd-z"),
                    },
                    Entry::Action {
                        title: "Copy",
                        shortcut: key("cmd-c"),
                    },
                    Entry::Submenu {
                        title: "Find",
                        items: vec![Entry::Action {
                            title: "Toggle Sidebar",
                            shortcut: key("cmd-b"),
                        }],
                    },
                ],
            ),
            (
                "Window",
                vec![Entry::Action {
                    title: "Minimize",
                    shortcut: key("cmd-m"),
                }],
            ),
        ]);

        // Validate outside `cx.update` so GPUI's `AppCell` is not borrowed
        // when `validateMenuItem:` calls `app.try_read`.
        cx.spawn(async move |cx| {
            let mtm = MainThreadMarker::new().expect("main thread");
            let app = NSApplication::sharedApplication(mtm);
            let main_menu = app.mainMenu().expect("main menu installed");
            let delegate: *mut AnyObject = unsafe { msg_send![&*app, delegate] };
            let delegate = unsafe { delegate.as_ref() }.expect("GPUI delegate");

            let mut actual = HashMap::new();
            collect_ns_items(&main_menu, &mut actual, delegate);

            for (title, expected, expect_enabled) in [
                ("Hide Chasm", key("cmd-h"), true),
                ("Hide Others", key("alt-cmd-h"), true),
                ("Quit Chasm", key("cmd-q"), true),
                ("Close Pane", key("cmd-w"), false),
                ("Close Project", Shortcut::default(), false),
                ("Undo", key("cmd-z"), true),
                ("Copy", key("cmd-c"), true),
                ("Toggle Sidebar", key("cmd-b"), false),
                ("Minimize", key("cmd-m"), true),
            ] {
                let (k, mask, enabled) = actual
                    .get(title)
                    .unwrap_or_else(|| panic!("missing menu item {title}"));
                assert_eq!(k, &expected.key, "{title} keyEquivalent");
                assert_eq!(*mask, macos::modifier_mask(&expected), "{title} mask");
                assert_eq!(*enabled, expect_enabled, "{title} enabled");
            }

            // Keys that only the menu bar handles must actually dispatch their
            // GPUI actions through AppKit's `performKeyEquivalent:`.
            assert!(perform_key_equivalent(
                &main_menu,
                "h",
                NSEventModifierFlags::Command,
            ));
            assert!(perform_key_equivalent(
                &main_menu,
                "h",
                NSEventModifierFlags::Command | NSEventModifierFlags::Option,
            ));
            assert!(perform_key_equivalent(
                &main_menu,
                "m",
                NSEventModifierFlags::Command,
            ));
            assert_eq!(
                *fired.borrow(),
                ["hide", "hide-others", "minimize"],
                "menu-only shortcuts must dispatch their actions"
            );

            // Simulate a keymap change: unbind Close Pane and move cmd-h from
            // Hide Chasm to Close Project.
            cx.update(|cx| {
                cx.set_menus(build_menus());
                macos::sync(&[
                    (
                        "Chasm",
                        vec![
                            Entry::Action {
                                title: "Hide Chasm",
                                shortcut: Shortcut::default(),
                            },
                            Entry::Action {
                                title: "Hide Others",
                                shortcut: key("alt-cmd-h"),
                            },
                            Entry::Action {
                                title: "Quit Chasm",
                                shortcut: key("cmd-q"),
                            },
                        ],
                    ),
                    (
                        "File",
                        vec![
                            Entry::Action {
                                title: "Close Pane",
                                shortcut: Shortcut::default(),
                            },
                            Entry::Action {
                                title: "Close Project",
                                shortcut: key("cmd-h"),
                            },
                        ],
                    ),
                    (
                        "Edit",
                        vec![
                            Entry::Action {
                                title: "Undo",
                                shortcut: key("cmd-z"),
                            },
                            Entry::Action {
                                title: "Copy",
                                shortcut: key("cmd-c"),
                            },
                            Entry::Submenu {
                                title: "Find",
                                items: vec![Entry::Action {
                                    title: "Toggle Sidebar",
                                    shortcut: key("cmd-b"),
                                }],
                            },
                        ],
                    ),
                    (
                        "Window",
                        vec![Entry::Action {
                            title: "Minimize",
                            shortcut: key("cmd-m"),
                        }],
                    ),
                ]);
            });

            let main_menu = app.mainMenu().expect("updated main menu");
            let mut updated = HashMap::new();
            collect_ns_items(&main_menu, &mut updated, delegate);

            assert_eq!(updated["Close Pane"].0, "");
            assert_eq!(updated["Close Pane"].1, NSEventModifierFlags::empty());
            assert_eq!(updated["Hide Chasm"].0, "");
            assert_eq!(updated["Hide Chasm"].1, NSEventModifierFlags::empty());
            assert_eq!(updated["Close Project"].0, "h");
            assert_eq!(updated["Close Project"].1, NSEventModifierFlags::Command);
            assert_eq!(updated["Minimize"].0, "m");
            assert_eq!(updated["Minimize"].1, NSEventModifierFlags::Command);

            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}
