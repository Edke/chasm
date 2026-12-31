//! Every key binding of the window, bound in one place: gpui lets bindings
//! added later win in a context both name, so their order is part of what
//! they do.

use std::rc::Rc;

use chasm_config::parse_key;
use gpui::{
    Action, App, KeyBinding as GpuiBinding, KeyBindingContextPredicate, Keystroke, NoAction,
};

use crate::keymap::{self, KEY_OS, Keymap};
use crate::prefix::{ArmPrefix, Cmd, Run};

/// Where a key bound by [`apply`] works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    /// The shell, a terminal included, the composer and History's search.
    Everywhere,
    /// The same but a terminal, whose program owns ⌃ and ⌥ chords, and
    /// the composer's completion menu.
    NotTerminal,
}

/// Appends `key`, as the config spells it, to `action` in `context`; a key
/// or context gpui can't read binds nothing.
fn push_bind<A: Action>(out: &mut Vec<GpuiBinding>, cx: &App, key: &str, action: A, context: &str) {
    push_bind_boxed(out, cx, key, Box::new(action), context);
}

/// Gives `key` back to whatever had it before a binding took it: the editor's
/// own action in an editor, nothing elsewhere.
fn push_unbind(out: &mut Vec<GpuiBinding>, cx: &App, key: &str, context: &str) {
    let editor = (context.ends_with("> Editor"))
        .then(|| Keystroke::parse_with_os(key, KEY_OS).ok())
        .flatten()
        .and_then(|k| chasm_editor::action_for(&k));
    push_bind_boxed(
        out,
        cx,
        key,
        editor.unwrap_or_else(|| Box::new(NoAction)),
        context,
    );
}

fn push_bind_boxed(
    out: &mut Vec<GpuiBinding>,
    cx: &App,
    key: &str,
    action: Box<dyn Action>,
    context: &str,
) {
    let Ok(predicate) = KeyBindingContextPredicate::parse(context) else {
        return;
    };
    let binding = GpuiBinding::load(key, action, Some(Rc::new(predicate)), false, None, cx);
    if let Ok(binding) = binding {
        out.push(binding);
    }
}

/// Binds every key that doesn't depend on the config: the editor's, the
/// terminals', the lists', sheets' and dialogs', and the keys the app owns,
/// with the composer's `composer` keys among them. Bindings added later
/// win in a context both name, so the editor goes first.
pub fn bind_static(composer: &[(String, Option<&'static str>)], cx: &mut App) {
    chasm_ui::menu::init(cx);
    chasm_ui::selectable::init(cx);
    chasm_editor::init(cx);
    crate::chat::composer::bind_fixed(cx);
    // The composer's keys, over the editor's, under the completion menu's.
    let mut composer_bindings = Vec::with_capacity(composer.len());
    for (key, command) in composer {
        match command {
            Some(name) => {
                for ctx in crate::chat::composer::contexts(name) {
                    push_bind_boxed(
                        &mut composer_bindings,
                        cx,
                        key,
                        crate::chat::composer::action(name),
                        ctx,
                    );
                }
            }
            // A key the file gave back is the editor's own action again.
            None => push_unbind(&mut composer_bindings, cx, key, "Composer > Editor"),
        }
    }
    if !composer_bindings.is_empty() {
        cx.bind_keys(composer_bindings);
    }
    crate::chat::composer::bind_menu(cx);
    crate::chat::find::init(cx);
    crate::chat::launch::init(cx);
    crate::chat::viewer::init(cx);
    crate::chat::markup::init(cx);
    crate::chat::output_view::init(cx);
    crate::chat::minimap::init(cx);
    crate::remove_worktree::init(cx);
    crate::cleanup::init(cx);
    crate::chat::rewind::init(cx);
    crate::close_project::init(cx);
    crate::rebase_busy::init(cx);
    crate::shell::init_replace_device(cx);
    crate::prompt::init(cx);
    crate::open_folder::init(cx);
    crate::root_sheet::init(cx);
    crate::servers::init(cx);
    crate::updates::sheet::init(cx);
    crate::changes::init(cx);
    crate::chooser::init(cx);
    crate::file_search_window::init(cx);
    crate::theme_picker::init(cx);
    crate::transfer::sheet::init(cx);
    crate::history::init(cx);
    crate::settings::init(cx);
    crate::shell::automation_editor::init(cx);
    crate::usage::init(cx);
    crate::history::delete::init(cx);
    crate::tabs::init(cx);
    crate::shell::bind_static(cx);
    chasm_terminal_view::bind_keys(cx);
}

/// Rebuilds gpui's key bindings for `keymap`: all of them cleared, the
/// static ones bound again, then the prefix key, the direct keys and the
/// composer's. Nothing of an earlier keymap survives, and an armed prefix
/// is left to the caller to cancel.
pub fn apply(keymap: &Keymap, cx: &mut App) {
    keymap::set_current(keymap, cx);
    // A terminal's find bar names the keys of the app's find commands.
    cx.set_global(chasm_terminal_view::FindKeys {
        older: keymap.shortcut(Cmd::FindNext),
        newer: keymap.shortcut(Cmd::FindPrev),
    });
    cx.clear_key_bindings();
    bind_static(keymap.composer_bindings(), cx);
    // ⌘ and ⌃ shortcuts and the prefix don't run while the prefix is armed,
    // its next key being its own, or while the chooser is open.
    let guarded = format!(
        "Shell && !{} && !{} && !{}",
        crate::prefix::KEY_CONTEXT,
        crate::chooser::KEY_CONTEXT,
        crate::switcher::KEY_CONTEXT
    );
    let anywhere = format!(
        "Shell && !{} && !{}",
        crate::prefix::KEY_CONTEXT,
        crate::switcher::KEY_CONTEXT
    );
    let history_field = format!("{} > Editor", crate::history::KEY_CONTEXT);
    let not_terminal = format!("{guarded} && !{}", chasm_terminal_view::KEY_CONTEXT);
    let contexts = |reach: Reach| -> Vec<String> {
        match reach {
            Reach::Everywhere => vec![
                guarded.clone(),
                "Composer > Editor".to_owned(),
                history_field.clone(),
            ],
            Reach::NotTerminal => vec![
                not_terminal.clone(),
                "Composer && !Completion > Editor".to_owned(),
            ],
        }
    };
    let mut bindings = Vec::new();
    for (key, cmd) in keymap.direct_keys() {
        // The terminal's own action, so a key it doesn't take goes on to
        // the program.
        if let Cmd::TerminalScroll(scroll) = cmd {
            push_bind(
                &mut bindings,
                cx,
                key,
                scroll,
                chasm_terminal_view::KEY_CONTEXT,
            );
            continue;
        }
        // The shell passes it on while no text is selected.
        if cmd.terminal_only() {
            push_bind(
                &mut bindings,
                cx,
                key,
                Run(cmd),
                chasm_terminal_view::KEY_CONTEXT,
            );
            continue;
        }
        let reach = if chasm_config::terminal_direct(key) {
            Reach::Everywhere
        } else {
            Reach::NotTerminal
        };
        for ctx in contexts(reach) {
            // A web page or a device's app keeps the key as a terminal's
            // program does.
            let ctx = match (cmd, reach) {
                (Cmd::ToggleSteps, Reach::NotTerminal) => {
                    format!("{ctx} && !Browser && !Device")
                }
                _ => ctx,
            };
            push_bind(&mut bindings, cx, key, Run(cmd), &ctx);
        }
        // Pressed again in the window chooser, its key lists every
        // profile's windows, or the profile shown's again.
        if cmd == Cmd::ChooseWindow {
            let field = format!("{} > Editor", crate::chooser::KEY_CONTEXT);
            for ctx in [crate::chooser::KEY_CONTEXT, field.as_str()] {
                push_bind(&mut bindings, cx, key, crate::chooser::ToggleProfiles, ctx);
            }
        }
        // And in the project picker, its key goes to the next machine.
        if cmd == Cmd::OpenProject {
            let field = format!("{} > Editor", crate::chooser::KEY_CONTEXT);
            for ctx in [crate::chooser::KEY_CONTEXT, field.as_str()] {
                push_bind(&mut bindings, cx, key, crate::chooser::NextMachine, ctx);
            }
        }
        // In the file picker and the search of the files, the editor's key
        // opens what is chosen there.
        if cmd == Cmd::OpenInEditor
            && let Ok(pressed) = parse_key(key)
        {
            let contexts = (crate::file_picker::EDIT_CONTEXTS.iter())
                .chain(&crate::file_search_window::CONTEXTS);
            for ctx in contexts {
                let edit = crate::file_picker::EditFile(pressed.key.clone());
                push_bind(&mut bindings, cx, key, edit, ctx);
            }
        }
    }
    if !bindings.is_empty() {
        cx.bind_keys(bindings);
    }

    crate::shell::bind_browser_keys(|key| keymap.takes(key), |key| keymap.file_binds(key), cx);

    // The prefix key, in editors too. Without one, ⌃F and the rest are the
    // editor's and the terminals' again.
    if let Some(key) = keymap.prefix_key.as_deref() {
        let mut prefix_bindings = Vec::with_capacity(3);
        push_bind(&mut prefix_bindings, cx, key, ArmPrefix, &anywhere);
        for ctx in ["Composer > Editor", history_field.as_str()] {
            push_bind(&mut prefix_bindings, cx, key, ArmPrefix, ctx);
        }
        cx.bind_keys(prefix_bindings);
    }

    // Rebuild the menu bar and apply this keymap's shortcuts to it.
    crate::menu_bar::refresh(keymap, cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chasm_config::canonical;
    use chasm_editor::by_platform;
    use chasm_protocol::layout::Direction;
    use chasm_protocol::{Interaction, SendMode};
    use chasm_terminal_view::Scroll;

    /// The keymap `yaml` makes, which must parse without a diagnostic.
    fn configured(yaml: &str) -> Keymap {
        let parsed = chasm_config::parse(yaml, "", std::path::Path::new("/"));
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let config = parsed.config.unwrap();
        Keymap::new(&Interaction {
            keys: config.keys,
            scripts: config.scripts,
            popups: config.popups,
            popup_sizes: config.popup_sizes,
            ..Default::default()
        })
    }
    fn assert_send(cx: &mut gpui::VisualTestContext, key: &str, body: &str, mode: SendMode) {
        cx.simulate_keystrokes(key);
        cx.update(|_, cx| {
            let sends: Vec<_> = crate::sync::SyncHub::global(cx)
                .read(cx)
                .acted()
                .iter()
                .filter_map(|(_, action)| match action {
                    chasm_protocol::Action::Send { text, mode, .. } => Some((text.as_str(), *mode)),
                    _ => None,
                })
                .collect();
            assert_eq!(sends, [(body, mode)]);
        });
    }

    fn running_composer(cx: &mut gpui::TestAppContext, map: Keymap) -> gpui::VisualTestContext {
        use crate::chat::fixtures::{asked, running_live};
        let (_, mut window_cx) = asked(cx, running_live());
        let cx = &mut window_cx;
        cx.update(|_, cx| apply(&map, cx));
        cx.simulate_input("one");
        window_cx
    }

    #[gpui::test]
    fn enter_steers_and_shift_enter_inserts_a_newline(cx: &mut gpui::TestAppContext) {
        let mut cx = running_composer(cx, Keymap::default());
        let cx = &mut cx;
        cx.simulate_keystrokes("shift-enter");
        cx.simulate_input("two");
        assert_send(cx, "enter", "one\ntwo", SendMode::Steer);
    }

    #[gpui::test]
    fn option_enter_queues_a_follow_up(cx: &mut gpui::TestAppContext) {
        let mut cx = running_composer(cx, Keymap::default());
        let cx = &mut cx;
        assert_send(cx, "alt-enter", "one", SendMode::Queue);
    }

    #[gpui::test]
    fn idle_enter_sends_a_normal_prompt(cx: &mut gpui::TestAppContext) {
        use crate::chat::fixtures::asked;
        use crate::fixtures::live;
        let (_, mut cx) = asked(cx, live(1, ""));
        let cx = &mut cx;
        cx.update(|_, cx| apply(&Keymap::default(), cx));
        cx.simulate_input("one");
        assert_send(cx, "enter", "one", SendMode::Queue);
    }

    #[gpui::test]
    fn unbound_enter_edits_and_a_custom_key_sends(cx: &mut gpui::TestAppContext) {
        let map = configured(
            "keys:\n  composer:\n    enter: none\n    alt-enter: none\n    cmd-enter: send\n",
        );
        let mut cx = running_composer(cx, map);
        let cx = &mut cx;
        cx.simulate_keystrokes("enter alt-enter");
        cx.simulate_input("two");
        assert_send(cx, "cmd-enter", "one\ntwo", SendMode::Queue);
    }

    #[test]
    fn applying_a_keymap_replaces_the_bindings_instead_of_adding_to_them() {
        let cx = gpui::TestAppContext::single();
        let count =
            |cx: &gpui::TestAppContext| cx.update(|cx| cx.key_bindings().borrow().bindings().len());
        cx.update(|cx| apply(&Keymap::default(), cx));
        let with_prefix = count(&cx);
        cx.update(|cx| apply(&Keymap::default(), cx));
        assert_eq!(count(&cx), with_prefix, "the same keymap binds the same");
        // No prefix: ⌃F is nobody's but the editor's and the terminal's.
        cx.update(|cx| apply(&configured("keys:\n  prefix_key: none\n"), cx));
        let without = count(&cx);
        assert!(without < with_prefix);
        cx.update(|cx| apply(&Keymap::default(), cx));
        assert_eq!(count(&cx), with_prefix, "turning it back on binds it again");
    }

    /// The shell with a focused terminal in it whose key-down listener
    /// takes every key, as a program reading raw input would.
    struct ShellOverTerminal {
        focus: gpui::FocusHandle,
        ran: Vec<Cmd>,
        typed: Vec<String>,
    }

    impl gpui::Render for ShellOverTerminal {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            use gpui::{InteractiveElement, ParentElement, Styled};
            gpui::div()
                .key_context("Shell")
                .size_full()
                .on_action(cx.listener(|this, run: &Run, _, _| this.ran.push(run.0)))
                .child(
                    gpui::div()
                        .key_context(chasm_terminal_view::KEY_CONTEXT)
                        .track_focus(&self.focus)
                        .size_full()
                        .on_key_down(cx.listener(|this, e: &gpui::KeyDownEvent, _, cx| {
                            this.typed.push(e.keystroke.key.clone());
                            cx.stop_propagation();
                        })),
                )
        }
    }

    #[gpui::test]
    fn a_focused_terminal_leaves_the_direct_focus_keys_to_the_shell(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| apply(&Keymap::default(), cx));
        let (view, mut vcx) = cx.add_window_view(|_, cx| ShellOverTerminal {
            focus: cx.focus_handle(),
            ran: Vec::new(),
            typed: Vec::new(),
        });
        let vcx = &mut vcx;
        vcx.update(|window, cx| {
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx);
        });
        #[cfg(not(target_os = "macos"))]
        let keys = [
            ("ctrl-shift-h", Direction::Left),
            ("ctrl-shift-j", Direction::Down),
            ("ctrl-shift-k", Direction::Up),
            ("ctrl-shift-l", Direction::Right),
        ];
        #[cfg(target_os = "macos")]
        let keys = [
            ("ctrl-cmd-h", Direction::Left),
            ("ctrl-cmd-j", Direction::Down),
            ("ctrl-cmd-k", Direction::Up),
            ("ctrl-cmd-l", Direction::Right),
            ("ctrl-cmd-left", Direction::Left),
            ("ctrl-cmd-down", Direction::Down),
            ("ctrl-cmd-up", Direction::Up),
            ("ctrl-cmd-right", Direction::Right),
            ("alt-cmd-up", Direction::Up),
        ];
        for (key, _) in keys {
            vcx.simulate_keystrokes(key);
        }
        vcx.simulate_keystrokes(by_platform!("cmd-[ cmd-] alt-cmd-[ alt-cmd-] shift-cmd-[ shift-cmd-]","ctrl-pageup ctrl-pagedown ctrl-shift-pageup ctrl-shift-pagedown ctrl-shift-tab ctrl-tab"));
        vcx.simulate_keystrokes(
            "k alt-up alt-down enter alt-enter ctrl-c ctrl-v ctrl-z ctrl-y ctrl-r ctrl-w alt-b alt-pageup alt-pagedown ctrl-o",
        );
        view.read_with(vcx, |view, _| {
            let mut want: Vec<Cmd> = keys.iter().map(|(_, d)| Cmd::Focus(*d)).collect();
            want.extend([
                Cmd::Navigate { forward: false },
                Cmd::Navigate { forward: true },
                Cmd::Cycle { forward: false },
                Cmd::Cycle { forward: true },
                Cmd::StepTab { forward: false },
                Cmd::StepTab { forward: true },
            ]);
            assert_eq!(view.ran, want);
            assert_eq!(
                view.typed,
                [
                    "k", "up", "down", "enter", "enter", "c", "v", "z", "y", "r", "w", "b",
                    "pageup", "pagedown", "o"
                ]
            );
        });
    }

    /// The key that sends a terminal's selection is bound there alone: in the
    /// composer it still sends the draft.
    #[gpui::test]
    fn the_key_that_sends_a_selection_is_the_terminals(cx: &mut gpui::TestAppContext) {
        const KEY: &str = by_platform!("cmd-enter", "ctrl-alt-enter");
        let contexts = |cx: &mut gpui::TestAppContext| -> Vec<(String, String)> {
            cx.update(|cx| {
                (cx.key_bindings().borrow().bindings())
                    .filter(|b| {
                        let run = b.action().as_any().downcast_ref::<Run>();
                        run.is_some_and(|run| run.0 == Cmd::TerminalSendToChat)
                    })
                    .map(|b| {
                        let context = b.predicate().map(|p| p.to_string());
                        let key = b.keystrokes()[0].inner().unparse(KEY_OS);
                        (canonical(&key), context.unwrap_or_default())
                    })
                    .collect()
            })
        };
        let in_terminal = |key: &str| (canonical(key), chasm_terminal_view::KEY_CONTEXT.to_owned());
        cx.update(|cx| apply(&Keymap::default(), cx));
        assert_eq!(contexts(cx), [in_terminal(KEY)]);
        let map = Keymap::default();
        let sends = by_platform!("cmd-enter", "ctrl-enter");
        assert!((map.composer_bindings().iter()).any(|(k, c)| k == sends && *c == Some("steer")));
        let map = configured(&format!(
            "keys:\n  direct:\n    {KEY}: none\n    alt-s: terminal-send-to-chat\n"
        ));
        assert_eq!(
            map.for_hints(true).bound_to(Cmd::TerminalSendToChat).len(),
            1
        );
        cx.update(|cx| apply(&map, cx));
        assert_eq!(contexts(cx), [in_terminal("alt-s")]);
    }

    /// The keys that scroll a terminal are bound there alone, reach its
    /// program when the terminal lets them, and give way to the file's.
    #[gpui::test]
    fn terminal_scroll_keys_are_the_terminals_until_rebound(cx: &mut gpui::TestAppContext) {
        const KEYS: [&str; 4] = by_platform!(
            ["cmd-pageup", "cmd-pagedown", "cmd-home", "cmd-end"],
            ["shift-pageup", "shift-pagedown", "shift-home", "shift-end"]
        );
        let bound = |cx: &mut gpui::TestAppContext| -> Vec<(String, String)> {
            cx.update(|cx| {
                (cx.key_bindings().borrow().bindings())
                    .filter(|b| b.action().as_any().is::<Scroll>())
                    .map(|b| {
                        let context = b.predicate().map(|p| p.to_string());
                        let key = b.keystrokes()[0].inner().unparse(KEY_OS);
                        (canonical(&key), context.unwrap_or_default())
                    })
                    .collect()
            })
        };
        let in_terminal = |key: &str| (canonical(key), chasm_terminal_view::KEY_CONTEXT.to_owned());
        cx.update(|cx| apply(&Keymap::default(), cx));
        assert_eq!(bound(cx), KEYS.map(in_terminal));

        let map = configured(&format!(
            "keys:\n  direct:\n    {}: search\n    {}: none\n    alt-x: terminal-page-up\n",
            KEYS[2], KEYS[3]
        ));
        assert!(
            map.for_hints(true)
                .bound_to(Cmd::TerminalScroll(Scroll::PageUp))
                .len()
                == 2
        );
        cx.update(|cx| apply(&map, cx));
        assert_eq!(bound(cx), [KEYS[0], KEYS[1], "alt-x"].map(in_terminal));

        // This terminal scrolls nothing, as on the alternate screen.
        let (view, mut vcx) = cx.add_window_view(|_, cx| ShellOverTerminal {
            focus: cx.focus_handle(),
            ran: Vec::new(),
            typed: Vec::new(),
        });
        let vcx = &mut vcx;
        vcx.update(|window, cx| {
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx);
        });
        vcx.simulate_keystrokes(&KEYS.join(" "));
        vcx.simulate_keystrokes("alt-x");
        view.read_with(vcx, |view, _| {
            assert_eq!(view.ran, [Cmd::Search]);
            assert_eq!(view.typed, ["pageup", "pagedown", "end", "x"]);
        });
    }

    /// Location and base menu shortcuts are configurable under `keys.composer`,
    /// scoped to their launch contexts, and on macOS don't take Option+letter
    /// keys that type characters such as `@` on German keyboards.
    #[gpui::test]
    fn launch_menu_keys_are_scoped_and_configurable(cx: &mut gpui::TestAppContext) {
        use crate::chat::launch::{OpenBaseMenu, OpenLocationMenu};

        const LOCATION_KEY: &str = by_platform!("alt-cmd-l", "alt-l");
        const BASE_KEY: &str = by_platform!("alt-cmd-b", "alt-b");

        type Bound = Vec<(String, String)>;
        let bindings_for = |cx: &mut gpui::TestAppContext| -> (Bound, Bound) {
            cx.update(|cx| {
                let collect = |is_location: bool| {
                    (cx.key_bindings().borrow().bindings())
                        .filter(|b| {
                            if is_location {
                                b.action().as_any().is::<OpenLocationMenu>()
                            } else {
                                b.action().as_any().is::<OpenBaseMenu>()
                            }
                        })
                        .map(|b| {
                            let context = b.predicate().map(|p| p.to_string()).unwrap_or_default();
                            let key = b.keystrokes()[0].inner().unparse(KEY_OS);
                            (canonical(&key), context)
                        })
                        .collect()
                };
                (collect(true), collect(false))
            })
        };

        cx.update(|cx| apply(&Keymap::default(), cx));
        let (loc, base) = bindings_for(cx);
        assert_eq!(
            loc,
            [
                (
                    LOCATION_KEY.to_owned(),
                    "Composer && LaunchLocation > Editor".to_owned(),
                ),
                (LOCATION_KEY.to_owned(), "LaunchField > Editor".to_owned()),
            ]
        );
        assert_eq!(
            base,
            [
                (
                    BASE_KEY.to_owned(),
                    "Composer && LaunchBase > Editor".to_owned(),
                ),
                (BASE_KEY.to_owned(), "LaunchField > Editor".to_owned()),
            ]
        );

        #[cfg(target_os = "macos")]
        cx.update(|cx| {
            // Option+L / Option+B must remain unbound in the composer so
            // layouts where Option+letter produces printable text (e.g. `@`
            // on German keyboards) reach the editor untouched.
            for key in ["alt-l", "alt-b"] {
                let bound = (cx.key_bindings().borrow().bindings())
                    .any(|b| canonical(&b.keystrokes()[0].inner().unparse(KEY_OS)) == key);
                assert!(!bound, "{key} must not be bound by default on macOS");
            }
        });

        let map = configured(&format!(
            "keys:\n  composer:\n    {LOCATION_KEY}: none\n    {BASE_KEY}: none\n    ctrl-l: choose-location\n    ctrl-b: choose-base\n"
        ));
        assert_eq!(
            map.composer_shortcut("choose-location").as_deref(),
            Some(by_platform!("⌃L", "Ctrl+L"))
        );
        assert_eq!(
            map.composer_shortcut("choose-base").as_deref(),
            Some(by_platform!("⌃B", "Ctrl+B"))
        );
        cx.update(|cx| apply(&map, cx));
        let (loc, base) = bindings_for(cx);
        assert_eq!(
            loc,
            [
                (
                    "ctrl-l".to_owned(),
                    "Composer && LaunchLocation > Editor".to_owned(),
                ),
                ("ctrl-l".to_owned(), "LaunchField > Editor".to_owned()),
            ]
        );
        assert_eq!(
            base,
            [
                (
                    "ctrl-b".to_owned(),
                    "Composer && LaunchBase > Editor".to_owned(),
                ),
                ("ctrl-b".to_owned(), "LaunchField > Editor".to_owned()),
            ]
        );

        // In an existing (running) chat, LaunchLocation and LaunchBase are
        // absent from the composer's key context so neither binding matches.
        let mut vcx = running_composer(cx, Keymap::default());
        vcx.update(|window, cx| {
            let stack = crate::window::key_contexts(window, cx);
            assert!(
                stack.iter().any(|c| c.contains("Composer")),
                "expected Composer in {stack:?}"
            );
            assert!(
                !stack.iter().any(|c| c.contains("LaunchLocation")),
                "unexpected LaunchLocation in existing chat: {stack:?}"
            );
            assert!(
                !stack.iter().any(|c| c.contains("LaunchBase")),
                "unexpected LaunchBase in existing chat: {stack:?}"
            );
        });
        // Unbinding both leaves neither bound.
        let unbound = configured(&format!(
            "keys:\n  composer:\n    {LOCATION_KEY}: none\n    {BASE_KEY}: none\n"
        ));
        assert_eq!(unbound.composer_shortcut("choose-location"), None);
        assert_eq!(unbound.composer_shortcut("choose-base"), None);
        cx.update(|cx| apply(&unbound, cx));
        let (loc, base) = bindings_for(cx);
        assert!(loc.is_empty());
        assert!(base.is_empty());
    }
}
